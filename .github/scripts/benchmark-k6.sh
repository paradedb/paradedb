#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob

mode="$1"
root="$PWD"
results="$root/benchmarker/results"
manifest="$(realpath "$OPERATING_POINTS")"
workload_script="$(realpath "$K6_SCRIPT")"
context="$root/benchmark-artifacts/result-context.md"
client_cores=64-67
threshold_failure=99
mkdir -p "$results"

if [ "$mode" = measure ]; then
  if ! grep -qF 'Published k6 latency and QPS are measured without perf.' "$context"; then
    printf '\nPublished k6 latency and QPS are measured without perf. PostgreSQL profiles come from a separate, shorter pass and do not contribute to published timings.\n' \
      >>"$context"
  fi
fi

points="$(jq -r '.[] | select(.reached) | .name' "$manifest")"
while IFS= read -r point; do
  [ -n "$point" ] || continue
  case "$point" in
    */* | . | ..)
      echo "Invalid benchmark workload name: $point" >&2
      exit 1
      ;;
  esac
  k6_command=(
    taskset -c "$client_cores" "$root/benchmarker/k6" run --out "dashboard=json,html"
    -e "PARADEDB_URL=$PARADEDB_URL"
    -e "OPERATING_POINTS=$manifest"
    -e "OPERATING_POINT=$point"
    -e "QUERY_VECTORS=$root/benchmark-artifacts/query_vectors.json"
    -e "PROFILE_CONTAINER=$PROFILE_CONTAINER"
  )
  if [ "$mode" = profile ]; then
    if [ ! -f "$results/$point.json" ]; then continue; fi
    output="$root/benchmark-profiles/$PROFILE_CONTAINER/$RESULTS_DATASET/$point"
    mkdir -p "$output"
    (
      cd "$output"
      bash "$root/.github/scripts/profile-postgres.sh" "$PROFILE_CONTAINER" "$output" -- \
        "${k6_command[@]}" -e "WARMUP_SECONDS=$WARMUP_SECONDS" \
        -e "DURATION_SECONDS=$DURATION_SECONDS" "$workload_script"
    )
    continue
  fi

  output="$(mktemp -d "$root/benchmark-artifacts/k6.XXXXXXXX")"
  if (cd "$output" && "${k6_command[@]}" "$workload_script"); then
    jsons=("$output"/dashboard_*.json)
    htmls=("$output"/dashboard_*.html)
    test "${#jsons[@]}" -eq 1 && test "${#htmls[@]}" -eq 1
    mv "${jsons[0]}" "$results/$point.json"
    mv "${htmls[0]}" "$results/$point.html"
    if ! jq -e 'any(.runs[]?.queries[]?.latencies[]?; true)' "$results/$point.json" >/dev/null; then
      printf "\n- No completed measurement samples for \`%s\`.\n" "$point" >>"$context"
    fi
    rmdir "$output"
  else
    status="$?"
    mv "$output" "$root/benchmark-artifacts/failed-k6-$point"
    if [ "$status" -ne "$threshold_failure" ] || [ "$FAIL_ON_QUERY_ERROR" != false ]; then
      exit "$status"
    fi
    printf "\n- Skipped \`%s\` after a failed query check.\n" "$point" >>"$context"
  fi
done <<<"$points"
