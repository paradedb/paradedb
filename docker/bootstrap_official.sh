#!/bin/sh
set -eu
export PGUSER="$POSTGRES_USER"

initialize() {
  psql -v ON_ERROR_STOP=1 -d "$1" <<'EOSQL'
SELECT 'CREATE EXTENSION IF NOT EXISTS vector'
FROM pg_available_extension_versions AS version
JOIN pg_available_extensions AS extension
  ON version.name = extension.name AND version.version = extension.default_version
WHERE version.name = 'pg_search' AND 'vector' = ANY(version.requires)
\gexec
CREATE EXTENSION IF NOT EXISTS pg_search;
EOSQL
}

initialize template1
[ "$POSTGRES_DB" = paradedb ] || psql -d postgres -c 'CREATE DATABASE paradedb'
initialize "$POSTGRES_DB"
