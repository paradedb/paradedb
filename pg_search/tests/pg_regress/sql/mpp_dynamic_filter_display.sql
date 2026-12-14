-- =====================================================================
-- MPP EXPLAIN ANALYZE shows the dynamic filters each worker scan received (#5773).
--
-- Under EXPLAIN ANALYZE, `PgSearchScan` lists its dynamic filters with their
-- values. Under MPP the leader displays its own copies of the worker scans, so
-- it rewrites them with the filters each worker task reported before displaying
-- them. Without that, every worker scan shows `DynamicFilter [ empty ]`.
--
-- A score-ordered Top K over a co-partitioned hash join gives every worker's
-- t2 scan two filters: the join's key bounds for its range partition, and the
-- Top K's score threshold. Per-task values vary from run to run (each task's
-- threshold and tie-break), so EXPLAIN ANALYZE output is asserted on, not
-- printed.
-- =====================================================================

CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_join_custom_scan TO on;
SET paradedb.enable_range_partitioned_join TO on;
-- Keep SortExec(TopK) over HashJoinExec instead of RankJoinExec.
SET paradedb.enable_rank_join TO off;
SET paradedb.mpp_min_rows TO 0;
SET max_parallel_workers_per_gather TO 3;
SET max_parallel_workers TO 8;
SET max_parallel_maintenance_workers TO 0;
-- Force parallel even on this small dataset.
SET min_parallel_table_scan_size TO 0;
SET parallel_setup_cost TO 0;
SET parallel_tuple_cost TO 0;
SET enable_indexscan TO off;

CREATE TABLE mpp_dfd_t1 (id INTEGER, val TEXT) WITH (autovacuum_enabled = false);
CREATE TABLE mpp_dfd_t2 (id INTEGER, t1_id INTEGER, val TEXT) WITH (autovacuum_enabled = false);

INSERT INTO mpp_dfd_t1
SELECT i, 'val ' || repeat('filler ', i % 13)
FROM generate_series(1, 30000) i;
INSERT INTO mpp_dfd_t2
SELECT i, (i % 30000) + 1, repeat('val ', 1 + i % 5) || repeat('filler ', i % 11)
FROM generate_series(1, 30000) i;

-- Range partitioned on the join key, so the join is co-partitioned.
CREATE INDEX mpp_dfd_t1_idx ON mpp_dfd_t1 USING paradedb (id, val)
  WITH (target_segment_count = 3, partition_by = 'id');
CREATE INDEX mpp_dfd_t2_idx ON mpp_dfd_t2 USING paradedb (id, t1_id, val)
  WITH (target_segment_count = 3, partition_by = 't1_id');
ANALYZE mpp_dfd_t1;
ANALYZE mpp_dfd_t2;

-- Plain EXPLAIN shows how many dynamic filters each worker scan has.
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT t1.id, t2.id, pdb.score(t2.id)
FROM mpp_dfd_t1 t1
JOIN mpp_dfd_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val' AND t2.val ||| 'val'
ORDER BY pdb.score(t2.id) DESC, t2.id
LIMIT 10;

-- The lines of EXPLAIN ANALYZE that display a worker task's t2 scan.
CREATE TEMP TABLE mpp_dfd_scans (line text);

CREATE FUNCTION mpp_dfd_explain_analyze_lines(q text) RETURNS SETOF text AS $$
DECLARE r record;
BEGIN
  FOR r IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF) ' || q LOOP
    RETURN NEXT r."QUERY PLAN";
  END LOOP;
END $$ LANGUAGE plpgsql;

INSERT INTO mpp_dfd_scans
SELECT line
FROM mpp_dfd_explain_analyze_lines(
  'SELECT t1.id, t2.id, pdb.score(t2.id)
   FROM mpp_dfd_t1 t1
   JOIN mpp_dfd_t2 t2 ON t1.id = t2.t1_id
   WHERE t1.val ||| ''val'' AND t2.val ||| ''val''
   ORDER BY pdb.score(t2.id) DESC, t2.id
   LIMIT 10'
) AS line
WHERE line LIKE '%│%PgSearchScan: table=t2%';

-- One t2 scan per worker task, and none of their filters is still empty.
SELECT count(*) AS worker_t2_scans,
       bool_and(line NOT LIKE '%DynamicFilter [ empty ]%') AS no_filter_empty
FROM mpp_dfd_scans;

-- Each task shows the hash join's key bounds for its own range partition.
SELECT bounds, EXISTS (SELECT 1 FROM mpp_dfd_scans WHERE strpos(line, bounds) > 0) AS shown
FROM (VALUES
  ('t1_id@2 >= 1 AND t1_id@2 <= 10000'),
  ('t1_id@2 >= 10001 AND t1_id@2 <= 20000'),
  ('t1_id@2 >= 20001 AND t1_id@2 <= 30000')
) AS partitions(bounds)
ORDER BY bounds;

-- Each task shows the Top K's score threshold.
SELECT bool_and(line ~ 'pdb\.score\(t2\)@\d+ > [0-9.]+') AS every_task_shows_topk_threshold
FROM mpp_dfd_scans;

-- =====================================================================
-- Cleanup
-- =====================================================================

DROP FUNCTION mpp_dfd_explain_analyze_lines(text);
DROP TABLE mpp_dfd_scans;
DROP TABLE mpp_dfd_t2;
DROP TABLE mpp_dfd_t1;

RESET paradedb.enable_range_partitioned_join;
RESET paradedb.enable_rank_join;
RESET paradedb.mpp_min_rows;
RESET max_parallel_workers_per_gather;
RESET max_parallel_workers;
RESET max_parallel_maintenance_workers;
RESET min_parallel_table_scan_size;
RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET enable_indexscan;
