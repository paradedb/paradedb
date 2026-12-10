-- @query_set vector
SET paradedb.enable_vector_distinct_pushdown TO on; SET paradedb.vector_adaptive_probing TO on; SET paradedb.vector_router_rerank_factor TO 2; SET paradedb.vector_router_min_beam_fraction TO 0.5; SET paradedb.vector_router_aps TO on; SELECT
    post_id,
    MIN(embedding <=> bench_query_vector('python_pandas_merge')) AS distance
FROM comments
WHERE post_id IS NOT NULL
GROUP BY post_id
ORDER BY distance, post_id
LIMIT 100;
