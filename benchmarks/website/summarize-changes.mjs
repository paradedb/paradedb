const metrics = ["p50", "p95", "p99", "qps"];
const engines = {
  paradedb: "ParadeDB",
  fts: "PostgreSQL",
  es: "Elasticsearch",
};

function cellKey({ backend, workload, field, limit, terms, model, load }) {
  return JSON.stringify([backend, workload, field, limit, terms, model, load]);
}

function workloadName({ workload, field, limit, terms }) {
  if (!field) return workload;
  return [workload, field, limit && `l${limit}`, terms]
    .filter(Boolean)
    .join("_");
}

const formatChange = (percent) =>
  `${percent > 0 ? "+" : ""}${percent.toFixed(1)}%`;

export function summarizeChanges(current, published) {
  const baseline = new Map(published.map((cell) => [cellKey(cell), cell]));
  const rows = [];
  for (const cell of current) {
    const previous = baseline.get(cellKey(cell));
    if (!previous) continue;
    const changes = {};
    for (const metric of metrics) {
      const before = previous[metric];
      const after = cell[metric];
      if (!Number.isFinite(before) || before <= 0 || !Number.isFinite(after)) {
        continue;
      }
      const percent = Number((((after - before) / before) * 100).toFixed(10));
      if (Math.abs(percent) > 15) {
        const improved = metric === "qps" ? percent > 0 : percent < 0;
        changes[metric] = { before, after, percent, improved };
      }
    }
    if (Object.keys(changes).length) {
      rows.push({
        backend: cell.backend,
        workload: workloadName(cell),
        clients: cell.load,
        changes,
      });
    }
  }

  const summary = ["#### Changes over 15% vs. published results", ""];
  if (!rows.length)
    return [...summary, "No matching measurements changed by more than 15%."];

  const changes = rows.flatMap(({ changes, ...row }) =>
    Object.entries(changes).map(([metric, change]) => ({
      ...row,
      metric,
      ...change,
    })),
  );
  summary.push(
    "Counts cover matching p50, p95, p99, and QPS measurements. Lower latency and higher QPS count as improvements.",
    "",
    "| Engine | Improvements | Regressions |",
    "| --- | ---: | ---: |",
  );
  for (const [backend, engine] of Object.entries(engines)) {
    const results = changes.filter((change) => change.backend === backend);
    const improvements = results.filter((change) => change.improved).length;
    summary.push(
      `| ${engine} | ${improvements} | ${results.length - improvements} |`,
    );
  }

  changes.sort((a, b) => Math.abs(b.percent) - Math.abs(a.percent));
  const largest = Object.keys(engines).flatMap((backend) =>
    [true, false]
      .map((improved) =>
        changes.find(
          (change) =>
            change.backend === backend && change.improved === improved,
        ),
      )
      .filter(Boolean),
  );
  summary.push(
    "",
    "Largest improvements and regressions by engine",
    "",
    "| Engine | Workload | Clients | Metric | Published | This run | Change |",
    "| --- | --- | ---: | --- | ---: | ---: | ---: |",
    ...largest.map(
      ({ backend, workload, clients, metric, before, after, percent }) => {
        const label = metric === "qps" ? "QPS" : `${metric} (ms)`;
        return `| ${engines[backend]} | \`${workload}\` | ${clients} | ${label} | ${before} | ${after} | ${formatChange(percent)} |`;
      },
    ),
  );

  if (changes.length > largest.length) {
    summary.push(
      "",
      "<details>",
      "<summary>All changes over 15%</summary>",
      "",
      "| Engine | Workload | Clients | p50 | p95 | p99 | QPS |",
      "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
    );
    for (const { backend, workload, clients, changes } of rows) {
      const deltas = metrics.map((metric) =>
        changes[metric] ? formatChange(changes[metric].percent) : "—",
      );
      summary.push(
        `| ${engines[backend]} | \`${workload}\` | ${clients} | ${deltas.join(" | ")} |`,
      );
    }
    summary.push("", "</details>");
  }
  return summary;
}
