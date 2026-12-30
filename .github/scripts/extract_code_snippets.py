#!/usr/bin/env python3
"""Inventory executable docs fences and extract explicitly covered examples."""

import argparse
import hashlib
import io
import json
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from collections import Counter
from functools import cache
from pathlib import Path

CODEGROUP_PATTERN = re.compile(r"<CodeGroup[ >].*?</CodeGroup>", re.DOTALL)
FENCE_PATTERN = re.compile(r"^```([^\n]*)\n(.*?)^```[ \t]*$", re.MULTILINE | re.DOTALL)
TARGET_SUFFIXES = {
    "sql": "sql",
    "prisma": "ts",
    "drizzle": "ts",
    "django": "py",
    "sqlalchemy": "py",
    "rails": "rb",
    "efcore": "cs",
}
EXECUTABLE_LANGUAGES = {
    "sql",
    "python",
    "ruby",
    "ts",
    "typescript",
    "cs",
    "csharp",
    "bash",
    "sh",
    "yml",
    "yaml",
    "js",
    "javascript",
}
IGNORED_CODEGROUPS = {
    "reference__tokenizers__available-tokenizers__lindera__group-001": (
        "Language alternatives; checked as separate SQL fences "
        "by the standalone inventory."
    ),
    "reference__indexing__field-types__vector__group-003": (
        "Non-executable distance metric fragments; "
        "covered by the runnable vector index examples."
    ),
}
SYNONYMS = "reference__full-text__synonyms__"
EXTERNAL = "reference__filtering-and-sorting__filtering__external-indexes__"
# Setup tabs create the tables and define mappings used by later examples.
MODEL_GROUPS = {
    SYNONYMS + "getting-started__group-001": ("ShopSynonym", "shop_synonyms"),
    "reference__vector__chunked-search__group-001": (
        "DocumentChunk",
        "document_chunks",
    ),
    "snippets__orders-setup__group-001": ("Order", "orders"),
    EXTERNAL + "group-001": ("MockItemGeo", "mock_items_geo"),
    EXTERNAL + "group-003": ("MockItemPath", "mock_items_paths"),
}
MODEL_PAGES = {
    name.split("__group-")[0].replace("__", "/") + ".mdx" for name in MODEL_GROUPS
}
SCRIPT_DIR = Path(__file__).resolve().parent
DOCS_ROOT = SCRIPT_DIR.parent.parent / "docs"
OUTPUT_ROOT = SCRIPT_DIR / "verify"
COVERAGE_PATH = SCRIPT_DIR / "docs_snippet_coverage.json"
DOCS_JSON_PATH = DOCS_ROOT / "docs.json"
ENVIRONMENT_PAGE = "start/configure-your-environment.mdx"
INDEX_PAGE = "start/create-your-first-index.mdx"
SETUP_PAGES = (ENVIRONMENT_PAGE, INDEX_PAGE)
GUIDE_PAGE = "guides/orm-migrations.mdx"
GUIDE_MODELS = {
    "prisma": "ts REPL",
    "drizzle": "ts schema.ts",
    "django": "python myapp/models.py",
    "sqlalchemy": "python product.py",
    "rails": "ruby app/models/product.rb",
    "efcore": "cs Product.cs",
}


@cache
def current_docs_version():
    """The release version that the deploy docs are pinned to."""
    docs_data = json.loads(DOCS_JSON_PATH.read_text(encoding="utf-8"))
    versions = docs_data.get("navigation", {}).get("versions", [])
    if not versions or "version" not in versions[0]:
        raise ValueError(f"No navigation version found in {DOCS_JSON_PATH}")
    return versions[0]["version"].lstrip("v")


def fence_digest(info, body):
    """Fingerprint a fence's language label and unchanged source.

    The release process rewrites the current version into deploy examples
    alongside docs/docs.json, so it is masked out: a release bump
    is not an edit that needs a new review.
    """
    normalized = body.replace(current_docs_version(), "{version}")
    return hashlib.sha256((info + "\n" + normalized).encode()).hexdigest()


def classify(info):
    """Resolve a labeled application fence to its verification target."""
    parts = set(info.lower().replace("ef core", "efcore").split())
    if info.lower().startswith("sql"):
        return "sql"
    for target, language in (
        ("prisma", "ts"),
        ("drizzle", "ts"),
        ("django", "python"),
        ("sqlalchemy", "python"),
        ("rails", "ruby"),
        ("efcore", "cs"),
    ):
        if info.lower().startswith(language) and target in parts:
            return target
    return ""


def codegroup_name(path, index):
    """Build a stable identity for a page CodeGroup."""
    return path.with_suffix("").as_posix().replace("/", "__") + f"__group-{index:03d}"


def extract_snippets(codegroup, targets=tuple(TARGET_SUFFIXES)):
    """Require exactly one executable example for each supported target."""
    snippets = {}
    for info, body in FENCE_PATTERN.findall(codegroup):
        target = classify(info)
        if not target:
            raise ValueError(f"Unrecognized CodeGroup language: {info}")
        if target in snippets:
            raise ValueError(f"Duplicate {target} fence in CodeGroup")
        snippets[target] = body.rstrip("\n") + "\n"
    missing = set(targets) - snippets.keys()
    if missing:
        raise ValueError(f"CodeGroup is missing variants: {', '.join(sorted(missing))}")
    return snippets


def inventory(docs_root=DOCS_ROOT):
    """Give every relevant fence an identity, including Tabs and standalone SQL."""
    groups, outside = {}, {}
    for doc in sorted(docs_root.rglob("*.mdx")):
        rel = doc.relative_to(docs_root)
        if rel.parts[:2] == ("project", "changelog"):
            continue  # Historical API examples are not current-client contracts.
        text = doc.read_text()
        spans = list(CODEGROUP_PATTERN.finditer(text))
        if rel.as_posix() in MODEL_PAGES:
            spans.extend(
                re.finditer(r'<Tabs>\s*<Tab title="SQL">.*?</Tabs>', text, re.DOTALL)
            )
            spans.sort(key=lambda span: span.start())
        for index, group in enumerate(spans, 1):
            groups[codegroup_name(rel, index)] = group.group()
        for index, fence in enumerate(FENCE_PATTERN.finditer(text), 1):
            enclosing = next(
                (
                    i
                    for i, group in enumerate(spans, 1)
                    if group.start() <= fence.start() < group.end()
                ),
                None,
            )
            if (
                enclosing
                and codegroup_name(rel, enclosing) not in IGNORED_CODEGROUPS
                and any(
                    classify(info)
                    for info, _ in FENCE_PATTERN.findall(spans[enclosing - 1].group())
                )
            ):
                continue
            info, body = fence.groups()
            if info.split()[0].lower() not in EXECUTABLE_LANGUAGES:
                continue
            key = f"{rel.as_posix()}::fence-{index:03d}"
            outside[key] = {
                "info": info,
                "body": body,
                "sha256": fence_digest(info, body),
            }
    for path in sorted((docs_root / "guides/migrations").glob("*.sql")):
        body = path.read_text()
        outside[path.relative_to(docs_root).as_posix()] = {
            "info": "sql",
            "body": body,
            "sha256": fence_digest("sql", body),
        }
    return groups, outside


def skipped_coverage(outside, groups):
    """Require a reason and unchanged source for each unexecuted exception."""
    coverage = {}
    for group in groups:
        if not group["reason"]:
            raise ValueError("Skipped snippets need a reason")
        for key, digest in group["fences"]:
            if key not in outside or outside[key]["sha256"] != digest:
                raise ValueError(f"Skipped snippet changed or disappeared: {key}")
            if key in coverage:
                raise ValueError(f"Duplicate skipped snippet: {key}")
            coverage[key] = {"mode": "skip"}
    return coverage


def resolve_coverage(outside, exceptions):
    """Run ordinary SQL automatically; require reviewed exceptions for other fences.

    Only skips retain digests: editing an unexecuted example requires a new review.
    Setup fences are checked against the tutorial runner's consumed source blocks.
    """
    coverage = skipped_coverage(outside, exceptions["skips"])
    for key, fence in outside.items():
        if key in coverage:
            continue
        page = key.partition("::")[0]
        if page in SETUP_PAGES or (
            page == GUIDE_PAGE and fence["info"] in GUIDE_MODELS.values()
        ):
            mode = "setup"
        elif fence["info"].split()[0].lower() == "sql":
            mode = "sql"
        else:
            raise ValueError(f"Unclassified non-SQL snippet: {key}")
        coverage[key] = {"mode": mode}
    for key, entry in exceptions["sql"].items():
        if key not in coverage or coverage[key]["mode"] != "sql":
            raise ValueError(f"Unknown SQL scenario: {key}")
        for dependency in entry.get("setup", []):
            if dependency not in outside:
                raise ValueError(f"Unknown scenario fixture {dependency} for {key}")
        coverage[key].update(entry)
    return coverage


def guide_fixtures(outside):
    """Load the model definitions from the migration guide for query tests."""

    def source(label):
        matches = [
            fence["body"]
            for key, fence in outside.items()
            if key.partition("::")[0] == GUIDE_PAGE and fence["info"] == label
        ]
        if len(matches) != 1:
            raise ValueError(f"Expected one {label} in {GUIDE_PAGE}")
        return matches[0]

    models = {target: source(info) for target, info in GUIDE_MODELS.items()}
    fixtures = OUTPUT_ROOT / "fixtures"
    (fixtures / "Product.cs").write_text(models.pop("efcore"))
    (fixtures / "drizzle/schema.ts").write_text(models["drizzle"])
    models["drizzle"] = 'import { products } from "./schema.ts";'
    return models


def sql_sources(outside, setups):
    """Read the tutorial setup and page-specific fixtures from the documentation."""
    sources = {table: setups[name]["sql"] for name, (_, table) in MODEL_GROUPS.items()}
    for page in SETUP_PAGES:
        sources[page] = "".join(
            fence["body"]
            for key, fence in outside.items()
            if key.partition("::")[0] == page and fence["info"] == "sql"
        )
        if not sources[page]:
            raise ValueError(f"Missing SQL setup in {page}")
    return sources


def snippet_setup(sql, sources):
    """Start from clean tables, leaving index creation to DDL examples."""
    setup = f"\\i {SCRIPT_DIR / 'bootstrap_code_snippet_tables.sql'}\n"
    setup += sources[ENVIRONMENT_PAGE]
    if not re.search(r"CREATE INDEX\b[^;]*\bON\s+mock_items\b", sql, re.IGNORECASE):
        setup += sources[INDEX_PAGE]
    for _, table in MODEL_GROUPS.values():
        if (
            re.search(rf"\b{table}(?:_idx)?\b", sql, re.IGNORECASE)
            and sql.strip() != sources[table].strip()
        ):
            setup += sources[table]
    return setup


def write_standalone_snippets(outputs, outside, coverage, sources):
    """Emit SQL scenarios with their prerequisites and expected warnings."""
    count = 0
    for key, entry in coverage.items():
        if entry["mode"] != "sql":
            continue
        body = (
            "\n".join(
                outside[dependency]["body"] for dependency in entry.get("setup", [])
            )
            + "\n"
            + outside[key]["body"]
        )
        if entry.get("extensions"):
            body = (
                "BEGIN;\n"
                + "".join(
                    f"CREATE EXTENSION IF NOT EXISTS {extension};\n"
                    for extension in entry["extensions"]
                )
                + body
                + "\nROLLBACK;\n"
            )
        filename = (
            key.removesuffix(".sql").replace("/", "__").replace(".mdx::", "__") + ".sql"
        )
        setup = snippet_setup(body, sources)
        (outputs["sql"] / filename).write_text(setup + body + "\n")
        if entry.get("warning"):
            (outputs["sql"] / filename).with_suffix(".warning").write_text(
                entry["warning"] + "\n"
            )
        count += 1
    return count


def git(*args):
    """Read Git output for documentation snippet comparisons."""
    return subprocess.check_output(["git", *args])


def snippets_unchanged(base, head):
    """Compare executable snippets at the merge base and requested head."""
    base = git("merge-base", base, head).decode().strip()
    paths = git("diff", "--no-renames", "--name-only", "-z", base, head).split(b"\0")
    paths = [path for path in paths if path]
    if not paths or any(not path.startswith(b"docs/") for path in paths):
        return False
    # The docs version is also an input to snippet classification and extraction.
    if b"docs/docs.json" in paths:
        return False
    with tempfile.TemporaryDirectory() as temp:
        for name, ref in (("base", base), ("head", head)):
            with tarfile.open(
                fileobj=io.BytesIO(git("archive", ref, "docs"))
            ) as archive:
                archive.extractall(Path(temp) / name, filter="data")
        return inventory(Path(temp) / "base/docs") == inventory(
            Path(temp) / "head/docs"
        )


def main():
    """Compare snippet revisions or validate and extract the current inventory."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compare", nargs=2, metavar=("BASE", "HEAD"))
    args = parser.parse_args()
    if args.compare:
        try:
            if snippets_unchanged(*args.compare):
                print("snippets=unchanged")
        except (
            OSError,
            ValueError,
            tarfile.TarError,
            subprocess.CalledProcessError,
        ) as error:
            print(f"Could not compare docs snippets: {error}", file=sys.stderr)
        return 0
    return extract()


def efcore_program(example, program):
    """Replace the query block in the tutorial program."""
    before, query = program.split("// Start of query block")
    _, after = query.split("// End of query block")
    return before + example + after


def write_tutorial_fixtures():
    """Use the same model files and bindings readers create during setup."""
    fixtures = OUTPUT_ROOT / "fixtures"
    shutil.rmtree(fixtures, ignore_errors=True)
    fixtures.mkdir()
    (fixtures / "synonyms.txt").write_text(
        "tv, television\n# comment\n\nfoo\\,bar, baz\n"
    )
    config = (DOCS_ROOT / ENVIRONMENT_PAGE).read_text()
    setup = dict(FENCE_PATTERN.findall(config))
    for title in ("Prisma", "Drizzle"):
        tab = config.split(f'<Tab title="{title}">', 1)[1].split("</Tab>", 1)[0]
        fences = FENCE_PATTERN.findall(tab)
        project = fixtures / title.lower()
        project.mkdir()
        install = next(body for info, body in fences if info == "bash")
        (project / "install.sh").write_text(install)
        for info, body in fences:
            if info == "ts REPL":
                (project / "bindings.ts").write_text(body)
            elif info == "ts db.ts":
                source = body.replace(
                    '"postgres://postgres:<PASSWORD>@localhost:5432/paradedb"',
                    "process.env.DATABASE_URL!",
                )
                (project / "db.ts").write_text(source)

    (fixtures / "models.py").write_text(setup["python models.py"])
    (fixtures / "mock_item.rb").write_text(setup["ruby app/models/mock_item.rb"])
    (fixtures / "myapp").mkdir()
    (fixtures / "myapp/__init__.py").touch()
    (fixtures / "myapp/models.py").write_text(setup["python myapp/models.py"])
    return setup["cs Program.cs"].replace(
        '"Host=localhost;Port=5432;Database=paradedb;Username=postgres;Password=<PASSWORD>"',
        'Environment.GetEnvironmentVariable("DOCS_CONNECTION_STRING")!',
    )


def validate_setup(name, commands):
    """Compare the SQL in each client, including Drizzle's separate statements."""
    if set(commands) != set(TARGET_SUFFIXES):
        raise ValueError(f"Missing or unknown setup tabs in {name}")
    expected = commands["sql"].split()
    for target, command in commands.items():
        statements = re.findall(
            r"(?:CREATE |DROP |INSERT |ALTER |CALL ).*?;", command, re.DOTALL
        )
        if " ".join(statements).split() != expected:
            raise ValueError(f"{name}: {target} setup differs from SQL")


def setup_examples(groups):
    """Run each client setup independently and reuse its mapping in query examples."""
    setups, models = {}, {}
    for name, (model, _) in MODEL_GROUPS.items():
        tabs = re.findall(r'<Tab title="([^"]+)">(.*?)</Tab>', groups[name], re.DOTALL)
        commands, mappings = {}, {}
        for title, content in tabs:
            target = title.lower().replace(" ", "")
            if target in commands:
                raise ValueError(f"Duplicate {title} tab in {name}")
            (_, command), *mapping = FENCE_PATTERN.findall(content)
            commands[target] = command
            if target == "sql":
                if mapping:
                    raise ValueError(f"Unexpected mapping in {name} ({title})")
                continue
            ((info, body),) = mapping
            if target == "efcore":
                if info != f"cs {model}.cs":
                    raise ValueError(f"Expected {model}.cs in {name}")
                (OUTPUT_ROOT / "fixtures" / f"{model}.cs").write_text(body)
            else:
                mappings[target] = body
                commands[target] += "\n" + body
        validate_setup(name, commands)
        setups[name], models[model] = commands, mappings
    return setups, models


TYPESCRIPT_TABLES = {
    "Product": "products",
    "Order": "orders",
    "MockItemGeo": "mockItemsGeo",
    "MockItemPath": "mockItemsPaths",
    "ShopSynonym": "shopSynonyms",
    "DocumentChunk": "documentChunks",
}


def with_models(target, body, models):
    """Load only the declarations referenced by this example."""
    for model, definitions in models.items():
        variable = (
            TYPESCRIPT_TABLES.get(model) if target in {"prisma", "drizzle"} else model
        )
        # Django reverse lookups reference a related model by its lowercase name.
        reverse = target == "django" and re.search(rf"\b{model.lower()}__", body)
        if target in definitions and (
            reverse or (variable and re.search(rf"\b{variable}\b", body))
        ):
            body = definitions[target] + "\n" + body
    return body


def prepare_outputs():
    """Clear previously extracted examples for each client."""
    outputs = {target: OUTPUT_ROOT / target for target in TARGET_SUFFIXES}
    for path in outputs.values():
        shutil.rmtree(path, ignore_errors=True)
        path.mkdir(parents=True, exist_ok=True)
    return outputs


def codegroup_examples(groups, setups, models, guide_models):
    """Resolve setup commands and query examples with their own model definitions."""
    for name, group in groups.items():
        if name in IGNORED_CODEGROUPS or not any(
            classify(info) for info, _ in FENCE_PATTERN.findall(group)
        ):
            continue
        if name in setups:
            yield name, setups[name]
            continue
        try:
            snippets = extract_snippets(group)
        except ValueError as error:
            raise ValueError(f"{name}: {error}") from error
        # Reference joins use product__ for a ForeignKey to MockItem in Django.
        scope = guide_models if name.startswith("guides__") else models
        yield (
            name,
            {
                target: with_models(target, body, scope)
                for target, body in snippets.items()
            },
        )


def write_codegroups(groups, outside, outputs, group_setup):
    """Emit client examples and their shared SQL fixtures from the setup tabs."""
    program = write_tutorial_fixtures()
    setups, models = setup_examples(groups)
    guide_models = {"Product": guide_fixtures(outside)}
    sources = sql_sources(outside, setups)
    counts = Counter()
    for name, snippets in codegroup_examples(groups, setups, models, guide_models):
        setup = "".join(
            (
                extract_snippets(groups[key])["sql"]
                if key in groups
                else outside[key]["body"]
            )
            + "\n"
            for key in group_setup.get(name, [])
        )
        (OUTPUT_ROOT / "fixtures" / f"{name}.sql").write_text(
            snippet_setup(setup + snippets["sql"], sources) + setup
        )
        for target, body in snippets.items():
            if name.startswith(SYNONYMS):
                body = body.replace(
                    "synonyms.txt", str(OUTPUT_ROOT / "fixtures/synonyms.txt")
                )
            if target == "efcore":
                body = efcore_program(body, program)
            (outputs[target] / f"{name}.{TARGET_SUFFIXES[target]}").write_text(body)
            counts[target] += 1
    return counts, sources


def extract():
    """Validate coverage and emit snippets for the smoke-test harnesses."""
    groups, outside = inventory()
    if not groups:
        raise ValueError("No documentation CodeGroups found")
    exceptions = json.loads(COVERAGE_PATH.read_text())
    coverage = resolve_coverage(outside, exceptions)
    for name in exceptions["group_setup"]:
        if name not in groups:
            raise ValueError(f"Unknown setup target: {name}")
    outputs = prepare_outputs()
    counts, sources = write_codegroups(
        groups, outside, outputs, exceptions["group_setup"]
    )
    for name, warning in exceptions["group_warnings"].items():
        if not (outputs["sql"] / f"{name}.sql").is_file():
            raise ValueError(f"Unknown SQL CodeGroup: {name}")
        (outputs["sql"] / f"{name}.warning").write_text(warning + "\n")
    counts["sql"] += write_standalone_snippets(outputs, outside, coverage, sources)
    for target in TARGET_SUFFIXES:
        if not counts[target]:
            raise ValueError(f"No snippets extracted for {target}")
    print(
        "Documentation snippets: "
        + ", ".join(f"{target}={counts[target]}" for target in TARGET_SUFFIXES)
    )
    print(
        f"Standalone inventory: {Counter(entry['mode'] for entry in coverage.values())}"
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except ValueError as error:
        print(error, file=sys.stderr)
        raise SystemExit(1) from error
