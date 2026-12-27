"""Exercise backup notifications against a loopback-only collector."""
from contextlib import redirect_stderr
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, HTTPServer
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import patch

from carnet_backup.alerts import StaleBackup, monitor
from .fixture import XTASK


class Collector(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.server.events.append((self.path, self.headers["Content-Type"],
                                   json.loads(self.rfile.read(int(self.headers["Content-Length"])))))
        self.send_response(self.server.status)
        if self.server.status == 302:
            self.send_header("Location", "/unexpected")
        self.end_headers()


class BackupAlerts(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = HTTPServer(("127.0.0.1", 0), Collector)
        cls.addClassCleanup(cls.server.server_close)
        thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        thread.start()
        cls.addClassCleanup(thread.join)
        cls.addClassCleanup(cls.server.shutdown)

    def setUp(self):
        self.server.events = []
        self.server.status = 204
        url = f"http://127.0.0.1:{self.server.server_port}"
        env = patch.dict(os.environ, {"PATH": os.environ["PATH"], "CARNET_BACKUP_ALERT_URL": url + "/error/key-1",
                                      "CARNET_BACKUP_HEARTBEAT_URL": url + "/healthy/key-2"}, clear=True)
        env.start()
        self.addCleanup(env.stop)

    def outcomes(self):
        result = []
        for path, content_type, event in self.server.events:
            self.assertEqual(content_type, "application/json")
            self.assertEqual(event.pop("service"), "carnet-backup")
            self.assertIsInstance(event.pop("time"), int)
            result.append((path, event.pop("action"), event.pop("status")))
            self.assertEqual(event, {})
        return result

    def test_failure_stale_and_recovery_have_separate_routes_without_details(self):
        for error in [OSError("/private/source-name"), StaleBackup("sensitive account id")]:
            with self.assertRaises(type(error)) as result:
                with monitor("verify"):
                    raise error
            self.assertIs(result.exception, error)
        with monitor("verify"):
            pass
        self.assertEqual(self.outcomes(), [("/error/key-1", "verify", "failed"),
                                           ("/error/key-1", "verify", "stale"),
                                           ("/healthy/key-2", "verify", "ok")])

    def test_scheduled_verify_posts_one_outcome_and_rejects_a_missing_ack(self):
        with tempfile.TemporaryDirectory() as directory:
            # Cron can start outside the checkout. The command must resolve
            # relative paths against the scheduler's working directory.
            repo = Path(directory) / "backup 鍵"
            repo.mkdir()

            def verify(code, *flags):
                result = subprocess.run([XTASK, "backup", "verify", repo.name, *flags],
                                        cwd=directory, capture_output=True, text=True, timeout=15)
                self.assertEqual(result.returncode, code, result.stderr)
                for token in ("key-1", "key-2"):
                    self.assertNotIn(token, result.stdout + result.stderr)

            verify(1)  # Missing last-good must be reported even if verification never starts.
            name = "20200101T000000Z-" + "1" * 32
            archive = repo / name
            (archive / "objects").mkdir(parents=True)
            (archive / "postgres.dump").write_bytes(b"fixture")
            manifest = {"generation": name, "format": 1, "source": "a" * 64, "s3": {},
                        "postgres": {"dump_sha256": sha256(b"fixture").hexdigest(), "accounts": {},
                                     "tables": {"passwords": {"rows": 0}}}}
            body = json.dumps(manifest).encode()
            digest = sha256(body).hexdigest()
            (archive / "manifest.json").write_bytes(body)
            (archive / "manifest.sha256").write_text(digest)
            (repo / "last-good").write_text(json.dumps({"generation": name, "sha256": digest}))
            verify(1, "--max-age-hours", "36")
            verify(0)
            self.server.status = 503
            verify(1)
        self.assertEqual(self.outcomes(), [("/error/key-1", "verify", "failed"),
                                           ("/error/key-1", "verify", "stale"),
                                           ("/healthy/key-2", "verify", "ok"),
                                           ("/healthy/key-2", "verify", "ok")])

    def test_interruption_reports_failure_and_keeps_exit_status(self):
        with self.assertRaises(SystemExit) as result:
            with monitor("backup"):
                raise SystemExit(2)
        self.assertEqual(result.exception.code, 2)
        self.assertEqual(self.outcomes(), [("/error/key-1", "backup", "failed")])

    def test_unconfigured_hooks_are_optional(self):
        os.environ.clear()
        with monitor("verify"):
            pass
        with self.assertRaises(ValueError):
            with monitor("backup"):
                raise ValueError()
        self.assertFalse(self.server.events)

    def test_an_alert_delivery_failure_preserves_original_failure_and_hides_url(self):
        self.server.status = 503
        log = io.StringIO()
        with redirect_stderr(log), self.assertRaisesRegex(OSError, "original"):
            with monitor("drill"):
                raise OSError("original")
        self.assertIn("delivery failed", log.getvalue())
        self.assertNotIn("key-1", log.getvalue())
        self.assertEqual(self.outcomes(), [("/error/key-1", "drill", "failed")])

    def test_missing_heartbeat_acknowledgement_is_an_error_without_redirects(self):
        for status in [302, 401, 500]:
            self.server.status = status
            with self.assertRaisesRegex(RuntimeError, "delivery failed") as error:
                with monitor("backup"):
                    pass
            self.assertNotIn("key-2", str(error.exception))
        self.assertEqual(self.outcomes(), [("/healthy/key-2", "backup", "ok")] * 3)

    def test_invalid_settings_do_not_publish_secrets(self):
        os.environ["CARNET_BACKUP_HEARTBEAT_URL"] = "file:///private/path/key-2"
        with self.assertRaises(RuntimeError) as error:
            with monitor("backup"):
                pass
        self.assertNotIn("key-2", str(error.exception))
        self.assertFalse(self.server.events)
