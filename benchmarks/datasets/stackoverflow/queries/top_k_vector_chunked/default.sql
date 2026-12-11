-- @query_set vector
-- @recall 100 ground_truth/top_k_vector_chunked.sql
SET paradedb.vector_adaptive_probing TO on; SET paradedb.vector_router_rerank_factor TO 2; SET paradedb.vector_router_min_beam_fraction TO 0.5; SET paradedb.vector_router_aps TO on; SELECT
    post_id,
    MIN(distance) AS distance
FROM (
    SELECT
        post_id,
        embedding <=> bench_query_vector('python_pandas_merge') AS distance
    FROM comments
    WHERE id @@@ pdb.all() AND post_id IS NOT NULL
    ORDER BY embedding <=> bench_query_vector('python_pandas_merge'), id
    LIMIT 400
) chunks
GROUP BY post_id
ORDER BY distance, post_id
LIMIT 100;
