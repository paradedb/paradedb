#!/usr/bin/env bash
# Copyright (c) 2023-2026 ParadeDB, Inc.
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Run only on a disposable database and dedicated coordinator.
# psql -X -v rows=4800000 -v segments=24 -f scale.sql
# PGDATABASE=bench ./scale.sh /path/to/coordinator-workers-file 1 2 4 8
set -euo pipefail
: "${PGDATABASE:?Set PGDATABASE to a disposable benchmark database}"
members=${1:?Pass the dedicated coordinator workers file}
shift
[[ -f $members && ! -L $members && $# -gt 0 ]] || exit 2
scratch=$(mktemp -d "$(dirname "$members")/scale.XXXXXXXX")
cp -p "$members" "$scratch/original"
restore() {
  mv "$scratch/original" "$members"
  rm -rf "$scratch"
}
trap restore EXIT
tr ',' '\n' <"$members" | awk 'NF { print $1 }' >"$scratch/peers"
export PGOPTIONS="${PGOPTIONS:-} -c max_parallel_workers_per_gather=0 -c jit=off"
sql=(psql -X -qAt -v ON_ERROR_STOP=1)
filter='id % 97 <> 0 AND (id % 3 = 0 OR id % 7 <> 0)'
query="SELECT tenant, count(*), sum(amount) FROM fleet_bench WHERE body ||| 'search' GROUP BY tenant ORDER BY tenant"
printf '%s;\n' "$query" >"$scratch/group.sql"
"${sql[@]}" -c "SET paradedb.enable_custom_scan=off; SET paradedb.enable_aggregate_custom_scan=off;
SELECT tenant, count(*), sum(amount) FROM fleet_bench WHERE $filter GROUP BY tenant ORDER BY tenant" >"$scratch/oracle"

for workers in "$@"; do
  [[ $workers =~ ^[1-9][0-9]*$ && $workers -le $(wc -l <"$scratch/peers") ]] || exit 2
  head -n "$workers" "$scratch/peers" >"$scratch/next"
  mv "$scratch/next" "$members"
  "${sql[@]}" -c "$query" >"$scratch/result"
  diff -u "$scratch/oracle" "$scratch/result"
  plan=$("${sql[@]}" -c "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) $query")
  echo "$plan"
  grep -Eq "Search Workers: $workers$" <<<"$plan"
  grep -Eq 'Remote Segments: [1-9]' <<<"$plan"
  for clients in 1 "${CLIENTS:-6}"; do
    printf 'workers=%s clients=%s\n' "$workers" "$clients"
    pgbench -n -c "$clients" -j "$clients" -T "${SECONDS_PER_RUN:-10}" -f "$scratch/group.sql"
  done
done
