#!/usr/bin/env python3
"""Find the `paradedb.mpp_min_rows` crossover from a benchmark run of the `_force_mpp` and
`_force_serial` query variants.

Reads the runner's stdout (a local `benchmarks benchmark` run, or a CI job log from
`gh run view --log`), pairs each query's forced-MPP and forced-serial variants, and prints the
MPP/serial ratio against the gate's row estimate (`MPP Gate Rows` in the plan), sorted by
the estimate. Use `--size` labels when several sizes are in one log.

    python3 scripts/mpp_min_rows_calibration.py run.log [local-1m.log:1m ...]

A `:size` suffix labels a local log, whose lines carry no CI job name.
"""

import re
import statistics
import sys

# `gh run view --log` prefixes every line with `job<TAB>step<TAB>timestamp `.
PREFIX = re.compile(r"^([^\t]*\t[^\t]*)\t\S+Z ")
QUERY_TYPE = re.compile(r"^Query Type: (.+)$")
PLAN_FOR = re.compile(r"^plan for `(.+)`:$")
GATE_ROWS = re.compile(r"MPP Gate Rows: (\S+)")
MPP_LAUNCH = re.compile(r"MPP Launch: workers=(\d+)")
RESULTS = re.compile(r"^Results: \[cold: [^\]]*\] \[([^\]]*)\]")
SIZE = re.compile(r"\b(100k|1m|20m)\b", re.IGNORECASE)
VARIANT = re.compile(r"^(.*)_force_(mpp|serial)$")


def parse(path):
    """Yield (size, query_type, gate_rows, mpp_workers, mean_ms) per measured query."""
    path, _, size = path.partition(":")
    size = size or "?"
    current = None
    plans = {}
    with open(path, encoding="utf-8", errors="replace") as f:
        for raw in f:
            line = raw.rstrip("\n")
            m = PREFIX.match(line)
            if m:
                # The job or step name carries the size, e.g. `Dataset (100K)`.
                job_size = SIZE.search(m.group(1))
                if job_size:
                    size = job_size.group(1).lower()
                line = line[m.end() :]
            elif "--size" in line:
                local_size = SIZE.search(line)
                if local_size:
                    size = local_size.group(1)
            stripped = line.strip()
            m = PLAN_FOR.match(stripped)
            if m:
                current = m.group(1)
                plans.setdefault(current, {"gate": None, "workers": 0})
                continue
            m = GATE_ROWS.search(stripped)
            if m and current:
                plans[current]["gate"] = m.group(1)
            m = MPP_LAUNCH.search(stripped)
            if m and current:
                plans[current]["workers"] = int(m.group(1))
            m = QUERY_TYPE.match(stripped)
            if m:
                current = m.group(1)
                plans.setdefault(current, {"gate": None, "workers": 0})
                continue
            m = RESULTS.match(stripped)
            if m and current:
                samples = [float(x) for x in m.group(1).split(",") if x.strip()]
                if samples:
                    p = plans.get(current, {})
                    yield (
                        size,
                        current,
                        p.get("gate"),
                        p.get("workers", 0),
                        statistics.mean(samples),
                    )


def collect_rows(paths):
    """Pair the forced variants of each (size, query) into sortable result rows."""
    pairs = {}
    for path in paths:
        for size, qt, *measured in parse(path):
            name, _, variant = qt.partition(" - ")
            m = VARIANT.match(variant)
            if not m:
                continue
            key = (size, f"{name} - {m.group(1)}")
            # `measured` is (gate rows, MPP workers, mean ms).
            pairs.setdefault(key, {})[m.group(2)] = tuple(measured)

    rows = []
    for (size, query), v in pairs.items():
        if "mpp" not in v or "serial" not in v:
            continue
        gate = v["mpp"][0] or v["serial"][0]
        gate_n = int(gate) if gate and gate.isdigit() else None
        rows.append(
            (
                gate_n,
                size,
                query,
                v["mpp"][2],
                v["serial"][2],
                v["mpp"][1],
                v["serial"][1],
            )
        )

    rows.sort(key=lambda r: (r[0] is None, r[0] or 0))
    return rows


def format_row(row):
    """Render one paired result row."""
    gate, size, query, mpp, ser, wm, ws = row
    g = "unknown" if gate is None else f"{gate:,}"
    flag = "" if wm and not ws else "  !"  # forced modes did not take effect
    timings = f"{g:>12}  {size:>5}  {mpp:10.2f}  {ser:10.2f}"
    return f"{timings}  {mpp / ser:7.2f}  {wm}/{ws}{flag:3}  {query}"


def main(paths):
    """Print the paired results and the crossover bounds."""
    rows = collect_rows(paths)
    header = f"{'gate rows':>12}  {'size':>5}  {'mpp ms':>10}  {'serial ms':>10}"
    print(f"{header}  {'mpp/ser':>7}  wk(m/s)  query")
    for row in rows:
        print(format_row(row))

    known = [r for r in rows if r[0] is not None and r[5] and not r[6]]
    losing = [r[0] for r in known if r[3] > r[4]]
    winning = [r[0] for r in known if r[3] <= r[4]]
    print()
    print(f"pairs: {len(rows)}, usable (MPP ran only when forced): {len(known)}")
    if losing:
        print(f"largest gate rows where MPP lost:  {max(losing):,}")
    if winning:
        print(f"smallest gate rows where MPP won:  {min(winning):,}")
    print(
        "'!' marks a pair where forcing did not change the plan (no data parallelism, or an"
    )
    print(
        "unknown estimate that the gate leaves ungated); leave those out of the crossover."
    )


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    main(sys.argv[1:])
