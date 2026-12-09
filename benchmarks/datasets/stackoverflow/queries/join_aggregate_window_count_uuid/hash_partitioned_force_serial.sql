SET paradedb.mpp_min_rows TO 2147483647; SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.enable_range_partitioned_join TO off; SELECT
    p.id, p.parent_id, p.body, p.score, p.creation_date, p.last_activity_date,
    pdb.agg('{"value_count":{"field":"p.body"}}', true) OVER () AS agg
FROM stackoverflow_posts p
INNER JOIN users u ON u.user_uuid = p.owner_user_uuid
WHERE
    p.post_type_id = 2
    AND p.id @@@ pdb.all()
    AND p.owner_display_name IS NULL
    AND u.reputation >= 100000
ORDER BY
    p.creation_date DESC,
    p.body DESC
LIMIT 26 OFFSET 0;
