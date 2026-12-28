#!/usr/bin/env python3
"""Scratch diagnostics. Usage: exp_report.py LABEL [TARGET_DIR]"""

import json
import os
import sys
import time
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import build_script_cache as bsc


def newest_entry(path):
    best = (os.stat(path).st_mtime, path)
    if os.path.isdir(path):
        for root, dirs, files in os.walk(path):
            for name in dirs + files:
                full = os.path.join(root, name)
                try:
                    best = max(best, (os.lstat(full).st_mtime, full))
                except OSError:
                    pass
    return best


def main():
    label = sys.argv[1]
    target = Path(sys.argv[2] if len(sys.argv) > 2 else "target")
    started = time.time()
    print(
        f"##### exp_report {label} at {started:.0f} target={target} exists={target.is_dir()}"
    )
    if not target.is_dir():
        return
    cache = {}
    snapshot = {}
    for script in bsc.build_scripts(target):
        try:
            built = os.stat(script.output).st_mtime
        except OSError:
            print(f"== {script.name}: no output file")
            continue
        newer = []
        for path in script.paths:
            try:
                mtime, entry = newest_entry(path)
            except OSError:
                newer.append((float("inf"), path, "missing"))
                continue
            if mtime > built:
                newer.append((mtime - built, path, entry))
        current = script.digests(cache)
        snapshot[script.name] = current
        try:
            recorded = json.loads(script.record.read_text())
        except (OSError, ValueError):
            recorded = None
        if recorded is None:
            state = "no record"
        else:
            diff = sorted(
                p
                for p in current.keys() | recorded.keys()
                if current.get(p) != recorded.get(p)
            )
            state = (
                f"record differs in {len(diff)}: {diff[:12]}"
                if diff
                else "record matches"
            )
        dirs = [p for p in script.paths if os.path.isdir(p)]
        missing = [p for p in script.paths if not os.path.lexists(p)]
        print(
            f"== {script.name}: output age {started - built:.0f}s, {len(script.paths)} watched "
            f"({len(dirs)} dirs, {len(missing)} missing), {len(newer)} newer than output, {state}"
        )
        for age, path, entry in sorted(newer, reverse=True)[:25]:
            suffix = "" if entry == path else f"  [newest entry: {entry}]"
            print(f"     +{age:.0f}s {path}{suffix}")
        if label == "pre-install":
            print("   watched dirs:")
            for path in dirs:
                print(f"     {path}")
            print("   missing:", missing[:40])
            outside = [
                p
                for p in script.paths
                if not p.startswith(("/usr/include", "/usr/lib"))
            ]
            print("   watched outside /usr/include and /usr/lib:", outside[:60])
    state_dir = Path("/tmp/bsc")
    state_dir.mkdir(exist_ok=True)
    previous = sorted(state_dir.glob("*.json"))
    if previous:
        old = json.loads(previous[-1].read_text())
        for name, current in snapshot.items():
            before = old.get(name)
            if before is None:
                print(f"-- {name}: new since {previous[-1].stem}")
                continue
            diff = sorted(
                p
                for p in current.keys() | before.keys()
                if current.get(p) != before.get(p)
            )
            print(
                f"-- {name}: {len(diff)} digests changed since {previous[-1].stem}: {diff[:20]}"
            )
    (state_dir / f"{len(previous):02d}-{label}.json").write_text(json.dumps(snapshot))
    print(f"##### exp_report {label} took {time.time() - started:.1f}s")


if __name__ == "__main__":
    main()
