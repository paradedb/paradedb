-- @query_set vector
SELECT
    post_id,
    min(distance) AS distance
FROM (
    SELECT
        post_id,
        embedding <=> bench_query_vector('git_undo_commit') AS distance
    FROM comments
    WHERE
        id @@@ pdb.all()
    ORDER BY
        embedding <=> bench_query_vector('git_undo_commit'),
        id
    LIMIT 400
) chunks
GROUP BY
    post_id
ORDER BY
    distance,
    post_id
LIMIT 100;
