#!/usr/bin/env python3
"""
Let Cargo reuse a cached build script output when the inputs of the script did not
change.

A build script tells Cargo which paths to watch. Cargo runs the script again when one
of them is newer than the cached output. Each CI job installs the PostgreSQL headers
and writes `~/.pgrx/config.toml`, so these paths are always newer than a restored
cache. `pgrx-pg-sys` then generates its bindings again in each job, and each crate
that depends on `pgrx` compiles again.

`record` runs in the job that saves the cache. It stores a digest of each watched path
next to the Cargo fingerprint of the build script. `restore` runs in the other jobs,
before the first build. It gives all cached files one new modification time, so Cargo
treats them as up to date. The output of a build script with a changed input, or with
no record, stays at its old modification time, so Cargo runs that script again.

Usage: build_script_cache.py record|restore [TARGET_DIR]
"""

import hashlib
import json
import os
import sys
import time
from pathlib import Path

RECORD_FILE = "build-script-inputs.json"
MAX_PATHS_PRINTED = 5


class BuildScript:
    """One build script run in the target directory, with the paths that it watches."""

    def __init__(self, target, fingerprint):
        self.record = fingerprint.with_name(RECORD_FILE)
        self.name = str(fingerprint.parent.relative_to(target))
        local = json.loads(fingerprint.read_text())["local"]
        watched = [e["RerunIfChanged"] for e in local if "RerunIfChanged" in e]
        # A relative path is in the source of the crate, and `Cargo.lock` pins it.
        paths = {p for w in watched for p in w["paths"] if os.path.isabs(p)}
        self.paths = sorted(paths)
        self.output = target / watched[0]["output"] if watched else None

    def digests(self, cache):
        """Return the digest of each watched path."""
        return {path: digest(path, cache) for path in self.paths}

    def is_fresh(self):
        """Apply the check of Cargo: no watched path is newer than the output."""
        try:
            built = os.stat(self.output).st_mtime
        except OSError:
            return False
        return all(newest_mtime(path) <= built for path in self.paths)

    def changed_paths(self, cache):
        """Return the watched paths that differ from the record, or None without one."""
        try:
            recorded = json.loads(self.record.read_text())
        except (OSError, ValueError):
            return None
        current = self.digests(cache)
        paths = current.keys() | recorded.keys()
        return sorted(p for p in paths if current.get(p) != recorded.get(p))


def build_scripts(target):
    """Yield each build script that watches a path outside its crate."""
    for fingerprint in sorted(target.glob("**/run-build-script-*.json")):
        script = BuildScript(target, fingerprint)
        if script.paths and script.output.is_file():
            yield script


def file_digest(path, cache):
    """Digest the content of a file. `cache` avoids a second read of the same file."""
    if path not in cache:
        try:
            with open(path, "rb") as file:
                cache[path] = hashlib.file_digest(file, "sha256").hexdigest()
        except OSError:
            cache[path] = "unreadable"
    return cache[path]


def digest(path, cache):
    """Digest a file, or the paths and the content of all files in a directory."""
    if os.path.isdir(path):
        result = hashlib.sha256()
        for root, dirs, files in os.walk(path):
            dirs.sort()
            result.update(f"{root}\0".encode())
            for name in sorted(files):
                content = file_digest(os.path.join(root, name), cache)
                result.update(f"{name}\0{content}\0".encode())
        return "dir:" + result.hexdigest()
    if os.path.lexists(path):
        return file_digest(path, cache)
    return "missing"


def newest_mtime(path):
    """Return the newest modification time of a path and of all entries below it."""
    newest = 0.0
    try:
        newest = os.stat(path).st_mtime
        for root, dirs, files in os.walk(path):
            for name in dirs + files:
                newest = max(newest, os.lstat(os.path.join(root, name)).st_mtime)
    except OSError:
        pass
    return newest


def record(target):
    """Store the digests of the watched paths of each up-to-date build script."""
    cache = {}
    recorded = 0
    for script in build_scripts(target):
        # An output that is older than a watched path was built from other inputs.
        if script.is_fresh():
            script.record.write_text(json.dumps(script.digests(cache), indent=0))
            recorded += 1
        else:
            script.record.unlink(missing_ok=True)
    print(f"Recorded the inputs of {recorded} build scripts.")


def restore(target):
    """Make Cargo accept the cached files, except a build script with changed inputs."""
    cache = {}
    rerun = {}
    for script in build_scripts(target):
        changed = script.changed_paths(cache)
        if changed == []:
            print(f"{script.name}: {len(script.paths)} watched paths are unchanged.")
            continue
        rerun[script.output] = os.stat(script.output)
        reason = "no record of the inputs" if changed is None else "changed inputs"
        print(f"{script.name}: {reason}. Cargo runs the script again.")
        for path in (changed or [])[:MAX_PATHS_PRINTED]:
            print(f"    {path}")
    # With one modification time, no file is older than a watched path or a dependency.
    now = time.time()
    for root, dirs, files in os.walk(target):
        for name in dirs + files:
            os.utime(os.path.join(root, name), (now, now), follow_symlinks=False)
    for output, old in rerun.items():
        os.utime(output, (old.st_atime, old.st_mtime))


def main():
    """Run the `record` or the `restore` command on a target directory."""
    if len(sys.argv) < 2 or sys.argv[1] not in ("record", "restore"):
        sys.exit(__doc__)
    target = Path(sys.argv[2] if len(sys.argv) > 2 else "target")
    if not target.is_dir():
        print(f"No target directory at {target}.")
        return
    if sys.argv[1] == "record":
        record(target)
    else:
        restore(target)


if __name__ == "__main__":
    main()
