#!/usr/bin/env python3
"""Run the documented shared SQL setup and each client's first query in fresh databases."""

import json
import os
import re
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

from extract_code_snippets import (
    CODEGROUP_PATTERN,
    COVERAGE_PATH,
    DOCS_ROOT,
    FENCE_PATTERN,
    classify,
    fence_digest,
    inventory,
    resolve_coverage,
)

TEXT = (DOCS_ROOT / "start/configure-your-environment.mdx").read_text()
TABS = dict(re.findall(r'<Tab title="([^"\n]+)">(.*?)</Tab>', TEXT, re.DOTALL))
ENV = os.environ.copy()
CONSUMED_FENCES = set()
LABELS = {
    "sql": "SQL",
    "drizzle": "Drizzle",
    "django": "Django",
    "sqlalchemy": "SQLAlchemy",
    "rails": "Rails",
    "efcore": "EF Core",
}

EXPECTED_DESCRIPTIONS = [
    "White jogging shoes",
    "Generic shoes",
    "Sleek running shoes",
]


def run(command, cwd, env, source=None):
    """Execute a documented command and propagate failures."""
    subprocess.run(command, cwd=cwd, env=env, input=source, text=True, check=True)


def block(target, info=None, index=0, *, command=None):
    """Read a fence from a getting-started language tab."""
    fences = FENCE_PATTERN.findall(TABS[LABELS[target]])
    if info is not None:
        fences = [(label, body) for label, body in fences if label == info]
    if command is not None:
        fences = [
            (label, body)
            for label, body in fences
            if any(
                line == command or line.startswith(command + " ")
                for line in map(str.strip, body.splitlines())
            )
        ]
        if len(fences) != 1:
            raise ValueError(f"Expected one {target} fence containing {command!r}")
    info, body = fences[index]
    CONSUMED_FENCES.add(fence_digest(info, body))
    return body


def example(page, target):
    """Read the target example from the first application CodeGroup."""
    group = CODEGROUP_PATTERN.search((DOCS_ROOT / page).read_text()).group()
    return next(
        body for info, body in FENCE_PATTERN.findall(group) if classify(info) == target
    )


def connection_text(text, env):
    """Replace documented connection placeholders with the isolated database."""
    user = env["PGUSER"]
    password = env.get("PGPASSWORD", "")
    host, port, database = env["PGHOST"], env["PGPORT"], env["PGDATABASE"]
    uri = f"postgres://{user}:{password}@{host}:{port}/{database}"
    text = text.replace("postgres://postgres:<PASSWORD>@localhost:5432/paradedb", uri)
    text = text.replace(
        "postgresql+psycopg://postgres:<PASSWORD>@localhost:5432/paradedb",
        uri.replace("postgres://", "postgresql+psycopg://"),
    )
    text = text.replace(
        "Host=localhost;Port=5432;Database=paradedb;Username=postgres;Password=<PASSWORD>",
        f"Host={host};Port={port};Database={database};Username={user};Password={password}",
    )
    # Scope Django substitutions to settings keys so module imports stay intact.
    for old, new in (
        ("<PASSWORD>", password),
        ('"NAME": "paradedb"', f'"NAME": "{database}"'),
        ('"USER": "postgres"', f'"USER": "{user}"'),
        ('"HOST": "localhost"', f'"HOST": "{host}"'),
        ('"PORT": "5432"', f'"PORT": "{port}"'),
    ):
        text = text.replace(old, new)
    return text


def shell(source, cwd, env):
    """Run a documented command block without an interactive shell."""
    run(["bash", "-e", "-c", source], cwd, env)


def python_env(cwd, env):
    """Activate the Python environment created by the documentation."""
    env = env.copy()
    env["PATH"] = str(cwd / ".venv/bin") + os.pathsep + env["PATH"]
    return env


def verify(cwd, env):
    """Assert that the documented setup produced demo data and a valid index."""
    query = """DO $$ BEGIN
    IF (SELECT count(*) FROM mock_items) = 0 THEN RAISE EXCEPTION 'Demo table is empty'; END IF;
    IF NOT EXISTS (SELECT 1 FROM mock_items
      WHERE description = 'Sleek running shoes' AND rating = 5 AND category = 'Footwear')
      THEN RAISE EXCEPTION 'Expected demo row missing'; END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_index
      WHERE indexrelid = to_regclass('search_idx') AND indisvalid AND indisready)
      THEN RAISE EXCEPTION 'First index missing or invalid'; END IF;
    END $$;"""
    run(["psql", "-v", "ON_ERROR_STOP=1", "-c", query], cwd, env)


INDEX = (DOCS_ROOT / "start/create-your-first-index.mdx").read_text()


def setup_shared(cwd, env):
    """Create the demo table and index once per tutorial database."""
    for info, body in FENCE_PATTERN.findall(TEXT + INDEX):
        if info == "sql":
            run(["psql", "-v", "ON_ERROR_STOP=1"], cwd, env, body)
            CONSUMED_FENCES.add(fence_digest(info, body))


def setup_sql(cwd, env):
    """Check the first SQL query."""
    result = subprocess.run(
        ["psql", "-v", "ON_ERROR_STOP=1", "-At"],
        cwd=cwd,
        env=env,
        input=example("start/run-queries.mdx", "sql"),
        text=True,
        capture_output=True,
        check=True,
    )
    assert [
        line.split("|")[0] for line in result.stdout.splitlines()
    ] == EXPECTED_DESCRIPTIONS


def setup_drizzle(cwd, env):
    """Execute the Drizzle tutorial and assert the expected first query rows."""
    shell(block("drizzle", "bash", 0), cwd, env)
    (cwd / "db.ts").write_text(connection_text(block("drizzle", "ts db.ts"), env))
    source = (
        block("drizzle", "ts")
        + "\nconst rows = "
        + example("start/run-queries.mdx", "drizzle")
    )
    source += f"""
import assert from "node:assert/strict";
assert.deepEqual(rows.map(row => row.description), {json.dumps(EXPECTED_DESCRIPTIONS)});
await client.end();
"""
    (cwd / "query.mjs").write_text(source)
    shell(block("drizzle", "bash", 1).strip() + " query.mjs", cwd, env)


def python_query(target):
    """Capture the final expression as an interactive Python shell would."""
    query = example("start/run-queries.mdx", target)
    return f"""
import ast, sys
rows = []
sys.displayhook = lambda result: rows.extend(result)
tree = ast.parse({query!r})
exec(compile(ast.Interactive(tree.body), "<tutorial>", "single"))
descriptions = [row["description"] if isinstance(row, dict) else row.description for row in rows]
assert descriptions == {EXPECTED_DESCRIPTIONS!r}
"""


def setup_django(cwd, env):
    """Execute the Django setup and tutorial query."""
    shell(block("django", "bash", 0), cwd, env)
    env = python_env(cwd, env)
    settings = connection_text(block("django", "python myproject/settings.py"), env)
    with (cwd / "myproject/settings.py").open("a") as file:
        file.write("\n" + settings)
    (cwd / "myapp/models.py").write_text(block("django", "python myapp/models.py"))
    source = block("django", "python") + python_query("django")
    run([*block("django", "bash", 1).split(), "-c", source], cwd, env)


def setup_sqlalchemy(cwd, env):
    """Run the documented SQLAlchemy session and query."""
    shell(block("sqlalchemy", "bash"), cwd, env)
    env = python_env(cwd, env)
    (cwd / "models.py").write_text(block("sqlalchemy", "python models.py"))
    source = connection_text(block("sqlalchemy", "python"), env)
    run(["python3", "-"], cwd, env, source + python_query("sqlalchemy"))


def setup_rails(cwd, env):
    """Generate a Rails app and execute its documented model and query."""
    env = env.copy()
    env["GEM_HOME"] = str(cwd / "gems")
    env["GEM_PATH"] = env["GEM_HOME"]
    env["PATH"] = str(cwd / "gems/bin") + os.pathsep + env["PATH"]
    # A fresh GEM_HOME needs its own bundle executable, even when Ruby ships
    # Bundler as a default gem without a launcher on the runner PATH.
    run(["gem", "install", "bundler", "--no-document"], cwd, env)
    run(["gem", "install", "rails", "--version", "~> 8.1", "--no-document"], cwd, env)
    shell(block("rails", "bash", 0), cwd, env)
    app = cwd / "paradedb"
    with (app / "Gemfile").open("a") as file:
        file.write("\n" + block("rails", "ruby Gemfile"))
    shell(block("rails", "bash", 1), app, env)
    config = block("rails", "yml config/database.yml")
    for key, value in (
        ("database", env["PGDATABASE"]),
        ("username", env["PGUSER"]),
        ("password", env.get("PGPASSWORD", "")),
        ("host", env["PGHOST"]),
        ("port", env["PGPORT"]),
    ):
        config = re.sub(rf"  {key}: .*", f"  {key}: {value}", config)
    (app / "config/database.yml").write_text(config)
    (app / "app/models/mock_item.rb").write_text(
        block("rails", "ruby app/models/mock_item.rb")
    )
    source = "rows = " + example("start/run-queries.mdx", "rails")
    expected = json.dumps(EXPECTED_DESCRIPTIONS)
    source += f"\nraise 'Unexpected rows' unless rows.map(&:description) == {expected}"
    run(["bin/rails", "runner", "-"], app, env, source)


def setup_efcore(cwd, env):
    """Run the documented console app."""
    shell(block("efcore", "bash", 0), cwd, env)
    shell(block("efcore", "bash", 1), cwd, env)
    program = cwd / "Program.cs"
    source = connection_text(block("efcore", "cs Program.cs"), env)
    assert "PrintResults(results);" in source
    source = source.replace(
        "PrintResults(results);",
        (
            "if (!results.Select(row => row.Description).SequenceEqual(new[] {"
            f" {json.dumps(EXPECTED_DESCRIPTIONS)[1:-1]} "
            '})) throw new InvalidOperationException("Unexpected tutorial '
            'rows");\nPrintResults(results);'
        ),
    )
    program.write_text(source)
    shell(block("efcore", "bash", command="dotnet run"), cwd, env)


def validate_setup_coverage(target):
    """Reject setup inventory entries that the scenario did not actually consume."""
    _, outside = inventory()
    tab_digests = {
        fence_digest(info, body)
        for info, body in FENCE_PATTERN.findall(TABS.get(LABELS[target], "") + INDEX)
    } | {
        fence_digest(info, body)
        for info, body in FENCE_PATTERN.findall(TEXT)
        if info == "sql"
    }
    missing = [
        key
        for key, entry in resolve_coverage(
            outside, json.loads(COVERAGE_PATH.read_text())
        ).items()
        if entry["mode"] == "setup"
        and outside[key]["sha256"] in tab_digests
        and outside[key]["sha256"] not in CONSUMED_FENCES
    ]
    if missing:
        raise ValueError(f"Setup fences were not executed: {missing}")


def main():
    """Run each requested tutorial in a disposable database."""
    targets = sys.argv[1:] or list(LABELS)
    for target in targets:
        CONSUMED_FENCES.clear()
        if target not in LABELS:
            raise ValueError(f"Unknown target {target}")
        database = "docs_setup_" + uuid.uuid4().hex[:12]
        env = ENV.copy()
        env.setdefault("PGHOST", "localhost")
        env.setdefault("PGPORT", "28819")
        env.setdefault("PGUSER", os.environ.get("USER", "postgres"))
        env.setdefault("PGDATABASE", "postgres")
        # Dependencies follow the docs' commands; optional unused npm peers are ignored.
        env["npm_config_legacy_peer_deps"] = "true"
        with tempfile.TemporaryDirectory(prefix=f"docs-setup-{target}-") as directory:
            cwd = Path(directory)
            run(
                [
                    "psql",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    (
                        f"CREATE DATABASE {database} TEMPLATE template0 "
                        "ENCODING 'UTF8' LC_COLLATE 'C' LC_CTYPE 'C'"
                    ),
                ],
                cwd,
                env,
            )
            try:
                env["PGDATABASE"] = database
                env["DATABASE_URL"] = (
                    f"postgres://{env['PGUSER']}:{env.get('PGPASSWORD', '')}"
                    f"@{env['PGHOST']}:{env['PGPORT']}/{database}"
                )
                run(
                    [
                        "psql",
                        "-v",
                        "ON_ERROR_STOP=1",
                        "-c",
                        (
                            "CREATE EXTENSION pg_search; "
                            f"ALTER DATABASE {database} SET search_path = public, pdb;"
                        ),
                    ],
                    cwd,
                    env,
                )
                print(
                    f"Testing documented {LABELS[target]} setup in {database}",
                    flush=True,
                )
                setup_shared(cwd, env)
                globals()["setup_" + target](cwd, env)
                validate_setup_coverage(target)
                verify(cwd, env)
                print(
                    f"PASS: {LABELS[target]} setup, first index and first query",
                    flush=True,
                )
            finally:
                env["PGDATABASE"] = ENV.get("PGDATABASE", "postgres")
                run(
                    [
                        "psql",
                        "-v",
                        "ON_ERROR_STOP=1",
                        "-c",
                        f"DROP DATABASE {database} WITH (FORCE)",
                    ],
                    cwd,
                    env,
                )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
