import { check } from "k6";
import exec from "k6/execution";
import db from "k6/x/database";
import {
  homepageScenarios,
  matchesHomepageBackend,
  websiteCaseClients,
} from "./homepage-scenarios.js";
import { comparisonWorkload } from "./website-comparison.js";

// Cohere 10M top 10 with the `battle` filter at the 95% recall operating point.
// The calibrated k6 ParadeDB index achieved 95.0%. Elasticsearch Serverless
// achieved 95.8% at the blog's num_candidates setting.
const paradedbQuery = open("./cohere-paradedb.sql").trim();
const probe = Number(__ENV.PARADEDB_VECTOR_PROBE || 124);
const candidates = Number(__ENV.ES_VECTOR_CANDIDATES || 2562);
const runElasticsearch = matchesHomepageBackend("elasticsearch");
const esUrl = __ENV.ELASTICSEARCH_URL;
if (
  runElasticsearch &&
  (!/^https:\/\/[^/@]+(?:\/|$)/.test(esUrl || "") ||
    !__ENV.ELASTICSEARCH_API_KEY)
) {
  throw new Error(
    "Set ELASTICSEARCH_URL and ELASTICSEARCH_API_KEY for Serverless",
  );
}
if (!Number.isInteger(probe) || probe < 1) {
  throw new Error("PARADEDB_VECTOR_PROBE must be a positive integer");
}
if (!Number.isInteger(candidates) || candidates < 10 || candidates > 10000) {
  throw new Error("ES_VECTOR_CANDIDATES must be an integer from 10 to 10000");
}

const vectors = JSON.parse(open("../datasets/cohere-10m/k6/query_vectors.json"))
  .slice(0, 100)
  .map((vector) => (typeof vector === "string" ? JSON.parse(vector) : vector));
if (
  vectors.length !== 100 ||
  vectors.some((vector) => vector.length !== 1024)
) {
  throw new Error(
    "Expected 100 held-out 1024-dimensional Cohere query vectors",
  );
}

const settings = [
  "-c cohere.titles_1pct=battle",
  "-c jit=off",
  "-c max_parallel_workers_per_gather=4",
  "-c plan_cache_mode=force_custom_plan",
  `-c paradedb.vector_cluster_max_probe=${probe}`,
].join(" ");
const backends = db.backends({
  datasetPath: "../datasets/cohere-10m",
  backends: [
    {
      type: "paradedb",
      alias: "paradedb",
      connection: `postgres://postgres:postgres@127.0.0.1:5432/benchmark?default_query_exec_mode=exec&options=${encodeURIComponent(settings)}`,
      container: __ENV.PARADEDB_CONTAINER || "paradedb-hn",
    },
    {
      type: "elasticsearch",
      alias: "elasticsearch",
      connection: esUrl,
      container: "",
    },
  ].filter(({ alias }) => matchesHomepageBackend(alias)),
});

const vus = websiteCaseClients();
const chart = (clients) =>
  clients === 1 ? "knn_top10_1pct" : `knn_top10_1pct_c${clients}`;
const aliases = ["paradedb", "elasticsearch"].filter(matchesHomepageBackend);
const comparison = comparisonWorkload({
  backends,
  aliases,
  inputs: vectors,
  chart,
  runQuery,
  validResult: (result) => result.hits === 10,
});
const { scenarios, duration } =
  comparison ??
  homepageScenarios(
    aliases.map((backend) => ({
      backend,
      chart: chart(vus),
      exec: backend,
      vus,
    })),
  );
export const collectMetrics =
  runElasticsearch && __ENV.HOMEPAGE_BACKEND
    ? undefined
    : backends.addDockerMetricsCollector(scenarios, duration);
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

function nextVector() {
  return vectors[exec.scenario.iterationInTest % vectors.length];
}

function checkNeighbors(result) {
  if (result.deadlineReached) return;
  check(result, {
    "query succeeds": (result) => !result.error,
    "returns 10 neighbors": (result) => result.hits === 10,
  });
}

function runQuery(backend, vector) {
  const client = backends.get(backend);
  if (backend === "paradedb") {
    return client.query(paradedbQuery, JSON.stringify(vector));
  }
  return client.query(
    JSON.stringify({
      knn: {
        field: "emb",
        query_vector: vector,
        k: 10,
        num_candidates: candidates,
        filter: { match: { text: "battle" } },
      },
      size: 10,
      _source: false,
      fields: ["title"],
    }),
    __ENV.ELASTICSEARCH_INDEX || "cohere_wiki",
  );
}

export function paradedb() {
  checkNeighbors(runQuery("paradedb", nextVector()));
}

export function elasticsearch() {
  checkNeighbors(runQuery("elasticsearch", nextVector()));
}
