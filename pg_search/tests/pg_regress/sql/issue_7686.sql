-- JoinScan must not walk a scan/join path that PostgreSQL has already freed.
--
-- Without ORDER BY, the scan/join rel is the input rel at UPPERREL_FINAL, and
-- grouping_planner adds its paths to the final rel as-is. The correlated
-- subquery adds the same large per-row cost to every path, so in the final
-- rel the plain Seq Scan beats the cheaper Gather path on startup cost.
-- PostgreSQL releases without the fix for bug #19924 then pfree the Gather
-- path, while the scan/join rel still names it as its cheapest_total_path.
-- JoinScan looks at every SELECT without aggregates, so no BM25 index is
-- needed to reach it.
CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.enable_join_custom_scan TO on;
SET parallel_setup_cost TO 10;
SET parallel_tuple_cost TO 0;
SET min_parallel_table_scan_size TO 0;
SET max_parallel_workers_per_gather TO 2;

CREATE TABLE issue_7686 (id INT PRIMARY KEY, grp INT NOT NULL, body TEXT);
INSERT INTO issue_7686
SELECT i, i % 6, 'alpha' || (i % 50) FROM generate_series(1, 20000) i;
ANALYZE issue_7686;

EXPLAIN (COSTS OFF)
SELECT (SELECT count(*) FROM issue_7686 o WHERE o.grp = t.grp)
FROM issue_7686 t
WHERE t.id::text = '7';

SELECT (SELECT count(*) FROM issue_7686 o WHERE o.grp = t.grp)
FROM issue_7686 t
WHERE t.id::text = '7';

DROP TABLE issue_7686;
RESET max_parallel_workers_per_gather;
RESET min_parallel_table_scan_size;
RESET parallel_tuple_cost;
RESET parallel_setup_cost;
RESET paradedb.enable_join_custom_scan;
