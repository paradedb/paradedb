#!/usr/bin/env bash
set -euo pipefail

suite=${1:?Usage: prepare-ci.sh <suite-directory>}
: "${PARADEDB_IMAGE:?Build the ParadeDB image before provisioning}"
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
loader="$root/benchmarker/bin/loader"
bucket=s3://paradedb-benchmark
hn_archive=${WEBSITE_HN_ARCHIVE:-$bucket/old/paradedb-benchmarker/datasets/hn-ci.tar.gz}
hn="$suite/datasets/hn"
joins="$suite/datasets/stackoverflow-homepage-1m"
cohere="$suite/datasets/cohere-10m"
fixture_dir="$root/benchmarks/website/fixtures"

mkdir -p "$suite/website" "$hn/data"
cp "$root"/benchmarks/website/{run-website.sh,*.js,*.json,*.py,*.sql} "$suite/website/"
cp -R "$fixture_dir/hn/." "$hn/"

# The full historical HN CSV is in the legacy CI archive. Select the CSV
# alone because the in-tree loader config matches the website workloads.
aws s3 cp "$hn_archive" "$suite/hn.tar.gz" --only-show-errors
mkdir "$suite/hn-extract"
tar -xzf "$suite/hn.tar.gz" -C "$suite/hn-extract" --no-same-owner \
  --wildcards --no-anchored 'data.csv'
mapfile -t hn_files < <(find "$suite/hn-extract" -type f -name data.csv)
if [[ ${#hn_files[@]} != 1 ]]; then
  echo "Expected one data.csv in $hn_archive" >&2
  exit 1
fi
mv "${hn_files[0]}" "$hn/data/data.csv"
rm "$suite/hn.tar.gz"

# Use the original sampled rows and backend scripts. The website runs HN
# and Stack Overflow side by side, so the joins database has its own name.
(
  cd "$suite"
  "$loader" pull --dataset stackoverflow-homepage-1m --anonymous \
    --source "$bucket/benchmarker/stackoverflow-1m/"
  "$loader" pull --dataset cohere-10m --anonymous \
    --source "$bucket/benchmarker/cohere-10m/"
)
sed -i 's/^ALTER DATABASE benchmark SET /ALTER DATABASE benchmark_joins SET /' \
  "$joins/paradedb/pre.sql" "$joins/postgres/pre.sql"
test -s "$joins/k6/search_terms.json"
test -s "$cohere/k6/query_vectors.json"

# Match the published filtered Cohere workload and its exact neighbors.
cp "$root/benchmarks/datasets/cohere/indexes/pg_search.sql" "$cohere/paradedb/post.sql"
printf '\nVACUUM ANALYZE cohere_wiki;\n' >> "$cohere/paradedb/post.sql"
aws s3 cp "$bucket/datasets/cohere/v1/queries/ground_truth_knn_top10_1pct_10m.parquet" \
  "$cohere/k6/truth.parquet" --no-sign-request --only-show-errors
python3 -m venv "$suite/fixtures-venv"
"$suite/fixtures-venv/bin/pip" install --only-binary=:all: duckdb==2.0.0
"$suite/fixtures-venv/bin/python" - "$cohere/k6" <<'PYTHON'
import json
import sys
from pathlib import Path

import duckdb

root = Path(sys.argv[1])
rows = duckdb.read_parquet(str(root / "truth.parquet")).order("query_id").fetchall()
if len(rows) != 100 or {query_id for query_id, _ in rows} != set(range(1, 101)):
    raise ValueError("Expected the 100 held-out Cohere queries")
truth = [{"query_id": query_id, "gt_ids": ids} for query_id, ids in rows]
(root / "ground_truth_top10_1pct_10m.json").write_text(
    json.dumps(truth), encoding="utf-8"
)
PYTHON

compose=(docker compose -f "$root/benchmarks/website/docker-compose.yml")
"${compose[@]}" up -d --wait --wait-timeout 300
for backend in paradedb postgres; do
  "${compose[@]}" exec -T "$backend" createdb -U postgres benchmark_joins
done
"${compose[@]}" exec -T paradedb psql -X -U postgres -d benchmark_joins \
  -v ON_ERROR_STOP=1 -c 'CREATE EXTENSION IF NOT EXISTS vector'
paradedb=postgres://postgres:postgres@127.0.0.1:5432
postgres=postgres://postgres:postgres@127.0.0.1:5433
"$loader" load --backend paradedb --connection "$paradedb/benchmark" --workers 6 "$hn"
"$loader" load --backend postgres --connection "$postgres/benchmark" --workers 6 "$hn"
"$loader" load --backend elasticsearch --connection http://127.0.0.1:9200 --workers 6 "$hn"

# Reject the smaller CI sample or a partially loaded corpus.
for backend in paradedb postgres; do
  count=$("${compose[@]}" exec -T "$backend" psql -XAt -U postgres -d benchmark \
    -v ON_ERROR_STOP=1 -c 'SELECT count(*) FROM hn_items')
  [[ "$count" == 28737557 ]] || { echo "$backend loaded $count HN rows" >&2; exit 1; }
done
curl -fsS http://127.0.0.1:9200/hn_items/_count | jq -e '.count == 28737557' >/dev/null
"$loader" load --backend paradedb --connection "$paradedb/benchmark_joins" --workers 6 "$joins"
"$loader" load --backend postgres --connection "$postgres/benchmark_joins" --workers 6 "$joins"

# Use the usual Cohere build resources before applying the website query budget.
docker update --cpus 8 --memory 32g --memory-swap 32g paradedb-hn >/dev/null
"$loader" load --backend paradedb --workers 6 --connection \
  "$paradedb/benchmark?options=-c%20maintenance_work_mem%3D8GB%20-c%20max_parallel_maintenance_workers%3D7%20-c%20max_parallel_workers%3D8" \
  "$cohere"
count=$("${compose[@]}" exec -T paradedb psql -XAt -U postgres -d benchmark \
  -v ON_ERROR_STOP=1 -c 'SELECT count(*) FROM cohere_wiki')
[[ "$count" == 10000000 ]] || { echo "Loaded $count Cohere rows" >&2; exit 1; }
"${compose[@]}" exec -T paradedb psql -XAt -U postgres -d benchmark \
  -v ON_ERROR_STOP=1 -c "SELECT extversion FROM pg_extension WHERE extname = 'pg_search'" > "$suite/pg-search-version.txt"
test -s "$suite/pg-search-version.txt"

"${compose[@]}" stop
docker update --cpus 4 --cpuset-cpus 0-3 --memory 8g --memory-swap 8g paradedb-hn >/dev/null
"${compose[@]}" up -d --no-recreate --wait --wait-timeout 300 paradedb
python3 "$suite/website/check_paradedb_vector_recall.py" --calibrate \
  --container paradedb-hn --probe "$PARADEDB_VECTOR_PROBE" \
  --fixtures "$cohere/k6" --output "$suite/vector-calibration.json"
"${compose[@]}" stop paradedb
