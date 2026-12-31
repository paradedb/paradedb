#!/usr/bin/env python3
"""CI reinstalls the PostgreSQL headers in each job.
Cargo sees newer timestamps even when the headers haven't changed.
"""

import argparse
import hashlib
import os
import stat
from pathlib import Path

WATCH_DIRECTIVES = ("cargo:rerun-if-changed", "cargo::rerun-if-changed")


def watched_paths(output):
    """The relative paths refer to files in the pinned `pgrx-pg-sys` crate."""
    paths = set()
    for line in output.read_text().splitlines():
        key, _, path = line.partition("=")
        if key in WATCH_DIRECTIVES and os.path.isabs(path):
            paths.add(path)
    return paths


def input_digest(paths, file_digests):
    """The install and test builds can watch the same files."""
    digest = hashlib.sha256()
    pending = sorted(paths)
    for path in pending:
        digest.update(os.fsencode(os.path.realpath(path)) + b"\0")

    newest = 0
    seen = set()
    while pending:
        path = pending.pop()
        if path in seen:
            continue
        seen.add(path)
        info = os.lstat(path)
        newest = max(newest, info.st_mtime_ns)
        digest.update(os.fsencode(path) + b"\0")
        if stat.S_ISREG(info.st_mode):
            if path not in file_digests:
                with open(path, "rb") as file:
                    file_digests[path] = hashlib.file_digest(file, "sha256").digest()
            digest.update(b"file\0" + file_digests[path])
        elif stat.S_ISDIR(info.st_mode):
            digest.update(b"dir\0")
            for name in sorted(os.listdir(path)):
                pending.append(os.path.join(path, name))
        elif stat.S_ISLNK(info.st_mode):
            # Two copies of `pg_config` can have the same bytes and different headers.
            target = os.path.realpath(path)
            digest.update(b"link\0" + os.fsencode(target) + b"\0")
            if os.path.exists(target):
                pending.append(target)
        else:
            raise ValueError(f"Unsupported input {path}")
    return digest.hexdigest(), newest


def record(output, manifest, file_digests):
    """A newer header may differ from the one used to generate the bindings."""
    manifest.unlink(missing_ok=True)
    paths = watched_paths(output)
    if not paths:
        return
    digest, newest = input_digest(paths, file_digests)
    if newest > output.stat().st_mtime_ns:
        print(f"Skipping {output} because an input is newer.")
        return
    manifest.write_text(digest)
    print(f"Recorded the input digest for {output}.")


def restore(output, manifest, file_digests):
    """Cargo compares crate timestamps to detect stale dependencies."""
    if (
        not manifest.is_file()
        or manifest.stat().st_mtime_ns < output.stat().st_mtime_ns
    ):
        print(f"No current input digest for {output}.")
        return
    paths = watched_paths(output)
    digest, _ = input_digest(paths, file_digests)
    if digest == manifest.read_text():
        os.utime(output, follow_symlinks=False)
        print(f"Inputs match for {output}.")
    else:
        # Package managers can preserve the timestamps of changed headers.
        output.unlink()
        print(f"Inputs changed for {output}. Cargo will regenerate the bindings.")


def main():
    """Cargo can use separate target directories for coverage builds."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["record", "restore"])
    parser.add_argument("target", nargs="?", type=Path, default=Path("target"))
    args = parser.parse_args()
    file_digests = {}
    action = record if args.action == "record" else restore
    for output in args.target.glob("**/build/pgrx-pg-sys/*/run/stdout"):
        try:
            action(output, output.with_name("inputs.sha256"), file_digests)
        except (OSError, ValueError) as error:
            print(f"Skipping {output} because {error}.")


if __name__ == "__main__":
    main()
