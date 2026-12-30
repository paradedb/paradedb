#!/usr/bin/env bash
set -euo pipefail
cd "$SOURCE_DIR/pg_search"
cargo pgrx stop "pg$PG_VERSION"
if [[ "$SEGMENT_MODE" == s3 ]]; then
  unset AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_SESSION_TOKEN AWS_PROFILE
  export AWS_SHARED_CREDENTIALS_FILE="$SEGMENT_WORK/credentials"
fi
cargo pgrx start "pg$PG_VERSION"
