#!/usr/bin/env bash
set -euo pipefail

major="$1"
output="$2"
[[ "$major" =~ ^[0-9]+$ ]] || exit 1

docker compose config --format json | jq \
  --arg pgdata "/var/lib/postgresql/${major}/docker" '
  .services.paradedb.environment.PGDATA = $pgdata
  | .services.paradedb.volumes |= map(
      if .target | test("^/var/lib/postgresql/([0-9]+/docker|data)/?$") then
        .target = $pgdata
      else . end
    )
  ' > "$output"
