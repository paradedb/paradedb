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

-- The scans sort text by its bytes, so the HINT gives a COLLATE that they support.
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY name COLLATE "und-x-icu" LIMIT 2;
SELECT id FROM frh_items WHERE name ||| 'shoes' ORDER BY price, name COLLATE "und-x-icu" LIMIT 2;
SELECT i.id FROM frh_items i JOIN frh_sellers s ON i.seller_id = s.id
WHERE i.name ||| 'shoes' ORDER BY s.name COLLATE "und-x-icu" LIMIT 2;
SELECT DISTINCT lower(s.name) COLLATE "und-x-icu" FROM frh_items i
JOIN frh_sellers s ON i.seller_id = s.id WHERE i.name ||| 'shoes' ORDER BY 1 LIMIT 2;

-- The user can add "rating" to the index, so there is no feature request.
CREATE TABLE frh_shops (id int PRIMARY KEY, seller_id int, area numeric, rating int, codes int[],
                        hours int4range);
INSERT INTO frh_shops VALUES (1, 1, 1.5, 30, '{1}', '[8,17)'), (2, 2, 2.5, 20, '{2}', '[9,18)');
CREATE INDEX frh_shops_idx ON frh_shops USING paradedb (id, seller_id, area, hours);
SELECT rating, COUNT(*) FROM frh_shops WHERE id @@@ pdb.all() GROUP BY rating ORDER BY rating;
SELECT SUM(rating) FROM frh_shops WHERE id @@@ pdb.all();
SELECT SUM(s.rating) FROM frh_items i JOIN frh_shops s USING (seller_id) WHERE i.name ||| 'shoes';
SELECT COUNT(*) FROM frh_items i JOIN frh_shops s ON i.price = s.rating WHERE i.name ||| 'shoes';
SELECT DISTINCT s.rating FROM frh_items i JOIN frh_shops s USING (seller_id)
WHERE i.name ||| 'shoes' ORDER BY s.rating LIMIT 2;
SELECT i.id FROM frh_items i LEFT JOIN frh_shops s
ON i.seller_id = s.seller_id AND i.price > s.rating
WHERE i.name ||| 'shoes' ORDER BY i.id LIMIT 2;
SELECT i.id, SUM(s.rating) OVER () FROM frh_items i JOIN frh_shops s USING (seller_id)
WHERE i.name ||| 'shoes' ORDER BY i.id LIMIT 2;

-- These messages also tell the user what to change.
SELECT i.id, SUM(s.area) OVER () FROM frh_items i JOIN frh_shops s USING (seller_id)
WHERE i.name ||| 'shoes' ORDER BY i.id LIMIT 2;
SELECT pdb.agg('{"avg": {"field": "ratng"}}') FROM frh_items i JOIN frh_shops s USING (seller_id)
WHERE i.name ||| 'shoes';

-- Aggregate Scan can't group by an array or read a range, even if they are in the index.
SELECT codes, COUNT(*) FROM frh_shops WHERE id @@@ pdb.all() GROUP BY codes ORDER BY codes;
SELECT pdb.agg('{"value_count": {"field": "hours"}}')
FROM frh_items i JOIN frh_shops s USING (seller_id) WHERE i.name ||| 'shoes';

-- The partitions of a table share one warning.
CREATE TABLE frh_part (id int, name text COLLATE "C") PARTITION BY RANGE (id);
CREATE TABLE frh_part_1 PARTITION OF frh_part FOR VALUES FROM (0) TO (10);
CREATE TABLE frh_part_2 (name text COLLATE "C", id int);
ALTER TABLE frh_part ATTACH PARTITION frh_part_2 FOR VALUES FROM (10) TO (20);
INSERT INTO frh_part VALUES (1, 'shoes'), (11, 'Shoes');
CREATE INDEX frh_part_idx ON frh_part USING paradedb (id, name);
EXPLAIN (COSTS OFF)
SELECT id FROM frh_part WHERE name ||| 'shoes' ORDER BY upper(name) LIMIT 2;

DROP TABLE frh_items, frh_sellers, frh_shops, frh_part;
RESET paradedb.enable_join_custom_scan;
RESET paradedb.enable_aggregate_custom_scan;
RESET max_parallel_workers_per_gather;
