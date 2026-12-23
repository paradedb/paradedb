SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.enable_rank_join TO on; SET paradedb.rank_join_min_rows TO 1; SET paradedb.rank_join_unscored_selectivity_threshold TO 0.0; SELECT
    p.id,
    p.title,
    p.creation_date
FROM stackoverflow_posts p
LEFT JOIN users u ON u.user_uuid = p.owner_user_uuid
WHERE (
    p.title ||| 'python'
    OR u.about_me ||| 'python'
    OR u.display_name ||| 'python'
)
  AND p.creation_date >= '2015-01-01'
ORDER BY
    p.creation_date DESC
LIMIT 20;
