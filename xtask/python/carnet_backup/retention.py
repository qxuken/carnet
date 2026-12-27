"""Retire local generations only after independent off-site verification."""
from collections.abc import Callable
from datetime import datetime, timezone
import os
from pathlib import Path
import re
import shutil
import stat
import uuid


GENERATION = re.compile(r"[0-9]{8}T[0-9]{6}Z-[a-f0-9]{32}")


def generation_time(name: str) -> datetime:
    if not GENERATION.fullmatch(name):
        raise ValueError("Invalid backup generation")
    return datetime.strptime(name.split("-")[0], "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)


def plan(current: str, earlier: list[str], keep: int, days: int) -> list[str]:
    """Plan oldest first. Inputs must already have passed verification.

    Count distinct generations only. Preserve ties because the random suffix
    doesn't establish capture order. A stalled job cannot age out history.
    """
    if keep < 2 or days < 1:
        raise ValueError("Retention requires at least two generations and one day")
    latest = generation_time(current)
    if latest > datetime.now(timezone.utc):
        raise ValueError("Cannot rotate with last-good dated in the future")
    copies = sorted((stamp, name) for name in set(earlier) if (stamp := generation_time(name)) < latest)
    if len(copies) < keep:
        return []
    boundary = copies[-(keep - 1)][0]  # last-good itself counts toward keep
    return [name for stamp, name in copies if stamp < boundary and (latest - stamp).days >= days]


def _unchanged(path, before):
    after = path.lstat()
    if not os.path.samestat(before, after) or before.st_ctime_ns != after.st_ctime_ns:
        raise ValueError(f"{path.name} changed during rotation")


def _retire(repo, name, before):
    # A crash during removal may leave a hidden directory. Make the
    # rename durable before deleting anything inside the generation.
    hidden = repo / f".retiring-{name}-{uuid.uuid4().hex}"
    fd = os.open(repo, os.O_RDONLY | os.O_DIRECTORY)
    try:
        (repo / name).rename(hidden)
        os.fsync(fd)
        if not os.path.samestat(before, hidden.lstat()):
            raise ValueError("Generation changed during rotation")
        shutil.rmtree(hidden)
        os.fsync(fd)
    finally:
        os.close(fd)


def rotate(repo: Path, verified: set[str], keep: int, days: int, apply: bool,
           read_archive: Callable) -> list[str]:
    """The caller holds the repository lock. Each verified name must have
    been restored off-site and compared with the corresponding local copy.
    """
    pointer = repo / "last-good"
    start = pointer.lstat()
    current = read_archive(repo)
    if current["generation"] not in verified:
        raise ValueError("Cannot rotate without off-site verification of last-good")
    latest = generation_time(current["generation"])

    # Verify every candidate and fallback before making any changes.
    earlier = {}
    for entry in repo.iterdir():
        name = entry.name
        if name not in verified or not GENERATION.fullmatch(name):
            continue
        before = entry.lstat()
        if not stat.S_ISDIR(before.st_mode) or generation_time(name) >= latest:
            continue
        if read_archive(repo, name)["source"] != current["source"]:
            raise ValueError("Cannot rotate across different backup sources")
        earlier[name] = before

    retired = plan(current["generation"], list(earlier), keep, days)
    # An external restore can change the repository without taking the
    # CLI's lock. Never act on a pointer or directory that was replaced.
    _unchanged(pointer, start)
    for name, before in earlier.items():
        _unchanged(repo / name, before)
    if apply is True:
        for name in retired:
            _unchanged(pointer, start)
            _unchanged(repo / name, earlier[name])
            _retire(repo, name, earlier[name])
    return retired
