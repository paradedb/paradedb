#!/usr/bin/env python3
""".github/scripts/release.py.

Unified release artifact assembler for ParadeDB:
- Assembles unreleased SQL migration fragments into pg_search--<prev>--<target>.sql
- Syncs prior released SQL migrations from main and validates upgrade graph reachability
  and non-latest bridgeability via cargo-pgrx
- Assembles unreleased changelog fragments into docs/project/changelog/<version>.mdx
- Registers new versions in docs navigation and installation examples
"""

# pylint: disable=too-many-lines,too-many-locals,fixme

import argparse
import json
import re
import shutil
import subprocess
import sys
import tempfile
from collections import deque
from pathlib import Path
from textwrap import dedent

# First release with continuous pg_search/sql/ upgrade scripts.
MIGRATION_GRAPH_MIN_VERSION = "0.15.0"


def detect_target_version(repo_root, explicit_version):
    """Resolve target version from CLI args or Cargo.toml."""
    if explicit_version:
        return explicit_version

    cargo_toml = repo_root / "Cargo.toml"
    if cargo_toml.exists():
        with open(cargo_toml, "r", encoding="utf-8") as f:
            for line in f:
                if line.startswith("version ="):
                    return line.split("=")[1].strip().strip("\"'")

    print(
        "❌ Error: Target version not specified and not found in Cargo.toml",
        file=sys.stderr,
    )
    sys.exit(1)


def parse_semver(ver_str):
    """Parse semver string into a tuple of ints for sorting."""
    match = re.match(r"^v?(\d+)\.(\d+)\.(\d+)", ver_str)
    if match:
        return tuple(int(x) for x in match.groups())
    return (0, 0, 0)


def parse_version_order(ver_str):
    """Parse a release or -rc.N version into an ordered tuple, or None if invalid."""
    match = re.fullmatch(r"v?(\d+)\.(\d+)\.(\d+)(?:-rc\.(\d+))?", ver_str.strip())
    if not match:
        return None
    major, minor, patch, rc = match.groups()
    if rc is None:
        return (int(major), int(minor), int(patch), 1, 0)
    return (int(major), int(minor), int(patch), 0, int(rc))


def clean_version(version_str):
    """Strip leading v and prerelease suffix (-rc.*)."""
    return version_str.split("-")[0].lstrip("v")


# ==============================================================================
# SQL Migration Assembly
# ==============================================================================


def get_git_tags(repo_root=None):
    """Retrieve all semver git tags in the repo."""
    try:
        res = subprocess.run(
            ["git", "tag", "-l", "v*"],
            cwd=repo_root,
            capture_output=True,
            text=True,
            check=True,
        )
        tags = []
        for line in res.stdout.strip().splitlines():
            line = line.strip()
            if re.match(r"^v\d+\.\d+\.\d+$", line):
                tags.append(line.lstrip("v"))
        return tags
    except (subprocess.SubprocessError, FileNotFoundError):
        return []


def get_existing_sql_targets(sql_dir):
    """Find all target versions from existing pg_search--*--<target>.sql files."""
    targets = []
    for file in sql_dir.glob("pg_search--*--*.sql"):
        match = re.match(r"^pg_search--.+--(\d+\.\d+\.\d+)\.sql$", file.name)
        if match:
            targets.append(match.group(1))
    return targets


def latest_released_sql_version(sql_dir):
    """Return the newest released version present in this checkout's SQL chain."""
    released_targets = set(get_git_tags()) & set(get_existing_sql_targets(sql_dir))
    return max(released_targets, key=parse_semver, default=None)


def get_existing_sql_edges(sql_dir):
    """Find (source, target) version pairs from pg_search--<src>--<dst>.sql files."""
    edges = []
    for file in sql_dir.glob("pg_search--*--*.sql"):
        match = re.match(
            r"^pg_search--(\d+\.\d+\.\d+)--(\d+\.\d+\.\d+)\.sql$", file.name
        )
        if match:
            edges.append((match.group(1), match.group(2)))
    return edges


def shortest_sql_path(edges, start, end):
    """Return the shortest upgrade path (matching PostgreSQL BFS) from start to end."""
    if start == end:
        return [start]

    adjacency = {}
    for src, dst in edges:
        adjacency.setdefault(src, []).append(dst)
    for dsts in adjacency.values():
        dsts.sort(key=parse_semver)

    queue = deque([(start, [start])])
    visited = {start}
    while queue:
        node, path = queue.popleft()
        for nxt in adjacency.get(node, ()):
            if nxt == end:
                return path + [nxt]
            if nxt not in visited:
                visited.add(nxt)
                queue.append((nxt, path + [nxt]))
    return None


def upgrade_starting_versions(sql_dir, since_version):
    """Return sorted release versions to test upgrading from.

    Includes the pinned legacy baseline (`since_version`), the newest released
    version in this checkout's SQL chain, and the newest released patch of each
    prior minor series >= `since_version` present in this checkout's SQL scripts
    that is not visited on the shortest path from `since_version` to the newest
    release (such as a maintenance release cut after the next minor branched).
    """
    baseline = clean_version(since_version)
    edges = get_existing_sql_edges(sql_dir)
    tags = set(get_git_tags())
    latest = latest_released_sql_version(sql_dir)
    if latest is None:
        return []

    baseline_tuple = parse_semver(baseline)
    latest_tuple = parse_semver(latest)

    path = shortest_sql_path(edges, baseline, latest)
    covered = set(path) if path is not None else set()

    # Check both source and target endpoints so a release branch carrying a bridge
    # script (e.g. 0.27.2--0.28.0) without the earlier branch's patch script
    # (0.27.1--0.27.2) still discovers that starting point.
    sql_versions = {v for edge in edges for v in edge}
    latest_per_minor = {}
    for version in tags & sql_versions:
        ver_tuple = parse_semver(version)
        if not baseline_tuple <= ver_tuple < latest_tuple:
            continue
        major_minor = ver_tuple[:2]
        if major_minor >= latest_tuple[:2]:
            continue
        prev = latest_per_minor.get(major_minor)
        if prev is None or ver_tuple > parse_semver(prev):
            latest_per_minor[major_minor] = version

    starting = {baseline, latest}
    for tip in latest_per_minor.values():
        if tip not in covered:
            starting.add(tip)

    return sorted(starting, key=parse_semver)


def handle_upgrade_starting_versions_command(args, repo_root):
    """Print each discovered upgrade starting version tag, one per line."""
    sql_dir = repo_root / "pg_search" / "sql"
    versions = upgrade_starting_versions(sql_dir, args.since)
    if not versions:
        sys.exit("Could not find a matching version in the checked-out SQL chain")
    for version in versions:
        print(f"v{version}")


def handle_latest_sql_version_command(args, repo_root):
    """Print the migration tip, optionally restricted to tagged releases for discovery."""
    sql_dir = repo_root / "pg_search" / "sql"
    version = (
        latest_released_sql_version(sql_dir)
        if args.released
        else max(get_existing_sql_targets(sql_dir), key=parse_semver, default=None)
    )
    if version is None:
        sys.exit("Could not find a matching version in the checked-out SQL chain")
    print(f"v{version}")


def resolve_prev_version(repo_root, sql_dir, target_version, explicit_prev):
    """Determine the predecessor version to upgrade from."""
    if explicit_prev:
        return clean_version(explicit_prev)

    target_tuple = parse_semver(target_version)
    candidates = set(get_git_tags())
    candidates.update(get_existing_sql_targets(sql_dir))

    valid = [v for v in candidates if parse_semver(v) < target_tuple]
    if valid:
        valid.sort(key=parse_semver)
        return valid[-1]

    cargo_toml = repo_root / "Cargo.toml"
    if cargo_toml.exists():
        with open(cargo_toml, "r", encoding="utf-8") as f:
            for line in f:
                if line.startswith("version ="):
                    return clean_version(line.split("=")[1].strip().strip("\"'"))

    print(
        f"❌ Error: Could not determine previous version for target {target_version}",
        file=sys.stderr,
    )
    sys.exit(1)


def parse_pr_number(filename):
    """Extract PR number integer from fragment filename prefix."""
    match = re.match(r"^(\d+)\.", filename)
    if match:
        return int(match.group(1))
    return 0


def assemble_sql_files(
    repo_root,
    target_version,
    prev_version,
    preserve_fragments,
    *,
    output_dir=None,
    update_control_default=False,
):
    """Delegate SQL assembly and fragment removal to cargo-pgrx."""
    # pylint: disable=too-many-arguments
    command = [
        "cargo",
        "pgrx",
        "migrate",
        "assemble",
        target_version,
        "--package",
        "pg_search",
        "--prev-version",
        clean_version(prev_version),
        "--allow-empty",
    ]
    if preserve_fragments:
        command.append("--preserve-fragments")
    if output_dir:
        command.extend(["--output-dir", str(Path(output_dir).resolve())])
    if update_control_default:
        command.append("--update-control")
    # pgrx refuses to overwrite an existing migration, including on release reruns.
    subprocess.run(command, cwd=repo_root, check=True)


def _list_sql_scripts_on_ref(repo_root, git_ref):
    """Return released pg_search--<src>--<dst>.sql filenames on `git_ref`."""
    res = subprocess.run(
        ["git", "ls-tree", "--full-tree", "--name-only", f"{git_ref}:pg_search/sql"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=True,
    )
    scripts = []
    for name in res.stdout.splitlines():
        name = name.strip()
        match = re.fullmatch(r"pg_search--(\d+\.\d+\.\d+)--(\d+\.\d+\.\d+)\.sql", name)
        if match:
            scripts.append((name, match.group(1), match.group(2)))
    return scripts


def _read_sql_script_on_ref(repo_root, git_ref, filename):
    """Read raw bytes of `pg_search/sql/<filename>` from `git_ref`."""
    blob = subprocess.run(
        ["git", "cat-file", "blob", f"{git_ref}:pg_search/sql/{filename}"],
        cwd=repo_root,
        capture_output=True,
        check=True,
    )
    return blob.stdout


def sync_sql_from_main(repo_root, target_version, main_ref="origin/main"):
    """Copy missing released SQL scripts older than `target_version` from `main_ref`.

    Imports historical scripts and bridges from older maintenance branches that landed
    on `main` after this stable branch was cut, without pulling scripts from newer
    minor lines or overwriting existing files in `pg_search/sql/`.
    """
    target_tuple = parse_semver(clean_version(target_version))
    sql_dir = repo_root / "pg_search" / "sql"
    sql_dir.mkdir(parents=True, exist_ok=True)

    imported = []
    for filename, src, dst in _list_sql_scripts_on_ref(repo_root, main_ref):
        if parse_semver(src) >= target_tuple or parse_semver(dst) >= target_tuple:
            continue
        dest = sql_dir / filename
        if dest.exists():
            continue
        dest.write_bytes(_read_sql_script_on_ref(repo_root, main_ref, filename))
        imported.append(filename)

    imported.sort()
    if imported:
        print(
            f"Imported {len(imported)} prior SQL migration(s) from {main_ref}: "
            + ", ".join(imported)
        )
    else:
        print(f"No missing prior SQL migrations to import from {main_ref}.")
    return imported


def validate_release_migrations(
    repo_root,
    target_version,
    *,
    is_latest=True,
    is_beta=False,
    main_ref="origin/main",
):
    """Validate upgrade graph reachability and (for non-latest releases) bridgeability."""
    clean_ver = clean_version(target_version)
    sql_dir = repo_root / "pg_search" / "sql"
    # Prerelease scripts are excluded from MigrationGraph, so betas validate reachability
    # against the latest non-prerelease target in `pg_search/sql/` instead of `clean_ver`.
    ceiling = (
        max(get_existing_sql_targets(sql_dir), key=parse_semver, default=None)
        if is_beta
        else clean_ver
    )
    check_cmd = [
        "cargo",
        "pgrx",
        "migrate",
        "check",
        "--package",
        "pg_search",
        "--check-graph",
        "--min-version",
        MIGRATION_GRAPH_MIN_VERSION,
        "--format",
        "github",
    ]
    if ceiling is not None:
        min_tuple = parse_semver(MIGRATION_GRAPH_MIN_VERSION)
        ceiling_tuple = parse_semver(ceiling)
        required = sorted(
            {
                tag
                for tag in get_git_tags(repo_root)
                if min_tuple <= parse_semver(tag) < ceiling_tuple
            },
            key=parse_semver,
        )
        for ver in required:
            check_cmd.extend(["--require-version", ver])
    subprocess.run(check_cmd, cwd=repo_root, check=True)

    if is_latest or is_beta:
        return

    # For non-latest maintenance releases (e.g. 0.27.3 after 0.28.0 shipped), dry-run
    # bridge synthesis against `main_ref`'s SQL directory before approval so missing
    # fragments, diverged SQL, or object-ordering inversions fail before tagging.
    assembled = sorted(sql_dir.glob(f"pg_search--*--{clean_ver}.sql"))
    if not assembled:
        print(
            f"❌ Error: Could not find assembled migration targeting {clean_ver}",
            file=sys.stderr,
        )
        sys.exit(1)

    with tempfile.TemporaryDirectory() as combined_dir:
        combined = Path(combined_dir)
        for filename, _, _ in _list_sql_scripts_on_ref(repo_root, main_ref):
            (combined / filename).write_bytes(
                _read_sql_script_on_ref(repo_root, main_ref, filename)
            )
        for script in assembled:
            shutil.copy2(script, combined / script.name)

        print(f"Dry-running bridge synthesis for v{clean_ver} against {main_ref}...")
        subprocess.run(
            [
                "cargo",
                "pgrx",
                "migrate",
                "bridge",
                "--package",
                "pg_search",
                "--from",
                clean_ver,
                "--sql-dir",
                str(combined.resolve()),
                "--dry-run",
            ],
            cwd=repo_root,
            check=True,
        )


# ==============================================================================
# Changelog Assembly
# ==============================================================================


def get_changelog_dirs(repo_root):
    """Return (changelog_dir, unreleased_dir, page_prefix) based on docs layout.

    The canonical layout since the PR #6339 docs reorg is:
      docs/project/changelog/
      with docs.json page paths like 'project/changelog/<version>'

    TODO: Legacy accommodation for 0.25.x (remove after 0.25.x is EOL):
    Branch 0.25.x uses the pre-reorg layout:
      docs/changelog/
      with docs.json page paths like 'changelog/<version>'
    """
    project_changelog = repo_root / "docs" / "project" / "changelog"
    if project_changelog.exists():
        return project_changelog, project_changelog / "unreleased", "project/changelog"
    # Legacy fallback for 0.25.x
    legacy_changelog = repo_root / "docs" / "changelog"
    return legacy_changelog, legacy_changelog / "unreleased", "changelog"


def load_headers_map(json_path):
    """Load category header mappings from .changelog_headers.json."""
    if not json_path.exists():
        print(
            f"❌ Error: Required headers config file {json_path} not found.",
            file=sys.stderr,
        )
        sys.exit(1)
    try:
        with open(json_path, "r", encoding="utf-8") as f:
            return json.load(f)
    except (json.JSONDecodeError, OSError) as exc:
        print(
            f"❌ Error: Failed to parse {json_path}: {exc}",
            file=sys.stderr,
        )
        sys.exit(1)


def parse_frontmatter(content):
    """Parse YAML frontmatter header and title keys and return (header, title, body)."""
    match = re.match(r"^---\s*\n(.*?)\n---\s*\n?(.*)$", content, re.DOTALL)
    if not match:
        return None, None, content.strip()

    frontmatter, body = match.group(1), match.group(2).strip()
    header = None
    title = None
    for line in frontmatter.splitlines():
        line = line.strip()
        if line.startswith("header:"):
            header = line.split(":", 1)[1].strip().strip("\"'")
        elif line.startswith("title:"):
            title = line.split(":", 1)[1].strip().strip("\"'")
    return header, title, body


def collect_changelog_fragments(unreleased_dir, headers_map):
    """Read all unreleased mdx fragments and group them by header."""
    if not unreleased_dir.exists():
        return [], {}, []

    files = [
        f for f in unreleased_dir.glob("*.mdx") if f.is_file() and f.name != ".gitkeep"
    ]
    files.sort(key=lambda f: (parse_pr_number(f.name), f.name))

    grouped = {h: [] for h in headers_map}
    extras = []

    for fpath in files:
        with open(fpath, "r", encoding="utf-8") as f:
            header, title, body = parse_frontmatter(f.read())
        item = {"title": title, "body": body}
        if header and header in grouped:
            grouped[header].append(item)
        elif header:
            extras.append((f"## {header.title()}", item))
        else:
            fallback_key = next(iter(headers_map))
            grouped[fallback_key].append(item)

    return files, grouped, extras


def _normalize_changelog_item(item):
    if isinstance(item, str):
        return {"title": None, "body": item}
    return item


def render_changelog(version, headers_map, grouped, extras):
    """Render the full MDX changelog document."""
    release_url = f"https://github.com/paradedb/paradedb/releases/tag/v{version}"
    lines = [
        "---",
        f'title: "{version}"',
        f'description: "ParadeDB release notes for {version}"',
        "noindex: true",
        "---",
        "",
        f"See GitHub release: [v{version}]({release_url})",
        "",
    ]

    has_content = False
    for key, header_title in headers_map.items():
        raw_items = grouped.get(key, [])
        if raw_items:
            has_content = True
            lines.append(header_title)
            lines.append("")

            items = [_normalize_changelog_item(it) for it in raw_items]
            sections = [
                it for it in items if it.get("title") or it["body"].startswith("### ")
            ]
            bullets = [
                it
                for it in items
                if not (it.get("title") or it["body"].startswith("### "))
            ]

            for sec in sections:
                if sec.get("title") and not sec["body"].startswith("### "):
                    lines.append(f"### {sec['title']}")
                    lines.append("")
                lines.append(sec["body"])
                lines.append("")

            if sections and bullets:
                other_title = (
                    "### Minor Changes" if key == "other" else "### Other Changes"
                )
                lines.append(other_title)
                lines.append("")

            for b in bullets:
                lines.append(format_changelog_item(b["body"]))
                lines.append("")

    for title, raw_item in extras:
        has_content = True
        lines.append(title)
        lines.append("")
        item = _normalize_changelog_item(raw_item)
        if item.get("title") and not item["body"].startswith("### "):
            lines.append(f"### {item['title']}")
            lines.append("")
            lines.append(item["body"])
        elif item["body"].startswith("### "):
            lines.append(item["body"])
        else:
            lines.append(format_changelog_item(item["body"]))
        lines.append("")

    if not has_content:
        lines.append("## Changes")
        lines.append("")
        lines.append(f"- Maintenance and internal updates for {version}.")
        lines.append("")

    return "\n".join(lines)


def format_changelog_item(item_str):
    """Ensure changelog item starts with a bullet point."""
    lines = item_str.strip().splitlines()
    if not lines:
        return ""
    if lines[0].lstrip().startswith("-"):
        return "\n".join(lines)
    return "\n".join(
        f"- {line}" if i == 0 else (f"  {line}" if line.strip() else "")
        for i, line in enumerate(lines)
    )


def semver_key(page_str):
    """Extract a semver tuple from a changelog page path for sorting."""
    ver_part = page_str.split("/")[-1]
    match = re.match(r"^v?(\d+)\.(\d+)\.(\d+)", ver_part)
    if match:
        return tuple(int(x) for x in match.groups())
    return (0, 0, 0)


def _find_changelog_pages(versions):
    """Find and return the Changelog pages list in the Project tab, or None."""
    for ver_obj in versions:
        for tab in ver_obj.get("tabs", []):
            if tab.get("tab") != "Project":
                continue
            for page in tab.get("pages", []):
                if isinstance(page, dict) and page.get("group") == "Changelog":
                    return page.get("pages", [])
    return None


def _insert_into_version_group(changelog_pages, target_group, target_page):
    """Insert target_page into existing target_group if present."""
    for group_obj in changelog_pages:
        if isinstance(group_obj, dict) and group_obj.get("group") == target_group:
            group_pages = group_obj.get("pages", [])
            if target_page not in group_pages:
                group_pages.append(target_page)
                group_pages.sort(key=semver_key, reverse=True)
                return True
            return False
    return None


def _insert_into_older_groups(older_pages, target_group, target_page):
    """Search for target_group inside Older group and insert target_page."""
    for older_group in older_pages:
        if isinstance(older_group, dict) and older_group.get("group") == target_group:
            pages = older_group.get("pages", [])
            if target_page not in pages:
                pages.append(target_page)
                pages.sort(key=semver_key, reverse=True)
                return True
            return False
    return None


def _promote_new_active_group(changelog_pages, older_pages, target_group, target_page):
    """Demote existing active minor group to Older and insert new target_group."""
    for idx, item in enumerate(changelog_pages):
        if isinstance(item, dict) and item.get("group", "").startswith("v"):
            prev_group = changelog_pages.pop(idx)
            prev_group["expanded"] = False
            older_pages.insert(0, prev_group)
            new_group = {
                "group": target_group,
                "pages": [target_page],
                "expanded": False,
            }
            changelog_pages.insert(idx, new_group)
            return True
    return False


def _insert_into_tabs(versions, target_page):
    """Insert target_page into the Project tab's Changelog section in docs.json."""
    changelog_pages = _find_changelog_pages(versions)
    if changelog_pages is None:
        return False

    target_tuple = semver_key(target_page)
    target_group = f"v{target_tuple[0]}.{target_tuple[1]}"

    res = _insert_into_version_group(changelog_pages, target_group, target_page)
    if res is not None:
        return res

    for group_obj in changelog_pages:
        if isinstance(group_obj, dict) and group_obj.get("group") == "Older":
            older_pages = group_obj.setdefault("pages", [])
            older_res = _insert_into_older_groups(
                older_pages, target_group, target_page
            )
            if older_res is not None:
                return older_res
            if _promote_new_active_group(
                changelog_pages, older_pages, target_group, target_page
            ):
                return True

    new_group = {
        "group": target_group,
        "pages": [target_page],
        "expanded": False,
    }
    changelog_pages.append(new_group)
    return True


def _insert_into_legacy_anchors(versions, target_page):
    """Legacy accommodation for 0.25.x (remove after 0.25.x is EOL).

    Pre-reorg docs.json on 0.25.x uses navigation.versions[].anchors[]
    """
    for ver_obj in versions:
        for anchor in ver_obj.get("anchors", []):
            if anchor.get("anchor") != "Changelog":
                continue
            for group in anchor.get("groups", []):
                if group.get("group") == "Changelog":
                    pages = group.get("pages", [])
                    if target_page not in pages:
                        pages.append(target_page)
                        pages.sort(key=semver_key, reverse=True)
                        return True
    return False


def insert_changelog_into_pages(docs_data, target_page):
    """Insert target_page into the appropriate Changelog group in docs.json and sort descending."""
    versions = docs_data.get("navigation", {}).get("versions", [])
    if _insert_into_tabs(versions, target_page):
        return True
    return _insert_into_legacy_anchors(versions, target_page)


def update_navigation_version(docs_data, new_version):
    """Update top-level active version in navigation.versions[0]."""
    versions = docs_data.get("navigation", {}).get("versions", [])
    if versions and isinstance(versions[0], dict):
        versions[0]["version"] = f"v{new_version}"


def update_docs_json(docs_json_path, new_version, is_latest=True, repo_root=None):
    """Insert changelog page and optionally update active version in docs/docs.json."""
    try:
        with open(docs_json_path, "r", encoding="utf-8") as f:
            docs_data = json.load(f)

        if repo_root is not None:
            _, _, page_prefix = get_changelog_dirs(repo_root)
        else:
            root = docs_json_path.parent.parent
            _, _, page_prefix = get_changelog_dirs(root)

        target_page = f"{page_prefix}/{new_version}"
        updated_page = insert_changelog_into_pages(docs_data, target_page)
        if is_latest:
            update_navigation_version(docs_data, new_version)

        with open(docs_json_path, "w", encoding="utf-8") as f:
            json.dump(docs_data, f, indent=2)
            f.write("\n")

        if updated_page:
            if is_latest:
                print(
                    f"✅ Added '{target_page}' and set version to "
                    f"'v{new_version}' in {docs_json_path}"
                )
            else:
                print(f"✅ Added '{target_page}' to {docs_json_path}")
        elif is_latest:
            print(f"ℹ️ Set version to 'v{new_version}' in {docs_json_path}")
        return True
    except (json.JSONDecodeError, KeyError, OSError, TypeError) as exc:
        print(
            f"⚠️ Warning: Could not update docs.json automatically: {exc}",
            file=sys.stderr,
        )
        return False


def update_docs_version_examples(repo_root, clean_ver):
    """Update current installation and upgrade examples in docs."""
    update_installation_version(repo_root, clean_ver)
    update_kubernetes_version(repo_root, clean_ver)
    update_digitalocean_version(repo_root, clean_ver)
    update_upgrading_version(repo_root, clean_ver)


def update_upgrading_version(repo_root, clean_ver):
    """Update literal versions in upgrade prose and executable examples."""
    upgrading_file = repo_root / "docs/operate/deploy/upgrading.mdx"
    if not upgrading_file.exists():
        return

    semver = r"\d+\.\d+\.\d+(?:-rc\.\d+)?"
    patterns = [
        rf"(The latest version of `pg_search` is `){semver}(?=`)",
        rf"(docker pull paradedb/paradedb:){semver}",
        rf"(ALTER EXTENSION pg_search UPDATE TO '){semver}(?=';)",
    ]
    content = upgrading_file.read_text(encoding="utf-8")
    for pattern in patterns:
        content = re.sub(pattern, lambda match: match[1] + clean_ver, content)
    upgrading_file.write_text(content, encoding="utf-8")


def update_installation_version(repo_root, clean_ver):
    """Keep release tags and package versions aligned in installation URLs."""
    install_file = repo_root / "docs/operate/deploy/self-hosted/extension.mdx"
    if not install_file.exists():
        return

    def replace_version(match):
        return match.group(0).replace(match.group(1), clean_ver)

    content = install_file.read_text(encoding="utf-8")
    content = re.sub(
        r"https://github\.com/paradedb/paradedb/releases/download/v"
        r'(\d+\.\d+\.\d+(?:-rc\.\d+)?)/[^\s"<>]+',
        replace_version,
        content,
    )
    install_file.write_text(content, encoding="utf-8")


def update_kubernetes_version(repo_root, clean_ver):
    """Update ParadeDB extension image examples without changing pgvector."""
    kubernetes_file = repo_root / "docs/operate/deploy/self-hosted/kubernetes.mdx"
    if not kubernetes_file.exists():
        return

    semver = r"\d+\.\d+\.\d+(?:-rc\.\d+)?"
    patterns = [
        rf"(paradedb/paradedb(?:-enterprise)?-extension:){semver}",
        rf'(- name: pg_search\s+version: "){semver}',
    ]
    content = kubernetes_file.read_text(encoding="utf-8")
    for pattern in patterns:
        content = re.sub(pattern, lambda match: match[1] + clean_ver, content)
    kubernetes_file.write_text(content, encoding="utf-8")


def update_digitalocean_version(repo_root, clean_ver):
    """Keep the DigitalOcean installer tag aligned with the latest release."""
    install_file = repo_root / "docs/operate/deploy/cloud-platforms/digitalocean.mdx"
    if not install_file.exists():
        return

    content = install_file.read_text(encoding="utf-8")
    content = re.sub(
        r"(https://paradedb\.com/install\.sh\?tag=)"
        r"\d+\.\d+\.\d+(?:-rc\.\d+)?(?=-pg\d+)",
        lambda match: match[1] + clean_ver,
        content,
    )
    install_file.write_text(content, encoding="utf-8")


def update_changelog_indexing(repo_root, version, is_latest):
    """Keep only the latest release notes indexable, including on main sync."""
    changelog_dir, _, _ = get_changelog_dirs(repo_root)
    target = changelog_dir / f"{version}.mdx"
    if not target.is_file():
        raise FileNotFoundError(f"Missing release notes: {target}")

    pages = changelog_dir.glob("*.mdx") if is_latest else [target]
    for page in pages:
        if not re.fullmatch(r"\d+\.\d+\.\d+", page.stem):
            continue
        content = page.read_text(encoding="utf-8")
        parts = content.split("---", 2)
        if len(parts) != 3 or parts[0]:
            raise ValueError(f"Missing changelog frontmatter: {page}")
        frontmatter = re.sub(r"^noindex:.*\n?", "", parts[1], flags=re.MULTILINE)
        if not (is_latest and page == target):
            frontmatter = frontmatter.rstrip("\n") + "\nnoindex: true\n"
        updated = "---" + frontmatter + "---" + parts[2]
        if updated != content:
            page.write_text(updated, encoding="utf-8")


def assemble_changelog_files(
    repo_root, clean_ver, preserve_fragments=False, is_latest=True
):
    """Assemble changelog content, write output file, and clean fragments."""
    changelog_dir, unreleased_dir, _ = get_changelog_dirs(repo_root)
    headers_map = load_headers_map(repo_root / ".changelog_headers.json")
    docs_json = repo_root / "docs" / "docs.json"
    output_path = changelog_dir / f"{clean_ver}.mdx"

    files, grouped, extras = collect_changelog_fragments(unreleased_dir, headers_map)
    print(f"Assembling changelog for v{clean_ver} from {len(files)} fragment(s)...")

    content = render_changelog(clean_ver, headers_map, grouped, extras)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    with open(output_path, "w", encoding="utf-8") as f:
        f.write(content)
    print(f"✅ Generated changelog: {output_path}")
    update_changelog_indexing(repo_root, clean_ver, is_latest)

    if docs_json.exists():
        update_docs_json(docs_json, clean_ver, is_latest, repo_root=repo_root)

    if not preserve_fragments:
        if is_latest:
            update_docs_version_examples(repo_root, clean_ver)
        for fpath in files:
            print(f"Removing consumed fragment: {fpath.name}")
            fpath.unlink()
    else:
        print(f"Preserved unreleased changelog fragment(s) in {unreleased_dir}.")


# ==============================================================================
# Version Mutation and Calculation
# ==============================================================================


def set_cargo_version(repo_root, version, if_newer=False):
    """Update the workspace package version and sync Cargo.lock."""
    cargo_toml = repo_root / "Cargo.toml"
    if not cargo_toml.exists():
        print(f"❌ Error: {cargo_toml} not found", file=sys.stderr)
        sys.exit(1)

    with open(cargo_toml, "r", encoding="utf-8") as f:
        content = f.read()

    if if_newer:
        match = re.search(r'(?m)^version = "([^"]+)"', content)
        if not match:
            print(
                f"❌ Error: Could not find version in {cargo_toml}",
                file=sys.stderr,
            )
            sys.exit(1)
        current_version = match.group(1)
        current_order = parse_version_order(current_version)
        target_order = parse_version_order(version)
        if current_order is None or target_order is None:
            print(
                f"❌ Error: Cannot compare versions '{current_version}' and '{version}'",
                file=sys.stderr,
            )
            sys.exit(1)
        if target_order <= current_order:
            print(
                f"ℹ️ Keeping {cargo_toml} at '{current_version}' "
                f"(not older than '{version}')."
            )
            return False

    new_content = re.sub(
        r'(?m)^version = "[^"]+"',
        f'version = "{version}"',
        content,
        count=1,
    )
    with open(cargo_toml, "w", encoding="utf-8") as f:
        f.write(new_content)
    print(f"✅ Updated {cargo_toml} version to '{version}'")

    print("Syncing Cargo.lock via cargo update --workspace...")
    subprocess.run(["cargo", "update", "--workspace"], cwd=repo_root, check=True)

    return True


def check_is_latest(version, is_beta=False):
    """Determine whether a version should be marked as latest release."""
    if is_beta:
        return False
    target = parse_semver(clean_version(version))
    tags = [parse_semver(t) for t in get_git_tags()]
    if not tags:
        return True
    return target >= max(tags)


def get_rendered_changelog_body(repo_root, clean_ver):
    """Retrieve rendered changelog body from existing MDX file or assemble in-memory."""
    changelog_dir, unreleased_dir, _ = get_changelog_dirs(repo_root)
    changelog_file = changelog_dir / f"{clean_ver}.mdx"
    if changelog_file.exists():
        with open(changelog_file, "r", encoding="utf-8") as f:
            *_, body = parse_frontmatter(f.read())
        return body

    headers_map = load_headers_map(repo_root / ".changelog_headers.json")
    _, grouped, extras = collect_changelog_fragments(unreleased_dir, headers_map)
    rendered = render_changelog(clean_ver, headers_map, grouped, extras)
    *_, body = parse_frontmatter(rendered)
    return body


def generate_approval_body(
    repo_root,
    target_version,
    branch,
    prev_version=None,
):
    """Generate Markdown description for manual release approval issue."""
    clean_ver = clean_version(target_version)
    sql_dir = repo_root / "pg_search" / "sql"
    prev_ver = resolve_prev_version(repo_root, sql_dir, clean_ver, prev_version)
    is_latest = check_is_latest(target_version, is_beta=False)

    major, minor, patch = parse_semver(clean_ver)
    release_type = "Minor release" if patch == 0 else "Patch release"
    if branch == "main":
        branch_action = f"Create stable branch `{major}.{minor}.x`"
    elif is_latest:
        branch_action = "Sync release artifacts and version bump to `main`"
    else:
        branch_action = "Sync release artifacts and bridge migration to `main`"

    changelog_dir, _, _ = get_changelog_dirs(repo_root)
    rel_changelog_path = (changelog_dir / f"{clean_ver}.mdx").relative_to(repo_root)

    changelog_body = get_rendered_changelog_body(repo_root, clean_ver)
    template = dedent("""\
        Please review and approve the release of **ParadeDB `v{clean_ver}`**.

        ### 📋 Release Details

        | Property | Value |
        | --- | --- |
        | **Target Version** | `{clean_ver}` (`v{clean_ver}`) |
        | **Release Type** | {release_type} |
        | **Release Branch** | `{branch}` |
        | **Previous Version** | `{prev_ver}` |
        | **Is Latest Release** | {is_latest} |
        | **SQL Upgrade Script** | `pg_search/sql/pg_search--{prev_ver}--{clean_ver}.sql` |
        | **Changelog Document** | `{changelog_path}` |
        | **Post-Release Action** | {branch_action} |

        ---

        ### 📝 Rendered Changelog

        {changelog_body}

        ---

        ### 📣 Approval Instructions

        - To **approve** this release, comment `approved` on this issue.
        - To **deny** this release, comment `denied` on this issue.
        """)

    return template.format(
        clean_ver=clean_ver,
        release_type=release_type,
        branch=branch,
        prev_ver=prev_ver,
        is_latest="true" if is_latest else "false",
        changelog_path=rel_changelog_path,
        branch_action=branch_action,
        changelog_body=changelog_body,
    ).strip()


# ==============================================================================
# CLI Dispatcher
# ==============================================================================


def add_common_args(parser):
    """Add target version and repo root arguments to subparser."""
    parser.add_argument(
        "version", nargs="?", help="Target release version (e.g. 0.26.0)"
    )
    parser.add_argument(
        "--repo-root",
        default=argparse.SUPPRESS,
        help="Root directory of repository",
    )


def handle_sql_command(args, repo_root):
    """Handle sql subcommand."""
    target_version = detect_target_version(repo_root, args.version)
    clean_target = clean_version(target_version)
    sql_dir = repo_root / "pg_search" / "sql"
    prev_version = resolve_prev_version(
        repo_root, sql_dir, clean_target, args.prev_version
    )
    assemble_sql_files(
        repo_root,
        target_version,
        prev_version,
        args.preserve_fragments,
        output_dir=args.output_dir,
        update_control_default=args.update_control,
    )


def handle_sync_sql_from_main_command(args, repo_root):
    """Handle sync-sql-from-main subcommand."""
    target_version = detect_target_version(repo_root, args.version)
    sync_sql_from_main(repo_root, target_version)


def handle_validate_release_command(args, repo_root):
    """Handle validate-release subcommand."""
    target_version = detect_target_version(repo_root, args.version)
    is_beta = args.beta or ("-rc." in target_version)
    validate_release_migrations(
        repo_root,
        target_version,
        is_latest=args.is_latest,
        is_beta=is_beta,
    )


def handle_changelog_command(args, repo_root):
    """Handle changelog subcommand."""
    target_version = detect_target_version(repo_root, args.version)
    clean_ver = clean_version(target_version)

    if args.register_only:
        update_changelog_indexing(repo_root, clean_ver, args.is_latest)
        docs_json = repo_root / "docs" / "docs.json"
        if docs_json.exists():
            update_docs_json(docs_json, clean_ver, args.is_latest, repo_root=repo_root)
        if args.is_latest:
            update_docs_version_examples(repo_root, clean_ver)
        return

    assemble_changelog_files(
        repo_root,
        clean_ver,
        preserve_fragments=args.preserve_fragments,
        is_latest=args.is_latest,
    )


def handle_all_command(args, repo_root):
    """Handle all subcommand to assemble SQL and Changelog."""
    target_version = detect_target_version(repo_root, args.version)
    clean_target = clean_version(target_version)
    is_beta = args.beta or ("-rc." in target_version)

    sql_dir = repo_root / "pg_search" / "sql"
    prev_version = resolve_prev_version(
        repo_root, sql_dir, clean_target, args.prev_version
    )
    preserve = args.preserve_fragments or is_beta
    assemble_sql_files(repo_root, target_version, prev_version, preserve)

    if not is_beta:
        assemble_changelog_files(
            repo_root,
            clean_target,
            preserve_fragments=args.preserve_fragments,
            is_latest=args.is_latest,
        )
    else:
        print("ℹ️ Beta release: skipping changelog assembly and docs registration.")


def handle_set_version_command(args, repo_root):
    """Handle set-version subcommand."""
    target_version = detect_target_version(repo_root, args.version)
    set_cargo_version(
        repo_root,
        target_version,
        if_newer=args.if_newer,
    )


def handle_is_latest_command(args, repo_root):
    """Handle is-latest subcommand."""
    target_version = detect_target_version(repo_root, args.version)
    is_latest = check_is_latest(target_version, is_beta=args.beta)
    print("true" if is_latest else "false")


def handle_approval_body_command(args, repo_root):
    """Handle approval-body subcommand."""
    target_version = detect_target_version(repo_root, args.version)
    body = generate_approval_body(
        repo_root,
        target_version,
        branch=args.branch,
        prev_version=args.prev_version,
    )
    if args.output_file:
        output_path = Path(args.output_file)
        output_path.parent.mkdir(parents=True, exist_ok=True)
        with open(output_path, "w", encoding="utf-8") as f:
            f.write(body)
            f.write("\n")
        print(f"✅ Wrote approval body to {output_path}")
    else:
        print(body)


# ==============================================================================
# Fragment Linting & Validation
# ==============================================================================


def is_release_branch(branch_name):
    """Check if branch name corresponds to a release branch (e.g. 0.25.x)."""
    return bool(re.match(r"^v?\d+\.\d+\.x$", branch_name))


def lint_sql_fragments(repo_root, base_sha=None, *, upstream_ref=None):
    """Run `cargo pgrx migrate check` on SQL scripts and fragments."""
    command = [
        "cargo",
        "pgrx",
        "migrate",
        "check",
        "--package",
        "pg_search",
        "--deny-mixed-objects",
        "--format",
        "github",
    ]
    if base_sha:
        command.extend(["--base", base_sha])
    if upstream_ref:
        command.extend(["--upstream", upstream_ref])
    return int(subprocess.run(command, cwd=repo_root, check=False).returncode != 0)


def lint_release_branch_changelog_fragments(repo_root):
    """Verify unreleased changelog fragments on a release branch match origin/main."""
    _, unreleased_cl_dir, _ = get_changelog_dirs(repo_root)
    if not unreleased_cl_dir.exists():
        return 0

    errors = 0
    for fpath in sorted(unreleased_cl_dir.glob("*.mdx")):
        if fpath.name == ".gitkeep":
            continue
        rel_path = fpath.relative_to(repo_root)

        show_cmd = subprocess.run(
            ["git", "show", f"origin/main:{rel_path}"],
            cwd=repo_root,
            capture_output=True,
            check=False,
        )
        # TODO: Legacy accommodation for 0.25.x (remove after 0.25.x is EOL):
        # On 0.25.x, changelog fragments are in docs/changelog/unreleased/ but on main
        # they are in docs/project/changelog/unreleased/.
        if show_cmd.returncode != 0 and "docs/changelog/unreleased" in str(rel_path):
            alt_rel_path = str(rel_path).replace(
                "docs/changelog/unreleased", "docs/project/changelog/unreleased"
            )
            show_cmd = subprocess.run(
                ["git", "show", f"origin/main:{alt_rel_path}"],
                cwd=repo_root,
                capture_output=True,
                check=False,
            )
        if show_cmd.returncode == 0:
            main_bytes = show_cmd.stdout
            local_bytes = fpath.read_bytes()
            if main_bytes != local_bytes:
                print(
                    f"::error file={rel_path}::Fragment differs from origin/main. Fragments "
                    "sharing a filename between a release branch and main must be identical.",
                    file=sys.stderr,
                )
                print(
                    f"❌ {rel_path}: Content differs from origin/main.\n"
                    "If this fragment only partially applies to the stable branch, the main-only "
                    "portion must be placed in a separate fragment file on main first.",
                    file=sys.stderr,
                )
                errors += 1
        else:
            print(
                f"::error file={rel_path}::Fragment does not exist on origin/main. "
                "Fragments on a release branch must keep the same filename as on main.",
                file=sys.stderr,
            )
            print(
                f"❌ {rel_path}: Does not exist on origin/main.\n"
                "Do not rename fragment files when backporting to a release branch.",
                file=sys.stderr,
            )
            errors += 1
    return errors


def lint_changelog_fragments(repo_root):
    """Validate that unreleased changelog fragments are properly formatted.

    Ensures that:
    - Every fragment has a valid 'header:' declared in .changelog_headers.json.
    - Every fragment is either formatted as a single bullet point, or defines a
      'title:' in frontmatter (or starts with '### ').
    """
    headers_map = load_headers_map(repo_root / ".changelog_headers.json")
    _, unreleased_cl_dir, _ = get_changelog_dirs(repo_root)

    if not unreleased_cl_dir.exists():
        return 0

    files = [
        f
        for f in unreleased_cl_dir.glob("*.mdx")
        if f.is_file() and f.name != ".gitkeep"
    ]
    files.sort(key=lambda f: (parse_pr_number(f.name), f.name))

    errors = 0
    for fpath in files:
        rel_path = fpath.relative_to(repo_root)
        try:
            content = fpath.read_text(encoding="utf-8")
        except OSError as e:
            print(f"❌ {rel_path}: Failed to read file: {e}", file=sys.stderr)
            errors += 1
            continue

        header, title, body = parse_frontmatter(content)

        if not header:
            print(
                f"::error file={rel_path}::Missing 'header:' frontmatter.",
                file=sys.stderr,
            )
            print(f"❌ {rel_path}: Missing 'header:' frontmatter.", file=sys.stderr)
            errors += 1
        elif header not in headers_map:
            valid_headers = ", ".join(repr(h) for h in headers_map)
            print(
                f"::error file={rel_path}::"
                f"Invalid header '{header}'. Must be one of: {valid_headers}.",
                file=sys.stderr,
            )
            print(
                f"❌ {rel_path}: Invalid header '{header}'."
                f" Must be one of: {valid_headers}.",
                file=sys.stderr,
            )
            errors += 1

        has_title = bool(title or body.startswith("### "))
        if not has_title:
            paragraphs = [p for p in re.split(r"\n\s*\n", body.strip()) if p.strip()]
            bullet_markers = [
                line for line in body.splitlines() if re.match(r"^\s*[-*]\s+", line)
            ]
            has_code_block = "```" in body

            is_single_bullet = (
                len(paragraphs) <= 1 and len(bullet_markers) <= 1 and not has_code_block
            )

            if not is_single_bullet:
                print(
                    f"::error file={rel_path}::"
                    "Fragment must either be formatted as a single bullet point, "
                    "or specify 'title: ...' in its frontmatter to render as a subsection.",
                    file=sys.stderr,
                )
                print(
                    f"❌ {rel_path}: Fragment must either be formatted as a single bullet point,\n"
                    "  or specify 'title: <Feature Title>' in frontmatter to render as a"
                    " subsection.",
                    file=sys.stderr,
                )
                errors += 1

    return errors


def handle_lint_fragments_command(args, repo_root):
    """Handle lint-fragments subcommand."""
    changelog_only = getattr(args, "changelog_only", False)
    sql_only = getattr(args, "sql_only", False)

    print(f"Linting fragments with base_ref='{args.base_ref}' at {repo_root}")

    on_release_branch = is_release_branch(args.base_ref)
    if on_release_branch:
        subprocess.run(
            ["git", "fetch", "origin", "main"],
            cwd=repo_root,
            capture_output=True,
            check=False,
        )

    errors = 0
    if not changelog_only:
        upstream_ref = "origin/main" if on_release_branch else None
        errors += lint_sql_fragments(
            repo_root, args.base_sha, upstream_ref=upstream_ref
        )

    if not sql_only:
        errors += lint_changelog_fragments(repo_root)
        if on_release_branch:
            errors += lint_release_branch_changelog_fragments(repo_root)

    if errors > 0:
        print(f"\n❌ Fragment lint failed with {errors} error(s).", file=sys.stderr)
        sys.exit(1)

    print("✅ All fragment lint checks passed.")


def _add_migration_subparsers(subparsers):
    """Register SQL migration assembly, sync, and release validation subcommands."""
    latest_sql_parser = subparsers.add_parser(
        "latest-sql-version", help="Print the newest SQL migration target"
    )
    latest_sql_parser.add_argument(
        "--released", action="store_true", help="Only consider tagged releases"
    )

    upgrade_starts_parser = subparsers.add_parser(
        "upgrade-starting-versions",
        help=(
            "Print upgrade test starting versions "
            "(baseline, diverged minor tips, latest)"
        ),
    )
    upgrade_starts_parser.add_argument(
        "--since",
        required=True,
        help="Pinned legacy baseline version (e.g. v0.26.0)",
    )

    sql_parser = subparsers.add_parser("sql", help="Assemble SQL migration scripts")
    add_common_args(sql_parser)
    sql_parser.add_argument(
        "--prev-version", default=None, help="Previous version (e.g. 0.25.4)"
    )
    sql_parser.add_argument(
        "--output-dir",
        default=None,
        help="Optional directory to write the assembled SQL script to (defaults to pg_search/sql)",
    )
    sql_parser.add_argument(
        "--update-control",
        action="store_true",
        help="Update default_version in pg_search.control in output-dir to target version",
    )
    sql_parser.add_argument(
        "--preserve-fragments",
        action="store_true",
        help="Preserve unreleased fragment files instead of deleting them",
    )

    sync_sql_parser = subparsers.add_parser(
        "sync-sql-from-main",
        help="Import missing released SQL scripts older than target version from origin/main",
    )
    add_common_args(sync_sql_parser)

    validate_parser = subparsers.add_parser(
        "validate-release",
        help="Validate upgrade graph reachability and non-latest bridgeability",
    )
    add_common_args(validate_parser)
    validate_parser.add_argument(
        "--is-latest",
        dest="is_latest",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Whether this version is the latest release",
    )
    validate_parser.add_argument(
        "--beta",
        action="store_true",
        help="Whether this is a beta release",
    )


def build_parser():
    """Build CLI argument parser."""
    parser = argparse.ArgumentParser(
        description="Unified ParadeDB release artifact assembler."
    )
    parser.add_argument(
        "--repo-root", default=None, help="Root directory of repository"
    )
    subparsers = parser.add_subparsers(
        dest="command", required=True, help="Subcommand to execute"
    )
    _add_migration_subparsers(subparsers)

    cl_parser = subparsers.add_parser(
        "changelog", help="Assemble changelog page and update docs"
    )
    add_common_args(cl_parser)
    cl_parser.add_argument(
        "--preserve-fragments",
        action="store_true",
        help="Preserve unreleased fragment files instead of deleting them",
    )
    cl_parser.add_argument(
        "--register-only",
        action="store_true",
        help="Only update docs navigation, release indexing, and installation examples",
    )
    cl_parser.add_argument(
        "--is-latest",
        dest="is_latest",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Whether this version is the latest release",
    )

    all_parser = subparsers.add_parser(
        "all", help="Assemble all release artifacts (SQL + Changelog + Docs)"
    )
    add_common_args(all_parser)
    all_parser.add_argument(
        "--prev-version", default=None, help="Previous version (e.g. 0.25.4)"
    )
    all_parser.add_argument(
        "--preserve-fragments",
        action="store_true",
        help="Preserve unreleased fragment files instead of deleting them",
    )
    all_parser.add_argument(
        "--is-latest",
        dest="is_latest",
        action=argparse.BooleanOptionalAction,
        default=True,
        help="Whether this version is the latest release",
    )
    all_parser.add_argument(
        "--beta",
        action="store_true",
        help="Whether this is a beta release",
    )

    set_ver_parser = subparsers.add_parser(
        "set-version",
        help="Update version in Cargo.toml and Cargo.lock",
    )
    add_common_args(set_ver_parser)
    set_ver_parser.add_argument(
        "--if-newer",
        action="store_true",
        help="Only update version if target is newer than Cargo.toml's current version",
    )

    is_latest_parser = subparsers.add_parser(
        "is-latest",
        help="Determine if version is latest release",
    )
    add_common_args(is_latest_parser)
    is_latest_parser.add_argument(
        "--beta",
        action="store_true",
        help="Whether this is a beta release",
    )

    approval_parser = subparsers.add_parser(
        "approval-body",
        help="Generate Markdown body for manual release approval issue",
    )
    add_common_args(approval_parser)
    approval_parser.add_argument(
        "--branch",
        required=True,
        help="Release branch name (e.g. main or 0.25.x)",
    )
    approval_parser.add_argument(
        "--prev-version",
        default=None,
        help="Previous version (e.g. 0.25.4)",
    )
    approval_parser.add_argument(
        "--output-file",
        default=None,
        help="Optional file path to write Markdown output to",
    )

    lint_parser = subparsers.add_parser(
        "lint-fragments", help="Lint unreleased migration and changelog fragments"
    )
    lint_parser.add_argument(
        "--base-ref",
        default="main",
        help="Target base branch of the PR (e.g. 'main' or '0.25.x')",
    )
    lint_parser.add_argument(
        "--base-sha",
        default=None,
        help="Base commit SHA of the PR",
    )
    lint_parser.add_argument(
        "--changelog-only",
        action="store_true",
        help="Only lint unreleased changelog fragments",
    )
    lint_parser.add_argument(
        "--sql-only",
        action="store_true",
        help="Only lint unreleased SQL migration fragments",
    )

    return parser


def main():
    """Main CLI entry point."""
    parser = build_parser()
    args = parser.parse_args()
    default_root = Path(__file__).resolve().parent.parent.parent
    repo_root = Path(args.repo_root or default_root)

    commands = {
        "latest-sql-version": handle_latest_sql_version_command,
        "upgrade-starting-versions": handle_upgrade_starting_versions_command,
        "sql": handle_sql_command,
        "sync-sql-from-main": handle_sync_sql_from_main_command,
        "validate-release": handle_validate_release_command,
        "changelog": handle_changelog_command,
        "all": handle_all_command,
        "set-version": handle_set_version_command,
        "is-latest": handle_is_latest_command,
        "approval-body": handle_approval_body_command,
        "lint-fragments": handle_lint_fragments_command,
    }
    handler = commands.get(args.command)
    if handler:
        handler(args, repo_root)


if __name__ == "__main__":
    main()
