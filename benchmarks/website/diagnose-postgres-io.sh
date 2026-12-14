#!/usr/bin/env bash
set -euo pipefail

suite=${1:?Pass the website suite directory}
output=${2:?Pass a results directory}
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
compose=(docker compose -f "$root/benchmarks/website/docker-compose.yml")
psql=(docker exec -i postgres-hn psql -X -U postgres -d benchmark -v ON_ERROR_STOP=1)
mkdir -p "$output"

{
  uname -a
  lscpu -e=CPU,CORE,SOCKET,NODE
  lsblk -o NAME,TYPE,SIZE,MODEL,FSTYPE,MOUNTPOINTS
  volume=$(docker inspect --format '{{range .Mounts}}{{if eq .Destination "/var/lib/postgresql"}}{{.Source}}{{end}}{{end}}' postgres-hn)
  sudo findmnt -T "$volume"
} > "$output/host.txt"

docker pull postgres:18.7-trixie
"${psql[@]}" -c 'ALTER DATABASE benchmark SET track_io_timing = on'

snapshot() {
  date --iso-8601=ns
  sudo bash -c 'for file in "$1"/{cpu.stat,memory.current,memory.max,memory.stat,memory.events,memory.pressure,io.stat,io.pressure}; do
    printf "\n%s\n" "$file"
    cat "$file"
  done' _ "$cgroup"
  cat /proc/diskstats
}

run_count() {
  local version=$1 memory=$2
  local result="$output/postgres-$version-$memory" pid cgroup
  export POSTGRES_IMAGE="postgres:$version-trixie"
  mkdir -p "$result"
  "${compose[@]}" stop postgres
  sync
  sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches'
  "${compose[@]}" up --no-start postgres
  docker update --cpuset-cpus 0-3 --memory "$memory" --memory-swap "$memory" postgres-hn
  "${compose[@]}" up -d --no-recreate --wait --wait-timeout 300 postgres

  pid=$(docker inspect --format '{{.State.Pid}}' postgres-hn)
  cgroup="/sys/fs/cgroup$(sudo awk -F: '$1 == 0 {print $3}' "/proc/$pid/cgroup")"
  test -f "$cgroup/memory.stat"
  "${psql[@]}" > "$result/config.txt" <<'SQL'
SELECT version();
SELECT name, setting, unit, source FROM pg_settings WHERE name IN (
    'shared_buffers', 'effective_cache_size', 'work_mem', 'io_method', 'io_workers',
    'io_combine_limit', 'effective_io_concurrency', 'track_io_timing',
    'max_parallel_workers_per_gather', 'max_parallel_workers', 'max_worker_processes'
) ORDER BY name;
SELECT relname, pg_relation_size(oid), reltuples FROM pg_class
    WHERE relname IN ('hn_items', 'hn_items_title_tsv_idx', 'hn_items_text_tsv_idx');
SQL

  printf 'Running count_title_one on PostgreSQL %s with %s\n' "$version" "$memory"
  snapshot > "$result/before.txt"
  (
    cd "$result"
    taskset -c 4-7 "$root/benchmarker/k6" run --quiet --no-color \
      --out dashboard=json --summary-export summary.json \
      -e HOMEPAGE_BACKEND=fts -e WEBSITE_VS_CASE=count_title_one \
      -e WEBSITE_CASE_CLIENTS=1 -e WEBSITE_COMPARISON_CLIENTS=1 \
      -e WEBSITE_WARMUP_SECONDS=300 -e WEBSITE_MEASURE_SECONDS=120 \
      "$suite/datasets/hn/k6/website-vs.js" 2>&1 | tee run.log
  )
  snapshot > "$result/after.txt"

  "${psql[@]}" > "$result/plan.txt" <<'SQL'
EXPLAIN (ANALYZE, BUFFERS, SETTINGS, VERBOSE, TIMING OFF)
    SELECT count(*) FROM hn_items WHERE title_tsv @@ websearch_to_tsquery('english', 'postgresql');
EXPLAIN (ANALYZE, BUFFERS, SETTINGS, VERBOSE, TIMING OFF)
    SELECT count(*) FROM hn_items WHERE title_tsv @@ websearch_to_tsquery('english', 'apple');
SQL
}

run_count 18.1 8g
run_count 18.1 16g
run_count 18.7 8g
