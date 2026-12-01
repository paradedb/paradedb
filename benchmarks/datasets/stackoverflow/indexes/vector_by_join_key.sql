-- Vector layout with the partition keys of the `bm25` layout.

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
    -- Join keys: comments.post_id = id, users.id = owner_user_id.
    partition_by = 'id,owner_user_id',
    target_segment_count = 32
);

CREATE INDEX badges_idx ON badges
USING paradedb (
    id,
    (name::pdb.literal),
    user_id,
    user_uuid,
    class
) WITH (
    partition_by = 'user_id',
    target_segment_count = 32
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
    partition_by = 'post_id',
    target_segment_count = 32
);

CREATE INDEX users_idx ON users
USING paradedb (
    id,
    user_uuid,
    (about_me::pdb.unicode_words),
    reputation
) WITH (
    partition_by = 'id',
    target_segment_count = 32
);
