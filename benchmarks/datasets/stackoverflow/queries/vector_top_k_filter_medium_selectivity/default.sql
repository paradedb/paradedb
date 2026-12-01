-- @query_set vector
SELECT
    id,
    title
FROM stackoverflow_posts
WHERE
    id @@@ pdb.all()
    AND score >= 10
ORDER BY
    embedding <=> bench_query_vector('git_undo_commit'),
    id
LIMIT 10;
