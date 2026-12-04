#!/usr/bin/env python3
"""Compare pgvector on main with native pdb.vector, without a search index."""

import argparse
import array
import hashlib
import json
import math
import platform
import random
import statistics
import struct
import sys
import tempfile
import uuid
from contextlib import ExitStack
from dataclasses import dataclass
from pathlib import Path

import psycopg  # pylint: disable=import-error
from psycopg import sql  # pylint: disable=import-error

DIMENSIONS = (128, 768, 1536)
OPERATORS = ("<->", "<=>", "<#>")
DEFAULT_ROWS = 100_000
DEFAULT_ITERATIONS = 100_000
DEFAULT_SAMPLES = 15
DEFAULT_WARMUPS = 3
DEFAULT_SEED = 0
TOP_K = 10
COPY_CHUNK_BYTES = 1024 * 1024
COPY_HEADER = b"PGCOPY\n\xff\r\n\0" + struct.pack("!ii", 0, 0)
COPY_TRAILER = struct.pack("!h", -1)
RELATIVE_TOLERANCE = 1e-5
ABSOLUTE_TOLERANCE = 1e-6


@dataclass
class Engine:
    """One source revision and its isolated PostgreSQL connection."""

    connection: psycopg.Connection
    typename: sql.Identifier
    schema: str
    reference: str
    label: str


def vector(dimensions, seed, purpose):
    """Generate deterministic single-precision values."""
    rng = random.Random(f"{seed}:{purpose}:{dimensions}")
    return array.array("f", (rng.uniform(-1, 1) for _ in range(dimensions)))


def literal(values):
    """Encode a query vector for the PostgreSQL input function."""
    return "[" + ",".join(map(str, values)) + "]"


def fixture(directory, dimensions, args):
    """Cache one checksummed binary COPY stream shared by both engines."""
    path = directory / f"vectors-{args.seed}-{args.rows}-{dimensions}.copy"
    manifest = path.with_suffix(".json")
    if not manifest.exists():
        rng = random.Random(f"{args.seed}:rows:{dimensions}")
        temporary = path.with_suffix(".partial")
        with temporary.open("wb") as output:
            output.write(COPY_HEADER)
            chunk = bytearray()
            for row_id in range(1, args.rows + 1):
                values = array.array(
                    "f", (rng.uniform(-1, 1) for _ in range(dimensions))
                )
                if sys.byteorder == "little":
                    values.byteswap()
                payload = struct.pack("!hh", dimensions, 0) + values.tobytes()
                chunk.extend(struct.pack("!hiii", 2, 4, row_id, len(payload)))
                chunk.extend(payload)
                if len(chunk) >= COPY_CHUNK_BYTES:
                    output.write(chunk)
                    chunk.clear()
            output.write(chunk)
            output.write(COPY_TRAILER)
        temporary.replace(path)
        with path.open("rb") as source:
            digest = hashlib.file_digest(source, "sha256").hexdigest()
        manifest.write_text(json.dumps({"sha256": digest}) + "\n")
    with path.open("rb") as source:
        digest = hashlib.file_digest(source, "sha256").hexdigest()
    if digest != json.loads(manifest.read_text())["sha256"]:
        raise ValueError(f"Fixture checksum mismatch: {path}")
    return path, digest


def initialize(engine, library):
    """Set identical execution options and install the timing helper."""
    conn, schema = engine.connection, engine.schema
    conn.execute("SET max_parallel_workers_per_gather = 0")
    conn.execute("SET jit = off")
    conn.execute("SET work_mem = '64MB'")
    conn.execute(
        sql.SQL("""
        CREATE FUNCTION pg_temp.distance_bench(regprocedure, anyelement, anyelement, bigint)
        RETURNS TABLE(ns_per_call double precision, distance double precision)
        AS {}, 'distance_bench' LANGUAGE c STRICT
    """).format(sql.Literal(str(library)))
    )

    conn.execute(sql.SQL("CREATE SCHEMA {}").format(sql.Identifier(schema)))


def load(engine, dimensions, path):
    """Load a fixture into a fresh table with no indexes."""
    conn, schema, typename = engine.connection, engine.schema, engine.typename
    table = sql.Identifier(schema, f"docs_{dimensions}")
    conn.execute(
        sql.SQL("CREATE TABLE {} (id integer, embedding {}({}))").format(
            table, typename, sql.Literal(dimensions)
        )
    )
    with (
        conn.cursor().copy(
            sql.SQL("COPY {} FROM STDIN (FORMAT BINARY)").format(table)
        ) as copy,
        path.open("rb") as source,
    ):
        while chunk := source.read(COPY_CHUNK_BYTES):
            copy.write(chunk)
    conn.execute(sql.SQL("VACUUM ANALYZE {}").format(table))
    count = conn.execute(sql.SQL("SELECT count(*) FROM {}").format(table)).fetchone()[0]
    indexes = conn.execute(
        "SELECT count(*) FROM pg_indexes WHERE schemaname = %s AND tablename = %s",
        (schema, f"docs_{dimensions}"),
    ).fetchone()[0]
    if indexes:
        raise ValueError("The scan benchmark must have no indexes")
    return count


def micro(engine, operator, dimensions, args):
    """Time actual SQL distance calls, including datum decoding."""
    conn, typename = engine.connection, engine.typename
    type_oid = conn.execute(
        "SELECT %s::regtype::oid", (typename.as_string(conn),)
    ).fetchone()[0]
    function = conn.execute(
        """
        SELECT oprcode::oid FROM pg_operator
        WHERE oprname = %s AND oprleft = %s AND oprright = %s
    """,
        (operator, type_oid, type_oid),
    ).fetchone()[0]
    return conn.execute(
        sql.SQL("""
        SELECT * FROM pg_temp.distance_bench(%s::oid::regprocedure, %s::{}, %s::{}, %s)
    """).format(typename, typename),
        (
            function,
            literal(vector(dimensions, args.seed, "query")),
            literal(vector(dimensions, args.seed, "rows")),
            args.iterations,
        ),
    ).fetchone()


def scan(engine, operator, dimensions, args):
    """Measure and validate a parameterized sequential scan and top-K sort."""
    conn, schema, typename = engine.connection, engine.schema, engine.typename
    query = sql.SQL("SELECT id FROM {} ORDER BY embedding {} %s::{} LIMIT {}").format(
        sql.Identifier(schema, f"docs_{dimensions}"),
        sql.SQL(operator),
        typename,
        sql.Literal(TOP_K),
    )
    parameters = (literal(vector(dimensions, args.seed, "query")),)
    plan = conn.execute(
        sql.SQL("EXPLAIN (ANALYZE, BUFFERS, TIMING OFF, FORMAT JSON) ") + query,
        parameters,
        prepare=True,
    ).fetchone()[0][0]
    nodes = []
    pending = [plan["Plan"]]
    while pending:
        node = pending.pop()
        nodes.append(node)
        pending.extend(node.get("Plans", []))
    scans = [node for node in nodes if node["Node Type"] == "Seq Scan"]
    if (
        len(scans) != 1
        or scans[0]["Actual Rows"] != args.rows
        or any(
            "Index" in node["Node Type"] or node["Node Type"] == "Custom Scan"
            for node in nodes
        )
    ):
        raise ValueError(
            f"Expected an unindexed sequential scan of {args.rows} rows: {plan}"
        )
    if (
        not any(node["Node Type"] == "Sort" for node in nodes)
        or plan["Plan"]["Node Type"] != "Limit"
    ):
        raise ValueError(f"Expected ORDER BY with LIMIT: {plan}")
    return plan, [row[0] for row in conn.execute(query, parameters, prepare=True)]


def summarize(samples):
    """Keep raw samples alongside their median and range."""
    return {
        "median": statistics.median(samples),
        "min": min(samples),
        "max": max(samples),
        "samples": samples,
    }


def environment(engine):
    """Record the source reference, server, extensions, and relevant settings."""
    conn, reference = engine.connection, engine.reference
    return {
        "ref": reference,
        "postgres": conn.execute("SELECT version()").fetchone()[0],
        "extensions": dict(
            conn.execute(
                "SELECT extname, extversion FROM pg_extension "
                "WHERE extname IN ('pg_search', 'vector')"
            )
        ),
        "settings": dict(
            conn.execute("""
            SELECT name, setting FROM pg_settings WHERE name IN (
                'max_parallel_workers_per_gather', 'jit', 'work_mem',
                'shared_buffers', 'shared_preload_libraries')
        """)
        ),
    }


def measure_micro(engines, operator, dimensions, args):
    """Alternate the engines and retain only post-warmup datum-call timings."""
    timings = [[], []]
    distances = [None, None]
    for sample in range(args.warmups + args.samples):
        for index in (0, 1) if sample % 2 == 0 else (1, 0):
            elapsed, distances[index] = micro(
                engines[index], operator, dimensions, args
            )
            if sample >= args.warmups:
                timings[index].append(elapsed)
    if not math.isclose(
        *distances, rel_tol=RELATIVE_TOLERANCE, abs_tol=ABSOLUTE_TOLERANCE
    ):
        raise ValueError(f"Distance mismatch at {dimensions} {operator}: {distances}")
    return [
        {"micro_ns": summarize(times), "distance": distance}
        for times, distance in zip(timings, distances)
    ]


def measure_scans(engines, operator, dimensions, args):
    """Alternate the engines, checking the scan plan and rankings on every sample."""
    timings = [[], []]
    plans = [None, None]
    for sample in range(args.warmups + args.samples):
        rankings = [None, None]
        for index in (0, 1) if sample % 2 == 0 else (1, 0):
            plan, rankings[index] = scan(engines[index], operator, dimensions, args)
            plans[index] = plan
            if sample >= args.warmups:
                timings[index].append(plan["Execution Time"])
        if rankings[0] != rankings[1]:
            raise ValueError(
                f"Top-{TOP_K} ranking mismatch at {dimensions} {operator}: {rankings}"
            )
    return [
        {"scan_ms": summarize(times), "plan": plan}
        for times, plan in zip(timings, plans)
    ], rankings[0]


def benchmark_case(engines, operator, dimensions, args):
    """Collect both benchmark layers for one operator and dimension count."""
    micros = measure_micro(engines, operator, dimensions, args)
    scans, ranking = measure_scans(engines, operator, dimensions, args)
    case = {"dimensions": dimensions, "operator": operator, "top_k_ids": ranking}
    for engine, micro_result, scan_result in zip(engines, micros, scans):
        case[engine.label] = micro_result | scan_result
    return case


def run(args):
    """Run the comparison in fresh schemas and clean up its tables afterwards."""
    args.library = args.library.resolve(strict=True)
    schema = f"vector_distance_{uuid.uuid4().hex}"
    with ExitStack() as stack:
        directory = args.data_dir or Path(
            stack.enter_context(tempfile.TemporaryDirectory())
        )
        directory.mkdir(parents=True, exist_ok=True)
        engines = [
            Engine(
                stack.enter_context(psycopg.connect(url, autocommit=True)),
                sql.Identifier(*typename),
                schema,
                reference,
                label,
            )
            for url, typename, reference, label in (
                (
                    args.baseline_url,
                    ("public", "vector"),
                    args.baseline_ref,
                    "baseline",
                ),
                (
                    args.candidate_url,
                    ("pdb", "vector"),
                    args.candidate_ref,
                    "candidate",
                ),
            )
        ]
        initialized = []
        try:
            for engine in engines:
                initialize(engine, args.library)
                initialized.append(engine)
            report = {
                "host": platform.platform(),
                "architecture": platform.machine(),
                "python": platform.python_version(),
                "psycopg": psycopg.__version__,
                "rows": args.rows,
                "iterations": args.iterations,
                "warmups": args.warmups,
                "samples": args.samples,
                "seed": args.seed,
                "baseline": environment(engines[0]),
                "candidate": environment(engines[1]),
                "fixtures": {},
                "cases": [],
            }
            for dimensions in DIMENSIONS:
                path, digest = fixture(directory, dimensions, args)
                report["fixtures"][dimensions] = digest
                for engine in engines:
                    if load(engine, dimensions, path) != args.rows:
                        raise ValueError("Loaded row count does not match fixture")
                print(
                    f"Loaded identical {args.rows:,}-row, {dimensions}-dimension fixtures",
                    flush=True,
                )
                for operator in OPERATORS:
                    case = benchmark_case(engines, operator, dimensions, args)
                    report["cases"].append(case)
                    args.output.write_text(json.dumps(report, indent=2) + "\n")
                    baseline, candidate = case["baseline"], case["candidate"]
                    print(
                        f"{dimensions:4} {operator}: micro {baseline['micro_ns']['median']:.1f} -> "
                        f"{candidate['micro_ns']['median']:.1f} ns; scan "
                        f"{baseline['scan_ms']['median']:.2f} -> "
                        f"{candidate['scan_ms']['median']:.2f} ms",
                        flush=True,
                    )
        finally:
            for engine in initialized:
                engine.connection.execute(
                    sql.SQL("DROP SCHEMA {} CASCADE").format(sql.Identifier(schema))
                )


def main():
    """Parse benchmark inputs and run the comparison."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-url", required=True)
    parser.add_argument("--candidate-url", required=True)
    parser.add_argument("--baseline-ref", required=True)
    parser.add_argument("--candidate-ref", required=True)
    parser.add_argument("--library", type=Path, required=True)
    parser.add_argument("--data-dir", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--rows", type=int, default=DEFAULT_ROWS)
    parser.add_argument("--iterations", type=int, default=DEFAULT_ITERATIONS)
    parser.add_argument("--samples", type=int, default=DEFAULT_SAMPLES)
    parser.add_argument("--warmups", type=int, default=DEFAULT_WARMUPS)
    parser.add_argument("--seed", type=int, default=DEFAULT_SEED)
    args = parser.parse_args()
    if (
        min(args.rows, args.iterations, args.samples, args.warmups) <= 0
        or args.rows < TOP_K
    ):
        parser.error("Use positive counts and at least TOP_K rows")
    run(args)


if __name__ == "__main__":
    main()
