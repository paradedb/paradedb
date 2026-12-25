-- Scalar subquery query vectors in Join Scan and `GROUP BY ... ORDER BY MIN(distance)` (#8013).
-- Covers plan assertions, prepared generic plans, NULL/empty subqueries (with and without
-- tiebreakers and elided NULL filters), cardinality errors, LATERAL rescans, multi-table
-- custom_exprs interaction, and MPP parallel execution.

CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

SET max_parallel_workers_per_gather = 0;

CREATE TABLE vsq_queries (
    id integer PRIMARY KEY,
    vec vector(3)
);
INSERT INTO vsq_queries VALUES
    (1, '[1,0,0]'),
    (2, NULL),
    (3, '[0,1,0]');

CREATE TABLE vsq_authors (
    id integer PRIMARY KEY,
    name text,
    tier integer
);
CREATE INDEX vsq_authors_idx ON vsq_authors
    USING paradedb (id, (name::pdb.literal), tier)
    WITH (mutable_segment_rows = 0, layer_sizes = '100MB', background_layer_sizes = '0');

INSERT INTO vsq_authors VALUES
    (1, 'alice', 2),
    (2, 'bob', 2),
    (3, 'carol', 2);
INSERT INTO vsq_authors VALUES
    (4, 'dave', 1),
    (5, 'erin', 2),
    (6, 'frank', 2);

CREATE TABLE vsq_docs (
    id integer PRIMARY KEY,
    author_id integer,
    category integer,
    vec pdb.vector(3)
);
CREATE INDEX vsq_docs_idx ON vsq_docs
    USING paradedb (id, author_id, category, vec pdb.vector_cosine_ops)
    WITH (mutable_segment_rows = 0, layer_sizes = '100MB', background_layer_sizes = '0');

-- Two separate inserts create multiple segments so MPP can distribute work.
INSERT INTO vsq_docs VALUES
    (1, 1, 1, '[1,0,0]'),
    (2, 1, 1, '[0.2,0.8,0]'),
    (3, 2, 1, '[0.9,0.1,0]'),
    (4, 2, 2, '[0.1,0.9,0]'),
    (5, 3, 1, '[0,1,0]');
INSERT INTO vsq_docs VALUES
    (6, 3, 2, '[0,0,1]'),
    (7, 4, 1, '[0.8,0.2,0]'),
    (8, 5, 1, NULL),
    (9, NULL, 1, '[0.99,0.01,0]'),
    (10, 6, 1, '[0.5,0.5,0]');

ANALYZE vsq_authors, vsq_docs, vsq_queries;

-- ============================================================
-- 1. Join Scan: prepared generic plan, NULL subquery, tiebreaker, multi-table filter
-- ============================================================
\pset format unaligned
SET plan_cache_mode = force_generic_plan;

PREPARE vsq_join_nearest(integer) AS
SELECT d.id, a.name
FROM vsq_docs d
JOIN vsq_authors a ON a.id = d.author_id
WHERE a.id @@@ pdb.all() AND a.tier = 2
ORDER BY d.vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector, d.id DESC
LIMIT 3;

DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) EXECUTE vsq_join_nearest(1)' INTO plan;
    ASSERT plan @? '$.** ? (@."Node Type" == "Custom Scan" && @."Custom Plan Provider" == "ParadeDB Join Scan")',
        format('expected ParadeDB Join Scan: %s', plan);
    ASSERT NOT (plan @? '$.** ? (@."Node Type" == "Sort")'),
        format('unexpected Postgres Sort: %s', plan);
END;
$$;

-- Non-NULL subqueries
EXECUTE vsq_join_nearest(1);
EXECUTE vsq_join_nearest(3);
-- Explicit NULL subquery -> distances tie as NULL, tiebreaker d.id DESC orders rows
EXECUTE vsq_join_nearest(2);
-- Empty subquery -> NULL -> tiebreaker d.id DESC orders rows
EXECUTE vsq_join_nearest(0);
DEALLOCATE vsq_join_nearest;

-- NULL subquery without tiebreaker returns LIMIT rows with NULL distance
PREPARE vsq_join_null_notie(integer) AS
SELECT count(*) AS rows_returned, bool_and(dist IS NULL) AS all_null
FROM (
    SELECT d.id, d.vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector AS dist
    FROM vsq_docs d
    JOIN vsq_authors a ON a.id = d.author_id
    WHERE a.id @@@ pdb.all() AND a.tier = 2
    ORDER BY dist
    LIMIT 3
) s;

DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) EXECUTE vsq_join_null_notie(2)' INTO plan;
    ASSERT plan @? '$.** ? (@."Custom Plan Provider" == "ParadeDB Join Scan")',
        format('expected ParadeDB Join Scan: %s', plan);
END;
$$;

EXECUTE vsq_join_null_notie(2);
DEALLOCATE vsq_join_null_notie;

-- Join Scan with a multi-table predicate in custom_exprs alongside an InitPlan query vector
PREPARE vsq_join_multitable(integer) AS
SELECT d.id, a.name
FROM vsq_docs d
JOIN vsq_authors a ON a.id = d.author_id
WHERE a.id @@@ pdb.all() AND d.category < a.tier
ORDER BY d.vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector, d.id DESC
LIMIT 3;

DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) EXECUTE vsq_join_multitable(1)' INTO plan;
    ASSERT plan @? '$.** ? (@."Node Type" == "Custom Scan" && @."Custom Plan Provider" == "ParadeDB Join Scan")',
        format('expected ParadeDB Join Scan: %s', plan);
END;
$$;
EXECUTE vsq_join_multitable(1);
EXECUTE vsq_join_multitable(2);
DEALLOCATE vsq_join_multitable;

RESET plan_cache_mode;

-- Multi-row subquery still raises Postgres cardinality error
SELECT d.id
FROM vsq_docs d
JOIN vsq_authors a ON a.id = d.author_id
WHERE a.id @@@ pdb.all()
ORDER BY d.vec <=> (SELECT vec FROM vsq_queries WHERE id <= 2)::pdb.vector
LIMIT 2;

-- LATERAL rescan alternating vector -> missing (NULL) -> explicit NULL -> vector
PREPARE vsq_join_lateral AS
SELECT src.id AS src_id, nearest.id AS doc_id, nearest.name, nearest.dist IS NULL AS null_dist
FROM (VALUES (1), (0), (2), (3)) AS src(id)
CROSS JOIN LATERAL (
    SELECT d.id, a.name,
           d.vec <=> (SELECT q.vec::text FROM vsq_queries q WHERE q.id = src.id)::pdb.vector AS dist
    FROM vsq_docs d
    JOIN vsq_authors a ON a.id = d.author_id
    WHERE a.id @@@ pdb.all() AND a.tier = 2
    ORDER BY dist, d.id DESC
    LIMIT 1
) nearest
ORDER BY src.id;

DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, FORMAT JSON) EXECUTE vsq_join_lateral' INTO plan;
    ASSERT plan @? '$.** ? (@."Custom Plan Provider" == "ParadeDB Join Scan" && @."Actual Loops" == 4)',
        format('expected Join Scan with 4 loops: %s', plan);
END;
$$;
EXECUTE vsq_join_lateral;
DEALLOCATE vsq_join_lateral;

-- ============================================================
-- 2. GROUP BY key ORDER BY MIN(distance) LIMIT K (standalone & joined)
-- ============================================================
SET plan_cache_mode = force_generic_plan;

PREPARE vsq_agg_standalone(integer) AS
SELECT author_id, round(d::numeric, 5) AS d
FROM (
    SELECT author_id, MIN(vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector) AS d
    FROM vsq_docs
    WHERE author_id IS NOT NULL AND vec IS NOT NULL
    GROUP BY author_id
    ORDER BY d, author_id DESC
    LIMIT 3
) s;

DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) EXECUTE vsq_agg_standalone(1)' INTO plan;
    ASSERT plan @? '$.** ? (@."Node Type" == "Custom Scan" && @."Custom Plan Provider" == "ParadeDB Aggregate Scan")',
        format('expected ParadeDB Aggregate Scan: %s', plan);
    ASSERT plan::text LIKE '%distinct_by=author_id%',
        format('expected distinct_by=author_id in plan: %s', plan);
END;
$$;

-- Non-NULL subqueries
EXECUTE vsq_agg_standalone(1);
EXECUTE vsq_agg_standalone(3);
-- NULL subqueries: must exclude author_id IS NULL (row 9) AND author 5 (only has vec IS NULL, row 8)
EXECUTE vsq_agg_standalone(2);
EXECUTE vsq_agg_standalone(0);
DEALLOCATE vsq_agg_standalone;

-- Standalone grouped search without tiebreaker on NULL subquery
PREPARE vsq_agg_null_notie(integer) AS
SELECT count(*) AS rows_returned, bool_and(d IS NULL) AS all_null
FROM (
    SELECT author_id, MIN(vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector) AS d
    FROM vsq_docs
    WHERE author_id IS NOT NULL AND vec IS NOT NULL
    GROUP BY author_id
    ORDER BY d
    LIMIT 3
) s;

DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) EXECUTE vsq_agg_null_notie(2)' INTO plan;
    ASSERT plan @? '$.** ? (@."Custom Plan Provider" == "ParadeDB Aggregate Scan")',
        format('expected ParadeDB Aggregate Scan: %s', plan);
END;
$$;

EXECUTE vsq_agg_null_notie(2);
DEALLOCATE vsq_agg_null_notie;

-- Joined grouped vector search: GROUP BY d.author_id ORDER BY MIN(d.vec <=> subquery)
PREPARE vsq_agg_join(integer) AS
SELECT author_id, round(d::numeric, 5) AS d
FROM (
    SELECT d.author_id, MIN(d.vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector) AS d
    FROM vsq_docs d
    JOIN vsq_authors a ON a.id = d.author_id
    WHERE a.id @@@ pdb.all() AND a.tier = 2 AND d.vec IS NOT NULL
    GROUP BY d.author_id
    ORDER BY d, d.author_id DESC
    LIMIT 3
) s;

DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) EXECUTE vsq_agg_join(1)' INTO plan;
    ASSERT plan @? '$.** ? (@."Node Type" == "Custom Scan" && @."Custom Plan Provider" == "ParadeDB Aggregate Scan")',
        format('expected ParadeDB Aggregate Scan: %s', plan);
    ASSERT plan::text LIKE '%distinct_by=author_id%',
        format('expected distinct_by=author_id in plan: %s', plan);
END;
$$;

EXECUTE vsq_agg_join(1);
EXECUTE vsq_agg_join(3);
-- NULL subquery: excludes author 4 (tier=1) and author 5 (vec IS NULL)
EXECUTE vsq_agg_join(2);
DEALLOCATE vsq_agg_join;

RESET plan_cache_mode;

-- LATERAL rescan for joined grouped vector search alternating vector -> missing -> NULL -> vector
PREPARE vsq_agg_join_lateral AS
SELECT src.id AS src_id, nearest.author_id, nearest.d IS NULL AS null_dist
FROM (VALUES (1), (0), (2), (3)) AS src(id)
CROSS JOIN LATERAL (
    SELECT d.author_id, MIN(d.vec <=> (SELECT q.vec::text FROM vsq_queries q WHERE q.id = src.id)::pdb.vector) AS d
    FROM vsq_docs d
    JOIN vsq_authors a ON a.id = d.author_id
    WHERE a.id @@@ pdb.all() AND a.tier = 2 AND d.vec IS NOT NULL
    GROUP BY d.author_id
    ORDER BY d, d.author_id DESC
    LIMIT 1
) nearest
ORDER BY src.id;

DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, FORMAT JSON) EXECUTE vsq_agg_join_lateral' INTO plan;
    ASSERT plan @? '$.** ? (@."Custom Plan Provider" == "ParadeDB Aggregate Scan" && @."Actual Loops" == 4)',
        format('expected Aggregate Scan with 4 loops: %s', plan);
END;
$$;
EXECUTE vsq_agg_join_lateral;
DEALLOCATE vsq_agg_join_lateral;

-- ============================================================
-- 3. MPP Parallel Execution (Join Scan + AggregateScan)
-- ============================================================
SET max_parallel_workers_per_gather = 2;
SET parallel_leader_participation = off;
SET paradedb.mpp_min_rows = 0;
SET plan_cache_mode = force_generic_plan;

PREPARE vsq_mpp_join(integer) AS
SELECT d.id, a.name
FROM vsq_docs d
JOIN vsq_authors a ON a.id = d.author_id
WHERE a.id @@@ pdb.all() AND a.tier = 2
ORDER BY d.vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector, d.id DESC
LIMIT 3;

DO $$
DECLARE
    line text;
    plan_text text;
    qid integer;
BEGIN
    FOREACH qid IN ARRAY ARRAY[1, 2] LOOP
        plan_text := '';
        FOR line IN EXECUTE format('EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) EXECUTE vsq_mpp_join(%s)', qid) LOOP
            plan_text := plan_text || line || E'\n';
        END LOOP;
        ASSERT plan_text LIKE '%Custom Scan (ParadeDB Join Scan)%',
            format('expected ParadeDB Join Scan (qid=%s): %s', qid, plan_text);
        ASSERT plan_text LIKE '%DistributedExec%',
            format('expected MPP DistributedExec (qid=%s): %s', qid, plan_text);
    END LOOP;
END;
$$;
EXECUTE vsq_mpp_join(1);
EXECUTE vsq_mpp_join(2);
DEALLOCATE vsq_mpp_join;

PREPARE vsq_mpp_agg_join(integer) AS
SELECT author_id, round(d::numeric, 5) AS d
FROM (
    SELECT d.author_id, MIN(d.vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector) AS d
    FROM vsq_docs d
    JOIN vsq_authors a ON a.id = d.author_id
    WHERE a.id @@@ pdb.all() AND a.tier = 2 AND d.vec IS NOT NULL
    GROUP BY d.author_id
    ORDER BY d, d.author_id DESC
    LIMIT 3
) s;

DO $$
DECLARE
    line text;
    plan_text text;
    qid integer;
BEGIN
    FOREACH qid IN ARRAY ARRAY[1, 2] LOOP
        plan_text := '';
        FOR line IN EXECUTE format('EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) EXECUTE vsq_mpp_agg_join(%s)', qid) LOOP
            plan_text := plan_text || line || E'\n';
        END LOOP;
        ASSERT plan_text LIKE '%Custom Scan (ParadeDB Aggregate Scan)%',
            format('expected ParadeDB Aggregate Scan (qid=%s): %s', qid, plan_text);
        ASSERT plan_text LIKE '%DistributedExec%',
            format('expected MPP DistributedExec (qid=%s): %s', qid, plan_text);
    END LOOP;
END;
$$;
EXECUTE vsq_mpp_agg_join(1);
EXECUTE vsq_mpp_agg_join(2);
DEALLOCATE vsq_mpp_agg_join;

-- ============================================================
-- 4. Edge cases: filter elision variants, ParadeDB InitPlan, EXPLAIN ANALYZE NULL
-- ============================================================
SET max_parallel_workers_per_gather = 0;

-- Filter elision variants on NULL subquery: key-only, and vector-only with $2 param
PREPARE vsq_agg_elide_key_only(integer) AS
SELECT author_id, d IS NULL AS is_null
FROM (
    SELECT author_id, MIN(vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector) AS d
    FROM vsq_docs
    WHERE author_id IS NOT NULL
    GROUP BY author_id
    ORDER BY d, author_id DESC
    LIMIT 3
) s;
-- Author 5 (vec IS NULL) MUST be included here because vec IS NOT NULL was not in WHERE.
EXECUTE vsq_agg_elide_key_only(2);
DEALLOCATE vsq_agg_elide_key_only;

PREPARE vsq_agg_elide_vec_and_param(integer, integer) AS
SELECT author_id, d IS NULL AS is_null
FROM (
    SELECT author_id, MIN(vec <=> (SELECT vec FROM vsq_queries WHERE id = $1)::pdb.vector) AS d
    FROM vsq_docs
    WHERE vec IS NOT NULL AND category = $2
    GROUP BY author_id
    ORDER BY d, author_id DESC
    LIMIT 4
) s;
-- Row 9 (author_id IS NULL, vec IS NOT NULL, category=1) MUST be included; row 8 (vec IS NULL) excluded.
EXECUTE vsq_agg_elide_vec_and_param(2, 1);
DEALLOCATE vsq_agg_elide_vec_and_param;

-- InitPlan that itself scans a ParadeDB index (exercises solve-before-block_on ordering)
SELECT d.id, a.name
FROM vsq_docs d
JOIN vsq_authors a ON a.id = d.author_id
WHERE a.id @@@ pdb.all() AND a.tier = 2
ORDER BY d.vec <=> (SELECT vec FROM vsq_docs WHERE id @@@ pdb.term(1)), d.id DESC
LIMIT 3;

SELECT author_id, round(d::numeric, 5) AS d
FROM (
    SELECT author_id, MIN(vec <=> (SELECT vec FROM vsq_docs WHERE id @@@ pdb.term(1))) AS d
    FROM vsq_docs
    WHERE author_id IS NOT NULL AND vec IS NOT NULL
    GROUP BY author_id
    ORDER BY d, author_id DESC
    LIMIT 3
) s;

-- EXPLAIN ANALYZE on Join Scan with NULL subquery preserves readable Order By line
DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, FORMAT JSON)
        SELECT d.id, a.name
        FROM vsq_docs d
        JOIN vsq_authors a ON a.id = d.author_id
        WHERE a.id @@@ pdb.all() AND a.tier = 2
        ORDER BY d.vec <=> (SELECT vec FROM vsq_queries WHERE id = 2)::pdb.vector, d.id DESC
        LIMIT 3' INTO plan;
    ASSERT plan @? '$.** ? (@."Custom Plan Provider" == "ParadeDB Join Scan" && @."Order By" == "vec <=> vector asc, d.id desc")',
        format('expected Order By line preserved on NULL subquery: %s', plan);
END;
$$;

\pset format aligned
RESET plan_cache_mode;
RESET paradedb.mpp_min_rows;
RESET parallel_leader_participation;
RESET max_parallel_workers_per_gather;

DROP TABLE vsq_docs, vsq_authors, vsq_queries;
