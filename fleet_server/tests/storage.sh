#!/usr/bin/env bash
# Copyright (c) 2023-2026 ParadeDB, Inc.
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Requires PostgreSQL with pg_search installed, fleet_server, MinIO and Python 3 on PATH.
# Everything runs in disposable directories. Both the coordinator and PostgreSQL use private sockets.
set -euo pipefail

dir=$(mktemp -d /tmp/pdb-storage.XXXXXXXX)
inventory_sql=$(dirname "$0")/../inventory.sql
clean=(env -i PATH="$PATH" HOME="$dir")
socket=$dir/coordinator.sock
coordinator=
minio=
control=("${clean[@]}" PARADEDB_FLEET_SOCKET="$socket" pg_ctl -D "$dir/data" -s -w)
sql=("${clean[@]}" PGOPTIONS='-c statement_timeout=120000 -c max_parallel_workers_per_gather=0 -c client_min_messages=warning' psql -X -qAt -h "$dir" -U postgres -v ON_ERROR_STOP=1)
stop_root() {
  if [[ -n ${coordinator:-} ]]; then
    kill "$coordinator" 2>/dev/null || true
    wait "$coordinator" 2>/dev/null || true
    unset coordinator
    rm -f "$socket"
  fi
}
cleanup() {
  local code=$?
  if ((code)); then tail -n 15 "$dir"/*.log || true; fi
  stop_root
  if [[ -n ${minio:-} ]]; then
    kill "$minio" 2>/dev/null || true
    wait "$minio" 2>/dev/null || true
  fi
  if [[ -e "$dir/data/postmaster.pid" ]]; then "${control[@]}" stop -m immediate; fi
  rm -rf "$dir"
}
trap cleanup EXIT

"${clean[@]}" initdb -D "$dir/data" -U postgres --no-locale --encoding=UTF8 -A trust >/dev/null
cat >>"$dir/data/postgresql.conf" <<PG
listen_addresses = ''
unix_socket_directories = '$dir'
shared_preload_libraries = 'pg_search'
PG
start_pg() { "${control[@]}" start -l "$dir/postgres.log"; }
start_pg
query() { "${sql[@]}" -c "$1"; }
query "CREATE EXTENSION pg_search CASCADE;
CREATE TABLE docs(id bigint PRIMARY KEY, body text, big text)
  USING paradedb_heap WITH (autovacuum_enabled=false);
INSERT INTO docs SELECT i, 'alpha',
    (SELECT string_agg(md5((11*i+j)::text),'') FROM generate_series(0,9) j)
  FROM generate_series(1,64000) i;"
query 'CREATE INDEX local_idx ON docs USING paradedb(id, body)'
[[ $(query 'SELECT count(*) FROM docs WHERE id @@@ pdb.all()') == 64000 ]]
query 'DROP INDEX local_idx'
build="ON docs USING paradedb(id,body,(big::pdb.literal))
  WITH (remote_storage=true,target_segment_count=1,mutable_segment_rows=0,
        layer_sizes='0',background_layer_sizes='0')"
if query "CREATE INDEX offline $build" 2>"$dir/expected"; then exit 1; fi
grep -q 'upload segments/' "$dir/expected"
[[ $(query "SELECT to_regclass('offline') IS NULL") == t ]]

port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
host=127.0.0.1:$port
secret=$(python3 -c 'import secrets; print(secrets.token_hex(16))')
bucket=pdb-storage-test
mkdir -p "$dir/objects/$bucket"
"${clean[@]}" MINIO_BROWSER=off MINIO_ROOT_USER=storage-test MINIO_ROOT_PASSWORD="$secret" \
  minio server "$dir/objects" --address "$host" >"$dir/minio.log" 2>&1 &
minio=$!
"${clean[@]}" python3 - "$host" <<'PY'
import sys, time, urllib.request
for _ in range(200):
    try:
        urllib.request.urlopen(f"http://{sys.argv[1]}/minio/health/ready", timeout=1).close()
        break
    except OSError:
        time.sleep(0.05)
else:
    raise TimeoutError("MinIO startup")
PY
fleet=("${clean[@]}" AWS_ACCESS_KEY_ID=storage-test AWS_SECRET_ACCESS_KEY="$secret" fleet_server)
store=(--endpoint "http://$host" --bucket "$bucket" --prefix isolated --region us-east-1)
start_root() {
  "${fleet[@]}" root --socket "$socket" "${store[@]}" >>"$dir/root.log" 2>&1 &
  coordinator=$!
  for ((i = 0; i < 200; i++)); do
    if [[ -S "$socket" ]]; then return; fi
    sleep 0.05
  done
  return 1
}
verify() {
  local expected
  expected=$(query 'SELECT count(*) FROM docs')
  for enabled in on off; do
    [[ $(query "SET paradedb.enable_remote_scan=$enabled; SELECT count(*) FROM docs WHERE id @@@ pdb.all()") == "$expected" ]]
    [[ $(query "SET paradedb.enable_remote_scan=$enabled; SELECT count(*) FROM docs WHERE body ||| 'alpha'") == "$1" ]]
  done
  query 'SET paradedb.enable_remote_scan=on; EXPLAIN ANALYZE SELECT count(*) FROM docs WHERE id @@@ pdb.all()' | grep -E 'Remote Segments: [1-9]'
}
start_root
query "CREATE INDEX CONCURRENTLY live $build"
verify 64000
mixed=$(query "BEGIN;
UPDATE docs SET body='pear' WHERE id=64000;
DELETE FROM docs WHERE id=63999;
INSERT INTO docs VALUES (64001,'alpha','');
SAVEPOINT s;
DELETE FROM docs WHERE id<=100;
SELECT count(*) FROM docs WHERE body ||| 'alpha';
ROLLBACK TO s;
SELECT count(*) FROM docs WHERE body ||| 'alpha';
SELECT id FROM docs WHERE body ||| 'alpha' ORDER BY id DESC LIMIT 2;
ROLLBACK")
[[ $mixed == $'63899\n63999\n64001\n63998' ]]
verify 64000
query 'BEGIN; DROP INDEX live; ROLLBACK;
CREATE TABLE old_slots AS SELECT ctid AS tid FROM docs WHERE id%4=0;
DELETE FROM docs WHERE id%4=0'
verify 48000
stop_root
query 'VACUUM (FREEZE, INDEX_CLEANUP ON) docs'
query 'DELETE FROM docs WHERE id%4=1'
query 'VACUUM (FREEZE, INDEX_CLEANUP ON) docs'
[[ $(query "SELECT sum(num_deleted) FROM pdb.index_info('live')") == 32000 ]]
"${control[@]}" stop -m immediate
start_pg
start_root
verify 32000
query "INSERT INTO docs SELECT i, 'pear', '' FROM generate_series(64001,96000) i"
[[ $(query 'SELECT EXISTS(SELECT FROM docs d JOIN old_slots s ON d.ctid=s.tid WHERE id>64000)') == t ]]
verify 32000
"${sql[@]}" -f "$inventory_sql" >"$dir/backup"
query 'REINDEX INDEX CONCURRENTLY live'
verify 32000
stop_root

sleep 1
cutoff=$(date +%s)
sleep 1
owner=$(query 'SELECT system_identifier FROM pg_control_system()')
for db in template1 postgres; do "${sql[@]}" -d "$db" -f "$inventory_sql" >"$dir/$db"; done
inventory=("${fleet[@]}" inventory "${store[@]}" --before "$cutoff" --system-id "$owner" --roots "$dir/postgres")
if "${inventory[@]}" >"$dir/incomplete" 2>"$dir/expected"; then exit 1; fi
grep -q 'missing one or more database inventories' "$dir/expected"
[[ ! -s "$dir/incomplete" ]]
inventory+=(--roots "$dir/template1")
"${inventory[@]}" >"$dir/candidates"
grep -Eq '\.(term|fast)\.1$' "$dir/candidates"
"${inventory[@]}" --retain "$dir/backup" >"$dir/protected"
[[ ! -s "$dir/protected" ]]
echo 'Storage lifecycle passed'
