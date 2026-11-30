CREATE EXTENSION IF NOT EXISTS pg_search;

-- As a float8, `r` is 0.10000000149011612 in row 1 and 413491808 in row 2.
CREATE TABLE float_cross_type_filter_t (id int PRIMARY KEY, r real, d double precision);
INSERT INTO float_cross_type_filter_t VALUES
    (1, 0.1, 0.1),
    (2, 413491800, 413491800),
    (3, 2.5, 2.5),
    (4, 0.25, 0.10000000149011612),
    (5, NULL, NULL),
    (6, 'NaN', 'NaN'),
    (7, 'Infinity', 'Infinity');
CREATE INDEX float_cross_type_filter_t_idx ON float_cross_type_filter_t
USING paradedb (id, r, d);

SET max_parallel_workers_per_gather = 0;

-- A real column and a float8 constant that no real equals
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 0.1 ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r <> 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r <> 0.1 ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 0.1 ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r <= 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r <= 0.1 ORDER BY id;

-- An integer constant is a float8 constant for this comparison
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 413491800 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 413491800 ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r < 413491801 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r < 413491801 ORDER BY id;

-- A float8 constant that a real equals
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 0.25 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 0.25 ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r BETWEEN 0.1 AND 2.5 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r BETWEEN 0.1 AND 2.5 ORDER BY id;

-- A float8 constant above every finite real, and NaN
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 1e300 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 1e300 ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 'NaN'::float8 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 'NaN'::float8 ORDER BY id;

-- A float8 array stays in the index when a real equals every element
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r = ANY('{0.25,2.5}'::float8[]) ORDER BY id;
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r = ANY('{0.25,2.5}'::float8[]) ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r > ANY('{0.1,2.5}'::float8[]) ORDER BY id;
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r > ANY('{0.1,2.5}'::float8[]) ORDER BY id;

-- A float8 column and a real constant
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d = 0.1::real ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d = 0.1::real ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d < 0.1::real ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d < 0.1::real ORDER BY id;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND d = ANY('{0.1,2.5}'::real[]) ORDER BY id;
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND d = ANY('{0.1,2.5}'::real[]) ORDER BY id;

-- The Aggregate Scan takes the same filters
SET paradedb.enable_aggregate_custom_scan TO on;
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT COUNT(*) FILTER (WHERE r = 0.1), COUNT(*) FILTER (WHERE r > 0.1)
FROM float_cross_type_filter_t WHERE id @@@ pdb.all();
SELECT COUNT(*) FILTER (WHERE r = 0.1), COUNT(*) FILTER (WHERE r > 0.1)
FROM float_cross_type_filter_t WHERE id @@@ pdb.all();

-- Parity
SET paradedb.enable_aggregate_custom_scan TO off;
SET paradedb.enable_custom_scan TO off;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r <> 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r <= 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 413491800 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r < 413491801 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 0.25 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r BETWEEN 0.1 AND 2.5 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 1e300 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 'NaN'::float8 ORDER BY id;
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r = ANY('{0.25,2.5}'::float8[]) ORDER BY id;
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r > ANY('{0.1,2.5}'::float8[]) ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d = 0.1::real ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d < 0.1::real ORDER BY id;
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND d = ANY('{0.1,2.5}'::real[]) ORDER BY id;
SELECT COUNT(*) FILTER (WHERE r = 0.1), COUNT(*) FILTER (WHERE r > 0.1)
FROM float_cross_type_filter_t WHERE id @@@ pdb.all();

RESET paradedb.enable_custom_scan;
RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
DROP TABLE float_cross_type_filter_t;
