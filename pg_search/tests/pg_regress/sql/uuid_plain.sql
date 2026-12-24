-- `paradedb.uuid_column_codec = 'plain'` writes every segment of a `uuid` column with the
-- plain codec. The column then has no term dictionary and no term ordinals.

SET max_parallel_workers_per_gather = 0;
SET enable_indexscan TO OFF;

CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_join_custom_scan = on;

DROP TABLE IF EXISTS plain_uuid CASCADE;
DROP TABLE IF EXISTS plain_build CASCADE;
DROP TABLE IF EXISTS plain_probe CASCADE;

-- Only the index build reads the GUC, so the later segments are plain after the `RESET`.
-- The index must return the heap values after merges and deletes.
SET paradedb.enable_aggregate_custom_scan = off;
CREATE TABLE plain_uuid (id serial PRIMARY KEY, u uuid, tags uuid[], k int, body text);
SET paradedb.uuid_column_codec = 'plain';
CREATE INDEX plain_uuid_idx ON plain_uuid USING paradedb (id, u, tags, k, body)
    WITH (sort_by = 'k ASC NULLS FIRST', background_layer_sizes = '0');
RESET paradedb.uuid_column_codec;
DO $$ BEGIN FOR j IN 1..40 LOOP
    INSERT INTO plain_uuid (u, tags, k, body)
    SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('u' || j || '-' || i)::uuid END,
           CASE WHEN i % 11 = 0 THEN NULL ELSE ARRAY[md5('t' || i)::uuid, md5('t' || j)::uuid] END,
           (i * j) % 100,
           'body'
    FROM generate_series(1, 200) i;
END LOOP; END $$;
SELECT count(*) < 40 AS merged FROM pdb.index_info('plain_uuid_idx');
DELETE FROM plain_uuid WHERE id % 7 = 0;
VACUUM plain_uuid;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) AS rows, count(*) FILTER (WHERE i.u IS DISTINCT FROM h.u) AS mismatches
FROM (SELECT id, u FROM plain_uuid WHERE body @@@ 'body' OFFSET 0) i
JOIN plain_uuid h USING (id);
SELECT count(*) AS rows, count(*) FILTER (WHERE i.u IS DISTINCT FROM h.u) AS mismatches
FROM (SELECT id, u FROM plain_uuid WHERE body @@@ 'body' OFFSET 0) i
JOIN plain_uuid h USING (id);

-- Only an `unnest` reads a `uuid[]` column from the index.
EXPLAIN (COSTS OFF, TIMING OFF)
WITH i AS MATERIALIZED (
    SELECT p.id, t FROM plain_uuid p CROSS JOIN LATERAL unnest(p.tags) AS t
    WHERE p.body @@@ 'body' ORDER BY p.id, t LIMIT 100000
), h AS MATERIALIZED (
    SELECT id, unnest(tags) AS t FROM plain_uuid
)
SELECT (SELECT count(*) FROM i) AS rows,
       (SELECT count(*) FROM (TABLE i EXCEPT ALL TABLE h) d) AS only_in_index,
       (SELECT count(*) FROM (TABLE h EXCEPT ALL TABLE i) d) AS only_in_heap;
WITH i AS MATERIALIZED (
    SELECT p.id, t FROM plain_uuid p CROSS JOIN LATERAL unnest(p.tags) AS t
    WHERE p.body @@@ 'body' ORDER BY p.id, t LIMIT 100000
), h AS MATERIALIZED (
    SELECT id, unnest(tags) AS t FROM plain_uuid
)
SELECT (SELECT count(*) FROM i) AS rows,
       (SELECT count(*) FROM (TABLE i EXCEPT ALL TABLE h) d) AS only_in_index,
       (SELECT count(*) FROM (TABLE h EXCEPT ALL TABLE i) d) AS only_in_heap;

-- A filter still finds its rows, in the postings or in a scan of the column.
SET paradedb.enable_aggregate_custom_scan = on;
SELECT count(*) FROM plain_uuid WHERE body @@@ 'body' AND u = md5('u7-8')::uuid;
SELECT count(*) FROM plain_uuid
WHERE body @@@ 'body' AND u IN (md5('u7-8')::uuid, md5('u9-11')::uuid, md5('u99')::uuid);
SELECT count(*) FROM plain_uuid WHERE body @@@ 'body' AND md5('t7')::uuid = ANY(tags);

-- Top K compares the values themselves.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM plain_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 3;
SELECT id, u FROM plain_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 3;

-- Each row of a plain column is a group of its own, so the scan reads the values.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT u, count(*) FROM plain_uuid WHERE body @@@ 'body' GROUP BY u ORDER BY u LIMIT 3;
SELECT u, count(*) FROM plain_uuid WHERE body @@@ 'body' GROUP BY u ORDER BY u LIMIT 3;

-- The build side keeps 20 of the 2,000 keys. The join filter scans the column for them.
CREATE TABLE plain_build (id uuid PRIMARY KEY, keep boolean NOT NULL, ordinal bigint NOT NULL)
    WITH (autovacuum_enabled = false);
CREATE TABLE plain_probe (id bigserial PRIMARY KEY, fk uuid NOT NULL, amount bigint NOT NULL)
    WITH (autovacuum_enabled = false);
INSERT INTO plain_build (id, keep, ordinal)
SELECT md5('k' || i)::uuid, i <= 20, i FROM generate_series(1, 2000) i;
INSERT INTO plain_probe (fk, amount)
SELECT md5('k' || i)::uuid, i FROM generate_series(1, 2000) i;
SET paradedb.uuid_column_codec = 'plain';
CREATE INDEX plain_build_idx ON plain_build USING paradedb (id, keep, ordinal);
CREATE INDEX plain_probe_idx ON plain_probe USING paradedb (id, fk, amount);
RESET paradedb.uuid_column_codec;
ANALYZE plain_build;
ANALYZE plain_probe;
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
SELECT b.ordinal
FROM plain_build b
JOIN plain_probe p ON p.fk = b.id
WHERE b.id @@@ pdb.all() AND b.keep = true AND p.amount >= 0
ORDER BY b.ordinal ASC
LIMIT 10;
SELECT b.ordinal
FROM plain_build b
JOIN plain_probe p ON p.fk = b.id
WHERE b.id @@@ pdb.all() AND b.keep = true AND p.amount >= 0
ORDER BY b.ordinal ASC
LIMIT 10;

-- A `sort_by` or `partition_by` field keeps its dictionary, so Top K sorts on it.
SET paradedb.uuid_column_codec = 'plain';
DROP INDEX plain_probe_idx;
CREATE INDEX plain_probe_idx ON plain_probe USING paradedb (id, fk, amount)
    WITH (sort_by = 'fk ASC NULLS FIRST');
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, fk FROM plain_probe WHERE amount @@@ '>= 0' ORDER BY fk NULLS FIRST, id LIMIT 3;
SELECT id, fk FROM plain_probe WHERE amount @@@ '>= 0' ORDER BY fk NULLS FIRST, id LIMIT 3;
DROP INDEX plain_probe_idx;
SET max_parallel_maintenance_workers TO 0;
CREATE INDEX plain_probe_idx ON plain_probe USING paradedb (id, fk, amount)
    WITH (partition_by = 'fk', target_segment_count = 4);
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, fk FROM plain_probe WHERE amount @@@ '>= 0' ORDER BY fk NULLS FIRST, id LIMIT 3;
SELECT id, fk FROM plain_probe WHERE amount @@@ '>= 0' ORDER BY fk NULLS FIRST, id LIMIT 3;

DROP TABLE plain_uuid, plain_build, plain_probe CASCADE;
