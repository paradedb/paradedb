SET client_min_messages = WARNING;
CREATE EXTENSION IF NOT EXISTS pg_search;

\pset format unaligned
CREATE TABLE heap_docs (id int PRIMARY KEY, body text, payload text) USING paradedb_heap;
ALTER TABLE heap_docs ALTER COLUMN payload SET STORAGE EXTERNAL;
COPY heap_docs (id, body) FROM STDIN;
1	apple
2	banana
3	cherry
\.
UPDATE heap_docs SET payload = repeat('x', 96000) WHERE id = 1;
VACUUM ANALYZE heap_docs;

SELECT a.amname AS table_am, p.pronamespace::regnamespace AS handler_schema, t.amname AS toast_am
FROM pg_class c JOIN pg_am a ON a.oid = c.relam
JOIN pg_proc p ON p.oid = a.amhandler
JOIN pg_class toast ON toast.oid = c.reltoastrelid JOIN pg_am t ON t.oid = toast.relam
WHERE c.oid = 'heap_docs'::regclass;

CREATE UNIQUE INDEX CONCURRENTLY heap_lower ON heap_docs (lower(body)) WHERE id > 0;
INSERT INTO heap_docs VALUES (4, 'APPLE') ON CONFLICT DO NOTHING;
SELECT id, payload = repeat('x', 96000) AS intact FROM heap_docs ORDER BY id;

CREATE INDEX heap_search ON heap_docs USING paradedb (id, body);
SELECT id FROM heap_docs WHERE body @@@ 'apple' ORDER BY id;

UPDATE heap_docs SET body = 'apple pie' WHERE id = 2;
DELETE FROM heap_docs WHERE id = 3;
REINDEX INDEX CONCURRENTLY heap_search;
SELECT id FROM heap_docs WHERE body @@@ 'apple' ORDER BY id;
DROP INDEX CONCURRENTLY heap_search;

INSERT INTO heap_docs VALUES (4, 'cherry');
CREATE INDEX CONCURRENTLY heap_search ON heap_docs USING paradedb (id, body);
SELECT id FROM heap_docs WHERE id @@@ pdb.all() ORDER BY id;
DROP TABLE heap_docs;
