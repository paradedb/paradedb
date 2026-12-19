import db from "k6/x/database";
import { comparisonWorkload } from "../website/website-comparison.js";

const points = JSON.parse(open(__ENV.OPERATING_POINTS));
const point = points.find((item) => item.engine === __ENV.ENGINE);
const vectors = JSON.parse(open(__ENV.QUERY_VECTORS));
if (
  !point?.reached ||
  !vectors.length ||
  vectors.length !== point.keywords.length
)
  throw new Error("Missing calibrated hybrid query pairs");

const alias = point.engine === "postgres" ? "fts" : "paradedb";
const settings = { ...point.session, [point.param]: point.probe };
const optionsString = Object.entries(settings)
  .map(([key, value]) => `-c ${key}=${value}`)
  .join(" ");
const backends = db.backends({
  backends: [
    {
      type: point.engine,
      alias,
      connection: `${__ENV.PARADEDB_URL}?default_query_exec_mode=exec&options=${encodeURIComponent(optionsString)}`,
      container: __ENV.PARADEDB_CONTAINER || "paradedb",
    },
  ],
});
const comparison = comparisonWorkload({
  backends,
  aliases: [alias],
  inputs: vectors.map((vector, i) => [vector, point.keywords[i]]),
  chart: (clients) => `hybrid_c${clients}`,
  runQuery: (backend, [vector, keywords]) =>
    backends.get(backend).query(point.sql, vector, keywords),
  validResult: (result) => result.hits === point.neighbors,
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
