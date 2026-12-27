"""Recover one verified generation into an empty database and bucket prefix.

Carnet refuses startup while the prefix's served marker isn't a timestamp.
Keep the marker in place on any failure. Never clean up a user's targets.
"""

from collections.abc import Callable
import hashlib
import os
from pathlib import Path
import re
import secrets
import subprocess

from . import pg
from . import s3


# An empty database created from template0. Also reject views, sequences,
# custom types/functions and large objects, even in the absence of tables.
_EMPTY = """
SELECT current_database() WHERE
    NOT EXISTS (SELECT FROM pg_namespace
                WHERE nspname !~ '^pg_' AND nspname NOT IN ('information_schema','public'))
    AND NOT EXISTS (SELECT FROM pg_class WHERE relnamespace = 'public'::regnamespace)
    AND NOT EXISTS (SELECT FROM pg_proc WHERE pronamespace = 'public'::regnamespace)
    AND NOT EXISTS (SELECT FROM pg_type WHERE typnamespace = 'public'::regnamespace)
    AND NOT EXISTS (SELECT FROM pg_largeobject_metadata)
    AND NOT EXISTS (SELECT FROM pg_extension WHERE extname <> 'plpgsql')
"""


def _empty_database(name):
    result = subprocess.check_output(
        ["psql", "-d", name, "-XqAtw", "-v", "ON_ERROR_STOP=1", "-c", _EMPTY],
        stdin=subprocess.DEVNULL, text=True)
    if result.strip() != name:
        raise ValueError("Restore requires an empty PostgreSQL database")


def _check(bucket, name, item, expected):
    restored = bucket.download(name, item)
    if any(restored[k] != expected[k] for k in ("size", "sha256", "headers")):
        raise RuntimeError(f"Different bytes or metadata after restoring {name}")


def restore(root: Path, info: dict, *, finalize_keys: Callable[[], None] | None = None) -> None:
    """Restore a verified archive. The installer must sync the keys or raise."""
    if "keys" in info and finalize_keys is None:
        raise ValueError("This backup requires a server key installer")
    database = os.getenv("PGDATABASE", "")
    if not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.-]{0,62}", database):
        raise ValueError("Set PGDATABASE to the fresh replacement database name")
    bucket = s3._source()
    expected = info["s3"]
    if "served" not in expected:
        raise ValueError("Missing served marker in backup")
    s3.check_accounts(info["postgres"], expected)
    _empty_database(database)
    if bucket.listing():
        raise ValueError("Restore requires an empty S3 prefix")

    # A unique nonnumeric marker also keeps a stopped migration from
    # mistaking an interrupted recovery for its own work.
    status = "/" + s3._key(bucket.prefix + "served")
    token = b"restoring-" + secrets.token_hex(24).encode()
    bucket.request(status, "PUT", marker=token, create=True, content_md5=True)
    reserved, headers = bucket.request(status)
    if reserved != token or not headers.get("etag"):
        raise RuntimeError("Could not reserve the S3 prefix for restore")

    for name, item in expected.items():
        if name != "served":
            bucket.request("/" + s3._key(bucket.prefix + name), "PUT",
                           s3._file(root, name), item["headers"], create=True)
    actual = bucket.listing()
    if actual.keys() != expected.keys():
        raise RuntimeError("Different S3 keys after restoring attachments")
    for name, item in actual.items():
        if name != "served":
            _check(bucket, name, item, expected[name])

    # Recheck after copying large buckets. Never use --clean or execute
    # a partial restore if the destination has changed or a command fails.
    _empty_database(database)
    with (root / "postgres.dump").open("rb") as dump:
        result = subprocess.run(["pg_restore", "-w", "-d", database, "--single-transaction",
                                 "--exit-on-error", "--no-owner", "--no-acl"],
                                stdin=dump, stderr=subprocess.DEVNULL)
    if result.returncode:
        raise RuntimeError("pg_restore failed. Keep Carnet stopped and retry on fresh targets")
    if not pg.matches(pg._inventory(["psql", "-d", database]), info["postgres"]):
        raise RuntimeError("Restored PostgreSQL rows differ from the backup")
    if bucket.listing() != actual:
        raise RuntimeError("S3 changed during PostgreSQL recovery")
    # Keep startup blocked through the final directory rename and fsync.
    if finalize_keys is not None:
        finalize_keys()
        if bucket.listing() != actual:
            raise RuntimeError("S3 changed during key installation")
    # A numeric marker releases startup on PUT, before the final readback.
    # Publish only the bytes checked here, even if the archive changes later.
    with s3._file(root, "served").open("rb") as source:
        data = source.read(expected["served"]["size"] + 1)
    if hashlib.sha256(data).hexdigest() != expected["served"]["sha256"]:
        raise RuntimeError("Backup served marker changed during restore")
    bucket.request(status, "PUT", marker=data, headers=expected["served"]["headers"],
                   match=headers["etag"], content_md5=True)
    final = bucket.listing()
    if final.keys() != expected.keys() or any(final[k] != actual[k] for k in actual if k != "served"):
        raise RuntimeError("S3 changed at the end of recovery")
    _check(bucket, "served", final["served"], expected["served"])
