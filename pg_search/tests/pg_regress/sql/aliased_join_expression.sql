-- The filter reads the columns of the table through the alias of a join.
\i common/common_setup.sql

CREATE TABLE aliased_join_items (id int PRIMARY KEY, name text, price int);
CREATE TABLE aliased_join_offers (offer_id int PRIMARY KEY, item_id int, note text, amount int);
INSERT INTO aliased_join_items VALUES (1, 'red shoes', 21), (2, 'blue shoes', 30), (3, 'hat', 41);
INSERT INTO aliased_join_offers VALUES (1, 1, 'a', 10), (2, 2, 'b', 20), (3, 3, 'c', 30);
CREATE INDEX aliased_join_items_idx ON aliased_join_items USING paradedb (id, name, price);
ANALYZE aliased_join_items, aliased_join_offers;

EXPLAIN (COSTS OFF, TIMING OFF)
SELECT j.name FROM (aliased_join_items JOIN aliased_join_offers ON item_id = id) AS j
WHERE j.name ||| 'shoes' AND j.price % 20 = 1 ORDER BY j.id;
SELECT j.name FROM (aliased_join_items JOIN aliased_join_offers ON item_id = id) AS j
WHERE j.name ||| 'shoes' AND j.price % 20 = 1 ORDER BY j.id;

-- The indexed table is the second one of the join.
SELECT j.name FROM (aliased_join_offers JOIN aliased_join_items ON item_id = id) AS j
WHERE j.name ||| 'shoes' AND j.price % 20 = 1 ORDER BY j.id;

-- The planner hook reads these filters before there is a `PlannerInfo`.
SET paradedb.enable_filter_pushdown = off;
PREPARE aliased_join_window(int) AS
SELECT j.id, count(*) OVER () FROM (aliased_join_items JOIN aliased_join_offers ON item_id = id) AS j
WHERE j.name ||| 'shoes' AND (j.price + $1) IS NOT NULL ORDER BY j.id LIMIT 5;
EXECUTE aliased_join_window(1);
-- `amount` is a column of the table without the index.
PREPARE other_table_window(int) AS
SELECT id, count(*) OVER () FROM aliased_join_offers JOIN aliased_join_items ON item_id = id
WHERE name ||| 'shoes' AND (amount + $1) IS NOT NULL ORDER BY id LIMIT 5;
EXECUTE other_table_window(1);
-- The subquery reads a column of the outer query.
PREPARE subquery_window(int) AS
SELECT j.id, count(*) OVER () FROM (aliased_join_items JOIN aliased_join_offers ON item_id = id) AS j
WHERE j.name ||| 'shoes'
  AND (j.price + $1 + (SELECT max(o.offer_id) FROM aliased_join_offers o WHERE o.item_id = j.id)) IS NOT NULL
ORDER BY j.id LIMIT 5;
EXECUTE subquery_window(1);
DEALLOCATE ALL;
RESET paradedb.enable_filter_pushdown;

-- The filter reads the whole row, and the warning shows the name of the table.
SELECT id FROM aliased_join_items
WHERE name ||| 'shoes' AND aliased_join_items::text LIKE '%red%';

DROP TABLE aliased_join_items, aliased_join_offers;
