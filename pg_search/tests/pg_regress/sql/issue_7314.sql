-- STDDEV(DISTINCT ...) and STDDEV_POP(DISTINCT ...) over a join must run in the
-- aggregate scan and return Postgres's value (#7314).

\i common/common_setup.sql

CREATE TABLE issue_7314_a (id int PRIMARY KEY, k int, g int, q int);
CREATE TABLE issue_7314_b (id int PRIMARY KEY, k int);

-- Group 1 repeats values, group 2 has one distinct value, group 3 has only NULLs.
INSERT INTO issue_7314_a VALUES
    (1, 1, 1, 1),
    (2, 1, 1, 1),
    (3, 2, 1, 2),
    (4, 2, 1, 6),
    (5, 1, 2, 5),
    (6, 2, 2, 5),
    (7, 1, 3, NULL);
INSERT INTO issue_7314_b VALUES (1, 1), (2, 2), (3, 2);

CREATE INDEX issue_7314_a_idx ON issue_7314_a USING paradedb (id, k, g, q);
CREATE INDEX issue_7314_b_idx ON issue_7314_b USING paradedb (id, k);
ANALYZE issue_7314_a;
ANALYZE issue_7314_b;

-- Postgres's results.
SET paradedb.enable_aggregate_custom_scan = off;

SELECT STDDEV(DISTINCT a.q), STDDEV_POP(DISTINCT a.q), STDDEV(a.q), STDDEV_POP(a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all();

SELECT a.g, STDDEV(DISTINCT a.q), STDDEV_POP(DISTINCT a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all()
GROUP BY a.g ORDER BY a.g;

SELECT STDDEV(DISTINCT a.q) FILTER (WHERE a.q < 6), STDDEV_POP(DISTINCT a.q) FILTER (WHERE a.q < 6)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all();

SELECT a.g, STDDEV_POP(DISTINCT a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all()
GROUP BY a.g HAVING STDDEV_POP(DISTINCT a.q) >= 0
ORDER BY STDDEV_POP(DISTINCT a.q) DESC LIMIT 2;

-- The aggregate scan's plan and results.
SET paradedb.enable_aggregate_custom_scan = on;

EXPLAIN (COSTS OFF)
SELECT STDDEV(DISTINCT a.q), STDDEV_POP(DISTINCT a.q), STDDEV(a.q), STDDEV_POP(a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all();
SELECT STDDEV(DISTINCT a.q), STDDEV_POP(DISTINCT a.q), STDDEV(a.q), STDDEV_POP(a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all();

EXPLAIN (COSTS OFF)
SELECT a.g, STDDEV(DISTINCT a.q), STDDEV_POP(DISTINCT a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all()
GROUP BY a.g ORDER BY a.g;
SELECT a.g, STDDEV(DISTINCT a.q), STDDEV_POP(DISTINCT a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all()
GROUP BY a.g ORDER BY a.g;

EXPLAIN (COSTS OFF)
SELECT STDDEV(DISTINCT a.q) FILTER (WHERE a.q < 6), STDDEV_POP(DISTINCT a.q) FILTER (WHERE a.q < 6)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all();
SELECT STDDEV(DISTINCT a.q) FILTER (WHERE a.q < 6), STDDEV_POP(DISTINCT a.q) FILTER (WHERE a.q < 6)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all();

EXPLAIN (COSTS OFF)
SELECT a.g, STDDEV_POP(DISTINCT a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all()
GROUP BY a.g HAVING STDDEV_POP(DISTINCT a.q) >= 0
ORDER BY STDDEV_POP(DISTINCT a.q) DESC LIMIT 2;
SELECT a.g, STDDEV_POP(DISTINCT a.q)
FROM issue_7314_a a JOIN issue_7314_b b ON a.k = b.k
WHERE a.id @@@ pdb.all()
GROUP BY a.g HAVING STDDEV_POP(DISTINCT a.q) >= 0
ORDER BY STDDEV_POP(DISTINCT a.q) DESC LIMIT 2;

RESET paradedb.enable_aggregate_custom_scan;

DROP TABLE issue_7314_a;
DROP TABLE issue_7314_b;
