-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    c.id,
    c.post_id
FROM comments c
JOIN stackoverflow_posts p ON c.post_id = p.id
WHERE
    c.id @@@ pdb.all()
    AND p.id @@@ pdb.all()
    AND p.post_type_id = 2
    AND p.score <= 0
ORDER BY
    c.embedding <=> bench_query_vector('git_undo_commit'),
    c.id
LIMIT 20;
