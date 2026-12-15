"""Time the same Stack Overflow grouped query across worker and probe settings."""

import argparse
import json
import random
import statistics
import subprocess
from hashlib import sha256
from itertools import product
from pathlib import Path

import duckdb
import tomllib
from recall_sweep import download_fixtures, fixtures_for_snapshot
from recall_workloads import DATASET, psql, recall_queries, workload_fixtures

WORKLOAD = "top_k_vector_chunked"
WORKER_CAPS = (0, 8)
PROBES = (6,)
PRE_PATCH_ORDERED_TOP_100_SHA256 = (
    "e2c073459905e7a5d8b8258e1c742195e7c82b09bdf9e2f8b550a79f3cf2f0e8"
)
WARMUP_ROUNDS = 3
TIMED_ROUNDS = 20


def settings_sql(settings):
    """Render the session settings for a psql script."""
    return "\n".join(
        f"SET {name} = '{str(value).replace(chr(39), chr(39) * 2)}';"
        for name, value in settings.items()
    )


def case_sql(workers, probe):
    """Set the scheduler ceiling and search budget before planning."""
    return settings_sql(
        {
            "max_parallel_workers_per_gather": workers,
            "paradedb.vector_cluster_max_probe": probe,
        }
    )


def explain(url, settings, workers, probe, sql, options):
    """Capture a plan using the requested settings."""
    return psql(
        url, "-c", f"{settings}\n{case_sql(workers, probe)}\nEXPLAIN ({options}) {sql}"
    )


def measure(url, settings, sql, query_id, cases, expected):
    """Interleave warm queries and read server-side planning and execution timings."""
    rng = random.Random(42)
    statements = [settings, "SET pg_stat_statements.track_planning = on;"]
    for round_num in range(WARMUP_ROUNDS + TIMED_ROUNDS):
        rng.shuffle(cases)
        for workers, probe in cases:
            statements.extend(
                (
                    case_sql(workers, probe),
                    f"SELECT pg_stat_statements_reset(0, 0, {query_id}) AS reset_at\n\\gset",
                    sql,
                    f"""
                    SELECT '@' || json_build_array({round_num}, {workers}, {probe},
                        total_plan_time, total_exec_time, calls, rows)::text
                    FROM pg_stat_statements WHERE queryid = {query_id} AND toplevel;
                    """,
                )
            )
    output = subprocess.check_output(
        ["psql", url, "-XqAt", "-v", "ON_ERROR_STOP=1"],
        input="\n".join(statements),
        text=True,
    )
    samples = {case: [] for case in cases}
    ids = []
    for line in output.splitlines():
        if line.startswith("@"):
            round_num, workers, probe, plan, execution, calls, rows = json.loads(
                line[1:]
            )
            if calls != 1 or rows != len(ids):
                raise ValueError(
                    f"Unexpected pg_stat_statements row: {line}, {len(ids)=}"
                )
            if round_num >= WARMUP_ROUNDS:
                samples[workers, probe].append(
                    {
                        "plan_ms": plan,
                        "exec_ms": execution,
                        "total_ms": plan + execution,
                        "hits": len(expected.intersection(ids)),
                        "ids": ids,
                    }
                )
            ids = []
        elif line:
            ids.append(line)
    if ids or any(
        len(samples_by_case) != TIMED_ROUNDS for samples_by_case in samples.values()
    ):
        raise ValueError("Expected one complete sample per case and round")
    return samples


def summarize(samples, k, task_counts):
    """Report recall ranges and p50 server times for each case."""
    lines = [
        "| Worker cap | Tasks | Probe | Recall@K | p50 plan | p50 exec | p50 total |",
        "| ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for (workers, probe), rows in sorted(samples.items()):
        recalls = [row["hits"] / k for row in rows]
        plan = statistics.median(row["plan_ms"] for row in rows)
        execution = statistics.median(row["exec_ms"] for row in rows)
        total = statistics.median(row["total_ms"] for row in rows)
        lines.append(
            f"| {workers} | {task_counts[workers]} | {probe} | "
            f"{min(recalls):.0%}–{max(recalls):.0%} | "
            f"{plan:.3f} ms | {execution:.3f} ms | {total:.3f} ms |"
        )
    return "\n".join(lines) + "\n"


def run(args):
    """Match the restored heap to its published fixture before measuring."""
    args.output.mkdir(parents=True, exist_ok=True)
    snapshot = json.loads(args.snapshot_state.read_text())
    queries = recall_queries({WORKLOAD})
    query = queries[WORKLOAD]
    config = tomllib.loads((DATASET / "config.toml").read_text())
    source, manifest = fixtures_for_snapshot(config, snapshot, queries)[WORKLOAD]
    root, vector = download_fixtures(args.work, WORKLOAD, source, manifest)
    files = workload_fixtures(root, WORKLOAD, snapshot["size"])
    [(_, expected)] = duckdb.read_parquet(str(files["ground_truth"])).fetchall()
    expected = set(map(str, expected))
    if len(expected) != query.k:
        raise ValueError(f"Expected one fixture with {query.k} distinct IDs")

    vector_sql = f"'{json.dumps(vector)}'::vector"
    sql = query.sql.replace("current_setting('stackoverflow.qvec')::vector", vector_sql)
    settings = settings_sql(
        query.settings | {"statement_timeout": "120s", "paradedb.vector_stats": "off"}
    )
    caps = WORKER_CAPS
    global_workers = int(
        psql(
            args.url,
            "-c",
            "SELECT least(current_setting('max_worker_processes')::int, "
            "current_setting('max_parallel_workers')::int)",
        ).strip()
    )
    if global_workers < max(caps):
        raise ValueError(
            f"Expected at least {max(caps)} background workers: {global_workers}"
        )
    cases = list(product(caps, PROBES))
    task_counts = {}
    query_id = None
    for workers in caps:
        plan = explain(
            args.url, settings, workers, PROBES[0], sql, "VERBOSE, FORMAT JSON"
        )
        (args.output / f"plan-workers-{workers}.json").write_text(plan)
        task_counts[workers] = plan.count("PgSearchScan: table=comments,")
        if (
            task_counts[workers] != 1
            or "distinct_by=post_id" not in plan
            or "DistributedExec" in plan
        ):
            raise ValueError(
                f"Expected standalone serial distinct pushdown at worker cap {workers}"
            )
        [node] = json.loads(plan)
        query_id = node["Query Identifier"]

    samples = measure(args.url, settings, sql, query_id, cases, expected)
    summary = summarize(samples, query.k, task_counts)
    print(summary, flush=True)
    (args.output / "timings.md").write_text(summary)
    (args.output / "samples.json").write_text(
        json.dumps(
            {
                "fixture": source,
                "heap_backup": manifest["heap_backup"],
                "backend": args.backend,
                "tasks": task_counts,
                "samples": {f"{w}/{p}": rows for (w, p), rows in samples.items()},
            },
            indent=2,
        )
    )

    diagnostic_settings = settings + "\nSET paradedb.vector_stats = on;"
    for workers, probe in cases:
        plan = explain(
            args.url,
            diagnostic_settings,
            workers,
            probe,
            sql,
            "ANALYZE, VERBOSE, BUFFERS, TIMING ON",
        )
        (args.output / f"work-workers-{workers}-probe-{probe}.txt").write_text(plan)
        if (
            plan.count("PgSearchScan: table=comments,") != 1
            or "DistributedExec" in plan
            or "MPP Launch" in plan
        ):
            raise ValueError(
                f"Expected one task and no MPP launch at worker cap {workers}"
            )

    for case, rows in samples.items():
        for row in rows:
            digest = sha256("\n".join(row["ids"]).encode()).hexdigest()
            if len(row["ids"]) != query.k or digest != PRE_PATCH_ORDERED_TOP_100_SHA256:
                raise ValueError(
                    f"Ordered top {query.k} differs from the baseline at {case}: {digest}"
                )
    print(
        "Both worker caps returned the same ordered top 100 as the pre-patch benchmark.",
        flush=True,
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--snapshot-state", type=Path, required=True)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--backend", choices=("DataFusion", "MaxSim"), required=True)
    run(parser.parse_args())
