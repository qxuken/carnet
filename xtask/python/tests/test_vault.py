"""Immutable, version-pinned recovery on a disposable S3 Object Lock bucket."""
import base64
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import time
import unittest
from types import SimpleNamespace
from unittest.mock import patch
from urllib.parse import quote

from carnet_backup import operations, vault

from . import fixture


class Vault(unittest.TestCase):
    def setUp(self):
        self.source = s = fixture.Storage()
        self.addCleanup(s.doCleanups)
        s.setUp()
        self.user, self.secret = secrets.token_hex(12), secrets.token_hex(24)
        _, address = s.service(9000, "-e", "RUSTFS_ACCESS_KEY=" + self.user,
                               "-e", "RUSTFS_SECRET_KEY=" + self.secret, "rustfs/rustfs:latest", "/data")
        for _ in range(100):
            if not subprocess.run(["curl", "-qfs", "--noproxy", "*", "--max-time", "2",
                                   "http://" + address + "/health"], stdout=subprocess.DEVNULL).returncode:
                break
            time.sleep(.2)
        self.url = "http://" + address + "/locked"
        self.request("PUT", "", headers=["x-amz-bucket-object-lock-enabled: true"])
        self.receipt = s.root / "custodian" / "generation.json"
        self.receipt.parent.mkdir()
        self.keys = [s.root / name for name in ["first", "second", "unrelated"]]
        for key in self.keys:
            subprocess.run(["age-keygen", "-o", key], check=True, stderr=subprocess.DEVNULL)
        self.recipients = s.root / "recipients"
        self.public = [subprocess.check_output(["age-keygen", "-y", key]) for key in self.keys]
        self.recipients.write_bytes(b"".join(self.public[:2]))
        s.offsite = dict(CARNET_VAULT_S3=self.url, CARNET_VAULT_ACCESS_KEY=self.user,
                         CARNET_VAULT_SECRET_KEY=self.secret)

    def request(self, method, suffix, body=b"", headers=(), status=200):
        md5 = base64.b64encode(hashlib.md5(body, usedforsecurity=False).digest()).decode()
        result = subprocess.check_output(["curl", "-qsS", "--noproxy", "*", "--max-time", "20",
                "--aws-sigv4", "aws:amz:us-east-1:s3", "-u", self.user + ":" + self.secret, "-X", method,
                "-H", "Content-MD5: " + md5, *[arg for h in headers for arg in ("-H", h)],
                "-w", "%{response_code}", self.url + suffix, "--data-binary", "@-"], input=body)
        self.assertEqual(result[-3:], str(status).encode(), result[:300])
        return result[:-3]

    def lock(self, mode):
        self.request("PUT", "?object-lock", (
            '<ObjectLockConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/">'
            '<ObjectLockEnabled>Enabled</ObjectLockEnabled><Rule><DefaultRetention>'
            f'<Mode>{mode}</Mode><Days>90</Days></DefaultRetention></Rule></ObjectLockConfiguration>').encode())

    def test_scratch_damage_or_failed_receipt_cannot_publish_a_seal(self):
        s = self.source
        s.cli("capture")
        self.lock("COMPLIANCE")
        info = operations.read_archive(s.repo)
        options = SimpleNamespace(receipt=self.receipt, recipients=self.recipients, days=30)

        def seal(write=operations.write):
            with patch.dict(os.environ, s.offsite):
                vault.seal(s.repo, info, options, operations.verify, write, operations.sync_dir)

        with patch.object(options, "receipt", s.root / "missing" / "receipt"), patch.object(vault, "_put") as put:
            with self.assertRaises(FileNotFoundError):
                seal()
            put.assert_not_called()

        encrypt = vault._encrypt
        for truncate in (True, False):
            def damaged(root, recipients, output, *args):
                result = encrypt(root, recipients, output, *args)
                data = output.read_bytes()
                output.write_bytes(b"" if truncate else bytes([data[0] ^ 1]) + data[1:])
                return result

            with self.subTest(truncated=truncate), patch.object(vault, "_encrypt", damaged):
                with self.assertRaisesRegex(ValueError, "ciphertext"):
                    seal()
                self.assertFalse(self.receipt.exists())

        def disk_full(path, data):
            path.write_bytes(data[:10])
            raise OSError("storage full")

        with self.assertRaisesRegex(OSError, "storage full"):
            seal(disk_full)
        self.assertFalse(self.receipt.exists())
        with self.assertRaisesRegex(ValueError, "receipt"):
            seal(lambda path, data: path.write_bytes(data[:10]))
        self.assertFalse(self.receipt.exists())
        original = Path.write_bytes
        for name in ("part", "index"):
            def corrupt(path, data):
                return original(path, data[:-1] if path.name == name else data)

            with self.subTest(scratch=name), patch.object(Path, "write_bytes", corrupt):
                with self.assertRaisesRegex(ValueError, "scratch"):
                    seal()
                self.assertFalse(self.receipt.exists())

        def competing_writer(path, data):
            operations.write(path, data)
            self.receipt.write_bytes(b"earlier receipt")

        with self.assertRaises(FileExistsError):
            seal(competing_writer)
        self.assertEqual(self.receipt.read_bytes(), b"earlier receipt")

    def test_only_a_protected_version_and_independent_key_can_recover(self):
        s = self.source
        keys = s.root / "working-keys"
        keys.mkdir()
        (keys / "opaque.key").write_bytes(os.urandom(128))
        (keys / "links.key").write_bytes(os.urandom(32))
        # Require multiple independently pinned parts.
        s.request("/notes/01/" + "bb" * 32, os.urandom(17 * 1024 * 1024))
        original_key = hashlib.sha256((keys / "opaque.key").read_bytes()).digest()
        s.cli("capture", "--server-data", keys)
        original = (s.repo / "last-good").read_bytes()
        seal = ("seal", "--receipt", self.receipt, "--recipients", self.recipients, "--days", "30")
        self.lock("GOVERNANCE")
        s.cli(*seal, failure="COMPLIANCE")
        self.assertFalse(self.receipt.exists())
        self.lock("COMPLIANCE")
        self.recipients.write_bytes(self.public[0] * 2)
        s.cli(*seal, failure="distinct")
        self.recipients.write_bytes(b"".join(self.public[:2]))
        s.cli(*seal)
        s.cli("check-seal", "--receipt", self.receipt, "--days", "30")
        stale = s.cli("check-seal", "--receipt", self.receipt, "--max-age-hours", "0", failure="stale")
        self.assertNotIn("passed", stale)
        s.cli("check-seal", "--receipt", self.receipt, "--days", "100", failure="retention")
        pin = json.loads(self.receipt.read_bytes())
        version = "?versionId=" + quote(pin["version"], safe="")
        # The provider refuses permanent deletion. A new version and
        # a delete marker can hide the object from an ordinary GET.
        path = "/" + pin["name"]
        index = json.loads(self.request("GET", path + version))
        self.assertGreater(len(index["parts"]), 1)
        chunk = index["parts"][0]
        self.request("DELETE", "/" + chunk["name"] + "?versionId=" + quote(chunk["version"], safe=""), status=403)
        self.request("PUT", "/" + chunk["name"], b"replaced")
        self.request("DELETE", path + version, status=403)
        self.request("PUT", path, b"unrelated")
        self.request("DELETE", path, status=204)
        self.request("GET", path, status=404)
        s.cli("check-seal", "--receipt", self.receipt)
        # Lose the encrypted repository, application data and first key.
        shutil.rmtree(s.repo)
        shutil.rmtree(keys)
        self.keys[0].unlink()
        self.recipients.unlink()
        s.sql("DELETE FROM records")
        s.request("/notes/" + fixture.PHOTO, method="DELETE")
        recover = ("unseal", "--receipt", self.receipt, "--identity")
        s.cli(*recover, self.keys[1], "--expect-manifest", "0" * 64, failure="independent")
        s.cli(*recover, self.keys[2], failure="decrypt")
        self.assertFalse((s.repo / "last-good").exists())
        s.cli(*recover, self.keys[1], "--expect-manifest", json.loads(original)["sha256"])
        self.assertEqual((s.repo / "last-good").read_bytes(), original)
        restored = s.repo / json.loads(original)["generation"]
        self.assertEqual(hashlib.sha256((restored / "server-keys/opaque.key").read_bytes()).digest(), original_key)
        s.cli("drill")
        s.cli("verify", "--expect-manifest", "a"*64, failure="independent")
        s.cli("verify", "--expect-manifest", json.loads(original)["sha256"])
