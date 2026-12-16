-- A GROUP BY with no ORDER BY, below a node that needs sorted input.
-- The Aggregate Scan returns its groups in doc-count order, so it must not
-- declare the GROUP BY order on its path. When it did, PostgreSQL added no
-- Sort, and an INTERSECT or a merge join dropped rows (#6616).

\i common/common_setup.sql

CREATE TABLE groupby_pathkeys_items (
    id INTEGER PRIMARY KEY,
    group_id INTEGER NOT NULL,
    tag TEXT NOT NULL
);

-- Both tags have groups 1 and 2, in opposite doc-count order.
INSERT INTO groupby_pathkeys_items (id, group_id, tag) VALUES
    (1, 1, 'red'), (2, 1, 'red'), (3, 2, 'red'),
    (4, 1, 'blue'), (5, 2, 'blue'), (6, 2, 'blue');

CREATE INDEX groupby_pathkeys_items_idx ON groupby_pathkeys_items
USING paradedb (id, group_id, (tag::pdb.literal));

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

\echo 'Test 3: merge join -> groups 1 and 2'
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

\echo 'Test 4: an ORDER BY that the scan pushes down keeps its order, with no Sort above it'
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT group_id, COUNT(*)
FROM groupby_pathkeys_items
WHERE tag === 'red'
GROUP BY group_id
ORDER BY group_id;

SELECT group_id, COUNT(*)
FROM groupby_pathkeys_items
WHERE tag === 'red'
GROUP BY group_id
ORDER BY group_id;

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

\echo 'Test 6: PostgreSQL, for comparison'
SET paradedb.enable_aggregate_custom_scan TO off;

SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'red' GROUP BY group_id
INTERSECT
SELECT group_id FROM groupby_pathkeys_items WHERE tag === 'blue' GROUP BY group_id
ORDER BY group_id;

RESET paradedb.enable_aggregate_custom_scan;
DROP TABLE groupby_pathkeys_items;
