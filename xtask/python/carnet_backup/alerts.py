"""Optional failure and missed-run monitoring for the backup job."""
from contextlib import contextmanager
from http.client import HTTPConnection, HTTPSConnection
import json
import os
import sys
import time
from urllib.parse import urlsplit


class StaleBackup(ValueError):
    """Verification passed, but the generation is outside the permitted age."""


def _notify(setting, action, status):
    url = os.getenv(setting)
    if not url:
        return
    # Only the parser's action name and a fixed status leave the backup host.
    # Avoid redirects, proxy settings, exception strings and response bodies.
    message = json.dumps({"service": "carnet-backup", "time": int(time.time()),
                          "action": action, "status": status}).encode()
    try:
        endpoint = urlsplit(url)
        if not endpoint.hostname or endpoint.username is not None or endpoint.fragment:
            raise ValueError()
        if endpoint.scheme == "https":
            client = HTTPSConnection
        elif endpoint.scheme == "http" and endpoint.hostname in ("127.0.0.1", "::1", "localhost"):
            client = HTTPConnection
        else:
            raise ValueError()
        conn = client(endpoint.hostname, endpoint.port, timeout=5)
        try:
            target = endpoint.path or "/"
            if endpoint.query:
                target += "?" + endpoint.query
            conn.request("POST", target, message, {"Content-Type": "application/json"})
            with conn.getresponse() as response:
                if 200 <= response.status < 300:
                    return
        finally:
            conn.close()
    except Exception:
        # A transport exception can contain the webhook URL or its secret.
        pass
    raise RuntimeError(f"Webhook delivery failed. Check {setting} and the receiver.")


@contextmanager
def monitor(action: str):
    """Send exactly one outcome, including interruptions that unwind the CLI."""
    try:
        yield
    except BaseException as error:
        try:
            status = "stale" if isinstance(error, StaleBackup) else "failed"
            _notify("CARNET_BACKUP_ALERT_URL", action, status)
        except RuntimeError as failed:
            print(failed, file=sys.stderr)
        raise
    else:
        _notify("CARNET_BACKUP_HEARTBEAT_URL", action, "ok")
