-- Capped counts in pdb.agg(): {"count": {"up_to": N}} counts rows up to N.
--
--   more rows than the limit -> the limit, with "relation": "gte"
--   otherwise                -> the exact count, with "relation": "eq"
-- A count without "up_to" is unchanged.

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
-- SECTION 1: A count without "up_to" is unchanged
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
SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- No single segment reaches the limit (1500 each), the total (6000) does.
SELECT pdb.agg('{"count": {"up_to": 2000}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- Fewer matches than the limit: exact.
SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

-- Exactly as many matches as the limit: still exact.
SELECT pdb.agg('{"count": {"up_to": 40}}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

-- One more match than the limit.
SELECT pdb.agg('{"count": {"up_to": 39}}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

-- No matches.
SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits WHERE description ||| 'nomatch';

-- An index that never held a row.
CREATE TABLE total_hits_empty (id INT PRIMARY KEY, description TEXT);
CREATE INDEX total_hits_empty_idx ON total_hits_empty USING paradedb (id, description);

SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits_empty WHERE description ||| 'shoes';

DROP TABLE total_hits_empty;

-- =====================================================================
-- SECTION 3: Same queries with parallel workers
-- =====================================================================
-- The answers must not depend on the number of workers.

-- debug_parallel_query is spelled force_parallel_mode before PostgreSQL 16.
CREATE PROCEDURE total_hits_force_parallel(mode TEXT) LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_config('debug_parallel_query', mode, false);
EXCEPTION WHEN undefined_object THEN
    PERFORM set_config('force_parallel_mode', mode, false);
END $$;

SET max_parallel_workers_per_gather = 4;
SET max_parallel_workers = 8;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SET min_parallel_table_scan_size = 0;
SET min_parallel_index_scan_size = 0;
CALL total_hits_force_parallel('on');

SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"count": {"up_to": 2000}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"count": {"up_to": 40}}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

SELECT pdb.agg('{"count": {"up_to": 39}}'::jsonb)
FROM total_hits WHERE description ||| 'rare';

-- =====================================================================
-- SECTION 4: A capped count next to aggregates that need every row
-- =====================================================================
-- Run with workers still enabled.

-- The sum must cover all 6000 rows, not the first 1000.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb) AS capped,
       pdb.agg('{"sum": {"field": "price"}}'::jsonb) AS total
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb) AS capped,
       pdb.agg('{"sum": {"field": "price"}}'::jsonb) AS total
FROM total_hits WHERE description ||| 'shoes';

-- A capped count and a standard COUNT(*).
SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb) AS capped,
       count(*) AS exact
FROM total_hits WHERE description ||| 'shoes';

-- Not with GROUP BY. For a count per group, nest it under `terms`.
SELECT brand, pdb.agg('{"count": {"up_to": 1500}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes'
GROUP BY brand ORDER BY brand;

-- With FILTER the limit applies to the filtered count (3000 nike rows).
SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb) FILTER (WHERE brand = 'nike') AS nike,
       pdb.agg('{"count": {"up_to": 5000}}'::jsonb) FILTER (WHERE brand = 'nike') AS nike_exact
FROM total_hits WHERE description ||| 'shoes';

-- Window form: the rows must still be the true top 5 by price.
SELECT id, price,
       pdb.agg('{"count": {"up_to": 1000}}'::jsonb) OVER () AS capped
FROM total_hits WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 5;

CALL total_hits_force_parallel('off');
SET max_parallel_workers_per_gather = 0;

-- How many segments a query reads before it stops. A segment it reads is
-- either checked for visibility or, once its heap blocks are all visible,
-- skipped.
CREATE FUNCTION total_hits_segments_read(query TEXT) RETURNS BIGINT
LANGUAGE plpgsql AS $$
DECLARE
    plan JSONB;
BEGIN
    EXECUTE 'EXPLAIN (ANALYZE, FORMAT JSON) ' || query INTO plan;
    RETURN (plan #>> '{0,Plan,Visibility,Segments Checked}')::BIGINT
         + (plan #>> '{0,Plan,Visibility,Segments Skipped}')::BIGINT;
END $$;

-- Each count stops at its own limit. The first segment settles both: it
-- holds 1500 'shoes' rows, 250 of them puma.
SELECT total_hits_segments_read($$
    SELECT pdb.agg('{"count": {"up_to": 100}}'::jsonb) FILTER (WHERE brand = 'puma'),
           pdb.agg('{"count": {"up_to": 1400}}'::jsonb)
    FROM total_hits WHERE description ||| 'shoes'
$$);

-- A segment where a FILTER matches no row still counts towards the other
-- limit. No row of the first batch has a price above 2500, and two segments
-- hold the 2901 rows the second count needs.
SELECT total_hits_segments_read($$
    SELECT pdb.agg('{"count": {"up_to": 100}}'::jsonb) FILTER (WHERE price > 2500),
           pdb.agg('{"count": {"up_to": 2900}}'::jsonb)
    FROM total_hits WHERE description ||| 'shoes'
$$);

DROP FUNCTION total_hits_segments_read;

-- Each limit stays with its own count. The small limits are settled in the
-- first segment, and the 1000 puma rows are still counted to the end.
SELECT pdb.agg('{"count": {"up_to": 10}}'::jsonb) AS first,
       pdb.agg('{"count": {"up_to": 12}}'::jsonb) AS second,
       pdb.agg('{"count": {"up_to": 1400}}'::jsonb) FILTER (WHERE brand = 'puma') AS puma
FROM total_hits WHERE description ||| 'shoes';

-- =====================================================================
-- SECTION 5: The visibility argument and prepared statements
-- =====================================================================

-- "eq" and "gte" are about the rows the transaction sees, so only the
-- default visibility is accepted.
SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb, 'transaction')
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb, 'raw')
FROM total_hits WHERE description ||| 'shoes';

-- A constant is refused when the query is planned.
EXPLAIN (COSTS OFF)
SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb, 'raw')
FROM total_hits WHERE description ||| 'shoes';

PREPARE capped(text) AS
SELECT pdb.agg('{"count": {"up_to": 100}}'::jsonb)
FROM total_hits WHERE description ||| $1;
SET plan_cache_mode = force_generic_plan;
EXECUTE capped('shoes');
EXECUTE capped('rare');
RESET plan_cache_mode;
DEALLOCATE capped;

-- A generic plan has no value for a visibility parameter, so each execution
-- checks the one it brings.
PREPARE capped_visibility(text) AS
SELECT pdb.agg('{"count": {"up_to": 100}}'::jsonb, $1)
FROM total_hits WHERE description ||| 'shoes';
SET plan_cache_mode = force_generic_plan;
EXECUTE capped_visibility('raw');
EXECUTE capped_visibility('transaction');

-- The window form checks it too.
PREPARE capped_visibility_window(text) AS
SELECT id, pdb.agg('{"count": {"up_to": 100}}'::jsonb, $1) OVER ()
FROM total_hits WHERE description ||| 'shoes'
ORDER BY id LIMIT 1;
EXECUTE capped_visibility_window('raw');
EXECUTE capped_visibility_window('transaction');
RESET plan_cache_mode;
DEALLOCATE capped_visibility;
DEALLOCATE capped_visibility_window;

-- =====================================================================
-- SECTION 6: Rescans and joins
-- =====================================================================

-- A scan that runs once per outer row starts every run with its total at zero.
SELECT g, x.n
FROM generate_series(1, 3) g, LATERAL (
    SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb) AS n
    FROM total_hits c
    WHERE c.description ||| 'shoes' AND c.price > g
) x
ORDER BY g;

-- A count of rows is for one table.
CREATE TABLE total_hits_brand (id INT PRIMARY KEY, name TEXT, country TEXT);
INSERT INTO total_hits_brand VALUES
    (1, 'nike', 'us'), (2, 'adidas', 'de'), (3, 'puma', 'de'), (4, 'none', 'xx');
CREATE INDEX total_hits_brand_idx ON total_hits_brand
USING paradedb (id, (name::pdb.literal), (country::pdb.literal));

SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits c JOIN total_hits_brand b ON c.brand = b.name
WHERE c.description ||| 'shoes' AND b.country ||| 'de';

DROP TABLE total_hits_brand;

-- =====================================================================
-- SECTION 7: Deleted rows do not count towards the limit
-- =====================================================================
-- 5400 of the 6000 'shoes' rows are deleted but still in the index.

DELETE FROM total_hits WHERE description = 'shoes' AND id > 1000;

SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"count": {"up_to": 500}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SET max_parallel_workers_per_gather = 4;
CALL total_hits_force_parallel('on');

SELECT pdb.agg('{"count": {"up_to": 1000}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

SELECT pdb.agg('{"count": {"up_to": 500}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

CALL total_hits_force_parallel('off');
SET max_parallel_workers_per_gather = 0;

-- =====================================================================
-- SECTION 8: Rejected requests, and a count under a bucket
-- =====================================================================

SELECT pdb.agg('{"count": {"up_to": 0}}'::jsonb)
FROM total_hits WHERE description ||| 'shoes';

-- Under a bucket, a count is of that bucket's rows: 300 nike, 200 adidas, 100 puma.
SELECT pdb.agg('{"terms": {"field": "brand"}, "aggs": {"n": {"count": {"up_to": 150}}}}'::jsonb) -> 'buckets'
FROM total_hits WHERE description ||| 'shoes';

-- There it is still a claim about the rows the transaction sees.
SELECT pdb.agg('{"terms": {"field": "brand"}, "aggs": {"n": {"count": {"up_to": 150}}}}'::jsonb, 'raw')
FROM total_hits WHERE description ||| 'shoes';

DROP TABLE total_hits CASCADE;
DROP PROCEDURE total_hits_force_parallel;
RESET max_parallel_workers_per_gather;
RESET max_parallel_workers;
RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET min_parallel_table_scan_size;
RESET min_parallel_index_scan_size;
