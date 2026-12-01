-- @query_set vector
SELECT
    id,
    title
FROM stackoverflow_posts
WHERE
    id @@@ pdb.all()
    AND view_count >= 100000
ORDER BY
    embedding <=> bench_query_vector('git_undo_commit'),
    id
LIMIT 10;
