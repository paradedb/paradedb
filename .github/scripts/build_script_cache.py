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
before the first build. For a build script with equal digests, it gives the current
time to the cached output and to each cached file that is not older, so Cargo treats
them as up to date. It removes the output of a build script with a changed input, so
Cargo runs that script again.

Usage: build_script_cache.py record|restore [TARGET_DIR], in the workspace root
"""

import hashlib
import json
import os
import re
import stat
import sys
import time
from pathlib import Path

import tomllib

RECORD_FILE = "build-script-inputs.json"
MAX_PATHS_PRINTED = 5
# Each build unit has a directory in a directory with one of these names.
UNIT_PARENTS = ("build", ".fingerprint")
# The outputs from one job are closer in time than this. Two nightly runs are not.
SAME_JOB_SECONDS = 6 * 3600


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
        self.output = None
        if watched:
            # This path is relative to the target directory, or to a nested one.
            roots = (r for r in fingerprint.parents if r.is_relative_to(target))
            outputs = (root / watched[0]["output"] for root in roots)
            self.output = next((o for o in outputs if o.is_file()), None)

    def digests(self, cache):
        """Return the digest of each watched path."""
        return {path: digest(path, cache) for path in self.paths}

    def newer_path(self):
        """Return a watched path that Cargo sees as newer than the output, or None."""
        built = os.stat(self.output).st_mtime
        return next((p for p in self.paths if newest_mtime(p) > built), None)

    def changed_paths(self, cache):
        """Return the watched paths that differ from the record, or None without one."""
        try:
            # A record that is older than the output is from another run of the script.
            if mtime(self.record) < mtime(self.output):
                return None
            recorded = json.loads(self.record.read_text())
        except (OSError, ValueError):
            return None
        current = self.digests(cache)
        paths = current.keys() | recorded.keys()
        return sorted(p for p in paths if current.get(p) != recorded.get(p))


def build_scripts(target):
    """Yield each cached build script run that watches a path outside its crate."""
    for fingerprint in sorted(target.glob("**/run-build-script-*.json")):
        script = BuildScript(target, fingerprint)
        if script.paths and script.output:
            yield script


def file_digest(path, cache):
    """Digest the content of a file. `cache` avoids a second read of the same file."""
    if path not in cache:
        try:
            mode = os.stat(path).st_mode
            if stat.S_ISREG(mode):
                with open(path, "rb") as file:
                    cache[path] = hashlib.file_digest(file, "sha256").hexdigest()
            else:
                # A read from a FIFO or from a device can block.
                cache[path] = f"mode:{stat.S_IFMT(mode)}"
        except OSError:
            cache[path] = "unreadable"
    return cache[path]


def walk(path):
    """Walk a directory through the links to directories, like Cargo does."""
    seen = {os.path.realpath(path)}
    for root, dirs, files in os.walk(path, followlinks=True):
        links = {}
        for name in sorted(dirs):
            real = os.path.realpath(os.path.join(root, name))
            # One visit of a directory is enough. A link to a parent would never end.
            if real in seen:
                links[name] = real
            seen.add(real)
        dirs[:] = sorted(set(dirs) - set(links))
        yield root, sorted(files), links


def digest(path, cache):
    """Digest a file, or the names and the content of all files in a directory."""
    if not os.path.isdir(path):
        return file_digest(path, cache) if os.path.lexists(path) else "missing"
    result = hashlib.sha256()
    for root, files, links in walk(path):
        result.update(os.fsencode(root) + b"\0")
        for name, real in links.items():
            result.update(os.fsencode(f"{name}\0{real}\0"))
        for name in files:
            content = file_digest(os.path.join(root, name), cache)
            result.update(os.fsencode(f"{name}\0{content}\0"))
    return "dir:" + result.hexdigest()


def mtime(path):
    """Return the modification time of a path, or of its link target if it is newer."""
    times = [os.lstat(path).st_mtime]
    try:
        times.append(os.stat(path).st_mtime)
    except OSError:
        pass
    return max(times)


def newest_mtime(path):
    """Return the newest modification time of a path and of all entries below it."""
    times = [0.0]
    try:
        times.append(mtime(path))
        for root, files, links in walk(path):
            entries = (os.path.join(root, name) for name in [*files, *links])
            times.append(mtime(root))
            times.extend(mtime(entry) for entry in entries)
    except OSError:
        pass
    return max(times)


def local_units():
    """Return a pattern for the unit directory names of the crates in local paths."""
    with open("Cargo.lock", "rb") as file:
        packages = tomllib.load(file)["package"]
    local = [package["name"] for package in packages if "source" not in package]
    names = "|".join(re.escape(name) for name in local)
    return re.compile(f"({names})(-[0-9a-f]{{16}})?")


def set_current_time(target, oldest, skipped):
    """Give the current time to each cached file that is not older than `oldest`."""
    local = local_units()
    now = time.time()
    for root, dirs, files in os.walk(target):
        if os.path.basename(root) in UNIT_PARENTS:
            # Cargo compares a local crate with its sources. Its file times stay.
            dirs[:] = [name for name in dirs if not local.fullmatch(name)]
        for name in files:
            path = os.path.join(root, name)
            # Only a file that is not older can depend on a reused output.
            if path not in skipped and os.lstat(path).st_mtime >= oldest:
                os.utime(path, (now, now), follow_symlinks=False)


def record(target):
    """Store the digests of the watched paths of each up-to-date build script."""
    # Without the old records, an early stop cannot leave a record from an earlier job.
    for old in target.glob(f"**/{RECORD_FILE}"):
        old.unlink()
    cache = {}
    for script in build_scripts(target):
        newer = script.newer_path()
        if newer is None:
            script.record.write_text(json.dumps(script.digests(cache), indent=0))
            print(f"{script.name}: recorded {len(script.paths)} watched paths.")
        else:
            # An output that is older than a watched path was built from other inputs.
            print(f"{script.name}: not recorded. {newer} is newer than the output.")


def restore(target):
    """Make Cargo accept each cached build script output that has unchanged inputs."""
    cache = {}
    reused = {}
    skipped = set()
    for script in build_scripts(target):
        changed = script.changed_paths(cache)
        if changed is None:
            # A stale record would get the current time below and then look valid.
            script.record.unlink(missing_ok=True)
            skipped.add(str(script.output))
            print(f"{script.name}: no record of the inputs.")
        elif changed:
            script.output.unlink()
            print(f"{script.name}: changed inputs. Cargo runs the script again.")
            for path in changed[:MAX_PATHS_PRINTED]:
                print(f"    {path}")
        else:
            reused[str(script.output)] = os.stat(script.output).st_mtime
            print(f"{script.name}: {len(script.paths)} watched paths are unchanged.")
    if reused:
        newest = max(reused.values())
        # Files that were built between two jobs can be stale, so their times stay.
        old = {o for o, built in reused.items() if newest - built > SAME_JOB_SECONDS}
        oldest = min(built for output, built in reused.items() if output not in old)
        for output in sorted(old):
            print(f"{output}: not reused. The output is from an older job.")
        set_current_time(target, oldest, skipped | old)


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
