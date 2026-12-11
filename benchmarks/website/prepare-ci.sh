#!/usr/bin/env bash
set -euo pipefail

suite=${1:?Usage: prepare-ci.sh <suite-directory>}
: "${PARADEDB_IMAGE:?Build the ParadeDB image before provisioning}"
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
loader="$root/benchmarker/bin/loader"
packages=s3://paradedb-benchmark/benchmarker
hn="$suite/datasets/hn"
joins="$suite/datasets/stackoverflow-homepage-1m"
cohere="$suite/datasets/cohere-10m"
mkdir -p "$suite/website"
cp "$root"/benchmarks/website/{run-website.sh,website-vs-matrix.json} "$suite/website/"
(
  cd "$suite"
  "$loader" pull --dataset hn --anonymous --source "$packages/hn/website/"
  "$loader" pull --dataset stackoverflow-homepage-1m --anonymous \
    --source "$packages/stackoverflow/website/"
  "$loader" pull --dataset cohere-10m --anonymous \
    --source "$packages/cohere/website/"
)
cmp "$suite/website/website-vs-matrix.json" "$hn/k6/website-vs-matrix.json"
test -s "$joins/k6/search_terms.json"
test -s "$cohere/k6/query_vectors.json"
test -s "$cohere/k6/ground_truth_top10_1pct_10m.json"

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
python3 "$cohere/k6/check_paradedb_vector_recall.py" --calibrate \
  --container paradedb-hn --probe "$PARADEDB_VECTOR_PROBE" \
  --fixtures "$cohere/k6" --output "$suite/vector-calibration.json"
"${compose[@]}" stop paradedb
