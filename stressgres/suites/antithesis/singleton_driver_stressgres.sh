#!/bin/bash
#
# Workload only. Whichever first_ command ran this timeline built its suite's schema
# fault-free and published it at WORKLOAD_LINK, so we connect with --skip-setup and run that
# workload under active faults. No teardown: the schema is left in place for the rest of the
# timeline.

set -Eeuo pipefail

# shellcheck source=stressgres/suites/antithesis/helper_suite_setup.sh
source "$(dirname "$(readlink -f "$0")")/helper_suite_setup.sh"

# anytime_recovery_liveness.sh creates this file while faults are paused.
GRACE_FILE=/tmp/stressgres-reconnect-grace

# Sample the primary independently of the workers. A timed-out client may have
# disconnected while its backend is still holding locks. Include idle transactions
# and short-lived blockers, but keep SQL and connection details out of the log.
sample_recovery() {
  while sleep 5; do
    [[ -f "${GRACE_FILE}" ]] || continue
    if ! timeout -k 1s 3s psql "${PARADEDB_ADMIN_CONN}" -XqAt -v ON_ERROR_STOP=1 2>/dev/null <<'SQL'
SELECT 'recovery backend ' || row_to_json(b)
FROM (
    SELECT pid, datname, backend_type, state, wait_event_type, wait_event,
           now() - query_start AS query_age, now() - xact_start AS xact_age,
           pg_blocking_pids(pid) AS blockers
    FROM pg_stat_activity
    WHERE pid <> pg_backend_pid() AND (state = 'active' OR xact_start IS NOT NULL)
    ORDER BY pid
) b;

SELECT 'recovery standbys ' || COALESCE(json_agg(r), '[]'::json)
FROM (
    SELECT application_name, state, sync_state,
           pg_wal_lsn_diff(pg_current_wal_lsn(), flush_lsn) AS unflushed_bytes
    FROM pg_stat_replication
) r;
SQL
    then
      echo "Recovery diagnostics unavailable" >&2
    fi
  done
}
sample_recovery &
sampler=$!
trap 'kill "$sampler" 2>/dev/null || true' EXIT

# Short runtime: the fuzzer branches across many short timelines, so a fast run covers more
# fault schedules per budget. reconnect-grace > runtime, so connectivity faults never fail
# the run; the liveness assertions judge recovery.
echo ""
echo "Running Stressgres workload from ${WORKLOAD_LINK}..."
"${STRESSGRES}" headless "${WORKLOAD_LINK}" --skip-setup --runtime 100000 --log-interval-ms 10000 --operation-timeout 10000 --reconnect-grace 200000 --reconnect-grace-file "${GRACE_FILE}"

echo ""
echo "Stressgres workload complete!"
