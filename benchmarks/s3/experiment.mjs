import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const bucket = "paradedb-benchmark-segments";
const region = "us-east-1";
const cache = "8GB";
const scratch = "512GB";
const profile = "bench";
const create =
  /CREATE INDEX (\w+) ON (\w+)\s+USING (?:bm25|paradedb)\s*\([^;]+?\)(?='?;)/gi;

function remote(mode) {
  assert(["s3", "local"].includes(mode), "Expected local or s3");
  return mode === "s3";
}

// Only the checked-in benchmark fixtures and the pinned HN loader use this syntax.
export function indexes(text, mode, { allSegments = false } = {}) {
  assert(!/s3_profile\s*=/i.test(text), "Unexpected existing storage option");
  assert(text.match(create), "No ParadeDB indexes in fixture");
  if (!remote(mode)) return text;
  return text.replace(create, (ddl, name) => {
    const quote = name === "bench_synonyms_idx" ? "''" : "'";
    const option =
      "s3_profile=" +
      quote +
      profile +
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

function settings(prefix, dir) {
  assert(prefix.split("/").every((part) => /^[\w-][\w.-]*$/.test(part)));
  assert(/^[\w./-]+$/.test(dir));
  return {
    "paradedb.s3_profiles": JSON.stringify({
      bench: { bucket, region, prefix },
    }),
    "paradedb.s3_cache_dir": dir,
    "paradedb.s3_cache_size": cache,
    "paradedb.s3_scratch_size": scratch,
  };
}

function metadata(mode) {
  const usage = remote(mode)
    ? "SELECT active_bytes, unreferenced_bytes FROM pdb.s3_storage('bench')"
    : "SELECT 0 AS active_bytes, 0 AS unreferenced_bytes";
  return `WITH usage AS MATERIALIZED (${usage}), physical AS (
    SELECT c.relname AS name, i.indrelid::regclass::text AS tbl, a.attname AS key,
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
    'unreferenced_bytes', (SELECT unreferenced_bytes FROM usage)
  ) FROM physical`;
}

export function suite(input, mode, prefix, dir) {
  const servers = [];
  assert(/^[\w./-]+$/.test(dir) && dir.startsWith("/"));
  const text = input
    .split(/(?=^\[\[server\]\]$)/m)
    .map((section) => {
      if (!section.match(create)) return section;
      const name = section.match(/^name = "(\w+)"$/m)?.[1];
      assert(name && !servers.includes(name));
      servers.push(name);
      let sql = indexes(section, mode, { allSegments: true });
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
        "COPY (" + metadata(mode) + ") TO '" + dir + "/" + name + ".json';";
      const teardown = /(\[server.teardown\]\nsql = )("""\n|"")/;
      assert(teardown.test(sql));
      return sql.replace(
        teardown,
        (_, start, delimiter) =>
          start + '"""\n' + record + "\n" + (delimiter === '""' ? '"""' : ""),
      );
    })
    .join("");
  assert(servers.length);
  return { text, servers };
}

function placement(mode, meta) {
  const s3 = remote(mode);
  assert(
    meta.indexes?.length &&
      meta.indexes.every((i) => i.profile === (s3 ? profile : null)),
    "Unexpected storage on one or more indexes",
  );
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
    (local.seconds !== undefined || s3.seconds !== undefined
      ? local.seconds > 0 && local.seconds === s3.seconds
      : (local.aggregate && s3.aggregate) || local.samples === s3.samples) &&
    local.value > 0 &&
    local.target === s3.target &&
    [local, s3].every(
      (r) =>
        r.samples > 0 &&
        r.errors === 0 &&
        Number.isFinite(r.value) &&
        (r.target === undefined ||
          (Number.isFinite(r.recall) && r.recall >= r.target)),
    );
  return {
    local,
    s3,
    delta: valid ? ((s3.value - local.value) * 100) / local.value : null,
  };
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

function probe(mode, meta) {
  placement(mode, meta);
  const results = [];
  for (const { name, tbl, key } of meta.indexes) {
    if (name === "bench_synonyms_idx") continue;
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
      const [plan] = JSON.parse(
        query(
          "SET enable_seqscan=off; SET max_parallel_workers_per_gather=0; EXPLAIN (ANALYZE,BUFFERS,FORMAT JSON) " +
            sql,
        ),
      );
      const nodes = [plan.Plan];
      for (const node of nodes) nodes.push(...(node.Plans ?? []));
      const scan = nodes.find((n) => n.Index === name);
      assert(scan && scan["Actual Rows"] > 0, "No executed scan on " + name);
      const io = scan.S3 ?? {};
      return {
        ms: plan["Execution Time"],
        requests: io["Range Requests"] ?? 0,
        bytes: io["Bytes Downloaded"] ?? 0,
        hits: io["Cache Hits"] ?? 0,
        plan,
      };
    };
    const cold = execute(),
      warm = execute();
    validate(mode, meta, cold, warm);
    const ids = query(sql);
    assert.equal(ids, query(reference));
    results.push({ name, cold, warm, ids });
  }
  assert(results.length);
  return results;
}

function main([command, file, dir]) {
  const {
    SEGMENT_MODE: mode,
    SEGMENT_PREFIX: prefix,
    SEGMENT_OUTPUT: output,
  } = process.env;
  remote(mode);
  const change = (path, fn) =>
    writeFileSync(path, fn(readFileSync(path, "utf8"), mode));
  switch (command) {
    case "indexes":
      return change(file, indexes);
    case "vector":
      return change(file, vectorConfig);
    case "search":
      return change(file, searchConfig);
    case "config":
      if (remote(mode))
        for (const [key, value] of Object.entries(settings(prefix, file)))
          query("ALTER SYSTEM SET " + key + " = '" + value + "';");
      return;
    case "probe": {
      const meta = JSON.parse(query(metadata(mode)));
      const scans = probe(mode, meta);
      return writeFileSync(
        output + "/placement.json",
        JSON.stringify({ meta, scans }, null, 2),
      );
    }
    case "suite": {
      const { text, servers } = suite(
        readFileSync(file, "utf8"),
        mode,
        prefix,
        dir,
      );
      if (remote(mode))
        for (const server of servers)
          mkdirSync(dir + "/cache-" + server, { mode: 0o700 });
      writeFileSync(dir + "/servers.json", JSON.stringify(servers));
      return writeFileSync(dir + "/suite.toml", text);
    }
    case "verify-suite": {
      const results = {};
      for (const server of JSON.parse(readFileSync(file + "/servers.json"))) {
        const meta = JSON.parse(readFileSync(file + "/" + server + ".json"));
        placement(mode, meta);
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
