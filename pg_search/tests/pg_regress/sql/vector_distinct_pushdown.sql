-- Distinct vector top-K: `GROUP BY key ORDER BY MIN(vec <op> q) LIMIT K` under
-- `paradedb.enable_vector_distinct_pushdown`.
--
-- The scan returns one row per key, its nearest, and the aggregate keeps the best per key.
-- Every pushed query is compared with the same query under custom scans off, distances
-- rounded to 5 decimals. The table has keys with several chunks, a NULL key, rows with no
-- vector, and a key whose nearest chunk equals the query vector.

CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

CREATE TABLE vdp (
    id     int PRIMARY KEY,
    doc_id int,
    vec    vector(3)
);

INSERT INTO vdp VALUES
    (1,  1,    '[1,    0,    0]'),
    (2,  1,    '[0,    1,    0]'),
    (3,  1,    '[0.5,  0.5,  0]'),
    (4,  2,    '[0.9,  0.1,  0]'),
    (5,  2,    '[0.95, 0.05, 0]'),
    (6,  3,    '[0,    0,    1]'),
    (7,  3,    '[0.2,  0,    0.8]'),
    (8,  3,    NULL),
    (9,  4,    '[0.7,  0.7,  0]'),
    (10, NULL, '[0.99, 0,    0.01]'),
    (11, NULL, '[0,    0.9,  0.1]'),
    (12, 5,    '[-1,   0,    0]'),
    (13, 6,    '[0.6,  0,    0.4]'),
    (14, 6,    '[0.6,  0.1,  0.3]');

CREATE TABLE vdp_docs (
    id       int PRIMARY KEY,
    category text
);

INSERT INTO vdp_docs VALUES
    (1, 'drop'),
    (2, 'drop'),
    (3, 'keep'),
    (4, 'keep'),
    (5, 'keep'),
    (6, 'keep');

CREATE INDEX vdp_docs_idx ON vdp_docs USING paradedb (id, category);

-- The query's keys and distances as one string, pushed and with custom scans off.
CREATE FUNCTION vdp_compare(q text)
RETURNS TABLE (pushed text, reference text, same boolean)
LANGUAGE plpgsql AS $$
DECLARE
    listed constant text := 'SELECT string_agg(format(''%%s:%%s'', coalesce(k::text, ''NULL''), '
        'round(d::numeric, 5)), '', '') FROM (%s) s(k, d)';
BEGIN
    EXECUTE format(listed, q) INTO pushed;
    SET LOCAL paradedb.enable_custom_scan = off;
    SET LOCAL paradedb.enable_aggregate_custom_scan = off;
    SET LOCAL paradedb.enable_join_custom_scan = off;
    EXECUTE format(listed, q) INTO reference;
    same := pushed IS NOT DISTINCT FROM reference;
    RETURN NEXT;
END
$$;

SET paradedb.enable_vector_distinct_pushdown = on;

-- ============================================================
-- vector_l2_ops
-- ============================================================
CREATE INDEX vdp_idx ON vdp USING paradedb (id, doc_id, vec vector_l2_ops);

-- Key 1's nearest chunk is the query vector: its distance is 0, not NaN.
\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp GROUP BY doc_id ORDER BY d, doc_id LIMIT 5'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');
-- The scan's Vector Search counters, with the distinct key's.
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF) :q;

-- OFFSET, a search predicate, and the distance as the only sort key.
\set q 'SELECT doc_id, MIN(vec <-> ''[0,0,1]'') AS d FROM vdp WHERE id @@@ pdb.all() GROUP BY doc_id ORDER BY d LIMIT 3 OFFSET 1'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- A query vector bound as a parameter.
PREPARE vdp_prep(vector) AS
SELECT doc_id, MIN(vec <-> $1) AS d FROM vdp GROUP BY doc_id ORDER BY d, doc_id LIMIT 4;
SET plan_cache_mode = force_generic_plan;
EXPLAIN (COSTS OFF) EXECUTE vdp_prep('[0,1,0]');
CREATE TEMP TABLE vdp_prepared AS EXECUTE vdp_prep('[0,1,0]');
RESET plan_cache_mode;
DEALLOCATE vdp_prep;
SELECT string_agg(format('%s:%s', coalesce(doc_id::text, 'NULL'), round(d::numeric, 5)), ', ') AS prepared
FROM vdp_prepared;
\set q 'SELECT doc_id, MIN(vec <-> ''[0,1,0]'') AS d FROM vdp GROUP BY doc_id ORDER BY d, doc_id LIMIT 4'
SELECT * FROM vdp_compare(:'q');
DROP TABLE vdp_prepared;

-- ============================================================
-- Under a join: the key is the vector table's join key, and the join drops the three
-- nearest keys, so the scan reads past a window of K keys.
-- ============================================================
SET paradedb.enable_join_custom_scan = on;
SET paradedb.limit_fetch_multiplier = 1;

\set q 'SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdp c JOIN vdp_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' GROUP BY c.doc_id ORDER BY d, c.doc_id LIMIT 4'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

RESET paradedb.limit_fetch_multiplier;

-- ============================================================
-- Shapes that plan as without the setting
-- ============================================================
-- A second aggregate.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d, count(*) FROM vdp GROUP BY doc_id ORDER BY d LIMIT 3;

-- Two group columns.
EXPLAIN (COSTS OFF)
SELECT doc_id, id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id, id ORDER BY d LIMIT 3;

-- HAVING.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id HAVING MIN(vec <-> '[1,0,0]') < 1
ORDER BY d LIMIT 3;

-- Descending distance.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id ORDER BY d DESC LIMIT 3;

-- The key before the distance.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id ORDER BY doc_id, d LIMIT 3;

-- No LIMIT.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id ORDER BY d;

-- A LIMIT bound as a parameter.
PREPARE vdp_limit(int) AS
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id ORDER BY d LIMIT $1;
SET plan_cache_mode = force_generic_plan;
EXPLAIN (COSTS OFF) EXECUTE vdp_limit(3);
RESET plan_cache_mode;
DEALLOCATE vdp_limit;

-- A FILTER clause.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') FILTER (WHERE id > 1) AS d FROM vdp GROUP BY doc_id
ORDER BY d LIMIT 3;

-- MAX of the distance.
EXPLAIN (COSTS OFF)
SELECT doc_id, MAX(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id ORDER BY d LIMIT 3;

-- Grouped by a column of the other table.
EXPLAIN (COSTS OFF)
SELECT p.id, MIN(c.vec <-> '[1,0,0]') AS d FROM vdp c JOIN vdp_docs p ON c.doc_id = p.id
WHERE p.category @@@ 'keep' GROUP BY p.id ORDER BY d LIMIT 3;

-- A join condition on the vector table beyond the equi-key.
EXPLAIN (COSTS OFF)
SELECT c.doc_id, MIN(c.vec <-> '[1,0,0]') AS d FROM vdp c JOIN vdp_docs p ON c.doc_id = p.id AND c.id > p.id
WHERE p.category @@@ 'keep' GROUP BY c.doc_id ORDER BY d LIMIT 3;

-- The setting off.
SET paradedb.enable_vector_distinct_pushdown = off;
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id ORDER BY d, doc_id LIMIT 5;
SET paradedb.enable_vector_distinct_pushdown = on;

DROP INDEX vdp_idx;

-- ============================================================
-- vector_cosine_ops: key 5's chunk points away from the query, distance 2.
-- ============================================================
CREATE INDEX vdp_idx ON vdp USING paradedb (id, doc_id, vec vector_cosine_ops);

\set q 'SELECT doc_id, MIN(vec <=> ''[-1,0,0]'') AS d FROM vdp GROUP BY doc_id ORDER BY d, doc_id LIMIT 7'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- The operator must match the index's metric.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY doc_id ORDER BY d LIMIT 3;

DROP INDEX vdp_idx;

-- ============================================================
-- vector_ip_ops: distances are negated inner products.
-- ============================================================
CREATE INDEX vdp_idx ON vdp USING paradedb (id, doc_id, vec vector_ip_ops);

\set q 'SELECT doc_id, MIN(vec <#> ''[1,0.5,0]'') AS d FROM vdp GROUP BY doc_id ORDER BY d, doc_id LIMIT 4'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

RESET paradedb.enable_vector_distinct_pushdown;
RESET paradedb.enable_join_custom_scan;
DROP FUNCTION vdp_compare;
DROP TABLE vdp;
DROP TABLE vdp_docs;
