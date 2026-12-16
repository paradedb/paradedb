-- A FILTER that every aggregate of a query shares is pushed into the search
-- query, as if it were written in WHERE: the aggregates see the same rows
-- either way.

CREATE EXTENSION IF NOT EXISTS pg_search;
SET paradedb.enable_aggregate_custom_scan TO on;
SET max_parallel_workers_per_gather = 0;

DROP TABLE IF EXISTS filter_pushdown CASCADE;
CREATE TABLE filter_pushdown (
    id INT PRIMARY KEY,
    description TEXT,
    brand TEXT,
    price INT,
    rating INT,
    note TEXT
);

-- 1000 rows, 600 of them 'shoes': nike 300, adidas 200, puma 100.
-- rating is NULL on odd ids. note is not in the index.
INSERT INTO filter_pushdown
SELECT i,
       CASE WHEN i % 10 < 6 THEN 'shoes' ELSE 'other' END,
       CASE WHEN i % 10 < 3 THEN 'nike' WHEN i % 10 < 5 THEN 'adidas' WHEN i % 10 = 5 THEN 'puma' ELSE 'none' END,
       i,
       CASE WHEN i % 2 = 0 THEN i % 5 END,
       'n' || i
FROM generate_series(1, 1000) i;

CREATE INDEX filter_pushdown_idx ON filter_pushdown
USING paradedb (id, description, (brand::pdb.literal), price, rating);

-- =====================================================================
-- SECTION 1: The shared FILTER becomes part of the search
-- =====================================================================

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT count(*) FILTER (WHERE brand = 'puma')
FROM filter_pushdown WHERE description ||| 'shoes';

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT count(*) FILTER (WHERE brand = 'puma'), sum(price) FILTER (WHERE brand = 'puma')
FROM filter_pushdown WHERE description ||| 'shoes';

-- =====================================================================
-- SECTION 2: Results are those of the FILTER
-- =====================================================================

SELECT count(*) FILTER (WHERE brand = 'puma') AS n,
       count(rating) FILTER (WHERE brand = 'puma') AS rated,
       sum(price) FILTER (WHERE brand = 'puma') AS total,
       avg(price) FILTER (WHERE brand = 'puma') AS mean,
       min(price) FILTER (WHERE brand = 'puma') AS lowest,
       max(price) FILTER (WHERE brand = 'puma') AS highest
FROM filter_pushdown WHERE description ||| 'shoes';

SELECT pdb.agg('{"terms": {"field": "brand"}}'::jsonb) FILTER (WHERE price <= 100)
FROM filter_pushdown WHERE description ||| 'shoes';

-- No row passes the FILTER: a count is 0 and the others are NULL.
SELECT count(*) FILTER (WHERE brand = 'reebok') AS n,
       sum(price) FILTER (WHERE brand = 'reebok') AS total,
       min(price) FILTER (WHERE brand = 'reebok') AS lowest
FROM filter_pushdown WHERE description ||| 'shoes';

SELECT pdb.agg('{"terms": {"field": "brand"}}'::jsonb) FILTER (WHERE brand = 'reebok')
FROM filter_pushdown WHERE description ||| 'shoes';

-- No row matches the search either.
SELECT count(*) FILTER (WHERE brand = 'puma') AS n,
       avg(price) FILTER (WHERE brand = 'puma') AS mean
FROM filter_pushdown WHERE description ||| 'sandals';

-- =====================================================================
-- SECTION 3: Queries that keep their FILTERs
-- =====================================================================

-- A group none of whose rows pass the FILTER is still returned.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT brand, count(*) FILTER (WHERE price <= 100)
FROM filter_pushdown WHERE description ||| 'shoes'
GROUP BY brand ORDER BY brand;

SELECT brand, count(*) FILTER (WHERE price <= 2)
FROM filter_pushdown WHERE description ||| 'shoes'
GROUP BY brand ORDER BY brand;

-- An aggregate without the FILTER needs every row of the search.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT count(*) FILTER (WHERE brand = 'puma'), count(*)
FROM filter_pushdown WHERE description ||| 'shoes';

SELECT count(*) FILTER (WHERE brand = 'puma') AS puma, count(*) AS all_shoes
FROM filter_pushdown WHERE description ||| 'shoes';

-- Different FILTERs have no one condition to search for.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT count(*) FILTER (WHERE brand = 'puma'), count(*) FILTER (WHERE brand = 'nike')
FROM filter_pushdown WHERE description ||| 'shoes';

SELECT count(*) FILTER (WHERE brand = 'puma') AS puma, count(*) FILTER (WHERE brand = 'nike') AS nike
FROM filter_pushdown WHERE description ||| 'shoes';

-- A FILTER on a column outside the index is evaluated on the heap for every
-- row it is given, so the index has nothing to intersect.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT count(*) FILTER (WHERE note = 'n15')
FROM filter_pushdown WHERE description ||| 'shoes';

SELECT count(*) FILTER (WHERE note = 'n15')
FROM filter_pushdown WHERE description ||| 'shoes';

-- =====================================================================
-- SECTION 4: Parameters, dead rows and parallel workers
-- =====================================================================

-- A parameter in the FILTER is solved with the rest of the search.
SET plan_cache_mode = force_generic_plan;
PREPARE by_brand(text) AS
SELECT count(*) FILTER (WHERE brand = $1) AS n, max(price) FILTER (WHERE brand = $1) AS highest
FROM filter_pushdown WHERE description ||| 'shoes';
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF) EXECUTE by_brand('puma');
EXECUTE by_brand('puma');
EXECUTE by_brand('nike');
EXECUTE by_brand('reebok');
DEALLOCATE by_brand;
RESET plan_cache_mode;

-- Rows deleted or updated since the index was written are not counted.
DELETE FROM filter_pushdown WHERE brand = 'puma' AND id > 500;
UPDATE filter_pushdown SET price = price + 1000 WHERE brand = 'puma' AND id <= 100;

SELECT count(*) FILTER (WHERE brand = 'puma') AS n,
       sum(price) FILTER (WHERE brand = 'puma') AS total
FROM filter_pushdown WHERE description ||| 'shoes';

SET max_parallel_workers_per_gather = 4;
SET max_parallel_workers = 8;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SET min_parallel_table_scan_size = 0;
SET min_parallel_index_scan_size = 0;
SET debug_parallel_query = on;

SELECT count(*) FILTER (WHERE brand = 'puma') AS n,
       sum(price) FILTER (WHERE brand = 'puma') AS total
FROM filter_pushdown WHERE description ||| 'shoes';

RESET debug_parallel_query;
RESET max_parallel_workers;
RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET min_parallel_table_scan_size;
RESET min_parallel_index_scan_size;
SET max_parallel_workers_per_gather = 0;

-- =====================================================================
-- SECTION 5: The setting restores the filter aggregation
-- =====================================================================

SET paradedb.enable_aggregate_filter_pushdown TO off;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT count(*) FILTER (WHERE brand = 'puma')
FROM filter_pushdown WHERE description ||| 'shoes';

SELECT count(*) FILTER (WHERE brand = 'puma') AS n,
       sum(price) FILTER (WHERE brand = 'puma') AS total
FROM filter_pushdown WHERE description ||| 'shoes';

SELECT pdb.agg('{"terms": {"field": "brand"}}'::jsonb) FILTER (WHERE brand = 'reebok')
FROM filter_pushdown WHERE description ||| 'shoes';

RESET paradedb.enable_aggregate_filter_pushdown;

DROP TABLE filter_pushdown CASCADE;
RESET max_parallel_workers_per_gather;
RESET paradedb.enable_aggregate_custom_scan;
