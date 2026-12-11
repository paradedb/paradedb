-- @query_set vector
-- @recall 100
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.vector_adaptive_probing TO on; SET paradedb.vector_router_rerank_factor TO 2; SET paradedb.vector_router_min_beam_fraction TO 0.5; SET paradedb.vector_router_aps TO on; SELECT
    post_id,
    MIN(distance) AS distance
FROM (
    SELECT
        c.post_id,
        c.embedding <=> bench_query_vector('python_pandas_merge') AS distance
    FROM comments c
    JOIN stackoverflow_posts p ON c.post_id = p.id
    JOIN users u ON p.owner_user_id = u.id
    WHERE c.id @@@ pdb.all()
      AND p.body ||| 'code developer'
      AND u.about_me ||| 'code developer'
    ORDER BY c.embedding <=> bench_query_vector('python_pandas_merge'), c.id
    LIMIT 400
) chunks
GROUP BY post_id
ORDER BY distance, post_id
LIMIT 100;

-- This shape currently cannot push grouped vector Top K into the index.
-- Replace the overfetch query with it once ParadeDB supports that pushdown.
-- SELECT
--     c.post_id,
--     MIN(c.embedding <=> bench_query_vector('python_pandas_merge')) AS distance
-- FROM comments c
-- JOIN stackoverflow_posts p ON c.post_id = p.id
-- JOIN users u ON p.owner_user_id = u.id
-- WHERE p.body ||| 'code developer'
--   AND u.about_me ||| 'code developer'
--   AND c.embedding IS NOT NULL
-- GROUP BY c.post_id
-- ORDER BY distance, c.post_id
-- LIMIT 100;
