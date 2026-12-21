#!/usr/bin/env python3
"""Run each client's documented setup and first query in fresh databases."""

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap
import uuid
from pathlib import Path

from extract_code_snippets import (
    CODEGROUP_PATTERN,
    COVERAGE_PATH,
    DOCS_ROOT,
    FENCE_PATTERN,
    OUTPUT_ROOT,
    SCRIPT_DIR,
    SETUP_PAGES,
    classify,
    efcore_program,
    fence_digest,
    inventory,
    resolve_coverage,
)

TABS = {}
for setup_page in SETUP_PAGES:
    for title, content in re.findall(
        r'<Tab title="([^"\n]+)">(.*?)</Tab>',
        (DOCS_ROOT / setup_page).read_text(),
        re.DOTALL,
    ):
        TABS.setdefault(title, []).extend(FENCE_PATTERN.findall(content))
ENV = os.environ.copy()
CONSUMED_FENCES = set()
LABELS = {
    "sql": "SQL",
    "prisma": "Prisma",
    "drizzle": "Drizzle",
    "django": "Django",
    "sqlalchemy": "SQLAlchemy",
    "rails": "Rails",
    "efcore": "EF Core",
}

EXPECTED_PREVIEW = [
    ["Ergonomic metal keyboard", 4, "Electronics"],
    ["Plastic Keyboard", 4, "Electronics"],
    ["Sleek running shoes", 5, "Footwear"],
]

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
    fences = TABS[LABELS[target]]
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


def verify_index(cwd, env):
    """Compare the actual index with the SQL tutorial in the disposable database."""
    index = next(
        body
        for info, body in TABS["SQL"]
        if info == "sql" and body.startswith("CREATE INDEX ")
    )
    definition = """SELECT pg_get_indexdef(indexrelid) FROM pg_index
        WHERE indexrelid = 'search_idx'::regclass AND indisvalid AND indisready;"""
    output = subprocess.check_output(
        ["psql", "-XqAt", "-v", "ON_ERROR_STOP=1"],
        input=f"{definition} DROP INDEX search_idx; {index} {definition}",
        cwd=cwd,
        env=env,
        text=True,
    )
    actual, expected = output.splitlines()
    if actual != expected:
        raise ValueError(f"Tutorial index differs from SQL: {actual} != {expected}")


def commands(target, language):
    """Each shell ends with the sample rows query followed by the index definition."""
    blocks = [body for info, body in TABS[LABELS[target]] if info == language]
    CONSUMED_FENCES.update(fence_digest(language, body) for body in blocks)
    *setup, preview, index = blocks
    return "\n".join(setup), preview, index


def setup_sql(cwd, env):
    """Create the table and index in SQL and check the first query."""
    setup, preview, index = commands("sql", "sql")
    query = example("start/run-queries.mdx", "sql")
    output = subprocess.check_output(
        ["psql", "-v", "ON_ERROR_STOP=1", "-qAt"],
        cwd=cwd,
        env=env,
        input=setup + preview + index + query,
        text=True,
    ).splitlines()
    count = len(EXPECTED_PREVIEW)
    assert output[:count] == ["|".join(map(str, row)) for row in EXPECTED_PREVIEW]
    assert [line.split("|")[0] for line in output[count:]] == EXPECTED_DESCRIPTIONS


def verify_prisma_index(cwd, env, index_name="search_idx"):
    """Assert that the documented setup produced demo data and a valid index."""
    if not re.fullmatch(r"[a-zA-Z0-9_]+", index_name):
        raise ValueError(f"Unexpected index name {index_name!r}")
    query = f"""DO $$ BEGIN
    IF (SELECT count(*) FROM mock_items) = 0 THEN RAISE EXCEPTION 'Demo table is empty'; END IF;
    IF NOT EXISTS (SELECT 1 FROM mock_items
      WHERE description = 'Sleek running shoes' AND rating = 5 AND category = 'Footwear')
      THEN RAISE EXCEPTION 'Expected demo row missing'; END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_index
      WHERE indexrelid = to_regclass('{index_name}') AND indisvalid AND indisready)
      THEN RAISE EXCEPTION 'First index missing or invalid'; END IF;
    END $$;"""
    run(["psql", "-v", "ON_ERROR_STOP=1", "-c", query], cwd, env)


def setup_prisma(cwd, env):
    """Build the documented contract and exercise the Prisma REPL examples."""
    shell(block("prisma", "bash", 0), cwd, env)
    for name in ("mock-items.ts", "prisma.config.ts", "db.ts"):
        (cwd / name).write_text(connection_text(block("prisma", f"ts {name}"), env))
    shell(connection_text(block("prisma", "bash", 1), env), cwd, env)
    shell(block("prisma", "bash", 2), cwd, env)

    # Apply the documented replacement to the contract before the second migration.
    contract = cwd / "mock-items.ts"
    source = contract.read_text()
    (cwd / "base.ts").write_text(source)
    start = source.index("    return { models:")
    end = source.index("\n", start)
    replacement = textwrap.indent(block("prisma", "ts", 1).rstrip(), "    ")
    contract.write_text(source[:start] + replacement + source[end:])
    shell(block("prisma", "bash", 4), cwd, env)

    source = block("prisma", "ts") + "\n"
    body = re.sub(
        r"^import .*?;\n",
        "",
        example("start/run-queries.mdx", "prisma"),
        flags=re.MULTILINE,
    )
    source += body.replace("await db.query", "const rows = await db.query", 1)
    source += (
        "\nif (JSON.stringify(rows.map(row => row.description)) !== "
        f"JSON.stringify({json.dumps(EXPECTED_DESCRIPTIONS)})) "
        'throw new Error("Unexpected tutorial query rows");\nawait db.close();\n'
    )
    run([block("prisma", "bash", 3).strip(), "--input-type=module"], cwd, env, source)
    contract = json.loads((cwd / "generated/contract.json").read_text())
    tables = contract["storage"]["namespaces"]["public"]["entries"]["table"]
    return tables["mock_items"]["indexes"][0]["name"]


def run_prisma_snippets(cwd, env):
    """Reuse the tutorial project for the typed reference examples."""
    snippets = sorted((OUTPUT_ROOT / "prisma").glob("*.ts"))
    if not snippets:
        raise ValueError("Run extract_code_snippets.py before testing Prisma examples")
    # Add the reference fixtures after verifying the unmodified tutorial.
    shutil.copyfile(
        SCRIPT_DIR / "prisma_snippet_models.ts", cwd / "prisma_snippet_models.ts"
    )
    contract = cwd / "mock-items.ts"
    contract.write_text(
        'import * as fixtures from "./prisma_snippet_models.ts";\n'
        + contract.read_text().replace("models: {", "models: { ...fixtures,", 1)
    )
    shell(
        """psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -c 'CREATE EXTENSION IF NOT EXISTS ltree'
npx prisma contract emit
npx prisma migration plan --name reference-fixtures
npx prisma db migrate --yes --advance-ref db""",
        cwd,
        env,
    )
    for snippet in snippets:
        body = snippet.read_text()
        if match := re.search(r"^(Item|ArrayDemo)\.sql\(", body, re.MULTILINE):
            name = match[1]
            template = (
                (cwd / "base.ts")
                .read_text()
                .replace("import { indexing }", "import { indexing, tokenizer }")
            )
            array = (
                'const ArrayDemo = model("ArrayDemo", { fields: { id: field.column(int4Column).id(), categories: field.column(rawColumn(sql`text[]`)) } });'
                if name == "ArrayDemo"
                else ""
            )
            expression = body[match.start() :].strip().removesuffix(";")
            body = re.sub(
                r"    return .*",
                f"{array} return {{ models: {{ {name}: {expression} }} }};",
                template,
            )
        (cwd / snippet.name).write_text(body)
    run(
        [
            "npx",
            "tsc",
            "--noEmit",
            "--types",
            "node",
            "--strict",
            "--skipLibCheck",
            "--module",
            "nodenext",
            "--allowImportingTsExtensions",
            "--resolveJsonModule",
            "mock-items.ts",
            "prisma.config.ts",
            *(s.name for s in snippets),
        ],
        cwd,
        env,
    )
    harness = SCRIPT_DIR / "prisma_snippet_harness.ts"
    shutil.copyfile(harness, cwd / harness.name)
    run(
        [
            block("prisma", "bash", 3).strip(),
            harness.name,
            str(SCRIPT_DIR),
            *(s.name for s in snippets),
        ],
        cwd,
        env,
    )


def setup_drizzle(cwd, env):
    """Execute the Drizzle tutorial and assert the expected first query rows."""
    shell(block("drizzle", "bash", 0), cwd, env)
    (cwd / "db.ts").write_text(connection_text(block("drizzle", "ts db.ts"), env))
    setup, preview, index = commands("drizzle", "ts")
    source = f"""
import assert from "node:assert/strict";
{block("drizzle", "ts REPL")}
{setup}
const preview = {preview}
assert.deepEqual(
  preview.map(row => [row.description, row.rating, row.category]),
  {json.dumps(EXPECTED_PREVIEW)}
);
{index}
const rows = {example("start/run-queries.mdx", "drizzle")}
assert.deepEqual(rows.map(row => row.description), {json.dumps(EXPECTED_DESCRIPTIONS)});
await client.end();
"""
    (cwd / "query.mjs").write_text(source)
    shell(block("drizzle", "bash", 1).strip() + " query.mjs", cwd, env)


def python_queries(target):
    """Capture the final expression as an interactive Python shell would."""
    setup, preview, index = commands(target, "python")
    query = example("start/run-queries.mdx", target)
    return f"""
{setup}
preview = {preview}
assert [list(row) for row in preview] == {EXPECTED_PREVIEW!r}
{index}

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
    source = python_queries("django")
    run([*block("django", "bash", 1).split(), "-c", source], cwd, env)


def setup_sqlalchemy(cwd, env):
    """Run the documented SQLAlchemy session and query."""
    shell(block("sqlalchemy", "bash"), cwd, env)
    env = python_env(cwd, env)
    (cwd / "models.py").write_text(block("sqlalchemy", "python models.py"))
    source = connection_text(python_queries("sqlalchemy"), env)
    run(["python3", "-"], cwd, env, source)


def setup_rails(cwd, env):
    """Generate a Rails app and execute its documented model and query."""
    env = env.copy()
    env["GEM_HOME"] = str(cwd / "gems")
    env["GEM_PATH"] = env["GEM_HOME"]
    env["PATH"] = str(cwd / "gems/bin") + os.pathsep + env["PATH"]
    # A fresh GEM_HOME needs its own bundle executable, even when Ruby ships
    # Bundler as a default gem without a launcher on the runner PATH.
    run(["gem", "install", "bundler", "--no-document"], cwd, env)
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
    setup, preview, index = commands("rails", "ruby")
    source = f"""
{setup}
preview = {preview}
raise 'Unexpected sample rows' unless preview == {json.dumps(EXPECTED_PREVIEW)}
{index}
rows = {example("start/run-queries.mdx", "rails")}
raise 'Unexpected rows' unless rows.map(&:description) == {json.dumps(EXPECTED_DESCRIPTIONS)}
"""
    run(["bin/rails", "runner", "-"], app, env, source)


def setup_efcore(cwd, env):
    """Run the documented console app."""
    shell(block("efcore", "bash", 0), cwd, env)
    program = cwd / "Program.cs"
    source = connection_text(block("efcore", "cs Program.cs"), env)
    command = block("efcore", "bash", command="dotnet run")

    def run_query(code):
        program.write_text(code)
        return json.loads(
            subprocess.check_output(command.split(), cwd=cwd, env=env, text=True)
        )

    rows = run_query(source)
    assert [
        [row["Description"], row["Rating"], row["Category"]] for row in rows
    ] == EXPECTED_PREVIEW
    index = block(
        "efcore",
        "cs",
        command="await dbContext.Database.CreateParadeDbIndexAsync<MockItem>(",
    )
    program.write_text(efcore_program(index, source))
    shell(command, cwd, env)
    query = example("start/run-queries.mdx", "efcore")
    rows = run_query(efcore_program(query, source))
    assert [row["Description"] for row in rows] == EXPECTED_DESCRIPTIONS


def validate_setup_coverage(target):
    """Reject unexecuted setup blocks and SQL that differs across clients."""
    _, outside = inventory()
    fences = TABS[LABELS[target]]
    client = " ".join(" ".join(body.split()) for _, body in fences)
    if target == "prisma":
        client = client.replace("schema_name => 'demo_seed'", "schema_name => 'public'")
    for info, body in TABS["SQL"]:
        if (
            info == "sql"
            and body.startswith("CALL ")
            and " ".join(body.split()) not in client
        ):
            raise ValueError(f"{target} setup differs from the SQL tutorial: {body}")
    tab_digests = {fence_digest(info, body) for info, body in fences}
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
                        "CREATE EXTENSION pg_search",
                    ],
                    cwd,
                    env,
                )
                print(
                    f"Testing documented {LABELS[target]} setup in {database}",
                    flush=True,
                )
                index_name = globals()["setup_" + target](cwd, env)
                validate_setup_coverage(target)
                if target == "prisma":
                    verify_prisma_index(cwd, env, index_name)
                    run_prisma_snippets(cwd, env)
                else:
                    verify_index(cwd, env)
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
