#!/usr/bin/env bash

set -euo pipefail

# If you don't want check the snippets for all languages at once, pass in the list you'd like to check:
# scripts/smoke_test_code_snippets.sh sql rails
ORMS=${*:-'sql prisma drizzle django sqlalchemy rails efcore'}

has_target() {
  [[ " $ORMS " == *" $1 "* ]]
}
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
VERIFY_DIR="${SCRIPT_DIR}/verify"
SQL_DIR="${VERIFY_DIR}/sql"
DJANGO_DIR="${VERIFY_DIR}/django"
SQLALCHEMY_DIR="${VERIFY_DIR}/sqlalchemy"
RAILS_DIR="${VERIFY_DIR}/rails"
EFCORE_DIR="${VERIFY_DIR}/efcore"
PARADEDB_HOST="${PARADEDB_HOST:-localhost}"
PARADEDB_PORT="${PARADEDB_PORT:-28819}"
PARADEDB_DATABASE="${PARADEDB_DATABASE:-postgres}"
PARADEDB_USER="${PARADEDB_USER:-$(id -un)}"
PARADEDB_PASSWORD="${PARADEDB_PASSWORD:-}"
PYTHON_ENV_DIR="$(mktemp -d -t paradedb-docs-python.XXXXXX)"
PYTHON_BIN="$PYTHON_ENV_DIR/bin/python"
RUBY_GEM_HOME="$(mktemp -d -t paradedb-docs-ruby.XXXXXX)"
JAVASCRIPT_ENV_DIR="$(mktemp -d -t paradedb-docs-javascript.XXXXXX)"
CSHARP_ENV_DIR="$(mktemp -d -t paradedb-docs-csharp.XXXXXX)"

cleanup() {
  rm -rf "$PYTHON_ENV_DIR"
  rm -rf "$RUBY_GEM_HOME"
  rm -rf "$JAVASCRIPT_ENV_DIR"
  rm -rf "$CSHARP_ENV_DIR"
}

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

export PARADEDB_HOST PARADEDB_PORT PARADEDB_DATABASE PARADEDB_USER PARADEDB_PASSWORD
export PGHOST="$PARADEDB_HOST"
export PGPORT="$PARADEDB_PORT"
export PGDATABASE="$PARADEDB_DATABASE"
export PGUSER="$PARADEDB_USER"
export PGPASSWORD="$PARADEDB_PASSWORD"
export DATABASE_URL="${DATABASE_URL:-postgres://${PARADEDB_USER}${PARADEDB_PASSWORD:+:${PARADEDB_PASSWORD}}@${PARADEDB_HOST}:${PARADEDB_PORT}/${PARADEDB_DATABASE}}"

PSQL=(psql -v ON_ERROR_STOP=1)

GREEN=$'\033[32m'
RED=$'\033[31m'
RESET=$'\033[0m'

exit_if_interrupted() {
  local status="$1"

  if [[ $status -eq 130 || $status -eq 143 ]]; then
    exit "$status"
  fi
}

# The Prisma harness appends to the same results while running the tutorial.
export DOCS_SNIPPET_RESULTS="$JAVASCRIPT_ENV_DIR/snippet-results"
: >"$DOCS_SNIPPET_RESULTS"

record_result() {
  local target="$1" status="$2"
  exit_if_interrupted "$status"
  if [[ $status -eq 0 ]]; then
    echo "${GREEN}[SUCCESS]${RESET} $rel_snippet" >&2
    echo "$target passed" >>"$DOCS_SNIPPET_RESULTS"
  else
    echo "${RED}[FAIL]${RESET} $rel_snippet" >&2
    echo "$target failed" >>"$DOCS_SNIPPET_RESULTS"
  fi
}

run_psql_file() {
  local sql_file="$1"
  local output
  local status

  if output="$("${PSQL[@]}" -f "$sql_file" 2>&1 >/dev/null)"; then
    :
  else
    status=$?
    printf '%s\n' "$output" >&2
    exit_if_interrupted "$status"
    return 1
  fi

  if [[ -n "$output" ]]; then
    printf '%s\n' "$output" >&2
  fi

  if [[ -f "${sql_file%.sql}.warning" ]]; then
    local expected_warning
    expected_warning="$(cat "${sql_file%.sql}.warning")"
    if ! grep -F "$expected_warning" <<<"$output" >/dev/null; then
      echo "Expected documented planner warning was not emitted: $expected_warning" >&2
      return 1
    fi
    output="$(grep -Fv "$expected_warning" <<<"$output" || true)"
  fi

  if grep -E '(^|:) WARNING:' <<<"$output" >/dev/null; then
    return 1
  fi
}

create_snippet_indexes() {
  run_psql_file "${SCRIPT_DIR}/create_code_snippet_indexes.sql"
}

drop_snippet_indexes() {
  run_psql_file "${SCRIPT_DIR}/drop_code_snippet_indexes.sql"
}

# Index examples create their own index; queries use the complete fixture.
create_snippet_synonyms() {
  local snippet_file="${1:-}"
  case "${snippet_file##*/}" in
    reference__full-text__synonyms__getting-started__group-001.*)
      run_psql_file "${VERIFY_DIR}/fixtures/synonyms-table.sql"
      ;;
    *)
      run_psql_file "${VERIFY_DIR}/fixtures/synonyms.sql"
      ;;
  esac
}

create_snippet_chunks() {
  local snippet_file="$1"
  case "${snippet_file##*/}" in
    reference__vector__chunked-search__fence-001.sql)
      run_psql_file "${VERIFY_DIR}/fixtures/chunks-drop.sql"
      ;;
    reference__vector__chunked-search__group-001.*)
      run_psql_file "${VERIFY_DIR}/fixtures/chunks-table.sql"
      ;;
    reference__vector__chunked-search__*)
      run_psql_file "${VERIFY_DIR}/fixtures/chunks.sql"
      ;;
  esac
}

prepare_snippet() {
  local index_pattern="$1"
  if [[ ${2:-} == bootstrap ]]; then
    run_psql_file "${SCRIPT_DIR}/bootstrap_code_snippet_tables.sql"
    create_snippet_synonyms "$snippet_file"
  elif [[ $snippet_file == *reference__full-text__synonyms__* ]]; then
    create_snippet_synonyms "$snippet_file"
  fi
  drop_snippet_indexes
  create_snippet_chunks "$snippet_file"
  if ! grep -Eq "$index_pattern" "$snippet_file"; then
    create_snippet_indexes
  fi
}

python3 "${SCRIPT_DIR}/extract_code_snippets.py"

# Make the external-index fixtures available to every ORM harness.
run_psql_file "${SQL_DIR}/reference__filtering-and-sorting__filtering__external-indexes__fence-001.sql"
run_psql_file "${SQL_DIR}/reference__filtering-and-sorting__filtering__external-indexes__fence-013.sql"

if has_target sql; then
  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"
    # Standalone SQL fences already include their setup.
    if [[ $snippet_file == *__group-*.sql ]]; then
      prepare_snippet "$snippet_file"
    fi

    if run_psql_file "$snippet_file"; then
      record_result sql 0
    else
      record_result sql "$?"
    fi
  done < <(find "$SQL_DIR" -type f -name '*.sql' | LC_ALL=C sort)
fi

create_snippet_synonyms

if has_target drizzle; then
  echo "Installing @paradedb/drizzle-paradedb from npm..."
  # Keep the Drizzle version aligned with the integration's peer dependency.
  # Skip peer resolution for Drizzle's unused optional integrations (e.g. effect).
  npm --prefix "$JAVASCRIPT_ENV_DIR" install --legacy-peer-deps \
    "@paradedb/drizzle-paradedb@0.11.0" \
    "drizzle-orm@1.0.0-rc.6" \
    "drizzle-kit@1.0.0-rc.6" \
    "postgres" \
    "tsx"

  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"

    prepare_snippet 'paradedbIndex|CREATE INDEX' bootstrap

    if {
      cat "${SCRIPT_DIR}/drizzle_snippet_harness.ts"
      cat <<TS
// Source: $rel_snippet
TS
      cat "$snippet_file"
      echo "await verifyDocsIndexes();"
      cat <<'TS'

await client.end();
TS
    } | (cd "$JAVASCRIPT_ENV_DIR" && npm exec -- tsx -) >/dev/null; then
      record_result drizzle 0
    else
      record_result drizzle "$?"
    fi
  done < <(find "${VERIFY_DIR}/drizzle" -type f -name '*.ts' | LC_ALL=C sort)
fi

if has_target django; then
  if [[ ! -x "$PYTHON_BIN" ]]; then
    echo "Creating temporary Python environment for Python snippet verification..."
    python3 -m venv "$PYTHON_ENV_DIR"
  fi

  echo "Installing Django ParadeDB client from PyPI..."
  PIP_DISABLE_PIP_VERSION_CHECK=1 "$PYTHON_BIN" -m pip install --quiet --upgrade \
    "django-paradedb==0.22.0" \
    "django~=6.1.0" \
    "django-cte>=2.0" \
    "psycopg[binary]"

  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"
    prepare_snippet "$snippet_file"

    prepare_snippet 'schema_editor\.add_index|CREATE INDEX'

    if {
      cat "${SCRIPT_DIR}/django_snippet_harness.py"
      cat <<PY

# Source: $rel_snippet
PY
      cat "$snippet_file"
    } | "$PYTHON_BIN" - >/dev/null; then
      record_result django 0
    else
      record_result django "$?"
    fi
  done < <(find "$DJANGO_DIR" -type f -name '*.py' | LC_ALL=C sort)
fi

if has_target sqlalchemy; then
  if [[ ! -x "$PYTHON_BIN" ]]; then
    echo "Creating temporary Python environment for Python snippet verification..."
    python3 -m venv "$PYTHON_ENV_DIR"
  fi

  echo "Installing SQLAlchemy ParadeDB client from PyPI..."
  PIP_DISABLE_PIP_VERSION_CHECK=1 "$PYTHON_BIN" -m pip install --quiet --upgrade \
    "sqlalchemy-paradedb==0.22.0" \
    "psycopg[binary]"

  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"
    prepare_snippet "$snippet_file"

    prepare_snippet 'idx\.create|CREATE INDEX'

    if {
      cat <<PY
from sqlalchemy_snippet_harness import MockItem, MockItemGeo, MockItemPath, Order, ArrayDemo, ShopSynonym, Synonym, DocumentChunk, engine

# Source: $rel_snippet
PY
      cat "$snippet_file"
    } | PYTHONPATH="$SCRIPT_DIR${PYTHONPATH:+:$PYTHONPATH}" "$PYTHON_BIN" - >/dev/null; then
      record_result sqlalchemy 0
    else
      record_result sqlalchemy "$?"
    fi
  done < <(find "$SQLALCHEMY_DIR" -type f -name '*.py' | LC_ALL=C sort)
fi

if has_target rails; then
  echo "Installing rails-paradedb from RubyGems..."
  GEM_HOME="$RUBY_GEM_HOME" GEM_PATH="$RUBY_GEM_HOME" \
    gem install --silent --no-document --install-dir "$RUBY_GEM_HOME" \
    "rails-paradedb:0.19.0" \
    "pg" \
    "json:<3"

  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"
    prepare_snippet "$snippet_file"

    prepare_snippet 'add_paradedb_index|CREATE INDEX'

    if {
      cat "${SCRIPT_DIR}/rails_snippet_harness.rb"
      cat <<RUBY

# Source: $rel_snippet
RUBY
      cat "$snippet_file"
    } | RUBYLIB="$SCRIPT_DIR${RUBYLIB:+:$RUBYLIB}" \
      GEM_HOME="$RUBY_GEM_HOME" \
      GEM_PATH="$RUBY_GEM_HOME" \
      ruby - >/dev/null; then
      record_result rails 0
    else
      record_result rails "$?"
    fi
  done < <(find "$RAILS_DIR" -type f -name '*.rb' | LC_ALL=C sort)
fi

if has_target efcore; then
  echo "Installing ParadeDB.EntityFrameworkCore from NuGet..."
  dotnet new console --framework net11.0 --output "$CSHARP_ENV_DIR" >/dev/null
  export DOCS_CONNECTION_STRING="Host=$PGHOST;Port=$PGPORT;Database=$PGDATABASE;Username=$PGUSER;Password=$PGPASSWORD"
  cp "$VERIFY_DIR"/fixtures/*.cs "$CSHARP_ENV_DIR/"
  dotnet add "$CSHARP_ENV_DIR" package ParadeDB.EntityFrameworkCore \
    --version 0.12.0 \
    >/dev/null
  dotnet restore "$CSHARP_ENV_DIR" -p:NuGetAudit=false >/dev/null

  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"

    prepare_snippet 'CREATE INDEX|modelBuilder\.' bootstrap

    while IFS= read -r harness_line; do
      if [[ $harness_line == "// __PARADEDB_SNIPPET__" ]]; then
        if ! grep -Fq 'modelBuilder.' "$snippet_file"; then
          printf '// Source: %s\n' "$rel_snippet"
          cat "$snippet_file"
        fi
      elif [[ $harness_line == "        // __PARADEDB_MODEL_SNIPPET__" ]]; then
        if grep -Fq 'modelBuilder.' "$snippet_file"; then
          printf '        // Source: %s\n' "$rel_snippet"
          sed 's/^/        /' "$snippet_file"
        fi
      else
        printf '%s\n' "$harness_line"
      fi
    done <"${SCRIPT_DIR}/efcore_snippet_harness.cs" >"${CSHARP_ENV_DIR}/Program.cs"

    DOCS_EXPECT_INDEX=false
    if grep -Fq "modelBuilder." "$snippet_file"; then
      DOCS_EXPECT_INDEX=true
    fi
    export DOCS_EXPECT_INDEX

    if dotnet run --no-restore --project "$CSHARP_ENV_DIR"; then
      record_result efcore 0
    else
      record_result efcore "$?"
    fi
  done < <(find "$EFCORE_DIR" -type f -name '*.cs' | LC_ALL=C sort)
fi

read -r -a setup_targets <<<"$ORMS"
python3 "${SCRIPT_DIR}/smoke_test_getting_started.py" "${setup_targets[@]}"
