"""Generate pdbench fixtures for Stack Overflow SQL files marked with @recall."""

import argparse
import json
import subprocess
from pathlib import Path
from shutil import copyfile

import duckdb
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

QUERY_ID = 0
EXACT_PLAN_SETTINGS = {
    "paradedb.enable_join_custom_scan": "off",
    "enable_nestloop": "off",
}


def export_workload(args, manifest, stem, query, vector):
    """Run pdbench for a tagged query and export its vector and exact IDs."""
    root = args.output / stem
    files = workload_fixtures(root, stem, manifest["size"])
    vectors_path = files["query_vectors"]
    vectors_path.parent.mkdir(parents=True)
    assets, profile = write_pdbench_inputs(
        args.work, stem, query, profile_toml(manifest, root, query, len(vector))
    )
    with duckdb.connect() as db:
        db.execute(
            "CREATE TABLE vectors AS SELECT ?::INTEGER AS id, ?::FLOAT[] AS emb",
            [QUERY_ID, vector],
        )
        db.execute("COPY vectors TO ? (FORMAT PARQUET)", [str(vectors_path)])
        subprocess.run(
            [
                "pdbench",
                "ground-truth",
                "--url",
                args.url,
                "--query",
                stem,
                "--config",
                str(profile),
                "--assets-dir",
                str(assets),
                "--skip-filter-count",
            ],
            check=True,
        )
        rows = json.loads(
            psql(
                args.url,
                "-c",
                "SELECT json_agg(json_build_array(query_id, gt_ids)) FROM pdbench_ground_truth "
                f"WHERE corpus = '{CORPUS}' AND query_stem = '{stem}'",
            )
        )
        if not rows or len(rows) != 1 or rows[0][0] != QUERY_ID:
            raise ValueError(
                f"{stem}: expected ground truth for the named query vector"
            )
        ids = rows[0][1]
        if len(ids) > query.k or len(set(ids)) != len(ids) or None in ids:
            raise ValueError(f"{stem}: invalid ground-truth IDs")
        db.execute(
            "CREATE TABLE gt AS SELECT ?::INTEGER AS query_id, ?::VARCHAR[] AS gt_ids",
            [QUERY_ID, ids],
        )
        db.execute("COPY gt TO ? (FORMAT PARQUET)", [str(files["ground_truth"])])


def export_workloads(args, manifest, queries, vectors):
    """Export one exact result for variants that differ only in join planning."""
    sources = {}
    workloads = {}
    for stem, query in queries.items():
        settings = {
            name: value
            for name, value in query.settings.items()
            if name != "paradedb.enable_rank_join"
            and not name.startswith("paradedb.rank_join_")
        } | EXACT_PLAN_SETTINGS
        key = (query.sql, query.vector_name, query.k, tuple(sorted(settings.items())))
        files = workload_fixtures(args.output / stem, stem, manifest["size"])
        if key in sources:
            files["query_vectors"].parent.mkdir(parents=True)
            for kind, path in files.items():
                copyfile(sources[key][kind], path)
        else:
            exact = query._replace(settings=settings)
            export_workload(args, manifest, stem, exact, vectors[query.vector_name])
            sources[key] = files
        workloads[stem] = {
            "sql": fixture_file(query.source, DATASET),
            "k": query.k,
            "vector": query.vector_name,
            **{kind: fixture_file(path, args.output) for kind, path in files.items()},
        }
    return workloads


def generate(args):
    """Generate and export exact results from the restored snapshot."""
    queries = recall_queries()
    snapshot = json.loads(args.snapshot_state.read_text(encoding="utf-8"))
    psql(args.url, "-f", str(DATASET / "query_fixtures/vector.sql"))
    vectors = json.loads(
        psql(
            args.url,
            "-c",
            "SELECT json_object_agg(name, embedding::text::json) FROM bench_query_vectors",
        )
    )
    corpus_rows = int(
        psql(
            args.url,
            "-c",
            f"SELECT reltuples::bigint FROM pg_class WHERE oid = '{CORPUS}'::regclass",
        )
    )
    manifest = {
        "dataset": snapshot["dataset"],
        "size": snapshot["size"],
        "postgres_major": snapshot["pg_major"],
        "heap_backup": snapshot["manifest"]["heap_id"],
        "comment_row_estimate": corpus_rows,
        "paradedb": args.paradedb_ref,
        "pdbench": args.pdbench_ref,
    }
    manifest["workloads"] = export_workloads(args, manifest, queries, vectors)
    (args.output / "manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", required=True)
    parser.add_argument("--snapshot-state", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--paradedb-ref", required=True)
    parser.add_argument("--pdbench-ref", required=True)
    generate(parser.parse_args())
