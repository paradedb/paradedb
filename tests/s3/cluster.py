# Copyright (c) 2026 ParadeDB, Inc.
# SPDX-License-Identifier: AGPL-3.0

"""Disposable PostgreSQL clusters and a versioned loopback S3 server."""

import base64
import contextlib
import hashlib
import json
import os
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

TIMEOUT = 30
BLOCK = 256 * 1024
BUCKET = "search-test"


def checksum(data):
    """Return a checksum in the format used by S3."""
    return base64.b64encode(hashlib.sha256(data).digest()).decode()


class Store(BaseHTTPRequestHandler):
    """Emulate the bucket, upload, and versioned read calls used by ParadeDB."""

    def log_message(self, *args):
        pass

    def answer(self, status, data=b"", **headers):
        """Send S3 response headers and omit the body for HEAD."""
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name.replace("_", "-"), value)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                self.wfile.write(data)

    def request_s3(self):
        """Record each request before applying injected failures."""
        store = self.server
        url = urlsplit(self.path)
        params = parse_qs(url.query, keep_blank_values=True)
        key = url.path
        version = params.get("versionId", [None])[0]
        byte_range = self.headers.get("Range")
        store.requests.append((self.command, key, version, byte_range))
        if store.offline or "AWS4-HMAC-SHA256" not in self.headers.get(
            "Authorization", ""
        ):
            return self.answer(403)
        if params.keys() & {
            "versions",
            "versioning",
            "publicAccessBlock",
            "encryption",
        }:
            return self._bucket(params)
        if self.command == "POST" and "uploads" in params:
            store.parts[key] = {}
            return self.answer(
                200,
                b"<InitiateMultipartUploadResult>"
                b"<UploadId>part-id</UploadId>"
                b"</InitiateMultipartUploadResult>",
            )
        if self.command == "DELETE" and "uploadId" in params:
            store.parts.pop(key, None)
            return self.answer(204)
        if self.command in ("PUT", "POST"):
            return self._upload(key, params)
        return self._read(key, version, byte_range)

    def _bucket(self, params):
        store = self.server
        if "versions" in params:
            listing = "".join(
                f"<Version><Key>{k.split('/', 2)[2]}</Key><VersionId>{v}</VersionId>"
                f"<Size>{len(data)}</Size></Version>"
                for k, (v, data) in store.objects.items()
            )
            return self.answer(
                200,
                (
                    "<ListVersionsResult><IsTruncated>false</IsTruncated>"
                    f"{listing}</ListVersionsResult>"
                ).encode(),
            )
        if "versioning" in params:
            if not store.versioned:
                return self.answer(
                    200,
                    b"<VersioningConfiguration>"
                    b"<Status>Suspended</Status>"
                    b"</VersioningConfiguration>",
                )
            return self.answer(
                200,
                b"<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>",
            )
        if "publicAccessBlock" in params:
            return self.answer(
                200,
                b"<PublicAccessBlockConfiguration>"
                b"<BlockPublicAcls>true</BlockPublicAcls>"
                b"<IgnorePublicAcls>true</IgnorePublicAcls>"
                b"<BlockPublicPolicy>true</BlockPublicPolicy>"
                b"<RestrictPublicBuckets>true</RestrictPublicBuckets>"
                b"</PublicAccessBlockConfiguration>",
            )
        return self.answer(
            200,
            b"<ServerSideEncryptionConfiguration>"
            b"<Rule>"
            b"<ApplyServerSideEncryptionByDefault>"
            b"<SSEAlgorithm>AES256</SSEAlgorithm>"
            b"</ApplyServerSideEncryptionByDefault>"
            b"</Rule>"
            b"</ServerSideEncryptionConfiguration>",
        )

    def _upload(self, key, params):
        store = self.server
        data = self.rfile.read(int(self.headers["Content-Length"]))
        if store.reject or (
            store.reject_after is not None and len(store.objects) >= store.reject_after
        ):
            return self.answer(403)
        if "partNumber" in params:
            store.parts[key][int(params["partNumber"][0])] = data
            return self.answer(200, ETag='"part"', x_amz_checksum_sha256=checksum(data))
        if self.headers.get("If-None-Match") != "*" or key in store.objects:
            return self.answer(412)
        multi = self.command == "POST"
        if multi:
            parts = [v for _, v in sorted(store.parts.pop(key).items())]
            store.sums[key] = (
                checksum(b"".join(hashlib.sha256(p).digest() for p in parts))
                + f"-{len(parts)}"
            )
            data = b"".join(parts)
        elif self.headers.get("x-amz-checksum-sha256") != checksum(data):
            return self.answer(400)
        version = f"v{len(store.objects)}"
        store.objects[key] = (version, data)
        body = (
            b'<CompleteMultipartUploadResult><ETag>"multi"</ETag></CompleteMultipartUploadResult>'
            if multi
            else b""
        )
        return self.answer(
            200,
            body,
            x_amz_version_id=store.version or version,
            ETag='"object"',
            x_amz_checksum_sha256=checksum(data),
        )

    def _read(self, key, version, byte_range):
        store = self.server
        if key not in store.objects or store.objects[key][0] != version:
            return self.answer(404)
        data = store.objects[key][1]
        headers = {
            "x_amz_version_id": version,
            "x_amz_checksum_sha256": store.sums[key]
            if key in store.sums
            else checksum(data),
        }
        if self.command == "HEAD":
            store.verifying.set()
            store.acknowledge.wait(TIMEOUT)
            return self.answer(200, data, **headers)
        if not byte_range or not byte_range.startswith("bytes="):
            return self.answer(400)
        first, last = map(int, byte_range[6:].split("-"))
        if first > last or last >= len(data):
            return self.answer(416)
        if store.pause_key is None or store.pause_key == key:
            store.reading.set()
            store.resume.wait(TIMEOUT)
        chunk = data[first : last + 1]
        if store.corrupt or store.transient:
            store.transient = False
            chunk = bytes([chunk[0] ^ 1]) + chunk[1:]
        store.downloaded += len(chunk)
        return self.answer(
            206,
            chunk,
            Content_Range=f"bytes {first}-{last}/{len(data)}",
            x_amz_version_id=version,
        )

    do_GET = do_HEAD = do_PUT = do_POST = do_DELETE = request_s3


class Cluster(contextlib.ExitStack):  # pylint: disable=too-many-instance-attributes
    """Allocate and release the server, credentials, and paths as a unit."""

    root: Path
    data: Path
    cache: Path
    bin: Path
    store: ThreadingHTTPServer
    env: dict
    profile: dict

    def __init__(self, budget="0", sweep="1s"):
        super().__init__()
        self.budget = budget
        self.sweep = sweep

    def __enter__(self):
        self.root = Path(self.enter_context(tempfile.TemporaryDirectory(dir="/tmp")))
        self.data = self.root / "data"
        self.cache = self.root / "cache"
        self.cache.mkdir(mode=0o700)
        self.bin = Path(
            subprocess.check_output(
                [os.environ["PG_CONFIG"], "--bindir"], text=True
            ).strip()
        )
        self.store = s = self.enter_context(
            ThreadingHTTPServer(("127.0.0.1", 0), Store)
        )
        s.objects, s.requests, s.parts, s.sums = {}, [], {}, {}
        s.offline = s.corrupt = s.reject = s.transient = False
        s.reject_after = s.pause_key = None
        s.version = None
        s.versioned = True
        s.downloaded = 0
        s.reading, s.resume = threading.Event(), threading.Event()
        s.resume.set()
        s.verifying, s.acknowledge = threading.Event(), threading.Event()
        s.acknowledge.set()
        threading.Thread(target=s.serve_forever, daemon=True).start()
        self.callback(s.shutdown)
        self.env = dict(
            os.environ,
            PGHOST=str(self.root),
            PGUSER="postgres",
            PGDATABASE="postgres",
            PGPORT="5432",
            AWS_ACCESS_KEY_ID="fixture",
            AWS_SECRET_ACCESS_KEY="fixture",
            AWS_EC2_METADATA_DISABLED="true",
            PGOPTIONS="-c statement_timeout=25000",
        )
        self.profile = {
            "bucket": BUCKET,
            "prefix": "primary",
            "region": "us-east-1",
            "endpoint": f"http://127.0.0.1:{s.server_port}",
        }
        self.run(
            "initdb", "-U", "postgres", "-D", self.data, "--no-locale", "-E", "UTF8"
        )
        with (self.data / "postgresql.conf").open("a") as conf:
            conf.write(f"""
listen_addresses = ''
unix_socket_directories = '{self.root}'
shared_preload_libraries = 'pg_search'
paradedb.s3_profiles = '{json.dumps({"test": self.profile})}'
paradedb.s3_cache_dir = '{self.cache}'
paradedb.s3_cache_size = '{self.budget}'
paradedb.mutable_sweep_interval = '{self.sweep}'
max_parallel_workers_per_gather = 0
max_prepared_transactions = 4
autovacuum = off
wal_keep_size = '128MB'
""")
        self.ctl("start")
        self.callback(self.stop)
        self.callback(s.resume.set)
        self.callback(s.acknowledge.set)
        self.sql("CREATE EXTENSION pg_search")
        return self

    def stop(self):
        """Crash the postmaster without a final checkpoint."""
        if (self.data / "postmaster.pid").exists():
            self.ctl("stop", "-m", "immediate")

    def run(self, name, *args, check=True):
        """Run a PostgreSQL command and include server logs on failure."""
        p = subprocess.run(
            [self.bin / name, *args],
            env=self.env,
            text=True,
            capture_output=True,
            check=False,
            timeout=TIMEOUT,
        )
        if check and p.returncode:
            log = self.root / "pg.log"
            raise AssertionError(
                p.stderr + (log.read_text()[-1600:] if log.exists() else "")
            )
        return p

    def ctl(self, *args):
        """Wait for pg_ctl to complete."""
        self.run("pg_ctl", "-D", self.data, "-l", self.root / "pg.log", "-w", *args)

    def client(self):
        """Keep a psql session open across synchronization points."""
        return subprocess.Popen(
            [self.bin / "psql", "-XqAt", "-v", "ON_ERROR_STOP=1"],
            env=self.env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

    def sql(self, sql, error=False):
        """Execute one command in a fresh session and return its output or expected error."""
        p = self.run(
            "psql", "-XqAt", "-v", "ON_ERROR_STOP=1", "-c", sql, check=not error
        )
        if error:
            if not p.returncode:
                raise AssertionError(f"unexpected success: {sql}")
            return p.stderr
        return p.stdout.strip()

    def create(self, rows=0, remote=True, mutable=0):
        """Create a corpus and its index, optionally loading rows first."""
        self.sql(
            "CREATE TABLE docs (id bigint PRIMARY KEY, body text, category text, note text)"
        )
        if rows:
            self.insert(1, rows)
        self.index(remote, mutable)

    def index(self, remote=True, mutable=0):
        """Build an index with automatic layer merging disabled."""
        profile = ", s3_profile='test'" if remote else ""
        self.sql(f"""CREATE INDEX idx ON docs USING paradedb (id, body, (category::pdb.literal))
                    WITH (mutable_segment_rows={mutable}, layer_sizes='0',
                          background_layer_sizes='0'{profile})""")

    def insert(self, first, last):
        """Insert the inclusive range of document IDs."""
        self.sql(f"""INSERT INTO docs SELECT i, 'match ' || md5(i::text), 'shoe', 'initial'
                     FROM generate_series({first},{last}) i""")

    def count(self, error=False):
        """Count matching documents through the search index."""
        return self.sql(
            "SELECT count(*) FROM docs WHERE body === 'match' AND category = 'shoe'",
            error,
        )

    def gets(self):
        """Return only range reads from the request log."""
        return [r for r in self.store.requests if r[0] == "GET" and r[3]]
