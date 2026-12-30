-- Vector layout that partitions each table by its join key.
-- Partitioning a vector index by its join key is deliberate here; see #7802. config.toml turns on
-- paradedb.vector_allow_scalar_partition for this layout.

CREATE INDEX stackoverflow_posts_idx ON stackoverflow_posts
USING paradedb (
    id,
    (title::pdb.unicode_words),
    (body::pdb.unicode_words),
    post_type_id,
    score,
    post_uuid,
    owner_user_id,
    embedding vector_cosine_ops
) WITH (
    -- Posts join comments on `comments.post_id = id`.
    partition_by = 'id',
    target_segment_count = 32,
    vector_router_quantization = true
);

CREATE INDEX comments_idx ON comments
USING paradedb (
    id,
    post_id,
    post_uuid,
    comment_uuid,
    embedding vector_cosine_ops
) WITH (
    partition_by = 'post_id',
    target_segment_count = 32,
    vector_router_quantization = true
);

CREATE INDEX users_idx ON users
USING paradedb (id, (about_me::pdb.unicode_words('columnar=true')));
