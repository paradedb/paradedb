import { check } from "k6";
import exec from "k6/execution";
import { Counter } from "k6/metrics";
import db from "k6/x/database";
import { positiveInteger } from "./homepage-scenarios.js";

export function comparisonWorkload({
  backends,
  aliases,
  inputs,
  chart,
  runQuery,
  validResult = () => true,
}) {
  const clientList = __ENV.WEBSITE_COMPARISON_CLIENTS;
  if (!clientList) return undefined;
  if (aliases.length !== 1)
    throw new Error("A comparison workload requires one backend");

  const clients = clientList.split(",").map(Number);
  if (
    clients.some(
      (count, index) =>
        !Number.isSafeInteger(count) || count <= (clients[index - 1] ?? 0),
    )
  ) {
    throw new Error("Comparison clients must be positive and increasing");
  }
  const [backend] = aliases;
  const warmup = positiveInteger("WEBSITE_WARMUP_SECONDS", 300);
  const measurement = positiveInteger("WEBSITE_MEASURE_SECONDS", 120);
  backends.setTimeout(30);

  // The warmup API takes strings. Indices also support pools of query vectors.
  const entries = db.terms(inputs.map((_, index) => String(index)));
  const scenarios = {};
  const counters = {};
  for (const [index, vus] of clients.entries()) {
    const name = `${backend}_${chart(vus)}`;
    scenarios[name] = {
      executor: "constant-vus",
      vus,
      duration: `${measurement}s`,
      startTime: `${index * (measurement + 2)}s`,
      gracefulStop: "0s",
      exec: "measureComparison",
      tags: { backend, chart: chart(vus) },
    };
    counters[name] = {
      attempts: new Counter(`website_timed_attempts_c${vus}`),
      completed: new Counter(`website_timed_queries_c${vus}`),
      timeouts: new Counter(`website_timed_timeouts_c${vus}`),
    };
  }

  function setup() {
    backends.warmupOnce(
      backend,
      entries,
      { maxDuration: `${warmup}s`, chart: chart(clients[0]) },
      (index) => runQuery(backend, inputs[Number(index)]),
    );
  }

  function measure() {
    const metrics = counters[exec.scenario.name];
    const input = inputs[exec.scenario.iterationInTest % inputs.length];
    metrics.attempts.add(1);
    const result = runQuery(backend, input);
    const error = result.error || "";
    const timedOut =
      result.timedOut ||
      /deadline exceeded|statement timeout|i\/o timeout/i.test(error);
    if (timedOut) {
      metrics.timeouts.add(1);
    } else if (
      result.deadlineReached ||
      /context canceled|due to user request/i.test(error)
    ) {
      return;
    } else if (!error) {
      metrics.completed.add(1);
    }
    check(result, {
      "query completed correctly or reached its deadline": () =>
        timedOut || (!error && validResult(result)),
    });
  }

  return {
    scenarios,
    duration: `${clients.length * (measurement + 2)}s`,
    setupTimeout: `${warmup + 60}s`,
    setup,
    measure,
  };
}
