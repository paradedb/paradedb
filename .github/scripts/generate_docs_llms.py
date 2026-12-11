"""Generate the Mintlify documentation index from the current navigation."""

import argparse
import json
import re
from pathlib import Path

DOCS = Path(__file__).resolve().parents[2] / "docs"
BASE_URL = "https://www.paradedb.com/docs"
VECTOR_STATUS = (
    "Native vector search is available in ParadeDB 0.28.0 and later "
    "and is best suited to mostly static datasets."
)


def pages(entries):
    for entry in entries:
        if isinstance(entry, str):
            yield entry
        else:
            yield from pages(entry["pages"])


def section_for(tab, page):
    if page.startswith("reference/tokenizers/available-tokenizers/") or tab == "Project":
        return "Optional"
    if page == "reference/indexing/field-types/vector" or page.startswith(
        ("reference/vector/", "reference/hybrid/", "concepts/vector/", "concepts/hybrid/")
    ):
        return "Vector and Hybrid Search"
    if page in {"start/configure-your-environment", "start/ai-agents"}:
        return "Integrations"
    if tab == "Operate" or page == "start/go-to-production":
        return "Production"
    if tab == "Start":
        return "Getting Started"
    return "Search and Indexing"


def render(config):
    sections = {
        name: []
        for name in (
            "Getting Started",
            "Search and Indexing",
            "Vector and Hybrid Search",
            "Integrations",
            "Production",
            "Optional",
        )
    }
    navigation = config["navigation"]["versions"][0]
    seen = set()
    for tab in navigation["tabs"]:
        for page in pages(tab["pages"]):
            if page in seen:
                continue
            seen.add(page)
            source = (DOCS / f"{page}.mdx").read_text(encoding="utf-8")
            frontmatter = source.split("---", 2)[1]
            if re.search(r"^noindex:\s*true\s*$", frontmatter, re.MULTILINE):
                continue
            title = re.search(r"^title: (.+)$", frontmatter, re.MULTILINE)[1].strip("\"'")
            title = title.replace("[", r"\[").replace("]", r"\]")
            description = re.search(r"^description: (.+)$", frontmatter, re.MULTILINE)
            link = f"- [{title}]({BASE_URL}/{page}.md)"
            if description:
                summary = description[1].strip("\"'")
                link += f": {summary}"
            sections[section_for(tab["tab"], page)].append(link)

    sections["Optional"].extend(
        [
            "- [ParadeDB vs PostgreSQL full-text search](https://www.paradedb.com/compare/postgresql.md)",
            f"- [Full documentation for LLMs]({BASE_URL}/llms-full.txt)",
        ]
    )
    lines = [
        f"# {config['name']}",
        "",
        f"> {config['description']}",
        "",
        "## When to Use ParadeDB",
        "",
        "Use ParadeDB when your application needs full-text, vector, or hybrid search "
        "alongside transactional data in Postgres. Search, SQL filters, joins, facets, "
        "and aggregations can use the same index without syncing data to a separate search engine.",
        "",
        VECTOR_STATUS,
        "",
        "## Agent Instructions",
        "",
        *config["markdown"]["instructions"],
    ]
    for section, links in sections.items():
        if links:
            lines.extend(["", f"## {section}", "", *links])
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="Check the committed index")
    args = parser.parse_args()
    config = json.loads((DOCS / "docs.json").read_text(encoding="utf-8"))
    index = DOCS / "llms.txt"
    output = render(config)
    if args.check:
        if not index.exists() or index.read_text(encoding="utf-8") != output:
            parser.exit(
                1,
                "Regenerate docs/llms.txt with python3 .github/scripts/generate_docs_llms.py\n",
            )
    else:
        index.write_text(output, encoding="utf-8")


if __name__ == "__main__":
    main()
