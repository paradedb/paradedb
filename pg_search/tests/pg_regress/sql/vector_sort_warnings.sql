-- A vector distance ORDER BY ... LIMIT that the ParadeDB index does not serve falls back to a
-- PostgreSQL sort and raises one planner warning with a HINT. One case per reason, in Base Scan
-- with and without a search predicate and in Join Scan; each control is served by the index and
-- raises none. Two shapes that returned wrong rows are checked against PostgreSQL's own results.
-- vector_sort_hints runs the query each HINT recommends.

CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

-- The HINT is part of the output.
\set VERBOSITY default
SET max_parallel_workers_per_gather = 0;

-- Distinct cosine distances to [1,0,0], bodies of different lengths, and one NULL vector.
CREATE TABLE vsw (
    id     int PRIMARY KEY,
    body   text,
    rating int,
    a1     int,
    a2     int,
    a3     int,
    a4     int,
    vec    vector(3)
);

INSERT INTO vsw VALUES
    (1, 'tax',                                    5, 1, 1, 1, 1, '[1,0,0]'),
    (2, 'tax return',                             4, 1, 2, 1, 2, '[0.9,0.1,0]'),
    (3, 'tax refund and tax credit for the year', 3, 2, 1, 2, 1, '[0.5,0.5,0]'),
    (4, 'property tax assessment notice',         2, 2, 2, 2, 2, '[0,1,0]'),
    (5, 'sales tax on a long list of goods',      1, 1, 1, 2, 2, '[-1,0.1,0]'),
    (6, 'tax deadline extension',                 3, 2, 2, 1, 1, NULL);

CREATE INDEX vsw_idx ON vsw
    USING paradedb (id, body, rating, a1, a2, a3, a4, vec vector_cosine_ops)
    WITH (mutable_segment_rows = 0, layer_sizes = '0', background_layer_sizes = '0');

CREATE TABLE vsw_parents (
    id   int NOT NULL,
    name text NOT NULL
);

INSERT INTO vsw_parents VALUES (1, 'first'), (2, 'second');

CREATE INDEX vsw_parents_idx ON vsw_parents USING paradedb (id, name);

ANALYZE vsw, vsw_parents;

-- ============================================================
-- Base Scan with a search predicate
-- ============================================================

-- control: served by the index
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' LIMIT 3;

-- NotFirstKey
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY rating, vec <=> '[1,0,0]' LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY rating, vec <=> '[1,0,0]' LIMIT 3;

-- Descending
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' DESC LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' DESC LIMIT 3;

-- NullsFirst
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' NULLS FIRST LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' NULLS FIRST LIMIT 3;

-- TooManyKeys
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax'
ORDER BY vec <=> '[1,0,0]', id, rating, a1, a2, a3 LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax'
ORDER BY vec <=> '[1,0,0]', id, rating, a1, a2, a3 LIMIT 3;

-- ScoreTiebreak
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', pdb.score(id) LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', pdb.score(id) LIMIT 3;

-- TiebreakerNotSortable
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', body LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', body LIMIT 3;

-- ScoreSelected
EXPLAIN (COSTS OFF)
SELECT id, pdb.score(id) FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' LIMIT 3;
SELECT id, pdb.score(id) FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' LIMIT 3;

-- WrappedDistance
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY 1 - (vec <=> '[1,0,0]') DESC LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY 1 - (vec <=> '[1,0,0]') DESC LIMIT 3;

-- ColumnExpression
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax'
ORDER BY vec::halfvec(3) <=> '[1,0,0]'::halfvec(3) LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax'
ORDER BY vec::halfvec(3) <=> '[1,0,0]'::halfvec(3) LIMIT 3;

-- QueryVectorVolatile
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax'
ORDER BY vec <=> (CASE WHEN random() < 2 THEN '[1,0,0]'::vector END) LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax'
ORDER BY vec <=> (CASE WHEN random() < 2 THEN '[1,0,0]'::vector END) LIMIT 3;

-- MetricMismatch
EXPLAIN (COSTS OFF)
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <-> '[1,0,0]' LIMIT 3;
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <-> '[1,0,0]' LIMIT 3;

-- ============================================================
-- Base Scan with no search predicate
-- ============================================================

-- control: served by the index
EXPLAIN (COSTS OFF)
SELECT id FROM vsw ORDER BY vec <=> '[1,0,0]' LIMIT 3;
SELECT id FROM vsw ORDER BY vec <=> '[1,0,0]' LIMIT 3;

-- Descending
EXPLAIN (COSTS OFF)
SELECT id FROM vsw ORDER BY vec <=> '[1,0,0]' DESC LIMIT 3;
SELECT id FROM vsw ORDER BY vec <=> '[1,0,0]' DESC LIMIT 3;

-- NullsFirst
EXPLAIN (COSTS OFF)
SELECT id FROM vsw ORDER BY vec <=> '[1,0,0]' NULLS FIRST LIMIT 3;
SELECT id FROM vsw ORDER BY vec <=> '[1,0,0]' NULLS FIRST LIMIT 3;

-- WrappedDistance
EXPLAIN (COSTS OFF)
SELECT id FROM vsw ORDER BY 1 - (vec <=> '[1,0,0]') DESC LIMIT 3;
SELECT id FROM vsw ORDER BY 1 - (vec <=> '[1,0,0]') DESC LIMIT 3;

-- QueryVectorFromRow
EXPLAIN (COSTS OFF)
SELECT o.n, s.id
FROM (VALUES (1, '[1,0,0]'::vector), (2, '[0,1,0]'::vector)) o(n, v)
CROSS JOIN LATERAL (SELECT id FROM vsw ORDER BY vec <=> o.v LIMIT 1) s
ORDER BY o.n;
SELECT o.n, s.id
FROM (VALUES (1, '[1,0,0]'::vector), (2, '[0,1,0]'::vector)) o(n, v)
CROSS JOIN LATERAL (SELECT id FROM vsw ORDER BY vec <=> o.v LIMIT 1) s
ORDER BY o.n;

-- MetricMismatch
EXPLAIN (COSTS OFF)
SELECT id FROM vsw ORDER BY vec <-> '[1,0,0]' LIMIT 3;
SELECT id FROM vsw ORDER BY vec <-> '[1,0,0]' LIMIT 3;

-- ============================================================
-- Join Scan
-- ============================================================

-- control: served by the index
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]' LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]' LIMIT 3;

-- NotFirstKey
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.rating, c.vec <=> '[1,0,0]' LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.rating, c.vec <=> '[1,0,0]' LIMIT 3;

-- Descending
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]' DESC LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]' DESC LIMIT 3;

-- NullsFirst
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]' NULLS FIRST LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]' NULLS FIRST LIMIT 3;

-- ScoreTiebreak
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]', pdb.score(c.id) LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]', pdb.score(c.id) LIMIT 3;

-- TiebreakerNotSortable
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]', c.body LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]', c.body LIMIT 3;

-- ScoreSelected
EXPLAIN (COSTS OFF)
SELECT c.id, pdb.score(c.id) FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]' LIMIT 3;
SELECT c.id, pdb.score(c.id) FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]' LIMIT 3;

-- WrappedDistance
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY 1 - (c.vec <=> '[1,0,0]') DESC LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY 1 - (c.vec <=> '[1,0,0]') DESC LIMIT 3;

-- QueryVectorFromRow (correlated subquery in a join)
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> (SELECT vec FROM vsw q WHERE q.id = p.id) LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> (SELECT vec FROM vsw q WHERE q.id = p.id) LIMIT 3;

-- MetricMismatch
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <-> '[1,0,0]' LIMIT 3;
SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <-> '[1,0,0]' LIMIT 3;

-- ============================================================
-- Shapes that returned wrong rows
-- ============================================================

-- Base Scan, pdb.score() beside a vector ORDER BY: every returned score is the row's BM25 score.
WITH bm25 AS MATERIALIZED (
    SELECT id, pdb.score(id) AS score FROM vsw WHERE body @@@ 'tax'
), nearest AS MATERIALIZED (
    SELECT id, pdb.score(id) AS score FROM vsw WHERE body @@@ 'tax'
    ORDER BY vec <=> '[1,0,0]' LIMIT 3
)
SELECT n.id, n.score = b.score AS bm25_score
FROM nearest n JOIN bm25 b USING (id)
ORDER BY n.id;

-- Join Scan, NULLS FIRST: the same rows with the join custom scan on and off, the NULL vector first.
BEGIN;
SELECT set_config('paradedb.enable_join_custom_scan', 'on', true) AS join_custom_scan;
SELECT string_agg(id::text, ',') AS rows_on FROM (
    SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
    WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
    ORDER BY c.vec <=> '[1,0,0]' NULLS FIRST LIMIT 3
) s \gset
SELECT set_config('paradedb.enable_join_custom_scan', 'off', true) AS join_custom_scan;
SELECT string_agg(id::text, ',') AS rows_off FROM (
    SELECT c.id FROM vsw c JOIN vsw_parents p ON p.id = c.a1
    WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
    ORDER BY c.vec <=> '[1,0,0]' NULLS FIRST LIMIT 3
) s \gset
COMMIT;
SELECT :'rows_on' AS rows_on, :'rows_off' AS rows_off,
       :'rows_on' = :'rows_off' AS same_rows, :'rows_on' LIKE '6,%' AS null_vector_first;

-- ============================================================
-- paradedb.planner_warnings = 'error'
-- ============================================================

SET paradedb.planner_warnings = 'error';
SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' DESC LIMIT 3;

-- Two declines in one statement: one ERROR with both causes and the HINT of each.
(SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' DESC LIMIT 3)
UNION ALL
(SELECT id FROM vsw WHERE body @@@ 'tax' ORDER BY vec <-> '[1,0,0]' LIMIT 3);
RESET paradedb.planner_warnings;

DROP TABLE vsw_parents;
DROP TABLE vsw;
RESET max_parallel_workers_per_gather;
