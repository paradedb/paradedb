-- A Join Scan that evaluates an expression of type `name` (a cast to name,
-- current_schema, current_user, ...) must return Postgres's value. A name is a
-- fixed-size 64-byte value, not text (#7691).

\i common/common_setup.sql

CREATE TABLE issue_7691_a (id int PRIMARY KEY, label text, val text);
CREATE TABLE issue_7691_b (id int PRIMARY KEY, a_id int);
INSERT INTO issue_7691_a VALUES
    (1, 'apple', 'val one'),
    (2, 'banana', 'val two'),
    (3, 'cherry', 'val three'),
    (4, 'date', 'val four'),
    (5, repeat('x', 70), 'val five');
INSERT INTO issue_7691_b VALUES (11, 1), (12, 2), (13, 3), (14, 4), (15, 5);
CREATE INDEX issue_7691_a_idx ON issue_7691_a
USING paradedb (id, (label::pdb.literal), val);
CREATE INDEX issue_7691_b_idx ON issue_7691_b
USING paradedb (id, a_id);
ANALYZE issue_7691_a;
ANALYZE issue_7691_b;

-- Postgres's rows. A name keeps the first 63 bytes of row 5's label.
SET paradedb.enable_join_custom_scan = off;
SELECT a.id, a.label::name AS label_name, current_schema AS schema_name
FROM issue_7691_a a JOIN issue_7691_b b ON b.a_id = a.id
WHERE a.val ||| 'val'
ORDER BY a.id LIMIT 10;

SET paradedb.enable_join_custom_scan = on;

EXPLAIN (COSTS OFF)
SELECT a.id, a.label::name AS label_name
FROM issue_7691_a a JOIN issue_7691_b b ON b.a_id = a.id
WHERE a.val ||| 'val'
ORDER BY a.id LIMIT 10;
SELECT a.id, a.label::name AS label_name
FROM issue_7691_a a JOIN issue_7691_b b ON b.a_id = a.id
WHERE a.val ||| 'val'
ORDER BY a.id LIMIT 10;

-- A function without arguments is evaluated while the query is planned, so
-- EXPLAIN evaluates it too.
EXPLAIN (COSTS OFF)
SELECT a.id, current_schema AS schema_name
FROM issue_7691_a a JOIN issue_7691_b b ON b.a_id = a.id
WHERE a.val ||| 'val'
ORDER BY a.id LIMIT 10;
SELECT a.id, current_schema AS schema_name
FROM issue_7691_a a JOIN issue_7691_b b ON b.a_id = a.id
WHERE a.val ||| 'val'
ORDER BY a.id LIMIT 10;

RESET paradedb.enable_join_custom_scan;

DROP TABLE issue_7691_a;
DROP TABLE issue_7691_b;
