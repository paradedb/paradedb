-- The warning for a query that a scan can't run has a HINT. It shows how to change the index. When
-- there is no such change, it asks for a feature request.
\set VERBOSITY default
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_aggregate_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;

CREATE TABLE frh_items (id int PRIMARY KEY, name text COLLATE "C", price int, tags jsonb,
                        seller_id int);
CREATE TABLE frh_sellers (id int PRIMARY KEY, name text COLLATE "C");
INSERT INTO frh_items VALUES
    (1, 'Red shoes', 30, '{"size": "M"}', 1),
    (2, 'blue shoes', 10, '{"size": "S"}', 2),
    (3, 'Green shoes', 20, '{"size": "L"}', 1);
INSERT INTO frh_sellers VALUES (1, 'b'), (2, 'A');
CREATE INDEX frh_items_idx ON frh_items USING paradedb (id, name, price, tags, seller_id);
CREATE INDEX frh_sellers_idx ON frh_sellers USING paradedb (id, name);

-- Top K and Join Scan can sort by these expressions once they are in the index.
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY upper(name) LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY price % 20, id LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY tags->>'size' LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT i.id FROM frh_items i JOIN frh_sellers s ON i.seller_id = s.id
WHERE i.name ||| 'shoes' ORDER BY lower(s.name), i.id LIMIT 2;
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY upper(name) LIMIT 2;
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY price % 20, id LIMIT 2;
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY tags->>'size' LIMIT 2;
SELECT i.id FROM frh_items i JOIN frh_sellers s ON i.seller_id = s.id
WHERE i.name ||| 'shoes' ORDER BY lower(s.name), i.id LIMIT 2;

-- Recreate the indexes as the HINTs show. The scans then sort by the expressions, and the results
-- stay the same. Each expression has a different alias, because field names are unique.
DROP INDEX frh_items_idx, frh_sellers_idx;
CREATE INDEX frh_items_idx ON frh_items
USING paradedb (id, name, price, tags, seller_id, (upper(name)::pdb.literal('alias=sort_key')),
                ((price % 20)::pdb.alias('sort_key2')),
                ((tags ->> 'size'::text)::pdb.literal('alias=sort_key3')));
CREATE INDEX frh_sellers_idx ON frh_sellers
USING paradedb (id, name, (lower(name)::pdb.literal('alias=sort_key')));
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY upper(name) LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY price % 20, id LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY tags->>'size' LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT i.id FROM frh_items i JOIN frh_sellers s ON i.seller_id = s.id
WHERE i.name ||| 'shoes' ORDER BY lower(s.name), i.id LIMIT 2;
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY upper(name) LIMIT 2;
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY price % 20, id LIMIT 2;
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY tags->>'size' LIMIT 2;
SELECT i.id FROM frh_items i JOIN frh_sellers s ON i.seller_id = s.id
WHERE i.name ||| 'shoes' ORDER BY lower(s.name), i.id LIMIT 2;

-- "sort_key" to "sort_key3" are in the index, so the HINT gives the next alias.
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY price + 1 LIMIT 2;

-- Top K can't sort by these keys, even if they are in the index.
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes'
ORDER BY CASE WHEN price > 10 THEN 0 ELSE 1 END LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY tags->'size' LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes'
ORDER BY price, seller_id, price % 20, upper(name), tags->>'size', id LIMIT 2;

-- An index can't have a volatile expression, and the HINT can't show the inner COLLATE.
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY price * random() LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY lower(name COLLATE "POSIX") LIMIT 2;

-- The filter and the ORDER BY expression refer to an aliased join.
EXPLAIN (COSTS OFF)
SELECT j.name FROM (frh_items JOIN frh_sellers s (sid, sname) ON seller_id = sid) AS j
WHERE j.name ||| 'shoes' AND j.price % 7 = 3 ORDER BY j.price + 2 LIMIT 2;
SELECT j.name FROM (frh_items JOIN frh_sellers s (sid, sname) ON seller_id = sid) AS j
WHERE j.name ||| 'shoes' AND j.price % 7 = 3 ORDER BY j.price + 2 LIMIT 2;

-- Queries that Join Scan and Aggregate Scan don't support.
EXPLAIN (COSTS OFF)
SELECT DISTINCT ON (i.id) i.id FROM frh_items i JOIN frh_sellers s ON i.seller_id = s.id
WHERE i.name ||| 'shoes' ORDER BY i.id LIMIT 2;
EXPLAIN (COSTS OFF)
SELECT price, COUNT(*) FROM frh_items WHERE name ||| 'shoes' GROUP BY ROLLUP (price);
SELECT pdb.agg('{"terms": {"field": "price"}}') FROM frh_items
WHERE name ||| 'shoes' GROUP BY ROLLUP (seller_id);

-- The message gives the fix or links to an issue, so there is no HINT.
EXPLAIN (COSTS OFF)
SELECT i.id FROM frh_items i JOIN frh_sellers s ON i.seller_id = s.id WHERE i.name ||| 'shoes';
EXPLAIN (COSTS OFF)
SELECT price, COUNT(*) FROM frh_items WHERE name ||| 'shoes' GROUP BY price HAVING COUNT(*) > 1;

-- The partitions of a table share one warning.
CREATE TABLE frh_part (id int, name text COLLATE "C") PARTITION BY RANGE (id);
CREATE TABLE frh_part_1 PARTITION OF frh_part FOR VALUES FROM (0) TO (10);
CREATE TABLE frh_part_2 (name text COLLATE "C", id int);
ALTER TABLE frh_part ATTACH PARTITION frh_part_2 FOR VALUES FROM (10) TO (20);
INSERT INTO frh_part VALUES (1, 'shoes'), (11, 'Shoes');
CREATE INDEX frh_part_idx ON frh_part USING paradedb (id, name);
EXPLAIN (COSTS OFF)
SELECT id FROM frh_part WHERE name ||| 'shoes' ORDER BY upper(name) LIMIT 2;

DROP TABLE frh_items, frh_sellers, frh_part;
RESET paradedb.enable_join_custom_scan;
RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
