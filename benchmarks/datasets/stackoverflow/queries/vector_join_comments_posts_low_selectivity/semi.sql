-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    c.id,
    c.post_id
FROM comments c
WHERE
    c.id @@@ pdb.all()
    AND c.post_id IN (
        SELECT p.id
        FROM stackoverflow_posts p
        WHERE
            p.id @@@ pdb.all()
            AND p.post_type_id = 1
    )
ORDER BY
    c.embedding <=> bench_query_vector('git_undo_commit'),
    c.id
LIMIT 20;
