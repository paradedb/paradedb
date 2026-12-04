-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    post_id,
    min(distance) AS distance
FROM (
    SELECT
        c.post_id,
        c.embedding <=> bench_query_vector('git_undo_commit') AS distance
    FROM comments c
    JOIN stackoverflow_posts p ON c.post_uuid = p.post_uuid
    WHERE
        c.id @@@ pdb.all()
        AND p.id @@@ pdb.all()
        AND p.score >= 10
    ORDER BY
        c.embedding <=> bench_query_vector('git_undo_commit'),
        c.id
    LIMIT 400
) chunks
GROUP BY
    post_id
ORDER BY
    distance,
    post_id
LIMIT 100;
