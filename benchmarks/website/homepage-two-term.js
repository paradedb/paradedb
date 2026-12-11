import exec from "k6/execution";
import db from "k6/x/database";
import {
  homepageScenarios,
  matchesHomepageBackend,
} from "./homepage-scenarios.js";

const backends = db.backends({
  datasetPath: "../datasets/hn",
  backends: [
    {
      type: "paradedb",
      alias: "paradedb",
      connection: "postgres://postgres:postgres@localhost:5432/benchmark",
      container: __ENV.PARADEDB_CONTAINER || "paradedb-hn",
      color: "blue",
    },
    {
      type: "postgres",
      alias: "fts",
      connection: "postgres://postgres:postgres@localhost:5433/benchmark",
      container: __ENV.POSTGRES_CONTAINER || "postgres-hn",
      color: "orange",
    },
    {
      type: "elasticsearch",
      alias: "elasticsearch",
      container: __ENV.ELASTICSEARCH_CONTAINER || "elasticsearch-hn",
      color: "teal",
    },
  ].filter(({ alias }) => matchesHomepageBackend(alias)),
});

const terms = JSON.parse(open("./search_terms_2.json"));

const workloads = [
  {
    name: "paradedb",
    executions: {
      topk: "pdbTopk",
      filtered_literal: "pdbFilteredLiteral",
      facet_histogram: "pdbFacetHistogram",
    },
  },
  {
    name: "elasticsearch",
    executions: {
      topk: "esTopk",
      filtered_literal: "esFilteredLiteral",
      facet_histogram: "esFacetHistogram",
    },
  },
  {
    name: "fts",
    executions: {
      topk: "ftsTopk",
      filtered_literal: "ftsFilteredLiteral",
      facet_histogram: "ftsFacetHistogram",
    },
  },
]
  .filter(({ name }) => matchesHomepageBackend(name))
  .flatMap(({ name, executions }) =>
    Object.entries(executions).map(([workload, exec]) => ({
      backend: name,
      chart: `${workload}_title_l10_two_c1`,
      exec,
    })),
  );

const { scenarios, duration } = homepageScenarios(workloads);
export const collectMetrics = backends.addDockerMetricsCollector(
  scenarios,
  duration,
);
export const options = { scenarios };

function nextTerm() {
  return terms[exec.scenario.iterationInTest % terms.length];
}

// websearch_to_tsquery requires explicit OR to match either term.
function nextPostgresTerm() {
  return nextTerm().split(/\s+/).join(" or ");
}

export function pdbTopk() {
  backends.get("paradedb").query(
    `SELECT id, title, by, score
     FROM hn_items
     WHERE title ||| $1
     ORDER BY pdb.score(id) DESC
     LIMIT 10`,
    nextTerm(),
  );
}

export function pdbFilteredLiteral() {
  backends.get("paradedb").query(
    `SELECT id, title, by, score
     FROM hn_items
     WHERE title ||| $1
       AND type = 'story'
     ORDER BY pdb.score(id) DESC
     LIMIT 10`,
    nextTerm(),
  );
}

export function pdbFacetHistogram() {
  backends.get("paradedb").query(
    `SELECT id,
            pdb.agg('{"histogram": {"field": "score", "interval": 50}}') OVER ()
     FROM hn_items
     WHERE title ||| $1
     ORDER BY pdb.score(id) DESC
     LIMIT 10`,
    nextTerm(),
  );
}

export function esTopk() {
  backends.get("elasticsearch").query("hn_items", {
    query: { match: { title: { query: nextTerm(), operator: "or" } } },
    _source: ["id", "title", "by", "score"],
    size: 10,
  });
}

export function esFilteredLiteral() {
  backends.get("elasticsearch").query("hn_items", {
    query: {
      bool: {
        must: [{ match: { title: { query: nextTerm(), operator: "or" } } }],
        filter: [{ term: { type: "story" } }],
      },
    },
    _source: ["id", "title", "by", "score"],
    size: 10,
  });
}

export function esFacetHistogram() {
  backends.get("elasticsearch").query("hn_items", {
    query: { match: { title: { query: nextTerm(), operator: "or" } } },
    aggs: { scores: { histogram: { field: "score", interval: 50 } } },
    _source: ["id", "title", "by", "score"],
    size: 10,
  });
}

export function ftsTopk() {
  backends.get("fts").query(
    `SELECT id, title, by, score
     FROM hn_items
     WHERE title_tsv @@ websearch_to_tsquery('english', $1)
     ORDER BY ts_rank_cd(title_tsv, websearch_to_tsquery('english', $1)) DESC
     LIMIT 10`,
    nextPostgresTerm(),
  );
}

export function ftsFilteredLiteral() {
  backends.get("fts").query(
    `SELECT id, title, by, score
     FROM hn_items
     WHERE title_tsv @@ websearch_to_tsquery('english', $1)
       AND type = 'story'
     ORDER BY ts_rank_cd(title_tsv, websearch_to_tsquery('english', $1)) DESC
     LIMIT 10`,
    nextPostgresTerm(),
  );
}

export function ftsFacetHistogram() {
  backends.get("fts").query(
    `WITH hits AS (
       SELECT id, title, score,
              ts_rank_cd(title_tsv, websearch_to_tsquery('english', $1)) AS rank
       FROM hn_items
       WHERE title_tsv @@ websearch_to_tsquery('english', $1)
     )
     SELECT
       (SELECT jsonb_object_agg(bucket, c)
          FROM (SELECT (score / 50) * 50 AS bucket, count(*) AS c
                FROM hits GROUP BY 1) t) AS facets,
       (SELECT jsonb_agg(x)
          FROM (SELECT id, title, rank FROM hits ORDER BY rank DESC LIMIT 10) x) AS top`,
    nextPostgresTerm(),
  );
}
