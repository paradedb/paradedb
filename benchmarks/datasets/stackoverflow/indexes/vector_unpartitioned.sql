-- Vector layout without a partition key on any table.

CREATE INDEX stackoverflow_posts_idx ON stackoverflow_posts
USING paradedb (
    id,
    (title::pdb.unicode_words),
    (body::pdb.unicode_words),
    post_type_id,
    score,
    post_uuid,
    embedding vector_cosine_ops
) WITH (
    -- An empty value turns off the default partition key of a vector index.
    partition_by = ''
);

CREATE INDEX comments_idx ON comments
USING paradedb (
    id,
    post_id,
    post_uuid,
    comment_uuid,
    embedding vector_cosine_ops
) WITH (
    partition_by = ''
);
