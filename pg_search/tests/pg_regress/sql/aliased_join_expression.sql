-- The filter reads the columns of the table through the alias of a join.
\i common/common_setup.sql

CREATE TABLE aliased_join_items (id int PRIMARY KEY, name text, price int);
CREATE TABLE aliased_join_offers (offer_id int PRIMARY KEY, item_id int);
INSERT INTO aliased_join_items VALUES (1, 'red shoes', 21), (2, 'blue shoes', 30), (3, 'hat', 41);
INSERT INTO aliased_join_offers VALUES (1, 1), (2, 2), (3, 3);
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

DROP TABLE aliased_join_items, aliased_join_offers;
