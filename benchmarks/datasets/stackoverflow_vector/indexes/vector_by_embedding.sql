-- Vector layout that partitions the two vector tables by `embedding`.
-- An index with a vector field gets this partition key when `partition_by` is not set.

CREATE INDEX stackoverflow_posts_idx ON stackoverflow_posts
USING paradedb (
    id,
    (title::pdb.unicode_words),
    (body::pdb.unicode_words),
    post_type_id,
    score,
    post_uuid,
    embedding pdb.vector_cosine_ops
) WITH (
    partition_by = 'embedding',
    target_segment_count = 8,
    vector_router_quantization = true
);

CREATE INDEX comments_idx ON comments
USING paradedb (
    id,
    post_id,
    post_uuid,
    comment_uuid,
    embedding pdb.vector_cosine_ops
) WITH (
    partition_by = 'embedding',
    target_segment_count = 8,
    vector_router_quantization = true
);
