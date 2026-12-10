-- Partitioned hash join forced, so the users build side and the badges scan are in different MPP stages
SET paradedb.mpp_min_rows TO 0; SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.enable_range_partitioned_join TO off; SET paradedb.hash_join_single_partition_threshold_rows TO 0; SET paradedb.hash_join_single_partition_threshold TO 0; SELECT users.id, badges.id, badges.date
FROM users JOIN badges ON badges.user_id = users.id AND badges.class = users.reputation
WHERE users.about_me ||| 'java' AND badges.name ||| 'student teacher editor supporter scholar commentator'
ORDER BY badges.date DESC, badges.id DESC
LIMIT 20;
