export const VectorQueryShape = () => {
  /* The part of the query that is broken, or "none". One part is broken at a time. */
  const [broken, setBroken] = useState("none");

  /* The parts in the order the query states them: the text when it holds, and the text when it is broken. */
  const parts = {
    metric: {
      need: "A distance operator that matches the index",
      on: "<=>",
      off: "<->",
    },
    vector: {
      need: "A query vector that is a literal or a parameter",
      on: "$1",
      off: "(SELECT embedding FROM mock_items\n   WHERE id = 3)",
    },
    limit: {
      need: "A LIMIT",
      on: "LIMIT 5",
      off: "LIMIT 5",
      gone: true,
      lead: true,
    },
  };

  /* What EXPLAIN shows with every part in place, and with each one broken on its own. A leading * marks the text to
     highlight on a plan line. */
  const cases = {
    none: {
      good: true,
      verdict: "Top K scan",
      line: "The index returns the 5 nearest rows.",
      plan: [
        "Limit",
        "  ->  Custom Scan (ParadeDB Base Scan) on mock_items",
        "        *Exec Method: TopKScanExecState",
        "        TopK Order By: embedding <=> vector asc",
        "        TopK Limit: 5",
      ],
    },
    metric: {
      verdict: "Postgres sort",
      line: "The index was built for cosine distance. This operator asks for L2.",
      warning:
        'ORDER BY on "embedding" does not use the ParadeDB index because it uses <-> (L2 distance) and the index stores "embedding" with vector_cosine_ops (cosine distance), so PostgreSQL sorts every matching row. Match the operator to the index as shown in the HINT.',
      hint: "Use ORDER BY embedding <=> <query vector>, or rebuild the index with embedding vector_l2_ops in its column list.",
      plan: ["Limit", "  ->  *Sort", "        ->  Seq Scan on mock_items"],
    },
    vector: {
      verdict: "Postgres sort",
      line: "A subquery is not a constant, so the ordering is not pushed down.",
      plan: [
        "Limit",
        "  InitPlan 1",
        "    ->  Seq Scan on mock_items mock_items_1",
        "  ->  *Sort",
        "        ->  Seq Scan on mock_items",
      ],
    },
    limit: {
      verdict: "Postgres sort",
      line: "Without a LIMIT every row is sorted. No warning is raised.",
      plan: ["*Sort", "  ->  Seq Scan on mock_items"],
    },
  };

  const toggle = (id) => setBroken(broken === id ? "none" : id);
  const shown = cases[broken];

  /* A clickable part of the query text. */
  const part = (id) => {
    const item = parts[id];
    const off = broken === id;
    const names = [
      item.lead ? "vf-lead" : "",
      off ? "vf-off" : "",
      off && item.gone ? "vf-gone" : "",
    ];
    return (
      <button
        type="button"
        aria-pressed={off}
        title={(off ? "Restore: " : "Break: ") + item.need}
        className={names.filter(Boolean).join(" ")}
        onClick={() => toggle(id)}
      >
        {off ? item.off : item.on}
      </button>
    );
  };

  return (
    <figure
      className="vector-figure not-prose"
      aria-label="What a query needs to use the vector index"
    >
      <div className="vf-shape">
        <div>
          <p className="vf-index-note">
            index: embedding pdb.vector_cosine_ops
          </p>
          <pre className="vf-sql" aria-label="Example query">
            <span className="vf-kw">SELECT</span>
            {" id, description "}
            <span className="vf-kw">FROM</span>
            {" mock_items\n"}
            <span className="vf-kw">ORDER BY</span>
            {" embedding "}
            {part("metric")}
            {broken === "vector" ? "\n  " : " "}
            {part("vector")}
            {"\n"}
            {part("limit")}
            {";"}
          </pre>
        </div>
        <ul className="vf-needs">
          {Object.keys(parts).map((id) => (
            <li key={id}>
              <button
                type="button"
                aria-pressed={broken === id}
                className={broken === id ? "vf-off" : ""}
                onClick={() => toggle(id)}
              >
                <span className="vf-mark">{broken === id ? "✕" : "✓"}</span>
                {parts[id].need}
              </button>
            </li>
          ))}
        </ul>
        <div className="vf-panel vf-swap" key={broken} aria-live="polite">
          <div className={shown.good ? "vf-verdict" : "vf-verdict vf-bad"}>
            <span className="vf-term">{shown.verdict}</span>
            <span>{shown.line}</span>
          </div>
          <pre className={shown.good ? "vf-plan" : "vf-plan vf-bad"}>
            {shown.plan.map((line) => {
              const at = line.indexOf("*");
              return (
                <span key={line}>
                  {at < 0 ? line : line.slice(0, at)}
                  {at < 0 ? null : (
                    <span className="vf-key">{line.slice(at + 1)}</span>
                  )}
                  {"\n"}
                </span>
              );
            })}
          </pre>
          {shown.warning ? (
            <p className="vf-warning">
              <b>WARNING</b> {shown.warning}
              {shown.hint ? (
                <>
                  <br />
                  <b>HINT</b> {shown.hint}
                </>
              ) : null}
            </p>
          ) : null}
          <p className="vf-note">
            {shown.good
              ? "Plan lines are abridged from EXPLAIN."
              : "The query still returns correct rows. Postgres sorts them itself."}
          </p>
        </div>
      </div>
    </figure>
  );
};
