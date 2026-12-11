-- ParadeDB setup: Create table for BM25 search
CREATE EXTENSION IF NOT EXISTS pg_search;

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
    descendants INTEGER
);
