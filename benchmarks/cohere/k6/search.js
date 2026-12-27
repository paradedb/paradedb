import { check } from "k6";
import exec from "k6/execution";
import { createWorkload, getOperatingPoint } from "../../k6/workload.js";

const point = getOperatingPoint();

const vectors = JSON.parse(open(__ENV.QUERY_VECTORS));
if (vectors.length !== 100)
  throw new Error("Expected the 100 pdbench query vectors");

const session = {
  ...point.session,
  [point.param || "paradedb.vector_cluster_max_probe"]: point.probe,
};
if (point.engine === "vectorchord") {
  const prefilter = session["vchordrq.prefilter"];
  if (!["on", "off"].includes(prefilter))
    throw new Error("VectorChord requires an explicit prefilter setting");
  const filterMode =
    prefilter === "on" ? "vchordrq-prefilter" : "vchordrq-postfilter";
  const mode = point.filter_fields.length ? filterMode : "vchordrq";
  if (point.plan_mode !== mode)
    throw new Error("VectorChord filter mode differs from its verified plan");
}
const requiredChecks =
  point.require_full_neighbors === false
    ? "checks{check:query succeeds}"
    : "checks";
const backend = point.backend || "paradedb";
const workload = createWorkload({
  backend,
  session,
  protocol: "exec",
  requiredChecks,
});
export const { collectMetrics, options } = workload;

export function search() {
  const vector = vectors[exec.scenario.iterationInTest % vectors.length];
  const result = workload.query(point.sql, vector);
  if (result.deadlineReached) return;
  check(result, {
    "query succeeds": (r) => !r.error,
    [`returns ${point.neighbors} neighbors`]: (r) => r.hits === point.neighbors,
  });
}
