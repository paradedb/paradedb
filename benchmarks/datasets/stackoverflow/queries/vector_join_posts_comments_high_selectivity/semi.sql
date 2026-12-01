-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    p.id,
    p.title
FROM stackoverflow_posts p
WHERE
    p.id @@@ pdb.all()
    AND p.id IN (
        SELECT c.post_id
        FROM comments c
        WHERE
            c.id @@@ pdb.all()
            AND c.score >= 100
    )
ORDER BY
    p.embedding <=> bench_query_vector('git_undo_commit'),
    p.id
LIMIT 10;
