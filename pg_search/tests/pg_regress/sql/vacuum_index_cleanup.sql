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

-- An explicit value is the user's choice, also under the `bm25` name of the access method.
CREATE TABLE vic_explicit (id int, body text) WITH (vacuum_index_cleanup = auto);
CREATE INDEX vic_explicit_idx ON vic_explicit USING bm25 (id, body);
SELECT reloptions FROM pg_class WHERE relname = 'vic_explicit';

-- A materialized view stores rows too.
CREATE MATERIALIZED VIEW vic_matview AS SELECT id, body FROM vic_explicit;
CREATE INDEX vic_matview_idx ON vic_matview USING paradedb (id, body);
SELECT reloptions FROM pg_class WHERE relname = 'vic_matview';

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

-- Names that need quotes.
CREATE SCHEMA "Vic Schema";
CREATE TABLE "Vic Schema"."Vic ""Table""" (id int, body text);
SET client_min_messages = notice;
CREATE INDEX ON "Vic Schema"."Vic ""Table""" USING paradedb (id, body);
SET client_min_messages = warning;
SELECT reloptions FROM pg_class WHERE relnamespace = '"Vic Schema"'::regnamespace AND relkind = 'r';

-- No event trigger fires for the ALTER TABLE of the hook. Such a trigger could change what the
-- rest of the statement does, here the table that the name finds.
CREATE TABLE vic_trigger_log (tag text, object text);
CREATE FUNCTION vic_log_alter() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO vic_trigger_log
    SELECT command_tag, object_identity FROM pg_event_trigger_ddl_commands();
    PERFORM set_config('search_path', '"Vic Schema"', true);
END
$$;
CREATE EVENT TRIGGER vic_log_alter ON ddl_command_end WHEN TAG IN ('ALTER TABLE')
    EXECUTE FUNCTION vic_log_alter();
CREATE TABLE vic_trigger (id int, body text);
CREATE TABLE "Vic Schema".vic_trigger (id int, body text);
CREATE INDEX vic_trigger_idx ON vic_trigger USING paradedb (id, body);
DROP EVENT TRIGGER vic_log_alter;
SELECT * FROM vic_trigger_log;
SELECT c.relnamespace::regnamespace, c.reloptions, i.indexrelid IS NOT NULL AS has_index
FROM pg_class c LEFT JOIN pg_index i ON i.indrelid = c.oid
WHERE c.relname = 'vic_trigger' ORDER BY c.relnamespace::regnamespace::text;

-- The hook and Postgres find the same table for a name, also when an event trigger of the
-- statement changes the search path.
CREATE FUNCTION vic_move_path() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM set_config('search_path', '"Vic Schema"', true);
END
$$;
CREATE TABLE vic_moved (id int, body text);
CREATE TABLE "Vic Schema".vic_moved (id int, body text);
CREATE EVENT TRIGGER vic_move_path ON ddl_command_start WHEN TAG IN ('CREATE INDEX')
    EXECUTE FUNCTION vic_move_path();
CREATE INDEX vic_moved_idx ON vic_moved USING paradedb (id, body);
DROP EVENT TRIGGER vic_move_path;
CREATE TABLE vic_moved_parts (id int, body text) PARTITION BY RANGE (id);
CREATE INDEX vic_moved_parts_idx ON vic_moved_parts USING paradedb (id, body);
CREATE TABLE vic_moved_1 (id int, body text);
CREATE TABLE "Vic Schema".vic_moved_1 (id int, body text);
CREATE INDEX ON "Vic Schema".vic_moved_1 USING paradedb (id, body);
ALTER TABLE "Vic Schema".vic_moved_1 RESET (vacuum_index_cleanup);
CREATE TABLE "Vic Schema".vic_moved_2 (id int, body text);
CREATE INDEX ON "Vic Schema".vic_moved_2 USING paradedb (id, body);
ALTER TABLE "Vic Schema".vic_moved_2 RESET (vacuum_index_cleanup);
CREATE EVENT TRIGGER vic_move_path ON ddl_command_end WHEN TAG IN ('ALTER TABLE', 'CREATE TABLE')
    EXECUTE FUNCTION vic_move_path();
ALTER TABLE vic_moved_parts ATTACH PARTITION vic_moved_1 FOR VALUES FROM (0) TO (100);
DO $$ BEGIN
    CREATE TABLE vic_moved_2 PARTITION OF vic_moved_parts FOR VALUES FROM (100) TO (200);
END $$;
DROP EVENT TRIGGER vic_move_path;
-- The trigger makes IF NOT EXISTS find the name taken, so no table changes.
CREATE TABLE "Vic Schema".vic_moved_3 (id int, body text);
CREATE INDEX ON "Vic Schema".vic_moved_3 USING paradedb (id, body);
ALTER TABLE "Vic Schema".vic_moved_3 RESET (vacuum_index_cleanup);
CREATE EVENT TRIGGER vic_move_path ON ddl_command_start WHEN TAG IN ('CREATE TABLE')
    EXECUTE FUNCTION vic_move_path();
CREATE TABLE IF NOT EXISTS vic_moved_3 PARTITION OF vic_moved_parts
    FOR VALUES FROM (200) TO (300);
DROP EVENT TRIGGER vic_move_path;
SELECT c.relnamespace::regnamespace, c.relname, c.relispartition, c.reloptions,
    (SELECT count(*) FROM pg_index i WHERE i.indrelid = c.oid) AS indexes
FROM pg_class c WHERE c.relname LIKE 'vic\_moved%' AND c.relkind = 'r'
ORDER BY c.relname, c.relnamespace::regnamespace::text;

-- A role that does not own the table gets the error of CREATE INDEX, and no notice before it.
CREATE TABLE vic_owned (id int, body text);
BEGIN;
SET LOCAL client_min_messages = notice;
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
-- IF NOT EXISTS changes nothing when the partition exists.
ALTER TABLE vic_parts_4 RESET (vacuum_index_cleanup);
CREATE TABLE IF NOT EXISTS vic_parts_4 PARTITION OF vic_parts FOR VALUES FROM (300) TO (400);
-- IF NOT EXISTS creates the partition when the name is taken only in another schema.
CREATE VIEW "Vic Schema".vic_parts_7 AS SELECT 1 AS id;
SET search_path = public, "Vic Schema";
CREATE TABLE IF NOT EXISTS vic_parts_7 PARTITION OF vic_parts FOR VALUES FROM (600) TO (700);
RESET search_path;
-- From PL/pgSQL, with a temporary table of the same name earlier in the search path.
CREATE TEMP TABLE vic_parts_8 (id int, body text);
DO $$ BEGIN
    CREATE TABLE vic_parts_8 PARTITION OF vic_parts FOR VALUES FROM (700) TO (800);
END $$;
DROP TABLE pg_temp.vic_parts_8;
CREATE TABLE vic_parts_5 (id int, body text);
ALTER TABLE vic_parts ATTACH PARTITION vic_parts_5 FOR VALUES FROM (400) TO (500);
-- ATTACH PARTITION accepts a table with pending trigger events, and ALTER TABLE SET does not.
CREATE TABLE vic_ref (id int PRIMARY KEY);
INSERT INTO vic_ref VALUES (850);
CREATE TABLE vic_parts_9 (id int REFERENCES vic_ref DEFERRABLE INITIALLY DEFERRED, body text);
BEGIN;
INSERT INTO vic_parts_9 VALUES (850, 'row');
ALTER TABLE vic_parts ATTACH PARTITION vic_parts_9 FOR VALUES FROM (800) TO (900);
COMMIT;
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

DROP MATERIALIZED VIEW vic_matview;
DROP TABLE vic_bypass, vic_cleanup, vic_explicit, vic_moved, vic_moved_parts, vic_other, vic_owned,
    vic_parts, vic_plain, vic_ref, vic_trigger, vic_trigger_log;
DROP FUNCTION vic_wait_for_snapshots(), vic_log_alter(), vic_move_path();
DROP SCHEMA "Vic Schema" CASCADE;
