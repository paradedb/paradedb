-- =====================================================================
-- JoinScan with LATERAL unnest(...) WITH ORDINALITY (issue #8176).
--
-- The ordinality column must hold each element's 1-based position within
-- its source array, not the element itself. Every query runs twice: once
-- through JoinScan and once with JoinScan disabled, and both result sets
-- must match.
--
-- Arrays are deliberately unsorted and contain duplicates, so a position
-- column that is really a copy of the element, or a source array that came
-- back reordered or deduplicated, shows up as a mismatch.
-- =====================================================================

CREATE EXTENSION IF NOT EXISTS pg_search;
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_range_partitioned_join TO off;

CREATE TABLE ord_t (
    id SERIAL PRIMARY KEY,
    nums INT[],
    tags TEXT[],
    body TEXT
);

INSERT INTO ord_t (nums, tags, body) VALUES
    (ARRAY[20, 10],         ARRAY['red', 'blue'],          'body'),
    (ARRAY[30],             ARRAY['green'],                'body'),
    (ARRAY[5, 1, 5, 3],     ARRAY['zeta', 'alpha', 'zeta'], 'body'),
    (ARRAY[]::INT[],        ARRAY[]::TEXT[],               'body'),
    (NULL,                  NULL,                          'body'),
    (ARRAY[7, 8],           ARRAY['x', 'y'],               'other');

CREATE INDEX ord_t_idx ON ord_t
USING paradedb (id, nums, (tags::pdb.literal), body);

-- =====================================================================
-- TEST 1: the reproduction from the issue (with `t.n` added to ORDER BY
-- so rows with equal elements come out in a deterministic order)
-- =====================================================================
EXPLAIN (COSTS OFF)
SELECT p.id, t.t, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.t, t.n LIMIT 10;

SELECT p.id, t.t, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.t, t.n LIMIT 10;

SET paradedb.enable_join_custom_scan = off;
SELECT p.id, t.t, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.t, t.n LIMIT 10;
RESET paradedb.enable_join_custom_scan;

-- =====================================================================
-- TEST 2: ORDER BY the ordinality column (duplicates in the array)
-- =====================================================================
EXPLAIN (COSTS OFF)
SELECT p.id, t.n, t.t
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n LIMIT 20;

SELECT p.id, t.n, t.t
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n LIMIT 20;

SET paradedb.enable_join_custom_scan = off;
SELECT p.id, t.n, t.t
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n LIMIT 20;
RESET paradedb.enable_join_custom_scan;

-- =====================================================================
-- TEST 3: filter on the ordinality column
-- =====================================================================
SELECT p.id, t.t, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body' AND t.n = 1
ORDER BY p.id LIMIT 10;

SET paradedb.enable_join_custom_scan = off;
SELECT p.id, t.t, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body' AND t.n = 1
ORDER BY p.id LIMIT 10;
RESET paradedb.enable_join_custom_scan;

-- =====================================================================
-- TEST 4: only the ordinality column is projected
-- =====================================================================
SELECT p.id, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n LIMIT 20;

SET paradedb.enable_join_custom_scan = off;
SELECT p.id, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n LIMIT 20;
RESET paradedb.enable_join_custom_scan;

-- =====================================================================
-- TEST 5: LEFT JOIN LATERAL keeps empty / NULL arrays with NULL ordinality
-- =====================================================================
EXPLAIN (COSTS OFF)
SELECT p.id, t.t, t.n
FROM ord_t p LEFT JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n) ON true
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n NULLS LAST LIMIT 20;

SELECT p.id, t.t, t.n
FROM ord_t p LEFT JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n) ON true
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n NULLS LAST LIMIT 20;

SET paradedb.enable_join_custom_scan = off;
SELECT p.id, t.t, t.n
FROM ord_t p LEFT JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n) ON true
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n NULLS LAST LIMIT 20;
RESET paradedb.enable_join_custom_scan;

-- =====================================================================
-- TEST 6: text array (dictionary-encoded fast field)
-- =====================================================================
SELECT p.id, t.tag, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.tags) WITH ORDINALITY AS t(tag, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n LIMIT 20;

SET paradedb.enable_join_custom_scan = off;
SELECT p.id, t.tag, t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.tags) WITH ORDINALITY AS t(tag, n)
WHERE p.body @@@ 'body'
ORDER BY p.id, t.n LIMIT 20;
RESET paradedb.enable_join_custom_scan;

-- =====================================================================
-- TEST 7: DISTINCT over the ordinality column
-- =====================================================================
SELECT DISTINCT t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY t.n LIMIT 10;

SET paradedb.enable_join_custom_scan = off;
SELECT DISTINCT t.n
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
ORDER BY t.n LIMIT 10;
RESET paradedb.enable_join_custom_scan;

-- =====================================================================
-- TEST 8: plain unnest (no ordinality) is unchanged
-- =====================================================================
SELECT p.id, t
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) AS t
WHERE p.body @@@ 'body'
ORDER BY p.id, t LIMIT 20;

-- =====================================================================
-- TEST 9: aggregate over the ordinality column. AggregateScan does not
-- model WITH ORDINALITY and must leave the query to another plan.
-- =====================================================================
SET paradedb.enable_aggregate_custom_scan TO on;
SELECT t.n, COUNT(*)
FROM ord_t p CROSS JOIN LATERAL unnest(p.nums) WITH ORDINALITY AS t(t, n)
WHERE p.body @@@ 'body'
GROUP BY t.n
ORDER BY t.n;
RESET paradedb.enable_aggregate_custom_scan;

-- =====================================================================
-- Cleanup
-- =====================================================================
DROP TABLE ord_t CASCADE;
RESET max_parallel_workers_per_gather;
RESET paradedb.enable_range_partitioned_join;
