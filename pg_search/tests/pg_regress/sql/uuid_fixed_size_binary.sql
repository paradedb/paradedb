-- A `uuid` column reads into Arrow as `FixedSizeBinary(16)`, while the index
-- stores its text. Each query below converts between the two in a different
-- place.

SET max_parallel_workers_per_gather = 0;
SET enable_indexscan TO OFF;

CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_join_custom_scan = on;
SET paradedb.enable_aggregate_custom_scan = on;

DROP TABLE IF EXISTS fsb_child CASCADE;
DROP TABLE IF EXISTS fsb_parent CASCADE;
DROP TABLE IF EXISTS fsb_literal CASCADE;

CREATE TABLE fsb_parent (
    id   uuid PRIMARY KEY,
    name text,
    tags uuid[]
);
CREATE TABLE fsb_child (
    id        serial PRIMARY KEY,
    parent_id uuid,
    body      text,
    n         int
);

INSERT INTO fsb_parent
SELECT md5('p' || i)::uuid, 'name ' || i,
       ARRAY[md5('t' || (i % 3))::uuid, md5('t' || (i % 5))::uuid]
FROM generate_series(1, 200) i;
INSERT INTO fsb_parent VALUES ('00000000-0000-0000-0000-000000000000', 'zero', NULL);
INSERT INTO fsb_parent VALUES ('ffffffff-ffff-ffff-ffff-ffffffffffff', 'max', ARRAY[NULL::uuid]);
INSERT INTO fsb_child (parent_id, body, n)
SELECT CASE WHEN i % 17 = 0 THEN NULL ELSE md5('p' || (i % 200 + 1))::uuid END,
       'body ' || (i % 7), i
FROM generate_series(1, 2000) i;

CREATE INDEX fsb_parent_idx ON fsb_parent USING paradedb (id, name, tags);
-- `::pdb.literal` keeps the term dictionary that the late-materialized reads below use.
CREATE INDEX fsb_child_idx ON fsb_child USING paradedb (id, (parent_id::pdb.literal), body, n);

-- Columnar scan output, with NULLs.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT parent_id, n FROM fsb_child WHERE body @@@ 'body' AND n IN (1, 2, 17, 34) ORDER BY n;
SELECT parent_id, n FROM fsb_child WHERE body @@@ 'body' AND n IN (1, 2, 17, 34) ORDER BY n;

-- A late-materialized `uuid` group key, decoded after a partial aggregate.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT parent_id, count(*) FROM fsb_child WHERE body @@@ 'body'
GROUP BY parent_id ORDER BY count(*) DESC, parent_id LIMIT 5;
SELECT parent_id, count(*) FROM fsb_child WHERE body @@@ 'body'
GROUP BY parent_id ORDER BY count(*) DESC, parent_id LIMIT 5;

-- `uuid` join keys, with an IN list on the build side.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT c.n, p.name
FROM fsb_child c JOIN fsb_parent p ON c.parent_id = p.id
WHERE c.body @@@ 'body' AND p.id IN (md5('p3')::uuid, md5('p4')::uuid)
ORDER BY c.n LIMIT 6;
SELECT c.n, p.name
FROM fsb_child c JOIN fsb_parent p ON c.parent_id = p.id
WHERE c.body @@@ 'body' AND p.id IN (md5('p3')::uuid, md5('p4')::uuid)
ORDER BY c.n LIMIT 6;

-- `ARRAY_AGG` returns a `uuid[]` built from the 16 bytes.
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT c.n, ARRAY_AGG(p.id)
FROM fsb_child c JOIN fsb_parent p ON c.parent_id = p.id
WHERE c.body @@@ 'body' AND p.name @@@ 'name'
GROUP BY c.n ORDER BY c.n LIMIT 3;
SELECT c.n, ARRAY_AGG(p.id)
FROM fsb_child c JOIN fsb_parent p ON c.parent_id = p.id
WHERE c.body @@@ 'body' AND p.name @@@ 'name'
GROUP BY c.n ORDER BY c.n LIMIT 3;

-- `pdb.agg` over a join reads the `uuid` key in DataFusion. The cardinality
-- sketch must hash the same text Tantivy does.
SELECT pdb.agg('{"terms": {"field": "parent_id", "size": 2, "order": {"_key": "asc"}}}'),
       pdb.agg('{"cardinality": {"field": "parent_id"}}')
FROM fsb_child c JOIN fsb_parent p ON c.parent_id = p.id
WHERE c.body @@@ 'body' AND p.name @@@ 'name';
SELECT pdb.agg('{"terms": {"field": "tags", "size": 3, "missing": "00000000-0000-0000-0000-000000000001"}}')
FROM fsb_parent p JOIN fsb_child c ON c.parent_id = p.id
WHERE c.body @@@ 'body' AND p.name @@@ 'name';
SELECT pdb.agg('{"terms": {"field": "tags", "size": 3, "missing": "none"}}')
FROM fsb_parent p JOIN fsb_child c ON c.parent_id = p.id
WHERE c.body @@@ 'body' AND p.name @@@ 'name';

-- A `missing` that is not a `uuid` groups the key as text, as Tantivy does.
SELECT pdb.agg('{"terms": {"field": "c.parent_id", "size": 2, "missing": "none"}}'),
       pdb.agg('{"cardinality": {"field": "c.parent_id", "missing": "none"}}')
FROM fsb_child c JOIN fsb_child d ON c.n = d.n
WHERE c.body @@@ 'body' AND d.body @@@ 'body';

-- A tokenizer cast of a `uuid` column also reads as 16 bytes, so it compares
-- with a native `uuid` in a join key and in a join filter.
CREATE TABLE fsb_literal (id serial PRIMARY KEY, parent_id uuid, note text);
INSERT INTO fsb_literal (parent_id, note)
SELECT md5('p' || (i % 50 + 1))::uuid, 'note' FROM generate_series(1, 300) i;
CREATE INDEX fsb_literal_idx ON fsb_literal USING paradedb (id, note, (parent_id::pdb.literal));

SELECT count(*)
FROM fsb_parent p
WHERE p.name @@@ 'name'
  AND NOT EXISTS (SELECT 1 FROM fsb_literal l WHERE l.parent_id = p.id AND l.note @@@ 'note');
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT l.id, p.name
FROM fsb_literal l JOIN fsb_parent p ON p.id = l.parent_id
WHERE l.note @@@ 'note' AND p.name @@@ 'name' AND (l.parent_id < p.id OR l.id < 3)
ORDER BY l.id LIMIT 5;
SELECT l.id, p.name
FROM fsb_literal l JOIN fsb_parent p ON p.id = l.parent_id
WHERE l.note @@@ 'note' AND p.name @@@ 'name' AND (l.parent_id < p.id OR l.id < 3)
ORDER BY l.id LIMIT 5;

DROP TABLE fsb_child, fsb_parent, fsb_literal CASCADE;
