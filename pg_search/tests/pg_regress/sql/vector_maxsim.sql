-- The same group limit applies to comments alone and to comments from eligible posts.
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;
SET max_parallel_workers_per_gather = 0;
SET paradedb.auto_set_vacuum_index_cleanup = off;
SET paradedb.enable_join_custom_scan = on;
\pset format unaligned

CREATE TABLE maxsim_users (id integer PRIMARY KEY, about_me text);
CREATE TABLE maxsim_posts (id integer PRIMARY KEY, owner_user_id integer, body text);
CREATE TABLE maxsim_comments (id integer PRIMARY KEY, post_id integer, embedding vector(3));
INSERT INTO maxsim_users VALUES (1, 'code developer'), (2, 'gardening');
INSERT INTO maxsim_posts VALUES (10, 1, 'code'), (20, 1, 'developer'), (30, 1, 'gardening'), (40, 2, 'code');
INSERT INTO maxsim_comments VALUES (1, 10, '[0,1,0]'), (2, 10, '[1,0,0]'), (3, 20, '[0,1,0]'),
    (4, 30, '[1,0,0]'), (5, 40, '[1,0,0]'), (6, NULL, '[1,0,0]'), (7, 60, NULL);
CREATE INDEX maxsim_users_idx ON maxsim_users USING paradedb (id, (about_me::pdb.unicode_words('columnar=true')));
CREATE INDEX maxsim_posts_idx ON maxsim_posts USING paradedb (id, owner_user_id, (body::pdb.unicode_words('columnar=true')));
CREATE INDEX maxsim_comments_idx ON maxsim_comments USING paradedb (id, post_id, embedding vector_cosine_ops);
ANALYZE maxsim_users;
ANALYZE maxsim_posts;
ANALYZE maxsim_comments;

\set plain 'SELECT post_id, MIN(embedding <=> \'[1,0,0]\'::vector) AS distance FROM maxsim_comments WHERE post_id IS NOT NULL AND embedding IS NOT NULL GROUP BY post_id ORDER BY distance, post_id LIMIT 2'
\set joined 'SELECT c.post_id, MIN(c.embedding <=> \'[1,0,0]\'::vector) AS distance FROM maxsim_comments c JOIN maxsim_posts p ON c.post_id = p.id JOIN maxsim_users u ON p.owner_user_id = u.id WHERE c.embedding IS NOT NULL AND p.body ||| \'code developer\' AND u.about_me ||| \'code developer\' GROUP BY c.post_id ORDER BY distance, c.post_id LIMIT 2'

SELECT bool_or(line LIKE '%ParadeDB Aggregate Scan%')
       AND bool_or(line LIKE '%Backend: MaxSim%') AS pushed_down,
       bool_or(line LIKE '%Group Limit: 2%') AS group_limit
FROM explain_redact_oid(:'plain') AS line;
:plain;

SELECT bool_or(line LIKE '%ParadeDB Aggregate Scan%')
       AND bool_or(line LIKE '%Backend: MaxSim%') AS pushed_down,
       bool_or(line LIKE '%Eligible groups from join%') AS join_filter,
       bool_or(line LIKE '%Tantivy Query:%"field":"body"%') AS post_filter,
       bool_or(line LIKE '%Tantivy Query:%"field":"about_me"%') AS user_filter
FROM explain_redact_oid(:'joined') AS line;
:joined;

DELETE FROM maxsim_comments WHERE id = 2;
:joined;

DROP TABLE maxsim_comments, maxsim_posts, maxsim_users;
