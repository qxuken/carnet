"""A replacement server cannot start until its keys are in place."""
import errno
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from carnet_backup import operations, pg, s3
from carnet_backup.restore import restore

from . import fixture


class KeyInstallation(unittest.TestCase):
    def test_staging_damage_prevents_release(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            repo = root / "repository"
            keys = repo / "generation" / "server-keys"
            keys.mkdir(parents=True)
            data = root / "replacement"
            expected = {}
            for name, size in operations.KEYS.items():
                value = os.urandom(size)
                (keys / name).write_bytes(value)
                expected[name] = hashlib.sha256(value).hexdigest()
            info = {"generation": "generation", "keys": expected,
                    "postgres": {"tables": {"passwords": {"rows": 1}}}}

            def damage_during_restore(archive, manifest, finalize_keys):
                next(root.glob("*/keys/opaque.key")).write_bytes(b"!" * 128)
                finalize_keys()

            with patch.object(operations.replacement, "restore", damage_during_restore):
                with self.assertRaisesRegex(ValueError, "server key checksum"):
                    operations.restore(repo, info, data)


class AccountChecks(unittest.TestCase):
    def test_removed_accounts_can_leave_pending_files_and_marks(self):
        photo = fixture.PHOTO
        objects = {photo: {"size": 17}, "gone/01": {"size": 10},
                   "drop/01/" + "bb" * 32: {"size": 10}}
        # A late upload after removal, or an account restored before its marker.
        for accounts in ({}, {"01": 1}):
            s3.check_accounts({"accounts": accounts}, objects)

    def test_wrong_account_and_unreadable_keys_or_sizes_fail(self):
        photo = fixture.PHOTO
        for name, size in (("02" + photo[2:], 10), ("0g" + photo[2:], 10),
                           ("gone/01", 21), ("gone/AB", 10),
                           ("drop/" + photo, 21), (photo.upper(), 10), (photo, 0),
                           (photo, 32 * 1024 * 1024 + 65)):
            with self.subTest(key=name, size=size), self.assertRaises(ValueError):
                s3.check_accounts({"accounts": {"01": 1}}, {name: {"size": size}})


class RestoreGuard(unittest.TestCase):
    def setUp(self):
        source = fixture.Storage()
        self.addCleanup(source.doCleanups)
        source.setUp()
        self.source = source
        env = fixture.docker_env()
        env.update(source.source)
        settings = patch.dict(os.environ, env, clear=True)
        settings.start()
        self.addCleanup(settings.stop)
        self.archive = source.root / "archive"
        self.archive.mkdir()
        self.info = {"postgres": pg.capture(self.archive), "s3": s3.capture(self.archive)}
        tool = source.root / "pg_restore"
        tool.write_text(f'#!/bin/sh\nexec docker exec -i {source.pg} pg_restore -U postgres "$@"\n')
        tool.chmod(0o700)
        source.sql("CREATE DATABASE replacement TEMPLATE template0")
        os.environ.update(PGDATABASE="replacement", CARNET_S3=source.bucket + "/replacement")

    def marker(self):
        return s3._source().request("/replacement/served")[0]

    def test_unmatched_account_blocks_initial_backup_and_restore(self):
        with patch.dict(self.info["postgres"], {"accounts": {}}):
            with self.assertRaisesRegex(ValueError, "no PostgreSQL account"):
                restore(self.archive, self.info)
        self.assertEqual(s3._source().listing(), {})
        self.source.sql("DELETE FROM records; DELETE FROM accounts")
        self.source.cli("capture", failure="no PostgreSQL account")
        self.assertFalse((self.source.repo / "last-good").exists())
        self.source.request("/notes/gone/01", b"0" * 21)
        self.source.cli("capture", failure="Invalid Carnet")
        self.assertFalse((self.source.repo / "last-good").exists())
        self.source.request("/notes/gone/01", b"1700000000")
        self.source.cli("capture")
        self.assertTrue((self.source.repo / "last-good").is_file())

    def test_failed_key_installation_keeps_server_blocked(self):
        self.info["keys"] = {"links.key": hashlib.sha256(b"x" * 32).hexdigest()}
        tokens = []

        def install():
            tokens.append(self.marker())
            self.assertEqual(s3._source().request("/replacement/" + fixture.PHOTO)[0], b"photo bytes")
            self.assertEqual(pg._inventory(["psql", "-d", "replacement"]), pg._rows(self.info["postgres"]))
            raise OSError(errno.ENOSPC, "key directory full")

        with self.assertRaisesRegex(OSError, "key directory full"):
            restore(self.archive, self.info, finalize_keys=install)
        self.assertEqual(tokens, [self.marker()])
        self.assertTrue(self.marker().startswith(b"restoring-"))
        address = fixture.docker("port", self.source.pg, "5432")
        db = f"postgres://postgres:{self.source.secret}@{address}/replacement?sslmode=disable"
        result = subprocess.run([self.source.server, "--listen", "127.0.0.1:0", "--data", self.source.root / "server"],
                                env=dict(os.environ, CARNET_POSTGRES=db), capture_output=True, timeout=10)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"damaged bucket status", result.stderr)

    def test_omitted_installer_only_permitted_without_keys(self):
        with self.assertRaisesRegex(ValueError, "key installer"):
            restore(self.archive, {**self.info, "keys": {"links.key": "required"}})
        self.assertEqual(s3._source().listing(), {})
        restore(self.archive, self.info)
        self.assertEqual(self.marker(), b"1700000000")

    def test_bucket_change_during_installation_keeps_server_blocked(self):
        def install():
            self.source.request("/replacement/concurrent", b"unexpected")

        with self.assertRaisesRegex(RuntimeError, "S3 changed during key installation"):
            restore(self.archive, self.info, finalize_keys=install)
        self.assertTrue(self.marker().startswith(b"restoring-"))

    def test_corrupted_archive_marker_does_not_release_server(self):
        def install():
            s3._file(self.archive, "served").write_bytes(b"1700000001")

        with self.assertRaisesRegex(RuntimeError, "served"):
            restore(self.archive, self.info, finalize_keys=install)
        self.assertTrue(self.marker().startswith(b"restoring-"))
