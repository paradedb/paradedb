-- @query_set vector
SELECT
    id,
    post_id
FROM comments
WHERE
    id @@@ pdb.all()
ORDER BY
    embedding <=> bench_query_vector('python_pandas_merge'),
    id
LIMIT 400;
