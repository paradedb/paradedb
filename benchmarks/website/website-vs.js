import { check } from "k6";
import exec from "k6/execution";
import { Counter } from "k6/metrics";
import db from "k6/x/database";
import { homepageScenarios } from "./homepage-scenarios.js";
import { comparisonWorkload } from "./website-comparison.js";

const backend = __ENV.HOMEPAGE_BACKEND;
const chart = __ENV.WEBSITE_VS_CASE || "";
const grouped = Boolean(__ENV.WEBSITE_COMPARISON_CLIENTS);
const matrix = JSON.parse(open("./website-vs-matrix.json"));
const caseParts = chart.match(
  /^(.+)_(title|text)(?:_l(\d+))?_(one|two|five|ten)(?:_c(\d+))?$/,
);
const shape = grouped ? chart : chart.slice(0, chart.lastIndexOf("_c"));
if (
  !caseParts ||
  !matrix.workloads.includes(shape) ||
  (!grouped && !matrix.clients.includes(Number(caseParts[5])))
) {
  throw new Error("Set WEBSITE_VS_CASE to a case from website-vs-matrix.json");
}
const [, workload, field, limit, termCount, clients] = caseParts;
const termFiles = { one: 1, two: 2, five: 5, ten: 10 };
const pool = JSON.parse(open(`./search_terms_${termFiles[termCount]}.json`));
const configurations = {
  paradedb: {
    type: "paradedb",
    connection: "postgres://postgres:postgres@127.0.0.1:5432/benchmark",
    container: __ENV.PARADEDB_CONTAINER || "paradedb-hn",
  },
  fts: {
    type: "postgres",
    connection: "postgres://postgres:postgres@127.0.0.1:5433/benchmark",
    container: __ENV.POSTGRES_CONTAINER || "postgres-hn",
  },
  es: {
    type: "elasticsearch",
    connection: "http://127.0.0.1:9200",
    container: __ENV.ELASTICSEARCH_CONTAINER || "elasticsearch-hn",
  },
};
if (!Object.hasOwn(configurations, backend)) {
  throw new Error("Set HOMEPAGE_BACKEND to paradedb, fts, or es");
}

const backends = db.backends({
  datasetPath: "../datasets/hn",
  backends: [{ alias: backend, ...configurations[backend] }],
});
backends.setTimeout(30);
const comparison = comparisonWorkload({
  backends,
  aliases: [backend],
  inputs: pool,
  chart: (vus) => `${shape}_c${vus}`,
  runQuery,
});
const { scenarios, duration } =
  comparison ??
  homepageScenarios(
    [{ backend, chart, exec: "search", vus: Number(clients) }],
    { measured: 120 },
  );
export const collectMetrics = backends.addDockerMetricsCollector(
  scenarios,
  duration,
);
export function setup() {
  comparison?.setup();
}
export function measureComparison() {
  comparison?.measure();
}
export const options = {
  scenarios,
  noSetup: !comparison,
  setupTimeout: comparison?.setupTimeout,
  thresholds: { checks: ["rate==1"] },
};
const timedQueries = new Counter("website_timed_queries");
const timedTimeouts = new Counter("website_timed_timeouts");

const filters = {
  filtered_range: { sql: "score > 10", es: { range: { score: { gt: 10 } } } },
  filtered_literal: {
    sql: "type = 'story'",
    es: { term: { type: "story" } },
  },
};
const facets = {
  facet_terms: {
    column: "type",
    bucket: "type",
    aggregation: { terms: { field: "type" } },
  },
  facet_histogram: {
    column: "score",
    bucket: "(score / 50) * 50",
    aggregation: { histogram: { field: "score", interval: 50 } },
  },
};

function sqlQuery(client, term) {
  const fts = backend === "fts";
  const tsquery = "websearch_to_tsquery('english', $1)";
  const predicate = fts ? `${field}_tsv @@ ${tsquery}` : `${field} ||| $1`;
  const rank = fts ? `ts_rank_cd(${field}_tsv, ${tsquery})` : "pdb.score(id)";
  const selection = fts ? term.split(/\s+/).join(" or ") : term;
  const facet = facets[workload];

  if (workload === "count") {
    return client.query(
      `SELECT count(*) FROM hn_items WHERE ${predicate}`,
      selection,
    );
  }
  if (facet && fts) {
    return client.query(
      `WITH hits AS (
         SELECT id, title, ${facet.column}, ${rank} AS rank
         FROM hn_items WHERE ${predicate}
       )
       SELECT
         (SELECT jsonb_object_agg(bucket, n)
          FROM (SELECT ${facet.bucket} AS bucket, count(*) AS n
                FROM hits GROUP BY 1) t) AS facets,
         (SELECT jsonb_agg(x)
          FROM (SELECT id, title, rank FROM hits ORDER BY rank DESC LIMIT 10) x) AS top`,
      selection,
    );
  }

  let columns = "id, title, by, score";
  if (facet) {
    columns = `id, pdb.agg('${JSON.stringify(facet.aggregation)}') OVER ()`;
  } else if (workload === "highlight") {
    const snippet = fts
      ? `ts_headline('english', ${field}, ${tsquery})`
      : `pdb.snippet(${field})`;
    columns = `id, title, ${snippet}`;
  }
  const filter = filters[workload];
  return client.query(
    `SELECT ${columns} FROM hn_items
     WHERE ${predicate}${filter ? ` AND ${filter.sql}` : ""}
     ORDER BY ${rank} DESC LIMIT ${limit || 10}`,
    selection,
  );
}

function elasticsearchQuery(client, term) {
  const match = { match: { [field]: { query: term, operator: "or" } } };
  const filter = filters[workload];
  const body = {
    query: filter ? { bool: { must: [match], filter: [filter.es] } } : match,
  };
  if (workload === "count") {
    body.size = 0;
    body.track_total_hits = true;
  } else {
    body.size = Number(limit || 10);
    body._source = ["id", "title", "by", "score"];
    const facet = facets[workload];
    if (facet) body.aggs = { [facet.column]: facet.aggregation };
    if (workload === "highlight") {
      body._source = ["id", "title"];
      body.highlight = { fields: { [field]: {} } };
    }
  }
  return client.query("hn_items", body);
}

function runQuery(alias, term) {
  const client = backends.get(alias);
  return alias === "es"
    ? elasticsearchQuery(client, term)
    : sqlQuery(client, term);
}

export function search() {
  const term = pool[exec.scenario.iterationInTest % pool.length];
  const result = runQuery(backend, term);
  const error = result.error || "";
  if (
    result.deadlineReached ||
    /context canceled|due to user request/i.test(error)
  )
    return;

  const timeout = /deadline exceeded|statement timeout|i\/o timeout/i.test(
    error,
  );
  if (!exec.scenario.name.startsWith("warm_")) {
    if (timeout) timedTimeouts.add(1);
    else if (!error) timedQueries.add(1);
  }
  check(result, {
    "query completed or reached its timeout": () => !error || timeout,
  });
}
