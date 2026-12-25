import db from "k6/x/database";
import { comparisonWorkload } from "../website/website-comparison.js";

const points = JSON.parse(open(__ENV.OPERATING_POINTS));
const engine = __ENV.ENGINE;
const { session, sql } = points[engine];
const alias = engine === "postgres" ? "fts" : "paradedb";
const optionsString = Object.entries(session)
  .map(([key, value]) => `-c ${key}=${value}`)
  .join(" ");
const backends = db.backends({
  backends: [
    {
      type: engine,
      alias,
      connection: `${__ENV.PARADEDB_URL}?default_query_exec_mode=exec&options=${encodeURIComponent(optionsString)}`,
      container: __ENV.PARADEDB_CONTAINER || "paradedb",
    },
  ],
});
const comparison = comparisonWorkload({
  backends,
  aliases: [alias],
  inputs: points.pairs,
  chart: (clients) => `hybrid_c${clients}`,
  runQuery: (backend, [vector, keywords]) =>
    backends.get(backend).query(sql, vector, keywords),
  validResult: (result) => result.hits === points.neighbors,
});
export const options = {
  scenarios: comparison.scenarios,
  setupTimeout: comparison.setupTimeout,
  thresholds: { checks: ["rate==1"] },
};
export const collectMetrics = backends.addDockerMetricsCollector(
  comparison.scenarios,
  comparison.duration,
);
export function setup() {
  comparison.setup();
}
export function measureComparison() {
  comparison.measure();
}
