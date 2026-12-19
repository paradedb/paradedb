import exec from "k6/execution";
import db from "k6/x/database";
import {
  homepageScenarios,
  matchesHomepageBackend,
  websiteCaseClients,
} from "./homepage-scenarios.js";
import { comparisonWorkload } from "./website-comparison.js";

const datasetPath = "../datasets/stackoverflow-homepage-1m";
const configs = [
  {
    type: "paradedb",
    alias: "paradedb",
    connection:
      __ENV.PARADEDB_JOIN_URL ||
      "postgres://postgres:postgres@127.0.0.1:5432/benchmark_joins",
    container: __ENV.PARADEDB_CONTAINER || "paradedb-hn",
    color: "blue",
  },
  {
    type: "postgres",
    alias: "fts",
    connection:
      __ENV.POSTGRES_JOIN_URL ||
      "postgres://postgres:postgres@127.0.0.1:5433/benchmark_joins",
    container: __ENV.POSTGRES_CONTAINER || "postgres-hn",
    color: "orange",
  },
].filter(({ alias }) => matchesHomepageBackend(alias));

const backends = db.backends({ datasetPath, backends: configs });
const terms = JSON.parse(open(`${datasetPath}/k6/search_terms.json`));
const vus = websiteCaseClients();
const chart = (clients) => `join_groupby_c${clients}`;
const comparison = comparisonWorkload({
  backends,
  aliases: configs.map(({ alias }) => alias),
  inputs: terms,
  chart,
  runQuery,
});
const { scenarios, duration } =
  comparison ??
  homepageScenarios(
    configs.map(({ alias }) => ({
      backend: alias,
      chart: chart(vus),
      exec: "joinGroupBy",
      vus,
    })),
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
  ...(comparison && {
    setupTimeout: comparison.setupTimeout,
    thresholds: { checks: ["rate==1"] },
  }),
};

const predicates = {
  paradedb: "p.body ||| $1",
  fts: "p.body_tsv @@ websearch_to_tsquery('english', $1)",
};

function runQuery(backend, term) {
  return backends.get(backend).query(
    `SELECT p.post_type_id, COUNT(*), SUM(c.score)
     FROM stackoverflow_posts p
     JOIN comments c ON p.id = c.post_id
     WHERE ${predicates[backend]}
     GROUP BY p.post_type_id
     ORDER BY SUM(c.score) DESC`,
    term,
  );
}

export function joinGroupBy() {
  runQuery(__ENV.BACKEND, terms[exec.scenario.iterationInTest % terms.length]);
}
