"""Generate pdbench fixtures for Stack Overflow SQL files marked with @recall."""

import argparse
import hashlib
import json
import re
import subprocess
from pathlib import Path
from typing import NamedTuple

import duckdb

DATASET = Path(__file__).resolve().parents[1] / "datasets/stackoverflow"
CORPUS = "comments"
VECTOR_COLUMN = "embedding"
QUERY_ID = 0
RECALL = re.compile(r"^[ \t]*--[ \t]*@recall\b(.*)$", re.MULTILINE)
RECALL_VALUE = re.compile(r"([1-9][0-9]*)(?:\s+(ground_truth/[a-z0-9_]+\.sql))?")
VECTOR = re.compile(r"\bbench_query_vector\(\s*'([a-z][a-z0-9_]*)'\s*\)")
SETTING = re.compile(
    r"^SET\s+([a-z_][a-z0-9_.]*)\s*(?:TO\b|=)\s*"
    r"('(?:[^']|'')*'|[a-z0-9_.+-]+)\s*;\s*",
    re.IGNORECASE,
)


class RecallQuery(NamedTuple):
    """Source query and the inputs pdbench needs to generate its fixture."""

    source: Path
    exact_source: Path
    k: int
    vector_name: str
    settings: dict[str, str]
    sql: str


def sql_body(content):
    """Strip standalone SQL comments and surrounding whitespace."""
    return "\n".join(
        line for line in content.splitlines() if not line.lstrip().startswith("--")
    ).strip()


def render_recall_query(path, content, k, reference):
    """Use the benchmark's query vector and settings with its exact SQL."""
    sql = sql_body(content)
    settings = {}
    while match := SETTING.match(sql):
        name, value = match.groups()
        settings[name.lower()] = value.removeprefix("'").removesuffix("'")
        sql = sql[match.end() :]
    vectors = set(VECTOR.findall(sql))
    if len(vectors) != 1:
        raise ValueError(f"{path}: expected one named bench_query_vector")
    exact_source = DATASET / reference if reference else path
    if reference:
        sql = sql_body(exact_source.read_text(encoding="utf-8"))
        if set(VECTOR.findall(sql)) != vectors:
            raise ValueError(
                f"{exact_source}: expected the query vector used by {path}"
            )
    sql = sql.removesuffix(";").rstrip()
    if ";" in sql or not re.match(r"(?:SELECT|WITH)\b", sql, re.IGNORECASE):
        raise ValueError(f"{exact_source}: expected one SELECT statement")
    sql = VECTOR.sub("current_setting('stackoverflow.qvec')::vector", sql)
    return RecallQuery(
        path,
        exact_source,
        k,
        vectors.pop(),
        settings | {"paradedb.enable_join_custom_scan": "off"},
        f"SELECT result.recall_id::text AS _id\nFROM (\n{sql}\n) AS result(recall_id);\n",
    )


def recall_queries():
    """Read opted-in queries and look up their exact SQL."""
    root = DATASET / "queries"
    queries = {}
    for path in sorted(root.glob("*.sql")) + sorted(root.glob("*/*.sql")):
        content = path.read_text(encoding="utf-8")
        tags = RECALL.findall(content)
        if not tags:
            continue
        tag = RECALL_VALUE.fullmatch(tags[0].strip()) if len(tags) == 1 else None
        if tag is None:
            raise ValueError(
                f"{path}: expected one -- @recall <k> [ground_truth/<name>.sql] tag"
            )
        parts = path.relative_to(root).with_suffix("").parts
        stem = parts[0] if len(parts) == 1 or parts[1] == "default" else "_".join(parts)
        if not re.fullmatch(r"[a-z0-9_]+", stem) or stem in queries:
            raise ValueError(f"{path}: invalid or duplicate fixture name {stem}")
        queries[stem] = render_recall_query(path, content, int(tag[1]), tag[2])
    if not queries:
        raise ValueError("No Stack Overflow queries have an @recall tag")
    return queries


def psql(url, *args):
    """Run psql against the restored database with script error handling."""
    return subprocess.check_output(
        ["psql", url, "-XqAt", "-v", "ON_ERROR_STOP=1", *args], text=True
    )


def fixture_file(path, output):
    """Record an artifact's relative path and content hash."""
    return {
        "path": path.relative_to(output).as_posix(),
        "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
    }


def profile_toml(manifest, root, query, dims):
    """Render the profile used to generate one workload's ground truth."""
    return f"""[dataset]
name = "stackoverflow"
size = {json.dumps(manifest["size"])}
table = "{CORPUS}"
expected_rows = {manifest["comment_row_estimate"]}
dims = {dims}
vector_field = "{VECTOR_COLUMN}"
s3_base_path = {json.dumps(str(root.resolve()))}

[postgres.build]
[postgres.search]
[index]

[search]
k = {query.k}
runs = 1

[search.sweep]
param = "paradedb.vector_cluster_max_probe"
min = 1
max = 100000
start = 100

[search.session]
""" + "".join(
        f"{json.dumps(name)} = {json.dumps(value)}\n"
        for name, value in query.settings.items()
    )


def export_workload(args, manifest, stem, query, vector):
    """Run pdbench for a tagged query and export its vector and exact IDs."""
    root = args.output / stem
    fixture_dir = root / "queries"
    fixture_dir.mkdir(parents=True)
    assets = args.work / "assets"
    asset_path = assets / f"stackoverflow/queries/{stem}.sql"
    asset_path.parent.mkdir(parents=True, exist_ok=True)
    asset_path.write_text(query.sql, encoding="utf-8")
    profile = args.work / f"{stem}.toml"
    profile.write_text(
        profile_toml(manifest, root, query, len(vector)), encoding="utf-8"
    )
    vectors_path = fixture_dir / "stackoverflow_queries.parquet"
    gt_path = fixture_dir / f"ground_truth_{stem}_{manifest['size']}.parquet"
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
        db.execute("COPY gt TO ? (FORMAT PARQUET)", [str(gt_path)])
    return {
        "sql": fixture_file(query.source, DATASET),
        "exact_sql": fixture_file(query.exact_source, DATASET),
        "k": query.k,
        "vector": query.vector_name,
        "query_vectors": fixture_file(vectors_path, args.output),
        "ground_truth": fixture_file(gt_path, args.output),
    }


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
    manifest["workloads"] = {
        stem: export_workload(args, manifest, stem, query, vectors[query.vector_name])
        for stem, query in queries.items()
    }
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
