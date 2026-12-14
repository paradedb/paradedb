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


def summarize(run, stem):
    """Report pdbench's chosen operating points and measured median latencies."""
    results = run["data"]["variants"][stem]
    points = {point["value"]: point["metrics"] for point in results["points"]}
    for target in run["config"]["search"]["sweep"]["targets"]:
        label = f"`{stem}` R{target * 100:.0f}"
        selected = results["targets"].get(str(target))
        if selected is None:
            yield f"| {label} | Not reached | — | — |"
        else:
            value = selected["value"]
            p50 = points[value]["latency"]["p50_ms"]
            yield f"| {label} | {value} | {selected['recall']:.1%} | {p50:.2f} ms |"


def sweep_workload(args, stem, query, match, options):
    """Tune one query with an index-backed vector plan."""
    source, manifest = match
    root, vector = download_fixtures(args.work / "fixtures", stem, source, manifest)
    plan = explain(args.url, query, vector)
    (args.output / f"{stem}.explain.txt").write_text(plan)
    grouped = re.search(r"PgSearchScan:.*\bdistinct_by=", plan)
    if not grouped and not re.search(r"TopK Order By:.*<=> vector", plan):
        return [f"| `{stem}` | No vector pushdown | — | — |"]
    print(f"{stem}: ground truth from {source}", flush=True)
    assets, path = write_pdbench_inputs(
        args.work,
        stem,
        query,
        profile_toml(manifest, root, query, len(vector), options),
    )
    # Grouped scans lack the per-segment telemetry expected by pdbench's audit.
    audit = ["--explain-sample", "0"] if grouped else []
    subprocess.run(
        [
            "pdbench",
            "search",
            "--url",
            args.url,
            "--config",
            str(path),
            "--assets-dir",
            str(assets),
            "--runs-dir",
            str(args.output),
            "--query",
            stem,
            "--no-compare",
            "--no-prewarm",
            "--html",
            *audit,
        ],
        check=True,
    )
    report = max((args.output / stem).glob("*_search.json"))
    return list(summarize(json.loads(report.read_text()), stem))


def sweep(args):
    """Run the same pdbench recall search used by the other vector suites."""
    queries = recall_queries(set(args.queries.splitlines()))
    if not queries:
        return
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
        "| Workload / target | max_probe | Recall | p50 |",
        "|---|---:|---:|---:|",
    ]
    timeout_ms = config["indexes"][snapshot["index"]]["statement_timeout_ms"]
    for stem, query in queries.items():
        if stem not in matches:
            summary.append(
                f"| `{stem}` | No ground truth for this heap and SQL | — | — |"
            )
            continue
        query = query._replace(
            settings={"statement_timeout": str(timeout_ms)} | query.settings
        )
        summary.extend(sweep_workload(args, stem, query, matches[stem], options))
    (args.output / "operating_points.md").write_text("\n".join(summary) + "\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--snapshot-state", type=Path, required=True)
    parser.add_argument("--queries", required=True)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    sweep(parser.parse_args())
