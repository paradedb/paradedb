-- A scan can't evaluate a filter that reads a column of another table.
\i common/common_setup.sql

CREATE TABLE heap_filter_a (id int PRIMARY KEY, body text, n int, m int);
CREATE TABLE heap_filter_b (id int PRIMARY KEY, body text, k int);
INSERT INTO heap_filter_a VALUES (1, 'apple', 5, 7), (2, 'apple', 20, 30), (3, 'plum', 40, 50);
INSERT INTO heap_filter_b VALUES (1, 'pear', 4), (2, 'pear', 15), (3, 'fig', 26);
CREATE INDEX heap_filter_a_idx ON heap_filter_a
USING paradedb (id, body, (GREATEST(n, 10)::pdb.alias('n_min_10')));
CREATE INDEX heap_filter_b_idx ON heap_filter_b USING paradedb (id, body);

-- The filter reads both tables.
SELECT a.id, b.id FROM heap_filter_a a JOIN heap_filter_b b ON COALESCE(a.n, 0) > b.k
WHERE a.body ||| 'apple' OR b.body ||| 'pear' ORDER BY 1, 2;
SELECT a.id, b.id FROM heap_filter_a a JOIN heap_filter_b b ON a.id = b.id
WHERE a.body ||| 'apple' OR starts_with(b.body || a.body, 'figplum') ORDER BY 1, 2;
SELECT a.id, b.id FROM heap_filter_a a JOIN heap_filter_b b ON a.id = b.id
WHERE a.body ||| 'apple' OR (a.n > b.k) IS TRUE ORDER BY 1, 2;
SELECT a.id, b.id FROM heap_filter_a a JOIN heap_filter_b b ON a.id = b.id
WHERE a.body ||| 'apple' OR NULLIF(a.n, b.k + (SELECT 0)) IS NOT NULL ORDER BY 1, 2;

-- The filter reads only the other table, and its value is a parameter.
SELECT a.id, b.id FROM heap_filter_a a JOIN heap_filter_b b ON a.id = b.id
WHERE a.body ||| 'apple' OR b.k % 10 = (SELECT 6) ORDER BY 1, 2;

-- The filter compares an indexed expression with a column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM heap_filter_a WHERE body ||| 'apple' AND GREATEST(n, 10) > m ORDER BY id;
SELECT id FROM heap_filter_a WHERE body ||| 'apple' AND GREATEST(n, 10) > m ORDER BY id;
SELECT a.id, b.id FROM heap_filter_a a JOIN heap_filter_b b ON GREATEST(a.n, 10) > b.k
WHERE a.body ||| 'apple' OR b.body ||| 'pear' ORDER BY 1, 2;

DROP TABLE heap_filter_a, heap_filter_b;
