"""Encrypted, independently readable generations in a dedicated Restic repository."""
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from urllib.parse import unquote, urlsplit

from .retention import GENERATION, generation_time, plan, rotate

_READY = "carnet-ready-v1"
_PENDING = "carnet-upload-v1"
_HEX = re.compile("[0-9a-f]{64}")


@dataclass(frozen=True)
class Snapshot:
    id: str
    tree: str
    generation: str
    checksum: str


def _bucket(url):
    port = url.port if url.port is not None else {"http": 80, "https": 443}.get(url.scheme)
    return (url.hostname or "").rstrip("."), port, unquote(url.path).strip("/").split("/")[0]


def settings(*, capture=False):
    # Require a separate, explicitly configured destination. Avoid writing
    # to a relative path inside the very generation being backed up.
    location = os.getenv("RESTIC_REPOSITORY", "")
    url = urlsplit(location.removeprefix("s3:"))
    if (not location.startswith("s3:") or not url.hostname or url.username or url.query or url.fragment
            or not url.path.strip("/") or not (url.scheme == "https" or
                (url.scheme == "http" and url.hostname in ("localhost", "127.0.0.1", "::1")))):
        raise ValueError("Set RESTIC_REPOSITORY to s3:https://host/dedicated-bucket")
    if not Path(os.getenv("RESTIC_PASSWORD_FILE", "")).is_absolute():
        raise ValueError("Set RESTIC_PASSWORD_FILE to an absolute path outside the archive")
    if capture:
        live = urlsplit(os.getenv("CARNET_S3", ""))
        if not os.getenv("CARNET_S3_ACCESS_KEY") or not os.getenv("CARNET_S3_SECRET_KEY"):
            raise ValueError("Supply separate CARNET_S3 credentials for the live bucket")
        # Capture reads both stores. Avoid falling back to an ambient cloud
        # profile that may be the server's own identity. Independent access
        # policies still need to be enforced by the storage provider.
        if not os.getenv("AWS_ACCESS_KEY_ID") or not os.getenv("AWS_SECRET_ACCESS_KEY"):
            raise ValueError("Supply explicit AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY for off-site capture")
        if (os.environ["AWS_ACCESS_KEY_ID"] == os.environ["CARNET_S3_ACCESS_KEY"]
                or os.environ["AWS_SECRET_ACCESS_KEY"] == os.environ["CARNET_S3_SECRET_KEY"]):
            raise ValueError("Use different credentials for the live and off-site buckets")
        if _bucket(url) == _bucket(live):
            raise ValueError("Use a separate off-site bucket")


def _run(*args, cwd=None):
    settings()
    # Do not expose webhook credentials, source settings or database passwords.
    env = {k: v for k, v in os.environ.items()
           if k.startswith("AWS_") or k in ("HOME", "PATH", "RESTIC_REPOSITORY", "RESTIC_PASSWORD_FILE",
                                             "RESTIC_CACERT", "SSL_CERT_FILE", "SSL_CERT_DIR")}
    result = subprocess.run(["restic", "--no-cache", "--json", *args], cwd=cwd, env=env,
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    if result.returncode:
        raise RuntimeError(f"Off-site {args[0]} failed (Restic exit {result.returncode}). Check storage and access.")
    return result.stdout


def snapshots(generation=None):
    items = {}
    for row in json.loads(_run("snapshots", "--tag", _READY)):
        tags = row["tags"]
        # An explicit rescue remains possible if unrelated generations
        # have ambiguous tags. Never guess between two matches.
        if generation is not None and generation not in tags:
            continue
        names = [t for t in tags if GENERATION.fullmatch(t)]
        sums = [t for t in tags if _HEX.fullmatch(t)]
        if (len(names) != 1 or len(sums) != 1 or names[0] in items or _READY not in tags
                or not _HEX.fullmatch(row["id"]) or not _HEX.fullmatch(row["tree"])):
            raise ValueError("Ambiguous or invalid off-site snapshot")
        generation_time(names[0])  # Reject impossible dates before choosing the latest.
        items[names[0]] = Snapshot(row["id"], row["tree"], names[0], sums[0])
    return items


def select(generation):
    items = snapshots(generation)
    if not items:
        raise ValueError("No verified off-site Carnet snapshots")
    if generation is None:
        generation = max(items)
        latest = generation_time(generation)
        if sum(generation_time(n) == latest for n in items) > 1:
            raise ValueError("Tied off-site timestamps. Select --generation explicitly")
    if generation not in items:
        raise ValueError("Requested generation is not verified off-site")
    return items[generation]


def fetch(snapshot, dest, verify, *, sync=False):
    _run("restore", snapshot.id, "--verify", "--target", str(dest))
    return verify(dest, snapshot.generation, snapshot.checksum, sync=sync)


def publish(root, info, checksum, verify, previous):
    """Only add the ready tag after a clean download of this exact snapshot."""
    name = info["generation"]
    known = snapshots()
    if previous and previous.get("offsite") and not known:
        raise ValueError("Off-site history is missing. Check the Restic destination")
    if known:
        if previous is None or max(known) != previous["generation"]:
            raise ValueError("Off-site history diverged. Inspect or recover the latest verified generation first")
        with tempfile.TemporaryDirectory(dir=root.parent) as temp:
            if fetch(known[max(known)], Path(temp), verify) != previous:
                raise ValueError("Off-site last-good does not match the local archive")
    if known and generation_time(name) <= generation_time(max(known)):
        raise ValueError("Cannot advance off-site backup to an earlier or tied generation")
    output = _run("backup", "--force", "--tag", f"{_PENDING},{name},{checksum}", ".", cwd=root)
    summary = json.loads(output.splitlines()[-1])
    short = summary["snapshot_id"]
    if not re.fullmatch("[0-9a-f]{8,64}", short):
        raise ValueError("Missing Restic snapshot ID")
    rows = json.loads(_run("snapshots", short))
    if len(rows) != 1 or not rows[0]["id"].startswith(short) or not _HEX.fullmatch(rows[0]["id"]):
        raise ValueError("Cannot identify uploaded snapshot")
    pending = Snapshot(rows[0]["id"], rows[0]["tree"], name, checksum)
    with tempfile.TemporaryDirectory(dir=root.parent) as temp:
        if fetch(pending, Path(temp), verify) != info:
            raise ValueError("Off-site copy differs from local generation")
    _run("tag", "--add", _READY, "--remove", _PENDING, pending.id)
    ready = snapshots().get(name)
    if not ready or ready.tree != pending.tree or ready.checksum != checksum:
        raise RuntimeError("Off-site snapshot publication was not confirmed")


def retention(repo, args, verify, read_archive):
    current = read_archive(repo)
    items = snapshots()
    name = current["generation"]
    if not items or max(items) != name:
        raise ValueError("Rotation requires matching local and off-site last-good generations")
    verified = set()
    for generation, snapshot in items.items():
        local = (repo / generation).exists()
        if not local and not args.remote:
            continue
        with tempfile.TemporaryDirectory(dir=repo) as temp:
            remote = fetch(snapshot, Path(temp), verify)
            if remote["source"] != current["source"] or (local and read_archive(repo, generation) != remote):
                raise ValueError("Rotation refused because the archive or source differs")
        verified.add(generation)
    if not args.remote:
        if args.apply and (snapshots() != items or read_archive(repo) != current):
            raise RuntimeError("Local or off-site backups changed during rotation")
        return rotate(repo, verified, args.keep, args.days, args.apply, read_archive)
    retired = plan(name, list(verified), args.keep, args.days)
    if retired and args.apply:
        if snapshots() != items or read_archive(repo) != current:
            raise RuntimeError("Local or off-site backups changed during rotation")
        # Forget only explicit, verified snapshot IDs. Repacking the backend
        # is a separate maintenance task with independent safety requirements.
        _run("forget", *(items[n].id for n in retired))
    return retired
