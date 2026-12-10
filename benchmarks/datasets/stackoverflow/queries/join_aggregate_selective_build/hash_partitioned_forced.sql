-- Partitioned hash join forced, so the users build side and the badges scan are in different MPP stages
SET paradedb.mpp_min_rows TO 0; SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.enable_range_partitioned_join TO off; SET paradedb.hash_join_single_partition_threshold_rows TO 0; SET paradedb.hash_join_single_partition_threshold TO 0; SELECT users.id, COUNT(*)
FROM users JOIN badges ON badges.user_id = users.id
WHERE users.about_me ||| 'java' AND badges.name ||| 'student teacher editor supporter scholar commentator'
GROUP BY users.id
ORDER BY COUNT(*) DESC, users.id
LIMIT 20;
