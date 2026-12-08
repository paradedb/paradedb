SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.enable_range_partitioned_join TO off; SELECT
    p.id, p.title, p.body, p.accepted_answer_id, p.answer_count, p.comment_count, p.community_owned_date, p.creation_date, p.favorite_count, p.last_activity_date, p.last_edit_date, p.last_editor_display_name, p.last_editor_user_id, p.owner_display_name, p.owner_user_id, p.parent_id, p.post_type_id, p.score, p.tags, p.view_count, p.amount15, p.amount78, p.owner_user_uuid,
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
