"""Read Stack Overflow recall workloads and prepare pdbench inputs."""

import hashlib
import json
import re
import subprocess
from pathlib import Path
from typing import NamedTuple

DATASET = Path(__file__).resolve().parents[1] / "datasets/stackoverflow"
CORPUS = "comments"
VECTOR_COLUMN = "embedding"
RECALL = re.compile(r"^[ \t]*--[ \t]*@recall(_against)?\b(.*)$", re.MULTILINE)
FIXTURE_STEM = re.compile(r"[a-z0-9_]+")
VECTOR = re.compile(r"\bbench_query_vector\(\s*'([a-z][a-z0-9_]*)'\s*\)")
SETTING = re.compile(
    r"^SET\s+([a-z_][a-z0-9_.]*)\s*(?:TO\b|=)\s*"
    r"('(?:[^']|'')*'|[a-z0-9_.+-]+)\s*;\s*",
    re.IGNORECASE,
)


class RecallQuery(NamedTuple):
    """Source query and the inputs pdbench needs to run it."""

    fixture_stem: str
    fixture_source: Path
    name: str
    k: int
    vector_name: str
    settings: dict[str, str]
    sql: str


def recall_sources(root):
    """Find recall workloads and the SQL sources that define their fixtures."""
    workloads = {}
    fixtures = {}
    for path in sorted(root.glob("*.sql")) + sorted(root.glob("*/*.sql")):
        content = path.read_text(encoding="utf-8")
        tags = RECALL.findall(content)
        if not tags:
            continue
        name = path.stem
        if path.parent != root:
            name = path.parent.name
            if (
                path.stem not in ("default", "query", name)
                or len(list(path.parent.glob("*.sql"))) > 1
            ):
                name += f" - {path.stem}"
        if len(tags) != 1:
            raise ValueError(f"{path}: expected one recall tag")
        parts = path.relative_to(root).with_suffix("").parts
        stem = parts[0] if len(parts) == 1 or parts[1] == "default" else "_".join(parts)
        if not FIXTURE_STEM.fullmatch(stem) or stem in workloads:
            raise ValueError(f"{path}: invalid or duplicate recall workload {stem}")
        against, value = tags[0]
        value = value.strip()
        if against:
            if not FIXTURE_STEM.fullmatch(value):
                raise ValueError(f"{path}: expected -- @recall_against <fixture_stem>")
            fixture_stem = value
        else:
            if not re.fullmatch(r"[1-9][0-9]*", value):
                raise ValueError(f"{path}: expected -- @recall <positive integer>")
            fixture_stem = stem
            fixtures[stem] = (path, int(value))
        workloads[stem] = (path, content, name, fixture_stem)
    return workloads, fixtures


def query_sql(path, content):
    """Read the settings and vector name and render a single statement for pdbench."""
    sql = "\n".join(
        line for line in content.splitlines() if not line.lstrip().startswith("--")
    ).strip()
    settings = {}
    while match := SETTING.match(sql):
        setting, value = match.groups()
        settings[setting.lower()] = value.removeprefix("'").removesuffix("'")
        sql = sql[match.end() :]
    sql = sql.removesuffix(";").rstrip()
    if ";" in sql or not re.match(r"(?:SELECT|WITH)\b", sql, re.IGNORECASE):
        raise ValueError(f"{path}: expected leading SETs and one SELECT statement")
    vectors = set(VECTOR.findall(sql))
    if len(vectors) != 1:
        raise ValueError(f"{path}: expected one named bench_query_vector")
    sql = VECTOR.sub("current_setting('stackoverflow.qvec')::vector", sql)
    return settings, vectors.pop(), sql


def recall_queries(selected=None):
    """Read opted-in queries and resolve the fixture for each selected workload."""
    workloads, fixtures = recall_sources(DATASET / "queries")
    queries = {}
    for stem, (path, content, name, fixture_stem) in workloads.items():
        if selected is not None and name not in selected:
            continue
        if fixture_stem not in fixtures:
            raise ValueError(f"{path}: no -- @recall query for fixture {fixture_stem}")
        fixture_source, k = fixtures[fixture_stem]
        settings, vector_name, sql = query_sql(path, content)
        queries[stem] = RecallQuery(
            fixture_stem,
            fixture_source,
            name,
            k,
            vector_name,
            settings,
            f"SELECT result.recall_id::text AS _id\nFROM (\n{sql}\n) AS result(recall_id);\n",
        )
    if not queries and selected is None:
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


def workload_fixtures(root, stem, size):
    """Paths also expected by the pdbench fixture loader."""
    return {
        "query_vectors": root / "queries/stackoverflow_queries.parquet",
        "ground_truth": root / f"queries/ground_truth_{stem}_{size}.parquet",
    }


def profile_toml(manifest, root, query, dims, index_options=None):
    """Render the pdbench profile for one workload."""
    index = "\n".join(
        f"{json.dumps(name)} = {json.dumps(value)}"
        for name, value in (index_options or {}).items()
    )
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
{index}

[search]
k = {query.k}
runs = 1

[search.sweep]
param = "paradedb.vector_cluster_max_probe"
min = 1
max = 100000
start = 100
integer = true

[search.session]
""" + "".join(
        f"{json.dumps(name)} = {json.dumps(value)}\n"
        for name, value in query.settings.items()
    )


def write_pdbench_inputs(work, stem, query, config):
    """Write the query asset and profile consumed by pdbench."""
    assets = work / "assets"
    asset_path = assets / f"stackoverflow/queries/{stem}.sql"
    asset_path.parent.mkdir(parents=True, exist_ok=True)
    asset_path.write_text(query.sql, encoding="utf-8")
    profile = work / f"{stem}.toml"
    profile.write_text(config, encoding="utf-8")
    return assets, profile
