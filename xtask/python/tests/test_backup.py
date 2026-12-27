"""Exercise the backup CLI on disposable PostgreSQL and S3 services only."""
import fcntl
import hashlib
import json
import os
import secrets
import shlex
import shutil
import subprocess
import time
import unittest
from unittest.mock import patch

from carnet_backup import offsite

from .fixture import Storage, PHOTO


class CredentialSeparation(unittest.TestCase):
    def test_capture_requires_explicit_independent_credentials(self):
        config = dict(CARNET_S3="https://store.example/live/notes", CARNET_S3_ACCESS_KEY="live",
                      CARNET_S3_SECRET_KEY="source-secret", RESTIC_PASSWORD_FILE="/etc/backup/escrow",
                      RESTIC_REPOSITORY="s3:https://store.example/offsite",
                      AWS_ACCESS_KEY_ID="backup", AWS_SECRET_ACCESS_KEY="backup-secret")
        with patch.dict(os.environ, config, clear=True):
            offsite.settings(capture=True)
            for field, value in [("AWS_ACCESS_KEY_ID", ""), ("AWS_SECRET_ACCESS_KEY", ""),
                                 ("AWS_ACCESS_KEY_ID", "live"), ("AWS_SECRET_ACCESS_KEY", "source-secret"),
                                 ("RESTIC_REPOSITORY", "s3:https://store.example:443/live/offsite")]:
                with self.subTest(field=field), patch.dict(os.environ, {field: value}):
                    with self.assertRaises(ValueError):
                        offsite.settings(capture=True)


class Rotation(Storage):
    def test_offsite_rotation_requires_readable_fallbacks(self):
        password = self.root / "escrow"
        password.write_text(secrets.token_hex(32))
        key, secret = secrets.token_hex(12), secrets.token_hex(24)
        _, address = self.service(9000, "-e", f"RUSTFS_ACCESS_KEY={key}",
                                  "-e", f"RUSTFS_SECRET_KEY={secret}", "rustfs/rustfs:latest", "/data")
        for _ in range(100):
            if subprocess.run(["curl", "-qfs", "--noproxy", "*", "--max-time", "2", f"http://{address}/health"],
                              stdout=subprocess.DEVNULL).returncode == 0:
                break
            time.sleep(.2)
        else:
            self.fail("independent off-site storage did not start")
        self.offsite = dict(RESTIC_REPOSITORY=f"s3:http://{address}/offsite",
                            RESTIC_PASSWORD_FILE=str(password), AWS_ACCESS_KEY_ID=key,
                            AWS_SECRET_ACCESS_KEY=secret)

        def restic(*args, cwd=None):
            return subprocess.check_output(["restic", "--no-cache", "--json", *args], cwd=cwd,
                                           env=dict(self.offsite, HOME=os.environ["HOME"], PATH=os.environ["PATH"]),
                                           timeout=60)
        restic("init")
        with patch.dict(self.offsite, AWS_ACCESS_KEY_ID=self.key, AWS_SECRET_ACCESS_KEY=self.secret):
            self.cli("capture", "--offsite", failure="different credentials")
        self.assertFalse((self.repo / "last-good").exists())
        self.cli("capture", "--offsite")
        pointer = self.repo / "last-good"
        first = pointer.read_bytes()
        archive = self.repo / json.loads(first)["generation"]
        secret = password.read_bytes()
        self.cli("capture", failure="requires --offsite")
        self.assertEqual(pointer.read_bytes(), first)
        password.write_text("incorrect")
        self.cli("capture", "--offsite", failure="Off-site snapshots failed")
        self.assertEqual(pointer.read_bytes(), first)
        password.write_bytes(secret)
        self.cli("capture", "--offsite")
        self.cli("check-offsite", "--max-age-hours", "36")
        self.cli("check-offsite", "--max-age-hours", "0", failure="stale")

        # Seed a real older snapshot with a fixed date to test expiry.
        name = "20200101T000000Z-" + "f" * 32
        old = self.repo / name
        shutil.copytree(archive, old)
        manifest = json.loads((old / "manifest.json").read_bytes())
        manifest["generation"] = name
        raw = json.dumps(manifest).encode()
        checksum = hashlib.sha256(raw).hexdigest()
        (old / "manifest.json").write_bytes(raw)
        (old / "manifest.sha256").write_text(checksum)
        restic("backup", "--tag", f"carnet-ready-v1,{name},{checksum}", ".", cwd=old)
        # An interrupted upload must never enter the verified set.
        restic("backup", "--tag", "carnet-upload-v1", ".", cwd=old)
        self.assertEqual(len(self.cli("list-offsite").splitlines()), 3)
        rotate = ("rotate", "--keep", "2", "--days", "7")
        self.assertIn(name, self.cli(*rotate))
        self.assertTrue(old.exists())
        self.assertIn(name, self.cli(*rotate, "--apply"))
        self.assertFalse(old.exists())
        self.assertIn(name, self.cli(*rotate, "--remote"))
        self.assertIn(name, self.cli(*rotate, "--remote", "--apply"))
        self.assertEqual(len(self.cli("list-offsite").splitlines()), 2)
        self.assertEqual(len(json.loads(restic("snapshots"))), 3)
        self.assertTrue(archive.exists())
        self.cli("verify")
        # Even a complete encrypted snapshot can contain a damaged
        # generation. Refuse retirement if its bytes fail verification.
        broken = self.root / "broken"
        shutil.copytree(archive, broken)
        (broken / "manifest.json").write_bytes(raw)
        (broken / "manifest.sha256").write_text(checksum)
        (broken / "postgres.dump").write_bytes(b"lost")
        restic("backup", "--tag", f"carnet-ready-v1,{name},{checksum}", ".", cwd=broken)
        self.cli(*rotate, "--remote", "--apply", failure="dump checksum mismatch")
        self.assertIn(name, self.cli("list-offsite"))
        # Duplicate tags on a different generation must not prevent a
        # custodian from checking a known, independently pinned backup.
        restic("backup", "--tag", f"carnet-ready-v1,{name},{checksum}", ".", cwd=broken)
        self.cli("check-offsite", failure="Ambiguous")
        self.cli("check-offsite", "--generation", archive.name,
                 "--expect-manifest", json.loads(first)["sha256"])

    def test_only_verified_generations_can_become_last_good(self):
        self.cli("capture")
        pointer = self.repo / "last-good"
        first = pointer.read_bytes()
        archive = self.repo / json.loads(first)["generation"]
        self.assertEqual(len(list((archive / "objects").iterdir())), 3)
        self.cli("verify")
        self.cli("drill")
        # A clean re-download and a successful restore can both agree on
        # the wrong bytes. Compare to an independent previous generation.
        self.request("/notes/" + PHOTO, b"photo byteZ")
        self.cli("capture", failure="changed attachment")
        self.assertEqual(pointer.read_bytes(), first)
        self.request("/notes/" + PHOTO, method="DELETE")
        self.cli("capture", failure="missing attachment")
        self.assertEqual(pointer.read_bytes(), first)
        self.request("/notes/" + PHOTO, b"photo bytes")
        self.sql("UPDATE records SET bytes='old notZ'")
        self.cli("capture", failure="changed PostgreSQL records")
        self.assertEqual(pointer.read_bytes(), first)
        # A DELETE fires the counters too. A structurally valid empty
        # database is not enough to retire the previous generation.
        self.sql("DELETE FROM records")
        self.cli("capture", failure="lost live")
        self.assertEqual(pointer.read_bytes(), first)
        self.sql(r"""INSERT INTO records(account,seq,room,peer,span_start,span_end,bytes)
                  VALUES ('\x01',1,'notes',1,0,1,'old note')""")

        # The dump process reports success despite losing part of its output.
        pg_dump = self.root / "pg_dump"
        original = pg_dump.read_text()
        # Force the backup process to die with a partial generation on disk.
        pg_dump.write_text('#!/bin/sh\nprintf partial\nkill -KILL "$PPID"\n')
        self.cli("capture", failure="killed")
        self.assertTrue(list(self.repo.glob(".partial-*")))
        self.assertEqual(pointer.read_bytes(), first)
        self.cli("verify")
        pg_dump.write_text(original.rstrip() + " | head -c 512\n")
        self.cli("capture", failure="pg_restore failed")
        self.assertEqual(pointer.read_bytes(), first)
        pg_dump.write_text(original)

        # A real restore succeeds, then the staged copy goes bad on disk.
        # This also checks the post-drill re-read before pointer replacement.
        wrapper = self.root / "docker"
        wrapper.write_text(f"""#!/bin/sh
{shlex.quote(shutil.which('docker'))} "$@" || exit $?
if [ "$4" = pg_restore ]; then
  for f in {shlex.quote(str(self.repo))}/.partial-*/manifest.json; do
    printf damaged >> "$(dirname "$f")/postgres.dump"
  done
fi
""")
        wrapper.chmod(0o700)
        self.cli("capture", failure="dump checksum mismatch")
        self.assertEqual(pointer.read_bytes(), first)
        self.assertEqual([p for p in self.repo.iterdir() if not p.name.startswith(".") and p.is_dir()], [archive])
        wrapper.unlink()

        fd = os.open(self.repo, os.O_DIRECTORY | os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            self.cli("capture", failure="another operation")
        finally:
            os.close(fd)
        self.assertEqual(pointer.read_bytes(), first)

        # A subsequent valid generation succeeds without touching the old one.
        self.sql(r"""UPDATE accounts SET seq=2;
                 INSERT INTO records(account,seq,room,peer,span_start,span_end,bytes)
                 VALUES ('\x01',2,'notes',1,1,2,'new note')""")
        self.cli("capture")
        latest = pointer.read_bytes()
        self.assertNotEqual(first, latest)
        healthy = self.repo / json.loads(latest)["generation"]
        attachment = healthy / "objects" / hashlib.sha256(PHOTO.encode()).hexdigest()
        self.assertEqual(attachment.read_bytes(), b"photo bytes")
        attachment.write_bytes(b"photo byteZ")
        self.cli("drill", failure="S3 checksum mismatch")
        self.cli("capture", failure="S3 checksum mismatch")
        attachment.unlink()
        self.cli("verify", failure="missing S3 object")
        self.assertEqual(latest, pointer.read_bytes())
        self.cli("drill", "--generation", archive.name)
        self.cli("drill", "--generation", archive.name, "--max-age-hours", "0", failure="stale")
        pointer.unlink()
        self.cli("capture", failure="last-good is missing")
        self.assertFalse(pointer.exists())
