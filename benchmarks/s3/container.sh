#!/usr/bin/env bash
set -euo pipefail
export SEGMENT_DOCKER=true
export BENCH_URL="${PARADEDB_URL:-postgresql://postgres:postgres@127.0.0.1:5432/benchmark}"
if [[ "$1" == prepare && "$SEGMENT_MODE" == s3 ]]; then
  docker exec -i -u postgres paradedb sh -ec '
    umask 077
    mkdir -p "$HOME/.aws"
    set -C
    cat > "$HOME/.aws/credentials"
    mkdir -m 700 /tmp/segment-cache
  ' <"$SEGMENT_WORK/credentials"
  node "$SEGMENT_SCRIPT" config /tmp/segment-cache
fi
docker restart paradedb
timeout 300 bash -c 'until docker exec paradedb pg_isready -h 127.0.0.1 -p 5432; do sleep 2; done'
if [[ "$1" == probe ]]; then
  node "$SEGMENT_SCRIPT" probe
fi
