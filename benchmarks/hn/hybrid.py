"""Prepare matched HN hybrid queries and validate the vector branch before k6."""

import argparse
import json
import os
from pathlib import Path

import duckdb
import psycopg
import tiktoken
import tomllib  # pylint: disable=wrong-import-order
from psycopg import sql

from benchmarks.cohere.prepare_k6 import HN_FILTER_FIELDS, SUITES
from benchmarks.cohere.verify_plans import verify, verify_ann
from benchmarks.hn.prepare import ASSETS, verify_vectors

WORKLOAD = "range_10pct"
NEIGHBORS = SUITES["hn"][WORKLOAD]
RRF_K = 60
TERM_COUNT = 3
RECALL_TARGET = 0.95
PROFILE = tomllib.loads(
    Path(__file__).with_name("28m.toml").read_text(encoding="utf-8")
)
QUERY_COUNT = PROFILE["search"]["queries"]
HNSW_EF = (40, 80, 160, 320, 640, 1000)
PROBES = (10, 25, 50, 100, 200, 400, 800, 1600, 3200, 6400, 12800, 25600, 51200, 100000)


def inputs(conn, output):
    """Pair each embedding with keywords from its original token sequence."""
    fixtures = output / "fixtures"
    manifest = json.loads((fixtures / "manifest.json").read_text())
    encoding = tiktoken.get_encoding(manifest["embedding"]["encoding"])
    with duckdb.connect() as db:
        pairs = db.execute(
            """SELECT emb, token_ids FROM read_parquet(?) AS q JOIN read_parquet(?) AS h USING (id)
               ORDER BY id LIMIT ?""",
            [
                str(fixtures / "queries" / name)
                for name in ("hn_queries.parquet", "holdout.parquet")
            ]
            + [QUERY_COUNT],
        ).fetchall()
    vectors = [json.dumps(emb) for emb, _ in pairs]
    path = output / "query_vectors.json"
    path.write_text(json.dumps(vectors))
    verify_vectors(fixtures, path)
    keywords = []
    for _, tokens in pairs:
        words = conn.execute(
            """SELECT lower(token) FROM ts_debug('english', %s) WITH ORDINALITY
               WHERE alias = 'asciiword' AND cardinality(lexemes) > 0
               GROUP BY lower(token) ORDER BY min(ordinality) LIMIT %s""",
            (encoding.decode(tokens), TERM_COUNT),
        ).fetchall()
        if not words:
            raise ValueError("Held-out query has no English keywords")
        keywords.append(" ".join(word for (word,) in words))
    truth = conn.execute(
        """SELECT query_id, gt_ids FROM pdbench_ground_truth
           WHERE corpus = 'hn_items' AND query_stem = %s ORDER BY query_id LIMIT %s""",
        (WORKLOAD, QUERY_COUNT),
    ).fetchall()
    if [i for i, _ in truth] != list(range(QUERY_COUNT)):
        raise ValueError("Incomplete HN vector ground truth")
    return vectors, keywords, [set(ids) for _, ids in truth]


def queries(engine):
    """Use the published vector filter in both ranked branches."""
    template = (ASSETS / "queries" / f"{WORKLOAD}.sql").read_text().strip().rstrip(";")
    vector = template.replace("current_setting('hn.qvec')", "$1")
    _, tail = vector.split("WHERE id @@@ pdb.all() AND ")
    predicate, ordering = tail.split("\nORDER BY ")
    distance, limit = ordering.split("\nLIMIT ")
    if int(limit) != NEIGHBORS or "$1" not in distance:
        raise ValueError("Expected the published parameterized top-10 vector query")
    if engine == "paradedb":
        score = "pdb.score(id)"
        match = "text ||| $2"
    else:
        vector = vector.replace("id @@@ pdb.all()", "emb IS NOT NULL")
        document = "to_tsvector('english', text)"
        query = "websearch_to_tsquery('english', replace($2, ' ', ' OR '))"
        score = f"ts_rank_cd({document}, {query})"
        match = f"{document} @@ {query}"
    vector = vector.replace("AS _id", f"AS _id, {distance} AS distance")
    hybrid = f"""WITH semantic AS MATERIALIZED (
    {vector}
), lexical AS MATERIALIZED (
    SELECT id::text AS _id, {score} AS relevance
    FROM hn_items
    WHERE {match} AND {predicate}
    ORDER BY {score} DESC, id
    LIMIT {NEIGHBORS}
), ranks AS (
    SELECT _id, row_number() OVER (ORDER BY distance, _id) AS position FROM semantic
    UNION ALL
    SELECT _id, row_number() OVER (ORDER BY relevance DESC, _id::bigint) AS position FROM lexical
)
SELECT _id, sum(1.0 / ({RRF_K} + position)) AS score
FROM ranks GROUP BY _id ORDER BY score DESC, _id LIMIT {NEIGHBORS}"""
    return vector, hybrid


def calibrate(conn, vector, samples, param, probes):
    """Require recall and full result counts across the entire query pool."""
    attempts = []
    for probe in probes:
        conn.execute("SELECT set_config(%s, %s, false)", (param, str(probe)))
        hits = 0
        complete = True
        for value, expected in samples:
            rows = conn.execute(
                vector.replace("$1", "%(vec)s"), {"vec": value}
            ).fetchall()
            ids = {row[0] for row in rows}
            complete &= len(ids) == NEIGHBORS
            hits += len(ids & expected)
        recall = hits / (len(samples) * NEIGHBORS)
        attempts.append({"probe": probe, "recall": recall, "complete": complete})
        print(param, attempts[-1], flush=True)
        if complete and recall >= RECALL_TARGET:
            return attempts
    raise ValueError(f"{param} failed recall or returned short results")


def verify_hybrid(plan, engine):
    """Check each executed branch independently before timing."""
    branches = {
        node["Subplan Name"]: [{"Plan": node}]
        for node in plan[0]["Plan"]["Plans"]
        if "Subplan Name" in node
    }
    semantic = branches["CTE semantic"]
    lexical = branches["CTE lexical"]
    fields = HN_FILTER_FIELDS[WORKLOAD]
    if engine == "paradedb":
        verify(semantic, True, NEIGHBORS, fields)
        verify(lexical, True, fields=[*fields, "text"])
    else:
        verify_ann(semantic, "hn_hybrid_hnsw", fields, "hnsw")
        if "hn_hybrid_fts" not in json.dumps(lexical):
            raise ValueError("Expected a GIN scan for the Postgres text branch")


def configure(conn, engine):
    """Match the calibration session to the settings passed to k6."""
    session = PROFILE["search"]["session"].copy()
    if engine == "paradedb":
        param, probes = PROFILE["search"]["sweep"]["param"], PROBES
    else:
        session = {k: v for k, v in session.items() if not k.startswith("paradedb.")}
        session.update(
            {
                "paradedb.enable_custom_scan": "off",
                "hnsw.iterative_scan": "strict_order",
            }
        )
        param, probes = "hnsw.ef_search", HNSW_EF
    conn.execute("RESET ALL")
    for key, value in session.items():
        conn.execute("SELECT set_config(%s, %s, false)", (key, value))
    return session, param, probes


def prepare(conn, output):
    """Write verified operating points for both backends."""
    vectors, keywords, truth = inputs(conn, output)
    points = []
    for engine in ("paradedb", "postgres"):
        session, param, probes = configure(conn, engine)
        vector, hybrid = queries(engine)
        attempts = calibrate(
            conn, vector, list(zip(vectors, truth, strict=True)), param, probes
        )
        name = f"hybrid_{engine}"
        conn.execute(
            sql.SQL("PREPARE {} (vector, text) AS ").format(sql.Identifier(name))
            + sql.SQL(hybrid)
        )
        plan = conn.execute(
            sql.SQL(
                "EXPLAIN (ANALYZE, VERBOSE, BUFFERS, FORMAT JSON) EXECUTE {} ({}, {})"
            ).format(
                sql.Identifier(name), sql.Literal(vectors[0]), sql.Literal(keywords[0])
            )
        ).fetchone()[0]
        (output / f"{name}.plan.json").write_text(json.dumps(plan, indent=2))
        verify_hybrid(plan, engine)
        points.append(
            {
                "name": name,
                "backend": engine,
                "engine": engine,
                "session": session,
                "param": param,
                "probe": attempts[-1]["probe"],
                "reached": True,
                "calibration": attempts,
                "neighbors": NEIGHBORS,
                "sql": hybrid,
                "keywords": keywords,
            }
        )
    (output / "operating_points.json").write_text(json.dumps(points, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    with psycopg.connect(os.environ["PARADEDB_URL"], autocommit=True) as connection:
        prepare(connection, parser.parse_args().output)
