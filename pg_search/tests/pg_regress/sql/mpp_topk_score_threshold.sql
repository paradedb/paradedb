-- =====================================================================
-- Top K score threshold pushdown under MPP (#5556).
--
-- `ORDER BY pdb.score(t2.id) DESC ... LIMIT` over a join lets SortExec(TopK)
-- tighten a score threshold and push it into the t2 scan's Tantivy scorer
-- (Block-Max WAND). Serially, `dynamic_filter_pushdown_score` on that scan
-- shows the highest threshold pushed (see join_order_by TEST 5b).
--
-- Under MPP, the TopK and the t2 scan both run inside worker tasks, so the
-- threshold has to be pushed down on each worker and its metric must reach
-- the leader's EXPLAIN ANALYZE. The worker SortExec displays no `filter=`,
-- so this metric is how a regression in worker-side score pruning shows up.
--
-- Per-task row counts and timings vary from run to run, so EXPLAIN ANALYZE
-- output is asserted on, not printed.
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
-- Several batches per worker scan, so Top K tightens its threshold between them.
SET paradedb.dynamic_filter_batch_size TO 1024;

-- =====================================================================
-- Test data: t2's term frequency and length vary, so its scores differ.
-- =====================================================================

CREATE TABLE mpp_score_t1 (id INTEGER, val TEXT) WITH (autovacuum_enabled = false);
CREATE TABLE mpp_score_t2 (id INTEGER, t1_id INTEGER, val TEXT) WITH (autovacuum_enabled = false);

INSERT INTO mpp_score_t1
SELECT i, 'val ' || repeat('filler ', i % 13)
FROM generate_series(1, 30000) i;
INSERT INTO mpp_score_t2
SELECT i, (i % 30000) + 1, repeat('val ', 1 + i % 5) || repeat('filler ', i % 11)
FROM generate_series(1, 30000) i;

-- Range partitioned on the join key, so the join can be co-partitioned.
CREATE INDEX mpp_score_t1_idx ON mpp_score_t1 USING paradedb (id, val)
  WITH (target_segment_count = 3, partition_by = 'id');
CREATE INDEX mpp_score_t2_idx ON mpp_score_t2 USING paradedb (id, t1_id, val)
  WITH (target_segment_count = 3, partition_by = 't1_id');
ANALYZE mpp_score_t1;
ANALYZE mpp_score_t2;

-- Returns the lines of `EXPLAIN (ANALYZE)` for `q`.
CREATE FUNCTION mpp_score_explain_analyze_lines(q text) RETURNS SETOF text AS $$
DECLARE r record;
BEGIN
  FOR r IN EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF) ' || q LOOP
    RETURN NEXT r."QUERY PLAN";
  END LOOP;
END $$ LANGUAGE plpgsql;

-- Returns the `dynamic_filter_pushdown_score` of every worker task's t2 scan,
-- one row per task, parsed from `{task:threshold, ...}`.
CREATE FUNCTION mpp_score_worker_thresholds(q text)
RETURNS TABLE (task int, threshold float8) AS $$
  SELECT split_part(entry, ':', 1)::int, split_part(entry, ':', 2)::float8
  FROM mpp_score_explain_analyze_lines(q) AS line,
       regexp_matches(line, 'dynamic_filter_pushdown_score=\{([^}]*)\}') AS m,
       regexp_split_to_table(m[1], ',\s*') AS entry
  WHERE line LIKE '%PgSearchScan: table=t2%'
$$ LANGUAGE sql;

-- =====================================================================
-- Serial baseline
-- =====================================================================

SET max_parallel_workers_per_gather TO 0;

SELECT t1.id AS t1_id, t2.id AS t2_id, round(pdb.score(t2.id)::numeric, 6) AS score
FROM mpp_score_t1 t1
JOIN mpp_score_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val' AND t2.val ||| 'val'
ORDER BY pdb.score(t2.id) DESC, t2.id
LIMIT 10;

SET max_parallel_workers_per_gather TO 3;

-- =====================================================================
-- Pass 1: co-partitioned join. TopK, HashJoinExec(mode=Partitioned) and both
-- scans run in the same worker stage, one range partition per task.
-- =====================================================================

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT t1.id, t2.id, pdb.score(t2.id)
FROM mpp_score_t1 t1
JOIN mpp_score_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val' AND t2.val ||| 'val'
ORDER BY pdb.score(t2.id) DESC, t2.id
LIMIT 10;

-- Every worker's t2 scan received a positive Top K score threshold. A zero or
-- missing threshold means score pruning stopped working on the workers.
SELECT count(*) > 0 AS worker_scans_report_threshold,
       bool_and(threshold > 0) AS every_threshold_positive
FROM mpp_score_worker_thresholds(
  'SELECT t1.id, t2.id, pdb.score(t2.id)
   FROM mpp_score_t1 t1
   JOIN mpp_score_t2 t2 ON t1.id = t2.t1_id
   WHERE t1.val ||| ''val'' AND t2.val ||| ''val''
   ORDER BY pdb.score(t2.id) DESC, t2.id
   LIMIT 10'
);

-- Same results as the serial baseline.
SELECT t1.id AS t1_id, t2.id AS t2_id, round(pdb.score(t2.id)::numeric, 6) AS score
FROM mpp_score_t1 t1
JOIN mpp_score_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val' AND t2.val ||| 'val'
ORDER BY pdb.score(t2.id) DESC, t2.id
LIMIT 10;

-- =====================================================================
-- Pass 2: without range co-partitioning, t1 is broadcast to the workers,
-- which still run the TopK over their share of t2.
-- =====================================================================

SET paradedb.enable_range_partitioned_join TO off;

EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT t1.id, t2.id, pdb.score(t2.id)
FROM mpp_score_t1 t1
JOIN mpp_score_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val' AND t2.val ||| 'val'
ORDER BY pdb.score(t2.id) DESC, t2.id
LIMIT 10;

SELECT count(*) > 0 AS worker_scans_report_threshold,
       bool_and(threshold > 0) AS every_threshold_positive
FROM mpp_score_worker_thresholds(
  'SELECT t1.id, t2.id, pdb.score(t2.id)
   FROM mpp_score_t1 t1
   JOIN mpp_score_t2 t2 ON t1.id = t2.t1_id
   WHERE t1.val ||| ''val'' AND t2.val ||| ''val''
   ORDER BY pdb.score(t2.id) DESC, t2.id
   LIMIT 10'
);

SELECT t1.id AS t1_id, t2.id AS t2_id, round(pdb.score(t2.id)::numeric, 6) AS score
FROM mpp_score_t1 t1
JOIN mpp_score_t2 t2 ON t1.id = t2.t1_id
WHERE t1.val ||| 'val' AND t2.val ||| 'val'
ORDER BY pdb.score(t2.id) DESC, t2.id
LIMIT 10;

-- =====================================================================
-- Cleanup
-- =====================================================================

RESET paradedb.enable_range_partitioned_join;
RESET paradedb.enable_rank_join;
RESET paradedb.mpp_min_rows;
RESET paradedb.dynamic_filter_batch_size;
RESET max_parallel_workers_per_gather;
RESET max_parallel_workers;
RESET max_parallel_maintenance_workers;
RESET min_parallel_table_scan_size;
RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET enable_indexscan;

DROP FUNCTION mpp_score_worker_thresholds(text);
DROP FUNCTION mpp_score_explain_analyze_lines(text);
DROP TABLE mpp_score_t2;
DROP TABLE mpp_score_t1;
