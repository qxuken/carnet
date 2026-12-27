"""A standalone age archive per generation in a separate S3 Object Lock bucket.

Only the custodians need a private identity. The receipt anchors the exact
index version outside the writer. Restoration never uses the current object.
"""
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
from urllib.parse import quote, urlsplit
import uuid
import xml.etree.ElementTree as ET

from .offsite import _bucket
from .retention import GENERATION, generation_time
from .s3 import _Bucket, _key

_CHUNK = 16 * 1024 * 1024
_MEMBER = re.compile(r"manifest\.json|manifest\.sha256|postgres\.dump|objects/[a-f0-9]{64}|server-keys/(?:opaque|links)\.key")


def _require(ok, message):
    if not ok:
        raise ValueError(message)


def _vault():
    env = os.environ
    url = env.get("CARNET_VAULT_S3", "")
    parsed = urlsplit(url)
    _require(parsed.scheme == "https" or parsed.hostname in ("127.0.0.1", "localhost", "::1"),
             "Use a dedicated HTTPS CARNET_VAULT_S3 bucket")
    for location in (env.get("CARNET_S3", ""), env.get("RESTIC_REPOSITORY", "").removeprefix("s3:")):
        _require(_bucket(parsed) != _bucket(urlsplit(location)), "Use a separate immutable bucket")
    user = env.get("CARNET_VAULT_ACCESS_KEY")
    secret = env.get("CARNET_VAULT_SECRET_KEY")
    _require(user and secret and user not in (env.get("AWS_ACCESS_KEY_ID"), env.get("CARNET_S3_ACCESS_KEY"))
             and secret not in (env.get("AWS_SECRET_ACCESS_KEY"), env.get("CARNET_S3_SECRET_KEY")),
             "Use dedicated CARNET_VAULT_ACCESS_KEY and CARNET_VAULT_SECRET_KEY credentials")
    return _Bucket(url, user, secret, env.get("CARNET_VAULT_REGION", "us-east-1"),
                   env.get("CARNET_VAULT_VIRTUAL_HOST") in ("1", "true"), env.get("CARNET_VAULT_CA"))


def _xml(raw):
    try:
        return ET.fromstring(raw)
    except ET.ParseError as error:
        raise ValueError("Invalid vault retention response") from error


def _sum(data):
    return hashlib.sha256(data).hexdigest()


def _read(bucket, pin, minimum):
    version = pin["version"]
    _require(version and version != "null", "Missing immutable version ID")
    path = "/" + _key(bucket.prefix + pin["name"])
    query = "versionId=" + quote(version, safe="")
    data, headers = bucket.request(path + "?" + query)
    _require(headers.get("x-amz-version-id") == version and _sum(data) == pin["sha256"],
             "Vault version or checksum mismatch")
    if minimum is not None:
        retention = _xml(bucket.request(path + "?retention&" + query)[0])
        _require(retention.findtext("{*}Mode") == "COMPLIANCE", "Vault version lacks COMPLIANCE retention")
        until = retention.findtext("{*}RetainUntilDate", "")
        _require(datetime.fromisoformat(until.replace("Z", "+00:00")) >= minimum, "Vault retention too short")
    return data


def _put(bucket, path, name, minimum, data):
    digest = _sum(data)
    path.write_bytes(data)
    _require(_sum(path.read_bytes()) == digest, "Vault scratch file changed before upload")
    _, headers = bucket.request("/" + _key(bucket.prefix + name), "PUT", path,
                                {"content-type": "application/octet-stream"}, create=True, content_md5=True)
    pin = {"name": name, "version": headers.get("x-amz-version-id"), "sha256": digest}
    _read(bucket, pin, minimum)
    return pin


class _CheckedFile:
    """Check the exact bytes fed to age, including changes during capture."""
    def __init__(self, stream):
        self.stream = stream
        self.hash = hashlib.sha256()

    def read(self, size):
        data = self.stream.read(size)
        self.hash.update(data)
        return data


def _tar(root, files, dest):
    with dest, tarfile.open(fileobj=dest, mode="w|") as archive:
        for name, expected in files.items():
            path = root / name
            _require(_MEMBER.fullmatch(name) and stat.S_ISREG(path.lstat().st_mode), "Unexpected archive entry")
            with path.open("rb") as src:
                item = tarfile.TarInfo(name)
                item.size = os.fstat(src.fileno()).st_size
                stream = _CheckedFile(src)
                archive.addfile(item, stream)
                _require(stream.hash.hexdigest() == expected, "Archive changed during encryption")


def _encrypt(root, recipients, output, info, manifest):
    keys = [s.strip() for s in recipients.read_text().splitlines() if s.strip() and not s.startswith("#")]
    _require(len(set(keys)) >= 2 and all(re.fullmatch("age1[a-z0-9]{58}", k) for k in keys),
             "Supply at least two distinct native age public recipients")
    command = ["age", "--encrypt"]
    for key in keys:
        command.extend(["-r", key])
    files = {"manifest.json": manifest, "manifest.sha256": _sum(manifest.encode()),
             "postgres.dump": info["postgres"]["dump_sha256"]}
    files.update({"server-keys/" + k: v for k, v in info.get("keys", {}).items()})
    files.update({"objects/" + _sum(k.encode()): v["sha256"] for k, v in info["s3"].items()})
    # Pin each chunk directly from age before it reaches the scratch disk.
    # Feed stdin concurrently so neither pipe can fill and block the other.
    hashes = []
    with output.open("xb") as dest, subprocess.Popen(
        command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        env={"PATH": os.environ["PATH"]}
    ) as proc:
        with ThreadPoolExecutor(max_workers=1) as pool:
            source = pool.submit(_tar, root, files, proc.stdin)
            try:
                while block := proc.stdout.read(_CHUNK):
                    hashes.append(_sum(block))
                    dest.write(block)
                source.result()
            except BaseException:
                proc.kill()
                raise
        _require(proc.wait() == 0, "Could not encrypt with the supplied recipients")
    _require(hashes, "No ciphertext produced")
    return hashes


def _decrypt(ciphertext, identity, dest):
    # Authenticate the complete stream before unpacking. Accept only
    # Carnet's flat regular files, never archive ownership, links or modes.
    plain = ciphertext.with_suffix(".tar")
    result = subprocess.run(["age", "--decrypt", "-i", identity, "-o", plain, ciphertext],
                            stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    _require(result.returncode == 0, "Could not decrypt with this recovery identity")
    (dest / "objects").mkdir(parents=True)
    with tarfile.open(plain, "r:") as archive:
        for item in archive:
            _require(item.isfile() and _MEMBER.fullmatch(item.name), "Unexpected immutable archive entry")
            path = dest / item.name
            path.parent.mkdir(exist_ok=True)
            with archive.extractfile(item) as src, path.open("xb") as out:
                shutil.copyfileobj(src, out)


def seal(repo, info, args, verify, write, sync_dir):
    bucket = _vault()
    _require(not os.path.lexists(args.receipt), "Choose a new file for the independent receipt")
    _require(not args.receipt.resolve().is_relative_to(repo.resolve()), "Keep the receipt outside the repository")
    lock = _xml(bucket.request("?object-lock")[0])
    mode = lock.findtext("{*}Rule/{*}DefaultRetention/{*}Mode")
    _require(lock.findtext("{*}ObjectLockEnabled") == "Enabled" and mode == "COMPLIANCE",
             "Require bucket-default COMPLIANCE retention")
    minimum = datetime.now(timezone.utc) + timedelta(days=args.days)
    generation = info["generation"]
    root = repo / generation
    base = generation + "/" + uuid.uuid4().hex
    manifest = _sum((root / "manifest.json").read_bytes())
    # Establish a writable staging area next to the receipt before uploading
    # anything that will consume locked space.
    with (tempfile.TemporaryDirectory(dir=args.receipt.parent) as staging,
          tempfile.TemporaryDirectory(dir=repo) as folder):
        cipher = Path(folder) / "archive.age"
        hashes = _encrypt(root, args.recipients, cipher, info, manifest)
        _require(verify(root, generation, manifest) == info, "Local archive changed during encryption")
        parts = []
        with cipher.open("rb") as stream:
            part = Path(folder) / "part"
            for n, expected in enumerate(hashes):
                data = stream.read(_CHUNK)
                _require(_sum(data) == expected, "Vault ciphertext changed after encryption")
                parts.append(_put(bucket, part, f"{base}/{n:08d}", minimum, data))
            _require(not stream.read(1), "Extra ciphertext after encryption")
        index = json.dumps({"format": 1, "parts": parts, "manifest": manifest}).encode()
        pin = _put(bucket, Path(folder) / "index", base + "/index", minimum, index)
        # Publish a verified receipt without overwriting any existing receipt.
        staged = Path(staging) / "receipt"
        raw = (json.dumps(pin) + "\n").encode()
        write(staged, raw)
        _require(staged.read_bytes() == raw, "Vault receipt changed during publication")
        os.link(staged, args.receipt)
    sync_dir(args.receipt.parent)
    print(f"Immutable copy {generation} verified through {minimum.isoformat()}. Manifest SHA-256 {manifest}")


def retrieve(repo, args, verify, promote):
    bucket = _vault()
    recover = args.action == "unseal"
    minimum = None if recover else datetime.now(timezone.utc) + timedelta(days=args.days)
    pin = json.loads(args.receipt.read_bytes())
    _require(re.fullmatch(GENERATION.pattern + r"/[a-f0-9]{32}/index", pin["name"]), "Invalid vault receipt")
    generation = pin["name"].split("/")[0]
    generation_time(generation)
    base = pin["name"].rsplit("/", 1)[0]
    index = json.loads(_read(bucket, pin, minimum))
    _require(index["format"] == 1 and index["parts"], "Incomplete vault index")
    if args.expect_manifest:
        _require(index["manifest"] == args.expect_manifest, "Manifest differs from independent record")
    with tempfile.TemporaryDirectory(dir=repo) as folder:
        cipher = Path(folder) / "archive.age"
        with cipher.open("xb") as stream:
            for n, part in enumerate(index["parts"]):
                _require(part["name"] == f"{base}/{n:08d}", "Unexpected vault part")
                data = _read(bucket, part, minimum)
                if recover:
                    stream.write(data)
        if recover:
            stage = Path(folder) / "generation"
            _decrypt(cipher, args.identity, stage)
            verify(stage, generation, index["manifest"], sync=True)
            promote(repo, stage, generation, index["manifest"])
    return generation, index["manifest"]
