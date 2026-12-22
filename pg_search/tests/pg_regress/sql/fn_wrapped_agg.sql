-- Test pdb.agg() wrapped in functions and CTEs
-- This test verifies that pdb.agg() works correctly when:
-- 1. Wrapped in another function call (like jsonb_pretty)
-- 2. Used in a CTE

-- Cleanup if exists
DROP TABLE IF EXISTS fn_wrapped_agg_logs CASCADE;

-- First, create the test table
CREATE TABLE fn_wrapped_agg_logs (
    log_id SERIAL PRIMARY KEY,
    description TEXT,
    category TEXT,
    timestamp TIMESTAMP DEFAULT NOW()
);

-- Create a ParadeDB index with fast fields for aggregation
CREATE INDEX fn_wrapped_agg_logs_idx ON fn_wrapped_agg_logs
USING paradedb (log_id, description, (category::pdb.unicode_words('columnar=true')));

-- Insert test data
INSERT INTO fn_wrapped_agg_logs (description, category) VALUES
    ('error in application', 'app'),
    ('error in database', 'db'),
    ('warning message', 'app'),
    ('error in network', 'network'),
    ('info message', 'app');

-- Test 1: Basic pdb.agg() with window function (should work)
-- Use pdb.all() to force custom scan
-- Only select indexed fields
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT log_id, description, category, pdb.agg('{"terms": {"field": "category"}}'::jsonb) OVER () 
FROM fn_wrapped_agg_logs
WHERE description @@@ pdb.all()
ORDER BY log_id DESC LIMIT 3;

SELECT log_id, description, category, pdb.agg('{"terms": {"field": "category"}}'::jsonb) OVER () 
FROM fn_wrapped_agg_logs
WHERE description @@@ pdb.all()
ORDER BY log_id DESC LIMIT 3;

-- Test 2: pdb.agg() wrapped in jsonb_pretty
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT log_id, description, category, jsonb_pretty(pdb.agg('{"terms": {"field": "category"}}'::jsonb) OVER ()) 
FROM fn_wrapped_agg_logs
WHERE description @@@ pdb.all()
ORDER BY log_id DESC LIMIT 3;

SELECT log_id, description, category, jsonb_pretty(pdb.agg('{"terms": {"field": "category"}}'::jsonb) OVER ()) 
FROM fn_wrapped_agg_logs
WHERE description @@@ pdb.all()
ORDER BY log_id DESC LIMIT 3;

-- Test 3: pdb.agg() in CTE
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
WITH agg AS (
    SELECT log_id, description, category, pdb.agg('{"terms": {"field": "category"}}'::jsonb) OVER () as agg_result
    FROM fn_wrapped_agg_logs
    WHERE description @@@ pdb.all()
    ORDER BY log_id DESC LIMIT 3
)
SELECT * FROM agg;

WITH agg AS (
    SELECT log_id, description, category, pdb.agg('{"terms": {"field": "category"}}'::jsonb) OVER () as agg_result
    FROM fn_wrapped_agg_logs
    WHERE description @@@ pdb.all()
    ORDER BY log_id DESC LIMIT 3
)
SELECT * FROM agg;

-- Test 4: pdb.agg() wrapped in CTE and then wrapped in function
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
WITH agg AS (
    SELECT log_id, description, category, pdb.agg('{"terms": {"field": "category"}}'::jsonb) OVER () as agg_result
    FROM fn_wrapped_agg_logs
    WHERE description @@@ pdb.all()
    ORDER BY log_id DESC LIMIT 3
)
SELECT log_id, description, category, jsonb_pretty(agg_result) FROM agg;

WITH agg AS (
    SELECT log_id, description, category, pdb.agg('{"terms": {"field": "category"}}'::jsonb) OVER () as agg_result
    FROM fn_wrapped_agg_logs
    WHERE description @@@ pdb.all()
    ORDER BY log_id DESC LIMIT 3
)
SELECT log_id, description, category, jsonb_pretty(agg_result) FROM agg;

-- =====================================================================
-- Non-Window Aggregates Wrapped in Functions (Issue #3757)
-- =====================================================================

SET paradedb.enable_aggregate_custom_scan TO on;

-- Add a numeric column for aggregate tests
ALTER TABLE fn_wrapped_agg_logs ADD COLUMN score INTEGER DEFAULT 50;
UPDATE fn_wrapped_agg_logs SET score = log_id * 10;

-- Recreate index with score column using v2 API
DROP INDEX fn_wrapped_agg_logs_idx;
CREATE INDEX fn_wrapped_agg_logs_idx ON fn_wrapped_agg_logs
USING paradedb (log_id, description, (category::pdb.literal), score);

-- Test 5: pdb.agg() wrapped in jsonb_pretty (non-window)
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT jsonb_pretty(pdb.agg('{"value_count": {"field": "score"}}'))
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT jsonb_pretty(pdb.agg('{"value_count": {"field": "score"}}'))
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 6: pdb.agg() with -> operator (non-window)
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT (pdb.agg('{"stats": {"field": "score"}}'))->'avg' as avg_score
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT (pdb.agg('{"stats": {"field": "score"}}'))->'avg' as avg_score
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 7: pdb.agg() wrapped in COALESCE (non-window)
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT COALESCE(pdb.agg('{"value_count": {"field": "score"}}'), '{}')
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT COALESCE(pdb.agg('{"value_count": {"field": "score"}}'), '{}')
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 8: Nested wrappers - jsonb_pretty(COALESCE(pdb.agg(...)))
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT jsonb_pretty(COALESCE(pdb.agg('{"value_count": {"field": "score"}}'), '{}'))
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT jsonb_pretty(COALESCE(pdb.agg('{"value_count": {"field": "score"}}'), '{}'))
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 9: Standard COUNT(*) wrapped in COALESCE (non-window)
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT COALESCE(COUNT(*), 0)
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT COALESCE(COUNT(*), 0)
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 10: Standard SUM wrapped in COALESCE (non-window)
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT COALESCE(SUM(score), 0)
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT COALESCE(SUM(score), 0)
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 11: Mixed wrapped and unwrapped aggregates in same SELECT
-- Both raw and wrapped pdb.agg() expressions read their native values from
-- custom_scan_tlist and are projected by PostgreSQL's ExecProject.
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT
    pdb.agg('{"value_count": {"field": "score"}}') as raw_count,
    (pdb.agg('{"stats": {"field": "score"}}'))->'avg' as avg_score
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT
    pdb.agg('{"value_count": {"field": "score"}}') as raw_count,
    (pdb.agg('{"stats": {"field": "score"}}'))->'avg' as avg_score
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 12: Multiple wrapped aggregates with different wrappers
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT
    jsonb_pretty(pdb.agg('{"value_count": {"field": "score"}}')) as pretty_count,
    (pdb.agg('{"stats": {"field": "score"}}'))->'max' as max_score,
    COALESCE(pdb.agg('{"sum": {"field": "score"}}'), '{}') as sum_score
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT
    jsonb_pretty(pdb.agg('{"value_count": {"field": "score"}}')) as pretty_count,
    (pdb.agg('{"stats": {"field": "score"}}'))->'max' as max_score,
    COALESCE(pdb.agg('{"sum": {"field": "score"}}'), '{}') as sum_score
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 13: Mixed standard aggregates - wrapped and unwrapped
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT
    COUNT(*) as raw_count,
    COALESCE(SUM(score), 0) as coalesced_sum
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT
    COUNT(*) as raw_count,
    COALESCE(SUM(score), 0) as coalesced_sum
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 15: Aggregates wrapped in expressions returning non-TantivyValue, array,
-- composite, enum, bytea, uuid, and timestamptz types (non-empty and empty sets,
-- ungrouped and grouped), plus multi-aggregate and deduplicated projections.
SET timezone = 'UTC';
CREATE TYPE fn_wrapped_agg_status AS ENUM ('empty', 'nonempty');

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT
    ARRAY[(COUNT(*))::text] AS count_text_arr,
    ARRAY[(SUM(score))::bigint] AS sum_int8_arr,
    jsonb_build_object('c', COUNT(*), 's', SUM(score)) AS summary_jsonb,
    to_timestamp(COUNT(*)::double precision) AS count_ts,
    convert_to((COUNT(*))::text, 'UTF8') AS count_bytes,
    ROW(COUNT(*), SUM(score)) AS count_sum_row,
    CASE WHEN COUNT(*) > 0 THEN 'nonempty'::fn_wrapped_agg_status ELSE 'empty'::fn_wrapped_agg_status END AS status,
    md5((COUNT(*))::text)::uuid AS count_uuid,
    COUNT(*) + COALESCE(SUM(score), 0) AS combined,
    COUNT(*) * 2 AS doubled_count
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT
    ARRAY[(COUNT(*))::text] AS count_text_arr,
    ARRAY[(SUM(score))::bigint] AS sum_int8_arr,
    jsonb_build_object('c', COUNT(*), 's', SUM(score)) AS summary_jsonb,
    to_timestamp(COUNT(*)::double precision) AS count_ts,
    convert_to((COUNT(*))::text, 'UTF8') AS count_bytes,
    ROW(COUNT(*), SUM(score)) AS count_sum_row,
    CASE WHEN COUNT(*) > 0 THEN 'nonempty'::fn_wrapped_agg_status ELSE 'empty'::fn_wrapped_agg_status END AS status,
    md5((COUNT(*))::text)::uuid AS count_uuid,
    COUNT(*) + COALESCE(SUM(score), 0) AS combined,
    COUNT(*) * 2 AS doubled_count
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Empty result set through AggregateScan (ungrouped):
SELECT
    ARRAY[(COUNT(*))::text] AS count_text_arr,
    ARRAY[(SUM(score))::bigint] AS sum_int8_arr,
    jsonb_build_object('c', COUNT(*), 's', SUM(score)) AS summary_jsonb,
    to_timestamp(COUNT(*)::double precision) AS count_ts,
    convert_to((COUNT(*))::text, 'UTF8') AS count_bytes,
    ROW(COUNT(*), SUM(score)) AS count_sum_row,
    CASE WHEN COUNT(*) > 0 THEN 'nonempty'::fn_wrapped_agg_status ELSE 'empty'::fn_wrapped_agg_status END AS status,
    md5((COUNT(*))::text)::uuid AS count_uuid,
    COUNT(*) + COALESCE(SUM(score), 0) AS combined,
    COUNT(*) * 2 AS doubled_count
FROM fn_wrapped_agg_logs
WHERE description ||| 'nomatch';

-- Grouped wrapped projections (non-empty and empty):
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT
    ARRAY[category] AS cat_arr,
    ARRAY[(COUNT(*))::text, COALESCE((SUM(score))::text, 'none')] AS metrics_arr,
    COUNT(*) + COALESCE(SUM(score), 0) AS combined
FROM fn_wrapped_agg_logs
WHERE description ||| 'error'
GROUP BY category
ORDER BY category;

SELECT
    ARRAY[category] AS cat_arr,
    ARRAY[(COUNT(*))::text, COALESCE((SUM(score))::text, 'none')] AS metrics_arr,
    COUNT(*) + COALESCE(SUM(score), 0) AS combined
FROM fn_wrapped_agg_logs
WHERE description ||| 'error'
GROUP BY category
ORDER BY category;

SELECT
    ARRAY[category] AS cat_arr,
    ARRAY[(COUNT(*))::text, COALESCE((SUM(score))::text, 'none')] AS metrics_arr
FROM fn_wrapped_agg_logs
WHERE description ||| 'nomatch'
GROUP BY category
ORDER BY category;

-- Test 16: Upper plan nodes above ungrouped AggregateScan (Issue #6617).
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT DISTINCT COUNT(*)
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT DISTINCT COUNT(*)
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT COUNT(*), SUM(COUNT(*)) OVER ()
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

SELECT COUNT(*), SUM(COUNT(*)) OVER ()
FROM fn_wrapped_agg_logs
WHERE description ||| 'error';

-- Test 17: GROUPING() declines Tantivy AggregateScan cleanly.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT category, GROUPING(category), COUNT(*)
FROM fn_wrapped_agg_logs
WHERE description ||| 'error'
GROUP BY category
ORDER BY category;

SELECT category, GROUPING(category), COUNT(*)
FROM fn_wrapped_agg_logs
WHERE description ||| 'error'
GROUP BY category
ORDER BY category;

-- Control results with AggregateScan disabled:
SET paradedb.enable_aggregate_custom_scan TO off;
SELECT
    ARRAY[(COUNT(*))::text] AS count_text_arr,
    ARRAY[(SUM(score))::bigint] AS sum_int8_arr,
    jsonb_build_object('c', COUNT(*), 's', SUM(score)) AS summary_jsonb,
    to_timestamp(COUNT(*)::double precision) AS count_ts,
    convert_to((COUNT(*))::text, 'UTF8') AS count_bytes,
    ROW(COUNT(*), SUM(score)) AS count_sum_row,
    CASE WHEN COUNT(*) > 0 THEN 'nonempty'::fn_wrapped_agg_status ELSE 'empty'::fn_wrapped_agg_status END AS status,
    md5((COUNT(*))::text)::uuid AS count_uuid,
    COUNT(*) + COALESCE(SUM(score), 0) AS combined,
    COUNT(*) * 2 AS doubled_count
FROM fn_wrapped_agg_logs
WHERE description ||| 'nomatch';

DROP TYPE fn_wrapped_agg_status;
RESET timezone;
RESET paradedb.enable_aggregate_custom_scan;

-- Test 14: A `VARIADIC` call around a window aggregate
-- `concat_ws` must get the array elements as separate arguments, as in PostgreSQL.
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT log_id, concat_ws('+', VARIADIC array_fill(COUNT(*) OVER (), ARRAY[2]))
FROM fn_wrapped_agg_logs
WHERE description ||| 'error'
ORDER BY log_id LIMIT 1;

SELECT log_id, concat_ws('+', VARIADIC array_fill(COUNT(*) OVER (), ARRAY[2]))
FROM fn_wrapped_agg_logs
WHERE description ||| 'error'
ORDER BY log_id LIMIT 1;

-- Cleanup
DROP TABLE fn_wrapped_agg_logs CASCADE;
