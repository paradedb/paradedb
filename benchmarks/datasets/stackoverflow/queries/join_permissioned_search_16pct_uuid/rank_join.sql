SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.enable_rank_join TO on; SET paradedb.rank_join_min_rows TO 1; SET paradedb.rank_join_unscored_selectivity_threshold TO 0.0; SELECT
    p.id,
    p.title,
    pdb.score(p.id) as relevance
FROM stackoverflow_posts p
JOIN users u ON p.owner_user_uuid = u.user_uuid
WHERE
    p.title ||| 'how using get create'  -- Driving the Sort (Single Feature)
    AND u.id @@@ pdb.all()
    AND u.reputation > 1000
ORDER BY
    relevance DESC
LIMIT 10;
