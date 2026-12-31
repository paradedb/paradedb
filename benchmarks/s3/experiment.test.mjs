import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

const source = (path) =>
  readFileSync(new URL("../../" + path, import.meta.url), "utf8");
const workflows = [
  "queries",
  "benchmarker",
  "benchmarker-hn",
  "benchmarker-cohere",
  "stressgres",
];
const workflow = (name) =>
  source(".github/workflows/benchmark-pg_search-" + name + ".yml");
const api = () => import("./experiment.mjs");

test("manual storage comparisons rebuild and never publish", () => {
  for (const name of workflows) {
    const file = workflow(name);
    assert.match(file, /segment_storage:\n/, name);
    assert.match(file, /options: \[standard, local, s3\]/);
    assert.match(
      file,
      /publish-results:[\s\S]*?if: [^\n]*!inputs.segment_storage/,
    );
    assert.match(file, /uses: \.\/\.github\/actions\/benchmark-segments/);
    if (name.endsWith("-hn") || name.endsWith("-cohere")) {
      assert.match(file, /force_rebuild_index: .*SEGMENT_MODE/);
      assert.match(file, /if: .*SEGMENT_MODE.*needs_snapshot/);
    }
  }
  const so = source(".github/actions/benchmark-queries/action.yml");
  assert.match(so, /CAN_PUBLISH: .*SEGMENT_MODE/);
  assert.match(so, /if .*SEGMENT_MODE.*--force-rebuild/);
  assert.match(so, /cache_hit.*SEGMENT_MODE/);
});

test("all Stack Overflow layouts, native controls and synonym SQL", async () => {
  const { indexes } = await api();
  const root = "benchmarks/datasets/stackoverflow/";
  for (const name of [
    "bm25",
    "vector_by_join_key",
    "vector_by_embedding",
    "vector_unpartitioned",
  ]) {
    const sql = source(root + "indexes/" + name + ".sql");
    assert.equal(indexes(sql, "local"), sql);
    const remote = indexes(sql, "s3");
    assert.equal(remote.match(/s3_profile/g).length, name === "bm25" ? 4 : 3);
    assert.equal(
      remote
        .replaceAll("s3_profile='bench', ", "")
        .replaceAll(" WITH (s3_profile='bench')", ""),
      sql,
    );
    assert.throws(() => indexes(remote, "s3"));
  }
  assert.match(
    indexes(source(root + "after_create_index.sql"), "s3"),
    /bench_synonyms_idx .* WITH \(s3_profile=''bench''\)';/,
  );
  assert.throws(() => indexes("CREATE INDEX i ON t USING gin (body);", "s3"));
});

test("HN heap identity ignores only pull timestamps", (t) => {
  const script = workflow("benchmarker").match(
    /- name: Prepare HN index[\s\S]*?run: \|\n([\s\S]*?)\n +node "\$SEGMENT_SCRIPT" indexes/,
  )[1];
  const root = mkdtempSync(join(tmpdir(), "hn-heap-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const dataset = join(root, "benchmarker/datasets/hackernews");
  mkdirSync(dataset, { recursive: true });
  const manifest = join(dataset, "dataset.yaml");
  const data = join(dataset, "items.csv");
  const checksum = () => {
    execFileSync("bash", ["-c", script], {
      cwd: root,
      env: { PATH: process.env.PATH, SEGMENT_OUTPUT: root },
      stdio: "pipe",
    });
    return JSON.parse(readFileSync(join(root, "heap.json"), "utf8"));
  };
  const original =
    "name: hn\npulled_at: 2026-01-01\nassets_pulled_at: 2026-01-02\n";
  writeFileSync(manifest, original);
  writeFileSync(data, "1,rust\n");
  const expected = checksum();
  for (const date of ["2026-01-01", "2026-01-02"]) {
    writeFileSync(manifest, original.replace(date, "2026-02-01"));
    assert.equal(checksum(), expected);
  }
  writeFileSync(manifest, original.replace("hn", "other"));
  assert.notEqual(checksum(), expected);
  writeFileSync(manifest, original);
  writeFileSync(data, "1,postgres\n");
  assert.notEqual(checksum(), expected);
  rmSync(manifest);
  assert.throws(
    checksum,
    (err) => err.status > 0 && err.stderr.includes("dataset.yaml"),
  );
});

test("HN text plus both vector loaders preserve options", async () => {
  const { indexes, vectorConfig } = await api();
  const text =
    "CREATE INDEX hn_items_idx ON hn_items\nUSING bm25 (id, title, (by::pdb.literal))\nWITH (key_field='id');";
  assert.equal(
    indexes(text, "s3"),
    text.replace("key_field", "s3_profile='bench', key_field"),
  );
  const yaml =
    '    with_options: "target_segment_count = 8, vector_router_quantization = true"';
  assert.equal(
    vectorConfig(yaml, "s3"),
    yaml.replace('true"', "true, s3_profile='bench'\""),
  );
  assert.equal(vectorConfig(yaml, "local"), yaml);
  assert.throws(() => vectorConfig("", "s3"));
});

test("Stressgres covers each server, including both subscribers, before teardown", async () => {
  const { suite } = await api();
  let count = 0;
  const names = [
    ...workflow("stressgres").matchAll(/^ +\- ([\w-]+\.toml)$/gm),
  ].map((m) => m[1]);
  assert.equal(names.length, 8);
  for (const name of names) {
    const sql = source("stressgres/suites/" + name);
    const result = suite(sql, "s3", "experiment/a", "/tmp/bench");
    count += result.text.match(/s3_profile='bench'/g).length;
    assert.match(result.text, /pdb.s3_storage/);
    assert.match(result.text, /shared_preload_libraries|paradedb.s3_profiles/);
    if (name.includes("multi-subscriber")) {
      assert.match(result.text, /experiment\/a\/SubscriberA/);
      assert.match(result.text, /experiment\/a\/SubscriberB/);
      assert.equal(result.servers.length, 2);
      assert.equal(result.text.match(/wal_level=replica/g).length, 2);
    }
    assert.equal(
      suite(sql, "local", "experiment/a", "/tmp/bench").text.includes(
        "s3_profile=",
      ),
      false,
    );
  }
  assert.equal(count, 13);
});

test("placement requires every index, remote bytes, evidence of cold transfer and repeat hits", async () => {
  const { validate } = await api();
  const meta = {
    indexes: [
      { name: "i", profile: "bench" },
      { name: "j", profile: "bench" },
    ],
    active_bytes: 1,
  };
  const cold = { requests: 1, bytes: 5, hits: 0 },
    warm = { requests: 0, bytes: 0, hits: 1 };
  validate("s3", meta, cold, warm);
  for (const bad of [
    { ...meta, indexes: [] },
    { ...meta, indexes: [meta.indexes[0], { name: "j", profile: null }] },
    { ...meta, active_bytes: 0 },
  ])
    assert.throws(() => validate("s3", bad, cold, warm));
  assert.throws(() => validate("s3", meta, warm, warm));
  assert.throws(() => validate("s3", meta, cold, cold));
  assert.throws(() => validate("local", meta, cold, warm));
  assert.throws(() => validate("invalid", meta, cold, warm));
});

test("compare only matching successful results and achieved recall", async () => {
  const { compare } = await api();
  const sample = {
    key: "hn/R95",
    value: 10,
    recall: 0.96,
    target: 0.95,
    errors: 0,
    samples: 100,
  };
  assert.equal(compare(sample, { ...sample, value: 12 }).delta, 20);
  for (const change of [
    { recall: 0.94 },
    { recall: null },
    { samples: 0 },
    { samples: 99 },
    { value: NaN },
    { errors: 1 },
    { key: "hn/R99" },
  ])
    assert.equal(compare(sample, { ...sample, ...change }).delta, null);
  assert.equal(compare(sample, undefined).delta, null);
});

test("compare wall-clock rates regardless of completed samples but require matching recall and duration", async () => {
  const { dashboardMetrics, queryMetrics, stressMetrics } =
    await import("./report.mjs");
  const { compare } = await api();
  const fixture = {
    meta: { measurement_seconds: 10 },
    runs: {
      one: {
        queries: {
          search: {
            query: "SELECT 1",
            latencies: [1, 2, 3],
            timestamps: [1001, 1002, 1003],
            hitCounts: [1, 1, 1],
          },
        },
      },
    },
  };
  const point = { reached: true, recall: 0.97, target: 0.95, probe: 12 };
  const samples = dashboardMetrics("hn", fixture, point);
  const qps = samples.find((m) => m.key.endsWith("QPS"));
  assert.equal(qps.value, 0.3);
  assert.equal(qps.probe, 12);
  assert.equal(samples.find((m) => m.key.endsWith("p50")).value, 2);
  assert.throws(() =>
    dashboardMetrics("hn", { runs: { a: { queries: [] } } }, point),
  );
  const rows = queryMetrics([
    {
      name: "q",
      value: 2,
      unit: "mean ms",
      extra: "n=10; p50=1.25; timed_out=true; query=foo",
      answer: "a".repeat(64),
    },
  ]);
  assert.equal(rows[0].errors, 1);
  assert.equal(rows[0].samples, 10);
  assert.equal(compare(rows[0], rows[0]).delta, null);
  const metrics = stressMetrics(
    'job_title,server_name,metric_name,min,avg,median,max,count\n"read,one",a,tps,1,2,3,4,5\n',
  );
  assert.equal(metrics[0].value, 3);
  assert.match(metrics[0].key, /read,one.*a.*tps/);
  assert.throws(() => stressMetrics(""));
});

test("snapshot, run status and results must agree before comparing", async () => {
  const { pair } = await import("./report.mjs");
  const a = {
    sha: "abc",
    workload: "hn",
    mode: "local",
    heaps: ["h"],
    ids: ["10"],
    ok: true,
    metrics: [],
  };
  const b = { ...a, mode: "s3" };
  assert.deepEqual(pair(a, b), []);
  for (const change of [
    { sha: "def" },
    { workload: "cohere" },
    { heaps: [] },
    { ids: [] },
    { mode: "local" },
    { ok: false },
  ])
    assert.throws(() => pair(a, { ...b, ...change }));
});

test("use the unmodified Stressgres workflow workload in the S3 prefix", async () => {
  const { suite } = await api();
  const input = source("stressgres/suites/wide-table.toml");
  const prefix = "s3-segments/100/1/stressgres-wide-table.toml/unique";
  const { text } = suite(input, "s3", prefix, "/tmp/tmp.dir");
  assert(text.includes(prefix + "/Primary"));
  for (const bad of ["/", "", "..", "s3-segments/../datasets", "a//b"]) {
    assert.throws(() => suite(input, "s3", bad, "/tmp/tmp.dir"));
  }
});

test("duration, fixture revision and missed target accounting", async () => {
  const { compare } = await api();
  const { pair, omitted } = await import("./report.mjs");
  const rate = {
    key: "query QPS",
    value: 10,
    samples: 100,
    seconds: 10,
    errors: 0,
  };
  assert.equal(compare(rate, { ...rate, value: 5, seconds: 20 }).delta, null);
  assert.equal(compare(rate, { ...rate, value: 12, samples: 120 }).delta, 20);
  const fixture = {
    mode: "local",
    sha: "abc",
    ok: true,
    workload: "hn",
    inputs: { pg: 19, query: "q", pdbench: "a" },
    metrics: [],
  };
  for (const diff of [{ pg: 18 }, { query: "x" }, { pdbench: "b" }]) {
    assert.throws(() =>
      pair(fixture, {
        ...fixture,
        mode: "s3",
        inputs: { ...fixture.inputs, ...diff },
      }),
    );
  }
  const gaps = omitted(
    "| `a` | No ground truth for this heap and SQL | — | — |\n| `q@r95` | Not reached | — | — |\n| `b@r90` | 2 | 98% | 1 ms |",
  );
  assert.equal(gaps.length, 2);
  assert.equal(compare(gaps[0], gaps[0]).delta, null);
});

test("the pdbench search profile matches the loader for HN and Cohere", async () => {
  const { searchConfig } = await api();
  for (const path of ["hn/28m", "cohere/1m", "cohere/10m"]) {
    const text = source("benchmarks/" + path + ".toml");
    assert.equal(searchConfig(text, "local"), text);
    assert.equal(
      searchConfig(text, "s3"),
      text.replace("[index]", '[index]\ns3_profile = "bench"'),
    );
  }
});

test("the composite action assumes the benchmark write role", async () => {
  const action = source(".github/actions/benchmark-segments/action.yml");
  assert.match(
    action,
    /role-to-assume: arn:aws:iam::858265286872:role[/]paradedb-benchmark-write$/m,
  );
  const bucket = "paradedb-benchmark-segments";
  const arn = "arn:aws:s3:::" + bucket;
  const preflight = source("benchmarks/s3/preflight.sh");
  assert.equal(preflight.match(/^bucket=(.+)$/m)[1], bucket);
  const checks = [
    ...preflight.matchAll(/^aws s3api (\S+) --bucket "\$bucket"/gm),
  ].map(([, command]) => command);
  assert.deepEqual(checks, [
    "get-bucket-versioning",
    "get-public-access-block",
    "get-bucket-encryption",
  ]);
  assert(
    action.includes(
      'prefix="s3-segments/$GITHUB_RUN_ID/$GITHUB_RUN_ATTEMPT/$WORKLOAD/$(cat /proc/sys/kernel/random/uuid)"',
    ),
  );
  assert(action.includes('echo "SEGMENT_PREFIX=$prefix"'));
  const prefix = "s3-segments/123/1/stressgres-wide-table.toml/unique";
  const policy = action
    .split("inline-session-policy: >-")[1]
    .split("\n\n")[0]
    .replaceAll("${{ env.SEGMENT_PREFIX }}", prefix);
  const { Statement } = JSON.parse(policy);
  assert.deepEqual(
    Statement.map((s) => s.Resource),
    [arn, arn, arn + "/" + prefix + "/*"],
  );
  const [bucketChecks, listing, objects] = Statement;
  assert.deepEqual(bucketChecks.Action, [
    "s3:GetBucketVersioning",
    "s3:GetBucketPublicAccessBlock",
    "s3:GetEncryptionConfiguration",
  ]);
  assert.equal(listing.Action, "s3:ListBucketVersions");
  assert.equal(listing.Condition.StringLike["s3:prefix"], prefix + "/*");
  assert(objects.Action.includes("s3:PutObject"));
  const { suite } = await api();
  const { text } = suite(
    source("stressgres/suites/wide-table.toml"),
    "s3",
    prefix,
    "/tmp/bench",
  );
  const config = JSON.parse(
    text.match(/^postgresql_conf = \{ Custom = (.+) \}$/m)[1],
  );
  const profiles = JSON.parse(config.match(/^paradedb\.s3_profiles=(.+)$/m)[1]);
  assert.equal(profiles.bench.bucket, bucket);
  assert.equal(profiles.bench.prefix, prefix + "/Primary");
});

test("Stressgres replication lag uses a quoted multiline job title", async () => {
  const { stressMetrics } = await import("./report.mjs");
  const title =
    'SELECT\n  pid,\n  replay_lsn AS "lag"\nFROM pg_stat_replication;';
  const rows = stressMetrics(
    [
      "job_title,server_name,metric_name,min,avg,median,max,count",
      '"' +
        title.replaceAll('"', '""') +
        '",Publisher,replication_lag:MB,0,1,0,13,42',
      "Index Size Info,Subscriber,segment_count,2,8,9,18,42",
    ].join("\r\n"),
  );
  assert.equal(rows.length, 2);
  assert.equal(rows[0].key, title + " Publisher median replication_lag:MB");
  assert.equal(rows[0].value, 0);
  assert.equal(rows[1].value, 9);
  assert.throws(() =>
    stressMetrics(
      'job_title,server_name,metric_name,min,avg,median,max,count\n"unfinished,a,tps,1,2,3,4,5',
    ),
  );
});

test("dashboard rates require the same query IDs and SQL with valid samples", async () => {
  const { dashboardMetrics } = await import("./report.mjs");
  const { compare } = await api();
  const one = {
    query: "SELECT 1",
    latencies: [2],
    timestamps: [12],
    hitCounts: [1],
  };
  const two = { ...one, query: "SELECT 2", latencies: [10] };
  const metrics = (queries) =>
    dashboardMetrics("topk", {
      meta: { measurement_seconds: 1 },
      runs: { run: { queries } },
    });
  const rates = metrics({ one, two }).filter((m) => m.key.endsWith("QPS"));
  assert.throws(() => metrics([one]));
  assert.throws(() => metrics({ one: { ...one, query: undefined } }));
  assert.throws(() => metrics({ one: { ...one, hitCounts: undefined } }));
  assert.equal(rates.length, 2);
  assert.deepEqual(
    rates.map((m) => m.value),
    [1, 1],
  );
  assert.equal(compare(rates[0], metrics({ other: one })[0]).delta, null);
  assert.equal(compare(rates[0], metrics({ one: two })[0]).delta, null);
  for (const change of [
    { latencies: [], timestamps: [], hitCounts: [] },
    { latencies: [-1] },
    { timestamps: [NaN] },
    { hitCounts: [] },
    { hitCounts: [-1] },
    { query: "" },
  ])
    assert.throws(() => metrics({ one, two: { ...two, ...change } }));
});

test("vector scans without pushdown count as omissions", async () => {
  const { omitted } = await import("./report.mjs");
  assert.equal(omitted("| `v` | No vector pushdown | — | — |")[0]?.errors, 1);
});

test("Stack Overflow comparisons require matching query results including aggregates", async () => {
  const { queryMetrics } = await import("./report.mjs");
  const { compare } = await api();
  const row = (answer, sql = "SELECT count(*) FROM posts") =>
    queryMetrics([
      {
        name: "join_aggregate_count",
        unit: "mean ms",
        value: 2,
        extra: "n=10; p50=2; query=" + sql,
        answer,
      },
    ])[0];
  const digest = "a".repeat(64);
  assert.equal(compare(row(digest), row(digest)).delta, 0);
  assert.equal(compare(row(digest), row("b".repeat(64))).delta, null);
  assert.equal(compare(row(), row()).delta, null);
  assert.equal(compare(row(digest), row(digest, "SELECT 1")).delta, null);
});

test("HN comparisons require answers for every term even when probe IDs match", async () => {
  const { pair } = await import("./report.mjs");
  const a = {
    sha: "abc",
    workload: "hn-text",
    mode: "local",
    ok: true,
    ids: ["10"],
    metrics: [{ key: "topk QPS", value: 2, samples: 4, errors: 0 }],
    answers: [{ term: "rust", ids: ["12"] }],
  };
  const b = { ...a, mode: "s3" };
  assert.equal(pair(a, b)[0].delta, 0);
  assert.throws(() =>
    pair(a, { ...b, answers: [{ term: "rust", ids: ["11"] }] }),
  );
  for (const answers of [undefined, []])
    assert.throws(() => pair({ ...a, answers }, { ...b, answers }));
});

test("HN timed hits must be possible for the replayed query", async (t) => {
  const { load } = await import("./report.mjs");
  const root = mkdtempSync(join(tmpdir(), "hn-dashboard-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "results"));
  const write = (file, value) =>
    writeFileSync(join(root, file), JSON.stringify(value));
  write("run.json", { mode: "local", workload: "hn-text" });
  const name = "hn_items_idx";
  const io = { requests: 0, bytes: 0, hits: 0 };
  write("placement.json", {
    meta: {
      indexes: [{ name, root: name, tbl: "hn_items", profile: null }],
      active_bytes: 0,
    },
    scans: [{ name, ids: "1", cold: io, warm: io }],
  });
  const query =
    "SELECT * FROM hn_items WHERE text ||| $1 ORDER BY pdb.score(id) DESC LIMIT 10";
  write("topk.answers.json", [
    {
      run: "hn",
      id: "paradedb_single",
      query,
      terms: ["a", "b"],
      ids: [["1"], ["2", "3", "4"]],
    },
    { run: "hn", id: "paradedb_two", query, terms: ["a b"], ids: [["1", "2"]] },
  ]);
  const sample = { query, latencies: [1, 2], timestamps: [10, 20] };
  const read = (hitCounts) => {
    write("results/topk.json", {
      runs: {
        hn: {
          queries: {
            paradedb_single: { ...sample, hitCounts },
            paradedb_two: { ...sample, hitCounts: [2, 2] },
          },
        },
      },
    });
    return load(root);
  };
  assert.equal(read([3, 1]).answers.length, 2);
  for (const hits of [0, 2, 4])
    assert.throws(() => read([1, hits]), /hit count/i);
});

test("Stressgres operations count completed work separately from CSV polls", async () => {
  const { stressMetrics } = await import("./report.mjs");
  const csv =
    "job_title,server_name,metric_name,min,avg,median,max,count\nread,a,tps,1,2,3,4,100";
  const job = { job_title: "read", server_name: "a", completed: 8, elapsed: 2 };
  const values = stressMetrics(csv, [job]);
  const rate = values.find((m) => m.key === "read a ops/s");
  assert.equal(rate?.value, 4);
  assert.equal(rate.samples, 8);
  assert.equal(rate.elapsed, 2);
  assert.equal(values.find((m) => m.key.endsWith("median tps")).samples, 100);
  for (const bad of [
    [],
    [{ ...job, completed: 0 }],
    [{ ...job, elapsed: 0 }],
    [{ ...job, server_name: "b" }],
  ])
    assert.throws(() => stressMetrics(csv, bad));
});

test("dashboard samples must match the vector operating point", async () => {
  const { dashboardMetrics } = await import("./report.mjs");
  const point = {
    reached: true,
    sql: "SELECT id FROM v LIMIT 2",
    neighbors: 2,
    require_full_neighbors: true,
  };
  const query = {
    query: point.sql,
    latencies: [2],
    timestamps: [12],
    hitCounts: [2],
  };
  const metrics = (q) =>
    dashboardMetrics(
      "neighbors",
      { runs: { run: { queries: { search: q } } } },
      point,
    );
  assert.equal(metrics(query).length, 4);
  assert.throws(() => metrics({ ...query, query: "SELECT 1" }));
  assert.throws(() => metrics({ ...query, hitCounts: [1] }));
});

test("expected placements include all search indexes and partition leaves", async () => {
  const { workloadTargets } = await api();
  assert.deepEqual(workloadTargets("stressgres-partitioned-table.toml"), {
    Primary: [
      "documents_idx/documents_high",
      "documents_idx/documents_low",
      "tenants_idx/tenants",
    ],
  });
  for (const layout of [
    "bm25",
    "vector_by_join_key",
    "vector_by_embedding",
    "vector_unpartitioned",
  ]) {
    const expected = workloadTargets("stackoverflow-" + layout);
    assert(expected.includes("bench_synonyms_idx/bench_synonyms"));
    assert.equal(expected.length, layout === "bm25" ? 5 : 4);
  }
});
