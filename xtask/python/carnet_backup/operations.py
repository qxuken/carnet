"""Capture and rehearse a dedicated Carnet PostgreSQL database and S3 prefix."""
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import tempfile
import uuid

from . import offsite as remote
from . import pg
from . import restore as replacement
from . import s3
from . import vault
from .alerts import monitor, StaleBackup


def require(ok, message):
    if not ok:
        raise ValueError(message)


def encode(obj):
    return (json.dumps(obj, sort_keys=True, separators=(",", ":")) + "\n").encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def directory(path):
    require(stat.S_ISDIR(path.lstat().st_mode), f"expected directory {path}")
    return {p.name for p in path.iterdir()}


def regular(path):
    require(stat.S_ISREG(path.lstat().st_mode), f"expected regular file {path}")


def checksum(path, *, sync=False):
    regular(path)
    h = hashlib.sha256()
    with path.open("rb") as stream:
        while chunk := stream.read(1024 * 1024):
            h.update(chunk)
        if sync:
            os.fsync(stream.fileno())
    return h.hexdigest()


def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def write(path, data):
    with path.open("xb") as out:
        out.write(data)
        out.flush()
        os.fsync(out.fileno())


KEYS = {"links.key": 32, "opaque.key": 128}


def copy_keys(src, dest):
    dest.mkdir(mode=0o700)
    sums = {}
    for name, size in KEYS.items():
        path = src / name
        if name == "opaque.key" and not os.path.lexists(path):
            continue
        regular(path)
        data = path.read_bytes()
        require(len(data) == size, f"Invalid server key length for {name}")
        write(dest / name, data)
        sums[name] = digest(data)
    sync_dir(dest)
    sync_dir(dest.parent)
    return sums


def verify_keys(keys, expected, *, sync=False):
    require(directory(keys) == set(expected) <= KEYS.keys() and "links.key" in expected,
            "unexpected or missing server keys")
    for name, value in expected.items():
        require(checksum(keys / name, sync=sync) == value and (keys / name).stat().st_size == KEYS[name],
                f"server key checksum mismatch for {name}")
    if sync:
        sync_dir(keys)


def verify(root, generation, expected=None, *, sync=False):
    entries = directory(root)

    def read_manifest(name):
        path = root / name
        regular(path)
        with path.open("rb") as stream:
            data = stream.read()
            if sync:
                os.fsync(stream.fileno())
        return data

    raw = read_manifest("manifest.json")
    require(read_manifest("manifest.sha256") == digest(raw).encode()
            and (expected is None or digest(raw) == expected), "manifest checksum mismatch")
    info = json.loads(raw)
    require(info["format"] == 1 and info["generation"] == generation, "wrong backup generation or format")
    if "keys" in info:
        entries.remove("server-keys")
        verify_keys(root / "server-keys", info["keys"], sync=sync)
    require(entries == {"manifest.json", "manifest.sha256", "postgres.dump", "objects"},
            "unexpected or missing archive entries")
    require(checksum(root / "postgres.dump", sync=sync) == info["postgres"]["dump_sha256"], "PostgreSQL dump checksum mismatch")
    objects = root / "objects"
    remaining = directory(objects)
    for key, item in info["s3"].items():
        name = digest(key.encode())
        require(name in remaining, f"missing S3 object {key}")
        remaining.remove(name)
        path = objects / name
        require(checksum(path, sync=sync) == item["sha256"] and path.stat().st_size == item["size"],
                f"S3 checksum mismatch for {key}")
    require(not remaining, "unexpected files in objects")
    require_keys(info)
    s3.check_accounts(info["postgres"], info["s3"])
    if sync:
        sync_dir(objects)
        sync_dir(root)
    return info


def read_archive(repo, generation=None):
    expected = None
    if generation is None:
        regular(repo / "last-good")
        pointer = json.loads((repo / "last-good").read_bytes())
        generation, expected = pointer["generation"], pointer["sha256"]
        require(re.fullmatch("[a-f0-9]{64}", expected), "invalid last-good checksum")
    require(re.fullmatch(r"[0-9]{8}T[0-9]{6}Z-[a-f0-9]{32}", generation), "invalid generation name")
    return verify(repo / generation, generation, expected)


def drill(root, info):
    pg.drill(root, info["postgres"])
    s3.drill(root, info["s3"])


def source_id():
    # Bind a repository to its endpoints without retaining connection settings.
    fields = ("PGHOST", "PGHOSTADDR", "PGPORT", "PGDATABASE", "PGSERVICE",
              "CARNET_S3", "CARNET_S3_REGION", "CARNET_S3_VIRTUAL_HOST")
    return digest(encode([os.getenv(key) for key in fields]))


def check_continuity(previous, records, objects):
    # Carnet's blob ids name immutable files. A complete round trip of a
    # damaged source would otherwise bless a changed or missing attachment.
    for key, item in previous["s3"].items():
        if key == "served" or key.startswith(("drop/", "gone/")):
            continue
        require(key in objects, f"missing attachment {key} since last-good")
        require(objects[key]["sha256"] == item["sha256"], f"changed attachment {key} since last-good")
    old = previous["postgres"]
    for account, seq in old["accounts"].items():
        require(records["accounts"].get(account, -1) >= seq, "missing account or PostgreSQL sequence rollback")
    # A room deleted through Carnet also gets a removal record. A lost
    # table row alone can leave valid SQL, triggers and counters.
    no_removal = old["tables"]["removed"] == records["tables"]["removed"]
    if no_removal:
        require(records["live_rooms"] >= old["live_rooms"], "lost live rooms without a recorded deletion")
    if old["accounts"] == records["accounts"]:
        for name in ("records", "bases"):
            before, after = old["tables"][name], records["tables"][name]
            if no_removal and name == "records":
                require(after["live"] >= before["live"], "lost live records without a recorded deletion")
            if before["rows"] == after["rows"]:
                require(before["payloads"] == after["payloads"], f"changed PostgreSQL {name} at unchanged sequence")
    pg.check_continuity(old, records)


def require_keys(info):
    if info["postgres"]["tables"]["passwords"]["rows"]:
        require("opaque.key" in info.get("keys", {}), "Password accounts require --server-data with opaque.key")


def promote(repo, stage, generation, expected):
    pending = repo / (".pointer-" + generation)
    pointer = encode({"generation": generation, "sha256": expected})
    try:
        write(pending, pointer)
        require(pending.read_bytes() == pointer, "Could not verify the new last-good pointer")
        stage.rename(repo / generation)
        sync_dir(repo)
        os.replace(pending, repo / "last-good")
        sync_dir(repo)
    finally:
        pending.unlink(missing_ok=True)


def backup(repo, args):
    if args.offsite:
        remote.settings(capture=True)
    entries = directory(repo)
    previous = None
    if "last-good" in entries:
        previous = read_archive(repo)
        require(args.offsite or not previous.get("offsite"), "This repository requires --offsite")
        require(previous["source"] == source_id(), "backup source differs from last-good")
    else:
        require(not any(not p.startswith(".") for p in entries),
                "last-good is missing in a nonempty repository. Inspect the retained generations first")
    generation = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ-") + uuid.uuid4().hex
    if previous:
        require(generation[:16] >= previous["generation"][:16], "Local clock is behind last-good")
    stage = repo / (".partial-" + generation)
    stage.mkdir(mode=0o700)
    try:
        records = pg.capture(stage)
        objects = s3.capture(stage)
        pg.check_source(records)
        s3.check_source(objects)
        s3.check_accounts(records, objects)
        if previous is not None:
            check_continuity(previous, records, objects)
        info = {"format": 1, "generation": generation, "postgres": records, "offsite": args.offsite,
                "source": source_id(), "s3": objects}
        if args.server_data:
            info["keys"] = copy_keys(args.server_data, stage / "server-keys")
        if previous and "opaque.key" in previous.get("keys", {}):
            require(previous["keys"]["opaque.key"] == info.get("keys", {}).get("opaque.key"),
                    "Missing or changed password key since last-good")
        require_keys(info)
        manifest = encode(info)
        expected = digest(manifest)
        write(stage / "manifest.json", manifest)
        write(stage / "manifest.sha256", expected.encode())
        info = verify(stage, generation, expected, sync=True)
        drill(stage, info)
        # A successful drill may have read bytes that changed on disk
        # afterwards. Keep suspect data out of the published generations.
        verify(stage, generation, expected)
        if args.offsite:
            remote.publish(stage, info, expected, verify, previous)
            verify(stage, generation, expected)
        promote(repo, stage, generation, expected)
        return info
    finally:
        if stage.exists():
            shutil.rmtree(stage)


def restore(repo, info, data):
    require_keys(info)
    root = repo / info["generation"]
    if "keys" not in info:
        require(data is None, "This generation has no saved server keys")
        replacement.restore(root, info)
        return
    require(data is not None and not os.path.lexists(data), "Choose a new --server-data directory for recovery")
    require(not data.resolve().is_relative_to(repo.resolve()), "Choose a server data directory outside the repository")
    with tempfile.TemporaryDirectory(dir=data.parent) as temp:
        staged = Path(temp) / "keys"
        require(copy_keys(root / "server-keys", staged) == info["keys"], "Server keys changed during recovery")
        def install():
            require(not os.path.lexists(data), "Server data destination changed during recovery")
            staged.rename(data)
            sync_dir(data.parent)
            verify_keys(data, info["keys"])

        replacement.restore(root, info, finalize_keys=install)


def download(repo, args):
    recover = args.action == "recover"
    if recover:
        require(not directory(repo), "Recover into an empty repository")
    snapshot = remote.select(args.generation)
    if args.expect_manifest:
        require(args.expect_manifest == snapshot.checksum, "Manifest differs from independent record")
    with tempfile.TemporaryDirectory(dir=repo) as temp:
        stage = Path(temp) / "download"
        info = remote.fetch(snapshot, stage, verify, sync=recover)
        require_keys(info)
        drill(stage, info)
        verify(stage, snapshot.generation, snapshot.checksum)
        if recover:
            promote(repo, stage, snapshot.generation, snapshot.checksum)
        return info


def freshness(generation, args):
    if args.max_age_hours is not None:
        stamp = datetime.strptime(generation.split("-")[0], "%Y%m%dT%H%M%SZ")
        age = datetime.now(timezone.utc) - stamp.replace(tzinfo=timezone.utc)
        if not 0 <= age.total_seconds() <= args.max_age_hours * 3600:
            raise StaleBackup(f"{generation} is stale or dated in the future")


def run(args):
    """Run a validated job with a single alert or heartbeat per operation."""
    previous_mask = os.umask(0o077)
    try:
        with monitor(args.action):
            _run(args)
    finally:
        os.umask(previous_mask)


def _run(args):
    repo, action = args.repository, args.action
    if action in ("seal", "check-seal"):
        require(1 <= args.days <= 36500, "Use 1 to 36500 days")
    if action == "list-offsite":
        names = sorted(remote.snapshots(), reverse=True)
        require(names, "No verified off-site snapshots")
        print(*names, sep="\n")
        return
    require(repo is not None, "supply a repository directory")
    if action in ("backup", "recover", "check-offsite", "unseal", "check-seal") and not repo.exists():
        repo.mkdir(mode=0o700)
        sync_dir(repo.parent)
    require(stat.S_ISDIR(repo.lstat().st_mode), "backup repository must be a real directory")
    fd = os.open(repo, os.O_RDONLY | os.O_DIRECTORY)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ValueError("another operation is using this repository") from None
        if action == "backup":
            info = backup(repo, args)
        elif action in ("unseal", "check-seal"):
            if action == "unseal":
                require(not directory(repo), "Unseal into an empty repository")
            generation, manifest = vault.retrieve(repo, args, verify, promote)
            freshness(generation, args)
            print(f"{action} passed for {generation}. Manifest SHA-256 {manifest}")
            return
        elif action in ("check-offsite", "recover"):
            info = download(repo, args)
        elif action == "rotate":
            require(args.keep >= 2 and args.days >= 1, "Keep at least two generations and one day")
            retired = remote.retention(repo, args, verify, read_archive)
            print("Removed" if args.apply else "Would remove", len(retired),
                  "off-site snapshot(s)" if args.remote else "local generation(s)", *retired)
            return
        else:
            require(action in ("verify", "drill", "restore", "seal"), "Unknown archive operation")
            info = read_archive(repo, args.generation)
            if args.expect_manifest:
                require(checksum(repo / info["generation"] / "manifest.json") == args.expect_manifest,
                        "Manifest differs from independent record")
            if action == "seal":
                freshness(info["generation"], args)
                vault.seal(repo, info, args, verify, write, sync_dir)
                return
            if action == "drill":
                drill(repo / info["generation"], info)
                require(read_archive(repo, args.generation) == info, "archive changed during restore")
            elif action == "restore":
                restore(repo, info, args.server_data)
        freshness(info["generation"], args)
        print(f"{action} passed for {info['generation']} "
              f"({len(info['postgres']['accounts'])} accounts, {len(info['s3'])} objects)")
    finally:
        os.close(fd)
