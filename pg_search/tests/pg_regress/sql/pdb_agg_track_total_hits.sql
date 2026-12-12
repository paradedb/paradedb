-- Capped counts in pdb.agg(): a top-level "track_total_hits" beside "filter" or "value_count".
--
--   more rows than the limit -> the limit, with "relation": "gte"
--   otherwise                -> the exact count, with "relation": "eq"
-- A count without "track_total_hits" is unchanged.

CREATE EXTENSION IF NOT EXISTS pg_search;
SET paradedb.enable_aggregate_custom_scan TO on;
SET max_parallel_workers_per_gather = 0;

DROP TABLE IF EXISTS total_hits CASCADE;
CREATE TABLE total_hits (
    id INT PRIMARY KEY,
    description TEXT,
    brand TEXT,
    price INT,
    rating INT
);

-- No merging, so each INSERT below stays its own segment.
CREATE INDEX total_hits_idx ON total_hits
USING paradedb (id, description, (brand::pdb.literal), price, rating)
WITH (mutable_segment_rows = 0, layer_sizes = '0', background_layer_sizes = '0');

-- Four batches of 2500 rows. Per batch: 1500 'shoes', 10 'rare'.
-- Totals: 6000 'shoes' (nike 3000, adidas 2000, puma 1000), 40 'rare'.
-- sum(price) over the 'shoes' rows is 29995000. rating is NULL on odd ids,
-- so 3000 'shoes' rows have one.
DO $$
BEGIN
    FOR batch IN 0..3 LOOP
        INSERT INTO total_hits
        SELECT i,
               CASE WHEN i % 10 < 6 THEN 'shoes'
                    WHEN i % 250 = 7 THEN 'rare'
                    ELSE 'other' END,
               CASE WHEN i % 10 < 3 THEN 'nike'
                    WHEN i % 10 < 5 THEN 'adidas'
                    WHEN i % 10 = 5 THEN 'puma'
                    ELSE 'none' END,
               i,
               CASE WHEN i % 2 = 0 THEN i % 5 END
        FROM generate_series(batch * 2500 + 1, (batch + 1) * 2500) AS i;
    END LOOP;
END $$;

SELECT count(*) AS segments FROM pdb.index_info('total_hits_idx');

-- =====================================================================
-- SECTION 1: A count without "track_total_hits" is unchanged
-- =====================================================================

SELECT pdb.agg('{"filter": "*"}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- =====================================================================
-- SECTION 2: Several segments, no parallel workers
-- =====================================================================

-- Every segment holds more matches (1500) than the limit.
-- A per-segment cap that is summed would report 4000.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- No single segment reaches the limit (1500 each), the total (6000) does.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 2000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- Fewer matches than the limit: exact.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

-- Exactly as many matches as the limit: still exact.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 40}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

-- One more match than the limit.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 39}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

-- No matches.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'nomatch';

-- value_count takes the same limit. It counts values, not rows: 3000 of the
-- 6000 'shoes' rows have a rating.
SELECT pdb.agg('{"value_count": {"field": "id"}, "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"value_count": {"field": "rating"}, "track_total_hits": 2999}'::jsonb) AS below,
       pdb.agg('{"value_count": {"field": "rating"}, "track_total_hits": 3000}'::jsonb) AS exact
FROM total_hits WHERE description ||| 'shoes';

-- =====================================================================
-- SECTION 3: Same queries with parallel workers
-- =====================================================================
-- The answers must not depend on the number of workers.

SET max_parallel_workers_per_gather = 4;
SET max_parallel_workers = 8;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SET min_parallel_table_scan_size = 0;
SET min_parallel_index_scan_size = 0;
SET debug_parallel_query = on;

SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": 2000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": 40}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

SELECT pdb.agg('{"filter": "*", "track_total_hits": 39}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

-- =====================================================================
-- SECTION 4: A capped count next to aggregates that need every row
-- =====================================================================
-- Run with workers still enabled, then again without.

-- The sum must cover all 6000 rows, not the first 1000.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS capped,
       pdb.agg('{"sum": {"field": "price"}}'::jsonb) AS total
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS capped,
       pdb.agg('{"sum": {"field": "price"}}'::jsonb) AS total
FROM total_hits WHERE description ||| 'shoes';

-- The plain count in the same query stays exact.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS capped,
       pdb.agg('{"filter": "*"}'::jsonb) AS exact
FROM total_hits WHERE description ||| 'shoes';

-- A capped count and a standard COUNT(*).
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS capped,
       count(*) AS exact
FROM total_hits WHERE description ||| 'shoes';

-- The buckets must add up to 6000: nike 3000, adidas 2000, puma 1000.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS capped,
       pdb.agg('{"terms": {"field": "brand"}}'::jsonb) -> 'buckets' AS brands
FROM total_hits WHERE description ||| 'shoes';

-- Two limits: the scan may only stop once the larger one is settled.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS small,
       pdb.agg('{"filter": "*", "track_total_hits": 5000}'::jsonb) AS large
FROM total_hits WHERE description ||| 'shoes';

-- Two limits, the larger one above the match count.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS small,
       pdb.agg('{"filter": "*", "track_total_hits": 9000}'::jsonb) AS large
FROM total_hits WHERE description ||| 'shoes';

-- A row count next to a value count with a larger limit: the scan runs until
-- both are settled.
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS all_rows,
       pdb.agg('{"value_count": {"field": "rating"}, "track_total_hits": 2500}'::jsonb) AS rated
FROM total_hits WHERE description ||| 'shoes';

-- Not with GROUP BY: the key caps the one total of a query.
SELECT brand, pdb.agg('{"filter": "*", "track_total_hits": 1500}'::jsonb)
FROM total_hits WHERE description ||| 'shoes'
GROUP BY brand ORDER BY brand;

-- With FILTER the limit applies to the filtered count (3000 nike rows).
SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) FILTER (WHERE brand = 'nike') AS nike,
       pdb.agg('{"filter": "*", "track_total_hits": 5000}'::jsonb) FILTER (WHERE brand = 'nike') AS nike_exact
FROM total_hits WHERE description ||| 'shoes';

-- Window form: the rows must still be the true top 5 by price.
SELECT id, price,
       pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) OVER () AS capped
FROM total_hits WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 5;

-- A limit the count does not reach: one worker counts for all of them.
SELECT id, price,
       pdb.agg('{"filter": "*", "track_total_hits": 9000}'::jsonb) OVER () AS capped
FROM total_hits WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 2;

-- Window form with a capped count and a full aggregate.
SELECT id,
       pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) OVER () AS capped,
       pdb.agg('{"sum": {"field": "price"}}'::jsonb) OVER () AS total
FROM total_hits WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 1;

RESET debug_parallel_query;
SET max_parallel_workers_per_gather = 0;

SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS capped,
       pdb.agg('{"sum": {"field": "price"}}'::jsonb) AS total
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb) AS small,
       pdb.agg('{"filter": "*", "track_total_hits": 5000}'::jsonb) AS large
FROM total_hits WHERE description ||| 'shoes';

-- =====================================================================
-- SECTION 5: The visibility argument and prepared statements
-- =====================================================================

SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb, 'raw')
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"value_count": {"field": "ctid"}, "track_total_hits": 1000}'::jsonb, 'raw')
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"value_count": {"field": "ctid"}, "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

PREPARE capped(text) AS
SELECT pdb.agg('{"filter": "*", "track_total_hits": 100}'::jsonb)
FROM total_hits WHERE description ||| $1;
SET plan_cache_mode = force_generic_plan;
EXECUTE capped('shoes');
EXECUTE capped('rare');
RESET plan_cache_mode;
DEALLOCATE capped;

-- =====================================================================
-- SECTION 6: A field that holds several values per row
-- =====================================================================
-- An array field holds several values per row, and value_count counts values.
-- 400 'x' rows hold 100 x 1, 100 x 2 and 100 x 3 values: 600 in all.
CREATE TABLE total_hits_tags (id INT PRIMARY KEY, description TEXT, tags INT[]);
INSERT INTO total_hits_tags
SELECT i, 'x',
       CASE i % 4 WHEN 0 THEN NULL WHEN 1 THEN ARRAY[1] WHEN 2 THEN ARRAY[1, 2]
                  ELSE ARRAY[1, 2, 3] END
FROM generate_series(1, 400) i;
CREATE INDEX total_hits_tags_idx ON total_hits_tags USING paradedb (id, description, tags);

SELECT pdb.agg('{"value_count": {"field": "tags"}, "track_total_hits": 50}'::jsonb) AS below,
       pdb.agg('{"value_count": {"field": "tags"}, "track_total_hits": 599}'::jsonb) AS one_below,
       pdb.agg('{"value_count": {"field": "tags"}, "track_total_hits": 600}'::jsonb) AS exact
FROM total_hits_tags WHERE description ||| 'x';

SELECT pdb.agg('{"value_count": {"field": "tags"}, "track_total_hits": 50}'::jsonb) AS below_alone
FROM total_hits_tags WHERE description ||| 'x';

DROP TABLE total_hits_tags;

-- =====================================================================
-- SECTION 7: Over a join
-- =====================================================================
-- Every 'shoes' row joins one brand row, so the join has 6000 rows.

CREATE TABLE total_hits_brand (id INT PRIMARY KEY, name TEXT, country TEXT);
INSERT INTO total_hits_brand VALUES
    (1, 'nike', 'us'), (2, 'adidas', 'de'), (3, 'puma', 'de'), (4, 'none', 'xx');
CREATE INDEX total_hits_brand_idx ON total_hits_brand
USING paradedb (id, (name::pdb.literal), (country::pdb.literal));

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb)
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country ||| 'de';

-- 3000 joined rows (adidas 2000, puma 1000).
SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) AS below,
       pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 3000}'::jsonb) AS exact,
       pdb.agg('{"value_count": {"field": "c.id"}}'::jsonb) AS plain
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country ||| 'de';

-- Not with GROUP BY over a join either.
SELECT b.name, pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1500}'::jsonb)
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country ||| 'de'
GROUP BY b.name ORDER BY b.name;

-- Not inside `pdb.combine_agg`.
SELECT b.name,
       pdb.combine_agg(pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1500}'::jsonb)) OVER ()
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country ||| 'de'
GROUP BY b.name ORDER BY b.name;

-- A nullable field: the join stops on rows that carry a value, so the
-- large limit reports the same count as the plain form.
SELECT pdb.agg('{"value_count": {"field": "c.rating"}}'::jsonb) AS plain,
       pdb.agg('{"value_count": {"field": "c.rating"}, "track_total_hits": 1000000}'::jsonb) AS exact
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country ||| 'de';

SELECT pdb.agg('{"value_count": {"field": "c.rating"}, "track_total_hits": 1000000}'::jsonb) AS exact_alone,
       pdb.agg('{"value_count": {"field": "c.rating"}, "track_total_hits": 10}'::jsonb) AS below
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country ||| 'de';

-- Two counts of the same rows are one count in the plan. The join ends once
-- the larger limit is settled.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) AS small,
       pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 2000}'::jsonb) AS large
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all();

SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) AS small,
       pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 2000}'::jsonb) AS large
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all();

-- The window form over a join. Without an ORDER BY any three rows will do, so
-- the join ends once the count is settled.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT c.id, pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) OVER ()
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all()
LIMIT 3;

SELECT count(*) AS rows, min(capped::text) AS capped, max(capped::text) AS same
FROM (
    SELECT c.id, pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) OVER () AS capped
    FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
    WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all()
    LIMIT 3
) s;

-- With an ORDER BY the join has to produce every row to find the first three.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT c.id, pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) OVER ()
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all()
ORDER BY c.price DESC LIMIT 3;

SELECT c.id, pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) OVER ()
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all()
ORDER BY c.price DESC LIMIT 3;

-- A join that runs once per outer row starts every run with its counts at
-- zero. Each run joins all 6000 'shoes' rows but the cheapest ones.
SELECT g, x.n
FROM generate_series(1, 3) g, LATERAL (
    SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) AS n
    FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
    WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all() AND c.price > g
) x
ORDER BY g;

-- So does a count on one table.
SELECT g, x.n
FROM generate_series(1, 3) g, LATERAL (
    SELECT pdb.agg('{"value_count": {"field": "id"}, "track_total_hits": 1000}'::jsonb) AS n
    FROM total_hits c
    WHERE c.description ||| 'shoes' AND c.price > g
) x
ORDER BY g;

PREPARE capped_join AS
SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb)
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all();
EXECUTE capped_join;
EXECUTE capped_join;
DEALLOCATE capped_join;

-- Distributed, the tasks of the join stop on totals they share. The count is
-- capped the same, and exact when the limit is not reached.
SET max_parallel_workers_per_gather = 4;
SET max_parallel_workers = 8;
SET paradedb.mpp_min_rows = 0;

SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb)
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all();

SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 10000}'::jsonb)
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all();

-- Two counts, each with its own total, and a count under a FILTER.
SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb) AS ids,
       pdb.agg('{"value_count": {"field": "c.rating"}, "track_total_hits": 5000}'::jsonb) AS ratings
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all();

SELECT pdb.agg('{"value_count": {"field": "c.id"}, "track_total_hits": 1000}'::jsonb)
       FILTER (WHERE b.country = 'de') AS german
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country @@@ pdb.all();

RESET paradedb.mpp_min_rows;
SET max_parallel_workers_per_gather = 0;

DROP TABLE total_hits_brand;

-- =====================================================================
-- SECTION 8: Deleted rows do not count towards the limit
-- =====================================================================
-- 5400 of the 6000 'shoes' rows are deleted but still in the index.

DELETE FROM total_hits WHERE description = 'shoes' AND id > 1000;

SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": 500}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SET max_parallel_workers_per_gather = 4;
SET debug_parallel_query = on;

SELECT pdb.agg('{"filter": "*", "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": 500}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

RESET debug_parallel_query;
SET max_parallel_workers_per_gather = 0;

-- =====================================================================
-- SECTION 9: Invalid and unsupported limits are rejected
-- =====================================================================

SELECT pdb.agg('{"filter": "*", "track_total_hits": 0}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": -1}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"filter": "*", "track_total_hits": "many"}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- Written inside the aggregation instead of beside it.
SELECT pdb.agg('{"value_count": {"field": "id", "track_total_hits": 1000}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- On an aggregation that is not a count.
SELECT pdb.agg('{"terms": {"field": "brand"}, "track_total_hits": 1000}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- On a nested aggregation.
SELECT pdb.agg('{"terms": {"field": "brand"}, "aggs": {"n": {"filter": "*", "track_total_hits": 10}}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- true asks for the exact count, as Elasticsearch has it.
SELECT pdb.agg('{"filter": "*", "track_total_hits": true}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- false would return no count.
SELECT pdb.agg('{"filter": "*", "track_total_hits": false}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- In the window form too.
SELECT id, pdb.agg('{"filter": "*", "track_total_hits": 0}'::jsonb) OVER ()
FROM total_hits WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 1;

DROP TABLE total_hits CASCADE;
RESET max_parallel_workers_per_gather;
RESET max_parallel_workers;
RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET min_parallel_table_scan_size;
RESET min_parallel_index_scan_size;
