-- A Join Scan `SELECT DISTINCT` computes each selected expression as one of its
-- DISTINCT columns, so an ORDER BY on that expression must sort on the column.
-- An expression the scan could not classify (`t1.rating + 1`) was dropped from
-- the sort and the Top K returned the wrong rows. One it could classify (an
-- IS NULL test, a sum of scores) failed with `could not resolve DISTINCT var
-- column` or `could not resolve DISTINCT score column` (#6598).

\i common/common_setup.sql

CREATE TABLE issue_6598_t1 (id int PRIMARY KEY, rating int, val text);
CREATE TABLE issue_6598_t2 (id int PRIMARY KEY, t1_id int, qty int, val text);
INSERT INTO issue_6598_t1 SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE i % 5 END, 'val ' || i FROM generate_series(1, 300) i;
INSERT INTO issue_6598_t2 SELECT i, (i % 300) + 1, i % 11, 'val ' || i FROM generate_series(1, 600) i;
CREATE INDEX issue_6598_t1_idx ON issue_6598_t1 USING paradedb (id, rating, (val::pdb.unicode_words('columnar=true')));
CREATE INDEX issue_6598_t2_idx ON issue_6598_t2 USING paradedb (id, t1_id, qty, val);
ANALYZE issue_6598_t1;
ANALYZE issue_6598_t2;

SET paradedb.enable_join_custom_scan = on;

-- An expression the scan can't classify.
EXPLAIN (COSTS OFF)
SELECT DISTINCT t1.rating + 1 AS r, t2.qty
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val'
ORDER BY r, t2.qty LIMIT 5;

SELECT DISTINCT t1.rating + 1 AS r, t2.qty
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val'
ORDER BY r, t2.qty LIMIT 5;

-- An IS NULL test and a sum of scores, whose columns aren't selected on their own.
SELECT DISTINCT t1.id, t1.rating IS NULL
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val'
ORDER BY t1.rating IS NULL, t1.id LIMIT 5;

SELECT DISTINCT t1.id, paradedb.score(t1.id) + paradedb.score(t2.id)
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val 42 77' AND t2.val ||| 'val'
ORDER BY 2 DESC, 1 LIMIT 5;

-- An expression over the nullable side of a LEFT JOIN, NULLs first.
SELECT DISTINCT t1.id, t2.qty + 1 AS q1
FROM issue_6598_t1 t1 LEFT JOIN issue_6598_t2 t2 ON t2.t1_id = t1.id AND t2.qty = 3
WHERE t1.val ||| 'val'
ORDER BY q1 NULLS FIRST, t1.id LIMIT 5;

-- With an OR around a subquery, the Join Scan runs below the DISTINCT and puts out
-- the table's columns, not the select list. It has no column to sort on, so
-- Postgres plans the query.
SELECT DISTINCT t1.rating + 1 AS r, t1.id
FROM issue_6598_t1 t1
WHERE t1.val ||| 'val'
  AND (t1.rating IS NULL OR t1.rating IN (SELECT t2.qty FROM issue_6598_t2 t2))
ORDER BY r DESC, t1.id LIMIT 5;

-- The Top K aggregate sorts on the same column.
SET paradedb.joinscan_force_topk_as_agg = on;

EXPLAIN (COSTS OFF)
SELECT DISTINCT t1.rating + 1 AS r, t2.qty
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val'
ORDER BY r, t2.qty LIMIT 5;

SELECT DISTINCT t1.rating + 1 AS r, t2.qty
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val'
ORDER BY r, t2.qty LIMIT 5;

RESET paradedb.joinscan_force_topk_as_agg;

-- Postgres, for comparison.
SET paradedb.enable_join_custom_scan = off;

SELECT DISTINCT t1.rating + 1 AS r, t2.qty
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val'
ORDER BY r, t2.qty LIMIT 5;

SELECT DISTINCT t1.id, t1.rating IS NULL
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val'
ORDER BY t1.rating IS NULL, t1.id LIMIT 5;

SELECT DISTINCT t1.id, paradedb.score(t1.id) + paradedb.score(t2.id)
FROM issue_6598_t1 t1 JOIN issue_6598_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val 42 77' AND t2.val ||| 'val'
ORDER BY 2 DESC, 1 LIMIT 5;

SELECT DISTINCT t1.id, t2.qty + 1 AS q1
FROM issue_6598_t1 t1 LEFT JOIN issue_6598_t2 t2 ON t2.t1_id = t1.id AND t2.qty = 3
WHERE t1.val ||| 'val'
ORDER BY q1 NULLS FIRST, t1.id LIMIT 5;

SELECT DISTINCT t1.rating + 1 AS r, t1.id
FROM issue_6598_t1 t1
WHERE t1.val ||| 'val'
  AND (t1.rating IS NULL OR t1.rating IN (SELECT t2.qty FROM issue_6598_t2 t2))
ORDER BY r DESC, t1.id LIMIT 5;

RESET paradedb.enable_join_custom_scan;

DROP TABLE issue_6598_t1;
DROP TABLE issue_6598_t2;
