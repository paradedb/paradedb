-- Every HINT of the vector ORDER BY warning gives a query to write instead. Each one runs here with
-- paradedb.planner_warnings = 'error', so a rewrite that still falls back to a PostgreSQL sort
-- fails, and its plan shows the ParadeDB index ordering the rows. The cases follow the reasons in
-- vector_sort_warnings.

CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

\set VERBOSITY default
SET max_parallel_workers_per_gather = 0;

-- The rows of vector_sort_warnings, plus a text column indexed with the literal tokenizer.
CREATE TABLE vsh (
    id     int PRIMARY KEY,
    body   text,
    tag    text,
    rating int,
    a1     int,
    a2     int,
    a3     int,
    a4     int,
    vec    vector(3)
);

INSERT INTO vsh VALUES
    (1, 'tax',                                    'alpha', 5, 1, 1, 1, 1, '[1,0,0]'),
    (2, 'tax return',                             'beta',  4, 1, 2, 1, 2, '[0.9,0.1,0]'),
    (3, 'tax refund and tax credit for the year', 'gamma', 3, 2, 1, 2, 1, '[0.5,0.5,0]'),
    (4, 'property tax assessment notice',         'delta', 2, 2, 2, 2, 2, '[0,1,0]'),
    (5, 'sales tax on a long list of goods',      'alpha', 1, 1, 1, 2, 2, '[-1,0.1,0]'),
    (6, 'tax deadline extension',                 'beta',  3, 2, 2, 1, 1, NULL);

CREATE INDEX vsh_idx ON vsh
    USING paradedb (id, body, (tag::pdb.literal), rating, a1, a2, a3, a4, vec vector_cosine_ops)
    WITH (mutable_segment_rows = 0, layer_sizes = '0', background_layer_sizes = '0');

-- The same vectors under an index built for L2 distance.
CREATE TABLE vsh_l2 (
    id  int PRIMARY KEY,
    vec vector(3)
);

INSERT INTO vsh_l2 SELECT id, vec FROM vsh;

CREATE INDEX vsh_l2_idx ON vsh_l2
    USING paradedb (id, vec vector_l2_ops)
    WITH (mutable_segment_rows = 0, layer_sizes = '0', background_layer_sizes = '0');

CREATE TABLE vsh_parents (
    id   int NOT NULL,
    name text NOT NULL
);

INSERT INTO vsh_parents VALUES (1, 'first'), (2, 'second');

CREATE INDEX vsh_parents_idx ON vsh_parents USING paradedb (id, name);

ANALYZE vsh, vsh_l2, vsh_parents;

SET paradedb.planner_warnings = 'error';

-- ============================================================
-- Base Scan
-- ============================================================

-- Descending, ColumnExpression, ScoreSelected, MetricMismatch: ORDER BY the bare distance with
-- the index's operator, ascending, without a cast and without pdb.score().
EXPLAIN (COSTS OFF)
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' LIMIT 3;
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' LIMIT 3;

-- NotFirstKey: the distance first, then sortable index columns.
EXPLAIN (COSTS OFF)
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', rating LIMIT 3;
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', rating LIMIT 3;

-- NullsFirst: NULLS LAST, and the rows with a NULL vector in their own query.
EXPLAIN (COSTS OFF)
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' NULLS LAST LIMIT 3;
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]' NULLS LAST LIMIT 3;
SELECT id FROM vsh WHERE vec IS NULL ORDER BY id;

-- TooManyKeys: the distance and at most 4 tiebreakers.
EXPLAIN (COSTS OFF)
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', id, rating, a1, a2 LIMIT 3;
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', id, rating, a1, a2 LIMIT 3;

-- ScoreTiebreak: a sortable index column breaks distance ties.
EXPLAIN (COSTS OFF)
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', id LIMIT 3;
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', id LIMIT 3;

-- TiebreakerNotSortable: a text tiebreaker indexed with the literal tokenizer.
EXPLAIN (COSTS OFF)
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', tag LIMIT 3;
SELECT id FROM vsh WHERE body @@@ 'tax' ORDER BY vec <=> '[1,0,0]', tag LIMIT 3;

-- ScoreTiebreak, ScoreSelected: BM25 and distance ranked together with reciprocal rank fusion.
EXPLAIN (COSTS OFF)
WITH text AS (
    SELECT id, RANK() OVER (ORDER BY pdb.score(id) DESC, id) AS rank
    FROM vsh
    WHERE body ||| 'tax'
    ORDER BY pdb.score(id) DESC, id
    LIMIT 5
),
vector AS (
    SELECT id, RANK() OVER (ORDER BY vec <=> '[1,0,0]', id) AS rank
    FROM vsh
    WHERE id @@@ pdb.all()
    ORDER BY vec <=> '[1,0,0]', id
    LIMIT 5
),
fused AS (
    SELECT id, sum(weight) AS score
    FROM (
        SELECT id, 1.0 / (60 + rank) AS weight FROM text
        UNION ALL
        SELECT id, 1.0 / (60 + rank) AS weight FROM vector
    ) u
    GROUP BY id
)
SELECT id, round(score, 6) AS score FROM fused ORDER BY score DESC, id LIMIT 5;
WITH text AS (
    SELECT id, RANK() OVER (ORDER BY pdb.score(id) DESC, id) AS rank
    FROM vsh
    WHERE body ||| 'tax'
    ORDER BY pdb.score(id) DESC, id
    LIMIT 5
),
vector AS (
    SELECT id, RANK() OVER (ORDER BY vec <=> '[1,0,0]', id) AS rank
    FROM vsh
    WHERE id @@@ pdb.all()
    ORDER BY vec <=> '[1,0,0]', id
    LIMIT 5
),
fused AS (
    SELECT id, sum(weight) AS score
    FROM (
        SELECT id, 1.0 / (60 + rank) AS weight FROM text
        UNION ALL
        SELECT id, 1.0 / (60 + rank) AS weight FROM vector
    ) u
    GROUP BY id
)
SELECT id, round(score, 6) AS score FROM fused ORDER BY score DESC, id LIMIT 5;

-- WrappedDistance: ORDER BY the distance, and the similarity in the SELECT list.
EXPLAIN (COSTS OFF)
SELECT id, round((1 - (vec <=> '[1,0,0]'))::numeric, 4) AS similarity
FROM vsh ORDER BY vec <=> '[1,0,0]' LIMIT 3;
SELECT id, round((1 - (vec <=> '[1,0,0]'))::numeric, 4) AS similarity
FROM vsh ORDER BY vec <=> '[1,0,0]' LIMIT 3;

-- MetricMismatch: an index built for the query's operator.
EXPLAIN (COSTS OFF)
SELECT id FROM vsh_l2 ORDER BY vec <-> '[1,0,0]' LIMIT 3;
SELECT id FROM vsh_l2 ORDER BY vec <-> '[1,0,0]' LIMIT 3;

-- QueryVectorFromRow: a bind parameter, planned without its value.
PREPARE vsh_nearest(vector) AS SELECT id FROM vsh ORDER BY vec <=> $1 LIMIT 3;
SET plan_cache_mode = force_generic_plan;
EXPLAIN (COSTS OFF) EXECUTE vsh_nearest('[1,0,0]');
EXECUTE vsh_nearest('[1,0,0]');

-- QueryVectorVolatile: the query vector computed first, then passed as a bind parameter.
SELECT (CASE WHEN random() < 2 THEN '[0,1,0]'::vector END)::text AS query_vector \gset
EXECUTE vsh_nearest(:'query_vector');
RESET plan_cache_mode;

-- QueryVectorFromRow: on a single table, a scalar subquery that does not reference the outer query.
EXPLAIN (COSTS OFF)
SELECT id FROM vsh ORDER BY vec <=> (SELECT vec FROM vsh WHERE id = 4) LIMIT 3;
SELECT id FROM vsh ORDER BY vec <=> (SELECT vec FROM vsh WHERE id = 4) LIMIT 3;

-- ============================================================
-- Join Scan
-- ============================================================

-- NotFirstKey, NullsFirst: the distance first, ascending, then a sortable column of its table.
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsh c JOIN vsh_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]', c.rating LIMIT 3;
SELECT c.id FROM vsh c JOIN vsh_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]', c.rating LIMIT 3;

-- TiebreakerNotSortable: a text tiebreaker indexed with the literal tokenizer.
EXPLAIN (COSTS OFF)
SELECT c.id FROM vsh c JOIN vsh_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]', c.tag LIMIT 3;
SELECT c.id FROM vsh c JOIN vsh_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> '[1,0,0]', c.tag LIMIT 3;

-- QueryVectorFromRow: in a join, the query vector as a bind parameter or uncorrelated scalar subquery.
PREPARE vsh_join_nearest(vector) AS
SELECT c.id FROM vsh c JOIN vsh_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> $1 LIMIT 3;
SET plan_cache_mode = force_generic_plan;
EXPLAIN (COSTS OFF) EXECUTE vsh_join_nearest('[1,0,0]');
EXECUTE vsh_join_nearest('[1,0,0]');
RESET plan_cache_mode;

EXPLAIN (COSTS OFF)
SELECT c.id FROM vsh c JOIN vsh_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> (SELECT vec FROM vsh WHERE id = 4) LIMIT 3;
SELECT c.id FROM vsh c JOIN vsh_parents p ON p.id = c.a1
WHERE c.id @@@ pdb.all() AND p.id @@@ pdb.all()
ORDER BY c.vec <=> (SELECT vec FROM vsh WHERE id = 4) LIMIT 3;

DEALLOCATE ALL;
RESET paradedb.planner_warnings;
DROP TABLE vsh_parents;
DROP TABLE vsh_l2;
DROP TABLE vsh;
RESET max_parallel_workers_per_gather;
