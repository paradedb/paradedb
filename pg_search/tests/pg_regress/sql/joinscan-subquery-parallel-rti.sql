-- Regression test for heap_rti collision in parallel JoinScan with NOT IN subquery.
--
-- When a NOT IN (SELECT ...) subquery is extracted from baserestrictinfo as an
-- ANTI join, the inner table's heap_rti comes from a separate PlannerInfo.
-- Both the outer and inner tables can have heap_rti=1, causing the parallel
-- partitioning logic to misidentify the partitioning source. Workers then open
-- the wrong index with the wrong segment IDs, producing:
-- "load_metas: ParallelWorker didn't load the correct segments"

CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;
SET paradedb.min_rows_per_worker = 0;
SET max_parallel_workers = 4;
SET max_parallel_workers_per_gather = 4;
SET parallel_tuple_cost = 0;
SET parallel_setup_cost = 0;
SET min_parallel_table_scan_size = 0;
SET min_parallel_index_scan_size = 0;
SET parallel_leader_participation = off;

DROP TABLE IF EXISTS js_rti_excluded CASCADE;
DROP TABLE IF EXISTS js_rti_items CASCADE;
DROP TABLE IF EXISTS js_rti_people CASCADE;

-- items: main table with search predicate. category_id at attno=2 must be a
-- fast field so the activation check passes even when the RTI collision causes
-- the planner to check items' column 2 instead of excluded's column 2.
CREATE TABLE js_rti_items (
    id BIGINT PRIMARY KEY,
    category_id BIGINT,
    overview TEXT
) WITH (autovacuum_enabled = false);

CREATE TABLE js_rti_people (
    id BIGINT PRIMARY KEY,
    company_id BIGINT
) WITH (autovacuum_enabled = false);

-- excluded: NOT IN subquery table. company_id is at attno=2.
CREATE TABLE js_rti_excluded (
    id BIGINT PRIMARY KEY,
    company_id BIGINT,
    technology_name TEXT
) WITH (autovacuum_enabled = false);

SET paradedb.global_mutable_segment_rows = 0;

CREATE INDEX js_rti_items_bm25 ON js_rti_items
USING paradedb (id, category_id, overview) WITH (target_segment_count = 64, background_layer_sizes = '0');

CREATE INDEX js_rti_people_bm25 ON js_rti_people
USING paradedb (id, company_id) WITH (target_segment_count = 64, background_layer_sizes = '0');

CREATE INDEX js_rti_excluded_bm25 ON js_rti_excluded
USING paradedb (id, company_id, technology_name) WITH (target_segment_count = 64, background_layer_sizes = '0');

-- Insert in batches to create multiple segments for parallel execution. Each statement
-- writes one segment.
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99001, 99100) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99101, 99200) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99201, 99300) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99301, 99400) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99401, 99500) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99501, 99600) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99601, 99700) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99701, 99800) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99801, 99900) i;
INSERT INTO js_rti_items SELECT i, i%10, CASE WHEN i%2=0 THEN 'software platform' ELSE 'hardware device' END FROM generate_series(99901, 100000) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1, 100) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(101, 200) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(201, 300) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(301, 400) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(401, 500) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(501, 600) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(601, 700) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(701, 800) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(801, 900) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(901, 1000) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1001, 1100) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1101, 1200) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1201, 1300) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1301, 1400) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1401, 1500) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1501, 1600) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1601, 1700) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1701, 1800) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1801, 1900) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(1901, 2000) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2001, 2100) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2101, 2200) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2201, 2300) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2301, 2400) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2401, 2500) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2501, 2600) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2601, 2700) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2701, 2800) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2801, 2900) i;
INSERT INTO js_rti_people SELECT i, 99001 + i%1000 FROM generate_series(2901, 3000) i;
INSERT INTO js_rti_excluded (id, company_id, technology_name) SELECT x, x*3, 'Marketo' FROM generate_series(1, 25) x;
INSERT INTO js_rti_excluded (id, company_id, technology_name) SELECT x, x*3, 'Marketo' FROM generate_series(26, 50) x;

RESET paradedb.global_mutable_segment_rows;
ANALYZE;

-- The query uses EXISTS and NOT IN subqueries (no explicit JOIN).
-- Postgres pulls up EXISTS into a SEMI join, triggering JoinScan's join hook
-- for items+people. The NOT IN stays as a SubPlan and is extracted as an ANTI
-- join from items' baserestrictinfo inside collect_join_sources_base_rel.
--
-- Before the fix, parallel workers panic with:
-- "load_metas: MvccSatisfies::ParallelWorker didn't load the correct segments"
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT i.id
FROM js_rti_items i
WHERE i.overview ||| 'software'
  AND i.id NOT IN (
      SELECT DISTINCT e.company_id
      FROM js_rti_excluded e
      WHERE e.id @@@ pdb.all()
        AND e.technology_name === ARRAY['Marketo']
  )
  AND EXISTS (
      SELECT p.id
      FROM js_rti_people p
      WHERE p.company_id = i.id
  )
ORDER BY i.id DESC
LIMIT 10;

SELECT i.id
FROM js_rti_items i
WHERE i.overview ||| 'software'
  AND i.id NOT IN (
      SELECT DISTINCT e.company_id
      FROM js_rti_excluded e
      WHERE e.id @@@ pdb.all()
        AND e.technology_name === ARRAY['Marketo']
  )
  AND EXISTS (
      SELECT p.id
      FROM js_rti_people p
      WHERE p.company_id = i.id
  )
ORDER BY i.id DESC
LIMIT 10;

DROP TABLE js_rti_excluded CASCADE;
DROP TABLE js_rti_items CASCADE;
DROP TABLE js_rti_people CASCADE;
