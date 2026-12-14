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

"${psql[@]}" -c 'ALTER DATABASE benchmark SET track_io_timing = on'

snapshot() {
  date --iso-8601=ns
  sudo bash -c 'for file in "$1"/{cpu.stat,memory.current,memory.max,memory.stat,memory.events,memory.pressure,io.stat,io.pressure}; do
    printf "\n%s\n" "$file"
    cat "$file"
  done' _ "$cgroup"
  cat /proc/diskstats
}

run_case() {
  local buffers=$1 workload=$2
  local result="$output/postgres-$buffers-$workload" pid cgroup
  export POSTGRES_SHARED_BUFFERS="$buffers"
  mkdir -p "$result"
  "${compose[@]}" stop postgres
  sync
  sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches'
  "${compose[@]}" up --no-start postgres
  docker update --cpuset-cpus 0-3 --memory 8g --memory-swap 8g postgres-hn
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

  printf 'Running %s with %s shared buffers and an 8 GiB cap\n' "$workload" "$buffers"
  snapshot > "$result/before.txt"
  (
    cd "$result"
    taskset -c 4-7 "$root/benchmarker/k6" run --quiet --no-color \
      --out dashboard=json --summary-export summary.json \
      -e HOMEPAGE_BACKEND=fts -e "WEBSITE_VS_CASE=$workload" \
      -e WEBSITE_CASE_CLIENTS=1 -e WEBSITE_COMPARISON_CLIENTS=1 \
      -e WEBSITE_WARMUP_SECONDS=300 -e WEBSITE_MEASURE_SECONDS=120 \
      "$suite/datasets/hn/k6/website-vs.js" 2>&1 | tee run.log
  )
  snapshot > "$result/after.txt"
}

buffers=1536MB
run_case "$buffers" count_title_one
if ! jq -e '.metrics.website_timed_queries_c1.count >= 1574 and .metrics.query_duration["p(95)"] <= 253.4' \
  "$output/postgres-$buffers-count_title_one/summary.json" > /dev/null; then
  buffers=1GB
  run_case "$buffers" count_title_one
fi
run_case "$buffers" topk_title_l10_ten
run_case "$buffers" topk_text_l10_one
