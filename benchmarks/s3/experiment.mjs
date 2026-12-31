import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const bucket = "paradedb-benchmark-segments";
const region = "us-east-1";
const cache = "8GB";
const scratch = "512GB";
const profile = "bench";
const synonymIndex = "bench_synonyms_idx";
const synonymProfile = "bench_synonyms";
const create =
  /CREATE INDEX (\w+) ON (\w+)\s+USING (?:bm25|paradedb)\s*\([^;]+?\)(?='?;)/gi;

function remote(mode) {
  assert(["s3", "local"].includes(mode), "Expected local or s3");
  return mode === "s3";
}

// Only the checked-in benchmark fixtures and the pinned HN loader use this syntax.
export function indexes(
  text,
  mode,
  { allSegments = false, storage = profile } = {},
) {
  assert(!/s3_profile\s*=/i.test(text), "Unexpected existing storage option");
  assert(text.match(create), "No ParadeDB indexes in fixture");
  if (!remote(mode)) return text;
  return text.replace(create, (ddl, name) => {
    const quote = name === synonymIndex ? "''" : "'";
    const option =
      "s3_profile=" +
      quote +
      storage +
      quote +
      (allSegments ? ", s3_min_segment_size=0" : "");
    const withClause = /\)\s+WITH\s*\(/i;
    return withClause.test(ddl)
      ? ddl.replace(withClause, "$&" + option + ", ")
      : ddl + " WITH (" + option + ")";
  });
}

export function vectorConfig(text, mode) {
  const options = /^ +with_options: "[^"\n]+"$/gm;
  assert.equal(
    text.match(options)?.length,
    1,
    "Expected one pdbench with_options field",
  );
  assert(!text.includes("s3_profile"));
  return remote(mode)
    ? text.replace(
        options,
        (line) => line.slice(0, -1) + ", s3_profile='bench'\"",
      )
    : text;
}

export function searchConfig(text, mode) {
  assert.equal(text.match(/^\[index\]$/gm)?.length, 1);
  assert(!text.includes("s3_profile"));
  return remote(mode)
    ? text.replace("[index]", '[index]\ns3_profile = "bench"')
    : text;
}

function settings(prefix, dir, synonyms = false) {
  assert(prefix.split("/").every((part) => /^[\w-][\w.-]*$/.test(part)));
  assert(/^[\w./-]+$/.test(dir));
  const profiles = { bench: { bucket, region, prefix } };
  if (synonyms) {
    profiles.bench.prefix += "/data";
    profiles[synonymProfile] = { bucket, region, prefix: prefix + "/synonyms" };
  }
  return {
    "paradedb.s3_profiles": JSON.stringify(profiles),
    "paradedb.s3_cache_dir": dir,
    "paradedb.s3_cache_size": cache,
    "paradedb.s3_scratch_size": scratch,
  };
}

function targets(sql) {
  const partitions = [
    ...sql.matchAll(/CREATE TABLE (\w+) PARTITION OF (\w+)/gi),
  ];
  return [...sql.matchAll(create)]
    .flatMap(([, index, table]) => {
      const leaves = partitions
        .filter(([, , root]) => root === table)
        .map(([, name]) => name);
      return (leaves.length ? leaves : [table]).map(
        (name) => index + "/" + name,
      );
    })
    .sort();
}

function serverSections(input) {
  return input.split(/(?=^\[\[server\]\]$)/m).map((section) => {
    if (!section.match(create)) return { section };
    const name = section.match(/^name = "(\w+)"$/m)?.[1];
    assert(name);
    return { section, name };
  });
}

function serverTargets(sections) {
  const expected = {};
  for (const { section, name } of sections) {
    if (!name) continue;
    assert(!Object.hasOwn(expected, name));
    expected[name] = targets(section);
  }
  assert(Object.keys(expected).length);
  return expected;
}

export function workloadTargets(workload) {
  const stress = workload.match(/^stressgres-([\w-]+\.toml)$/)?.[1];
  if (stress) {
    const file = new URL("../../stressgres/suites/" + stress, import.meta.url);
    return serverTargets(serverSections(readFileSync(file, "utf8")));
  }
  if (workload === "hn-text") return ["hn_items_idx/hn_items"];
  if (workload === "hn-28m") return ["hn_items_bm25_idx/hn_items"];
  if (/^cohere-(1m|10m)$/.test(workload))
    return ["cohere_wiki_bm25_idx/cohere_wiki"];
  const layout = workload.match(/^stackoverflow-(\w+)$/)?.[1];
  assert(layout, "Unknown index targets for " + workload);
  const fixture = (name) =>
    readFileSync(
      new URL("../datasets/stackoverflow/" + name + ".sql", import.meta.url),
      "utf8",
    );
  return targets(
    fixture("indexes/" + layout) + "\n" + fixture("after_create_index"),
  );
}

const statementGroup = (phase) => `coalesce(plan->0->'${phase}', (
  SELECT jsonb_object_agg(key, total) FROM (
    SELECT key, sum(value::numeric) AS total
    FROM jsonb_path_query(plan->0->'Plan', 'strict $.**') AS nodes(node),
         jsonb_each(node->'${phase}')
    GROUP BY key
  ) totals))`;

const stressProbe = `CREATE FUNCTION pg_temp.check_index(tbl regclass, col name, idx name)
RETURNS jsonb LANGUAGE plpgsql SET enable_seqscan = off SET max_parallel_workers_per_gather = 0 AS $probe$
DECLARE plan jsonb;
BEGIN
  EXECUTE format('EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) SELECT %1$I FROM %2$s WHERE %1$I @@@ pdb.all() ORDER BY %1$I LIMIT 10', col, tbl) INTO plan;
  IF NOT jsonb_path_exists(plan, '$.** ? (@.Index == $idx && @."Actual Rows" > 0)', jsonb_build_object('idx',idx)) THEN
    RAISE EXCEPTION 'No executed scan on index %', idx;
  END IF;
  RETURN jsonb_build_object(
    'planning', ${statementGroup("S3 Planning")},
    'other', ${statementGroup("S3 Execution")},
    'execution', jsonb_path_query_first(plan, '$.** ? (@.Index == $idx && @."Actual Rows" > 0).S3', jsonb_build_object('idx',idx)));
END $probe$;`;

function metadata(mode, { synonyms = false, stress = false } = {}) {
  const usage = !remote(mode)
    ? "SELECT 0 AS active_bytes, 0 AS unreferenced_bytes, 0 AS synonym_bytes"
    : synonyms
      ? `SELECT b.active_bytes + s.active_bytes AS active_bytes,
        b.unreferenced_bytes + s.unreferenced_bytes AS unreferenced_bytes,
        s.active_bytes AS synonym_bytes
      FROM pdb.s3_storage('bench') b, pdb.s3_storage('${synonymProfile}') s`
      : "SELECT active_bytes, unreferenced_bytes, 0 AS synonym_bytes FROM pdb.s3_storage('bench')";
  return `WITH usage AS MATERIALIZED (${usage}), physical AS (
    SELECT c.relname AS name, i.indrelid::regclass::text AS tbl, a.attname AS key,
           coalesce(pg_partition_root(c.oid), c.oid::regclass)::text AS root,
           ${stress && remote(mode) ? "pg_temp.check_index(i.indrelid, a.attname, c.relname) AS io," : ""}
           pg_relation_size(c.oid) AS bytes,
           (SELECT option_value FROM pg_options_to_table(c.reloptions)
            WHERE option_name='s3_profile') AS profile
    FROM pg_index i JOIN pg_class c ON c.oid=i.indexrelid
    JOIN pg_am am ON am.oid=c.relam
    LEFT JOIN pg_attribute a ON a.attrelid=i.indrelid AND a.attnum=i.indkey[0]
    WHERE am.amname IN ('bm25','paradedb') AND c.relkind='i' AND i.indisvalid
  ) SELECT jsonb_build_object(
    'indexes', jsonb_agg(physical ORDER BY name),
    'local_bytes', sum(bytes),
    'active_bytes', (SELECT active_bytes FROM usage),
    'synonym_bytes', (SELECT synonym_bytes FROM usage),
    'unreferenced_bytes', (SELECT unreferenced_bytes FROM usage)
  ) FROM physical`;
}

export function suite(input, mode, prefix, dir, { allSegments = true } = {}) {
  const sections = serverSections(input);
  const expected = serverTargets(sections);
  assert(/^[\w./-]+$/.test(dir) && dir.startsWith("/"));
  const text = sections
    .map(({ section, name }) => {
      if (!name) return section;
      let sql = indexes(section, mode, { allSegments });
      if (remote(mode)) {
        const role = section.match(/^postgresql_conf = "(\w+)"$/m)?.[1];
        assert(!role || role === "Subscriber");
        const config = settings(prefix + "/" + name, dir + "/cache-" + name);
        const lines = Object.entries(config).map(
          ([key, value]) => key + "=" + value,
        );
        if (role) lines.unshift("wal_level=replica", "max_wal_senders=4");
        sql = sql.replace(
          /\[server.style.Automatic\](?:\npostgresql_conf = "Subscriber")?/,
          "[server.style.Automatic]\npostgresql_conf = { Custom = " +
            JSON.stringify(lines.join("\n")) +
            " }",
        );
      }
      const record =
        (remote(mode) ? stressProbe + "\n" : "") +
        "COPY (" +
        metadata(mode, { stress: true }) +
        ") TO '" +
        dir +
        "/" +
        name +
        ".json';";
      const teardown = /(\[server.teardown\]\nsql = )("""\n|"")/;
      assert(teardown.test(sql));
      return sql.replace(
        teardown,
        (_, start, delimiter) =>
          start + '"""\n' + record + "\n" + (delimiter === '""' ? '"""' : ""),
      );
    })
    .join("");
  return { text, servers: Object.keys(expected), expected };
}

export function placement(mode, meta, expected, stress = false) {
  const s3 = remote(mode);
  assert(meta.indexes?.length, "Unexpected storage on one or more indexes");
  if (expected)
    assert.deepEqual(
      meta.indexes.map((i) => i.root + "/" + i.tbl).sort(),
      expected,
      "Unexpected index set",
    );
  for (const i of meta.indexes) {
    const synonym = i.name === synonymIndex;
    assert.equal(
      i.profile,
      s3 ? (synonym ? synonymProfile : profile) : null,
      "Unexpected storage on index " + i.name,
    );
    if (s3 && synonym)
      assert(meta.synonym_bytes > 0, "Missing remote synonym index");
    if (stress && s3) {
      assert(
        [i.io?.planning, i.io?.execution, i.io?.other, i.io].some(
          (io) =>
            io?.["Cache Hits"] > 0 ||
            (io?.["Range Requests"] > 0 && io?.["Bytes Downloaded"] > 0),
        ),
        "No S3 reads on index " + i.name,
      );
    }
  }
  assert(
    s3 ? meta.active_bytes > 0 : meta.active_bytes === 0,
    "Missing or unexpected remote versions",
  );
}

export function validate(mode, meta, cold, warm) {
  placement(mode, meta);
  if (remote(mode)) {
    assert(cold.requests > 0 && cold.bytes > 0, "No cold S3 reads");
    assert(warm.hits > 0, "No S3 hits on repeat");
  } else {
    for (const probe of [cold, warm])
      assert(probe.requests === 0 && probe.bytes === 0 && probe.hits === 0);
  }
}

export function compare(local, s3) {
  const valid =
    local &&
    s3 &&
    local.key === s3.key &&
    local.query === s3.query &&
    local.answer === s3.answer &&
    (local.seconds !== undefined || s3.seconds !== undefined
      ? local.seconds > 0 && local.seconds === s3.seconds
      : (local.aggregate && s3.aggregate) || local.samples === s3.samples) &&
    local.value > 0 &&
    local.target === s3.target &&
    [local, s3].every(
      (r) =>
        Number.isSafeInteger(r.samples) &&
        r.samples > 0 &&
        r.errors === 0 &&
        Number.isFinite(r.value) &&
        r.value >= 0 &&
        (r.target === undefined ||
          (Number.isFinite(r.recall) && r.recall >= r.target)),
    );
  return {
    local,
    s3,
    delta: valid ? ((s3.value - local.value) * 100) / local.value : null,
    difference:
      local?.answer && s3?.answer && local.answer !== s3.answer
        ? difference(local.replay, s3.replay)
        : undefined,
  };
}

function difference(a, b) {
  if (!a || !b) return undefined;
  const changed = (key) =>
    a[key] == null || b[key] == null ? null : a[key] !== b[key];
  const idsChanged = changed("ids");
  const projectionChanged = (key) =>
    idsChanged === false && changed("id_" + key) ? true : changed(key);
  const controlA = a.supplemental?.sequence;
  const controlB = b.supplemental?.sequence;
  return {
    order_only: a.multiset === b.multiset && a.sequence !== b.sequence,
    duplicates_only: a.distinct === b.distinct && a.multiset !== b.multiset,
    ids_changed: idsChanged,
    id_sequence_changed: changed("id_sequence"),
    scores_changed: projectionChanged("scores"),
    values_changed: projectionChanged("values"),
    associations_changed:
      changed("multiset") === true &&
      ["ids", "scores", "values", "id_scores", "id_values"].every(
        (key) => changed(key) === false,
      ),
    supplemental_match: controlA && controlB ? controlA === controlB : null,
  };
}

export function probeEvidence(name, plan) {
  const nodes = [plan.Plan];
  for (const node of nodes) nodes.push(...(node.Plans ?? []));
  const scan = nodes.find((n) => n.Index === name && n["Actual Rows"] > 0);
  assert(scan, "No executed scan on " + name);
  const phase = (ms, sources) => {
    const sum = (key) =>
      sources.reduce((total, io) => total + (io?.[key] ?? 0), 0);
    return {
      ms,
      requests: sum("Range Requests"),
      bytes: sum("Bytes Downloaded"),
      hits: sum("Cache Hits"),
      verified: sum("Bytes Verified"),
      footer_decodes: sum("Footer Decodes"),
    };
  };
  const groups = (key) =>
    plan[key] ? [plan[key]] : nodes.map((node) => node[key]);
  const planning = phase(plan["Planning Time"], groups("S3 Planning"));
  const execution = phase(plan["Execution Time"], [
    scan.S3,
    ...groups("S3 Execution"),
  ]);
  const totals = {};
  for (const key of Object.keys(planning))
    totals[key] = planning[key] + execution[key];
  return { ...totals, planning, execution, plan };
}

function query(sql) {
  const [command, ...args] =
    process.env.SEGMENT_DOCKER === "true"
      ? ["docker", "exec", "-i", "paradedb", "psql"]
      : ["psql"];
  return execFileSync(
    command,
    [
      ...args,
      "-XqAt",
      "-d",
      process.env.BENCH_URL,
      "-v",
      "ON_ERROR_STOP=1",
      "-f",
      "-",
    ],
    {
      input: sql,
      encoding: "utf8",
      stdio: ["pipe", "pipe", "inherit"],
    },
  ).trim();
}

function probe(mode, meta, expected) {
  placement(mode, meta, expected);
  const results = [];
  for (const { name, tbl, key } of meta.indexes) {
    if (name === synonymIndex) continue;
    const expression = name === "cohere_wiki_bm25_idx" && tbl === "cohere_wiki";
    const field = expression ? "text" : key;
    const id = expression ? "_id" : key;
    assert(/^[\w.]+$/.test(tbl) && field && /^\w+$/.test(field));
    const reference = `SELECT ${id} FROM ${tbl} ORDER BY ${id} LIMIT 10;`;
    const sql = reference.replace(
      " ORDER BY ",
      ` WHERE ${field} @@@ pdb.all() ORDER BY `,
    );
    const execute = () => {
      const start = performance.now();
      const output = query(
        "SET enable_seqscan=off; SET max_parallel_workers_per_gather=0; EXPLAIN (ANALYZE,BUFFERS,FORMAT JSON) " +
          sql,
      );
      const client_ms = performance.now() - start;
      return { ...probeEvidence(name, JSON.parse(output)[0]), client_ms };
    };
    const cold = execute(),
      warm = execute();
    validate(mode, meta, cold, warm);
    const ids = query(
      "SET enable_seqscan=off; SET max_parallel_workers_per_gather=0; " + sql,
    );
    assert(ids, "Missing probe IDs on " + name);
    assert.equal(ids, query(reference));
    results.push({ name, cold, warm, ids });
  }
  assert(results.length);
  return results;
}

const hnSQL = (tieBreaker = "") =>
  `SELECT * FROM hn_items WHERE text ||| $1 ORDER BY pdb.score(id) DESC${tieBreaker} LIMIT 10`;
const termFiles = {
  paradedb_single: "search_terms_1.json",
  paradedb_two: "search_terms_2.json",
  paradedb_three: "search_terms_3.json",
};

export function hnQueries(data) {
  return Object.entries(data.runs).flatMap(([run, record]) =>
    Object.entries(record.queries).map(([id, q]) => {
      assert(
        Object.hasOwn(termFiles, id) &&
          q.query.trim().replace(/\s+/g, " ") === hnSQL(),
        "Unknown HN query " + id,
      );
      return { run, id, query: q.query };
    }),
  );
}

function hnResults(file, dir) {
  const queries = hnQueries(JSON.parse(readFileSync(file)));
  assert(queries.length);
  return queries.map((q) => {
    const terms = JSON.parse(readFileSync(resolve(dir, termFiles[q.id])));
    assert(
      Array.isArray(terms) &&
        terms.length &&
        terms.every((term) => typeof term === "string" && term.trim()),
    );
    const statements = terms.map(
      (term) => "EXECUTE topk('" + term.replaceAll("'", "''") + "');",
    );
    const ids = query(
      "SET standard_conforming_strings=on; PREPARE topk(text) AS SELECT json_agg(t.id::text) FROM (" +
        hnSQL(", id") +
        ") t;\n" +
        statements.join("\n"),
    )
      .split("\n")
      .map((line) => JSON.parse(line));
    assert(
      ids.length === terms.length && ids.every((rows) => rows?.length),
      "Missing HN results",
    );
    return { ...q, terms, ids };
  });
}

function main([command, file, dir]) {
  const {
    SEGMENT_MODE: mode,
    SEGMENT_PREFIX: prefix,
    SEGMENT_OUTPUT: output,
    SEGMENT_WORKLOAD: workload,
  } = process.env;
  const synonyms = workload?.startsWith("stackoverflow-");
  remote(mode);
  const change = (path, fn) =>
    writeFileSync(path, fn(readFileSync(path, "utf8"), mode));
  switch (command) {
    case "hn-results":
      return writeFileSync(
        resolve(output, basename(file, ".json") + ".answers.json"),
        JSON.stringify(hnResults(file, dir), null, 2),
      );
    case "indexes":
      return change(file, (text, mode) =>
        indexes(
          text,
          mode,
          basename(file) === "after_create_index.sql"
            ? { allSegments: true, storage: synonymProfile }
            : {},
        ),
      );
    case "vector":
      return change(file, vectorConfig);
    case "search":
      return change(file, searchConfig);
    case "config":
      if (remote(mode))
        for (const [key, value] of Object.entries(
          settings(prefix, file, synonyms),
        ))
          query("ALTER SYSTEM SET " + key + " = '" + value + "';");
      return;
    case "probe": {
      const meta = JSON.parse(query(metadata(mode, { synonyms })));
      const scans = probe(mode, meta, workload && workloadTargets(workload));
      return writeFileSync(
        output + "/placement.json",
        JSON.stringify({ meta, scans }, null, 2),
      );
    }
    case "suite-default":
    case "suite": {
      if (command === "suite-default")
        assert(mode === "s3" && basename(file) === "background-merge.toml");
      const { text, servers, expected } = suite(
        readFileSync(file, "utf8"),
        mode,
        prefix,
        dir,
        { allSegments: command === "suite" },
      );
      if (remote(mode))
        for (const server of servers)
          mkdirSync(dir + "/cache-" + server, { mode: 0o700 });
      writeFileSync(dir + "/servers.json", JSON.stringify(expected));
      return writeFileSync(dir + "/suite.toml", text);
    }
    case "verify-suite": {
      const results = {};
      for (const [server, expected] of Object.entries(
        JSON.parse(readFileSync(file + "/servers.json")),
      )) {
        const meta = JSON.parse(readFileSync(file + "/" + server + ".json"));
        placement(mode, meta, expected, true);
        results[server] = meta;
      }
      return writeFileSync(
        output + "/placement.json",
        JSON.stringify(results, null, 2),
      );
    }
    default:
      throw Error("Unknown command " + command);
  }
}

if (
  process.argv[1] &&
  pathToFileURL(resolve(process.argv[1])).href === import.meta.url
)
  main(process.argv.slice(2));
