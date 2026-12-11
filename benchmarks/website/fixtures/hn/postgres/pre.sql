-- Stock Postgres FTS, best case: stored generated tsvector columns so
-- ranking never re-parses documents. This is the schema the pdb-vs-fts.js
-- benchmark queries against.
DROP TABLE IF EXISTS hn_items CASCADE;

CREATE TABLE hn_items (
    id BIGINT PRIMARY KEY,
    deleted BOOLEAN,
    type TEXT,
    by TEXT,
    time TIMESTAMPTZ,
    text TEXT,
    dead BOOLEAN,
    parent BIGINT,
    poll BIGINT,
    kids BIGINT[],
    url TEXT,
    score INTEGER,
    title TEXT,
    parts BIGINT[],
    descendants INTEGER,
    title_tsv tsvector GENERATED ALWAYS AS (to_tsvector('english', coalesce(title, ''))) STORED,
    text_tsv  tsvector GENERATED ALWAYS AS (to_tsvector('english', coalesce(text, ''))) STORED
);
