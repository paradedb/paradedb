const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");
const matrix = require("./website-vs-matrix.json");

void test("merges sub-runs and imports each client count from a shared workload export", (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "website-vs-import-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const run = path.join(root, "run");
  fs.mkdirSync(run);
  fs.mkdirSync(path.join(root, "src/components/vs"), { recursive: true });
  fs.mkdirSync(path.join(root, "public/benchmarks"), { recursive: true });
  fs.mkdirSync(path.join(root, "src/lib"), { recursive: true });
  const vectorFile = path.join(root, "src/lib/homepage-vector-benchmark.json");
  const previous = {
    targetRecall: 0.95,
    paradedb: { version: "0.27.0", p95Ms: 16 },
    elasticsearch: { version: "9.7.0", p95Ms: 25, recall: 0.958 },
    pgvector: { p95Ms: 1122 },
  };
  fs.writeFileSync(vectorFile, JSON.stringify(previous));
  const postgresModule = path.join(
    root,
    "src/components/vs/postgres-benchmark-data.json",
  );
  fs.writeFileSync(
    postgresModule,
    JSON.stringify({
      cells: [
        {
          backend: "paradedb",
          workload: "topk",
          field: "title",
          limit: 10,
          terms: "one",
          model: "closed",
          load: 1,
          p95: 2,
          qps: 1,
        },
      ],
    }),
  );
  const esModule = path.join(
    root,
    "src/components/vs/elasticsearch-benchmark-data.json",
  );
  const diskBbqPercentiles = [
    0, 2, 5, 10, 15, 20, 25, 30, 35, 40, 45, 50, 55, 60, 65, 70, 75, 80, 85, 88,
    90, 92, 94, 95, 96, 97, 98, 99,
  ];
  const diskBbqCells = matrix.clients.map((load) => ({
    backend: "es",
    workload: "vector",
    field: null,
    limit: 10,
    terms: null,
    model: "closed",
    load,
    n: 360,
    qps: 3,
    p50: 10,
    p95: 13,
    p99: 14,
    cdf: diskBbqPercentiles.map((p) => (p < 95 ? 10 : p < 99 ? 13 : 14)),
    attempts: 360,
    timeouts: 0,
    timedOut: false,
  }));
  fs.writeFileSync(
    esModule,
    JSON.stringify({
      sources: ["previous-text-run", "manual-diskbbq-run"],
      percentiles: diskBbqPercentiles,
      run: { vectorVisitPercentage: 2, vectorRecall: 0.953 },
      cells: diskBbqCells,
    }),
  );
  fs.writeFileSync(
    path.join(run, "settings.txt"),
    "mode=website-vs\ntiming=one-pass\nwarmup=300\nmeasurement=120\ndb_cpus=0-3\nprobe=124\nes_candidates=2562\n",
  );

  const configs = {
    paradedb: {
      "paradedb.version": "(0.28.0,release)",
      version: "PostgreSQL 18.7",
    },
    fts: { version: "PostgreSQL 18.7" },
    es: { version: "8.17.0" },
  };

  function writeGroup(engine, alias, workload, chartForClients, slow) {
    const dir = path.join(run, engine, workload);
    fs.mkdirSync(dir, { recursive: true });
    const count = (value) => ({ count: value });
    const metrics = {
      warmup_queries_attempted: count(slow ? 12 : 40),
      warmup_queries_completed: count(slow ? 4 : 40),
      warmup_queries_timed_out: count(slow ? 8 : 0),
      warmup_terms_skipped: count(slow ? 28 : 0),
    };
    const runs = {};
    for (const clients of matrix.clients) {
      const queries = slow ? { 1: 35, 4: 0, 8: 2 }[clients] : 35;
      metrics[`website_timed_attempts_c${clients}`] = count(40 + clients);
      metrics[`website_timed_queries_c${clients}`] = count(queries);
      metrics[`website_timed_timeouts_c${clients}`] = count(slow ? clients : 0);
      const name = `${alias}_${chartForClients(clients)}`;
      const boundary =
        workload === "count_title_one" && alias === "paradedb" && clients === 1
          ? 1
          : 0;
      runs[name] = {
        queries: queries
          ? { [name]: { latencies: Array(queries + boundary).fill(clients) } }
          : {},
      };
    }
    fs.writeFileSync(
      path.join(dir, "dashboard.json"),
      JSON.stringify({
        runs,
        backends: { [alias]: { config: configs[alias] } },
      }),
    );
    fs.writeFileSync(
      path.join(dir, "summary.json"),
      JSON.stringify({ metrics }),
    );
  }

  for (const [engine, alias] of [
    ["paradedb", "paradedb"],
    ["postgres", "fts"],
    ["elasticsearch", "es"],
  ]) {
    for (const workload of matrix.workloads) {
      writeGroup(
        engine,
        alias,
        workload,
        (clients) => `${workload}_c${clients}`,
        alias === "fts" && workload === "topk_text_l10_one",
      );
    }
    if (alias !== "es") {
      writeGroup(
        engine,
        alias,
        "joins",
        (clients) => `join_groupby_c${clients}`,
      );
    }
    if (alias === "paradedb") {
      writeGroup(engine, alias, "vector", (clients) =>
        clients === 1 ? "knn_top10_1pct" : `knn_top10_1pct_c${clients}`,
      );
    }
  }

  const recallFile = path.join(run, "paradedb/vector-recall.json");
  fs.writeFileSync(
    recallFile,
    JSON.stringify({ probe: 124, recall: 0.951, queries: 100, neighbors: 10 }),
  );
  const artifacts = path.join(root, "artifacts");
  const merged = path.join(root, "merged");
  const shards = [
    ["hn-paradedb", { paradedb: matrix.workloads }],
    ["hn-postgres", { postgres: matrix.workloads }],
    ["hn-elasticsearch", { elasticsearch: matrix.workloads }],
    ["joins", { paradedb: ["joins"], postgres: ["joins"] }],
    ["vector", { paradedb: ["vector", "vector-recall.json"] }],
  ];
  const commonSettings = fs.readFileSync(
    path.join(run, "settings.txt"),
    "utf8",
  );
  for (const [part, engines] of shards) {
    const artifact = path.join(artifacts, `website-benchmark-captures-${part}`);
    for (const [engine, workloads] of Object.entries(engines)) {
      fs.mkdirSync(path.join(artifact, engine), { recursive: true });
      for (const workload of workloads) {
        fs.symlinkSync(
          path.join(run, engine, workload),
          path.join(artifact, engine, workload),
        );
      }
    }
    const settings =
      part === "vector"
        ? commonSettings
        : commonSettings.replace("probe=124", "probe=100");
    fs.writeFileSync(
      path.join(artifact, "settings.txt"),
      settings + (engines.paradedb ? "paradedb_version=0.28.0\n" : ""),
    );
    fs.writeFileSync(
      path.join(artifact, "paradedb-benchmark-commit.txt"),
      "tested-commit\n",
    );
    fs.writeFileSync(
      path.join(artifact, "paradedb-workflow-commit.txt"),
      "workflow-commit\n",
    );
    fs.writeFileSync(
      path.join(artifact, "benchmarker-commit.txt"),
      "benchmarker-commit\n",
    );
    if (part === "vector") {
      fs.writeFileSync(
        path.join(artifact, "pdbench-commit.txt"),
        "pdbench-commit\n",
      );
      fs.writeFileSync(
        path.join(artifact, "vector-calibration.json"),
        '{"probe":124}\n',
      );
    }
  }
  const merge = [
    path.join(__dirname, "merge-captures.mjs"),
    artifacts,
    merged,
    "tested-commit",
  ];
  execFileSync(process.execPath, merge);
  const staleCommit = spawnSync(
    process.execPath,
    [...merge.slice(0, -1), "stale-commit"],
    { encoding: "utf8" },
  );
  assert.equal(staleCommit.status, 1);
  assert.match(staleCommit.stderr, /Mismatched source revisions/);

  const summary = path.join(root, "results.md");
  const args = [
    path.join(__dirname, "import-results.mjs"),
    merged,
    root,
    summary,
  ];
  execFileSync(process.execPath, args);
  const report = fs.readFileSync(summary, "utf8");
  assert.match(report, /^#### Changes over 15% vs\. published results$/m);
  assert.match(report, /^\| ParadeDB \| 1 \| 1 \|$/m);
  assert.match(
    report,
    /<details>\n<summary>Full benchmark tables<\/summary>\n\n#### Website homepage/,
  );
  assert.ok(report.trim().endsWith("</details>"));
  assert.match(report, /^#### Website homepage$/m);
  assert.match(
    report,
    /^\| Filtered vector \(95\.1% ParadeDB recall\) \| 1\.0 \| 1122\.0 \(published\) \| 25\.0 \(published\) \|$/m,
  );
  assert.match(report, /^\| Joins \| 1\.0 \| 1\.0 \| — \|$/m);
  assert.match(report, /^#### Website comparison with PostgreSQL$/m);
  const comparisonRows = [...report.matchAll(/^\| `([^\n`]+)` \| (\d+) \|/gm)];
  assert.deepEqual(
    comparisonRows.map(([, workload, clients]) => [workload, Number(clients)]),
    [...matrix.workloads, "joins", ...matrix.workloads, "vector"].flatMap(
      (workload) => matrix.clients.map((clients) => [workload, clients]),
    ),
  );
  assert.match(
    report,
    /^\| `topk_text_l10_one` \| 4 \| 4\.0 \/ 4\.0 \/ 4\.0 \| — \/ — \/ — \| 0\.29 \/ 0 \| 35\/44, 0\/44 \| 0 \/ 4 \|$/m,
  );
  assert.match(report, /^#### Website comparison with Elasticsearch$/m);
  assert.match(
    report,
    /published Serverless DiskBBQ baseline \(95\.3% recall\)/,
  );
  assert.match(
    report,
    /^\| `vector` \| 8 \| 8\.0 \/ 8\.0 \/ 8\.0 \| 10\.0 \/ 13\.0 \/ 14\.0 \|/m,
  );
  const esComparison = JSON.parse(fs.readFileSync(esModule, "utf8"));
  const esDownload = path.join(root, "public/benchmarks/pdb-vs-es.json");
  assert.deepEqual(
    esComparison,
    JSON.parse(fs.readFileSync(esDownload, "utf8")),
  );
  assert.deepEqual(esComparison.sources, ["merged", "manual-diskbbq-run"]);
  assert.equal(esComparison.environment.paradedb, "ParadeDB v0.28.0");
  assert.equal(esComparison.environment.them, "Elasticsearch 8.17.0");
  assert.equal(esComparison.run.vectorVisitPercentage, 2);
  assert.equal(esComparison.run.vectorRecall, 0.953);
  assert.equal(esComparison.cells.length, 150);
  assert.deepEqual(
    esComparison.cells.filter(
      (c) => c.workload === "vector" && c.backend === "es",
    ),
    diskBbqCells,
  );
  assert.deepEqual(
    esComparison.cells
      .filter((c) => c.workload === "vector" && c.backend === "paradedb")
      .map((c) => c.p95),
    [1, 4, 8],
  );
  const ftsFile = path.join(root, "public/benchmarks/pdb-vs-fts.json");
  const comparison = JSON.parse(fs.readFileSync(ftsFile, "utf8"));
  const { run: metadata, cells } = comparison;
  assert.equal(metadata.warmupMode, "one-pass");
  assert.equal(comparison.environment.paradedb, "ParadeDB v0.28.0");
  assert.deepEqual(
    comparison,
    JSON.parse(
      fs.readFileSync(
        path.join(root, "src/components/vs/postgres-benchmark-data.json"),
        "utf8",
      ),
    ),
  );
  assert.equal(cells.length, 150);
  assert.equal(
    cells.find(
      (c) =>
        c.backend === "paradedb" &&
        c.workload === "count" &&
        c.field === "title" &&
        c.load === 1,
    ).n,
    36,
  );
  assert.deepEqual(
    cells
      .filter((c) => c.backend === "fts" && c.workload === "joins")
      .map((c) => c.p95),
    [1, 4, 8],
  );
  const body = cells.filter(
    (c) =>
      c.backend === "fts" &&
      c.workload === "topk" &&
      c.field === "text" &&
      c.limit === 10 &&
      c.terms === "one",
  );
  assert.deepEqual(
    body.map((c) => c.p95),
    [1, null, null],
  );
  assert.deepEqual(
    body.map((c) => c.attempts),
    [41, 44, 48],
  );
  assert.deepEqual(
    body.map((c) => c.timeouts),
    [1, 4, 8],
  );
  assert.deepEqual(
    body.map((c) => c.timedOut),
    [false, true, false],
  );
  assert.deepEqual(body[2].warmup, {
    attempted: 12,
    completed: 4,
    timeouts: 8,
    skipped: 28,
  });

  const vector = JSON.parse(fs.readFileSync(vectorFile, "utf8"));
  assert.equal(vector.paradedb.version, "0.28.0");
  assert.equal(vector.paradedb.recall, 0.951);
  assert.equal(vector.paradedb.p95Ms, 1);
  assert.deepEqual(vector.elasticsearch, previous.elasticsearch);
  assert.deepEqual(vector.pgvector, previous.pgvector);
  const elasticsearch = JSON.parse(
    fs.readFileSync(
      path.join(root, "src/lib/homepage-elasticsearch-benchmark.json"),
      "utf8",
    ),
  );
  assert.equal(elasticsearch.version, "8.17.0");
  assert.deepEqual(elasticsearch.p95Ms, { text: 1, filters: 1, aggregates: 1 });

  fs.writeFileSync(
    esModule,
    JSON.stringify({ ...esComparison, run: { vectorRecall: 0.958 } }),
  );
  const noDiskBbq = spawnSync(process.execPath, args, { encoding: "utf8" });
  assert.equal(noDiskBbq.status, 1);
  assert.match(noDiskBbq.stderr, /published Serverless DiskBBQ comparison/);
  assert.deepEqual(
    JSON.parse(fs.readFileSync(esDownload, "utf8")),
    esComparison,
  );
  fs.writeFileSync(esModule, JSON.stringify(esComparison));

  fs.writeFileSync(
    recallFile,
    JSON.stringify({ probe: 124, recall: 0.949, queries: 100, neighbors: 10 }),
  );
  const rejected = spawnSync(process.execPath, args, {
    encoding: "utf8",
  });
  assert.equal(rejected.status, 1);
  assert.match(rejected.stderr, /lacks a valid calibrated homepage result/);
  assert.equal(
    JSON.parse(fs.readFileSync(vectorFile, "utf8")).paradedb.recall,
    0.951,
  );

  const summaryPath = path.join(run, "postgres/joins/summary.json");
  fs.unlinkSync(summaryPath);
  const incomplete = spawnSync(process.execPath, args, {
    encoding: "utf8",
  });
  assert.equal(incomplete.status, 1);
  assert.match(incomplete.stderr, /summary\.json/);
});

void test("summarizes significant matched latency and throughput changes", async () => {
  const { summarizeChanges } = await import("./summarize-changes.mjs");
  const baseline = {
    backend: "fts",
    workload: "topk",
    field: "text",
    limit: 10,
    terms: "one",
    model: "closed",
    load: 1,
    p50: 10,
    p95: 20,
    p99: null,
    qps: 10,
  };
  const current = { ...baseline, p50: 8, p95: 23, p99: 40, qps: 8 };
  const report = summarizeChanges([current], [baseline]).join("\n");
  assert.match(report, /\| PostgreSQL \| 1 \| 1 \|/);
  assert.match(report, /\| p50 \(ms\) \| 10 \| 8 \| -20\.0% \|/);
  assert.match(report, /\| QPS \| 10 \| 8 \| -20\.0% \|/);
  assert.doesNotMatch(report, /p95 \(ms\)|p99 \(ms\)|\+15\.0%/);
  assert.match(
    summarizeChanges([{ ...current, load: 4 }], [baseline]).join("\n"),
    /No matching measurements changed/,
  );
  assert.match(
    summarizeChanges([{ ...baseline, qps: 1 }], [{ ...baseline, qps: 0 }]).join(
      "\n",
    ),
    /No matching measurements changed/,
  );
});
