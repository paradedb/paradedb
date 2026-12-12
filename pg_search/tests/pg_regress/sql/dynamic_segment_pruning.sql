-- Segments ruled out by a hash join's build-side keys are skipped before their scorers
-- open, per the segment statistics (`segments_pruned_dynamic`), on the standard scan and
-- on the lazy-sorted Top-K scan. The index has no `partition_by`.

CREATE EXTENSION IF NOT EXISTS pg_search;

SET max_parallel_workers_per_gather = 0;
SET enable_indexscan = off;
SET paradedb.enable_join_custom_scan = on;

CREATE TABLE dsp_customers (id bigint, region text) WITH (autovacuum_enabled = false);
INSERT INTO dsp_customers
SELECT g, CASE WHEN g BETWEEN 510 AND 515 THEN 'nz' ELSE 'other' END
FROM generate_series(1, 2000) g;

CREATE TABLE dsp_orders (id bigint, customer_id bigint, created_at timestamp, note text)
WITH (autovacuum_enabled = false);

CREATE INDEX dsp_customers_idx ON dsp_customers USING paradedb (id, region);
CREATE INDEX dsp_orders_idx ON dsp_orders USING paradedb (id, customer_id, created_at, note)
WITH (target_segment_count = 8, background_layer_sizes = '0');

-- Four segments holding customers 1-500, 501-1000, 1001-1500 and 1501-2000.
SET paradedb.global_mutable_segment_rows = 0;
INSERT INTO dsp_orders
SELECT g, (g - 1) / 10 + 1, '2024-01-01'::timestamp + g * interval '1 hour', 'refund ' || g
FROM generate_series(1, 5000) g;
INSERT INTO dsp_orders
SELECT g, (g - 1) / 10 + 1, '2024-01-01'::timestamp + g * interval '1 hour', 'refund ' || g
FROM generate_series(5001, 10000) g;
INSERT INTO dsp_orders
SELECT g, (g - 1) / 10 + 1, '2024-01-01'::timestamp + g * interval '1 hour', 'refund ' || g
FROM generate_series(10001, 15000) g;
INSERT INTO dsp_orders
SELECT g, (g - 1) / 10 + 1, '2024-01-01'::timestamp + g * interval '1 hour', 'refund ' || g
FROM generate_series(15001, 20000) g;
RESET paradedb.global_mutable_segment_rows;

SELECT count(*) AS segments, sum(num_docs) AS docs FROM pdb.index_info('dsp_orders_idx');

-- The build side holds customers 510-515, which only the second segment can contain.
SELECT count(*) FROM dsp_orders o JOIN dsp_customers c ON o.customer_id = c.id
WHERE c.region ||| 'nz';

SELECT o.id, o.customer_id FROM dsp_orders o JOIN dsp_customers c ON o.customer_id = c.id
WHERE c.region ||| 'nz'
ORDER BY o.id LIMIT 5;

CREATE FUNCTION dsp_pruned(query text) RETURNS text LANGUAGE plpgsql AS $$
DECLARE
    line text;
BEGIN
    FOR line IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) ' || query LOOP
        IF line ~ 'segments_pruned_dynamic=' THEN
            RETURN substring(line from 'segments_pruned_dynamic=[0-9]+');
        END IF;
    END LOOP;
    RETURN 'none';
END;
$$;

-- Standard scan under the aggregate, and the lazy-sorted Top-K scan.
SELECT dsp_pruned($q$SELECT count(*) FROM dsp_orders o JOIN dsp_customers c
    ON o.customer_id = c.id WHERE c.region ||| 'nz'$q$) AS aggregate_scan;
SELECT dsp_pruned($q$SELECT o.id FROM dsp_orders o JOIN dsp_customers c
    ON o.customer_id = c.id WHERE c.region ||| 'nz' ORDER BY o.id LIMIT 5$q$) AS lazy_sort;

-- Build-side keys spanning every segment skip nothing.
SELECT dsp_pruned($q$SELECT count(*) FROM dsp_orders o JOIN dsp_customers c
    ON o.customer_id = c.id WHERE c.region ||| 'other'$q$) AS all_segments_match;

-- With segment pruning disabled, every segment is read and the answers are unchanged.
SET paradedb.enable_segment_pruning = off;
SELECT dsp_pruned($q$SELECT count(*) FROM dsp_orders o JOIN dsp_customers c
    ON o.customer_id = c.id WHERE c.region ||| 'nz'$q$) AS disabled;
SELECT count(*) FROM dsp_orders o JOIN dsp_customers c ON o.customer_id = c.id
WHERE c.region ||| 'nz';
SELECT o.id, o.customer_id FROM dsp_orders o JOIN dsp_customers c ON o.customer_id = c.id
WHERE c.region ||| 'nz'
ORDER BY o.id LIMIT 5;
RESET paradedb.enable_segment_pruning;

DROP FUNCTION dsp_pruned(text);
DROP TABLE dsp_orders, dsp_customers;
