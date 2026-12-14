import db from "k6/x/database";

export function getOperatingPoint() {
  const points = JSON.parse(open(__ENV.OPERATING_POINTS));
  const point = points.find((item) => item.name === __ENV.OPERATING_POINT);
  if (!point?.reached)
    throw new Error("A selected operating point is required");
  return point;
}

export function createWorkload({
  backend,
  session,
  protocol,
  requiredChecks = "checks",
}) {
  const settings = Object.entries(session)
    .map(([key, value]) => `-c ${key}=${value}`)
    .join(" ");
  const separator = __ENV.PARADEDB_URL.includes("?") ? "&" : "?";
  const url = `${__ENV.PARADEDB_URL}${separator}default_query_exec_mode=${protocol}&options=${encodeURIComponent(settings)}`;
  const backends = db.backends({
    backends: [
      {
        type: backend,
        connection: url,
        container: __ENV.PROFILE_CONTAINER || "paradedb",
      },
    ],
  });
  const warmup = Number(__ENV.WARMUP_SECONDS || 10);
  const duration = Number(__ENV.DURATION_SECONDS || 50);
  const scenarios = {
    search: {
      executor: "ramping-vus",
      startVUs: 1,
      stages: [
        { duration: `${warmup}s`, target: 1 },
        { duration: `${duration}s`, target: 1 },
      ],
      gracefulRampDown: "0s",
      exec: "search",
      tags: { warmup: "true" },
    },
  };
  return {
    collectMetrics: backends.addMetricsCollector(
      scenarios,
      `${warmup + duration}s`,
    ),
    options: { scenarios, thresholds: { [requiredChecks]: ["rate==1"] } },
    query: (sql, ...args) => backends.get(backend).query(sql, ...args),
  };
}
