-- Vector layout without a partition key on any table.

CREATE INDEX stackoverflow_posts_idx ON stackoverflow_posts
USING paradedb (
    id,
    (title::pdb.unicode_words),
    post_type_id,
    score,
    creation_date,
    view_count,
    owner_user_id,
    owner_user_uuid,
    post_uuid,
    embedding vector_cosine_ops
) WITH (
    -- An empty value turns off the default partition key of a vector index.
    partition_by = ''
);

CREATE INDEX badges_idx ON badges
USING paradedb (
    id,
    (name::pdb.literal),
    user_id,
    user_uuid,
    class
);

CREATE INDEX comments_idx ON comments
USING paradedb (
    id,
    post_id,
    post_uuid,
    score,
    (text::pdb.unicode_words),
    creation_date,
    embedding vector_cosine_ops
) WITH (
    partition_by = ''
);

CREATE INDEX users_idx ON users
USING paradedb (
    id,
    user_uuid,
    (about_me::pdb.unicode_words),
    reputation
);
