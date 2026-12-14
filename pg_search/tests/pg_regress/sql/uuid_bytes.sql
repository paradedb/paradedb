-- A `uuid` column is indexed as its 16 bytes. Each query below reads such a column.

SET max_parallel_workers_per_gather = 0;
SET enable_indexscan TO OFF;

CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_join_custom_scan = on;
SET paradedb.enable_aggregate_custom_scan = on;

DROP TABLE IF EXISTS bytes_uuid CASCADE;
DROP TABLE IF EXISTS bytes_uuid_parent CASCADE;
DROP TABLE IF EXISTS bytes_side CASCADE;
DROP TABLE IF EXISTS text_side CASCADE;

CREATE TABLE bytes_uuid (
    id   serial PRIMARY KEY,
    u    uuid,
    tags uuid[],
    body text,
    n    int
);
INSERT INTO bytes_uuid (u, tags, body, n)
SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('u' || (i % 40))::uuid END,
       CASE WHEN i % 11 = 0 THEN NULL
            ELSE ARRAY[md5('t' || (i % 3))::uuid, md5('t' || (i % 7))::uuid] END,
       'body ' || (i % 5), i % 4
FROM generate_series(1, 500) i;
CREATE INDEX bytes_uuid_idx ON bytes_uuid USING paradedb (id, u, tags, body, n);

CREATE TABLE bytes_uuid_parent (u uuid PRIMARY KEY, name text);
INSERT INTO bytes_uuid_parent SELECT md5('u' || i)::uuid, 'name ' || i FROM generate_series(0, 39) i;
CREATE INDEX bytes_uuid_parent_idx ON bytes_uuid_parent USING paradedb (u, name);

-- Columnar output of a scalar and a list column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u, tags FROM bytes_uuid WHERE body @@@ 'body' AND id <= 13 ORDER BY id;
SELECT id, u, tags FROM bytes_uuid WHERE body @@@ 'body' AND id <= 13 ORDER BY id;

-- Equality, IN, ANY, ranges, IS NULL and <>.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;
SELECT count(*) FROM bytes_uuid
WHERE body @@@ 'body' AND u IN (md5('u7')::uuid, md5('u8')::uuid, md5('u99')::uuid);
SELECT count(*) FROM bytes_uuid
WHERE body @@@ 'body' AND u = ANY(ARRAY[md5('u7')::uuid, md5('u8')::uuid]);
SELECT count(*) FROM bytes_uuid WHERE u @@@ pdb.term_set(ARRAY[md5('u7')::uuid, md5('u8')::uuid]);
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND md5('t1')::uuid = ANY(tags);
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) FROM bytes_uuid
WHERE body @@@ 'body' AND u >= '80000000-0000-0000-0000-000000000000';
SELECT count(*) FROM bytes_uuid
WHERE body @@@ 'body' AND u >= '80000000-0000-0000-0000-000000000000';
SELECT count(*) FROM bytes_uuid
WHERE body @@@ 'body'
  AND u BETWEEN '40000000-0000-0000-0000-000000000000' AND 'c0000000-0000-0000-0000-000000000000';
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u IS NULL;
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u <> md5('u7')::uuid;

-- A `uuid` in a query string matches the column. A phrase that is not a `uuid` matches nothing.
SELECT count(*) FROM bytes_uuid WHERE u @@@ md5('u7')::uuid::text;
SELECT count(*) FROM bytes_uuid WHERE tags @@@ md5('t1')::uuid::text;
SELECT count(*) FROM bytes_uuid
WHERE id @@@ pdb.parse('u:' || md5('u7')::uuid::text || ' AND body:body');
SELECT count(*) FROM bytes_uuid
WHERE id @@@ pdb.parse('u:IN [' || md5('u7')::uuid::text || ' ' || md5('u8')::uuid::text || ']');
SELECT count(*) FROM bytes_uuid
WHERE id @@@ pdb.parse('u:[40000000-0000-0000-0000-000000000000 TO c0000000-0000-0000-0000-000000000000]');
SELECT count(*) FROM bytes_uuid WHERE id @@@ pdb.parse(md5('u7')::uuid::text);
SELECT count(*) FROM bytes_uuid WHERE id @@@ pdb.parse('u:shoes');
SELECT count(*) FROM bytes_uuid WHERE u @@@ pdb.term('shoes');
SELECT count(*) FROM bytes_uuid WHERE u @@@ pdb.term_set(ARRAY['shoes', md5('u7')::uuid::text]);
SELECT count(*) FROM bytes_uuid WHERE id @@@ pdb.parse('u:[a TO b]');

-- The field has no text, so a query that matches text returns an error.
SELECT count(*) FROM bytes_uuid WHERE u @@@ pdb.regex('1.*');
SELECT count(*) FROM bytes_uuid WHERE u @@@ pdb.match(md5('u7')::uuid::text);
SELECT count(*) FROM bytes_uuid WHERE id @@@ pdb.more_like_this(1, ARRAY['u']);

-- Top K by the column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;

-- Aggregates that read the column run on the DataFusion backend, since Tantivy
-- aggregations do not read a bytes column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT u, count(*) FROM bytes_uuid WHERE body @@@ 'body' GROUP BY u ORDER BY u LIMIT 3;
SELECT u, count(*) FROM bytes_uuid WHERE body @@@ 'body' GROUP BY u ORDER BY u LIMIT 3;
SELECT u, count(*) FROM bytes_uuid WHERE body @@@ 'body'
GROUP BY u ORDER BY count(*) DESC, u LIMIT 3;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(u), count(DISTINCT u), count(*) FROM bytes_uuid WHERE body @@@ 'body';
SELECT count(u), count(DISTINCT u), count(*) FROM bytes_uuid WHERE body @@@ 'body';
SELECT pdb.agg('{"terms": {"field": "u", "size": 2, "order": {"_key": "asc"}}}'),
       pdb.agg('{"cardinality": {"field": "u"}}')
FROM bytes_uuid WHERE body @@@ 'body';

-- `top_hits` runs in Tantivy and returns the text of each `uuid`.
SELECT pdb.agg('{"terms": {"field": "n", "size": 2, "order": {"_key": "asc"}}, "aggs": {"first": {"top_hits": {"size": 1, "sort": [{"id": "asc"}], "docvalue_fields": ["u", "tags"]}}}}')
FROM bytes_uuid WHERE body @@@ 'body';

-- PostgreSQL runs a window aggregate over the column. A window `pdb.agg` has no
-- other backend than Tantivy, so it returns an error.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, count(u) OVER () FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 2;
SELECT id, count(u) OVER () FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 2;
SELECT id, pdb.agg('{"value_count": {"field": "u"}}') OVER ()
FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 1;

-- Join keys, with a join filter on the column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT c.id, p.name
FROM bytes_uuid c JOIN bytes_uuid_parent p ON c.u = p.u
WHERE c.body @@@ 'body' AND p.name @@@ 'name' AND p.u IN (md5('u3')::uuid, md5('u4')::uuid)
ORDER BY c.id LIMIT 6;
SELECT c.id, p.name
FROM bytes_uuid c JOIN bytes_uuid_parent p ON c.u = p.u
WHERE c.body @@@ 'body' AND p.name @@@ 'name' AND p.u IN (md5('u3')::uuid, md5('u4')::uuid)
ORDER BY c.id LIMIT 6;

-- A `sort_by` field.
DROP INDEX bytes_uuid_idx;
CREATE INDEX bytes_uuid_idx ON bytes_uuid USING paradedb (id, u, tags, body, n)
    WITH (sort_by = 'u ASC NULLS FIRST');
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u NULLS FIRST, id LIMIT 3;
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u NULLS FIRST, id LIMIT 3;
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;

-- An aliased `::pdb.literal` field indexes the text as well, which text queries and a
-- window `pdb.agg` read.
DROP INDEX bytes_uuid_idx;
CREATE INDEX bytes_uuid_idx ON bytes_uuid
    USING paradedb (id, u, (u::pdb.literal('alias=u_text')), tags, body, n);
SELECT count(*) FROM bytes_uuid WHERE u::pdb.alias('u_text') @@@ pdb.regex('1.*');
SELECT id, pdb.agg('{"value_count": {"field": "u_text"}}') OVER ()
FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 1;
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;

-- The split points of a bytes field are not terms of a text field, so a join between the
-- two is not co-partitioned.
CREATE TABLE bytes_side (id serial PRIMARY KEY, u uuid, body text);
CREATE TABLE text_side (id serial PRIMARY KEY, u uuid, body text);
INSERT INTO bytes_side (u, body)
SELECT md5('u' || (i % 50))::uuid, 'body ' || i FROM generate_series(1, 2000) i;
INSERT INTO text_side (u, body)
SELECT md5('u' || (i % 50))::uuid, 'body ' || i FROM generate_series(1, 3000) i;
SET max_parallel_maintenance_workers TO 0;
CREATE INDEX bytes_side_idx ON bytes_side USING paradedb (id, u, body)
    WITH (partition_by = 'u', target_segment_count = 4);
CREATE INDEX text_side_idx ON text_side USING paradedb (id, (u::pdb.literal), body)
    WITH (partition_by = 'u', target_segment_count = 4);
SET paradedb.enable_range_partitioned_join TO on;
SET paradedb.mpp_min_rows TO 0;
SET max_parallel_workers TO 8;
SET max_parallel_workers_per_gather TO 3;
SET min_parallel_table_scan_size TO 0;
SET parallel_setup_cost TO 0;
SET parallel_tuple_cost TO 0;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) FROM bytes_side a JOIN text_side b ON a.u = b.u
WHERE a.body @@@ 'body' AND b.body @@@ 'body';
SELECT count(*) FROM bytes_side a JOIN text_side b ON a.u = b.u
WHERE a.body @@@ 'body' AND b.body @@@ 'body';

DROP TABLE bytes_uuid, bytes_uuid_parent, bytes_side, text_side CASCADE;
