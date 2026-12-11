-- A `uuid` column is stored in the columnar index without a term dictionary,
-- unless it is a `sort_by` or `partition_by` field. Each query below reads it
-- through a path that would otherwise use term ordinals.

SET max_parallel_workers_per_gather = 0;
SET enable_indexscan TO OFF;

CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_join_custom_scan = on;
SET paradedb.enable_aggregate_custom_scan = on;

DROP TABLE IF EXISTS plain_uuid CASCADE;
DROP TABLE IF EXISTS plain_uuid_parent CASCADE;
DROP TABLE IF EXISTS sorted_uuid CASCADE;

CREATE TABLE plain_uuid (
    id   serial PRIMARY KEY,
    u    uuid,
    tags uuid[],
    body text
);
INSERT INTO plain_uuid (u, tags, body)
SELECT CASE WHEN i % 13 = 0 THEN NULL ELSE md5('u' || (i % 40))::uuid END,
       CASE WHEN i % 11 = 0 THEN NULL
            ELSE ARRAY[md5('t' || (i % 3))::uuid, md5('t' || (i % 7))::uuid] END,
       'body ' || (i % 5)
FROM generate_series(1, 500) i;
CREATE INDEX plain_uuid_idx ON plain_uuid USING paradedb (id, u, tags, body);

CREATE TABLE plain_uuid_parent (u uuid PRIMARY KEY, name text);
INSERT INTO plain_uuid_parent SELECT md5('u' || i)::uuid, 'name ' || i FROM generate_series(0, 39) i;
CREATE INDEX plain_uuid_parent_idx ON plain_uuid_parent USING paradedb (u, name);

-- Columnar output of a scalar and a list column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u, tags FROM plain_uuid WHERE body @@@ 'body' AND id <= 13 ORDER BY id;
SELECT id, u, tags FROM plain_uuid WHERE body @@@ 'body' AND id <= 13 ORDER BY id;

-- Equality, IN, ANY and ranges are answered by the postings.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) FROM plain_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;
SELECT count(*) FROM plain_uuid WHERE body @@@ 'body' AND u = md5('u7')::uuid;
SELECT count(*) FROM plain_uuid
WHERE body @@@ 'body' AND u IN (md5('u7')::uuid, md5('u8')::uuid, md5('u99')::uuid);
SELECT count(*) FROM plain_uuid
WHERE body @@@ 'body' AND u = ANY(ARRAY[md5('u7')::uuid, md5('u8')::uuid]);
SELECT count(*) FROM plain_uuid WHERE u @@@ pdb.term_set(ARRAY[md5('u7')::uuid, md5('u8')::uuid]);
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(*) FROM plain_uuid
WHERE body @@@ 'body' AND u >= '80000000-0000-0000-0000-000000000000';
SELECT count(*) FROM plain_uuid
WHERE body @@@ 'body' AND u >= '80000000-0000-0000-0000-000000000000';
SELECT count(*) FROM plain_uuid
WHERE body @@@ 'body'
  AND u BETWEEN '40000000-0000-0000-0000-000000000000' AND 'c0000000-0000-0000-0000-000000000000';
SELECT count(*) FROM plain_uuid WHERE body @@@ 'body' AND u IS NULL;
SELECT count(*) FROM plain_uuid WHERE body @@@ 'body' AND u <> md5('u7')::uuid;

-- Top K by the column sorts in Postgres, since there are no term ordinals to sort by.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM plain_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;
SELECT id, u FROM plain_uuid WHERE body @@@ 'body' ORDER BY u DESC NULLS LAST, id LIMIT 5;

-- Aggregates that read the column run on the DataFusion backend, since Tantivy
-- aggregations read term ordinals.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT u, count(*) FROM plain_uuid WHERE body @@@ 'body' GROUP BY u ORDER BY u LIMIT 3;
SELECT u, count(*) FROM plain_uuid WHERE body @@@ 'body' GROUP BY u ORDER BY u LIMIT 3;
SELECT u, count(*) FROM plain_uuid WHERE body @@@ 'body'
GROUP BY u ORDER BY count(*) DESC, u LIMIT 3;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT count(u), count(DISTINCT u), count(*) FROM plain_uuid WHERE body @@@ 'body';
SELECT count(u), count(DISTINCT u), count(*) FROM plain_uuid WHERE body @@@ 'body';
SELECT pdb.agg('{"terms": {"field": "u", "size": 2, "order": {"_key": "asc"}}}'),
       pdb.agg('{"cardinality": {"field": "u"}}')
FROM plain_uuid WHERE body @@@ 'body';

-- A window aggregate runs in Tantivy, which cannot read the column.
SELECT id, pdb.agg('{"value_count": {"field": "u"}}') OVER ()
FROM plain_uuid WHERE body @@@ 'body' ORDER BY id LIMIT 1;

-- Join keys, with a join filter on the column.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT c.id, p.name
FROM plain_uuid c JOIN plain_uuid_parent p ON c.u = p.u
WHERE c.body @@@ 'body' AND p.name @@@ 'name' AND p.u IN (md5('u3')::uuid, md5('u4')::uuid)
ORDER BY c.id LIMIT 6;
SELECT c.id, p.name
FROM plain_uuid c JOIN plain_uuid_parent p ON c.u = p.u
WHERE c.body @@@ 'body' AND p.name @@@ 'name' AND p.u IN (md5('u3')::uuid, md5('u4')::uuid)
ORDER BY c.id LIMIT 6;

-- A `sort_by` field keeps its term dictionary, so Top K by it stays in the index.
CREATE TABLE sorted_uuid (id serial PRIMARY KEY, u uuid, body text);
INSERT INTO sorted_uuid (u, body)
SELECT md5('s' || i)::uuid, 'body' FROM generate_series(1, 100) i;
CREATE INDEX sorted_uuid_idx ON sorted_uuid USING paradedb (id, u, body)
    WITH (sort_by = 'u ASC NULLS FIRST');
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id, u FROM sorted_uuid WHERE body @@@ 'body' ORDER BY u LIMIT 3;
SELECT id, u FROM sorted_uuid WHERE body @@@ 'body' ORDER BY u LIMIT 3;

DROP TABLE plain_uuid, plain_uuid_parent, sorted_uuid CASCADE;
