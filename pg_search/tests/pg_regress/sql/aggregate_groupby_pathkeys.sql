-- A GROUP BY without a matching ORDER BY, below a node that needs sorted input.
-- The Aggregate Scan returns un-ordered grouping levels in doc-count order, so
-- it must only declare pathkeys from `sort_pathkeys` that it actually sorts by.
-- When it declared `group_pathkeys`, PostgreSQL added no Sort, and INTERSECT,
-- merge joins, window functions, and outer ORDER BY returned wrong results (#6616).

\i common/common_setup.sql

CREATE TABLE groupby_pathkeys_items (
    id INTEGER PRIMARY KEY,
    group_id INTEGER NOT NULL,
    sub_id INTEGER NOT NULL,
    alias_col TEXT NOT NULL,
    tag TEXT NOT NULL
);

-- 'red' has doc-count order group_id 1 (3), 2 (1).
-- 'blue' has inverted doc-count order:
--   - group_id: 2 (3), 1 (1)
--   - within group_id = 2, sub_id: 20 (2), 10 (1)
--   - alias_col: 'b' (3), 'a' (1)
INSERT INTO groupby_pathkeys_items (id, group_id, sub_id, alias_col, tag) VALUES
    (1, 1, 10, 'a', 'red'),
    (2, 1, 20, 'b', 'red'),
    (3, 1, 20, 'b', 'red'),
    (4, 2, 10, 'a', 'red'),
    (5, 1, 10, 'a', 'blue'),
    (6, 2, 10, 'b', 'blue'),
    (7, 2, 20, 'b', 'blue'),
    (8, 2, 20, 'b', 'blue');

CREATE INDEX groupby_pathkeys_items_idx ON groupby_pathkeys_items
USING paradedb (
    id,
    group_id,
    sub_id,
    (alias_col::pdb.literal('alias=alias_lit')),
    (tag::pdb.literal)
);

VACUUM ANALYZE groupby_pathkeys_items;

SET paradedb.enable_aggregate_custom_scan TO on;

\echo 'Test 1: INTERSECT -> groups 1 and 2'
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'red' GROUP BY group_id
INTERSECT
SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'blue' GROUP BY group_id;

SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'red' GROUP BY group_id
INTERSECT
SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'blue' GROUP BY group_id
ORDER BY group_id;

\echo 'Test 2: FULL JOIN -> groups 1 and 2 on both sides'
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT red.group_id AS red_group, blue.group_id AS blue_group
FROM (SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'red' GROUP BY group_id) red
FULL JOIN (SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'blue' GROUP BY group_id) blue
    USING (group_id);

SELECT red.group_id AS red_group, blue.group_id AS blue_group
FROM (SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'red' GROUP BY group_id) red
FULL JOIN (SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'blue' GROUP BY group_id) blue
    USING (group_id)
ORDER BY 1, 2;

\echo 'Test 3: merge join -> Sort below Merge Join, groups 1 and 2'
SET enable_hashjoin TO off;
SET enable_nestloop TO off;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT group_id
FROM (SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'red' GROUP BY group_id) red
JOIN (SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'blue' GROUP BY group_id) blue
    USING (group_id);

SELECT group_id
FROM (SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'red' GROUP BY group_id) red
JOIN (SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'blue' GROUP BY group_id) blue
    USING (group_id)
ORDER BY group_id;

RESET enable_hashjoin;
RESET enable_nestloop;

\echo 'Test 4: window function over GROUP BY without ORDER BY -> Sort before WindowAgg'
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT group_id, COUNT(*), row_number() OVER (ORDER BY group_id)
FROM groupby_pathkeys_items
WHERE tag === 'blue'
GROUP BY group_id;

SELECT group_id, COUNT(*), row_number() OVER (ORDER BY group_id)
FROM groupby_pathkeys_items
WHERE tag === 'blue'
GROUP BY group_id;

\echo 'Test 5: an ORDER BY outside a grouped subquery -> groups 1 then 2'
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT *
FROM (
    SELECT group_id, COUNT(*) AS n
    FROM groupby_pathkeys_items
    WHERE tag === 'blue'
    GROUP BY group_id
) AS grouped
ORDER BY group_id;

SELECT *
FROM (
    SELECT group_id, COUNT(*) AS n
    FROM groupby_pathkeys_items
    WHERE tag === 'blue'
    GROUP BY group_id
) AS grouped
ORDER BY group_id;

\echo 'Test 6: partial ORDER BY declares only the pushed prefix, so outer ORDER BY sorts sub_id'
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT *
FROM (
    SELECT group_id, sub_id, COUNT(*) AS n
    FROM groupby_pathkeys_items
    WHERE tag === 'blue'
    GROUP BY group_id, sub_id
    ORDER BY group_id
    OFFSET 0
) AS grouped
ORDER BY group_id, sub_id;

SELECT *
FROM (
    SELECT group_id, sub_id, COUNT(*) AS n
    FROM groupby_pathkeys_items
    WHERE tag === 'blue'
    GROUP BY group_id, sub_id
    ORDER BY group_id
    OFFSET 0
) AS grouped
ORDER BY group_id, sub_id;

\echo 'Test 7: an ORDER BY pushed down to Tantivy reorders inverted doc-count groups with no Sort above it'
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT group_id, COUNT(*)
FROM groupby_pathkeys_items
WHERE tag === 'blue'
GROUP BY group_id
ORDER BY group_id;

SELECT group_id, COUNT(*)
FROM groupby_pathkeys_items
WHERE tag === 'blue'
GROUP BY group_id
ORDER BY group_id;

\echo 'Test 8: aliased fast field pushes down ORDER BY with no Sort above it'
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT alias_col, COUNT(*)
FROM groupby_pathkeys_items
WHERE tag === 'blue'
GROUP BY alias_col
ORDER BY alias_col;

SELECT alias_col, COUNT(*)
FROM groupby_pathkeys_items
WHERE tag === 'blue'
GROUP BY alias_col
ORDER BY alias_col;

\echo 'Test 9: PostgreSQL, for comparison'
SET paradedb.enable_aggregate_custom_scan TO off;

SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'red' GROUP BY group_id
INTERSECT
SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'blue' GROUP BY group_id
ORDER BY group_id;

SELECT group_id, COUNT(*), row_number() OVER (ORDER BY group_id)
FROM groupby_pathkeys_items
WHERE tag === 'blue'
GROUP BY group_id;

SELECT *
FROM (
    SELECT group_id, sub_id, COUNT(*) AS n
    FROM groupby_pathkeys_items
    WHERE tag === 'blue'
    GROUP BY group_id, sub_id
    ORDER BY group_id
    OFFSET 0
) AS grouped
ORDER BY group_id, sub_id;

SELECT alias_col, COUNT(*)
FROM groupby_pathkeys_items
WHERE tag === 'blue'
GROUP BY alias_col
ORDER BY alias_col;

RESET paradedb.enable_aggregate_custom_scan;
DROP TABLE groupby_pathkeys_items;
