"""Tests for the Stack Overflow embedding script."""

import base64
import json
import shutil
import struct
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from typing import ClassVar

import duckdb
import embed

DIMENSIONS = 4


def fake_vector(text):
    """A vector that identifies its text, so a test can tell which row got which vector."""
    data = text.encode()
    return [float(len(data)), float(sum(data) % 251), float(data[0]), 1.0]


class Api(BaseHTTPRequestHandler):
    """An embeddings endpoint that records its inputs and can reject the next requests."""

    texts: ClassVar[list] = []
    failures = 0
    failure_status = 429
    # Requests whose connection closes in the middle of the response.
    drops = 0
    # The text of a request that is rate-limited once, and what happens while it waits.
    limited = None
    waiting = False
    served_while_waiting = 0

    def log_message(self, *_):
        """Keep the test output quiet."""

    def do_POST(self):  # pylint: disable=invalid-name
        """Answer one embeddings request."""
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if Api.drops:
            Api.drops -= 1
            self.send_response(200)
            self.send_header("Content-Length", "1000")
            self.end_headers()
            self.wfile.write(b'{"data": [')
            return
        if Api.failures:
            Api.failures -= 1
            self.send_response(Api.failure_status)
            self.send_header("Retry-After", "0")
            self.end_headers()
            return
        if Api.limited in body["input"]:
            Api.waiting = not Api.waiting
            if Api.waiting:
                self.send_response(429)
                self.send_header("Retry-After", "0.2")
                self.end_headers()
                return
        elif Api.waiting:
            Api.served_while_waiting += 1
        if Api.limited:
            # Longer than a worker needs to see the 429 and to hold back the other workers.
            time.sleep(0.02)
        Api.texts += body["input"]
        data = [
            {
                "index": index,
                "embedding": base64.b64encode(
                    struct.pack(f"<{DIMENSIONS}f", *fake_vector(text))
                ).decode(),
            }
            # Reversed, because the API does not promise the input order.
            for index, text in reversed(list(enumerate(body["input"])))
        ]
        payload = json.dumps({"data": data}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class EmbedTest(unittest.TestCase):
    """Run the script against a local endpoint."""

    def setUp(self):
        Api.texts, Api.failures, Api.failure_status, Api.drops = [], 0, 429, 0
        Api.limited, Api.waiting, Api.served_while_waiting = None, False, 0
        self.server = self.enterContext(ThreadingHTTPServer(("127.0.0.1", 0), Api))
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.shutdown)
        self.directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.directory)
        self.args = SimpleNamespace(
            base_url=f"http://127.0.0.1:{self.server.server_port}/v1",
            model="test",
            dimensions=DIMENSIONS,
            batch_size=2,
            concurrency=2,
            timeout=10,
            max_bytes=40,
        )

    def write_dataset(self):
        """Write a dataset with HTML, a missing title, an empty post and a `<` in a comment."""
        source = self.directory / "source"
        tables = {
            "stackoverflow_posts": """
                SELECT * FROM (VALUES
                    (1, 'Undo a commit', '<p>Use <code>git reset</code> &amp; push</p>'),
                    (2, NULL, '<p>An answer</p>'),
                    (3, NULL, '<br>'),
                    (4, 'A long title', repeat('x', 100)),
                    (5, 'Last', 'post')
                ) AS posts(id, title, body)""",
            "comments": "SELECT 7 AS id, 1 AS post_id, 'Use a List<String>' AS text",
            "users": "SELECT 9 AS id, 'someone' AS display_name",
            "badges": "SELECT 11 AS id, 9 AS user_id, 'Guru' AS name",
        }
        for table, query in tables.items():
            (source / table).mkdir(parents=True)
            duckdb.sql(
                f"COPY ({query}) TO '{source / table / 'data_0.parquet'}' (FORMAT PARQUET)"
            )
        return source

    def test_corpus_rows_get_the_vector_of_their_own_text(self):
        """Batches, shards and an unordered response must not mix up the rows."""
        self.args.input = str(self.write_dataset())
        self.args.output = str(self.directory / "embedded")
        self.args.shard_rows = 2
        Api.failures = 1

        embed.embed_corpus(self.args)

        expected = {
            1: "Undo a commit Use git reset & push",
            2: "An answer",
            3: None,
            4: "A long title " + "x" * 27,
            5: "Last post",
        }
        posts = duckdb.sql(
            f"SELECT id, embedding FROM read_parquet('{self.args.output}"
            "/stackoverflow_posts/*.parquet') ORDER BY id"
        ).fetchall()
        self.assertEqual(
            posts,
            [
                (post_id, text and fake_vector(text))
                for post_id, text in expected.items()
            ],
        )
        self.assertEqual(
            len(list(Path(self.args.output, "stackoverflow_posts").iterdir())), 3
        )
        comments = duckdb.sql(
            f"SELECT embedding FROM read_parquet('{self.args.output}/comments/*.parquet')"
        ).fetchall()
        self.assertEqual(comments, [(fake_vector("Use a List<String>"),)])
        for table in embed.COPIED_TABLES:
            self.assertTrue(Path(self.args.output, table, "data_0.parquet").exists())
        manifest = json.loads(
            Path(self.args.output, "manifest.json").read_text(encoding="utf-8")
        )
        self.assertEqual(
            manifest["tables"]["stackoverflow_posts"], {"rows": 5, "vector_rows": 4}
        )

        embedded = len(Api.texts)
        embed.embed_corpus(self.args)
        self.assertEqual(len(Api.texts), embedded, "a rerun embedded a finished shard")

    def test_rate_limited_request_goes_before_new_requests(self):
        """New requests would use the tokens that the rate-limited request waits for."""
        texts = [f"text {number}" for number in range(40)]
        Api.limited = texts[0]
        self.args.batch_size = 1
        self.args.concurrency = 4

        vectors = embed.embed(self.args, texts)

        self.assertEqual(
            vectors,
            [struct.pack(f"<{DIMENSIONS}f", *fake_vector(text)) for text in texts],
        )
        # A request that another worker had sent before the 429 arrived may still come in.
        self.assertLess(Api.served_while_waiting, self.args.concurrency)

    def test_cloudflare_server_error_is_retried(self):
        """The proxy in front of the API answers 520 for a failed origin, and a run takes hours."""
        Api.failures, Api.failure_status = 2, 520

        vectors = embed.embed(self.args, ["one text"])

        self.assertEqual(
            vectors, [struct.pack(f"<{DIMENSIONS}f", *fake_vector("one text"))]
        )

    def test_dropped_connection_is_retried(self):
        """A run takes days, and a connection can close before the whole response arrives."""
        Api.drops = 2

        vectors = embed.embed(self.args, ["one text"])

        self.assertEqual(
            vectors, [struct.pack(f"<{DIMENSIONS}f", *fake_vector("one text"))]
        )

    def test_query_fixture_keeps_float32_values(self):
        """The fixture is text, so the vector literal must give back the same floats."""
        self.args.texts = self.directory / "vector.toml"
        self.args.texts.write_text(
            'first_query = "How do I undo a commit?"\n', encoding="utf-8"
        )
        self.args.output = self.directory / "vector.sql"
        vector = [0.1, -2.5e-8, 1 / 3, 16777217.0]

        original = embed.request_embeddings
        embed.request_embeddings = lambda _, texts: [
            struct.pack(f"<{DIMENSIONS}f", *vector) for _ in texts
        ]
        self.addCleanup(setattr, embed, "request_embeddings", original)
        embed.write_query_fixture(self.args)

        fixture = self.args.output.read_text(encoding="utf-8")
        literal = fixture.split("('first_query', '")[1].split("')")[0]
        self.assertEqual(
            struct.pack(f"<{DIMENSIONS}f", *json.loads(literal)),
            struct.pack(f"<{DIMENSIONS}f", *vector),
        )
        self.assertIn(f"embedding pdb.vector({DIMENSIONS}) NOT NULL", fixture)


if __name__ == "__main__":
    unittest.main()
