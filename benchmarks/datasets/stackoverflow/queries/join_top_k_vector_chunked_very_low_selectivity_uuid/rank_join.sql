-- @query_set vector
SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.vector_adaptive_probing TO on; SET paradedb.vector_router_rerank_factor TO 2; SET paradedb.vector_router_min_beam_fraction TO 0.5; SET paradedb.vector_router_aps TO on; SET paradedb.enable_rank_join TO on; SET paradedb.rank_join_min_rows TO 1; SET paradedb.rank_join_unscored_selectivity_threshold TO 0.0; SET paradedb.vector_rank_join_unscored_selectivity_threshold TO 0.0; SELECT
    post_uuid,
    MIN(distance) AS distance
FROM (
    SELECT
        c.post_uuid,
        c.embedding <=> bench_query_vector('python_pandas_merge') AS distance
    FROM comments c
    JOIN stackoverflow_posts p ON c.post_uuid = p.post_uuid
    JOIN users u ON p.owner_user_id = u.id
    WHERE c.id @@@ pdb.all()
      AND p.id @@@ pdb.all()
      AND u.about_me ||| 'code developer software engineer web programming work years'
    ORDER BY c.embedding <=> bench_query_vector('python_pandas_merge'), c.comment_uuid
    LIMIT 400
) chunks
GROUP BY post_uuid
ORDER BY distance, post_uuid
LIMIT 100;
