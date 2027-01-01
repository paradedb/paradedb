-- A lateral scan must apply join clauses even when its own search predicate is pushed down.
CREATE EXTENSION IF NOT EXISTS pg_search;
\pset format unaligned
SET max_parallel_workers_per_gather = 4;
SET min_parallel_table_scan_size = 0;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SET paradedb.planner_warnings = off;

CREATE TABLE issue_8273_outer (id int PRIMARY KEY, n int);
CREATE TABLE issue_8273_inner (id int PRIMARY KEY, body text, k int);
INSERT INTO issue_8273_outer VALUES (1, 1), (2, 5), (3, 20);
INSERT INTO issue_8273_inner VALUES (1, 'pear', 3), (2, 'pear', 10), (3, 'plum', 30);
CREATE INDEX issue_8273_inner_idx ON issue_8273_inner USING paradedb (id, body);
ANALYZE issue_8273_outer;
ANALYZE issue_8273_inner;

SELECT a.id AS outer_id, s.id AS inner_id, s.v
FROM issue_8273_outer a LEFT JOIN LATERAL (
    SELECT b.id, a.n AS v
    FROM issue_8273_inner b
    WHERE b.body ||| 'pear' AND b.k > a.n
) s ON true
ORDER BY 1, 2;

SET paradedb.enable_custom_scan = off;
SELECT a.id AS outer_id, s.id AS inner_id, s.v
FROM issue_8273_outer a LEFT JOIN LATERAL (
    SELECT b.id, a.n AS v
    FROM issue_8273_inner b
    WHERE b.body ||| 'pear' AND b.k > a.n
) s ON true
ORDER BY 1, 2;
RESET paradedb.enable_custom_scan;

DROP TABLE issue_8273_inner;
DROP TABLE issue_8273_outer;
RESET parallel_tuple_cost;
RESET paradedb.planner_warnings;
RESET parallel_setup_cost;
RESET min_parallel_table_scan_size;
RESET max_parallel_workers_per_gather;
