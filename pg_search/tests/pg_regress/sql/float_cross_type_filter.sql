CREATE EXTENSION IF NOT EXISTS pg_search;

-- As a float8, `r` is 0.10000000149011612 in row 1 and 413491808 in row 2.
CREATE TABLE float_cross_type_filter_t (id int PRIMARY KEY, r real, d double precision);
INSERT INTO float_cross_type_filter_t VALUES
    (1, 0.1, 0.1),
    (2, 413491800, 413491800),
    (3, 2.5, 2.5),
    (4, 0.25, 0.10000000149011612),
    (5, NULL, NULL);
CREATE INDEX float_cross_type_filter_t_idx ON float_cross_type_filter_t
USING paradedb (id, r, d);

SET max_parallel_workers_per_gather = 0;

-- No real equals 0.1
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 0.1 ORDER BY id;

EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r <> 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r <> 0.1 ORDER BY id;

EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 0.1 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 0.1 ORDER BY id;

-- An integer constant is a float8 constant for this comparison
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 413491800 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 413491800 ORDER BY id;

EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r < 413491801 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r < 413491801 ORDER BY id;

-- A real equals 2.5
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 2.5 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 2.5 ORDER BY id;

-- A float8 column and a real constant
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d = 0.1::real ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d = 0.1::real ORDER BY id;

-- An array of the other float type
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r = ANY('{0.1,2.5}'::float8[]) ORDER BY id;
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r = ANY('{0.1,2.5}'::float8[]) ORDER BY id;

-- A parameter of a generic plan has no value yet. Postgres evaluates the comparison of a real
-- column, and the index evaluates the comparison of a float8 column.
SET plan_cache_mode TO force_generic_plan;
PREPARE float_cross_type_filter_r(float8) AS
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > $1 ORDER BY id;
EXPLAIN (COSTS OFF, TIMING OFF) EXECUTE float_cross_type_filter_r(0.1);
EXECUTE float_cross_type_filter_r(0.1);
DEALLOCATE float_cross_type_filter_r;

PREPARE float_cross_type_filter_d(real) AS
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d < $1 ORDER BY id;
EXPLAIN (COSTS OFF, TIMING OFF) EXECUTE float_cross_type_filter_d(0.1);
EXECUTE float_cross_type_filter_d(0.1);
DEALLOCATE float_cross_type_filter_d;
RESET plan_cache_mode;

-- With filter pushdown off, a window aggregate reads the filter before Postgres folds the cast of 0.1
SET paradedb.enable_filter_pushdown TO off;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb) OVER ()
FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 0.1 ORDER BY id LIMIT 3;
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb) OVER ()
FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r > 0.1 ORDER BY id LIMIT 3;
RESET paradedb.enable_filter_pushdown;

-- The same filters in the Aggregate Scan
SET paradedb.enable_aggregate_custom_scan TO on;
EXPLAIN (COSTS OFF, TIMING OFF)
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
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 413491800 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r < 413491801 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND r = 2.5 ORDER BY id;
SELECT id FROM float_cross_type_filter_t WHERE id @@@ pdb.all() AND d = 0.1::real ORDER BY id;
SELECT id FROM float_cross_type_filter_t
WHERE id @@@ pdb.all() AND r = ANY('{0.1,2.5}'::float8[]) ORDER BY id;
SELECT COUNT(*) FILTER (WHERE r = 0.1), COUNT(*) FILTER (WHERE r > 0.1)
FROM float_cross_type_filter_t WHERE id @@@ pdb.all();

RESET paradedb.enable_custom_scan;
RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
DROP TABLE float_cross_type_filter_t;
