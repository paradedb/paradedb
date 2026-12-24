-- Each segment picks the codec of a `uuid` column from its rows per distinct value.
-- A query then reads dictionary segments and plain segments of one column.

SET max_parallel_workers_per_gather = 0;
SET enable_indexscan TO OFF;

CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_join_custom_scan = on;

DROP TABLE IF EXISTS auto_uuid CASCADE;
DROP TABLE IF EXISTS auto_dim CASCADE;
DROP TABLE IF EXISTS auto_big CASCADE;
DROP TABLE IF EXISTS auto_merge CASCADE;
DROP TABLE IF EXISTS auto_arr CASCADE;

SHOW paradedb.uuid_column_codec;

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

-- The index returns the heap values of the three columns.
SET paradedb.enable_aggregate_custom_scan = off;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) AS rows,
       count(*) FILTER (WHERE i.u IS DISTINCT FROM h.u OR i.fk IS DISTINCT FROM h.fk
                           OR i.g IS DISTINCT FROM h.g) AS mismatches
FROM (SELECT id, u, fk, g FROM auto_uuid WHERE body @@@ 'body' OFFSET 0) i
JOIN auto_uuid h USING (id);
SELECT count(*) AS rows,
       count(*) FILTER (WHERE i.u IS DISTINCT FROM h.u OR i.fk IS DISTINCT FROM h.fk
                           OR i.g IS DISTINCT FROM h.g) AS mismatches
FROM (SELECT id, u, fk, g FROM auto_uuid WHERE body @@@ 'body' OFFSET 0) i
JOIN auto_uuid h USING (id);
SET paradedb.enable_aggregate_custom_scan = on;

-- A filter finds its rows in both kinds of segment.
SELECT count(*) FROM auto_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;
SELECT count(*) FROM auto_uuid WHERE body @@@ 'body' AND u = md5('v7')::uuid;
SELECT count(*) FROM auto_uuid
WHERE body @@@ 'body' AND u IN (md5('u7')::uuid, md5('v7')::uuid, md5('none')::uuid);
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
SELECT pdb.agg('{"terms": {"field": "u", "size": 3, "order": {"_key": "asc"}}}')
FROM auto_uuid WHERE body @@@ 'body';

-- Top K orders the values of a plain segment with the terms of a dictionary segment.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM auto_uuid WHERE body @@@ 'body' ORDER BY u, id LIMIT 5;
SELECT id, u FROM auto_uuid WHERE body @@@ 'body' ORDER BY u, id LIMIT 5;
SELECT id, u FROM auto_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;
-- The column is also a tiebreaker after another key.
SELECT id, k, fk FROM auto_uuid WHERE body @@@ 'body' ORDER BY k DESC, fk, id LIMIT 5;
-- A keyset page starts after a value of the plain segment.
SELECT id, u FROM auto_uuid WHERE body @@@ 'body' AND u > md5('v7')::uuid ORDER BY u, id LIMIT 3;
-- A window aggregate needs Top K on the column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u, pdb.agg('{"value_count": {"field": "id"}}') OVER ()
FROM auto_uuid WHERE body @@@ 'body' ORDER BY u, id LIMIT 3;
SELECT id, u, pdb.agg('{"value_count": {"field": "id"}}') OVER ()
FROM auto_uuid WHERE body @@@ 'body' ORDER BY u, id LIMIT 3;
SET paradedb.enable_custom_scan = off;
SELECT id, u FROM auto_uuid ORDER BY u, id LIMIT 5;
SELECT id, u FROM auto_uuid ORDER BY u DESC NULLS LAST, id LIMIT 5;
SELECT id, k, fk FROM auto_uuid ORDER BY k DESC, fk, id LIMIT 5;
SELECT id, u FROM auto_uuid WHERE u > md5('v7')::uuid ORDER BY u, id LIMIT 3;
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
-- Every segment of `g` has a dictionary, so the sort compares term ordinals.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.g, d.label
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true
ORDER BY a.g, a.id LIMIT 5;
SELECT a.id, a.g, d.label
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true
ORDER BY a.g, a.id LIMIT 5;
-- A single-row insert gives `g` a plain segment. The Top K still compares the term ordinals of
-- the other segments.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.g, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.g DESC, a.id LIMIT 5;
SELECT a.id, a.g, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.g DESC, a.id LIMIT 5;
INSERT INTO auto_big (u, p, g, fk, k, body)
VALUES (md5('w')::uuid, md5('w')::uuid, md5('w')::uuid, md5('d10')::uuid, 6, 'body');
SELECT count(*) AS segments FROM pdb.index_info('auto_big_idx');
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.g, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.g DESC, a.id LIMIT 5;
SELECT a.id, a.g, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.g DESC, a.id LIMIT 5;
-- More rows of `p` than the Top K holds before a sort are plain, in every segment.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.p, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.p, a.id LIMIT 5;
SELECT a.id, a.p, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.p, a.id LIMIT 5;
SELECT a.id, a.p, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.p DESC NULLS LAST, a.id LIMIT 5;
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
-- A window aggregate above the join uses the Top K aggregate too.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT a.id, a.u, d.label, pdb.agg('{"value_count": {"field": "a.id"}}') OVER ()
FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.u, a.id LIMIT 5;
SELECT a.id, a.u, d.label, pdb.agg('{"value_count": {"field": "a.id"}}') OVER ()
FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE a.body @@@ 'body' AND d.keep = true ORDER BY a.u, a.id LIMIT 5;
SET paradedb.enable_custom_scan = off;
SET paradedb.enable_join_custom_scan = off;
SET paradedb.enable_aggregate_custom_scan = off;
SELECT a.k, count(*), count(a.u)
FROM auto_uuid a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true
GROUP BY a.k ORDER BY a.k LIMIT 5;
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
SELECT a.id, a.p, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true ORDER BY a.p DESC NULLS LAST, a.id LIMIT 5;
SELECT a.id, a.k, a.u, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true ORDER BY a.k DESC, a.u, a.id LIMIT 5;
SELECT a.id, a.u, d.label FROM auto_big a JOIN auto_dim d ON a.fk = d.id
WHERE d.keep = true ORDER BY a.u, a.id LIMIT 5;
SET paradedb.enable_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;

-- A merge picks the codec again. Each insert has one row per `u`, and the merged rows have many.
CREATE TABLE auto_merge (id serial PRIMARY KEY, u uuid, k int, body text);
CREATE INDEX auto_merge_idx ON auto_merge USING paradedb (id, u, k, body)
    WITH (background_layer_sizes = '0');
DO $$ BEGIN FOR j IN 1..40 LOOP
    INSERT INTO auto_merge (u, k, body)
    SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('m' || i)::uuid END, j, 'body'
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
SELECT id, u FROM auto_merge WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 3;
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
SELECT id, u FROM auto_merge ORDER BY u DESC NULLS LAST, id LIMIT 3;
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

DROP TABLE auto_uuid, auto_dim, auto_big, auto_merge, auto_arr CASCADE;
