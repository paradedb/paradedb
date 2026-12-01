-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    p.id,
    p.title
FROM stackoverflow_posts p
JOIN users u ON p.owner_user_id = u.id
WHERE
    p.id @@@ pdb.all()
    AND u.id @@@ pdb.all()
    AND u.reputation BETWEEN 101 AND 1000
ORDER BY
    p.embedding <=> bench_query_vector('git_undo_commit'),
    p.id
LIMIT 10;
