\i common/common_setup.sql

-- VACUUM skips index vacuuming when fewer than 2% of the heap pages have dead items, unless the
-- table has vacuum_index_cleanup = on. CREATE INDEX sets the option for a ParadeDB index.

-- VACUUM can't remove a deleted row while another backend holds a snapshot that predates the
-- delete. A background merger left by an earlier test keeps one for its whole merge.
CREATE FUNCTION vic_wait_for_snapshots() RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    deadline timestamptz := clock_timestamp() + interval '2 minutes';
    holders text;
BEGIN
    LOOP
        PERFORM pg_stat_clear_snapshot();
        SELECT string_agg(format('%s (%s)', pid, coalesce(backend_type, '?')), ', ' ORDER BY pid)
        INTO holders
        FROM pg_stat_activity
        WHERE pid <> pg_backend_pid()
          AND backend_xmin IS NOT NULL
          AND (datname = current_database() OR datname IS NULL);
        EXIT WHEN holders IS NULL;
        IF clock_timestamp() > deadline THEN
            RAISE WARNING 'still holding a snapshot: %', holders;
            EXIT;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
END
$$;

-- Without the option, a one-row delete leaves its page not all-visible and its document in the
-- index.
SET paradedb.auto_set_vacuum_index_cleanup = off;
CREATE TABLE vic_bypass (id int PRIMARY KEY, body text) WITH (autovacuum_enabled = false);
INSERT INTO vic_bypass SELECT i, 'row ' || i FROM generate_series(1, 20000) i;
CREATE INDEX vic_bypass_idx ON vic_bypass USING paradedb (id, body);
SELECT reloptions FROM pg_class WHERE relname = 'vic_bypass';
VACUUM vic_bypass;
DELETE FROM vic_bypass WHERE id = 5;
SELECT vic_wait_for_snapshots();
VACUUM vic_bypass;
SELECT relallvisible = relpages AS all_visible FROM pg_class WHERE relname = 'vic_bypass';
SELECT sum(num_deleted) AS deleted_docs FROM paradedb.index_info('vic_bypass_idx');
RESET paradedb.auto_set_vacuum_index_cleanup;

-- With the option, the same VACUUM cleans up the index and the page.
CREATE TABLE vic_cleanup (id int PRIMARY KEY, body text) WITH (autovacuum_enabled = false);
INSERT INTO vic_cleanup SELECT i, 'row ' || i FROM generate_series(1, 20000) i;
SET client_min_messages = notice;
CREATE INDEX vic_cleanup_idx ON vic_cleanup USING paradedb (id, body);
SET client_min_messages = warning;
SELECT reloptions FROM pg_class WHERE relname = 'vic_cleanup';
VACUUM vic_cleanup;
DELETE FROM vic_cleanup WHERE id = 5;
SELECT vic_wait_for_snapshots();
VACUUM vic_cleanup;
SELECT relallvisible = relpages AS all_visible FROM pg_class WHERE relname = 'vic_cleanup';
SELECT sum(num_deleted) AS deleted_docs FROM paradedb.index_info('vic_cleanup_idx');
EXPLAIN (COSTS OFF, VERBOSE, TIMING OFF)
SELECT id FROM vic_cleanup WHERE body @@@ '5 6' ORDER BY id;
SELECT id FROM vic_cleanup WHERE body @@@ '5 6' ORDER BY id;

-- An explicit value is the user's choice, also under the `bm25` name of the access method.
CREATE TABLE vic_explicit (id int, body text) WITH (vacuum_index_cleanup = auto);
CREATE INDEX vic_explicit_idx ON vic_explicit USING bm25 (id, body);
SELECT reloptions FROM pg_class WHERE relname = 'vic_explicit';

-- A statement that builds no ParadeDB index does not change the table.
CREATE TABLE vic_other (id int, body text) WITH (fillfactor = 90);
CREATE INDEX vic_other_btree ON vic_other (id);
CREATE INDEX IF NOT EXISTS vic_other_btree ON vic_other USING paradedb (id, body);
SELECT reloptions FROM pg_class WHERE relname = 'vic_other';

-- The option rolls back with the index.
BEGIN;
CREATE INDEX vic_other_idx ON vic_other USING paradedb (id, body);
SELECT reloptions FROM pg_class WHERE relname = 'vic_other';
ROLLBACK;
SELECT reloptions FROM pg_class WHERE relname = 'vic_other';

-- CREATE INDEX CONCURRENTLY sets it too. A later REINDEX does not undo a reset.
CREATE INDEX CONCURRENTLY vic_other_idx ON vic_other USING paradedb (id, body);
SELECT reloptions FROM pg_class WHERE relname = 'vic_other';
ALTER TABLE vic_other RESET (vacuum_index_cleanup);
REINDEX INDEX vic_other_idx;
SELECT reloptions FROM pg_class WHERE relname = 'vic_other';

-- CREATE INDEX CONCURRENTLY commits before it builds, so the option stays when the build fails.
CREATE TABLE vic_failed (id int, body text, n int);
CREATE INDEX CONCURRENTLY vic_failed_idx ON vic_failed USING paradedb (id, body, (1 / n));
SELECT reloptions FROM pg_class WHERE relname = 'vic_failed';

-- Names that need quotes.
CREATE SCHEMA "Vic Schema";
CREATE TABLE "Vic Schema"."Vic ""Table""" (id int, body text);
SET client_min_messages = notice;
CREATE INDEX ON "Vic Schema"."Vic ""Table""" USING paradedb (id, body);
SET client_min_messages = warning;
SELECT reloptions FROM pg_class WHERE relnamespace = '"Vic Schema"'::regnamespace AND relkind = 'r';

-- A role that does not own the table gets the error of CREATE INDEX and changes nothing.
CREATE TABLE vic_owned (id int, body text);
BEGIN;
CREATE ROLE vic_not_owner NOSUPERUSER;
SET ROLE vic_not_owner;
SAVEPOINT vic_denied;
CREATE INDEX vic_owned_idx ON vic_owned USING paradedb (id, body);
ROLLBACK TO SAVEPOINT vic_denied;
RESET ROLE;
SELECT reloptions FROM pg_class WHERE relname = 'vic_owned';
ROLLBACK;

-- A partitioned table has no storage options, so the leaf partitions get the option. That
-- includes the partitions that are created or attached after the index.
CREATE TABLE vic_parts (id int, body text) PARTITION BY RANGE (id);
CREATE TABLE vic_parts_1 PARTITION OF vic_parts FOR VALUES FROM (0) TO (100);
CREATE TABLE vic_parts_2 PARTITION OF vic_parts FOR VALUES FROM (100) TO (200)
    WITH (vacuum_index_cleanup = off);
CREATE TABLE vic_parts_3 PARTITION OF vic_parts FOR VALUES FROM (200) TO (300)
    PARTITION BY RANGE (id);
CREATE TABLE vic_parts_3a PARTITION OF vic_parts_3 FOR VALUES FROM (200) TO (250);
-- ONLY builds no index on a partition.
CREATE INDEX vic_parts_only_idx ON ONLY vic_parts USING paradedb (id, body);
SELECT relname, reloptions FROM pg_class
WHERE relname LIKE 'vic\_parts%' AND relkind IN ('r', 'p') ORDER BY relname;
DROP INDEX vic_parts_only_idx;

SET client_min_messages = notice;
CREATE INDEX vic_parts_idx ON vic_parts USING paradedb (id, body);
CREATE TABLE vic_parts_3b PARTITION OF vic_parts_3 FOR VALUES FROM (250) TO (300);
CREATE TABLE vic_parts_4 PARTITION OF vic_parts FOR VALUES FROM (300) TO (400);
CREATE TABLE IF NOT EXISTS vic_parts_4 PARTITION OF vic_parts FOR VALUES FROM (300) TO (400);
-- IF NOT EXISTS creates the partition when the name is taken only in another schema.
CREATE VIEW "Vic Schema".vic_parts_7 AS SELECT 1 AS id;
SET search_path = public, "Vic Schema";
CREATE TABLE IF NOT EXISTS vic_parts_7 PARTITION OF vic_parts FOR VALUES FROM (600) TO (700);
RESET search_path;
CREATE TABLE vic_parts_5 (id int, body text);
ALTER TABLE vic_parts ATTACH PARTITION vic_parts_5 FOR VALUES FROM (400) TO (500);
SET paradedb.auto_set_vacuum_index_cleanup = off;
CREATE TABLE vic_parts_6 PARTITION OF vic_parts FOR VALUES FROM (500) TO (600);
RESET paradedb.auto_set_vacuum_index_cleanup;
SET client_min_messages = warning;
SELECT relname, reloptions FROM pg_class
WHERE relname LIKE 'vic\_parts%' AND relkind IN ('r', 'p') ORDER BY relname;

-- A new partition of a table that has no ParadeDB index does not get the option.
CREATE TABLE vic_plain (id int) PARTITION BY RANGE (id);
CREATE TABLE vic_plain_1 PARTITION OF vic_plain FOR VALUES FROM (0) TO (100);
SELECT reloptions FROM pg_class WHERE relname = 'vic_plain_1';

DROP TABLE vic_bypass, vic_cleanup, vic_explicit, vic_other, vic_failed, vic_owned, vic_parts,
    vic_plain;
DROP FUNCTION vic_wait_for_snapshots();
DROP SCHEMA "Vic Schema" CASCADE;
