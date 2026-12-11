#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: run-website.sh {website-home|website-vs} [paradedb|elasticsearch|postgres] [--plan] [--timed-warmup]

With no engine, run all three. Vector runs on ParadeDB and Elasticsearch Serverless.
WEBSITE_MEASURE_SECONDS and WEBSITE_WARMUP_SECONDS override each case's durations.
For website-vs, WEBSITE_WARMUP_SECONDS caps the one-pass warmup per workload.
Use --timed-warmup to reproduce older website-vs runs.
Set WEBSITE_RUN_DIR to use or resume an existing results directory.
Set WEBSITE_SKIP_ES_VECTOR=1 to omit the Serverless Vector run.
Set WEBSITE_SUITE=hn, joins, or vector to run only that part of website-vs.
Set WEBSITE_ES_HOMEPAGE_ONLY=1 to run only the three single-client Elasticsearch text cases used by the homepage.
Set WEBSITE_PARADEDB_VERSION to verify the loaded pg_search version before running.
Set WEBSITE_LOCK_FILE to share a host lock across checkouts.
Set WEBSITE_PACKAGED_SCRIPTS=1 to run k6 scripts pulled with the datasets.
ELASTICSEARCH_ENV_FILE defaults to ~/.env. It is loaded only for Serverless Vector.
EOF
}

die() { printf '%s\n' "$*" >&2; exit 1; }

mode=${1:-}
case "$mode" in
  -h|--help) usage; exit 0 ;;
  website-home|website-vs) shift ;;
  *) usage >&2; exit 2 ;;
esac

engines=(paradedb elasticsearch postgres)
selected=
plan=0
timed_warmup=0
for arg; do
  case "$arg" in
    --plan) plan=1 ;;
    --timed-warmup) timed_warmup=1 ;;
    paradedb|elasticsearch|postgres)
      [[ -z "$selected" ]] || die "Select at most one engine."
      selected=$arg
      ;;
    *) die "Unknown argument: $arg" ;;
  esac
done
if [[ -n "$selected" ]]; then engines=("$selected"); fi

suite=${WEBSITE_SUITE:-all}
case "$suite" in
  all) scripts=(homepage-two-term homepage-joins homepage-vector website-vs) ;;
  hn) scripts=(website-vs) ;;
  joins)
    [[ "$selected" != elasticsearch ]] || die "Joins requires ParadeDB or PostgreSQL."
    if [[ -z "$selected" ]]; then engines=(paradedb postgres); fi
    scripts=(homepage-joins)
    ;;
  vector)
    [[ -z "$selected" || "$selected" == paradedb ]] || die "The vector sub-run requires ParadeDB."
    engines=(paradedb)
    scripts=(homepage-vector)
    ;;
  *) die "Unknown website suite: $suite" ;;
esac
[[ "$suite" == all || "$mode" == website-vs ]] || die "Website sub-runs require website-vs."
dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
packaged_scripts=${WEBSITE_PACKAGED_SCRIPTS:-0}

script_dir() {
  if [[ "$packaged_scripts" == 0 ]]; then
    printf '%s\n' "$dir"
    return
  fi
  local dataset
  case "$1" in
    homepage-two-term|website-vs) dataset=hn ;;
    homepage-joins) dataset=stackoverflow-homepage-1m ;;
    homepage-vector) dataset=cohere-10m ;;
  esac
  printf '%s\n' "$dir/../datasets/$dataset/k6"
}

k6_bin=${K6_BIN:-"$dir/../../k6"}
db_cpus=${BENCHMARK_CPUS:-0-3}
client_cpus=${BENCHMARK_CLIENT_CPUS:-4-7}
container_for() {
  case "$1" in
    paradedb) printf '%s\n' "${PARADEDB_CONTAINER:-paradedb-hn}" ;;
    elasticsearch) printf '%s\n' "${ELASTICSEARCH_CONTAINER:-elasticsearch-hn}" ;;
    postgres) printf '%s\n' "${POSTGRES_CONTAINER:-postgres-hn}" ;;
  esac
}
container_engines=(paradedb elasticsearch postgres)
if [[ "$suite" != all ]]; then container_engines=("${engines[@]}"); fi
containers=()
for engine in "${container_engines[@]}"; do containers+=("$(container_for "$engine")"); done
probe=${PARADEDB_VECTOR_PROBE:-124}
candidates=${ES_VECTOR_CANDIDATES:-2562}
skip_es_vector=${WEBSITE_SKIP_ES_VECTOR:-0}
es_homepage_only=${WEBSITE_ES_HOMEPAGE_ONLY:-0}
expected_paradedb_version=${WEBSITE_PARADEDB_VERSION:-}
[[ "$skip_es_vector" == 0 || "$skip_es_vector" == 1 ]] ||
  die "WEBSITE_SKIP_ES_VECTOR must be 0 or 1."
[[ "$es_homepage_only" == 0 || "$es_homepage_only" == 1 ]] ||
  die "WEBSITE_ES_HOMEPAGE_ONLY must be 0 or 1."
[[ "$packaged_scripts" == 0 || "$packaged_scripts" == 1 ]] ||
  die "WEBSITE_PACKAGED_SCRIPTS must be 0 or 1."
if [[ "$suite" != all ]]; then skip_es_vector=1; fi
default_warmup=30
default_measurement=30
grouped=0
if [[ "$mode" == website-vs ]]; then
  default_measurement=120
  if (( ! timed_warmup )); then
    grouped=1
    default_warmup=300
  fi
fi

# Older checkpoints encode timing defaults per engine and workload.
legacy_timing=0
legacy_postgres_warmup=300
if [[ -n "${WEBSITE_RUN_DIR:-}" && -f "$WEBSITE_RUN_DIR/settings.txt" ]]; then
  saved_settings="$WEBSITE_RUN_DIR/settings.txt"
  if grep -qx 'timing=one-pass' "$saved_settings"; then
    [[ "$mode" == website-vs && "$timed_warmup" == 0 ]] ||
      die "The checkpoint requires website-vs with one-pass warmup."
    default_warmup=$(sed -n 's/^warmup=//p' "$saved_settings")
    default_measurement=$(sed -n 's/^measurement=//p' "$saved_settings")
  elif grep -qx 'timing=uniform' "$saved_settings"; then
    grouped=0
    default_warmup=$(sed -n 's/^warmup=//p' "$saved_settings")
    default_measurement=$(sed -n 's/^measurement=//p' "$saved_settings")
  else
    grouped=0
    default_warmup=30
    legacy_timing=1
    if grep -qx 'postgres_warmup=60' "$saved_settings"; then
      legacy_postgres_warmup=60
    fi
  fi
fi
warmup=${WEBSITE_WARMUP_SECONDS-$default_warmup}
measurement=${WEBSITE_MEASURE_SECONDS-$default_measurement}

for value in "$warmup" "$measurement" "$probe" "$candidates"; do
  [[ "$value" =~ ^[1-9][0-9]*$ ]] || die "Durations and Vector settings must be positive integers."
done
(( candidates >= 10 && candidates <= 10000 )) || die "ES_VECTOR_CANDIDATES must be from 10 to 10000."
matrix_cases=()
case_clients=(1)
comparison_clients=
es_cases=()
if [[ "$mode" == website-vs ]]; then
  matrix=$(python3 - "$dir/website-vs-matrix.json" "$grouped" <<'PY'
import json
import sys
with open(sys.argv[1]) as source:
    matrix = json.load(source)
print(*matrix["clients"])
if sys.argv[2] == "1":
    print(*matrix["workloads"], sep="\n")
else:
    for clients in matrix["clients"]:
        for case in matrix["workloads"]:
            print(f"{case}_c{clients}")
PY
  )
  read -r -a case_clients <<< "${matrix%%$'\n'*}"
  while IFS= read -r item; do matrix_cases+=("$item"); done <<< "${matrix#*$'\n'}"
  if (( grouped )); then comparison_clients=$(IFS=,; printf '%s' "${case_clients[*]}"); fi
fi

if [[ "$es_homepage_only" == 1 ]]; then
  (( grouped )) || die "WEBSITE_ES_HOMEPAGE_ONLY requires one-pass website-vs."
  skip_es_vector=1
  es_matrix=$(python3 - "$dir/website-vs-matrix.json" <<'PY_MATRIX'
import json
import sys
with open(sys.argv[1]) as source:
    matrix = json.load(source)
print(*matrix["homepageElasticsearch"].values())
PY_MATRIX
  )
  read -r -a es_cases <<< "$es_matrix"
fi

if (( plan )); then
  printf '%s, engines: %s\n' "$mode" "${engines[*]}"
  if (( legacy_timing )); then
    printf 'Resuming with the checkpoint timing settings.\n'
  elif (( grouped )); then
    printf 'Each workload: one term pass capped at %ss, then %ss measured at %s clients\n' \
      "$warmup" "$measurement" "${case_clients[*]}"
  else
    printf 'Each case: %ss warmup, %ss measured\n' "$warmup" "$measurement"
  fi
  if [[ "$mode" == website-vs && ( "$suite" == all || "$suite" == hn ) ]]; then
    if (( grouped )); then
      printf '%s HN workload groups per engine\n' "${#matrix_cases[@]}"
    else
      printf '%s HN cases per engine\n' "${#matrix_cases[@]}"
    fi
    printf '  %s\n' "${matrix_cases[@]}"
    if [[ "$es_homepage_only" == 1 && ( -z "$selected" || "$selected" == elasticsearch ) ]]; then
      printf 'Elasticsearch runs only these homepage cases at 1 client: %s\n' "${es_cases[*]}"
    fi
  elif [[ "$mode" == website-home ]]; then
    printf 'HN Text, Filters, and Facets\n'
  fi
  if [[ ( "$suite" == all || "$suite" == joins ) && "$selected" != elasticsearch ]]; then
    printf 'Stack Overflow Joins (ParadeDB and Postgres), clients: %s\n' "${case_clients[*]}"
  fi
  if [[ ( "$suite" == all || "$suite" == vector ) && "$selected" != elasticsearch && "$selected" != postgres ]]; then
    printf 'ParadeDB Vector: probe %s, clients: %s\n' "$probe" "${case_clients[*]}"
  fi
  if [[ "$skip_es_vector" == 0 && "$selected" != paradedb && "$selected" != postgres ]]; then
    printf 'Serverless Vector: num_candidates %s, clients: %s\n' "$candidates" "${case_clients[*]}"
  fi
  exit 0
fi

load_cloud_env() {
  local env_file=${ELASTICSEARCH_ENV_FILE:-"$HOME/.env"}
  [[ -r "$env_file" ]] || die "Cannot read the Elasticsearch environment file at $env_file"
  set +x
  set -a
  # The host's shell environment file contains the Serverless credentials.
  # shellcheck source=/dev/null
  source "$env_file" || die "Could not load the Elasticsearch environment file."
  set +a
  if [[ ! "${ELASTICSEARCH_URL:-}" =~ ^https://[^/@]+(/|$) || -z "${ELASTICSEARCH_API_KEY:-}" ]]; then
    die "The Elasticsearch environment file must set ELASTICSEARCH_URL and ELASTICSEARCH_API_KEY."
  fi
}

[[ -x "$k6_bin" ]] || die "Missing the benchmarker k6 binary at $k6_bin"
k6_bin="$(cd -- "$(dirname -- "$k6_bin")" && pwd)/$(basename -- "$k6_bin")"
for script in "${scripts[@]}"; do
  path="$(script_dir "$script")/$script.js"
  [[ -r "$path" ]] || die "Missing $path"
done
if (( grouped )); then
  "$k6_bin" inspect - >/dev/null <<'JS' || die 'One-pass warmup requires a k6 build with benchmarker warmupOnce support.'
import db from "k6/x/database";
if (typeof db.backends({ backends: [] }).warmupOnce !== "function")
  throw new Error("Missing warmupOnce");
export default function () {}
JS
fi

for engine in "${engines[@]}"; do
  if [[ "$engine" == elasticsearch && "$skip_es_vector" == 0 ]]; then (load_cloud_env); fi
done

mkdir -p "$dir/results"
exec 9>"${WEBSITE_LOCK_FILE:-"$dir/results/.homepage-containers.lock"}"
flock -n 9 || die "Another website benchmark is active."
if pgrep -x loader >/dev/null || pgrep -x k6 >/dev/null; then
  die "A benchmarker loader or k6 process is active."
fi
docker inspect --type container "${containers[@]}" >/dev/null
taskset -c "$db_cpus" true
taskset -c "$client_cpus" true

if [[ -n "${WEBSITE_RUN_DIR:-}" ]]; then
  mkdir -p "$WEBSITE_RUN_DIR"
  run_dir=$(cd -- "$WEBSITE_RUN_DIR" && pwd)
else
  run_dir=$(mktemp -d "$dir/results/$mode-$(date -u +%Y%m%dT%H%M%SZ)-XXXXXX")
fi

manifest="$run_dir/settings.txt"
recorded_warmup=$warmup
recorded_measurement=$measurement
if (( legacy_timing )); then
  recorded_warmup=${WEBSITE_WARMUP_SECONDS-default}
  recorded_measurement=${WEBSITE_MEASURE_SECONDS-default}
fi
settings=$(printf '%s\n' \
  "mode=$mode" "warmup=$recorded_warmup" "measurement=$recorded_measurement" \
  "probe=$probe" "es_candidates=$candidates" \
  "db_cpus=$db_cpus" "client_cpus=$client_cpus")
if (( grouped )); then
  settings+=$'\n''timing=one-pass'
elif (( ! legacy_timing )); then
  settings+=$'\n''timing=uniform'
elif [[ "$mode" == website-home && "$legacy_postgres_warmup" == 60 ]]; then
  settings+=$'\n''postgres_warmup=60'
fi
if [[ "$skip_es_vector" == 1 ]]; then
  settings+=$'\n''skip_es_vector=1'
fi
if [[ "$es_homepage_only" == 1 ]]; then
  settings+=$'\n''es_homepage_only=1'
fi
if [[ -n "$expected_paradedb_version" ]]; then
  settings+=$'\n'"paradedb_version=$expected_paradedb_version"
fi
if [[ -n "${WEBSITE_SOURCE_URL:-}" ]]; then
  settings+=$'\n'"source_url=$WEBSITE_SOURCE_URL"
fi
if [[ -f "$manifest" ]]; then
  [[ "$(cat "$manifest")" == "$settings" ]] || die "Run settings differ from $manifest"
else
  printf '%s\n' "$settings" > "$manifest"
fi
printf 'Website benchmark results: %s\n' "$run_dir"

active_container=
cleanup() {
  if [[ -n "$active_container" ]]; then
    docker stop --time 60 "$active_container" >/dev/null
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

wait_for_health() {
  local container=$1 state attempt
  for ((attempt = 0; attempt < 90; attempt++)); do
    state=$(docker inspect --format '{{.State.Status}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$container")
    case "$state" in
      'running healthy'|'running none') return 0 ;;
      'running starting') sleep 2 ;;
      *) break ;;
    esac
  done
  die "$container did not become healthy ($state)."
}

run_case() {
  local engine=$1 name=$2 script=$3 backend=$4 clients=${5:-1}
  local outputs="$run_dir/$engine" target attempt path
  path="$(script_dir "$script")/$script.js"
  local case_warmup=$warmup case_measurement=$measurement
  local grouped_clients=$comparison_clients
  if [[ "$engine" == elasticsearch && "$es_homepage_only" == 1 ]]; then grouped_clients=1; fi
  if (( legacy_timing )); then
    local legacy_warmup=30 legacy_measurement=30
    case "$mode:$engine:$script" in
      *:elasticsearch:homepage-vector) legacy_warmup=10; legacy_measurement=50 ;;
      website-vs:*:website-vs|website-vs:*:homepage-joins) legacy_measurement=300 ;;
      website-home:postgres:*) legacy_warmup=$legacy_postgres_warmup ;;
    esac
    case_warmup=${WEBSITE_WARMUP_SECONDS-$legacy_warmup}
    case_measurement=${WEBSITE_MEASURE_SECONDS-$legacy_measurement}
  fi
  target="$outputs/$name"
  if [[ -s "$target/dashboard.json" && -s "$target/summary.json" ]]; then
    printf 'Already collected %s/%s\n' "$engine" "$name"
    return
  fi
  [[ ! -e "$target" ]] || die "Incomplete result directory: $target"
  mkdir -p "$outputs"
  attempt=$(mktemp -d "$outputs/.$name-XXXXXX")
  printf 'Running %s/%s\n' "$engine" "$name"
  (
    cd "$attempt" || exit 1
    unset ELASTICSEARCH_URL ELASTICSEARCH_API_KEY
    if [[ "$script" == homepage-vector && "$engine" == elasticsearch ]]; then
      load_cloud_env
    fi
    taskset -c "$client_cpus" "$k6_bin" run --quiet --no-color \
      --out dashboard=json --summary-export summary.json \
      -e "HOMEPAGE_BACKEND=$backend" -e "WEBSITE_VS_CASE=$name" \
      -e "WEBSITE_CASE_CLIENTS=$clients" \
      -e "WEBSITE_COMPARISON_CLIENTS=$grouped_clients" \
      -e "WEBSITE_WARMUP_SECONDS=$case_warmup" -e "WEBSITE_MEASURE_SECONDS=$case_measurement" \
      -e "PARADEDB_VECTOR_PROBE=$probe" -e "ES_VECTOR_CANDIDATES=$candidates" \
      "$path" 2>&1 | tee run.log
  ) || die "Benchmark failed. Log and partial data: $attempt"
  local dashboards=("$attempt"/dashboard_*.json)
  [[ "${#dashboards[@]}" == 1 && -s "${dashboards[0]}" && -s "$attempt/summary.json" ]] ||
    die "Missing dashboard or summary: $attempt"
  mv -- "${dashboards[0]}" "$attempt/dashboard.json"
  mv -- "$attempt" "$target"
}

run_join_or_vector() {
  local engine=$1 workload=$2 backend=$3 clients name
  if (( grouped )); then
    run_case "$engine" "$workload" "homepage-$workload" "$backend"
    return
  fi
  for clients in "${case_clients[@]}"; do
    name=$workload
    if [[ "$mode" == website-vs ]]; then
      name="$workload-c$clients"
      # Earlier comparison runs saved the single-client case without a suffix.
      if [[ "$clients" == 1 && -e "$run_dir/$engine/$workload" ]]; then
        name=$workload
      fi
    fi
    run_case "$engine" "$name" "homepage-$workload" "$backend" "$clients"
  done
}

docker stop --time 60 "${containers[@]}" >/dev/null
docker update --cpuset-cpus "$db_cpus" "${containers[@]}" >/dev/null
for engine in "${engines[@]}"; do
  backend=$engine
  if [[ "$engine" == postgres ]]; then backend=fts; fi
  active_container=$(container_for "$engine")
  printf 'Starting %s on CPUs %s\n' "$active_container" "$db_cpus"
  docker start "$active_container" >/dev/null
  wait_for_health "$active_container"
  if [[ -n "$expected_paradedb_version" || "$suite" != all ]]; then
    [[ "$(docker inspect --format '{{.HostConfig.NanoCpus}} {{.HostConfig.Memory}}' "$active_container")" == "4000000000 8589934592" ]] ||
      die "$active_container must be configured for 4 CPUs and 8 GiB."
    if [[ "$engine" == paradedb && -n "$expected_paradedb_version" ]]; then
      version_database=benchmark
      if [[ "$suite" == joins ]]; then version_database=benchmark_joins; fi
      actual_version=$(docker exec "$active_container" psql -XAt -v ON_ERROR_STOP=1 -U postgres -d "$version_database" -c "SELECT extversion FROM pg_extension WHERE extname = 'pg_search'")
      [[ "$actual_version" == "$expected_paradedb_version" ]] ||
        die "Expected pg_search $expected_paradedb_version, found ${actual_version:-no extension}."
    fi
  fi
  if [[ "$mode" == website-home ]]; then
    run_case "$engine" two-term homepage-two-term "$backend"
  elif [[ "$suite" == all || "$suite" == hn ]]; then
    matrix_backend=$backend
    if [[ "$engine" == elasticsearch ]]; then matrix_backend=es; fi
    cases=("${matrix_cases[@]}")
    if [[ "$engine" == elasticsearch && "$es_homepage_only" == 1 ]]; then
      cases=("${es_cases[@]}")
    fi
    for name in "${cases[@]}"; do
      if (( grouped )); then
        run_case "$engine" "$name" website-vs "$matrix_backend"
      else
        run_case "$engine" "$name" website-vs "$matrix_backend" "${name##*_c}"
      fi
    done
  fi

  if [[ ( "$suite" == all || "$suite" == joins ) && "$engine" != elasticsearch ]]; then
    run_join_or_vector "$engine" joins "$backend"
  fi
  if [[ ( "$suite" == all || "$suite" == vector ) && "$engine" == paradedb ]]; then
    run_join_or_vector "$engine" vector "$backend"
    if [[ -n "$expected_paradedb_version" ]]; then
      python3 "$(script_dir homepage-vector)/check_paradedb_vector_recall.py" \
        --container "$active_container" --probe "$probe" \
        --fixtures "$dir/../datasets/cohere-10m/k6" \
        --output "$run_dir/paradedb/vector-recall.json"
    fi
  fi
  cleanup
  active_container=

  if [[ "$engine" == elasticsearch && "$skip_es_vector" == 0 ]]; then
    run_join_or_vector "$engine" vector "$backend"
  fi
done
printf 'Finished. Results: %s\n' "$run_dir"
