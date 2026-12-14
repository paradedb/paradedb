import { readFileSync, writeFileSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import { summarizeChanges } from "./summarize-changes.mjs";

const matrix = JSON.parse(
  readFileSync(new URL("./website-vs-matrix.json", import.meta.url)),
);

const workloads = matrix.homepageElasticsearch;
const postgresWorkloads = [...matrix.workloads, "joins"];
const elasticsearchWorkloads = [...matrix.workloads, "vector"];
const percentiles = [
  0, 2, 5, 10, 15, 20, 25, 30, 35, 40, 45, 50, 55, 60, 65, 70, 75, 80, 85, 88,
  90, 92, 94, 95, 96, 97, 98, 99,
];

function percentile(sorted, p) {
  const index = Math.max(0, Math.ceil((p / 100) * sorted.length) - 1);
  return sorted[index];
}

function readJson(path) {
  return JSON.parse(readFileSync(path, "utf8"));
}

function settingsFromFile(path) {
  return Object.fromEntries(
    readFileSync(path, "utf8")
      .trim()
      .split("\n")
      .map((line) => line.split("=", 2)),
  );
}

function counter(metrics, name) {
  const value = metrics[name]?.count ?? metrics[name]?.values?.count ?? 0;
  if (!Number.isSafeInteger(value) || value < 0) {
    throw new Error(`Invalid k6 counter ${name}`);
  }
  return value;
}

function dimensions(workload) {
  if (workload === "joins") {
    return { workload, field: null, limit: null, terms: null };
  }
  if (workload === "vector") {
    return { workload, field: null, limit: 10, terms: null };
  }
  const match = workload.match(
    /^(.+)_(title|text)(?:_l(\d+))?_(one|two|five|ten)$/,
  );
  if (!match) throw new Error(`Unexpected workload ${workload}`);
  const [, kind, field, limit, terms] = match;
  return { workload: kind, field, limit: limit ? Number(limit) : null, terms };
}

function readGroup(root, engine, alias, workload) {
  const dir = join(root, engine, workload);
  const dashboard = readJson(join(dir, "dashboard.json"));
  const { metrics } = readJson(join(dir, "summary.json"));
  const uniqueQueries = new Map();
  for (const run of Object.values(dashboard.runs)) {
    for (const [name, query] of Object.entries(run.queries ?? {})) {
      if (!name.startsWith(`${alias}_`)) continue;
      if (uniqueQueries.has(name))
        throw new Error(`Duplicate workload ${name} in ${dir}`);
      uniqueQueries.set(name, query);
    }
  }
  const warmup = {
    attempted: counter(metrics, "warmup_queries_attempted"),
    completed: counter(metrics, "warmup_queries_completed"),
    timeouts: counter(metrics, "warmup_queries_timed_out"),
    skipped: counter(metrics, "warmup_terms_skipped"),
  };
  if (!warmup.attempted && !warmup.skipped) {
    throw new Error(`Missing warmup counters in ${dir}`);
  }
  return {
    config: dashboard.backends?.[alias]?.config ?? {},
    read(clients) {
      const chart =
        workload === "vector"
          ? clients === 1
            ? "knn_top10_1pct"
            : `knn_top10_1pct_c${clients}`
          : `${workload === "joins" ? "join_groupby" : workload}_c${clients}`;
      const name = `${alias}_${chart}`;
      const latencies = (uniqueQueries.get(name)?.latencies ?? [])
        .slice()
        .sort((a, b) => a - b);
      const attempts = counter(metrics, `website_timed_attempts_c${clients}`);
      const timeouts = counter(metrics, `website_timed_timeouts_c${clients}`);
      const completed = counter(metrics, `website_timed_queries_c${clients}`);
      // k6 can record a sample before its success counter when the window closes.
      if (
        !attempts ||
        latencies.length < completed ||
        latencies.length > completed + clients ||
        latencies.length + timeouts > attempts ||
        latencies.some((sample) => !Number.isFinite(sample) || sample < 0)
      ) {
        throw new Error(
          `Incomplete or inconsistent query samples for ${name} in ${dir}`,
        );
      }
      return { latencies, attempts, timeouts, warmup };
    },
  };
}

const round = (value, decimals) => Number(value.toFixed(decimals));
const comparisonKey = (workload, clients, backend) =>
  `${workload}/${clients}/${backend}`;
const formatLatency = (value) => (value == null ? "—" : value.toFixed(1));

function sourceVersions(parade, postgres, elasticsearch, expected) {
  const paradeVersion = parade["paradedb.version"]?.match(/^\(([^,]+),/)?.[1];
  const postgresVersion = postgres.version?.match(/^PostgreSQL ([\d.]+)/)?.[1];
  const elasticsearchVersion = elasticsearch.version;
  if (
    !paradeVersion ||
    (expected && paradeVersion !== expected) ||
    !postgresVersion ||
    !elasticsearchVersion
  ) {
    throw new Error("Missing version metadata or mismatched ParadeDB release");
  }
  return { paradeVersion, postgresVersion, elasticsearchVersion };
}

function homepageTable(comparisons, esP95, vector) {
  const row = (label, workload, es) => {
    const paradedb = comparisons.get(comparisonKey(workload, 1, "paradedb"));
    const postgres = comparisons.get(comparisonKey(workload, 1, "fts"));
    return `| ${label} | ${formatLatency(paradedb.p95)} | ${formatLatency(postgres.p95)} | ${formatLatency(es)} |`;
  };
  const recall = (vector.paradedb.recall * 100).toFixed(1);
  return [
    "#### Website homepage",
    "",
    "| Single-client p95 (ms) | ParadeDB | PostgreSQL | Elasticsearch |",
    "| --- | ---: | ---: | ---: |",
    row("Text", workloads.text, esP95.text),
    `| Filtered vector (${recall}% ParadeDB recall) | ${formatLatency(vector.paradedb.p95Ms)} | ${formatLatency(vector.pgvector.p95Ms)} (published) | ${formatLatency(vector.elasticsearch.p95Ms)} (published) |`,
    row("Filters", workloads.filters, esP95.filters),
    row("Facets", workloads.aggregates, esP95.aggregates),
    row("Joins", "joins"),
    "",
    "The vector comparison uses the published pgvector HNSW and Elasticsearch Serverless baselines.",
  ];
}

function comparisonTable(comparisons, name, backend, workloads) {
  const formatPercentiles = (cell) =>
    [cell.p50, cell.p95, cell.p99].map(formatLatency).join(" / ");
  const table = [
    `#### Website comparison with ${name}`,
    "",
    `| Workload | Clients | ParadeDB p50 / p95 / p99 (ms) | ${name} p50 / p95 / p99 (ms) | QPS (ParadeDB / ${name}) | Completed / attempts (ParadeDB, ${name}) | Timeouts (ParadeDB / ${name}) |`,
    "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
  ];
  for (const workload of workloads) {
    for (const clients of matrix.clients) {
      const paradedb = comparisons.get(
        comparisonKey(workload, clients, "paradedb"),
      );
      const competitor = comparisons.get(
        comparisonKey(workload, clients, backend),
      );
      table.push(
        `| \`${workload}\` | ${clients} | ${formatPercentiles(paradedb)} | ${formatPercentiles(competitor)} | ${paradedb.qps} / ${competitor.qps} | ${paradedb.n}/${paradedb.attempts}, ${competitor.n}/${competitor.attempts} | ${paradedb.timeouts} / ${competitor.timeouts} |`,
      );
    }
  }
  table.push("", "Latency percentiles require at least 30 completed queries.");
  return table;
}

const postgresComparisonPath = "src/components/vs/postgres-benchmark-data.json";
const elasticsearchComparisonPath =
  "src/components/vs/elasticsearch-benchmark-data.json";

function diskBbqBaseline(baseline, targetRecall) {
  const { vectorVisitPercentage, vectorRecall } = baseline.run ?? {};
  const cells = baseline.cells.filter(
    (cell) => cell.backend === "es" && cell.workload === "vector",
  );
  // Each CI refresh replaces the first entry, which identifies the local run.
  const [, ...sources] = baseline.sources;
  if (
    !sources.length ||
    !Number.isFinite(vectorVisitPercentage) ||
    vectorVisitPercentage <= 0 ||
    vectorVisitPercentage > 100 ||
    !Number.isFinite(vectorRecall) ||
    vectorRecall < targetRecall ||
    vectorRecall > 1 ||
    JSON.stringify(baseline.percentiles) !== JSON.stringify(percentiles) ||
    cells.length !== matrix.clients.length ||
    !matrix.clients.every((clients) =>
      cells.some(
        (cell) =>
          cell.load === clients &&
          cell.model === "closed" &&
          cell.limit === 10 &&
          Number.isFinite(cell.p95) &&
          cell.cdf?.length === percentiles.length,
      ),
    )
  ) {
    throw new Error(
      "The website checkout must include the published Serverless DiskBBQ comparison at the 95% recall target",
    );
  }
  return { sources, cells, vectorVisitPercentage, vectorRecall };
}

function refreshWebsiteBenchmarks(runPath, outRoot, summaryPath) {
  const root = resolve(runPath);
  const settings = settingsFromFile(join(root, "settings.txt"));
  const warmupSeconds = Number(settings.warmup);
  const measuredSeconds = Number(settings.measurement);
  const probe = Number(settings.probe);
  if (
    settings.mode !== "website-vs" ||
    settings.timing !== "one-pass" ||
    ![warmupSeconds, measuredSeconds, probe].every(
      (n) => Number.isSafeInteger(n) && n > 0,
    )
  ) {
    throw new Error("Expected a website-vs run with one-pass timing");
  }

  const source = settings.source_url || basename(root);
  const versions = new Map();
  function load(engine, alias, workload) {
    const group = readGroup(root, engine, alias, workload);
    const identity = [group.config.version, group.config["paradedb.version"]];
    const previous = versions.get(alias);
    if (
      previous &&
      JSON.stringify(identity) !== JSON.stringify(previous.identity)
    ) {
      throw new Error(`Backend version changed between ${alias} workloads`);
    }
    versions.set(alias, { identity, config: group.config });
    return group;
  }

  const vector = load("paradedb", "paradedb", "vector");
  const comparisons = new Map();
  for (const [engine, backend, cases] of [
    ["paradedb", "paradedb", [...postgresWorkloads, "vector"]],
    ["postgres", "fts", postgresWorkloads],
    ["elasticsearch", "es", matrix.workloads],
  ]) {
    for (const workload of cases) {
      const group =
        workload === "vector" ? vector : load(engine, backend, workload);
      for (const clients of matrix.clients) {
        const { latencies, ...outcome } = group.read(clients);
        const n = latencies.length;
        const latency = (p) =>
          n >= 30 ? round(percentile(latencies, p), 1) : null;
        comparisons.set(comparisonKey(workload, clients, backend), {
          backend,
          ...dimensions(workload),
          model: "closed",
          load: clients,
          n,
          qps: round(n / measuredSeconds, 2),
          p50: latency(50),
          p95: latency(95),
          p99: latency(99),
          max: n ? round(latencies[n - 1], 1) : null,
          cdf: n >= 30 ? percentiles.map(latency) : null,
          timedOut: n === 0,
          ...outcome,
        });
      }
    }
  }

  const esP95 = {};
  for (const [key, workload] of Object.entries(workloads)) {
    const { p95 } = comparisons.get(comparisonKey(workload, 1, "es"));
    if (p95 == null)
      throw new Error(`Fewer than 30 Elasticsearch samples for ${key}`);
    esP95[key] = p95;
  }
  const { paradeVersion, postgresVersion, elasticsearchVersion } =
    sourceVersions(
      versions.get("paradedb").config,
      versions.get("fts").config,
      versions.get("es").config,
      settings.paradedb_version,
    );
  const paradedb = `ParadeDB v${paradeVersion}`;
  const postgres = `PostgreSQL ${postgresVersion}`;
  const buildData = (backend, name, version, cells) => ({
    generated: new Date().toISOString().slice(0, 10),
    sources: [source],
    competitor: { key: backend, name },
    percentiles,
    run: { warmupSeconds, measuredSeconds, warmupMode: "one-pass" },
    environment: {
      paradedb,
      them: version,
      note: [
        `${paradedb} and ${version} ran the full-text cases against 28.7 million Hacker News rows with rotating pools of 40 queries.`,
        `Each workload had one warmup pass capped at ${warmupSeconds} seconds, followed by ${measuredSeconds}-second measurements at 1, 4, and 8 clients in that order. Latency percentiles require 30 completed queries.`,
        `Local engines used CPUs ${settings.db_cpus}, 8 GiB of memory, and direct backend connections. All queries had a 30-second deadline.`,
      ],
    },
    termExamples: {
      one: "rust",
      two: "rust arc",
      five: "rust arc clone memory safety",
      ten: "rust arc clone memory safety borrow checker ownership lifetime rules",
    },
    cells,
  });
  const captured = [...comparisons.values()];
  const postgresData = buildData(
    "fts",
    "Postgres FTS",
    postgres,
    captured.filter(
      ({ backend, workload }) => backend !== "es" && workload !== "vector",
    ),
  );

  const elasticsearchData = {
    version: elasticsearchVersion,
    source,
    p95Ms: esP95,
  };
  const vectorPath = join(outRoot, "src/lib/homepage-vector-benchmark.json");
  const vectorData = readJson(vectorPath);
  const { latencies } = vector.read(1);
  const recall = readJson(join(root, "paradedb/vector-recall.json"));
  if (
    latencies.length < 30 ||
    recall.probe !== probe ||
    recall.queries !== 100 ||
    recall.neighbors !== 10 ||
    !Number.isFinite(recall.recall) ||
    recall.recall < vectorData.targetRecall ||
    recall.recall > 1
  ) {
    throw new Error(
      "ParadeDB vector run lacks a valid calibrated homepage result",
    );
  }
  vectorData.paradedb = {
    version: paradeVersion,
    p95Ms: percentile(latencies, 95),
    recall: recall.recall,
    probe,
    cpus: 4,
    memoryGiB: 8,
    timedQueries: latencies.length,
    source: `${source} (paradedb/vector)`,
    recallSource: `${source} (paradedb/vector-recall.json)`,
    warmupMode: "one-pass",
    warmupCapSeconds: warmupSeconds,
    measuredSeconds,
  };

  const previousElasticsearch = readJson(
    join(outRoot, elasticsearchComparisonPath),
  );
  const diskBbq = diskBbqBaseline(
    previousElasticsearch,
    vectorData.targetRecall,
  );
  for (const cell of diskBbq.cells) {
    comparisons.set(comparisonKey("vector", cell.load, "es"), cell);
  }
  const elasticsearchComparison = buildData(
    "es",
    "Elasticsearch",
    `Elasticsearch ${elasticsearchVersion}`,
    [
      ...captured.filter(
        ({ backend, workload }) => backend !== "fts" && workload !== "joins",
      ),
      ...diskBbq.cells,
    ],
  );
  elasticsearchComparison.sources.push(...diskBbq.sources);
  Object.assign(elasticsearchComparison.run, {
    vectorProbe: probe,
    vectorVisitPercentage: diskBbq.vectorVisitPercentage,
    vectorRecall: diskBbq.vectorRecall,
  });

  const changes = summaryPath
    ? summarizeChanges(captured, [
        ...previousElasticsearch.cells,
        ...readJson(join(outRoot, postgresComparisonPath)).cells,
      ])
    : [];
  const outputs = [
    [postgresComparisonPath, postgresData, 2],
    ["public/benchmarks/pdb-vs-fts.json", postgresData],
    [elasticsearchComparisonPath, elasticsearchComparison, 2],
    ["public/benchmarks/pdb-vs-es.json", elasticsearchComparison],
    ["src/lib/homepage-elasticsearch-benchmark.json", elasticsearchData, 2],
    ["src/lib/homepage-vector-benchmark.json", vectorData, 2],
  ];
  for (const [file, data, spaces] of outputs) {
    writeFileSync(
      join(outRoot, file),
      JSON.stringify(data, null, spaces) + "\n",
    );
  }
  if (summaryPath) {
    writeFileSync(
      summaryPath,
      [
        `${paradedb} · ${postgres} · Elasticsearch ${elasticsearchVersion}`,
        "",
        ...changes,
        "",
        "<details>",
        "<summary>Full benchmark tables</summary>",
        "",
        ...homepageTable(comparisons, esP95, vectorData),
        "",
        ...comparisonTable(comparisons, "PostgreSQL", "fts", postgresWorkloads),
        "",
        ...comparisonTable(
          comparisons,
          "Elasticsearch",
          "es",
          elasticsearchWorkloads,
        ),
        "",
        `The Elasticsearch vector rows use the published Serverless DiskBBQ baseline (${(diskBbq.vectorRecall * 100).toFixed(1)}% recall).`,
        "",
        "</details>",
        "",
      ].join("\n"),
    );
  }
  console.log(
    `Refreshed ${postgresData.cells.length + elasticsearchComparison.cells.length} comparison cells and homepage measurements for ${paradedb}`,
  );
}

const args = process.argv.slice(2);
if (args.length < 2 || args.length > 3)
  throw new Error(
    "Usage: import-results.mjs <run-directory> <website-checkout> [summary.md]",
  );
refreshWebsiteBenchmarks(args[0], resolve(args[1]), args[2]);
