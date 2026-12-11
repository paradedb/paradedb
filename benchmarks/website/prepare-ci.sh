#!/usr/bin/env bash
set -euo pipefail

suite=${1:?Usage: prepare-ci.sh <suite-directory> [hn-paradedb|hn-postgres|hn-elasticsearch|joins|vector]}
part=${2:-all}
case "$part" in
  all) services=(paradedb postgres elasticsearch) ;;
  hn-paradedb|hn-postgres|hn-elasticsearch) services=("${part#hn-}") ;;
  joins) services=(paradedb postgres) ;;
  vector) services=(paradedb) ;;
  *) echo "Unknown website benchmark sub-run: $part" >&2; exit 2 ;;
esac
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
  if [[ "$part" == all || "$part" == hn-* ]]; then
    "$loader" pull --dataset hn --anonymous --source "$packages/hn/website/"
    cmp "$suite/website/website-vs-matrix.json" "$hn/k6/website-vs-matrix.json"
  fi
  if [[ "$part" == all || "$part" == joins ]]; then
    "$loader" pull --dataset stackoverflow-homepage-1m --anonymous \
      --source "$packages/stackoverflow/website/"
    test -s "$joins/k6/search_terms.json"
  fi
  if [[ "$part" == all || "$part" == vector ]]; then
    "$loader" pull --dataset cohere-10m --anonymous \
      --source "$packages/cohere/website/"
    test -s "$cohere/k6/query_vectors.json"
    test -s "$cohere/k6/ground_truth_top10_1pct_10m.json"
  fi
)

compose=(docker compose -f "$root/benchmarks/website/docker-compose.yml")
"${compose[@]}" up -d --wait --wait-timeout 300 "${services[@]}"
paradedb=postgres://postgres:postgres@127.0.0.1:5432
postgres=postgres://postgres:postgres@127.0.0.1:5433

record_paradedb_version() {
  "${compose[@]}" exec -T paradedb psql -XAt -U postgres -d "$1" \
    -v ON_ERROR_STOP=1 -c "SELECT extversion FROM pg_extension WHERE extname = 'pg_search'" > "$suite/pg-search-version.txt"
  test -s "$suite/pg-search-version.txt"
}

if [[ "$part" == all || "$part" == hn-* ]]; then
  for service in "${services[@]}"; do
    case "$service" in
      paradedb) connection="$paradedb/benchmark" ;;
      postgres) connection="$postgres/benchmark" ;;
      elasticsearch) connection=http://127.0.0.1:9200 ;;
    esac
    "$loader" load --backend "$service" --connection "$connection" --workers 6 "$hn"
    # Reject the smaller CI sample or a partially loaded corpus.
    if [[ "$service" == elasticsearch ]]; then
      curl -fsS "$connection/hn_items/_count" | jq -e '.count == 28737557' >/dev/null
    else
      count=$("${compose[@]}" exec -T "$service" psql -XAt -U postgres -d benchmark \
        -v ON_ERROR_STOP=1 -c 'SELECT count(*) FROM hn_items')
      [[ "$count" == 28737557 ]] || { echo "$service loaded $count HN rows" >&2; exit 1; }
    fi
  done
  if [[ "$part" == hn-paradedb ]]; then record_paradedb_version benchmark; fi
fi

if [[ "$part" == all || "$part" == joins ]]; then
  for backend in paradedb postgres; do
    "${compose[@]}" exec -T "$backend" createdb -U postgres benchmark_joins
  done
  "${compose[@]}" exec -T paradedb psql -X -U postgres -d benchmark_joins \
    -v ON_ERROR_STOP=1 -c 'CREATE EXTENSION IF NOT EXISTS vector'
  "$loader" load --backend paradedb --connection "$paradedb/benchmark_joins" --workers 6 "$joins"
  "$loader" load --backend postgres --connection "$postgres/benchmark_joins" --workers 6 "$joins"
  if [[ "$part" == joins ]]; then record_paradedb_version benchmark_joins; fi
fi

if [[ "$part" != all && "$part" != vector ]]; then exit 0; fi

# Use the usual Cohere build resources before applying the website query budget.
docker update --cpus 8 --memory 32g --memory-swap 32g paradedb-hn >/dev/null
AWS_SKIP_SIGNATURE=true AWS_REGION=us-east-1 pdbench-load run \
  "$root/pdbench/configs/load/cohere-10m-paradedb.yaml" \
  --set "datastore.url=$paradedb/benchmark?options=-c%20maintenance_work_mem%3D8GB%20-c%20max_parallel_maintenance_workers%3D7%20-c%20max_parallel_workers%3D8" \
  --set datastore.container=paradedb-hn \
  --set "datastore.dataset=$cohere" \
  --set datastore.settings.shared_buffers=2GB \
  --set datastore.settings.max_parallel_maintenance_workers=7 \
  --set datastore.settings.max_wal_size=1GB \
  --set "datasource.download_dir=$cohere/data" \
  --set loader.concurrency=6 \
  --set "output=$suite/cohere-pdbench/load"
count=$("${compose[@]}" exec -T paradedb psql -XAt -U postgres -d benchmark \
  -v ON_ERROR_STOP=1 -c 'SELECT count(*) FROM cohere_wiki')
[[ "$count" == 10000000 ]] || { echo "Loaded $count Cohere rows" >&2; exit 1; }
record_paradedb_version benchmark

"${compose[@]}" stop "${services[@]}"
docker update --cpus 4 --cpuset-cpus 0-3 --memory 8g --memory-swap 8g paradedb-hn >/dev/null
"${compose[@]}" up -d --no-recreate --wait --wait-timeout 300 paradedb
query=knn_top10_1pct
pdbench search --url "$paradedb/benchmark" --config "$root/benchmarks/cohere/10m.toml" \
  --assets-dir "$root/benchmarks/assets" --runs-dir "$suite/cohere-pdbench/search" \
  --query "$query" --no-compare --html \
  --set dataset.s3_base_path=https://paradedb-benchmark.s3.us-east-1.amazonaws.com/datasets/cohere/v1 \
  --set postgres.search.shared_buffers=2GB \
  --set postgres.search.max_parallel_workers=2 \
  --set postgres.search.max_worker_processes=16 \
  --set "search.sweep.start=$PARADEDB_VECTOR_PROBE"
python3 "$root/benchmarks/cohere/prepare_k6.py" --query "$query" \
  --runs "$suite/cohere-pdbench/search" --output "$suite/cohere-pdbench"
jq -e '
  [.[] | select(.name == "knn_top10_1pct@r95" and .reached and .target == 0.95
    and .recall >= .target and .neighbors == 10)]
  | if length == 1 then .[0] else error("Cohere pdbench sweep did not select a 95% recall point") end
  | .probe |= tonumber
  | if .probe > 0 and (.probe | floor) == .probe
      then {probe: (.probe | floor), recall, neighbors, queries: 100, method: "pdbench"}
    else error("Cohere pdbench sweep returned an invalid probe") end
' "$suite/cohere-pdbench/operating_points.json" > "$suite/vector-calibration.json"
"${compose[@]}" exec -T paradedb psql -XAt -U postgres -d benchmark \
  -v ON_ERROR_STOP=1 -c 'SELECT json_agg(emb::text ORDER BY id) FROM pdbench_queries' \
  > "$suite/cohere-pdbench/query_vectors.json"
jq -e 'length == 100' "$suite/cohere-pdbench/query_vectors.json" >/dev/null
PARADEDB_URL="$paradedb/benchmark" python3 "$root/benchmarks/cohere/verify_plans.py" \
  "$suite/cohere-pdbench"
cp "$suite/cohere-pdbench/query_vectors.json" "$cohere/k6/query_vectors.json"
"${compose[@]}" stop paradedb
