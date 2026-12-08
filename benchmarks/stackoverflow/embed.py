"""Add embeddings to the Stack Overflow Parquet files and build the query vector fixture."""

import argparse
import base64
import html
import json
import os
import re
import struct
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from http.client import HTTPException
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import duckdb
import pyarrow as pa  # pylint: disable=import-error
import tomllib  # pylint: disable=wrong-import-order

DATASET = Path(__file__).resolve().parents[1] / "datasets/stackoverflow"
COPIED_TABLES = ("users", "badges")
TAG = re.compile(r"<[^>]+>")
WHITESPACE = re.compile(r"\s+")
QUERY_NAME = re.compile(r"[a-z][a-z0-9_]*")
RETRYABLE_STATUSES = {408, 409, 429}
# The API is behind Cloudflare, which adds its own 5xx codes (520 to 524) for a failed origin.
SERVER_ERROR = 500
RATE_LIMITED = 429
# The API also answers 429 when the account has no credits left. A retry cannot fix that.
NO_CREDITS = "insufficient_quota"
MAX_ATTEMPTS = 8
# A rate-limited request holds this lock until it succeeds. Without the lock, the other workers
# use the tokens that the request waits for, and a large request runs out of attempts.
RATE_LIMIT = threading.RLock()
# The benchmark harness splits a SQL file on ";" at a line end, so each line of the body ends
# in "--".
FIXTURE_FUNCTION = """\
CREATE FUNCTION bench_query_vector(query_name text) RETURNS vector
LANGUAGE plpgsql IMMUTABLE STRICT PARALLEL SAFE AS
$$ DECLARE result vector; --
BEGIN --
  SELECT embedding INTO STRICT result FROM bench_query_vectors WHERE name = query_name; --
  RETURN result; --
END $$;
"""


def post_text(row):
    """A post body is HTML. The model reads the title and the body as plain text."""
    body = html.unescape(TAG.sub(" ", row["body"] or ""))
    return f"{row['title'] or ''} {body}"


def comment_text(row):
    """A comment is Markdown, so a `<` in it is text and not a tag."""
    return row["text"] or ""


# The columns that hold the text of each embedded table, and how they become one text.
EMBEDDED_TABLES = {
    "stackoverflow_posts": (["title", "body"], post_text),
    "comments": (["text"], comment_text),
}


def clean(text, max_bytes):
    """Collapse whitespace and cap the UTF-8 size. A token is at least one byte."""
    text = WHITESPACE.sub(" ", text).strip()
    return text.encode()[:max_bytes].decode(errors="ignore")


def post_json(request, timeout):
    """Send the request, and retry it after a rate limit or a server or network failure."""
    with ExitStack() as rate_limited:
        for attempt in range(MAX_ATTEMPTS):
            last = attempt == MAX_ATTEMPTS - 1
            delay = 2**attempt
            with RATE_LIMIT:  # A rate-limited request goes first.
                pass
            try:
                with urlopen(request, timeout=timeout) as response:
                    return json.load(response)
            except HTTPError as error:
                detail = error.read().decode(errors="replace")[:500]
                retryable = (
                    error.code in RETRYABLE_STATUSES or error.code >= SERVER_ERROR
                ) and NO_CREDITS not in detail
                if last or not retryable:
                    raise RuntimeError(
                        f"Embedding request failed with HTTP {error.code}: {detail}"
                    ) from error
                try:
                    delay = float(error.headers.get("Retry-After") or delay)
                except ValueError:  # `Retry-After` can also be an HTTP date.
                    pass
                if error.code == RATE_LIMITED:
                    rate_limited.enter_context(RATE_LIMIT)
            # `urlopen` does not wrap a connection that closes while the response is read.
            except (OSError, HTTPException):
                if last:
                    raise
            time.sleep(min(delay, 60))
    raise RuntimeError("unreachable")


def request_embeddings(args, texts):
    """Return one little-endian float32 buffer per text, in the order of `texts`."""
    body = json.dumps(
        {
            "model": args.model,
            "input": texts,
            "dimensions": args.dimensions,
            "encoding_format": "base64",
        }
    ).encode()
    headers = {"Content-Type": "application/json"}
    if api_key := os.environ.get("OPENAI_API_KEY"):
        headers["Authorization"] = f"Bearer {api_key}"
    request = Request(f"{args.base_url.rstrip('/')}/embeddings", body, headers)
    vectors = [None] * len(texts)
    for item in post_json(request, args.timeout)["data"]:
        vector = item["embedding"]
        if isinstance(vector, str):
            vector = base64.b64decode(vector)
        else:
            vector = struct.pack(f"<{len(vector)}f", *vector)
        if len(vector) != 4 * args.dimensions:
            raise ValueError(
                f"Expected {args.dimensions} dimensions, got {len(vector) // 4}"
            )
        vectors[item["index"]] = vector
    if None in vectors:
        raise ValueError("The embedding response does not cover every input")
    return vectors


def embed(args, texts):
    """Embed the non-empty texts. An empty text gets no vector."""
    present = [index for index, text in enumerate(texts) if text]
    batches = [
        [texts[index] for index in present[start : start + args.batch_size]]
        for start in range(0, len(present), args.batch_size)
    ]
    vectors = [None] * len(texts)
    with ThreadPoolExecutor(args.concurrency) as pool:
        embedded = pool.map(lambda batch: request_embeddings(args, batch), batches)
        for index, vector in zip(present, (v for batch in embedded for v in batch)):
            vectors[index] = vector
    return vectors


def embedding_column(vectors, dimensions):
    """Build a `FLOAT[dimensions]` Arrow column, null where a row has no vector."""
    empty = bytes(4 * dimensions)
    values = pa.Array.from_buffers(
        pa.float32(),
        len(vectors) * dimensions,
        [None, pa.py_buffer(b"".join(vector or empty for vector in vectors))],
    )
    return pa.FixedSizeListArray.from_arrays(
        values, dimensions, mask=pa.array([vector is None for vector in vectors])
    )


def connect(*paths):
    """Open DuckDB. S3 paths use the credential chain, as in the benchmark harness."""
    db = duckdb.connect()
    if any(path.startswith("s3://") for path in paths):
        db.execute("INSTALL httpfs")
        db.execute("LOAD httpfs")
        db.execute(
            "CREATE OR REPLACE SECRET secret (TYPE s3, PROVIDER credential_chain)"
        )
    return db


def parquet_files(db, directory):
    """List the Parquet files of a table with their row counts."""
    return db.execute(
        "SELECT file_name, num_rows FROM parquet_file_metadata(?) ORDER BY file_name",
        [f"{directory}/*.parquet"],
    ).fetchall()


def exists(db, path):
    """Whether a file is already written. A rerun only does the work that is missing."""
    return db.execute("SELECT count(*) FROM glob(?)", [path]).fetchall()[0][0] > 0


def copy_to(db, source, target, file_format="PARQUET", params=None):
    """Write `source` to `target`, so that `target` exists only when it is whole."""
    # A stopped write must not leave a file that `exists` takes as finished. A local file gets
    # its name at the end. An S3 object appears only when its upload completes.
    options = f"FORMAT {file_format}"
    if "://" not in target:
        options += ", USE_TMP_FILE true"
    path = target.replace("'", "''")
    db.execute(f"COPY {source} TO '{path}' ({options})", params)


def embed_table(db, args, table):
    """Write each input file as shards of `args.shard_rows` rows with an `embedding` column."""
    columns, row_text = EMBEDDED_TABLES[table]
    for file_name, rows in parquet_files(db, f"{args.input}/{table}"):
        for part, start in enumerate(range(0, rows, args.shard_rows)):
            target = f"{args.output}/{table}/{Path(file_name).stem}_{part:04}.parquet"
            if exists(db, target):
                continue
            shard = db.sql(
                "SELECT * EXCLUDE (file_row_number) "
                "FROM read_parquet(?, file_row_number = true) "
                "WHERE file_row_number >= ? AND file_row_number < ?",
                params=[file_name, start, start + args.shard_rows],
            ).to_arrow_table()
            texts = [
                clean(row_text(row), args.max_bytes)
                for row in shard.select(columns).to_pylist()
            ]
            shard = shard.append_column(
                "embedding", embedding_column(embed(args, texts), args.dimensions)
            )
            db.register("shard", shard)
            copy_to(db, "shard", target)
            db.unregister("shard")
            print(f"  {target}: {shard.num_rows} rows", flush=True)


def copy_table(db, args, table):
    """Copy a table that has no embedding, so the output is a whole dataset."""
    for file_name, _ in parquet_files(db, f"{args.input}/{table}"):
        target = f"{args.output}/{table}/{Path(file_name).name}"
        if not exists(db, target):
            copy_to(db, "(SELECT * FROM read_parquet(?))", target, params=[file_name])


def embed_corpus(args):
    """Embed the posts and the comments, and record how in a manifest."""
    args.input, args.output = args.input.rstrip("/"), args.output.rstrip("/")
    db = connect(args.input, args.output)
    if "://" not in args.output:
        for table in (*EMBEDDED_TABLES, *COPIED_TABLES):
            Path(args.output, table).mkdir(parents=True, exist_ok=True)
    for table in COPIED_TABLES:
        copy_table(db, args, table)
    tables = {}
    for table in EMBEDDED_TABLES:
        print(f"Embedding '{table}'...", flush=True)
        embed_table(db, args, table)
        [(rows, vectors)] = db.execute(
            "SELECT count(*), count(embedding) FROM read_parquet(?)",
            [f"{args.output}/{table}/*.parquet"],
        ).fetchall()
        tables[table] = {"rows": rows, "vector_rows": vectors}
    manifest = {
        "source": args.input,
        "model": args.model,
        "dimensions": args.dimensions,
        "max_bytes": args.max_bytes,
        "tables": tables,
    }
    db.register("manifest", pa.Table.from_pylist([manifest]))
    copy_to(db, "manifest", f"{args.output}/manifest.json", file_format="JSON")
    print(json.dumps(manifest))


def write_query_fixture(args):
    """Embed the query texts and write the fixture that the vector queries read."""
    queries = tomllib.loads(args.texts.read_text(encoding="utf-8"))
    for name in queries:
        if not QUERY_NAME.fullmatch(name):
            raise ValueError(
                f"Query vector name is not a lower-case identifier: {name}"
            )
    vectors = embed(args, [clean(text, args.max_bytes) for text in queries.values()])
    rows = []
    for name, vector in zip(queries, vectors, strict=True):
        if vector is None:
            raise ValueError(f"Query text is empty: {name}")
        values = struct.unpack(f"<{args.dimensions}f", vector)
        literal = ",".join(format(value, ".9g") for value in values)
        rows.append(f"('{name}', '[{literal}]')")
    rows = ",\n".join(rows)
    args.output.write_text(
        f"-- Generated by benchmarks/stackoverflow/embed.py from {args.texts.name}.\n"
        f"-- Model: {args.model}, {args.dimensions} dimensions.\n"
        "DROP FUNCTION IF EXISTS bench_query_vector(text);\n"
        "DROP TABLE IF EXISTS bench_query_vectors;\n"
        "CREATE TABLE bench_query_vectors (\n"
        "    name text PRIMARY KEY,\n"
        f"    embedding vector({args.dimensions}) NOT NULL\n"
        ");\n"
        f"INSERT INTO bench_query_vectors VALUES\n{rows};\n"
        f"{FIXTURE_FUNCTION}",
        encoding="utf-8",
    )
    print(f"Wrote {len(queries)} query vectors to {args.output}")


def main():
    """Parse the command line and run the selected step."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--base-url",
        default=os.environ.get("OPENAI_BASE_URL", "https://api.openai.com/v1"),
        help="OpenAI-compatible API. The key comes from OPENAI_API_KEY.",
    )
    parser.add_argument("--model", default="text-embedding-3-small")
    parser.add_argument("--dimensions", type=int, default=1024)
    parser.add_argument(
        "--batch-size", type=int, default=256, help="Texts per request."
    )
    parser.add_argument("--concurrency", type=int, default=8, help="Parallel requests.")
    parser.add_argument(
        "--timeout", type=float, default=120, help="Seconds per request."
    )
    parser.add_argument(
        "--max-bytes",
        type=int,
        default=8000,
        help="UTF-8 size cap of an embedded text.",
    )
    commands = parser.add_subparsers(dest="command", required=True)
    corpus = commands.add_parser("corpus", help="Add an embedding column to a dataset.")
    corpus.add_argument(
        "--input", required=True, help="sampled/{size}/parquet to read."
    )
    corpus.add_argument(
        "--output", required=True, help="sampled/{size}/parquet to write."
    )
    corpus.add_argument(
        "--shard-rows", type=int, default=100_000, help="Rows per file."
    )
    corpus.set_defaults(run=embed_corpus)
    queries = commands.add_parser("queries", help="Write the query vector fixture.")
    queries.add_argument(
        "--texts", type=Path, default=DATASET / "query_fixtures/vector.toml"
    )
    queries.add_argument(
        "--output", type=Path, default=DATASET / "query_fixtures/vector.sql"
    )
    queries.set_defaults(run=write_query_fixture)
    args = parser.parse_args()
    args.run(args)


if __name__ == "__main__":
    main()
