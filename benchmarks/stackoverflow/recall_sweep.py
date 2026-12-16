"""Tune max_probe for tagged Stack Overflow benchmarks against published ground truth."""

import argparse
import json
import math
import re
import shutil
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
    listing = json.loads(
        subprocess.check_output(
            [
                "aws",
                "s3api",
                "list-objects-v2",
                "--bucket",
                dataset.netloc,
                "--prefix",
                f"{dataset.path.strip('/')}/ground-truth/{snapshot['size']}/",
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
        stem: fixture_file(query.fixture_source, DATASET)
        for stem, query in queries.items()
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
        for stem in list(pending):
            query = queries[stem]
            fixture = manifest["workloads"].get(query.fixture_stem)
            if (
                fixture
                and fixture["sql"] == pending[stem]
                and fixture["k"] == query.k
                and fixture["vector"] == query.vector_name
            ):
                matches[stem] = source, manifest
                del pending[stem]
        if not pending:
            break
    return matches


def download_fixtures(work, stem, fixture_stem, source, manifest):
    """Download both Parquets and verify them against the published manifest."""
    root = work / fixture_stem
    files = workload_fixtures(root, fixture_stem, manifest["size"])
    prefix = source.rsplit("/", 1)[0]
    for kind, path in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        metadata = manifest["workloads"][fixture_stem][kind]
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
    if fixture_stem != stem:
        target = workload_fixtures(root, stem, manifest["size"])
        shutil.copyfile(files["ground_truth"], target["ground_truth"])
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
    variant = report["data"]["variants"][stem]
    variant["points"].sort(
        key=lambda point: (point["metrics"]["latency"]["p50_ms"], int(point["value"])),
    )
    measured, rows, timings = {}, [], []
    for target in report["config"]["search"]["sweep"]["targets"]:
        label = f"{name}@r{target * 100:.0f}"
        if str(target) not in variant["targets"]:
            rows.append(f"| `{label}` | Not reached | — | — |")
            continue
        for candidate in variant["points"]:
            recall = candidate["metrics"]["recall"]["recall"]
            if recall < target and not math.isclose(recall, target):
                continue
            probe = candidate["value"]
            if probe not in measured:
                measured[probe] = time_probe(
                    command, output / "timings" / probe, stem, probe
                )
            recall = measured[probe]["recall"]["recall"]
            if recall >= target or math.isclose(recall, target):
                break
        else:
            rows.append(f"| `{label}` | Below target on repeat | — | — |")
            continue
        latency = measured[probe]["latency"]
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


def sweep_workload(args, stem, query, match, options):
    """Tune one query with an index-backed vector plan."""
    source, manifest = match
    root, vector = download_fixtures(
        args.work / "fixtures", stem, query.fixture_stem, source, manifest
    )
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
    # Grouped plans can lack the stage timings required by pdbench's audit.
    audit = (
        ["--explain-sample", "0"]
        if grouped or re.search(r"\b(?:HashAggregate|GroupAggregate)\b", plan)
        else []
    )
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
