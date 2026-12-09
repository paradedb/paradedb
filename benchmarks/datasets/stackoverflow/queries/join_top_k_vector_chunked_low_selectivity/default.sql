-- @query_set vector
SELECT
    c.post_id,
    MIN(c.embedding <=> bench_query_vector('python_pandas_merge')) AS distance
FROM comments c
JOIN stackoverflow_posts p ON c.post_id = p.id
JOIN users u ON p.owner_user_id = u.id
WHERE p.body ||| 'code developer'
  AND u.about_me ||| 'code developer'
  AND c.embedding IS NOT NULL
GROUP BY c.post_id
ORDER BY distance, c.post_id
LIMIT 100;
