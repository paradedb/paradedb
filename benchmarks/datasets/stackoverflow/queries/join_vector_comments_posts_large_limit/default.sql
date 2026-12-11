-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.vector_adaptive_probing TO on; SET paradedb.vector_router_rerank_factor TO 2; SET paradedb.vector_router_min_beam_fraction TO 0.5; SET paradedb.vector_router_aps TO on; SELECT
    post_id,
    MIN(distance) AS distance
FROM (
    SELECT
        c.post_id,
        c.embedding <=> bench_query_vector('python_pandas_merge') AS distance
    FROM comments c
    JOIN stackoverflow_posts p ON c.post_id = p.id
    WHERE
        c.id @@@ pdb.all()
        AND p.id @@@ pdb.all()
        AND p.score >= 10
    ORDER BY
        c.embedding <=> bench_query_vector('python_pandas_merge'),
        c.id
    LIMIT 2000
) chunks
GROUP BY
    post_id
ORDER BY
    distance,
    post_id
LIMIT 200;
