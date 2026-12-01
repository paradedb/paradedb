-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    c.id,
    c.post_id
FROM comments c
JOIN stackoverflow_posts p ON c.post_id = p.id
WHERE
    c.id @@@ pdb.all()
    AND p.id @@@ pdb.all()
    AND p.title ||| 'python pandas'
ORDER BY
    c.embedding <=> bench_query_vector('python_pandas_merge'),
    c.id
LIMIT 20;
