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
RAILS_DIR="${VERIFY_DIR}/rails"
SQLALCHEMY_DIR="${VERIFY_DIR}/sqlalchemy"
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

# Each CodeGroup has one setup file shared by SQL and all ORMs.
prepare_snippet() {
  local filename="${1##*/}"
  run_psql_file "$VERIFY_DIR/fixtures/${filename%.*}.sql"
}

python3 "${SCRIPT_DIR}/extract_code_snippets.py"

sql_pass_count=0
sql_fail_count=0
if has_target sql; then
  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"
    # Standalone SQL fences already include their setup.
    if [[ $snippet_file == *__group-*.sql ]]; then
      prepare_snippet "$snippet_file"
    fi

    if run_psql_file "$snippet_file"; then
      echo "${GREEN}[SUCCESS]${RESET} $rel_snippet" >&2
      sql_pass_count=$((sql_pass_count + 1))
    else
      echo "${RED}[FAIL]${RESET} $rel_snippet" >&2
      sql_fail_count=$((sql_fail_count + 1))
    fi
  done < <(find "$SQL_DIR" -type f -name '*.sql' | LC_ALL=C sort)
fi

# Compile each client's examples together, then run each with a fresh SQL fixture.
run_typescript_snippets() {
  local target="$1" project="$2" close="$3" runner="$4"
  local snippet_file rel_snippet
  ts_pass_count=0
  ts_fail_count=0
  for snippet_file in "$VERIFY_DIR/$target"/*.ts; do
    # REPL examples must parse as JavaScript even when the project uses TypeScript.
    node --input-type=module --check <"$snippet_file"
    {
      cat "$project/bindings.ts" "$snippet_file"
      echo "await $close;"
    } >"$project/${snippet_file##*/}"
  done
  (cd "$project" && ./node_modules/.bin/tsc --noEmit --strict --skipLibCheck \
    --module nodenext --target esnext --allowImportingTsExtensions --resolveJsonModule --types node ./*.ts)

  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"
    prepare_snippet "$snippet_file"
    if (cd "$project" && "$runner" "${snippet_file##*/}"); then
      echo "${GREEN}[SUCCESS]${RESET} $rel_snippet" >&2
      ts_pass_count=$((ts_pass_count + 1))
    else
      exit_if_interrupted "$?"
      echo "${RED}[FAIL]${RESET} $rel_snippet" >&2
      ts_fail_count=$((ts_fail_count + 1))
    fi
  done < <(find "$VERIFY_DIR/$target" -type f -name '*.ts' | LC_ALL=C sort)
}

prisma_pass_count=0
prisma_fail_count=0
if has_target prisma; then
  prisma_dir="$JAVASCRIPT_ENV_DIR/prisma"
  cp -R "$VERIFY_DIR/fixtures/prisma" "$prisma_dir"
  (cd "$prisma_dir" && npm_config_legacy_peer_deps=true bash -e install.sh && npx prisma contract emit)
  run_typescript_snippets prisma "$prisma_dir" 'db.close()' node
  prisma_pass_count=$ts_pass_count
  prisma_fail_count=$ts_fail_count
fi

drizzle_pass_count=0
drizzle_fail_count=0
if has_target drizzle; then
  drizzle_dir="$JAVASCRIPT_ENV_DIR/drizzle"
  mkdir "$drizzle_dir"
  echo "Installing @paradedb/drizzle-paradedb from npm..."
  # Keep the Drizzle version aligned with the integration's peer dependency.
  # Skip peer resolution for Drizzle's unused optional integrations (e.g. effect).
  echo '{"type":"module"}' >"$drizzle_dir/package.json"
  npm --prefix "$drizzle_dir" install --legacy-peer-deps \
    "@paradedb/drizzle-paradedb@0.15.0" \
    "drizzle-orm@1.0.0-rc.6" \
    "drizzle-kit@1.0.0-rc.6" \
    "postgres" \
    "tsx" "typescript" "@types/node"
  cp "$VERIFY_DIR/fixtures/db.ts" "$drizzle_dir/db.ts"

  cp "$VERIFY_DIR/fixtures/bindings.ts" "$drizzle_dir/bindings.ts"
  run_typescript_snippets drizzle "$drizzle_dir" 'client.end()' ./node_modules/.bin/tsx
  drizzle_pass_count=$ts_pass_count
  drizzle_fail_count=$ts_fail_count
fi

django_pass_count=0
django_fail_count=0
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

    if PYTHONPATH="$VERIFY_DIR/fixtures" "$PYTHON_BIN" "$SCRIPT_DIR/django_snippet_harness.py" "$snippet_file" >/dev/null; then
      echo "${GREEN}[SUCCESS]${RESET} $rel_snippet" >&2
      django_pass_count=$((django_pass_count + 1))
    else
      exit_if_interrupted "$?"
      echo "${RED}[FAIL]${RESET} $rel_snippet" >&2
      django_fail_count=$((django_fail_count + 1))
    fi
  done < <(find "$DJANGO_DIR" -type f -name '*.py' | LC_ALL=C sort)
fi

rails_pass_count=0
rails_fail_count=0
if has_target rails; then
  echo "Installing rails-paradedb from RubyGems..."
  GEM_HOME="$RUBY_GEM_HOME" GEM_PATH="$RUBY_GEM_HOME" \
    gem install --silent --no-document --install-dir "$RUBY_GEM_HOME" \
    "rails-paradedb:0.21.0" \
    "pg" \
    "json:<3"

  while IFS= read -r snippet_file; do
    rel_snippet="${snippet_file#"$REPO_ROOT"/}"
    prepare_snippet "$snippet_file"

    if GEM_HOME="$RUBY_GEM_HOME" GEM_PATH="$RUBY_GEM_HOME" \
      ruby "$SCRIPT_DIR/rails_snippet_harness.rb" "$snippet_file" >/dev/null; then
      echo "${GREEN}[SUCCESS]${RESET} $rel_snippet" >&2
      rails_pass_count=$((rails_pass_count + 1))
    else
      exit_if_interrupted "$?"
      echo "${RED}[FAIL]${RESET} $rel_snippet" >&2
      rails_fail_count=$((rails_fail_count + 1))
    fi
  done < <(find "$RAILS_DIR" -type f -name '*.rb' | LC_ALL=C sort)
fi

sqlalchemy_pass_count=0
sqlalchemy_fail_count=0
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

    if PYTHONPATH="$VERIFY_DIR/fixtures" "$PYTHON_BIN" "$SCRIPT_DIR/sqlalchemy_snippet_harness.py" "$snippet_file" >/dev/null; then
      echo "${GREEN}[SUCCESS]${RESET} $rel_snippet" >&2
      sqlalchemy_pass_count=$((sqlalchemy_pass_count + 1))
    else
      exit_if_interrupted "$?"
      echo "${RED}[FAIL]${RESET} $rel_snippet" >&2
      sqlalchemy_fail_count=$((sqlalchemy_fail_count + 1))
    fi
  done < <(find "$SQLALCHEMY_DIR" -type f -name '*.py' | LC_ALL=C sort)
fi

efcore_pass_count=0
efcore_fail_count=0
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
    prepare_snippet "$snippet_file"
    cp "$snippet_file" "$CSHARP_ENV_DIR/Program.cs"

    if dotnet run --no-restore --project "$CSHARP_ENV_DIR"; then
      echo "${GREEN}[SUCCESS]${RESET} $rel_snippet" >&2
      efcore_pass_count=$((efcore_pass_count + 1))
    else
      exit_if_interrupted "$?"
      echo "${RED}[FAIL]${RESET} $rel_snippet" >&2
      efcore_fail_count=$((efcore_fail_count + 1))
    fi
  done < <(find "$EFCORE_DIR" -type f -name '*.cs' | LC_ALL=C sort)
fi

read -r -a setup_targets <<<"$ORMS"
python3 "${SCRIPT_DIR}/smoke_test_getting_started.py" "${setup_targets[@]}"

echo "SQL passed: $sql_pass_count failed: $sql_fail_count"
echo "Prisma passed: $prisma_pass_count failed: $prisma_fail_count"
echo "Drizzle passed: $drizzle_pass_count failed: $drizzle_fail_count"
echo "Django passed: $django_pass_count failed: $django_fail_count"
echo "SQLAlchemy passed: $sqlalchemy_pass_count failed: $sqlalchemy_fail_count"
echo "Rails passed: $rails_pass_count failed: $rails_fail_count"
echo "EF Core passed: $efcore_pass_count failed: $efcore_fail_count"

if [[ $sql_fail_count -gt 0 || $prisma_fail_count -gt 0 || $django_fail_count -gt 0 || $rails_fail_count -gt 0 || $sqlalchemy_fail_count -gt 0 || $drizzle_fail_count -gt 0 || $efcore_fail_count -gt 0 ]]; then
  exit 1
fi
