-- Create the two tables of the Stack Overflow vector dataset. Their rows are the rows of the
-- `stackoverflow` dataset, with an embedding.

CREATE EXTENSION IF NOT EXISTS pg_search;

DROP TABLE IF EXISTS stackoverflow_posts CASCADE;
DROP TABLE IF EXISTS comments CASCADE;

CREATE TABLE stackoverflow_posts (
    id INTEGER PRIMARY KEY,
    title VARCHAR,
    body TEXT,
    accepted_answer_id INTEGER,
    answer_count INTEGER,
    comment_count INTEGER,
    community_owned_date TIMESTAMP,
    creation_date TIMESTAMP,
    favorite_count INTEGER,
    last_activity_date TIMESTAMP,
    last_edit_date TIMESTAMP,
    last_editor_display_name VARCHAR,
    last_editor_user_id INTEGER,
    owner_display_name VARCHAR,
    owner_user_id INTEGER,
    parent_id INTEGER,
    post_type_id SMALLINT,
    score INTEGER,
    tags VARCHAR,
    view_count INTEGER,
    -- Embedding of the title and the body. See benchmarks/stackoverflow/README.md.
    embedding pdb.vector(1024),
    -- Deterministic full-entropy UUID join key mirroring id.
    post_uuid UUID GENERATED ALWAYS AS (md5('post-' || id::text)::uuid) STORED
);

CREATE TABLE comments (
    id INTEGER PRIMARY KEY,
    text TEXT,
    creation_date TIMESTAMP,
    post_id INTEGER,
    user_id INTEGER,
    user_display_name VARCHAR,
    score INTEGER,
    -- Embedding of the text.
    embedding pdb.vector(1024),
    -- Deterministic full-entropy UUID join key mirroring post_id.
    post_uuid UUID GENERATED ALWAYS AS (md5('post-' || post_id::text)::uuid) STORED,
    -- Deterministic full-entropy UUID key mirroring id.
    comment_uuid UUID GENERATED ALWAYS AS (md5('comment-' || id::text)::uuid) STORED
);
