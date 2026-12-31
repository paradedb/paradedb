-- Regression coverage for issue #6923.
--
-- System-column and whole-row Vars (`varattno <= 0`) must not be wrapped into
-- PgExprUdf with missing input_vars (which causes DataFusion's ConstEvaluator
-- or execution to invoke ExecEvalExpr against a null tuple slot and crash),
-- nor skipped by all_vars_are_fast_fields checks.

\i common/common_setup.sql

SET paradedb.enable_join_custom_scan = on;

CREATE TABLE issue_6923_s (id int PRIMARY KEY, title text, path text);
INSERT INTO issue_6923_s
SELECT g, CASE WHEN g % 3 = 0 THEN 'dragon ' || g ELSE 'other ' || g END, 'p/' || g
FROM generate_series(1, 50) g;
CREATE INDEX issue_6923_s_idx ON issue_6923_s USING paradedb (id, title);

CREATE TABLE issue_6923_e (id int PRIMARY KEY, s_id int, val text);
INSERT INTO issue_6923_e
SELECT g, g * 2, CASE WHEN g % 2 = 0 THEN 'val ' || g ELSE 'other ' || g END
FROM generate_series(1, 20) g;
CREATE INDEX issue_6923_e_idx ON issue_6923_e USING paradedb (id, s_id, val);

ANALYZE issue_6923_s;
ANALYZE issue_6923_e;

-- Control: bare ctid column in target list still uses Join Scan cleanly.
EXPLAIN (COSTS OFF)
SELECT s.id, s.ctid
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon'
ORDER BY s.id LIMIT 5;

-- 1) ctid::text in target list (Join Scan falls back to Postgres instead of crashing).
EXPLAIN (COSTS OFF)
SELECT s.id, s.ctid::text AS x
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon'
ORDER BY s.id LIMIT 5;

SELECT s.id, s.ctid::text AS x
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon'
ORDER BY s.id LIMIT 5;

-- 1b) Mixed system column + columnar user column in a target-list expression.
SELECT s.id, s.ctid::text || ' ' || s.id::text AS mixed
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon'
ORDER BY s.id LIMIT 5;

-- 2) tableoid::regclass::text in target list.
EXPLAIN (COSTS OFF)
SELECT s.id, s.tableoid::regclass::text AS relname
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon'
ORDER BY s.id LIMIT 5;

SELECT s.id, s.tableoid::regclass::text AS relname
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon'
ORDER BY s.id LIMIT 5;

-- 3) Join-level filter over non-columnar system columns (xmin).
EXPLAIN (COSTS OFF)
SELECT s.id, e.id AS eid
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon' AND (s.xmin::text <> e.xmin::text)
ORDER BY s.id LIMIT 5;

SELECT s.id, e.id AS eid
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon' AND (s.xmin::text <> e.xmin::text)
ORDER BY s.id LIMIT 5;

-- Parity with Join Scan disabled.
SET paradedb.enable_join_custom_scan = off;
SELECT s.id, s.ctid::text AS x
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon'
ORDER BY s.id LIMIT 5;
SET paradedb.enable_join_custom_scan = on;

-- 3b) Direct equality over non-columnar system columns (no ::text cast).
SELECT s.id, e.id AS eid
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon' AND (s.xmin = e.xmin)
ORDER BY s.id LIMIT 5;

-- 4) Aggregate Scan with join-level system column filter.
SELECT COUNT(*)
FROM issue_6923_s s JOIN issue_6923_e e ON e.s_id = s.id
WHERE s.title ||| 'dragon' AND (s.xmin::text = e.xmin::text);

RESET paradedb.enable_join_custom_scan;
DROP TABLE issue_6923_s, issue_6923_e CASCADE;
