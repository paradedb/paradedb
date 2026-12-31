import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import {
  compare,
  hnQueries,
  placement,
  validate,
  workloadTargets,
} from "./experiment.mjs";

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
    assert(!Array.isArray(run.queries), "Missing dashboard query IDs");
    const queries = Object.entries(run.queries);
    assert(queries.length && id.trim(), "Missing dashboard queries");
    for (const [queryId, q] of queries) {
      const key = [name, id, queryId].join(" ");
      assert(queryId.trim() && q.query?.trim(), "Missing query for " + key);
      if (point?.sql)
        assert.equal(
          q.query,
          point.sql,
          "Operating point query mismatch for " + key,
        );
      const sorted = q.latencies.toSorted((a, b) => a - b);
      const n = sorted.length;
      assert(
        n && sorted.every((v) => Number.isFinite(v) && v > 0),
        "Invalid latency samples for " + key,
      );
      const times = q.timestamps;
      assert(times.length === n && times.every(Number.isFinite));
      assert.equal(q.hitCounts?.length, n);
      assert(q.hitCounts.every((v) => Number.isSafeInteger(v) && v >= 0));
      if (point?.require_full_neighbors)
        assert(
          q.hitCounts.every((v) => v === point.neighbors),
          "Incomplete neighbor set for " + key,
        );
      const start = times.reduce(
        (min, t, i) => Math.min(min, t - q.latencies[i]),
        Infinity,
      );
      const stop = times.reduce((max, t) => Math.max(max, t), -Infinity);
      const seconds = data.meta?.measurement_seconds ?? (stop - start) / 1000;
      assert(Number.isFinite(seconds) && seconds > 0);
      const fields = {
        query: q.query,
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
          metric(
            key + " p" + p,
            sorted[Math.floor(((n - 1) * p) / 100)],
            fields,
          ),
        );
    }
  }
  assert(results.length);
  return results;
}

export function omitted(markdown) {
  return [
    ...markdown.matchAll(
      /^\| `([^`]+)` \| (Not reached|Below target on repeat|No ground truth for this heap and SQL|No vector pushdown) \|/gm,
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
    if (row.unstable_rows) {
      fields.errors = 1;
      fields.reason = "Row count changed";
    }
    if (row.unit === "mean ms" && !target) {
      fields.query = row.extra?.match(/\bquery=(.+)$/s)?.[1];
      fields.answer = row.answer;
      if (
        !fields.query?.trim() ||
        !/^[a-f0-9]{64}$/.test(row.answer) ||
        !/\bn=\d+/.test(extra)
      )
        fields.errors = 1;
    }
    if (target) {
      fields.target = Number(target[1]) / 100;
      fields.recall = Number(row.range?.match(/([\d.]+)% recall/)?.[1]) / 100;
      fields.probe = row.range?.match(/max_probe=(\S+)/)?.[1];
    }
    const values = [
      metric(row.name + " " + row.unit, row.value, {
        ...fields,
        replay: row.replay,
        unstable_rows: row.unstable_rows,
      }),
    ];
    if (row.query_id_explain) {
      const { client_ms, timed_out, planning, execution } =
        row.query_id_explain;
      values.push(
        metric(row.name + " query_id_explain_ms", client_ms, {
          ...fields,
          samples: 1,
          errors: timed_out ? 1 : fields.errors,
          planning,
          execution,
        }),
      );
    }
    for (const [, key, value] of extra.matchAll(
      /\b(cold_query_ms|p50|p95|p99)=([\d.]+)/g,
    ))
      values.push(metric(row.name + " " + key, Number(value), fields));
    return values;
  });
}

export function stressMetrics(text, operations) {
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
  const jobs = new Set();
  const metrics = rows.map((values) => {
    assert.equal(values.length, columns.length);
    const row = Object.fromEntries(columns.map((c, i) => [c, values[i]]));
    assert(
      Number.isSafeInteger(Number(row.count)) &&
        Number(row.count) > 0 &&
        row.median?.trim() &&
        Number.isFinite(Number(row.median)),
    );
    jobs.add(JSON.stringify([row.job_title, row.server_name]));
    return metric(
      [row.job_title, row.server_name, "median", row.metric_name].join(" "),
      Number(row.median),
      {
        samples: Number(row.count),
        aggregate: true,
        errors: operations ? 0 : 1,
      },
    );
  });
  if (operations) {
    for (const {
      job_title,
      server_name,
      completed,
      elapsed,
      logged = true,
    } of operations) {
      if (logged)
        assert(
          jobs.delete(JSON.stringify([job_title, server_name])),
          "Unexpected Stressgres job",
        );
      assert(
        Number.isSafeInteger(completed) &&
          completed > 0 &&
          Number.isFinite(elapsed) &&
          elapsed > 0,
        "Missing completed work for " + job_title,
      );
      metrics.push(
        metric(job_title + " " + server_name + " ops/s", completed / elapsed, {
          samples: completed,
          elapsed,
          aggregate: true,
        }),
      );
    }
    assert.equal(jobs.size, 0, "Missing Stressgres job counts");
  }
  return metrics;
}

export function pair(local, s3) {
  assert(local.ok && s3.ok && local.mode === "local" && s3.mode === "s3");
  for (const field of ["workload", "sha", "inputs", "heaps", "ids", "targets"])
    assert.deepEqual(local[field], s3[field], field + " mismatch");
  if (local.workload === "hn-text") {
    assert(local.answers?.length, "Missing HN results");
    assert.deepEqual(local.answers, s3.answers, "HN result mismatch");
  }
  for (const [name, queries] of Object.entries(local.dashboards ?? {})) {
    if (s3.dashboards[name])
      assert.deepEqual(
        queries,
        s3.dashboards[name],
        "Query mismatch in " + name,
      );
  }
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

export function load(root) {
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
  const expected = workloadTargets(run.workload);
  const stress = run.workload.startsWith("stressgres-");
  for (const path of placements) {
    const evidence = json(path);
    const dataset = basename(resolve(path, ".."));
    if (stress) {
      assert.deepEqual(
        Object.keys(evidence).sort(),
        Object.keys(expected).sort(),
        "Unexpected servers",
      );
    } else {
      assert.deepEqual(
        evidence.scans.map((s) => s.name).sort(),
        evidence.meta.indexes
          .map((i) => i.name)
          .filter((name) => name !== "bench_synonyms_idx")
          .sort(),
        "Missing index scans",
      );
    }
    for (const [name, meta] of Object.entries(
      evidence.meta ? { [dataset]: evidence.meta } : evidence,
    )) {
      placement(run.mode, meta, stress ? expected[name] : expected, stress);
      for (const key of ["local_bytes", "active_bytes", "unreferenced_bytes"])
        run.metrics.push(metric(name + " " + key, meta[key]));
    }
    for (const scan of evidence.scans ?? []) {
      validate(run.mode, evidence.meta, scan.cold, scan.warm);
      assert(scan.ids?.trim(), "Missing probe IDs");
      const key = dataset + " " + scan.name;
      run.ids.push([key, scan.ids]);
      for (const phase of ["cold", "warm"]) {
        const data = scan[phase];
        const fields = [
          "ms",
          "client_ms",
          "hits",
          "requests",
          "bytes",
          "verified",
          "footer_decodes",
        ];
        for (const [suffix, stats] of [
          ["", data],
          [" planning", data.planning],
          [" execution", data.execution],
        ]) {
          if (!stats) continue;
          for (const field of fields)
            if (stats[field] !== undefined)
              run.metrics.push(
                metric(key + " " + phase + suffix + " " + field, stats[field]),
              );
        }
      }
    }
  }
  if (stress) {
    const operations = json(only("operations.json"));
    assert(Array.isArray(operations) && operations.length);
    run.metrics.push(...stressMetrics(read(only("output.csv")), operations));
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
    if (run.workload === "hn-text") run.answers = [];
    else {
      assert(points.length, "Missing vector operating points");
      run.targets = points.map((p) => p.name).sort();
    }
    run.dashboards = {};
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
      if (points.length)
        assert(
          point?.reached &&
            point.sql?.trim() &&
            point.probe &&
            Number.isFinite(point.target),
        );
      const data = json(path);
      run.metrics.push(...dashboardMetrics(name, data, point));
      const queries = Object.entries(data.runs).flatMap(([runId, record]) => {
        return Object.entries(record.queries).map(([id, q]) =>
          JSON.stringify([
            runId,
            id,
            q.name,
            q.displayName,
            q.query,
            q.executor,
            q.vus,
          ]),
        );
      });
      run.dashboards[name] = queries.sort();
      if (run.workload === "hn-text") {
        const answers = json(only(name + ".answers.json"));
        assert.deepEqual(
          answers.map(({ run, id, query }) => ({ run, id, query })),
          hnQueries(data),
        );
        for (const { run: runId, id, terms, ids } of answers) {
          assert(
            terms.length &&
              terms.length === ids.length &&
              terms.every((t) => t.trim()),
          );
          assert(
            ids.every(
              (rows) =>
                rows.length &&
                rows.every((id) => typeof id === "string" && id.length),
            ),
          );
          const counts = new Set(ids.map((rows) => rows.length));
          assert(
            data.runs[runId].queries[id].hitCounts.every((n) => counts.has(n)),
            "Unexpected HN hit count for " + runId + " " + id,
          );
        }
        run.answers.push(...answers);
      }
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
