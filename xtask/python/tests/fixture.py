"""Exercise the backup CLI on disposable PostgreSQL and S3 services only."""
import os
from pathlib import Path
import secrets
import signal
import subprocess
import tempfile
import time
import unittest

XTASK = os.environ["CARNET_XTASK"]
PHOTO = "01/" + "aa" * 32


def docker_env():
    # Pass the same local Docker context to pg_dump, pg_restore and the
    # disposable restore services. Leave live database and bucket settings out.
    return {key: os.environ[key] for key in ("HOME", "PATH", "DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG")
            if key in os.environ}


def docker(*args, **kwargs):
    return subprocess.check_output(["docker", *args], timeout=60, **kwargs).decode().strip()


class Storage(unittest.TestCase):
    def service(self, port, *args):
        cid = docker("run", "-d", "--pull=never", "-p", f"127.0.0.1::{port}", *args)
        self.addCleanup(docker, "rm", "-fv", cid)
        address = docker("port", cid, str(port))
        self.assertRegex(address, r"^127\.0\.0\.1:\d+$")
        return cid, address

    def sql(self, query):
        return docker("exec", self.pg, "psql", "-XqAt", "-U", "postgres", "-v", "ON_ERROR_STOP=1", "-c", query)

    def request(self, name, body=b"", method="PUT"):
        subprocess.run(["curl", "-q", "--silent", "--show-error", "--fail", "--noproxy", "*",
                        "--max-time", "20", "--aws-sigv4", "aws:amz:us-east-1:s3",
                        "-u", f"{self.key}:{self.secret}", "-X", method, "--data-binary", "@-",
                        "-H", "Content-Type: application/octet-stream", "-H", "x-amz-meta-test: restored",
                        self.bucket + name], input=body, check=True)

    def setUp(self):
        self.server = Path(os.environ["CARNET_TEST_BINARY"])
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "backups"
        self.key = secrets.token_hex(12)
        self.secret = secrets.token_hex(24)
        self.pg, host = self.service(5432, "-e", f"POSTGRES_PASSWORD={self.secret}", "postgres:17")
        _, s3 = self.service(9000, "-e", f"RUSTFS_ACCESS_KEY={self.key}",
                             "-e", f"RUSTFS_SECRET_KEY={self.secret}", "rustfs/rustfs:latest", "/data")
        for _ in range(100):
            if (subprocess.run(["docker", "exec", self.pg, "pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
                               stdout=subprocess.DEVNULL).returncode == 0 and
                    subprocess.run(["curl", "-qfs", "--noproxy", "*", "--max-time", "2", f"http://{s3}/health"],
                                   stdout=subprocess.DEVNULL).returncode == 0):
                break
            time.sleep(.2)
        else:
            self.fail("disposable storage did not start")
        subprocess.run([self.server, "invite", "--data", self.root / "data"], check=True,
                       stdout=subprocess.DEVNULL, env={"PATH": os.environ["PATH"],
                       "CARNET_POSTGRES": f"postgres://postgres:{self.secret}@{host}/postgres?sslmode=disable"})
        self.sql(r"""INSERT INTO accounts(id,owner,created,seq) VALUES ('\x01',true,1,1);
            INSERT INTO records(account,seq,room,peer,span_start,span_end,bytes)
            VALUES ('\x01',1,'notes',1,0,1,'old note');""")
        self.bucket = f"http://{s3}/backup-test"
        self.request("")
        self.request("/notes/served", b"1700000000")
        self.request("/notes/" + PHOTO, b"photo bytes")
        self.request("/notes/gone/02", b"1700000000")
        self.request("/other/served", b"unrelated")
        # Use the matching PostgreSQL clients in the disposable source.
        for tool in ("psql", "pg_dump"):
            script = self.root / tool
            script.write_text(f'#!/bin/sh\nexec docker exec -i {self.pg} {tool} -U postgres "$@"\n')
            script.chmod(0o700)
        self.source = dict(PATH=str(self.root) + os.pathsep + os.environ["PATH"], PGDATABASE="postgres",
                           CARNET_S3=self.bucket + "/notes", CARNET_S3_ACCESS_KEY=self.key,
                           CARNET_S3_SECRET_KEY=self.secret)

    def cli(self, action, *args, failure=None):
        env = docker_env()
        if action == "capture":
            env.update(self.source)
        env.update(getattr(self, "offsite", {}))
        repo = [] if action == "list-offsite" else [self.repo]
        run = subprocess.run([XTASK, "backup", action, *repo, *args], env=env,
                             text=True, capture_output=True, timeout=180)
        if failure == "killed":
            self.assertEqual(run.returncode, -signal.SIGKILL, run.stderr)
            return
        self.assertEqual(run.returncode, 1 if failure else 0, run.stderr)
        if failure:
            self.assertRegex(run.stderr, failure)
        else:
            print(run.stdout.strip(), flush=True)
        return run.stdout
