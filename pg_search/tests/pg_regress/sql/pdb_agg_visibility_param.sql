-- pdb.agg() takes its visibility as a query parameter: a generic plan has no
-- value for it, so the value is read when the query runs.

CREATE EXTENSION IF NOT EXISTS pg_search;
SET paradedb.enable_aggregate_custom_scan TO on;
SET max_parallel_workers_per_gather = 0;

DROP TABLE IF EXISTS vis_param_products CASCADE;
DROP TABLE IF EXISTS vis_param_brands CASCADE;
CREATE TABLE vis_param_products (id INT PRIMARY KEY, description TEXT, brand TEXT, price INT)
WITH (autovacuum_enabled = false);
CREATE TABLE vis_param_brands (id INT PRIMARY KEY, name TEXT, country TEXT);
INSERT INTO vis_param_products
SELECT i, 'shoes', CASE WHEN i % 2 = 0 THEN 'nike' ELSE 'puma' END, i
FROM generate_series(1, 10) AS i;
INSERT INTO vis_param_brands VALUES (1, 'nike', 'us'), (2, 'puma', 'de');
CREATE INDEX vis_param_products_idx ON vis_param_products
USING paradedb (id, description, (brand::pdb.literal), price);
CREATE INDEX vis_param_brands_idx ON vis_param_brands
USING paradedb (id, (name::pdb.literal), (country::pdb.literal));

-- Four deleted rows are still in the index: 'raw' counts them, 'transaction'
-- does not.
DELETE FROM vis_param_products WHERE id > 6;

SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, 'raw') AS raw
FROM vis_param_products WHERE description ||| 'shoes';

SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb) AS transaction
FROM vis_param_products WHERE description ||| 'shoes';

-- =====================================================================
-- One table
-- =====================================================================

PREPARE one_table(text) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1)
FROM vis_param_products WHERE description ||| 'shoes';
PREPARE one_table_varchar(varchar) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1)
FROM vis_param_products WHERE description ||| 'shoes';
PREPARE one_table_solve_mvcc(boolean) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1)
FROM vis_param_products WHERE description ||| 'shoes';
PREPARE one_table_window(text) AS
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1) OVER ()
FROM vis_param_products WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 1;

-- A custom plan has the value when it is planned.
EXECUTE one_table('raw');
EXECUTE one_table('transaction');

SET plan_cache_mode = force_generic_plan;
EXECUTE one_table('raw');
EXECUTE one_table('transaction');
EXECUTE one_table(NULL);
EXECUTE one_table('nonsense');
EXECUTE one_table_varchar('raw');
EXECUTE one_table_solve_mvcc(false);
EXECUTE one_table_solve_mvcc(true);
EXECUTE one_table_window('raw');
EXECUTE one_table_window('transaction');
RESET plan_cache_mode;

-- A parameter beside a literal is compared with it when the query runs, so
-- both plans accept the same calls.
PREPARE mixed(text) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1) AS n,
       pdb.agg('{"max": {"field": "price"}}'::jsonb, 'raw') AS highest
FROM vis_param_products WHERE description ||| 'shoes';
SET plan_cache_mode = force_custom_plan;
EXECUTE mixed('raw');
EXECUTE mixed('transaction');
SET plan_cache_mode = force_generic_plan;
EXECUTE mixed('raw');
EXECUTE mixed('transaction');
RESET plan_cache_mode;

-- A domain is read as the type it is over.
CREATE DOMAIN vis_param_flag AS boolean;
CREATE DOMAIN vis_param_mode AS text;
PREPARE one_table_flag(vis_param_flag) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1)
FROM vis_param_products WHERE description ||| 'shoes';
PREPARE one_table_mode(vis_param_mode) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1)
FROM vis_param_products WHERE description ||| 'shoes';
SET plan_cache_mode = force_generic_plan;
EXECUTE one_table_flag(false);
EXECUTE one_table_flag(true);
EXECUTE one_table_mode('raw');
EXECUTE one_table_mode('transaction');
RESET plan_cache_mode;
DEALLOCATE one_table_flag;
DEALLOCATE one_table_mode;
DROP DOMAIN vis_param_flag;
DROP DOMAIN vis_param_mode;

-- A constant expression is folded and read, in the aggregate form and in the
-- window form.
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, 'raw'::char(3))
FROM vis_param_products WHERE description ||| 'shoes';
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb, 'raw'::char(3)) OVER ()
FROM vis_param_products WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 1;
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb, lower('RAW')) OVER ()
FROM vis_param_products WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 1;
SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb, NOT true) OVER ()
FROM vis_param_products WHERE description ||| 'shoes'
ORDER BY price DESC LIMIT 1;

-- An ORDER BY inside the aggregate is not a visibility.
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb ORDER BY id)
FROM vis_param_products WHERE description ||| 'shoes';

-- =====================================================================
-- Over a join
-- =====================================================================

PREPARE joined(text) AS
SELECT pdb.agg('{"value_count": {"field": "p.id"}}'::jsonb, $1)
FROM vis_param_products p JOIN vis_param_brands b ON p.brand = b.name
WHERE p.description ||| 'shoes' AND b.country @@@ pdb.all();
PREPARE joined_mixed(text) AS
SELECT pdb.agg('{"value_count": {"field": "p.id"}}'::jsonb, $1) AS n,
       pdb.agg('{"max": {"field": "p.price"}}'::jsonb, 'raw') AS highest
FROM vis_param_products p JOIN vis_param_brands b ON p.brand = b.name
WHERE p.description ||| 'shoes' AND b.country @@@ pdb.all();

-- The window form over a join reads the rows the scan returns, so only the
-- default is supported there.
PREPARE joined_window(text) AS
SELECT p.id, pdb.agg('{"value_count": {"field": "p.id"}}'::jsonb, $1) OVER ()
FROM vis_param_products p JOIN vis_param_brands b ON p.brand = b.name
WHERE p.description ||| 'shoes' AND b.country @@@ pdb.all()
ORDER BY p.price DESC LIMIT 1;
PREPARE joined_window_solve_mvcc(boolean) AS
SELECT p.id, pdb.agg('{"value_count": {"field": "p.id"}}'::jsonb, $1) OVER ()
FROM vis_param_products p JOIN vis_param_brands b ON p.brand = b.name
WHERE p.description ||| 'shoes' AND b.country @@@ pdb.all()
ORDER BY p.price DESC LIMIT 1;

SET plan_cache_mode = force_generic_plan;
EXECUTE joined('raw');
EXECUTE joined('transaction');
SET plan_cache_mode = force_custom_plan;
EXECUTE joined_mixed('raw');
EXECUTE joined_mixed('transaction');
-- A custom plan refuses the window form as it does a literal: the scan is
-- declined when the query is planned.
EXECUTE joined_window('raw');
EXECUTE joined_window('transaction');
SET plan_cache_mode = force_generic_plan;
EXECUTE joined_mixed('raw');
EXECUTE joined_mixed('transaction');
EXECUTE joined_window('raw');
EXECUTE joined_window('nonsense');
EXECUTE joined_window('transaction');
EXECUTE joined_window_solve_mvcc(false);
EXECUTE joined_window_solve_mvcc(true);

-- A visibility that is neither a constant nor a parameter has no value to read.
PREPARE not_a_parameter(text) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, coalesce($1, 'transaction'))
FROM vis_param_products WHERE description ||| 'shoes';
EXECUTE not_a_parameter('raw');

-- Nor does a parameter under a function call or a cast that converts it.
PREPARE under_a_function(text) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, reverse($1))
FROM vis_param_products WHERE description ||| 'shoes';
EXECUTE under_a_function('war');
PREPARE under_a_cast(text) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1::boolean)
FROM vis_param_products WHERE description ||| 'shoes';
EXECUTE under_a_cast('false');

-- A custom plan folds such an expression to a constant, and reads it.
SET plan_cache_mode = force_custom_plan;
EXECUTE under_a_function('war');

-- A parameter that PostgreSQL passes as text without converting it is read in
-- both plans: one of a type that relabels to text, or under a cast that does.
CREATE EXTENSION IF NOT EXISTS citext;
PREPARE relabeled(citext) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1)
FROM vis_param_products WHERE description ||| 'shoes';
PREPARE cast_arg(varchar) AS
SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1::text)
FROM vis_param_products WHERE description ||| 'shoes';
EXECUTE relabeled('raw');
EXECUTE cast_arg('raw');
SET plan_cache_mode = force_generic_plan;
EXECUTE relabeled('raw');
EXECUTE cast_arg('raw');
RESET plan_cache_mode;

-- A plan made without parameter values has none to read. EXPLAIN takes
-- GENERIC_PLAN from PostgreSQL 16 on.
DO $$
DECLARE
    query text;
BEGIN
    IF current_setting('server_version_num')::int < 160000 THEN
        RETURN;
    END IF;
    FOREACH query IN ARRAY ARRAY[
        $q$SELECT pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1::text)
           FROM vis_param_products WHERE description ||| 'shoes'$q$,
        $q$SELECT id, pdb.agg('{"value_count": {"field": "id"}}'::jsonb, $1::text) OVER ()
           FROM vis_param_products WHERE description ||| 'shoes'
           ORDER BY price DESC LIMIT 1$q$,
        $q$SELECT pdb.agg('{"value_count": {"field": "p.id"}}'::jsonb, $1::text)
           FROM vis_param_products p JOIN vis_param_brands b ON p.brand = b.name
           WHERE p.description ||| 'shoes' AND b.country @@@ pdb.all()$q$,
        $q$SELECT p.id, pdb.agg('{"value_count": {"field": "p.id"}}'::jsonb, $1::text) OVER ()
           FROM vis_param_products p JOIN vis_param_brands b ON p.brand = b.name
           WHERE p.description ||| 'shoes' AND b.country @@@ pdb.all()
           ORDER BY p.price DESC LIMIT 1$q$
    ] LOOP
        EXECUTE 'EXPLAIN (COSTS OFF, GENERIC_PLAN) ' || query;
    END LOOP;
END
$$;

-- =====================================================================
-- Over a join, with MPP workers
-- =====================================================================

-- The workers scan under the visibility the leader read from the parameter.
SET max_parallel_workers_per_gather = 3;
SET max_parallel_workers = 8;
SET min_parallel_table_scan_size = 0;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SET paradedb.mpp_min_rows = 0;

CREATE TABLE vis_param_mpp_products (id INT PRIMARY KEY, description TEXT, brand TEXT)
WITH (autovacuum_enabled = false);
CREATE INDEX vis_param_mpp_products_idx ON vis_param_mpp_products
USING paradedb (id, description, (brand::pdb.literal));
-- Two segments, so that the scan has work to share.
SET paradedb.global_mutable_segment_rows = 0;
INSERT INTO vis_param_mpp_products
SELECT i, 'shoes', CASE WHEN i % 2 = 0 THEN 'nike' ELSE 'puma' END
FROM generate_series(1, 500) AS i;
INSERT INTO vis_param_mpp_products
SELECT i, 'shoes', CASE WHEN i % 2 = 0 THEN 'nike' ELSE 'puma' END
FROM generate_series(501, 1000) AS i;
RESET paradedb.global_mutable_segment_rows;
DELETE FROM vis_param_mpp_products WHERE id > 600;

PREPARE joined_mpp(text) AS
SELECT pdb.agg('{"value_count": {"field": "p.id"}}'::jsonb, $1)
FROM vis_param_mpp_products p JOIN vis_param_brands b ON p.brand = b.name
WHERE p.description ||| 'shoes' AND b.country @@@ pdb.all();

SET plan_cache_mode = force_generic_plan;
DO $$
DECLARE
    line text;
    distributed boolean := false;
BEGIN
    FOR line IN EXECUTE $q$EXPLAIN (COSTS OFF) EXECUTE joined_mpp('raw')$q$ LOOP
        distributed := distributed OR line LIKE '%DistributedExec%';
    END LOOP;
    IF NOT distributed THEN
        RAISE EXCEPTION 'expected a plan that runs on MPP workers';
    END IF;
END
$$;
EXECUTE joined_mpp('raw');
EXECUTE joined_mpp('transaction');
RESET plan_cache_mode;

DROP TABLE vis_param_mpp_products;
RESET paradedb.mpp_min_rows;
RESET parallel_tuple_cost;
RESET parallel_setup_cost;
RESET min_parallel_table_scan_size;
RESET max_parallel_workers;
SET max_parallel_workers_per_gather = 0;

DEALLOCATE ALL;
DROP TABLE vis_param_products CASCADE;
DROP TABLE vis_param_brands CASCADE;
RESET max_parallel_workers_per_gather;
RESET paradedb.enable_aggregate_custom_scan;
