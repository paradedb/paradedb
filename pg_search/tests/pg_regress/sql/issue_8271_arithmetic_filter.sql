-- Arithmetic over two columns must not be interpreted as a dotted JSON path.
CREATE EXTENSION IF NOT EXISTS pg_search;
SET max_parallel_workers_per_gather = 0;
SET enable_indexscan = off;
SET enable_bitmapscan = off;
SET enable_seqscan = off;
SET paradedb.planner_warnings = off;
\pset format unaligned

CREATE TABLE arithmetic_filter_items (id int PRIMARY KEY, body text, x int, z int);
INSERT INTO arithmetic_filter_items VALUES
    (1, 'apple', 2, 3),
    (2, 'apple', 5, 9);
CREATE INDEX arithmetic_filter_items_idx ON arithmetic_filter_items
USING paradedb (id, body, x, z);

SELECT id FROM arithmetic_filter_items WHERE body @@@ 'apple' AND x + z = 5 ORDER BY id;
SELECT id FROM arithmetic_filter_items WHERE body @@@ 'apple' AND z - x = 4 ORDER BY id;
SELECT id FROM arithmetic_filter_items WHERE body @@@ 'apple' AND x * z > 10 ORDER BY id;
SELECT id FROM arithmetic_filter_items WHERE body @@@ 'apple' AND x + 1 = 3 ORDER BY id;

-- The second column need not be part of the index for the expression to be rejected.
DROP INDEX arithmetic_filter_items_idx;
CREATE INDEX arithmetic_filter_items_idx ON arithmetic_filter_items
USING paradedb (id, body, x);
SELECT id FROM arithmetic_filter_items WHERE body @@@ 'apple' AND x + z = 5 ORDER BY id;

DROP TABLE arithmetic_filter_items;
RESET paradedb.planner_warnings;
RESET enable_seqscan;
RESET enable_bitmapscan;
RESET enable_indexscan;
RESET max_parallel_workers_per_gather;
