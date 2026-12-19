-- DataFusion aggregate scan
-- @mvcc_sensitive
SET work_mem TO '4GB'; SET paradedb.enable_aggregate_custom_scan TO on; SET paradedb.enable_range_partitioned_join TO off; SELECT COUNT(*)
FROM stackoverflow_posts p
LEFT JOIN users u ON u.user_uuid = p.owner_user_uuid
WHERE (
    p.title ||| 'python'
    OR u.about_me ||| 'python'
    OR u.display_name ||| 'python'
)
  AND p.creation_date >= '2015-01-01';
