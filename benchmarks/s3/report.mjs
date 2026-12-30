import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { compare } from "./experiment.mjs";

const read = (file) => readFileSync(file, "utf8");
const json = (file) => JSON.parse(read(file));
const metric = (key, value, fields = {}) => ({
  key,
  value,
  samples: 1,
  errors: 0,
  ...fields,
});

export function dashboardMetrics(name, data, point) {
  const results = [];
  for (const [id, run] of Object.entries(data.runs)) {
    const queries = Object.values(run.queries);
    const sorted = queries.flatMap((q) => q.latencies).sort((a, b) => a - b);
    const n = sorted.length;
    assert(
      n && sorted.every(Number.isFinite),
      "No latency samples for " + name,
    );
    const times = queries.flatMap((q) => q.timestamps);
    assert.equal(times.length, n);
    const start = Math.min(
      ...queries.map((q) =>
        q.timestamps.reduce(
          (min, t, i) => Math.min(min, t - q.latencies[i]),
          Infinity,
        ),
      ),
    );
    const stop = times.reduce((max, t) => Math.max(max, t), -Infinity);
    const seconds = data.meta?.measurement_seconds ?? (stop - start) / 1000;
    assert(seconds > 0);
    const key = name + " " + (queries[0].displayName ?? run.name ?? id);
    const fields = {
      samples: n,
      seconds: data.meta?.measurement_seconds,
      elapsed: seconds,
      aggregate: data.meta?.measurement_seconds === undefined,
      errors: point?.reached === false ? 1 : 0,
      probe: point?.probe,
      recall: point?.recall,
      target: point?.target,
    };
    results.push(metric(key + " QPS", n / seconds, fields));
    for (const p of [50, 95, 99])
      results.push(
        metric(key + " p" + p, sorted[Math.floor(((n - 1) * p) / 100)], fields),
      );
  }
  assert(results.length);
  return results;
}

export function omitted(markdown) {
  return [
    ...markdown.matchAll(
      /^\| `([^`]+)` \| (Not reached|Below target on repeat|No ground truth for this heap and SQL) \|/gm,
    ),
  ].map(([, key, reason]) =>
    metric(key, null, { errors: 1, samples: 0, reason }),
  );
}

export function queryMetrics(rows) {
  return rows.flatMap((row) => {
    const extra = (row.extra ?? "").split("query=")[0];
    const target = row.name.match(/@r(\d+)$/);
    const fields = {
      samples: Number(extra.match(/\bn=(\d+)/)?.[1] ?? 1),
      errors: /timed_out=true/.test(extra) || row.range === "timed out" ? 1 : 0,
    };
    if (target) {
      fields.target = Number(target[1]) / 100;
      fields.recall = Number(row.range?.match(/([\d.]+)% recall/)?.[1]) / 100;
      fields.probe = row.range?.match(/max_probe=(\S+)/)?.[1];
    }
    const values = [metric(row.name + " " + row.unit, row.value, fields)];
    for (const [, key, value] of extra.matchAll(
      /\b(cold_query_ms|p50|p95|p99)=([\d.]+)/g,
    ))
      values.push(metric(row.name + " " + key, Number(value), fields));
    return values;
  });
}

export function stressMetrics(text) {
  const csv = text.trim() + "\n";
  const field = /("(?:[^"]|"")*"|[^,"\r\n]*)(,|\r?\n)/y;
  const records = [[]];
  while (field.lastIndex < csv.length) {
    const match = field.exec(csv);
    assert(match, "Malformed Stressgres CSV");
    const [, value, delimiter] = match;
    records.at(-1).push(value.replace(/^"|"$/g, "").replaceAll('""', '"'));
    if (delimiter !== "," && field.lastIndex < csv.length) records.push([]);
  }
  const [columns, ...rows] = records;
  assert(rows.length, "Empty Stressgres results");
  return rows.map((values) => {
    assert.equal(values.length, columns.length);
    const row = Object.fromEntries(columns.map((c, i) => [c, values[i]]));
    assert(Number(row.count) > 0 && Number.isFinite(Number(row.median)));
    return metric(
      [row.job_title, row.server_name, "median", row.metric_name].join(" "),
      Number(row.median),
      { samples: Number(row.count), aggregate: true },
    );
  });
}

export function pair(local, s3) {
  assert(local.ok && s3.ok && local.mode === "local" && s3.mode === "s3");
  for (const field of ["workload", "sha", "inputs", "heaps", "ids"])
    assert.deepEqual(local[field], s3[field], field + " mismatch");
  const index = (rows) => {
    const map = new Map(rows.map((row) => [row.key, row]));
    assert.equal(map.size, rows.length, "Duplicate metric key");
    return map;
  };
  const a = index(local.metrics),
    b = index(s3.metrics);
  return [...new Set([...a.keys(), ...b.keys()])].map((key) => ({
    key,
    ...compare(a.get(key), b.get(key)),
  }));
}

function load(root) {
  const files = readdirSync(root, { recursive: true, withFileTypes: true })
    .filter((f) => f.isFile())
    .map((f) => join(f.parentPath, f.name))
    .sort();
  const named = (name) => files.filter((f) => basename(f) === name);
  const only = (name) => {
    const matches = named(name);
    assert.equal(matches.length, 1, "Expected one " + name);
    return matches[0];
  };
  const run = json(only("run.json"));
  run.ok = named("success").length === 1;
  run.heaps = named("heap.json").map(json);
  run.ids = [];
  run.metrics = [];
  const placements = named("placement.json");
  assert(placements.length, "Missing storage evidence");
  for (const path of placements) {
    const evidence = json(path);
    const dataset = basename(resolve(path, ".."));
    for (const [name, meta] of Object.entries(
      evidence.meta ? { [dataset]: evidence.meta } : evidence,
    )) {
      for (const key of ["local_bytes", "active_bytes", "unreferenced_bytes"])
        run.metrics.push(metric(name + " " + key, meta[key]));
    }
    for (const scan of evidence.scans ?? []) {
      const key = dataset + " " + scan.name;
      run.ids.push([key, scan.ids]);
      for (const phase of ["cold", "warm"])
        for (const field of ["ms", "hits", "requests", "bytes"])
          run.metrics.push(
            metric(key + " " + phase + " " + field, scan[phase][field]),
          );
    }
  }
  if (run.workload.startsWith("stressgres-")) {
    run.metrics.push(...stressMetrics(read(only("output.csv"))));
  } else if (run.workload.startsWith("stackoverflow-")) {
    for (const path of named("operating_points.md")) {
      const size = basename(resolve(path, ".."));
      for (const gap of omitted(read(path)))
        run.metrics.push({ ...gap, key: size + " " + gap.key });
    }
    const results = files.filter((f) =>
      /^results_stackoverflow_.*\.json$/.test(basename(f)),
    );
    assert.equal(results.length, run.heaps.length);
    assert.equal(placements.length, results.length);
    for (const path of results) {
      const size = basename(path, ".json").split("_").at(-1);
      const queries = queryMetrics(json(path));
      assert(queries.length);
      for (const row of queries)
        run.metrics.push({ ...row, key: size + " " + row.key });
    }
  } else {
    const dashboards = files.filter(
      (f) => f.includes("/results/") && f.endsWith(".json"),
    );
    assert(dashboards.length);
    const points =
      run.workload === "hn-text" ? [] : json(only("operating_points.json"));
    for (const point of points.filter((p) => !p.reached))
      run.metrics.push(
        metric(point.name + " unreached", null, {
          ...point,
          errors: 1,
          samples: 0,
        }),
      );
    if (points.length)
      assert.equal(dashboards.length, points.filter((p) => p.reached).length);
    for (const path of dashboards) {
      const name = basename(path, ".json");
      const point = points.find((p) => p.name === name);
      if (points.length) assert(point?.reached);
      run.metrics.push(...dashboardMetrics(name, json(path), point));
    }
    for (const path of named("index-metrics.json"))
      run.metrics.push(...queryMetrics(json(path)));
  }
  return run;
}

if (
  process.argv[1] &&
  pathToFileURL(resolve(process.argv[1])).href === import.meta.url
) {
  const [a, b] = process.argv.slice(2).map(load);
  console.log(
    JSON.stringify(
      {
        sha: a.sha,
        workload: a.workload,
        inputs: a.inputs,
        heaps: a.heaps,
        results: pair(a, b),
      },
      null,
      2,
    ),
  );
}
