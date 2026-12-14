"""Tune max_probe for tagged Stack Overflow benchmarks against published ground truth."""

import argparse
import json
import re
import subprocess
from pathlib import Path
from urllib.parse import urlsplit

import duckdb
import tomllib  # pylint: disable=wrong-import-order
from recall_workloads import (
    CORPUS,
    DATASET,
    fixture_file,
    profile_toml,
    psql,
    recall_queries,
    workload_fixtures,
    write_pdbench_inputs,
)

TIMED_RUNS = 10


def fixtures_for_snapshot(config, snapshot, queries):
    """Find the newest matching fixture for each workload on this heap."""
    heap = (snapshot.get("manifest") or {}).get("heap_id")
    if not heap:
        return {}
    dataset = urlsplit(config["s3_base_path"])
    prefix = f"{dataset.path.strip('/')}/ground-truth/{snapshot['size']}/"
    listing = json.loads(
        subprocess.check_output(
            [
                "aws",
                "s3api",
                "list-objects-v2",
                "--bucket",
                dataset.netloc,
                "--prefix",
                prefix,
                "--output",
                "json",
            ]
        )
    )
    manifests = sorted(
        (
            obj
            for obj in listing.get("Contents", [])
            if obj["Key"].endswith("/manifest.json")
        ),
        key=lambda obj: obj["LastModified"],
        reverse=True,
    )
    pending = {
        stem: fixture_file(query.source, DATASET) for stem, query in queries.items()
    }
    matches = {}
    for obj in manifests:
        source = f"s3://{dataset.netloc}/{obj['Key']}"
        manifest = json.loads(
            subprocess.check_output(
                ["aws", "s3", "cp", source, "-", "--only-show-errors"]
            )
        )
        if (
            manifest["heap_backup"] != heap
            or manifest["size"] != snapshot["size"]
            or manifest["dataset"] != snapshot["dataset"]
            or manifest["postgres_major"] != snapshot["pg_major"]
        ):
            continue
        for stem in pending.keys() & manifest["workloads"].keys():
            fixture = manifest["workloads"][stem]
            if fixture["sql"] == pending[stem] and fixture["k"] == queries[stem].k:
                matches[stem] = source, manifest
                del pending[stem]
        if not pending:
            break
    return matches


def download_fixtures(work, stem, source, manifest):
    """Download both Parquets and verify them against the published manifest."""
    root = work / stem
    files = workload_fixtures(root, stem, manifest["size"])
    prefix = source.rsplit("/", 1)[0]
    for kind, path in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        metadata = manifest["workloads"][stem][kind]
        subprocess.run(
            [
                "aws",
                "s3",
                "cp",
                f"{prefix}/{path.relative_to(work)}",
                str(path),
                "--only-show-errors",
            ],
            check=True,
        )
        if fixture_file(path, work) != metadata:
            raise ValueError(f"{source}: bad checksum or path for {path.name}")
    return root, duckdb.read_parquet(str(files["query_vectors"])).limit(1).fetchall()[
        0
    ][1]


def explain(url, query, vector):
    """Use the actual pdbench statement, session settings and query vector."""
    settings = query.settings | {"stackoverflow.qvec": json.dumps(vector)}
    statements = []
    for name, value in settings.items():
        escaped = value.replace("'", "''")
        statements.append(f"SET {name} = '{escaped}';")
    statements.append(f"EXPLAIN (VERBOSE) {query.sql}")
    return psql(url, "-c", "\n".join(statements))


def read_report(output, stem):
    """Read the latest pdbench search report for this workload."""
    return json.loads(max((output / stem).glob("*_search.json")).read_text())


def time_probe(command, output, stem, probe):
    """Measure and validate one fixed probe with fresh warm samples."""
    subprocess.run(
        [
            *command,
            "--runs-dir",
            str(output),
            "--probe",
            probe,
            "--set",
            f"search.runs={TIMED_RUNS}",
            "--explain-sample",
            "0",
        ],
        check=True,
    )
    [point] = read_report(output, stem)["data"]["variants"][stem]["points"]
    if point["value"] != probe or point["metrics"]["latency"]["samples"] != TIMED_RUNS:
        raise ValueError(f"{stem}: expected {TIMED_RUNS} samples at max_probe={probe}")
    return point["metrics"]


def time_operating_points(command, output, stem, name):
    """Convert confirmed fixed-recall timings to the benchmark publisher's format."""
    report = read_report(output, stem)
    selected_probes = report["data"]["variants"][stem]["targets"]
    measured, rows, timings = {}, [], []
    for target in report["config"]["search"]["sweep"]["targets"]:
        label = f"{name}@r{target * 100:.0f}"
        if str(target) not in selected_probes:
            rows.append(f"| `{label}` | Not reached | — | — |")
            continue
        probe = selected_probes[str(target)]["value"]
        if probe not in measured:
            measured[probe] = time_probe(
                command, output / "timings" / probe, stem, probe
            )
        point = measured[probe]
        recall, latency = point["recall"]["recall"], point["latency"]
        if recall < target:
            rows.append(f"| `{label}` | {probe} | {recall:.1%} (below target) | — |")
            continue
        rows.append(
            f"| `{label}` | {probe} | {recall:.2%} | {latency['mean_ms']:.2f} ms |"
        )
        timings.append(
            {
                "name": label,
                "unit": "mean ms",
                "value": latency["mean_ms"],
                "range": f"{recall:.2%} recall, max_probe={probe}",
                "extra": f"n={TIMED_RUNS}, p50={latency['p50_ms']:.3f} ms",
            }
        )
    return rows, timings


def diagnose(args, stem, query, root, vector):
    """Measure overlap with the published fixture under independent session settings."""
    output = args.output / "diagnostic"
    output.mkdir(exist_ok=True)
    files = workload_fixtures(root, stem, "20m")
    [(_, expected)] = duckdb.read_parquet(str(files["ground_truth"])).fetchall()
    cases = {
        "probe60": {"paradedb.vector_cluster_max_probe": "60"},
        "probe800": {"paradedb.vector_cluster_max_probe": "800"},
        "probe6400": {"paradedb.vector_cluster_max_probe": "6400"},
        "probe100000": {"paradedb.vector_cluster_max_probe": "100000"},
        "no-adaptive": {
            "paradedb.vector_cluster_max_probe": "100000",
            "paradedb.vector_adaptive_probing": "off",
        },
        "no-adaptive-flat-router": {
            "paradedb.vector_cluster_max_probe": "100000",
            "paradedb.vector_adaptive_probing": "off",
            "paradedb.vector_router_audit": "flat",
        },
        "full-precision": {
            "paradedb.vector_cluster_max_probe": "100000",
            "paradedb.vector_adaptive_probing": "off",
            "paradedb.vector_router_audit": "flat",
            "paradedb.max_scan_levels": "0",
        },
        "heap-exact": {
            "paradedb.enable_custom_scan": "off",
            "paradedb.enable_aggregate_custom_scan": "off",
            "enable_indexscan": "off",
            "enable_bitmapscan": "off",
        },
    }
    for label, overrides in cases.items():
        print(f"Running recall diagnostic {label}", flush=True)
        settings = query.settings | overrides | {
            "stackoverflow.qvec": json.dumps(vector), "statement_timeout": "6min",
            "paradedb.vector_stats": "on",
        }
        prefix = "\n".join(f"SET {name} = '{value}';" for name, value in settings.items())
        try:
            ids = psql(args.url, "-c", f"{prefix}\n{query.sql}").splitlines()
            hits = set(map(str, expected)) & set(ids)
            print(f"{label}: {len(hits)}/{len(expected)} expected IDs, {len(ids)} returned, first IDs {ids[:5]}", flush=True)
            (output / f"{label}.json").write_text(json.dumps({"ids": ids, "hits": len(hits), "expected": expected}, indent=2))
            plan = psql(args.url, "-c", f"{prefix}\nEXPLAIN (ANALYZE, VERBOSE, BUFFERS) {query.sql}")
            (output / f"{label}.explain.txt").write_text(plan)
        except subprocess.CalledProcessError as error:
            print(f"Diagnostic {label} failed with exit status {error.returncode}", flush=True)


def sweep_workload(args, stem, query, match, options):
    """Tune one query with an index-backed vector plan."""
    source, manifest = match
    root, vector = download_fixtures(args.work / "fixtures", stem, source, manifest)
    if stem == "top_k_vector_chunked" and manifest["size"] == "20m":
        diagnose(args, stem, query, root, vector)
        return [], []
    plan = explain(args.url, query, vector)
    (args.output / f"{stem}.explain.txt").write_text(plan)
    grouped = re.search(r"PgSearchScan:.*\bdistinct_by=", plan)
    if not grouped and not re.search(r"TopK Order By:.*<=> vector", plan):
        return [f"| `{query.name}` | No vector pushdown | — | — |"], []
    print(f"{stem}: ground truth from {source}", flush=True)
    assets, path = write_pdbench_inputs(
        args.work,
        stem,
        query,
        profile_toml(manifest, root, query, len(vector), options),
    )
    # Grouped scans lack the per-segment telemetry expected by pdbench's audit.
    audit = ["--explain-sample", "0"] if grouped else []
    command = [
        "pdbench",
        "search",
        "--url",
        args.url,
        "--config",
        str(path),
        "--assets-dir",
        str(assets),
        "--query",
        stem,
        "--no-compare",
        "--no-prewarm",
    ]
    subprocess.run(
        [*command, "--runs-dir", str(args.output), "--html", *audit], check=True
    )
    return time_operating_points(command, args.output, stem, query.name)


def remove_default_timings(path, queries):
    """Keep build and untagged query metrics for the shared benchmark publisher."""
    untuned = {
        name
        for query in queries.values()
        for name in (query.name, f"{query.name} (cold)")
    }
    results = [
        row for row in json.loads(path.read_text()) if row["name"] not in untuned
    ]
    path.write_text(json.dumps(results, indent=2) + "\n")
    return results


def sweep(args):
    """Run the same pdbench recall search used by the other vector suites."""
    queries = recall_queries(set(args.queries.splitlines()))
    if not queries:
        return
    timings = remove_default_timings(args.results, queries) if args.results else []
    snapshot = json.loads(args.snapshot_state.read_text())
    config = tomllib.loads((DATASET / "config.toml").read_text())
    matches = fixtures_for_snapshot(config, snapshot, queries)
    options = json.loads(
        psql(
            args.url,
            "-c",
            """
        SELECT json_object_agg(option_name, option_value)
        FROM pg_class, LATERAL pg_options_to_table(reloptions)
        WHERE oid = 'comments_idx'::regclass
    """,
        )
    )
    schema = (
        (DATASET / "create_tables.sql")
        .read_text()
        .split(f"CREATE TABLE {CORPUS} ", 1)[1]
    )
    assets = args.work / "assets/stackoverflow"
    assets.mkdir(parents=True, exist_ok=True)
    (assets / "create_table.sql").write_text(
        "CREATE TABLE {{ table }} " + schema.split("\n);", 1)[0] + "\n);\n"
    )
    args.output.mkdir(parents=True, exist_ok=True)
    summary = [
        f"### Stack Overflow recall ({snapshot['size']}, {snapshot['index']})",
        "",
        "| Workload / target | max_probe | Recall | Mean latency |",
        "|---|---:|---:|---:|",
    ]
    timeout_ms = config["indexes"][snapshot["index"]]["statement_timeout_ms"]
    for stem, query in queries.items():
        if stem not in matches:
            summary.append(
                f"| `{query.name}` | No ground truth for this heap and SQL | — | — |"
            )
            continue
        query = query._replace(
            settings={"statement_timeout": str(timeout_ms)} | query.settings
        )
        rows, points = sweep_workload(args, stem, query, matches[stem], options)
        summary.extend(rows)
        timings.extend(points)
    (args.output / "operating_points.md").write_text("\n".join(summary) + "\n")
    if args.results:
        args.results.write_text(json.dumps(timings, indent=2) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--snapshot-state", type=Path, required=True)
    parser.add_argument("--queries", required=True)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--results", type=Path)
    sweep(parser.parse_args())
