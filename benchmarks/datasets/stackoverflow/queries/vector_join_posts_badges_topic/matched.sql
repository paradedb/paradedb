-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SELECT
    p.id,
    p.title
FROM stackoverflow_posts p
WHERE
    p.id @@@ pdb.all()
    AND p.owner_user_id IN (
        SELECT b.user_id
        FROM badges b
        WHERE
            b.id @@@ pdb.all()
            AND b.name === 'python'
    )
ORDER BY
    p.embedding <=> bench_query_vector('python_pandas_merge'),
    p.id
LIMIT 10;
