#!/usr/bin/env python3
"""Run the documented setup, migration, first index and query in fresh databases.

The individual snippet harnesses supply working connections, models, tables and
indexes. They can pass even when the documented installation, configuration or
migrations are broken. This runner covers that gap by executing each tutorial's
actual setup instructions before checking its first index and query results.
The ORM guides then use the same applications with a separate products table.

File contents and commands come from the docs, not the shared snippet models.
Interactive REPL launch commands run headlessly; only connection placeholders,
settings ellipses and the indicated migration insertion points are substituted.
"""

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
    GUIDE_TARGETS,
    GUIDE_TOPICS,
    classify,
    fence_digest,
    inventory,
    resolve_coverage,
)

TEXT = (DOCS_ROOT / "start/configure-your-environment.mdx").read_text()
TAB_PATTERN = re.compile(r'<Tab title="([^"\n]+)">(.*?)</Tab>', re.DOTALL)
TABS = dict(TAB_PATTERN.findall(TEXT))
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


def example(page, target, section=None):
    """Read the first application CodeGroup on the page or in a named section."""
    text = (DOCS_ROOT / page).read_text()
    if section:
        text = text.split(f"## {section}\n", 1)[1].split("\n## ", 1)[0]
    group = CODEGROUP_PATTERN.search(text).group()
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


def setup_sql(cwd, env):
    """Execute the SQL tutorial against a fresh database."""
    for source in [
        block("sql", "sql", 0),
        block("sql", "sql", 1),
        example("start/create-your-first-index.mdx", "sql"),
    ]:
        run(["psql", "-v", "ON_ERROR_STOP=1"], cwd, env, source)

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
    source = block("drizzle", "ts", 0) + "\n" + block("drizzle", "ts", 1)
    for page in ("start/create-your-first-index.mdx", "start/run-queries.mdx"):
        # Static imports are already present as the documented dynamic REPL bindings.
        body = re.sub(
            r"^import .*?;\n",
            "",
            example(page, "drizzle"),
            flags=re.MULTILINE | re.DOTALL,
        )
        if page == "start/run-queries.mdx":
            body = body.replace("await db", "const queryRows = await db", 1)
        source += "\n" + body
    source += (
        "\nif (JSON.stringify(queryRows.map(row => row.description)) !== "
        f"JSON.stringify({json.dumps(EXPECTED_DESCRIPTIONS)})) "
        'throw new Error("Unexpected tutorial query rows");\nawait client.end();\n'
    )
    (cwd / "setup.ts").write_text(source)
    run(["npx", "tsx", "setup.ts"], cwd, env)
    guide_drizzle(cwd, env)


def setup_django(cwd, env):
    """Execute the Django migrations and tutorial query."""
    shell(block("django", "bash", 0), cwd, env)
    env = python_env(cwd, env)
    # Merge the settings snippet's indicated existing INSTALLED_APPS, rather than
    # treating the literal ellipsis as a Python app entry.
    settings = connection_text(block("django", "python myproject/settings.py"), env)
    settings = settings.replace("INSTALLED_APPS = [\n    ...,", "INSTALLED_APPS += [")
    with (cwd / "myproject/settings.py").open("a") as file:
        file.write("\n" + settings)
    (cwd / "myapp/models.py").write_text(block("django", "python models.py"))
    shell(block("django", "bash", 1), cwd, env)
    source = (
        block("django", "python")
        + "\nfrom myapp.models import MockItem\nfrom paradedb import MatchAny, ParadeDB\n"
        + example("start/create-your-first-index.mdx", "django")
        + "\n"
        + "tutorial_rows = "
        + example("start/run-queries.mdx", "django").split("\n\n", 1)[1]
        + f"\nassert [row['description'] for row in tutorial_rows] == {EXPECTED_DESCRIPTIONS!r}\n"
    )
    run(["python3", "manage.py", "shell", "-c", source], cwd, env)
    guide_django(cwd, env)


def setup_sqlalchemy(cwd, env):
    """Execute the Alembic migration and SQLAlchemy tutorial query."""
    shell(block("sqlalchemy", "bash", 0), cwd, env)
    env = python_env(cwd, env)
    shell(block("sqlalchemy", "bash", 1), cwd, env)
    ini = cwd / "alembic.ini"
    ini.write_text(
        re.sub(
            r"^sqlalchemy.url = .*",
            connection_text(block("sqlalchemy", "ini alembic.ini"), env).strip(),
            ini.read_text(),
            flags=re.MULTILINE,
        )
    )
    (cwd / "models.py").write_text(block("sqlalchemy", "python", 0))
    (cwd / "migrations/env.py").write_text(
        block("sqlalchemy", "python migrations/env.py")
    )
    shell(block("sqlalchemy", "bash", 2), cwd, env)
    migration = next((cwd / "migrations/versions").glob("0001_*.py"))
    source = migration.read_text()
    source = source[: source.index("def upgrade()")] + block("sqlalchemy", "python", 1)
    migration.write_text(source)
    shell(block("sqlalchemy", "bash", 3), cwd, env)
    source = (
        connection_text(block("sqlalchemy", "python", 2), env)
        + "\n"
        + example("start/create-your-first-index.mdx", "sqlalchemy")
        + "\n"
        + example("start/run-queries.mdx", "sqlalchemy").replace(
            "session.execute(stmt).all()", "tutorial_rows = session.execute(stmt).all()"
        )
        + f"\nassert [row.description for row in tutorial_rows] == {EXPECTED_DESCRIPTIONS!r}\n"
    )
    run(["python3", "-c", source], cwd, env)
    guide_sqlalchemy(cwd, env)


def setup_rails(cwd, env):
    """Generate a Rails app and execute its documented migration and query."""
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
    shell(block("rails", "bash", 2), app, env)
    migration = next((app / "db/migrate").glob("*_create_mock_items_table.rb"))
    source = migration.read_text()
    migration.write_text(
        source[: source.index("  def change")]
        + block("rails", "ruby db/migrate/*_create_mock_items_table.rb")
        + "\nend\n"
    )
    (app / "app/models/mock_item.rb").write_text(
        block("rails", "ruby app/models/mock_item.rb")
    )
    shell(block("rails", "bash", 3), app, env)
    source = (
        example("start/create-your-first-index.mdx", "rails")
        + "\n"
        + "tutorial_rows = "
        + example("start/run-queries.mdx", "rails")
        + (
            '\nraise "Unexpected tutorial rows" unless '
            f"tutorial_rows.map(&:description) == {json.dumps(EXPECTED_DESCRIPTIONS)}\n"
        )
    )
    source += """
reads = []
ActiveSupport::Notifications.subscribe("sql.active_record") do |event|
  sql = event.payload[:sql]
  reads << sql if sql.include?('FROM "mock_items"')
end
"""
    source += example("start/run-queries.mdx", "rails", "Count Matching Results")
    source += """
raise "Expected one count query" unless reads.size == 1
raise "Unexpected total" unless rows.size == 3 && rows.all? { |row| row.agg["doc_count"] == 3 }
"""
    run(["bundle", "exec", "rails", "runner", source], app, env)
    guide_rails(app, env)


def setup_efcore(cwd, env):
    """Execute EF Core migration creation, seed insertion and tutorial query."""
    shell(block("efcore", "bash", command="dotnet new tool-manifest"), cwd, env)
    shell(
        block("efcore", "bash", command="dotnet add package ParadeDB.VectorData"),
        cwd,
        env,
    )
    (cwd / "Program.cs").write_text(
        connection_text(block("efcore", "cs Program.cs"), env)
    )
    shell(
        block("efcore", "bash", command="dotnet ef migrations add CreateMockItems"),
        cwd,
        env,
    )
    migration = next((cwd / "Migrations").glob("*_CreateMockItems.cs"))
    source = migration.read_text()
    # Insert exactly where the prose requests: at the end of Up, before Down.
    up = re.search(r"^([ \t]*)protected override void Up\(", source, re.MULTILINE)
    if up is None:
        raise ValueError(f"Missing Up method in {migration}")
    closing_brace = re.compile(rf"^{re.escape(up[1])}}}$", re.MULTILINE)
    closing = closing_brace.search(source, up.end())
    if closing is None:
        raise ValueError(f"Missing closing brace for Up in {migration}")
    end = closing.start()
    source = source[:end] + block("efcore", "cs", 1) + "\n" + source[end:]
    migration.write_text(source)
    shell(block("efcore", "bash", command="dotnet ef database update"), cwd, env)
    program = cwd / "Program.cs"
    source = program.read_text().replace(
        "// Replace this with the query you want to run.",
        example("start/create-your-first-index.mdx", "efcore"),
    )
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
    guide_efcore(cwd, env)


def guide_source(target, topic):
    """Keep shared instructions and only the selected framework in each tab group."""
    page = (DOCS_ROOT / f"guides/{topic}.mdx").read_text()
    expected = sorted(LABELS[name] for name in GUIDE_TARGETS)
    for group in re.findall(r"<Tabs>(.*?)</Tabs>", page, re.DOTALL):
        titles = sorted(title for title, _ in TAB_PATTERN.findall(group))
        if titles != expected:
            raise ValueError(f"Unexpected framework tabs in {topic}: {titles}")
    return TAB_PATTERN.sub(
        lambda match: match[2] if match[1] == LABELS.get(target) else "", page
    )


def guide_block(target, info, topic="orm-migrations"):
    """Read a uniquely labelled code block from an ORM guide."""
    text = guide_source(target, topic)
    (body,) = [body for label, body in FENCE_PATTERN.findall(text) if label == info]
    CONSUMED_FENCES.add(fence_digest(info, body))
    return body


def seed_products(cwd, env):
    """Use the same documented catalog in every framework."""
    run(
        ["psql", "-v", "ON_ERROR_STOP=1"],
        cwd,
        env,
        guide_block(None, "sql Sample products")
        + """
DO $$ BEGIN
    IF NOT EXISTS (
        SELECT FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
        JOIN pg_am am ON am.oid = c.relam
        WHERE i.indrelid = 'products'::regclass AND c.relname = 'products_search_idx'
          AND am.amname = 'paradedb' AND i.indisvalid AND i.indisready
          AND pg_get_indexdef(i.indexrelid) LIKE '%edge_ngram%title_prefix%'
          AND pg_get_indexdef(i.indexrelid) NOT LIKE '%stemmer%'
    ) THEN RAISE EXCEPTION 'Unexpected products ParadeDB index definition'; END IF;
END $$;""",
    )


def guide_django(cwd, env):
    """Migrate an existing Django model and evaluate the guide's querysets."""
    shell(guide_block("django", "bash Install"), cwd, env)
    shell("python3 manage.py startapp catalog", cwd, env)
    with (cwd / "myproject/settings.py").open("a") as file:
        file.write("\nINSTALLED_APPS.append('catalog')\n")
    models = cwd / "catalog/models.py"
    source = guide_block("django", "python catalog/models.py")
    # Establish the existing table before introducing the index.
    models.write_text(source.split("indexes =", 1)[0].rstrip() + "\n")
    shell(
        "python3 manage.py makemigrations catalog && python3 manage.py migrate",
        cwd,
        env,
    )
    models.write_text(source)
    shell(guide_block("django", "bash Generate"), cwd, env)
    migration = next((cwd / "catalog/migrations").glob("0002_*.py"))
    migration.write_text(
        migration.read_text().replace(
            "operations = [",
            "operations = [\n" + guide_block("django", "python Migration"),
        )
    )
    shell(guide_block("django", "bash Migrate"), cwd, env)
    seed_products(cwd, env)
    (cwd / "catalog/search.py").write_text(
        guide_block("django", "python catalog/search.py", "full-text-search")
    )
    checks = (
        guide_block("django", "python", "full-text-search")
        + """
assert [row['id'] for row in ranked] == [1, 2] and ranked[0]['score'] > 0
assert sorted(row['id'] for row in fuzzy) == [1]
"""
    )
    run(["python3", "manage.py", "shell", "-c", checks], cwd, env)
    check_search_guides("django", cwd, env)


def guide_drizzle(cwd, env):
    """Generate the existing table first, then apply the documented index diff."""
    shell(guide_block("drizzle", "bash Install"), cwd, env)
    (cwd / "drizzle.config.ts").write_text(
        'export default { dialect: "postgresql", schema: "./db/schema.ts", '
        "dbCredentials: { url: process.env.DATABASE_URL } };"
    )
    schema = cwd / "db/schema.ts"
    schema.parent.mkdir()
    source = guide_block("drizzle", "ts db/schema.ts")
    schema.write_text(source.split("(table) =>", 1)[0] + ");\n")
    shell(
        "npx drizzle-kit generate --name=initial && npx drizzle-kit migrate", cwd, env
    )
    schema.write_text(source)
    shell(guide_block("drizzle", "bash Generate"), cwd, env)
    migration = next((cwd / "drizzle").glob("*_add_paradedb_search/migration.sql"))
    migration.write_text(guide_block("drizzle", "sql") + migration.read_text())
    shell(guide_block("drizzle", "bash Migrate"), cwd, env)
    seed_products(cwd, env)
    checks = (
        guide_block("drizzle", "ts search.ts", "full-text-search")
        + guide_block("drizzle", "ts", "full-text-search")
        + """
import assert from "node:assert/strict";
import { client } from "./db";
assert.deepEqual(ranked.map(row => row.id), [1, 2]);
assert.ok(ranked[0].score > 0);
assert.deepEqual(fuzzy.map(row => row.id), [1]);
await client.end();
"""
    )
    (cwd / "search.ts").write_text(checks)
    run(["npx", "tsx", "search.ts"], cwd, env)
    check_search_guides("drizzle", cwd, env)


def guide_rails(app, env):
    """Run the guide in the Rails app generated by the setup tutorial."""
    if guide_block("rails", "ruby Gemfile") not in (app / "Gemfile").read_text():
        raise ValueError(
            "Install the guide's rails-paradedb version in the setup tutorial"
        )
    run(
        ["psql", "-v", "ON_ERROR_STOP=1"],
        app,
        env,
        """CREATE TABLE products (id serial PRIMARY KEY, title text, description text,
        category text, in_stock boolean, rating integer);""",
    )
    (app / "app/models/product_index.rb").write_text(
        guide_block("rails", "ruby app/models/product_index.rb")
    )
    shell("bin/rails generate migration AddSearchIndexToProducts", app, env)
    migration = next((app / "db/migrate").glob("*_add_search_index_to_products.rb"))
    migration.write_text(
        migration.read_text().split("  def change")[0]
        + guide_block("rails", "ruby db/migrate/*_add_search_index_to_products.rb")
        + "end\n"
    )
    shell("bin/rails db:migrate", app, env)
    seed_products(app, env)
    (app / "app/models/product.rb").write_text(
        guide_block("rails", "ruby app/models/product.rb")
    )
    checks = (
        guide_block("rails", "ruby", "full-text-search")
        + """
raise unless ranked.map(&:id) == [1, 2] && ranked.first.search_score > 0
raise unless fuzzy.map(&:id) == [1]
"""
    )
    run(["bin/rails", "runner", checks], app, env)
    check_search_guides("rails", app, env)


def guide_sqlalchemy(cwd, env):
    """Create the existing product table, migrate with Alembic, and query it."""
    with (cwd / "models.py").open("a") as file:
        file.write("\n" + guide_block("sqlalchemy", "python models.py"))
    (cwd / "db.py").write_text(connection_text(block("sqlalchemy", "python", 2), env))
    run(
        [
            "python3",
            "-c",
            "from db import engine\nfrom models import Product\nProduct.__table__.create(engine)",
        ],
        cwd,
        env,
    )
    shell(guide_block("sqlalchemy", "bash Install"), cwd, env)
    revision = next((cwd / "migrations/versions").glob("*_add_product_search.py"))
    revision.write_text(
        revision.read_text().split("def upgrade()")[0]
        + guide_block("sqlalchemy", "python Migration")
    )
    shell(guide_block("sqlalchemy", "bash Migrate"), cwd, env)
    seed_products(cwd, env)
    checks = (
        guide_block("sqlalchemy", "python", "full-text-search")
        + """
assert [row.id for row in ranked] == [1, 2] and ranked[0].score > 0
assert [row.id for row in fuzzy] == [1]
"""
    )
    run(["python3", "-c", checks], cwd, env)
    check_search_guides("sqlalchemy", cwd, env)


def guide_efcore(cwd, env):
    """Apply the EF Core guide on top of a previously mapped products table."""
    shell(guide_block("efcore", "bash Install"), cwd, env)
    program = cwd / "Program.cs"
    setup = connection_text(block("efcore", "cs Program.cs"), env)
    # Compile the context separately so its imports cannot mask missing query imports.
    context_file = cwd / "AppDbContext.cs"
    context = (
        guide_block("efcore", "cs Imports")
        + "using System.Text.Json;\nusing NpgsqlTypes;\n"  # MockItem fields
        + setup[setup.index("public sealed class AppDbContext") :]
    )
    connection = context.split('options.UseNpgsql("', 1)[1].split('"', 1)[0]
    context = context.replace(
        f'options.UseNpgsql("{connection}", npgsql => npgsql.UseParadeDb());',
        guide_block("efcore", "cs Configuration").replace(
            "connectionString", f'"{connection}"'
        ),
    )
    context += """
public sealed class Product
{
    public int Id { get; set; }
    public string Title { get; set; } = "";
    public string Description { get; set; } = "";
    public string Category { get; set; } = "";
    public bool InStock { get; set; }
    public int Rating { get; set; }
}
"""
    context = context.replace(
        "modelBuilder.Entity<MockItem>",
        """
        var product = modelBuilder.Entity<Product>();
        product.ToTable("products");
        product.Property(p => p.Id).HasColumnName("id");
        product.Property(p => p.Title).HasColumnName("title");
        product.Property(p => p.Description).HasColumnName("description");
        product.Property(p => p.Category).HasColumnName("category");
        product.Property(p => p.InStock).HasColumnName("in_stock");
        product.Property(p => p.Rating).HasColumnName("rating");
        // Product index
        modelBuilder.Entity<MockItem>""",
    )
    program.write_text("await using var dbContext = new AppDbContext();\n")
    context_file.write_text(context)
    shell(
        "dotnet ef migrations add CreateProducts && dotnet ef database update", cwd, env
    )
    context = context.replace("// Product index", guide_block("efcore", "cs Index"))
    context_file.write_text(context)
    shell(guide_block("efcore", "bash Migrate"), cwd, env)
    seed_products(cwd, env)
    checks = (
        guide_program("efcore", "cs", "full-text-search")
        + """
if (!ranked.Select(p => p.Id).SequenceEqual(new[] {1, 2}) || ranked[0].Score <= 0 ||
    !fuzzy.Select(p => p.Id).SequenceEqual(new[] {1}))
    throw new Exception("Unexpected product results");
"""
    )
    program.write_text(checks)
    shell("dotnet run", cwd, env)
    check_search_guides("efcore", cwd, env)


SUGGESTIONS = {
    "": [],
    "r": [],
    "ru": ["Running shoes", "Running shorts"],
    "sh": ["Running shoes", "Running shorts"],
    "shoe": ["Running shoes"],
    "shoel": [],
    "train": ["Trail trainers"],
    "unning": [],
    "running s": [],
    "RU": [],
}


FIRST_PAGE = {
    "counts": {"Footwear": 2, "Clothing": 1},
    "titles": ["Running shoes", "Trail trainers"],
}
EMPTY_PAGE = {"counts": {}, "titles": []}
FACET_PAGES = [
    FIRST_PAGE,
    {**FIRST_PAGE, "titles": ["Running shorts"]},
    {"counts": {"Clothing": 1}, "titles": ["Running shorts"]},
    {**FIRST_PAGE, "counts": {"Footwear": 2}},
    FIRST_PAGE,
    EMPTY_PAGE,  # no matches
    EMPTY_PAGE,  # past the last page
]


def guide_expressions(language):
    """Collect comparable results from each framework's native objects."""
    inputs = list(SUGGESTIONS)
    pages = "first, second, clothing, footwear, cleared"
    return {
        "python": [
            f"[suggest(s) for s in {inputs!r}]",
            f'[{pages}, browse("sandals"), browse("running", page=3)]',
        ],
        "ruby": [
            f"{json.dumps(inputs)}.map {{ |s| suggest(s) }}",
            f'[{pages}, browse("sandals"), browse("running", page: 3)]',
        ],
        "ts": [
            f"await Promise.all({json.dumps(inputs)}.map(suggest))",
            f'[{pages}, await browse("sandals"), await browse("running", undefined, 3)]',
        ],
        "cs": [
            "await CheckSuggestions(new string[] {"
            + ", ".join(map(json.dumps, inputs))
            + "})",
            "new[] { "
            + pages
            + ', await Browse("sandals"), await Browse("running", page: 3) }'
            + ".Select(p => new { counts = p.Counts, titles = p.Titles })",
        ],
    }[language]


def check_guide_sql(target, topic, output):
    """The same sample rows can also come from a phrase prefix or two queries."""
    sql = " ".join(output.lower().split())
    if topic == "autocomplete":
        if "pdb.alias('title_prefix')" not in sql:
            raise ValueError(f"{target}: expected a lookup on the edge n-gram alias")
        if "===" not in sql and "pdb.term(" not in sql:
            raise ValueError(f"{target}: expected an exact prefix lookup")
    else:
        reads = re.findall(r'\bfrom "?products"?(?=\s|$)', sql)
        windows = re.findall(r"pdb\.agg\(.*?\) over\s*\(\s*\)", sql)
        if len(reads) != len(FACET_PAGES) or len(windows) != len(FACET_PAGES):
            raise ValueError(f"{target}: expected one windowed pdb.agg query per page")


def guide_program(target, language, topic):
    """Combine each guide’s imports, query and navigation calls in one program."""
    body = guide_block(target, language, topic)
    if target == "efcore":
        body = (
            guide_block(target, "cs Imports", topic)
            + "await using var dbContext = new AppDbContext();\n"
            + body
        )
    if topic == "faceted-search":
        body += "\n" + guide_block(target, f"{language} Navigation", topic)
    return body


def check_search_guides(target, cwd, env):
    """Execute the worked examples and compare their outputs across ORMs."""
    language = {
        "django": "python",
        "sqlalchemy": "python",
        "rails": "ruby",
        "drizzle": "ts",
        "efcore": "cs",
    }[target]
    expected = {
        "autocomplete": list(SUGGESTIONS.values()),
        "faceted-search": FACET_PAGES,
    }
    # Log the SQL in the disposable apps without changing the guide queries.
    if target == "drizzle":
        db = cwd / "db.ts"
        db.write_text(
            db.read_text().replace(
                "drizzle({ client })", "drizzle({ client, logger: true })"
            )
        )
    elif target == "efcore":
        db = cwd / "AppDbContext.cs"
        db.write_text(
            db.read_text().replace(
                "options.UseNpgsql(",
                "options.LogTo(Console.WriteLine, "
                "Microsoft.Extensions.Logging.LogLevel.Information).UseNpgsql(",
            )
        )
    elif target == "sqlalchemy":
        with (cwd / "db.py").open("a") as file:
            file.write("\nengine.echo = True\n")
    for topic, expression in zip(expected, guide_expressions(language), strict=True):
        body = guide_program(target, language, topic)
        if language == "python":
            code = (
                body
                + f"\nimport json\nprint('GUIDE_RESULT=' + json.dumps({expression}))"
            )
            if target == "django":
                code = (
                    "from django.db import connection\nconnection.force_debug_cursor = True\n"
                    + code
                    + "\nfor query in connection.queries: print(query['sql'])"
                )
            cmd = (
                ["python3", "manage.py", "shell", "-c", code]
                if target == "django"
                else ["python3", "-c", code]
            )
        elif language == "ts":
            code = (
                body
                + f"""\nimport {{ client }} from "./db";
console.log("GUIDE_RESULT=" + JSON.stringify({expression}));
await client.end();
"""
            )
            (cwd / "guide.ts").write_text(code)
            cmd = ["npx", "tsx", "guide.ts"]
        elif language == "ruby":
            body = (
                'ActiveSupport::Notifications.subscribe("sql.active_record") '
                "{ |event| puts event.payload[:sql] }\n" + body
            )
            code = body + f'\nputs "GUIDE_RESULT=" + ({expression}).to_json'
            cmd = ["bin/rails", "runner", code]
        else:
            if topic == "autocomplete":
                body += """
async Task<List<List<string>>> CheckSuggestions(string[] inputs) {
    var rows = new List<List<string>>();
    foreach (var input in inputs) rows.Add(await Suggest(input));
    return rows;
}
"""
            code = (
                body
                + '\nConsole.WriteLine("GUIDE_RESULT=" + '
                + f"System.Text.Json.JsonSerializer.Serialize({expression}));\n"
            )
            (cwd / "Program.cs").write_text(code)
            cmd = ["dotnet", "run"]
        output = subprocess.run(
            cmd, cwd=cwd, env=env, text=True, stdout=subprocess.PIPE, check=False
        )
        print(output.stdout, flush=True)
        output.check_returncode()
        check_guide_sql(target, topic, output.stdout)
        actual = json.loads(output.stdout.split("GUIDE_RESULT=")[-1].splitlines()[0])
        if actual != expected[topic]:
            raise ValueError(
                f"{target} {topic}: expected {expected[topic]}, got {actual}"
            )
        print(f"PASS: {target} {topic}", flush=True)


def validate_setup_coverage(target):
    """Reject setup inventory entries that the scenario did not actually consume."""
    _, outside = inventory()
    tab_digests = {
        fence_digest(info, body)
        for info, body in FENCE_PATTERN.findall(TABS[LABELS[target]])
    }
    if target in GUIDE_TARGETS:
        tab_digests.update(
            fence_digest(info, body)
            for topic in GUIDE_TOPICS
            for info, body in FENCE_PATTERN.findall(guide_source(target, topic))
        )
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
                globals()["setup_" + target](cwd, env)
                validate_setup_coverage(target)
                verify(cwd, env)
                print(
                    f"PASS: {LABELS[target]} setup, migrations, first index and first query",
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
