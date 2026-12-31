-- `column <@ range` and `column <@ multirange`, and their commutators, run inside the scan.
\i common/common_setup.sql

CREATE TABLE range_containment (
    id INT PRIMARY KEY,
    body TEXT,
    big INT8,
    small INT4,
    day DATE,
    at TIMESTAMP,
    at_tz TIMESTAMPTZ
);

INSERT INTO range_containment
SELECT g,
       CASE WHEN g % 2 = 0 THEN 'apple' ELSE 'pear' END,
       CASE WHEN g % 5 = 0 THEN NULL ELSE g END,
       g,
       CASE WHEN g = 30 THEN 'infinity' ELSE DATE '2024-01-01' + g END,
       TIMESTAMP '2024-01-01' + g * INTERVAL '1 hour',
       TIMESTAMPTZ '2024-01-01 00:00+00' + g * INTERVAL '1 hour'
FROM generate_series(1, 30) g;

CREATE INDEX range_containment_idx ON range_containment
USING paradedb (id, body, big, small, day, at, at_tz, (GREATEST(small, 10)::pdb.alias('at_least_10')))
WITH (sort_by = 'small ASC NULLS FIRST');

CREATE TABLE range_containment_windows (win INT8RANGE);
INSERT INTO range_containment_windows VALUES ('[1,7)'), ('[5,9)'), ('[20,25)');

ANALYZE range_containment, range_containment_windows;

-- A constant multirange
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND big <@ '{[1,7),[20,25)}'::int8multirange ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND big <@ '{[1,7),[20,25)}'::int8multirange ORDER BY id;

-- Overlapping ranges must score once. An unbounded range must exclude NULLs.
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id, pdb.score(id) FROM range_containment
WHERE small @@@ '{"range_set":{"ranges":[
    {"lower_bound":{"included":9},"upper_bound":{"included":10}},
    {"lower_bound":{"included":4},"upper_bound":{"included":6}},
    {"lower_bound":{"included":3},"upper_bound":{"included":4}}
]}}'::pdb.query
AND big @@@ '{"range_set":{"ranges":[{"lower_bound":null,"upper_bound":null}]}}'::pdb.query
ORDER BY id;
SELECT id, pdb.score(id) FROM range_containment
WHERE small @@@ '{"range_set":{"ranges":[
    {"lower_bound":{"included":9},"upper_bound":{"included":10}},
    {"lower_bound":{"included":4},"upper_bound":{"included":6}},
    {"lower_bound":{"included":3},"upper_bound":{"included":4}}
]}}'::pdb.query
AND big @@@ '{"range_set":{"ranges":[{"lower_bound":null,"upper_bound":null}]}}'::pdb.query
ORDER BY id;

-- NOT leaves out the rows where the column is NULL
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ '{[1,7),[20,25)}'::int8multirange) ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ '{[1,7),[20,25)}'::int8multirange) ORDER BY id;

-- NOT with an empty multirange matches each non-NULL value
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ '{}'::int8multirange) ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ '{}'::int8multirange) ORDER BY id;

-- A multirange from an uncorrelated subquery
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ (SELECT range_agg(win) FROM range_containment_windows)) ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ (SELECT range_agg(win) FROM range_containment_windows)) ORDER BY id;

-- A NULL multirange matches nothing, also under NOT
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ (SELECT range_agg(win) FROM range_containment_windows WHERE isempty(win))) ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ (SELECT range_agg(win) FROM range_containment_windows WHERE isempty(win))) ORDER BY id;

-- A generic plan, with the operands in the other order
SET plan_cache_mode = force_generic_plan;
PREPARE in_ranges(int8multirange) AS
SELECT id FROM range_containment WHERE body @@@ 'apple' AND $1 @> big ORDER BY id;
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF) EXECUTE in_ranges('{[1,7),[20,25)}');
EXECUTE in_ranges('{[1,7),[20,25)}');
EXECUTE in_ranges(NULL);
DEALLOCATE in_ranges;
RESET plan_cache_mode;

-- Single ranges
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND big <@ (SELECT win FROM range_containment_windows ORDER BY win DESC LIMIT 1) ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND big <@ (SELECT win FROM range_containment_windows ORDER BY win DESC LIMIT 1) ORDER BY id;
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND (SELECT int8range(NULL, NULL)) @> big ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND (SELECT int8range(NULL, NULL)) @> big ORDER BY id;

-- The other element types
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple'
  AND (small <@ '{(,2],[4,5)}'::int4multirange
    OR day <@ '{[2024-01-07,2024-01-09],[2024-01-29,9999-12-31]}'::datemultirange
    OR at <@ '{(2024-01-01 10:00,2024-01-01 12:00],[2024-01-01 14:00,2024-01-01 16:00)}'::tsmultirange
    OR at_tz <@ '{(2024-01-01 18:00+00,2024-01-01 20:00+00],[2024-01-01 22:00+00,2024-01-02 00:00+00)}'::tstzmultirange)
ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple'
  AND (small <@ '{(,2],[4,5)}'::int4multirange
    OR day <@ '{[2024-01-07,2024-01-09],[2024-01-29,9999-12-31]}'::datemultirange
    OR at <@ '{(2024-01-01 10:00,2024-01-01 12:00],[2024-01-01 14:00,2024-01-01 16:00)}'::tsmultirange
    OR at_tz <@ '{(2024-01-01 18:00+00,2024-01-01 20:00+00],[2024-01-01 22:00+00,2024-01-02 00:00+00)}'::tstzmultirange)
ORDER BY id;

-- PostgreSQL evaluates the filter if a cast gives the column another type
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND small::int8 <@ '{[1,7),[20,25)}'::int8multirange ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND small::int8 <@ '{[1,7),[20,25)}'::int8multirange ORDER BY id;

-- PostgreSQL evaluates the filter if the range comes from the same row
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND GREATEST(small, 10) <@ int4range(id, id + 5) ORDER BY id;
SELECT id FROM range_containment
WHERE body @@@ 'apple' AND GREATEST(small, 10) <@ int4range(id, id + 5) ORDER BY id;

-- Aggregates and window aggregates
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT count(*) FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ '{[1,7),[20,25)}'::int8multirange);
SELECT count(*) FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ '{[1,7),[20,25)}'::int8multirange);
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id, pdb.agg('{"value_count": {"field": "id"}}') OVER () FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ int8multirange(int8range(1, 7), int8range(20, 25))) ORDER BY id LIMIT 2;
SELECT id, pdb.agg('{"value_count": {"field": "id"}}') OVER () FROM range_containment
WHERE body @@@ 'apple' AND NOT (big <@ int8multirange(int8range(1, 7), int8range(20, 25))) ORDER BY id LIMIT 2;

-- A join
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT a.id, b.id FROM range_containment a JOIN range_containment b ON a.small = b.small
WHERE a.body @@@ 'apple' AND a.big <@ '{[1,7),[20,25)}'::int8multirange AND NOT (b.big <@ '{[1,5)}'::int8multirange)
ORDER BY a.id LIMIT 10;
SELECT a.id, b.id FROM range_containment a JOIN range_containment b ON a.small = b.small
WHERE a.body @@@ 'apple' AND a.big <@ '{[1,7),[20,25)}'::int8multirange AND NOT (b.big <@ '{[1,5)}'::int8multirange)
ORDER BY a.id LIMIT 10;

-- A row-level security policy
CREATE ROLE range_containment_reader;
GRANT SELECT ON range_containment, range_containment_windows TO range_containment_reader;
ALTER TABLE range_containment ENABLE ROW LEVEL SECURITY;
CREATE POLICY range_containment_policy ON range_containment FOR SELECT
USING (big <@ (SELECT range_agg(win) FROM range_containment_windows));
SET ROLE range_containment_reader;
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id, pdb.score(id) FROM range_containment WHERE body @@@ 'apple' ORDER BY id;
SELECT id, pdb.score(id) FROM range_containment WHERE body @@@ 'apple' ORDER BY id;
RESET ROLE;

DROP TABLE range_containment, range_containment_windows;
DROP ROLE range_containment_reader;
