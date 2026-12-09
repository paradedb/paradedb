-- @query_set vector
SELECT
    post_id,
    MIN(embedding <=> bench_query_vector('python_pandas_merge')) AS distance
FROM comments
WHERE post_id IS NOT NULL AND embedding IS NOT NULL
GROUP BY post_id
ORDER BY distance, post_id
LIMIT 100;
