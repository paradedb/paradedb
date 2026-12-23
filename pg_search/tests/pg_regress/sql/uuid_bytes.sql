SET max_parallel_workers_per_gather = 0;
SET enable_indexscan TO OFF;

CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_join_custom_scan = on;
SET paradedb.enable_aggregate_custom_scan = on;

DROP TABLE IF EXISTS bytes_uuid CASCADE;
DROP TABLE IF EXISTS bytes_side CASCADE;
DROP TABLE IF EXISTS text_side CASCADE;

CREATE TABLE bytes_uuid (
    id   serial PRIMARY KEY,
    u    uuid,
    tags uuid[],
    body text
);
INSERT INTO bytes_uuid (u, tags, body)
SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('u' || (i % 40))::uuid END,
       CASE WHEN i % 11 = 0 THEN NULL
            ELSE ARRAY[md5('t' || (i % 3))::uuid, md5('t' || (i % 7))::uuid] END,
       'body ' || (i % 5)
FROM generate_series(1, 500) i;
CREATE INDEX bytes_uuid_idx ON bytes_uuid USING paradedb (id, u, tags, body);

SELECT pdb.index_fields('bytes_uuid_idx') -> 'u';

EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u, tags FROM bytes_uuid WHERE body @@@ 'body' AND id IN (1, 11, 13) ORDER BY id;
SELECT id, u, tags FROM bytes_uuid WHERE body @@@ 'body' AND id IN (1, 11, 13) ORDER BY id;

EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;
SELECT count(*) FROM bytes_uuid
WHERE body @@@ 'body' AND u IN (md5('u7')::uuid, md5('u8')::uuid, md5('u99')::uuid);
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

-- The parser must convert only the UUID literals in a mixed query.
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

SELECT count(*) FROM bytes_uuid WHERE u @@@ pdb.regex('1.*');
SELECT count(*) FROM bytes_uuid WHERE tags @@@ pdb.match(md5('t1')::uuid::text);
SELECT count(*) FROM bytes_uuid WHERE id @@@ pdb.more_like_this(1, ARRAY['u']);

EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;

-- Tantivy cannot group byte values, even with a small `LIMIT`.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT u, count(*) FROM bytes_uuid WHERE body @@@ 'body' GROUP BY u ORDER BY u LIMIT 3;
SELECT u, count(*) FROM bytes_uuid WHERE body @@@ 'body' GROUP BY u ORDER BY u LIMIT 3;
-- Neither backend reads a cast of the bytes, so PostgreSQL runs the aggregate.
SELECT u::text, count(*) FROM bytes_uuid WHERE body @@@ 'body' GROUP BY u::text ORDER BY 1 LIMIT 2;
SELECT count(u::text) FROM bytes_uuid WHERE body @@@ 'body';
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(u), count(DISTINCT u), count(*) FROM bytes_uuid WHERE body @@@ 'body';
SELECT count(u), count(DISTINCT u), count(*) FROM bytes_uuid WHERE body @@@ 'body';
SELECT pdb.agg('{"terms": {"field": "u", "size": 2, "order": {"_key": "asc"}}}'),
       pdb.agg('{"cardinality": {"field": "u"}}')
FROM bytes_uuid WHERE body @@@ 'body';

-- The first two rows each contain the same tag twice. Each row counts once per tag.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT pdb.agg('{"terms":{"field":"tags","order":{"_key":"asc"}}}')
FROM bytes_uuid WHERE body @@@ 'body' AND id IN (1, 2, 11);
SELECT pdb.agg('{"terms":{"field":"tags","order":{"_key":"asc"}}}')
FROM bytes_uuid WHERE body @@@ 'body' AND id IN (1, 2, 11);

-- A window counts each row once per tag too.
SELECT id, pdb.agg('{"terms":{"field":"tags","order":{"_key":"asc"}}}') OVER ()
FROM bytes_uuid WHERE body @@@ 'body' AND id IN (1, 2, 11) ORDER BY id LIMIT 1;

SELECT pdb.agg('{"value_count":{"field":"u"}}') FILTER (WHERE u = md5('u7')::uuid)
FROM bytes_uuid WHERE body @@@ 'body';

SELECT pdb.agg('{
  "filter": "u:e4774cdd-a079-3f86-414e-8b9140bb6db4",
  "aggs": {"by_id": {
    "terms": {"field": "id", "size": 1, "order": {"_key": "asc"}},
    "aggs": {"first": {"top_hits": {"size": 1, "sort": [{"id": "asc"}], "docvalue_fields": ["u", "tags"]}}}
  }}
}')
FROM bytes_uuid WHERE body @@@ 'body';
SELECT pdb.agg('{"top_hits":{"size":1,"sort":[{"u":"asc"}]}}')
FROM bytes_uuid WHERE body @@@ 'body';

-- PostgreSQL can evaluate `count(u)` when Tantivy cannot read the column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, count(u) OVER () FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 2;
SELECT id, count(u) OVER () FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 2;
SELECT id, count(u::text) OVER () FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 2;
-- The Join Scan computes a window `pdb.agg` on the column. A request that it cannot compute returns the error.
SELECT id, pdb.agg('{"value_count": {"field": "u"}}') OVER ()
FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 1;
\set VERBOSITY default
SELECT id, pdb.agg('{"value_count": {"field": "tags"}}') OVER ()
FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 1;
\set VERBOSITY terse
-- No scan computes a window with a `PARTITION BY`. A text field returns the same error.
SELECT id, pdb.agg('{"value_count": {"field": "u"}}') OVER (PARTITION BY id)
FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 1;

SELECT id, pdb.agg('{"filter":"u:e4774cdd-a079-3f86-414e-8b9140bb6db4"}') OVER ()
FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 1;

SET paradedb.enable_custom_scan_without_operator = off;
EXPLAIN (COSTS OFF)
SELECT count(u) FROM bytes_uuid;
SELECT count(u) FROM bytes_uuid;
SELECT count(u::text) FROM bytes_uuid;
RESET paradedb.enable_custom_scan_without_operator;

DROP INDEX bytes_uuid_idx;
CREATE INDEX bytes_uuid_idx ON bytes_uuid USING paradedb (id, u, tags, body)
    WITH (sort_by = 'u ASC NULLS FIRST');
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u NULLS FIRST, id LIMIT 3;
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u NULLS FIRST, id LIMIT 3;

DROP INDEX bytes_uuid_idx;
CREATE INDEX bytes_uuid_idx ON bytes_uuid
    USING paradedb (id, u, (u::pdb.literal('alias=u_text')), tags, body);
SELECT count(*) FROM bytes_uuid WHERE u::pdb.alias('u_text') @@@ pdb.regex('1.*');
SELECT id, pdb.agg('{"value_count": {"field": "u_text"}}') OVER ()
FROM bytes_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 1;
-- `ORDER BY u` sorts on `u`, not on the alias of the same column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM bytes_uuid WHERE body @@@ 'body' ORDER BY u NULLS FIRST, id LIMIT 3;
SELECT count(*) FROM bytes_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;

-- Both keys have the same Arrow type, but their index split points differ.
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

-- A join counts each row once per tag too.
SELECT pdb.agg('{"terms":{"field":"a.tags","order":{"_key":"asc"}}}')
FROM bytes_uuid a JOIN bytes_side b ON a.id = b.id
WHERE a.body @@@ 'body' AND a.id IN (1, 2, 11);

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

DROP TABLE bytes_uuid, bytes_side, text_side CASCADE;
