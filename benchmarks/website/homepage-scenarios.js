export function matchesHomepageBackend(alias) {
  if (__ENV.HOMEPAGE_BACKEND) return alias === __ENV.HOMEPAGE_BACKEND;
  return __ENV.SKIP_POSTGRES !== "1" || alias !== "fts";
}

export function positiveInteger(name, fallback) {
  const value = Number(__ENV[name] ?? fallback);
  if (!Number.isSafeInteger(value) || value < 1)
    throw new Error(`${name} must be a positive integer`);
  return value;
}

export function websiteCaseClients() {
  return positiveInteger("WEBSITE_CASE_CLIENTS", 1);
}

export function homepageScenarios(workloads, defaults = {}) {
  if (!workloads.length)
    throw new Error("No homepage workload for this backend");

  const scenarios = {};
  const warmupSeconds = positiveInteger(
    "WEBSITE_WARMUP_SECONDS",
    defaults.warmup ?? 30,
  );
  const measuredSeconds = positiveInteger(
    "WEBSITE_MEASURE_SECONDS",
    defaults.measured ?? 30,
  );
  let startSeconds = 0;

  for (const { backend, chart, exec, vus = 1 } of workloads) {
    for (const warmup of [true, false]) {
      const duration = warmup ? warmupSeconds : measuredSeconds;
      const name = `${warmup ? "warm_" : ""}${backend}_${chart}`;
      scenarios[name] = {
        executor: "constant-vus",
        vus,
        duration: `${duration}s`,
        startTime: `${startSeconds}s`,
        gracefulStop: "0s",
        exec,
        env: { BACKEND: backend },
        tags: { chart: warmup ? `warm_${chart}` : chart },
      };
      startSeconds += duration + 2;
    }
  }

  return { scenarios, duration: `${startSeconds}s` };
}
