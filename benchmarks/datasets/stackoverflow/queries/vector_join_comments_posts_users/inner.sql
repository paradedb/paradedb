-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    c.id,
    c.post_id
FROM comments c
JOIN stackoverflow_posts p ON c.post_id = p.id
JOIN users u ON p.owner_user_id = u.id
WHERE
    c.id @@@ pdb.all()
    AND p.id @@@ pdb.all()
    AND u.id @@@ pdb.all()
    AND p.post_type_id = 1
    AND u.reputation > 10000
ORDER BY
    c.embedding <=> bench_query_vector('git_undo_commit'),
    c.id
LIMIT 20;
