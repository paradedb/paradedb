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
    "django": "py",
    "rails": "rb",
    "sqlalchemy": "py",
    "drizzle": "ts",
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
EXTERNAL_INDEXES = (
    "reference/filtering-and-sorting/filtering/external-indexes.mdx::fence-"
)
SYNONYMS = "reference__full-text__synonyms__"
SYNONYM_SETUP = SYNONYMS + "getting-started__group-001"
SYNONYM_INDEX = SYNONYMS + "getting-started__group-002"
CHUNKING = "reference__vector__chunked-search__"
CHUNK_SETUP = CHUNKING + "group-001"
CHUNK_INDEX = CHUNKING + "group-002"
# SQL prerequisites can come from standalone fences or a CodeGroup's SQL tab.
CODEGROUP_SETUP = {
    "reference__filtering-and-sorting__filtering__external-indexes__group-002": [
        EXTERNAL_INDEXES + "001"
    ],
    "reference__filtering-and-sorting__filtering__external-indexes__group-004": [
        EXTERNAL_INDEXES + "017"
    ],
}
# These groups define ORM models for later examples on the same page.
MODEL_GROUPS = {
    "reference__full-text__score__group-003": "Order",
    "reference__filtering-and-sorting__filtering__external-indexes__group-001": "MockItemGeo",
    "reference__filtering-and-sorting__filtering__external-indexes__group-003": "MockItemPath",
    "reference__indexing__field-types__arrays__group-001": "ArrayDemo",
}
SYNONYM_MODEL = "reference/full-text/synonyms/getting-started.mdx::fence-007"
SCRIPT_DIR = Path(__file__).resolve().parent
DOCS_ROOT = SCRIPT_DIR.parent.parent / "docs"
OUTPUT_ROOT = SCRIPT_DIR / "verify"
COVERAGE_PATH = SCRIPT_DIR / "docs_snippet_coverage.json"
DOCS_JSON_PATH = DOCS_ROOT / "docs.json"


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
        ("django", "python"),
        ("sqlalchemy", "python"),
        ("rails", "ruby"),
        ("drizzle", "ts"),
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
        if key == SYNONYM_MODEL:
            mode = "model"
        elif key.startswith(
            (
                "start/configure-your-environment.mdx::",
                "start/create-your-first-index.mdx::",
            )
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


def write_standalone_snippets(outputs, outside, coverage):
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
        # Standalone SQL runs with isolated fixtures, not whatever the previous example left behind.
        prefix = f"\\i {SCRIPT_DIR / 'bootstrap_code_snippet_tables.sql'}\n"
        if "CREATE INDEX" not in body:
            prefix += f"\\i {SCRIPT_DIR / 'create_code_snippet_indexes.sql'}\n"
        filename = key.replace("/", "__").replace(".mdx::", "__") + ".sql"
        (outputs["sql"] / filename).write_text(prefix + body + "\n")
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


def prepare_synonym_snippet(name, target, body, sources):
    """Isolate synonym examples and map their reader-supplied file to a fixture."""
    if target == "sql":
        setup = ""
        if name != SYNONYM_SETUP:
            setup += sources[SYNONYM_SETUP]
        if name not in (SYNONYM_SETUP, SYNONYM_INDEX):
            setup += sources[SYNONYM_INDEX]
        body = (
            f"\\i {SCRIPT_DIR / 'bootstrap_code_snippet_tables.sql'}\n"
            f"\\i {SCRIPT_DIR / 'create_code_snippet_indexes.sql'}\n" + setup + body
        )
    body = body.replace(
        "synonyms.txt", (OUTPUT_ROOT / "fixtures/synonyms.txt").as_posix()
    )
    return body


def write_synonym_fixtures(sources):
    """Derive rule-table fixtures from the quickstart's executable SQL tabs."""
    fixtures = OUTPUT_ROOT / "fixtures"
    drop_synonyms = "DROP TABLE IF EXISTS shop_synonyms, synonyms CASCADE;\n"
    (fixtures / "synonyms-drop.sql").write_text(drop_synonyms)
    (fixtures / "synonyms-table.sql").write_text(drop_synonyms + sources[SYNONYM_SETUP])
    (fixtures / "synonyms.sql").write_text(
        drop_synonyms + sources[SYNONYM_SETUP] + sources[SYNONYM_INDEX]
    )
    (fixtures / "synonyms.txt").write_text(
        "tv, television\n# comment\n\nfoo\\,bar, baz\n"
    )


def write_chunk_fixtures(sources):
    """Derive chunk fixtures from the setup and index tabs."""
    fixtures = OUTPUT_ROOT / "fixtures"
    drop = "DROP TABLE IF EXISTS document_chunks;\n"
    table = drop + sources[CHUNK_SETUP]
    (fixtures / "chunks-drop.sql").write_text(drop)
    (fixtures / "chunks-table.sql").write_text(table)
    (fixtures / "chunks.sql").write_text(table + sources[CHUNK_INDEX])


def write_tutorial_fixtures(sources):
    """Use the same model files and bindings readers create during setup."""
    fixtures = OUTPUT_ROOT / "fixtures"
    shutil.rmtree(fixtures, ignore_errors=True)
    fixtures.mkdir()
    (fixtures / "ShopSynonym.cs").write_text(sources[SYNONYM_MODEL])
    config = (DOCS_ROOT / "start/configure-your-environment.mdx").read_text()
    setup = dict(FENCE_PATTERN.findall(config))
    (fixtures / "models.py").write_text(setup["python models.py"])
    (fixtures / "mock_item.rb").write_text(setup["ruby app/models/mock_item.rb"])
    (fixtures / "myapp").mkdir()
    (fixtures / "myapp/__init__.py").touch()
    (fixtures / "myapp/models.py").write_text(setup["python myapp/models.py"])
    db = setup["ts db.ts"].replace(
        '"postgres://postgres:<PASSWORD>@localhost:5432/paradedb"',
        "process.env.DATABASE_URL!",
    )
    (fixtures / "db.ts").write_text(db)
    schema, separator, _ = db.partition("export const mockItems =")
    if not separator:
        raise ValueError("Missing mockItems declaration in db.ts")
    (fixtures / "schema.ts").write_text(schema)
    (fixtures / "bindings.ts").write_text(setup["ts"])


def model_definitions(groups):
    """Collect the documented mappings required by reference examples."""
    fixtures = OUTPUT_ROOT / "fixtures"
    models = {}
    for name, model in MODEL_GROUPS.items():
        targets = {"efcore", "django", "sqlalchemy"}
        if model != "ArrayDemo":
            targets.update({"rails", "drizzle"})
        snippets = extract_snippets(groups[name], targets)
        (fixtures / f"{model}.cs").write_text(snippets.pop("efcore"))
        models[model] = snippets

    # Reuse the model declarations from the setup blocks without rerunning DDL.
    for name, model in [(CHUNK_SETUP, "DocumentChunk"), (SYNONYM_SETUP, "ShopSynonym")]:
        models[model] = {}
        for target, body in extract_snippets(groups[name]).items():
            if target in ("rails", "django", "sqlalchemy"):
                imports = [
                    line for line in body.splitlines() if line.startswith("from ")
                ]
                declaration = body[body.index(f"class {model}") :]
                models[model][target] = "\n".join([*imports, declaration])
            elif target == "drizzle" and model == "ShopSynonym":
                models[model][target] = body[body.index("var shopSynonyms =") :]
    return models


DRIZZLE_TABLES = {
    "Order": "orders",
    "MockItemGeo": "mockItemsGeo",
    "MockItemPath": "mockItemsPaths",
    "ShopSynonym": "shopSynonyms",
}


def with_models(target, body, models):
    """Load only the declarations referenced by this example."""
    for model, definitions in models.items():
        variable = DRIZZLE_TABLES.get(model) if target == "drizzle" else model
        if target in definitions and variable and re.search(rf"\b{variable}\b", body):
            body = definitions[target] + "\n" + body
    return body


def extract():
    """Validate coverage and emit snippets for the smoke-test harnesses."""
    groups, outside = inventory()
    if not groups:
        raise ValueError("No documentation CodeGroups found")
    coverage = resolve_coverage(outside, json.loads(COVERAGE_PATH.read_text()))
    sources = {key: fence["body"] for key, fence in outside.items()}
    sources.update(
        (name, extract_snippets(group)["sql"])
        for name, group in groups.items()
        if name.startswith(SYNONYMS) or name in (CHUNK_SETUP, CHUNK_INDEX)
    )
    outputs = {target: OUTPUT_ROOT / target for target in TARGET_SUFFIXES}
    for path in outputs.values():
        shutil.rmtree(path, ignore_errors=True)
        path.mkdir(parents=True, exist_ok=True)
    write_tutorial_fixtures(sources)
    models = model_definitions(groups)
    counts = Counter()
    for name, group in groups.items():
        if (
            name in MODEL_GROUPS
            or name in IGNORED_CODEGROUPS
            or not any(classify(info) for info, _ in FENCE_PATTERN.findall(group))
        ):
            continue
        try:
            snippets = extract_snippets(group)
        except ValueError as error:
            raise ValueError(f"{name}: {error}") from error
        for target, body in snippets.items():
            if name.startswith(SYNONYMS):
                body = prepare_synonym_snippet(name, target, body, sources)
            if target == "sql" and name in CODEGROUP_SETUP:
                body = (
                    f"\\i {SCRIPT_DIR / 'bootstrap_code_snippet_tables.sql'}\n"
                    + "".join(sources[key] for key in CODEGROUP_SETUP[name])
                    + body
                )
            if name not in (SYNONYM_SETUP, CHUNK_SETUP):
                body = with_models(target, body, models)
            (outputs[target] / f"{name}.{TARGET_SUFFIXES[target]}").write_text(body)
            counts[target] += 1
    counts["sql"] += write_standalone_snippets(outputs, outside, coverage)
    write_synonym_fixtures(sources)
    write_chunk_fixtures(sources)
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
