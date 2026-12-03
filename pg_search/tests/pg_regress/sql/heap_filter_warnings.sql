-- Planner warnings when a chosen ParadeDB scan uses an uncovered heap filter.
CREATE EXTENSION IF NOT EXISTS pg_search;
SET max_parallel_workers_per_gather = 0;
SET enable_indexscan = off;

SHOW paradedb.heap_filter_warnings;

CREATE TABLE hfw_items (
    id int PRIMARY KEY,
    body text COLLATE "C",
    category text,
    unindexed_flag boolean,
    unindexed_score int,
    covered_tag text
);

INSERT INTO hfw_items
SELECT
    i,
    'database search item ' || i,
    CASE WHEN i % 2 = 0 THEN 'even' ELSE 'odd' END,
    (i % 3 = 0),
    i % 10,
    'tag' || (i % 50)
FROM generate_series(1, 2000) i;

-- Deliberately omit unindexed_flag, unindexed_score, and covered_tag from the ParadeDB index.
CREATE INDEX hfw_items_idx ON hfw_items
USING paradedb (id, body, (category::pdb.literal))
WITH (target_segment_count = 1);

-- Separate btree index on covered_tag for Bitmap Intersection.
CREATE INDEX hfw_items_covered_tag_idx ON hfw_items (covered_tag text_pattern_ops);

CREATE TABLE hfw_orders (
    id int PRIMARY KEY,
    item_id int,
    note text,
    unindexed_priority int
);

INSERT INTO hfw_orders
SELECT
    i,
    i,
    'order note ' || i,
    i % 5
FROM generate_series(1, 2000) i;

CREATE INDEX hfw_orders_idx ON hfw_orders
USING paradedb (id, item_id, note)
WITH (target_segment_count = 1);

VACUUM ANALYZE hfw_items;
VACUUM ANALYZE hfw_orders;

-- ============================================================================
-- 1. Indexed-only query: no heap filter warning.
-- ============================================================================
EXPLAIN (COSTS OFF)
SELECT id FROM hfw_items WHERE body ||| 'database' AND category === 'even' ORDER BY id LIMIT 3;
SELECT id FROM hfw_items WHERE body ||| 'database' AND category === 'even' ORDER BY id LIMIT 3;

-- ============================================================================
-- 2. BaseScan uncovered heap filter: EXPLAIN, EXPLAIN ANALYZE, and SELECT.
-- ============================================================================
EXPLAIN (COSTS OFF)
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;

-- Multiple uncovered predicates: plural label and deterministic sorted ordering.
EXPLAIN (COSTS OFF)
SELECT id FROM hfw_items
WHERE body ||| 'database' AND unindexed_score > 5 AND unindexed_flag
ORDER BY id LIMIT 3;

-- ============================================================================
-- 3. AggregateScan (Tantivy single-table, FILTER, and DataFusion join aggregate).
-- ============================================================================
EXPLAIN (COSTS OFF)
SELECT count(*) FROM hfw_items WHERE body ||| 'database' AND unindexed_flag;
SELECT count(*) FROM hfw_items WHERE body ||| 'database' AND unindexed_flag;

-- Aggregate FILTER (WHERE ...) on an unindexed column.
EXPLAIN (COSTS OFF)
SELECT count(*) FILTER (WHERE unindexed_score > 7) FROM hfw_items WHERE body ||| 'database';
SELECT count(*) FILTER (WHERE unindexed_score > 7) FROM hfw_items WHERE body ||| 'database';

-- DataFusion join aggregate with uncovered heap filters on joined tables.
EXPLAIN (COSTS OFF)
SELECT i.category, count(*)
FROM hfw_items i
JOIN hfw_orders o ON i.id = o.item_id
WHERE i.body ||| 'database' AND i.unindexed_flag AND o.unindexed_priority > 2
GROUP BY i.category
ORDER BY i.category;

SELECT i.category, count(*)
FROM hfw_items i
JOIN hfw_orders o ON i.id = o.item_id
WHERE i.body ||| 'database' AND i.unindexed_flag AND o.unindexed_priority > 2
GROUP BY i.category
ORDER BY i.category;

-- ============================================================================
-- 4. JoinScan uncovered heap filter (including DataFusion physical plan EXPLAIN).
-- ============================================================================
EXPLAIN (COSTS OFF)
SELECT i.id, o.id
FROM hfw_items i
JOIN hfw_orders o ON i.id = o.item_id
WHERE i.body ||| 'database' AND i.unindexed_flag AND o.note ||| 'order'
ORDER BY i.id LIMIT 3;

SELECT i.id, o.id
FROM hfw_items i
JOIN hfw_orders o ON i.id = o.item_id
WHERE i.body ||| 'database' AND i.unindexed_flag AND o.note ||| 'order'
ORDER BY i.id LIMIT 3;

-- ============================================================================
-- 5. Bitmap Intersection (uses_tid_bitmap = true) must NOT warn.
-- ============================================================================
-- Exact bitmap intersection (recheck_filters): no warning.
EXPLAIN (COSTS OFF)
SELECT id FROM hfw_items
WHERE body ||| 'database' AND covered_tag = 'tag3'
ORDER BY id LIMIT 3;
SELECT id FROM hfw_items
WHERE body ||| 'database' AND covered_tag = 'tag3'
ORDER BY id LIMIT 3;

-- Lossy bitmap intersection (always_filters with uses_tid_bitmap = true): no warning.
EXPLAIN (COSTS OFF)
SELECT id FROM hfw_items
WHERE body ||| 'database' AND starts_with(covered_tag, 'tag13')
ORDER BY id LIMIT 3;

-- Mixed: one covered by bitmap intersection + one uncovered -> warns ONLY for uncovered.
EXPLAIN (COSTS OFF)
SELECT id FROM hfw_items
WHERE body ||| 'database' AND covered_tag = 'tag3' AND unindexed_flag
ORDER BY id LIMIT 3;

-- ============================================================================
-- 6. GUC controls: heap_filter_warnings = off vs planner_warnings = 'off'.
-- ============================================================================
-- Disabling heap_filter_warnings suppresses heap filter warnings...
SET paradedb.heap_filter_warnings = off;
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;
-- ...while keeping other planner_warnings (e.g. Top K) active.
EXPLAIN (COSTS OFF)
SELECT id FROM hfw_items WHERE body ||| 'database' ORDER BY body LIMIT 1;
RESET paradedb.heap_filter_warnings;

-- planner_warnings = 'off' also suppresses heap filter warnings.
SET paradedb.planner_warnings = 'off';
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;
RESET paradedb.planner_warnings;

-- ============================================================================
-- 7. planner_warnings = 'error' interaction.
-- ============================================================================
SET paradedb.planner_warnings = 'error';

-- Plan-only EXPLAIN downgrades error to WARNING.
EXPLAIN (COSTS OFF)
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;

-- EXPLAIN ANALYZE and SELECT raise ERROR.
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;

-- Turning off heap_filter_warnings prevents the error even under planner_warnings = 'error'.
SET paradedb.heap_filter_warnings = off;
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;

RESET paradedb.heap_filter_warnings;
RESET paradedb.planner_warnings;

-- ============================================================================
-- 8. Generic cached plans: SET and SET LOCAL rollback must invalidate cache.
-- ============================================================================
SET plan_cache_mode = force_generic_plan;
SET paradedb.heap_filter_warnings = off;
PREPARE hfw_cached AS
SELECT id FROM hfw_items WHERE body ||| 'database' AND unindexed_flag ORDER BY id LIMIT 3;
-- Planned with warnings off: silent.
EXECUTE hfw_cached;

-- Re-enabling heap_filter_warnings invalidates the cached plan so it warns.
SET paradedb.heap_filter_warnings = on;
EXECUTE hfw_cached;

-- Error mode + SET LOCAL off -> COMMIT restores on and invalidates cached plan.
SET paradedb.planner_warnings = 'error';
BEGIN;
SET LOCAL paradedb.heap_filter_warnings = off;
EXECUTE hfw_cached;
COMMIT;
EXECUTE hfw_cached;

-- Error mode + SET LOCAL off -> ROLLBACK restores on and invalidates cached plan.
BEGIN;
SET LOCAL paradedb.heap_filter_warnings = off;
EXECUTE hfw_cached;
ROLLBACK;
EXECUTE hfw_cached;

DEALLOCATE hfw_cached;
RESET plan_cache_mode;
RESET paradedb.planner_warnings;
RESET paradedb.heap_filter_warnings;
RESET enable_indexscan;

DROP TABLE hfw_orders;
DROP TABLE hfw_items;
