CREATE EXTENSION IF NOT EXISTS pg_search;
\pset format unaligned
CREATE TABLE hot_people (id int PRIMARY KEY, name text);
INSERT INTO hot_people VALUES (1, 'Alice'), (2, 'Cara'), (3, 'Dan'), (4, 'Eve');

-- The serial build skips the version updated earlier in this transaction.
BEGIN ISOLATION LEVEL READ COMMITTED;
UPDATE hot_people SET name = 'Bob' WHERE id = 1;
CREATE INDEX hot_people_idx ON hot_people USING paradedb (id, name);
SELECT indcheckxmin FROM pg_index WHERE indexrelid = 'hot_people_idx'::regclass;
SELECT id FROM hot_people WHERE name ||| 'Bob';
ROLLBACK;

-- Keep an old snapshot and an assigned XID so the next session's xmin stays low.
BEGIN ISOLATION LEVEL REPEATABLE READ;
SELECT pg_current_xact_id() AS reader_xid \gset

-- Only workers scan the heap. The leader must forward their broken HOT chain flag.
\setenv PGDATABASE :DBNAME
\setenv PGOPTIONS '-c client_min_messages=error -c parallel_leader_participation=off -c max_parallel_maintenance_workers=2'
\! psql -Xq -v ON_ERROR_STOP=1 -c "UPDATE hot_people SET name = 'Bob' WHERE id = 1" -c "CREATE INDEX hot_people_idx ON hot_people USING paradedb (id, name) WITH (partition_by = 'id', target_segment_count = 2)"

-- A fresh snapshot sees the build even while the old transaction is open.
\! psql -XAtq -v ON_ERROR_STOP=1 -c "SELECT indcheckxmin FROM pg_index WHERE indexrelid = 'hot_people_idx'::regclass" -c "SELECT id FROM hot_people WHERE name ||| 'Bob'"

-- The old snapshot still sees Alice. The new index cannot answer this search.
SELECT name FROM hot_people WHERE id = 1;
SELECT id FROM hot_people WHERE name ||| 'Alice';
ROLLBACK;
DROP TABLE hot_people;
