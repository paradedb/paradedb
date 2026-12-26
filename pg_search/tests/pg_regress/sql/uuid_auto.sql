-- Each segment picks the codec of a `uuid` column from its rows per distinct value.
-- A query then reads dictionary segments and plain segments of one column.

\i common/common_setup.sql

SET paradedb.enable_join_custom_scan = on;

DROP TABLE IF EXISTS auto_uuid CASCADE;
DROP TABLE IF EXISTS auto_dim CASCADE;
DROP TABLE IF EXISTS auto_big CASCADE;
DROP TABLE IF EXISTS auto_merge CASCADE;
DROP TABLE IF EXISTS auto_arr CASCADE;

-- The tables of this test are sized for a boundary of 4 rows per distinct value.
SET paradedb.uuid_auto_codec_min_rows_per_value = 4;

CREATE TABLE auto_uuid (id serial PRIMARY KEY, u uuid, fk uuid, g uuid, k int, body text)
    WITH (autovacuum_enabled = false);
CREATE TABLE auto_dim (id uuid PRIMARY KEY, keep boolean NOT NULL, label text NOT NULL)
    WITH (autovacuum_enabled = false);
CREATE INDEX auto_uuid_idx ON auto_uuid USING paradedb (id, u, fk, g, k, body);

-- The first segment has 8 rows per `u` and a `fk` per row. The second one is the opposite.
-- So `u` and `fk` have one dictionary segment and one plain segment. `g` has two dictionaries.
SET paradedb.global_mutable_segment_rows = 0;
INSERT INTO auto_uuid (u, fk, g, k, body)
SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('u' || i % 50)::uuid END,
       md5('d' || i)::uuid, md5('g' || i % 50)::uuid, i % 7, 'body'
FROM generate_series(1, 400) i;
INSERT INTO auto_uuid (u, fk, g, k, body)
SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('v' || i)::uuid END,
       md5('d' || i % 50)::uuid, md5('g' || i % 40)::uuid, i % 7, 'body'
FROM generate_series(1, 400) i;
RESET paradedb.global_mutable_segment_rows;
SELECT count(*) AS segments FROM pdb.index_info('auto_uuid_idx');

INSERT INTO auto_dim (id, keep, label)
SELECT md5('d' || i)::uuid, i % 10 = 0, 'label ' || i FROM generate_series(1, 400) i;
CREATE INDEX auto_dim_idx ON auto_dim USING paradedb (id, keep, label);

-- `u` has 5000 rows over 10 values in one segment and 200 mostly distinct rows in the other.
-- `p` is plain in both segments and `g` has two dictionaries. Every row joins a kept `auto_dim`.
CREATE TABLE auto_big (id serial PRIMARY KEY, u uuid, p uuid, g uuid, fk uuid, k int, body text)
    WITH (autovacuum_enabled = false);
CREATE INDEX auto_big_idx ON auto_big USING paradedb (id, u, p, g, fk, k, body);
SET paradedb.global_mutable_segment_rows = 0;
INSERT INTO auto_big (u, p, g, fk, k, body)
SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('u' || i % 10)::uuid END,
       CASE WHEN i % 13 = 0 THEN NULL ELSE md5('p' || i)::uuid END,
       md5('g' || i % 5)::uuid, md5('d' || (i % 40 + 1) * 10)::uuid, i % 7, 'body'
FROM generate_series(1, 5000) i;
INSERT INTO auto_big (u, p, g, fk, k, body)
SELECT CASE WHEN i % 13 = 0 THEN NULL WHEN i % 4 = 0 THEN md5('u' || i % 10)::uuid
            ELSE md5('v' || i)::uuid END,
       CASE WHEN i % 13 = 0 THEN NULL ELSE md5('q' || i)::uuid END,
       md5('g' || i % 5)::uuid, md5('d' || (i % 40 + 1) * 10)::uuid, i % 7, 'body'
FROM generate_series(1, 200) i;
RESET paradedb.global_mutable_segment_rows;
SELECT count(*) AS segments FROM pdb.index_info('auto_big_idx');
ANALYZE auto_uuid;
ANALYZE auto_dim;
ANALYZE auto_big;

-- The index returns the heap values of `u` and `fk`.
SET paradedb.enable_aggregate_custom_scan = off;
SET paradedb.columnar_exec_column_threshold = 4;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) AS rows,
       count(*) FILTER (WHERE i.u IS DISTINCT FROM h.u OR i.fk IS DISTINCT FROM h.fk) AS mismatches
FROM (SELECT id, u, fk FROM auto_uuid WHERE body @@@ 'body' OFFSET 0) i
JOIN auto_uuid h USING (id);
SELECT count(*) AS rows,
       count(*) FILTER (WHERE i.u IS DISTINCT FROM h.u OR i.fk IS DISTINCT FROM h.fk) AS mismatches
FROM (SELECT id, u, fk FROM auto_uuid WHERE body @@@ 'body' OFFSET 0) i
JOIN auto_uuid h USING (id);
RESET paradedb.columnar_exec_column_threshold;
SET paradedb.enable_aggregate_custom_scan = on;

-- A filter finds its rows in both kinds of segment.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) FROM auto_uuid
WHERE body @@@ 'body' AND u IN (md5('u7')::uuid, md5('v7')::uuid, md5('none')::uuid);
SELECT count(*) FROM auto_uuid
WHERE body @@@ 'body' AND u IN (md5('u7')::uuid, md5('v7')::uuid, md5('none')::uuid);
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) FROM auto_uuid WHERE body @@@ 'body' AND u > md5('u7')::uuid;
SELECT count(*) FROM auto_uuid WHERE body @@@ 'body' AND u > md5('u7')::uuid;
SET paradedb.enable_custom_scan = off;
SET paradedb.enable_aggregate_custom_scan = off;
SELECT count(*) FROM auto_uuid WHERE u > md5('u7')::uuid;
SET paradedb.enable_custom_scan = on;
SET paradedb.enable_aggregate_custom_scan = on;

-- A `count` of the column reads its NULLs with no decode.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*), count(u), count(fk) FROM auto_uuid WHERE body @@@ 'body';
SELECT count(*), count(u), count(fk) FROM auto_uuid WHERE body @@@ 'body';
SET paradedb.enable_aggregate_custom_scan = off;
SELECT count(*), count(u), count(fk) FROM auto_uuid;
SET paradedb.enable_aggregate_custom_scan = on;

-- A plain segment gives one partial group per row, and the final aggregate merges them by value.
SET paradedb.defer_string_decode = on;
SET paradedb.defer_column_fetch = on;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT u, count(*) FROM auto_big WHERE body @@@ 'body' GROUP BY u ORDER BY count(*) DESC, u LIMIT 5;
SELECT u, count(*) FROM auto_big WHERE body @@@ 'body' GROUP BY u ORDER BY count(*) DESC, u LIMIT 5;
WITH i AS MATERIALIZED (
    SELECT u, count(*) AS c FROM auto_big WHERE body @@@ 'body' GROUP BY u
), h AS MATERIALIZED (
    SELECT u, count(*) AS c FROM auto_big GROUP BY u OFFSET 0
)
SELECT (SELECT count(*) FROM i) AS groups,
       (SELECT count(*) FROM (TABLE i EXCEPT ALL TABLE h) d) AS only_in_index,
       (SELECT count(*) FROM (TABLE h EXCEPT ALL TABLE i) d) AS only_in_heap;
RESET paradedb.defer_string_decode;
RESET paradedb.defer_column_fetch;
-- Every segment of `p` is plain, so the aggregate has one phase and the scan reads the values.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT p, count(*) FROM auto_big WHERE body @@@ 'body' GROUP BY p ORDER BY p LIMIT 3;
SELECT p, count(*) FROM auto_big WHERE body @@@ 'body' GROUP BY p ORDER BY p LIMIT 3;
SELECT p, count(*) FROM auto_big GROUP BY p ORDER BY p LIMIT 3;

-- Top K orders the values of a plain segment with the terms of a dictionary segment.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM auto_uuid WHERE body @@@ 'body' ORDER BY u, id LIMIT 5;
SELECT id, u FROM auto_uuid WHERE body @@@ 'body' ORDER BY u, id LIMIT 5;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM auto_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;
SELECT id, u FROM auto_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;
-- The column is also a tiebreaker after another key.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, k, fk FROM auto_uuid WHERE body @@@ 'body' ORDER BY k DESC, fk, id LIMIT 5;
SELECT id, k, fk FROM auto_uuid WHERE body @@@ 'body' ORDER BY k DESC, fk, id LIMIT 5;
SET paradedb.enable_custom_scan = off;
SELECT id, u FROM auto_uuid ORDER BY u, id LIMIT 5;
SELECT id, u FROM auto_uuid ORDER BY u DESC NULLS LAST, id LIMIT 5;
SELECT id, k, fk FROM auto_uuid ORDER BY k DESC, fk, id LIMIT 5;
SET paradedb.enable_custom_scan = on;

-- The join key and the projected column are read after the join, from both kinds of segment.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.k, count(*), count(a.u)
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true
GROUP BY a.k ORDER BY a.k LIMIT 5;
SELECT a.k, count(*), count(a.u)
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true
GROUP BY a.k ORDER BY a.k LIMIT 5;

-- The join filter finds the 19 keys of `b` with a scan of the plain column `p`.
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF)
SELECT a.id FROM auto_big a JOIN auto_big b ON a.p = b.p
WHERE a.body @@@ 'body' AND b.id @@@ '<= 20' ORDER BY a.id LIMIT 5;
SELECT a.id FROM auto_big a JOIN auto_big b ON a.p = b.p
WHERE a.body @@@ 'body' AND b.id @@@ '<= 20' ORDER BY a.id LIMIT 5;

-- The Top K above the join compares the rows of the plain segment by value.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.u, d.label
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true
ORDER BY a.u, a.id LIMIT 5;
SELECT a.id, a.u, d.label
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true
ORDER BY a.u, a.id LIMIT 5;
-- A single-row insert gives `g` a plain segment. The Top K still compares the term ordinals of
-- the other segments.
INSERT INTO auto_big (u, p, g, fk, k, body)
VALUES (md5('w')::uuid, md5('w')::uuid, md5('w')::uuid, md5('d10')::uuid, 6, 'body');
SELECT count(*) AS segments FROM pdb.index_info('auto_big_idx');
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.g, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.g DESC, a.id LIMIT 5;
SELECT a.id, a.g, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.g DESC, a.id LIMIT 5;
-- `p` is plain in every segment, and more rows join than the Top K keeps before it sorts its
-- plain rows.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.p, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.p, a.id LIMIT 5;
SELECT a.id, a.p, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.p, a.id LIMIT 5;
-- The deferred column is the second sort key, after a key that is not deferred.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.k, a.u, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.k DESC, a.u, a.id LIMIT 5;
SELECT a.id, a.k, a.u, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.k DESC, a.u, a.id LIMIT 5;
-- A partial Top K aggregate compares term ordinals. `u` has a plain segment, so the aggregate
-- has one phase and reads the values of `u`.
SET paradedb.joinscan_force_topk_as_agg = on;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.u, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.u, a.id LIMIT 5;
SELECT a.id, a.u, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.u, a.id LIMIT 5;
-- Every segment of `auto_uuid.g` has a dictionary, so the aggregate has two phases.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.g, d.label
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true
ORDER BY a.g, a.id LIMIT 5;
SELECT a.id, a.g, d.label
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true
ORDER BY a.g, a.id LIMIT 5;
RESET paradedb.joinscan_force_topk_as_agg;
SET paradedb.enable_custom_scan = off;
SET paradedb.enable_join_custom_scan = off;
SET paradedb.enable_aggregate_custom_scan = off;
SELECT a.k, count(*), count(a.u)
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true
GROUP BY a.k ORDER BY a.k LIMIT 5;
SELECT a.id FROM auto_big a JOIN auto_big b ON a.p = b.p
WHERE b.id <= 20 ORDER BY a.id LIMIT 5;
SELECT a.id, a.u, d.label
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true
ORDER BY a.u, a.id LIMIT 5;
SELECT a.id, a.g, d.label
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true
ORDER BY a.g, a.id LIMIT 5;
SELECT a.id, a.g, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true ORDER BY a.g DESC, a.id LIMIT 5;
SELECT a.id, a.p, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true ORDER BY a.p, a.id LIMIT 5;
SELECT a.id, a.k, a.u, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true ORDER BY a.k DESC, a.u, a.id LIMIT 5;
SELECT a.id, a.u, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true ORDER BY a.u, a.id LIMIT 5;
SET paradedb.enable_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;

-- A merge picks the codec again. Each insert has one row per `u`, and the merged rows have many.
-- The index is sorted by `k`, so a merge also interleaves the rows of its segments.
CREATE TABLE auto_merge (id serial PRIMARY KEY, u uuid, k int, body text);
CREATE INDEX auto_merge_idx ON auto_merge USING paradedb (id, u, k, body)
    WITH (sort_by = 'k ASC NULLS FIRST', background_layer_sizes = '0');
DO $$ BEGIN FOR j IN 1..40 LOOP
    INSERT INTO auto_merge (u, k, body)
    SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('m' || i)::uuid END, (i * j) % 100, 'body'
    FROM generate_series(1, 200) i;
    IF j % 10 = 0 THEN
        DELETE FROM auto_merge WHERE k = j - 3;
    END IF;
END LOOP; END $$;
SELECT count(*) < 40 AS merged FROM pdb.index_info('auto_merge_idx');
VACUUM auto_merge;
SELECT count(*) AS rows, count(*) FILTER (WHERE i.u IS DISTINCT FROM h.u) AS mismatches
FROM (SELECT id, u FROM auto_merge WHERE body @@@ 'body' OFFSET 0) i
JOIN auto_merge h USING (id);
-- The merged segments have dictionaries, so a partial aggregate on `u` reduces the rows.
SET paradedb.enable_aggregate_custom_scan = on;
SET paradedb.defer_string_decode = on;
SET paradedb.defer_column_fetch = on;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT u, count(*) FROM auto_merge WHERE body @@@ 'body' GROUP BY u ORDER BY count(*) DESC, u LIMIT 3;
SELECT u, count(*) FROM auto_merge WHERE body @@@ 'body' GROUP BY u ORDER BY count(*) DESC, u LIMIT 3;
RESET paradedb.defer_string_decode;
RESET paradedb.defer_column_fetch;
SET paradedb.enable_aggregate_custom_scan = off;
SET paradedb.enable_custom_scan = off;
SELECT u, count(*) FROM auto_merge GROUP BY u ORDER BY count(*) DESC, u LIMIT 3;
SET paradedb.enable_custom_scan = on;

-- The values of a `uuid[]` column count as one column. The first segment has 5 distinct values
-- and a dictionary. Two values of each row of the second one are unique, so it is plain.
CREATE TABLE auto_arr (id serial PRIMARY KEY, tags uuid[], body text)
    WITH (autovacuum_enabled = false);
CREATE INDEX auto_arr_idx ON auto_arr USING paradedb (id, tags, body);
SET paradedb.global_mutable_segment_rows = 0;
INSERT INTO auto_arr (tags, body)
SELECT CASE WHEN i % 11 = 0 THEN NULL WHEN i % 17 = 0 THEN '{}'::uuid[]
            ELSE ARRAY[md5('t' || i % 5)::uuid, md5('t' || (i + 1) % 5)::uuid] END, 'body'
FROM generate_series(1, 400) i;
INSERT INTO auto_arr (tags, body)
SELECT CASE WHEN i % 11 = 0 THEN NULL WHEN i % 17 = 0 THEN '{}'::uuid[]
            ELSE ARRAY[md5('x' || i)::uuid, md5('y' || i)::uuid, md5('t' || i % 5)::uuid] END, 'body'
FROM generate_series(1, 400) i;
RESET paradedb.global_mutable_segment_rows;
SELECT count(*) AS segments FROM pdb.index_info('auto_arr_idx');
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT p.id, t FROM auto_arr p CROSS JOIN LATERAL unnest(p.tags) AS t
WHERE p.body @@@ 'body' ORDER BY p.id, t LIMIT 100000;
WITH i AS MATERIALIZED (
    SELECT p.id, t FROM auto_arr p CROSS JOIN LATERAL unnest(p.tags) AS t
    WHERE p.body @@@ 'body' ORDER BY p.id, t LIMIT 100000
), h AS MATERIALIZED (
    SELECT id, unnest(tags) AS t FROM auto_arr
)
SELECT (SELECT count(*) FROM i) AS rows,
       (SELECT count(*) FROM (TABLE i EXCEPT ALL TABLE h) d) AS only_in_index,
       (SELECT count(*) FROM (TABLE h EXCEPT ALL TABLE i) d) AS only_in_heap;

-- With a boundary of 1 row per distinct value, `p` keeps a dictionary, which is larger than
-- its plain values.
CREATE TABLE auto_plain (id serial PRIMARY KEY, p uuid);
INSERT INTO auto_plain (p) SELECT md5('p' || i)::uuid FROM generate_series(1, 400) i;
CREATE TABLE auto_dictionary (LIKE auto_plain INCLUDING ALL);
INSERT INTO auto_dictionary SELECT * FROM auto_plain;
CREATE INDEX auto_plain_idx ON auto_plain USING paradedb (id, p);
SET paradedb.uuid_auto_codec_min_rows_per_value = 1;
CREATE INDEX auto_dictionary_idx ON auto_dictionary USING paradedb (id, p);
RESET paradedb.uuid_auto_codec_min_rows_per_value;
SELECT d.columnar_bytes > p.columnar_bytes AS dictionary_is_larger
FROM pdb.index_info('auto_dictionary_idx') d, pdb.index_info('auto_plain_idx') p;

-- A merge converts plain segments to a dictionary only if their values fit in
-- `maintenance_work_mem`. Each second insert merges two plain segments that have the same values.
SET paradedb.uuid_auto_codec_min_rows_per_value = 2;
CREATE TABLE auto_low_mem (id serial PRIMARY KEY, u uuid) WITH (autovacuum_enabled = false);
CREATE TABLE auto_high_mem (id serial PRIMARY KEY, u uuid) WITH (autovacuum_enabled = false);
CREATE INDEX auto_low_mem_idx ON auto_low_mem USING paradedb (id, u)
    WITH (target_segment_count = 1, mutable_segment_rows = 0, layer_sizes = '2MB',
          background_layer_sizes = '0');
CREATE INDEX auto_high_mem_idx ON auto_high_mem USING paradedb (id, u)
    WITH (target_segment_count = 1, mutable_segment_rows = 0, layer_sizes = '2MB',
          background_layer_sizes = '0');
RESET paradedb.uuid_auto_codec_min_rows_per_value;
-- The default `work_mem` cuts an insert of this size into two segments.
SET work_mem = '64MB';
SET maintenance_work_mem = '1MB';
INSERT INTO auto_low_mem (u) SELECT md5('w' || i)::uuid FROM generate_series(1, 40000) i;
INSERT INTO auto_low_mem (u) SELECT md5('w' || i)::uuid FROM generate_series(1, 40000) i;
SET maintenance_work_mem = '64MB';
INSERT INTO auto_high_mem (u) SELECT md5('w' || i)::uuid FROM generate_series(1, 40000) i;
INSERT INTO auto_high_mem (u) SELECT md5('w' || i)::uuid FROM generate_series(1, 40000) i;
RESET work_mem;
RESET maintenance_work_mem;
SELECT l.num_docs AS low_mem_rows, h.num_docs AS high_mem_rows,
       l.columnar_bytes > h.columnar_bytes AS low_mem_is_plain
FROM pdb.index_info('auto_low_mem_idx') l, pdb.index_info('auto_high_mem_idx') h;

DROP TABLE auto_uuid, auto_dim, auto_big, auto_merge, auto_arr, auto_plain, auto_dictionary,
    auto_low_mem, auto_high_mem CASCADE;
