import { check } from "k6";
import { createWorkload, getOperatingPoint } from "../../k6/workload.js";

const point = getOperatingPoint();
const session = { ...point.session };
if (point.statement_timeout_ms)
  session.statement_timeout = point.statement_timeout_ms;
const workload = createWorkload({
  backend: "paradedb",
  session,
  protocol: "simple_protocol",
});
export const { collectMetrics, options } = workload;

export function search() {
  const result = workload.query(point.sql);
  if (
    result.deadlineReached ||
    result.error?.includes("canceling statement due to statement timeout")
  )
    return;
  check(result, { "query succeeds": (r) => !r.error });
}
