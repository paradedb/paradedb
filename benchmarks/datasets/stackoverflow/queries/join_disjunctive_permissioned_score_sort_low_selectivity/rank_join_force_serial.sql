SET paradedb.mpp_min_rows TO 2147483647; SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.enable_range_partitioned_join TO off; SET max_parallel_workers_per_gather TO 0; SET paradedb.enable_rank_join TO on; SELECT
  p.id,
  c.id,
  pdb.score(p.id) + pdb.score(c.id) AS pdb_score
FROM
  stackoverflow_posts p
  JOIN comments c ON c.post_id = p.id
WHERE
  (p.title ||| 'welcome' OR c.text ||| 'welcome')
  AND p.view_count >= (SELECT 42) AND p.view_count < (SELECT 150)
ORDER BY
  pdb_score DESC,
  c.id ASC
LIMIT 20;
