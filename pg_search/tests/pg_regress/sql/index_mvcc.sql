SET client_min_messages = WARNING;
CREATE EXTENSION IF NOT EXISTS pg_search;
\pset format unaligned
CREATE TABLE mvcc_docs (id int PRIMARY KEY, body text, payload int) USING paradedb_heap
    WITH (autovacuum_enabled = false, fillfactor = 60);
INSERT INTO mvcc_docs SELECT i, 'apple', 0 FROM generate_series(1, 2000) i;
CREATE INDEX mvcc_search ON mvcc_docs USING paradedb (id, body)
    WITH (layer_sizes = '0', background_layer_sizes = '0');

-- A nested statement must see its caller's delete. Rolling back its own
-- page-sized batches leaves that delete intact.
BEGIN;
CREATE FUNCTION mvcc_nested_read() RETURNS bigint LANGUAGE plpgsql AS $$
BEGIN
    BEGIN
        DELETE FROM mvcc_docs WHERE id BETWEEN 2 AND 1000;
        RAISE EXCEPTION 'discard inner delete';
    EXCEPTION WHEN raise_exception THEN
        NULL;
    END;
    RETURN (SELECT count(*) FROM mvcc_docs WHERE id @@@ pdb.all());
END
$$;
DELETE FROM mvcc_docs WHERE id = 1 RETURNING mvcc_nested_read();
ROLLBACK;

-- A delete is visible to the next command, even inside a savepoint.
BEGIN;
WITH removed AS (DELETE FROM mvcc_docs WHERE id <= 100 RETURNING id)
SELECT count(*) FROM mvcc_docs WHERE id @@@ pdb.all();
SELECT count(*) FROM mvcc_docs WHERE id @@@ pdb.all();
SAVEPOINT discarded;
DELETE FROM mvcc_docs WHERE id <= 200;
SELECT count(*) FROM mvcc_docs WHERE id @@@ pdb.all();
ROLLBACK TO discarded;
SELECT count(*) FROM mvcc_docs WHERE id @@@ pdb.all();
SAVEPOINT kept;
DELETE FROM mvcc_docs WHERE id <= 150;
RELEASE kept;
COMMIT;
SELECT count(*) FROM mvcc_docs WHERE id @@@ pdb.all();

-- A HOT update followed by a value change or deletion retires the original root.
UPDATE mvcc_docs SET payload = 1 WHERE id BETWEEN 151 AND 200;
UPDATE mvcc_docs SET body = 'pear' WHERE id BETWEEN 151 AND 175;
DELETE FROM mvcc_docs WHERE id BETWEEN 176 AND 200;
INSERT INTO mvcc_docs VALUES (151, 'apple', 0) ON CONFLICT DO NOTHING;
VACUUM (INDEX_CLEANUP OFF, FREEZE) mvcc_docs;
SELECT count(*) FROM mvcc_docs WHERE body ||| 'apple';
SELECT count(*) FROM mvcc_docs WHERE body ||| 'pear';
SELECT id FROM mvcc_docs WHERE body ||| 'apple' ORDER BY id LIMIT 3;

-- New rows can reuse slots previously held by apple documents.
VACUUM (INDEX_CLEANUP ON) mvcc_docs;
INSERT INTO mvcc_docs SELECT i, 'plum', 0 FROM generate_series(1, 150) i;
SELECT count(*) FROM mvcc_docs WHERE body ||| 'apple';
SELECT count(*) FROM mvcc_docs WHERE body ||| 'plum';
SELECT count(*) FROM mvcc_docs WHERE id @@@ pdb.all();

REINDEX INDEX CONCURRENTLY mvcc_search;
DELETE FROM mvcc_docs WHERE id % 2 = 0;
VACUUM (INDEX_CLEANUP ON) mvcc_docs;
SELECT count(*) FROM mvcc_docs WHERE id @@@ pdb.all();
SELECT count(*) FROM mvcc_docs WHERE body ||| 'apple';
DROP TABLE mvcc_docs;
