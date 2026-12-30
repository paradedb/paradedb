-- @query_set vector
-- @recall 400
SET paradedb.vector_adaptive_probing TO on; SET paradedb.vector_router_rerank_factor TO 2; SET paradedb.vector_router_min_beam_fraction TO 0.5; SET paradedb.vector_router_aps TO on; SELECT
    id,
    post_id
FROM comments
WHERE
    id @@@ pdb.all()
ORDER BY
    embedding <=> bench_query_vector('python_pandas_merge'),
    id
LIMIT 400;
