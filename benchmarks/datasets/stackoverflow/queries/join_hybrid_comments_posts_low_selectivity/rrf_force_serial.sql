-- @query_set vector
SET paradedb.mpp_min_rows TO 2147483647; SET work_mem TO '4GB'; SET paradedb.enable_join_custom_scan TO on; SET paradedb.vector_adaptive_probing TO on; SET paradedb.vector_router_rerank_factor TO 2; SET paradedb.vector_router_min_beam_fraction TO 0.5; SET paradedb.vector_router_aps TO on; WITH lexical AS (
    SELECT
        p.id,
        RANK() OVER (ORDER BY pdb.score(p.id) DESC, p.id) AS rank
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
        p.id
    LIMIT 100
),
semantic AS (
    SELECT
        post_id AS id,
        RANK() OVER (ORDER BY min(distance), post_id) AS rank
    FROM (
        SELECT
            c.post_id,
            c.embedding <=> bench_query_vector('python_pandas_merge') AS distance
        FROM comments c
        JOIN stackoverflow_posts p ON c.post_id = p.id
        WHERE
            c.id @@@ pdb.all()
            AND p.id @@@ pdb.all()
            AND p.post_type_id = 2
            AND p.score <= 0
        ORDER BY
            c.embedding <=> bench_query_vector('python_pandas_merge'),
            c.id
        LIMIT 400
    ) chunks
    GROUP BY
        post_id
    ORDER BY
        min(distance),
        post_id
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
