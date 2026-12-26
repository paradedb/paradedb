\set ON_ERROR_STOP on
\timing on
CREATE TABLE fleet_bench (
    id integer PRIMARY KEY,
    body text NOT NULL,
    category text NOT NULL,
    tenant integer NOT NULL,
    rating integer NOT NULL,
    amount integer NOT NULL,
    revision integer NOT NULL
) USING paradedb_heap WITH (autovacuum_enabled = false, fillfactor = 90);

INSERT INTO fleet_bench
SELECT i,
       CASE WHEN i % 97 = 0 THEN 'rare signal network'
            WHEN i % 3 = 0 THEN 'green search engine search'
            WHEN i % 7 = 0 THEN 'river valley green'
            ELSE 'blue search engine' END,
       'cat' || (i % 8), (i * 37) % 64, (i * 73) % 101,
       ((i::bigint * 170567) % 1000000)::int, 0
FROM generate_series(1, :rows) i;
VACUUM (ANALYZE, FREEZE) fleet_bench;
SET max_parallel_maintenance_workers = 3;
CREATE INDEX fleet_bench_idx ON fleet_bench
USING paradedb (id, body, (category::pdb.literal), tenant, rating, amount)
WITH (remote_storage = true, target_segment_count = :segments,
      layer_sizes = '0', background_layer_sizes = '0', mutable_segment_rows = 1000);
ANALYZE fleet_bench;
SELECT count(*), min(num_docs), max(num_docs), sum(num_docs), sum(byte_size)
FROM pdb.index_info('fleet_bench_idx');
