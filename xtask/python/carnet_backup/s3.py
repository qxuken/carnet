"""Capture the current contents of a Carnet prefix and rehearse a restore.

Capture is read-only. Drills write to a disposable bucket. The explicit
restore command uses conditional writes to an empty replacement prefix.
"""
import base64
import hashlib
import os
import re
import secrets
import subprocess
import time
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import quote, urlencode, urlsplit


def _metadata(name):
    return name in {"content-type", "content-encoding", "content-language", "content-disposition",
                    "cache-control", "expires"} or name.startswith("x-amz-meta-")


def _file(root, name):
    # Never interpret S3 keys or manifest entries as local paths.
    return root / "objects" / hashlib.sha256(name.encode()).hexdigest()


def _key(name):
    if not name or any(p in ("", ".", "..") for p in name.split("/")):
        raise ValueError("Unexpected S3 key in the Carnet prefix")
    return quote(name, safe="/")


def check_accounts(postgres: dict, objects: dict) -> None:
    """Reject mismatched stores, including on the first backup without a baseline."""
    for name, item in objects.items():
        folder, _, rest = name.partition("/")
        if folder in ("gone", "drop"):
            # The server ignores noncanonical or oversized deletion markers.
            account, sep, blob = rest.partition("/")
            if (not re.fullmatch(r"(?:[0-9a-f]{2})+", account) or not 1 <= item["size"] <= 20
                    or (folder == "gone" and sep)
                    or (folder == "drop" and not re.fullmatch(r"[0-9a-f]{64}", blob))):
                raise ValueError(f"Invalid Carnet removal marker {name}")
            if folder == "gone":
                continue
        elif rest and (re.fullmatch(r"[0-9a-fA-F]+", folder) or re.fullmatch(r"[0-9a-fA-F]{64}", rest)):
            account = folder
            # blobs::MAX includes the sealed file overhead. S3 deletes larger
            # files on sight, so a successful byte comparison alone is unsafe.
            if (not re.fullmatch(r"(?:[0-9a-f]{2})+", account)
                    or not re.fullmatch(r"[0-9a-f]{64}", rest)
                    or not 1 <= item["size"] <= 32 * 1024 * 1024 + 64):
                raise ValueError(f"Invalid Carnet attachment {name}")
        else:
            continue
        # As in blobs::strangers, a late PUT after deletion is legitimate.
        # A drop mark may also outlive its file after an interrupted sweep.
        if account not in postgres["accounts"] and "gone/" + account not in objects:
            raise ValueError(f"S3 object {name} has no PostgreSQL account or removal marker")


class _Bucket:
    def __init__(self, url, key, secret, region="us-east-1", virtual=False, ca=None):
        parts = urlsplit(url)
        bucket, _, prefix = parts.path.strip("/").partition("/")
        if (parts.scheme not in {"http", "https"} or not parts.hostname or parts.username is not None
                or parts.query or parts.fragment or not re.fullmatch(r"[a-zA-Z0-9_.-]+", bucket)):
            raise ValueError("Expected CARNET_S3=https://host/bucket[/prefix]")
        base = f"{parts.scheme}://{parts.netloc}/{bucket}"
        self.url = f"{parts.scheme}://{bucket}.{parts.netloc}" if virtual else base
        self.prefix = prefix + "/" if prefix else ""
        if not key or not secret or ":" in key or not (key + secret).isprintable():
            raise ValueError("Set the S3 access key and secret key")
        # curl reads credentials on stdin, never from the command line.
        user = (key + ":" + secret).replace("\\", "\\\\").replace('"', '\\"')
        self.config = f'user = "{user}"\n'.encode()
        self.options = ["--aws-sigv4", f"aws:amz:{region}:s3"]
        if ca:
            self.options += ["--cacert", ca]

    def request(self, suffix, method="GET", file=None, headers=None, *, create=False, match=None,
                content_md5=False, marker=None):
        args = ["curl", "-q", "--config", "-", "--noproxy", "*", "--silent", "--show-error",
                "--fail", "--http1.1", "--include", "--connect-timeout", "10", "--max-time", "300",
                "--max-filesize", str(40 * 1024 * 1024), *self.options, "-X", method]
        if file is not None or marker is not None:
            # Send the exact checked status bytes. Only nonsecret status
            # values can go on the command line, never an object body.
            if marker is not None:
                if file is not None or not re.fullmatch(rb"restoring-[0-9a-f]{48}|\s*[0-9]+\s*", marker):
                    raise ValueError("Invalid S3 status marker")
                body = marker.decode("ascii")
            else:
                body = "@" + str(file)
            args += ["--data-binary", body, "-H", "Expect:", "-H", "Content-Type:"]
            if content_md5:
                md5 = hashlib.md5(marker if marker is not None else file.read_bytes(), usedforsecurity=False)
                args += ["-H", "Content-MD5: " + base64.b64encode(md5.digest()).decode()]
        if create:
            args += ["-H", "If-None-Match: *"]
        if match is not None:
            if not re.fullmatch(r'"[!#-~]+"', match):
                raise ValueError("Invalid S3 restore marker ETag")
            args += ["-H", "If-Match: " + match]
        for name, value in (headers or {}).items():
            if not _metadata(name) or not re.fullmatch(r"[a-z0-9_.-]+", name) or not value.isprintable():
                raise ValueError("Unsupported S3 metadata")
            args.extend(["-H", name + ": " + value])
        response = subprocess.run([*args, "--url", self.url + suffix], input=self.config,
                                  stdout=subprocess.PIPE, check=True, timeout=310).stdout
        head, delim, body = response.partition(b"\r\n\r\n")
        status, *lines = head.decode("latin1").split("\r\n")
        if not delim or not re.match(r"HTTP/1\.[01] 200(?: |$)", status):
            raise RuntimeError(f"Unexpected S3 {method} response: {status}")
        fields = {}
        for line in lines:
            name, value = line.split(":", 1)
            name = name.lower()
            if name in fields and _metadata(name):
                raise ValueError("Duplicate S3 metadata")
            fields[name] = value.strip()
        return body, fields

    def listing(self):
        found, seen = {}, set()
        params = {"list-type": "2", "prefix": self.prefix}
        while True:
            body, _ = self.request("?" + urlencode(sorted(params.items()), quote_via=quote))
            try:
                page = ET.fromstring(body)
            except ET.ParseError as error:
                raise ValueError("Damaged S3 listing") from error
            entries = page.findall("{*}Contents")
            if (page.tag.split("}")[-1] != "ListBucketResult"
                    or page.findtext("{*}Prefix") != self.prefix
                    or page.findtext("{*}KeyCount") != str(len(entries))):
                raise ValueError("Incomplete S3 listing")
            for entry in entries:
                key = entry.findtext("{*}Key")
                etag = entry.findtext("{*}ETag")
                modified = entry.findtext("{*}LastModified")
                if not key or not key.startswith(self.prefix) or not etag or not modified:
                    raise ValueError("Incomplete S3 object details")
                name = key[len(self.prefix):]
                _key(name)
                if name in found:
                    raise ValueError(f"Duplicate key in S3 listing: {name}")
                found[name] = {"size": int(entry.findtext("{*}Size")), "etag": etag.strip('"'),
                               "modified": modified}
            token = page.findtext("{*}NextContinuationToken")
            truncated = page.findtext("{*}IsTruncated")
            if truncated == "false" and not token:
                return found
            if truncated != "true" or not token or token in seen or not entries:
                raise ValueError("Incomplete S3 pagination")
            seen.add(token)
            params["continuation-token"] = token

    def download(self, name, item, root=None):
        data, fields = self.request("/" + _key(self.prefix + name))
        if len(data) != item["size"] or fields.get("etag", "").strip('"') != item["etag"]:
            raise ValueError(f"S3 object changed while copying {name}")
        # Carnet's single-part PUTs normally have an MD5 ETag. KMS and
        # multipart objects use other tags. Always hash the archive with
        # SHA-256 and compare against the independent restore as well.
        if (fields.get("x-amz-server-side-encryption") in (None, "AES256")
                and re.fullmatch(r"[0-9a-fA-F]{32}", item["etag"])
                and hashlib.md5(data, usedforsecurity=False).hexdigest() != item["etag"].lower()):
            raise ValueError(f"S3 download checksum mismatch for {name}")
        if fields.get("x-amz-missing-meta", "0") != "0":
            raise ValueError(f"Unreadable S3 metadata for {name}")
        if name == "served" or name.startswith(("drop/", "gone/")):
            if not data.strip().isdigit() or int(data) > 2**64 - 1:
                raise ValueError(f"Invalid Carnet timestamp in {name} (possibly an incomplete migration)")
        if root is not None:
            with _file(root, name).open("xb") as out:
                out.write(data)
        return {"size": len(data), "sha256": hashlib.sha256(data).hexdigest(),
                "headers": {n: v for n, v in fields.items() if _metadata(n)},
                "version": fields.get("x-amz-version-id")}


def _source():
    env = os.environ
    return _Bucket(env.get("CARNET_S3", ""),
                   env.get("CARNET_S3_ACCESS_KEY") or env.get("AWS_ACCESS_KEY_ID"),
                   env.get("CARNET_S3_SECRET_KEY") or env.get("AWS_SECRET_ACCESS_KEY"),
                   env.get("CARNET_S3_REGION", "us-east-1"), env.get("CARNET_S3_VIRTUAL_HOST") in {"1", "true"},
                   env.get("CARNET_S3_CA"))


def check_source(expected: dict) -> None:
    snapshot = {name: {k: info[k] for k in ("size", "etag", "modified")} for name, info in expected.items()}
    if _source().listing() != snapshot:
        raise ValueError("S3 changed during backup. Stop writers and try again.")


def capture(root: Path) -> dict:
    """Recheck the listing with check_source after both stores have been copied."""
    bucket = _source()
    objects = bucket.listing()
    if "served" not in objects:
        raise ValueError("Missing served marker. Check the bucket and prefix.")
    (root / "objects").mkdir(mode=0o700)
    for name, item in objects.items():
        item.update(bucket.download(name, item, root))
    return objects


def _docker(*args):
    return subprocess.check_output(["docker", *args], text=True, timeout=60).strip()


def drill(root: Path, expected: dict) -> None:
    """Read every object back from a fresh RustFS, independent of the source."""
    if "served" not in expected:
        raise ValueError("Missing served marker in backup")
    user, password = secrets.token_hex(12), secrets.token_hex(24)
    container = _docker("run", "--pull=never", "-d", "-p", "127.0.0.1::9000",
                        "-e", f"RUSTFS_ACCESS_KEY={user}", "-e", f"RUSTFS_SECRET_KEY={password}",
                        "rustfs/rustfs:latest", "/data")
    try:
        address = _docker("port", container, "9000")
        if not re.fullmatch(r"127\.0\.0\.1:[0-9]+", address):
            raise RuntimeError("Unexpected Docker address")
        base = "http://" + address
        for _ in range(80):
            if subprocess.run(["curl", "-q", "--noproxy", "*", "-sf", "--max-time", "1",
                               base + "/health"], stdout=subprocess.DEVNULL, timeout=3).returncode == 0:
                break
            time.sleep(.25)
        else:
            raise RuntimeError("Disposable RustFS did not start")
        bucket = _Bucket(base + "/recovery", user, password)
        bucket.request("", "PUT")
        for name, info in expected.items():
            bucket.request("/" + _key(name), "PUT", _file(root, name), info["headers"])
        actual = bucket.listing()
        if actual.keys() != expected.keys():
            raise ValueError("Different S3 keys after restore")
        for name, item in actual.items():
            copy = bucket.download(name, item)
            if any(copy[k] != expected[name][k] for k in ("size", "sha256", "headers")):
                raise ValueError(f"Different bytes or metadata after restoring {name}")
    finally:
        _docker("rm", "-f", "-v", container)
