-- Warnings about a partial index name the index and its WHERE clause.
\set VERBOSITY default
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_aggregate_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;

CREATE TABLE ssd_left (id int PRIMARY KEY, category text, active boolean);
INSERT INTO ssd_left SELECT g, (ARRAY['a', 'b', 'c'])[1 + (g % 3)], (g % 2 = 0)
FROM generate_series(1, 900) g;
CREATE TABLE ssd_right (id int PRIMARY KEY, left_id int);
INSERT INTO ssd_right SELECT g, g FROM generate_series(1, 900) g;
CREATE INDEX ssd_left_idx ON ssd_left USING paradedb (id, category) WHERE active;
CREATE INDEX ssd_right_idx ON ssd_right USING paradedb (id, left_id);
ANALYZE ssd_left;
ANALYZE ssd_right;

-- The query can match rows that the partial index does not have.
SELECT explain_redact_oid($$
SELECT count(*) FROM ssd_left WHERE category ||| 'a'
$$, 'COSTS OFF');
SELECT count(*) FROM ssd_left WHERE category ||| 'a';
SELECT explain_redact_oid($$
SELECT count(*) FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id
WHERE l.category ||| 'a'
$$, 'COSTS OFF');
SELECT explain_redact_oid($$
SELECT l.id FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id
WHERE l.category ||| 'a' ORDER BY l.id LIMIT 5
$$, 'COSTS OFF');
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb)
FROM ssd_left l JOIN ssd_right r ON r.left_id = l.id
WHERE l.category ||| 'a';

-- The index from the hint covers every row and gives the same count.
DROP INDEX ssd_left_idx;
CREATE INDEX ssd_left_idx ON ssd_left USING paradedb (id, category);
EXPLAIN (COSTS OFF)
SELECT count(*) FROM ssd_left WHERE category ||| 'a';
SELECT count(*) FROM ssd_left WHERE category ||| 'a';

DROP TABLE ssd_left, ssd_right;
RESET paradedb.enable_join_custom_scan;
RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
