DROP TABLE IF EXISTS stackoverflow_schema_metadata CASCADE;
CREATE TABLE stackoverflow_schema_metadata ("name" TEXT PRIMARY KEY, "value" TEXT);
INSERT INTO stackoverflow_schema_metadata ("name", "value") VALUES
  ('comments-user-display-name-min',    (SELECT user_display_name FROM comments WHERE user_display_name IS NOT NULL ORDER BY user_display_name LIMIT 1)),
  ('comments-user-display-name-median', (SELECT user_display_name FROM comments WHERE user_display_name IS NOT NULL ORDER BY user_display_name OFFSET (SELECT COUNT(*) FILTER (WHERE user_display_name IS NOT NULL)/2 FROM comments) LIMIT 1)),
  ('comments-user-display-name-max',    (SELECT user_display_name FROM comments WHERE user_display_name IS NOT NULL ORDER BY user_display_name DESC LIMIT 1));

-- The synonym index of the synonyms_* queries. A ref without `pdb.expand` skips the block.
-- The harness splits a statement on ";" at a line end, so DO is on its own line and each line
-- inside the block ends in "--".
DO
$$ BEGIN
  IF to_regprocedure('pdb.expand(text, text)') IS NOT NULL AND to_regclass('bench_synonyms') IS NULL THEN --
    EXECUTE 'CREATE TABLE bench_synonyms (rule pdb.synonym_rule NOT NULL)'; --
    EXECUTE 'INSERT INTO bench_synonyms VALUES (''exception, failure, bug, crash, fault, problem, issue, fail, warning, mistake'')'; --
    EXECUTE 'CREATE INDEX bench_synonyms_idx ON bench_synonyms USING paradedb ((rule::pdb.unicode_words))'; --
  END IF; --
END $$;

-- Mirror the UNIQUE constraints on the generated UUID primary-key stand-ins from
-- create_tables.sql for existing S3 heap snapshots built before those constraints were added.
-- Naming each index `<table>_<col>_key` matches PostgreSQL's constraint index name so IF NOT EXISTS
-- stays a no-op once a fresh snapshot includes them.
-- TODO: Remove these redundant CREATE UNIQUE INDEX statements after new heap snapshots are generated.
CREATE UNIQUE INDEX IF NOT EXISTS stackoverflow_posts_post_uuid_key ON stackoverflow_posts (post_uuid);
CREATE UNIQUE INDEX IF NOT EXISTS comments_comment_uuid_key ON comments (comment_uuid);
CREATE UNIQUE INDEX IF NOT EXISTS users_user_uuid_key ON users (user_uuid);
