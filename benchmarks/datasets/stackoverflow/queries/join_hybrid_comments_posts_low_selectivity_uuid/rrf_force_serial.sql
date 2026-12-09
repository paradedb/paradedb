-- @query_set vector
SET paradedb.mpp_min_rows TO 2147483647; SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.vector_adaptive_probing TO on; SET paradedb.vector_router_rerank_factor TO 2; SET paradedb.vector_router_min_beam_fraction TO 0.5; SET paradedb.vector_router_aps TO on; WITH lexical AS (
    SELECT
        p.post_uuid AS id,
        RANK() OVER (ORDER BY pdb.score(p.id) DESC, p.post_uuid) AS rank
    FROM stackoverflow_posts p
    WHERE
        (
            p.title ||| 'How do I merge two pandas DataFrames on a common column?'
            OR p.body ||| 'How do I merge two pandas DataFrames on a common column?'
        )
        AND p.post_type_id = 2
        AND p.score <= 0
    ORDER BY
        pdb.score(p.id) DESC,
        p.post_uuid
    LIMIT 100
),
semantic AS (
    SELECT
        post_uuid AS id,
        RANK() OVER (ORDER BY min(distance), post_uuid) AS rank
    FROM (
        SELECT
            c.post_uuid,
            c.embedding <=> bench_query_vector('python_pandas_merge') AS distance
        FROM comments c
        JOIN stackoverflow_posts p ON c.post_uuid = p.post_uuid
        WHERE
            c.id @@@ pdb.all()
            AND p.id @@@ pdb.all()
            AND p.post_type_id = 2
            AND p.score <= 0
        ORDER BY
            c.embedding <=> bench_query_vector('python_pandas_merge'),
            c.comment_uuid
        LIMIT 400
    ) chunks
    GROUP BY
        post_uuid
    ORDER BY
        min(distance),
        post_uuid
    LIMIT 100
),
fused AS (
    SELECT
        id,
        sum(1.0 / (60 + rank)) AS score
    FROM (
        SELECT id, rank FROM lexical
        UNION ALL
        SELECT id, rank FROM semantic
    ) ranks
    GROUP BY
        id
)
SELECT
    id
FROM fused
ORDER BY
    score DESC,
    id
LIMIT 50;
