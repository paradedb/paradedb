"""Verify the homepage Cohere operating point against the held-out ground truth."""

import argparse
import csv
import hashlib
import io
import json
import subprocess
from pathlib import Path


def read_hits(output):
    """Group psql rows by the query markers emitted before each search."""
    hits = {}
    query_id = None
    for row in csv.reader(io.StringIO(output)):
        if len(row) == 1 and row[0].startswith("__query__"):
            query_id = int(row[0].removeprefix("__query__"))
            if query_id in hits:
                raise ValueError(f"Duplicate result marker for query {query_id}")
            hits[query_id] = set()
        elif len(row) == 2 and query_id is not None:
            hits[query_id].add(row[0])
        elif row:
            raise ValueError("Unexpected psql output during recall check")
    return hits


def main():
    """Run the held-out queries and report their recall."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--container", required=True)
    parser.add_argument("--probe", type=int, required=True)
    parser.add_argument("--fixtures", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.probe <= 0:
        parser.error("--probe must be positive")

    vectors_file = args.fixtures / "query_vectors.json"
    truth_file = args.fixtures / "ground_truth_top10_1pct_10m.json"
    vectors = json.loads(vectors_file.read_text(encoding="utf-8"))[:100]
    truth = {
        row["query_id"]: set(map(str, row["gt_ids"]))
        for row in json.loads(truth_file.read_text(encoding="utf-8"))
    }
    if len(vectors) != 100 or set(truth) != set(range(1, 101)):
        raise ValueError("Expected the 100 held-out Cohere queries and ground truth")
    if any(len(ids) != 10 for ids in truth.values()):
        raise ValueError("Expected ten exact neighbors for every Cohere query")

    query = (
        Path(__file__)
        .with_name("cohere-paradedb.sql")
        .read_text(encoding="utf-8")
        .strip()
    )
    commands = [
        "BEGIN READ ONLY;",
        "SET LOCAL statement_timeout = '30s';",
        "SET LOCAL cohere.titles_1pct = 'battle';",
        "SET LOCAL jit = off;",
        "SET LOCAL max_parallel_workers_per_gather = 4;",
        "SET LOCAL plan_cache_mode = force_custom_plan;",
        f"SET LOCAL paradedb.vector_cluster_max_probe = {args.probe};",
        f"PREPARE homepage_vector (vector) AS {query};",
    ]
    for query_id, vector in enumerate(vectors, 1):
        vector = json.loads(vector) if isinstance(vector, str) else vector
        if len(vector) != 1024 or any(
            type(value) not in (int, float) for value in vector
        ):
            raise ValueError(f"Invalid 1024-dimensional query vector {query_id}")
        literal = json.dumps(vector, allow_nan=False, separators=(",", ":"))
        commands.extend(
            [
                f"\\echo __query__{query_id}",
                f"EXECUTE homepage_vector('{literal}'::vector(1024));",
            ]
        )
    commands.append("ROLLBACK;")

    result = subprocess.run(
        [
            "docker",
            "exec",
            "-i",
            args.container,
            "psql",
            "-Xqt",
            "--csv",
            "-U",
            "postgres",
            "-d",
            "benchmark",
            "-v",
            "ON_ERROR_STOP=1",
        ],
        input="\n".join(commands) + "\n",
        stdout=subprocess.PIPE,
        text=True,
        check=True,
        timeout=360,
    )
    hits = read_hits(result.stdout)
    if set(hits) != set(truth) or any(len(ids) != 10 for ids in hits.values()):
        raise ValueError(
            "Expected 100 completed searches with ten distinct neighbors each"
        )

    recall = sum(len(ids & truth[query_id]) for query_id, ids in hits.items()) / 1000
    report = {
        "probe": args.probe,
        "recall": recall,
        "queries": len(hits),
        "neighbors": 10,
        "fixture_sha256": {
            "vectors": hashlib.sha256(vectors_file.read_bytes()).hexdigest(),
            "ground_truth": hashlib.sha256(truth_file.read_bytes()).hexdigest(),
        },
    }
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"ParadeDB probe {args.probe} achieved {recall:.1%} recall on 100 queries")
    if recall < 0.95:
        raise SystemExit("The configured probe missed the 95% homepage recall target")


if __name__ == "__main__":
    main()
