\set ECHO none
CREATE TABLE toast_no_progress (id int PRIMARY KEY, message text)
    WITH (autovacuum_enabled = false, toast.autovacuum_enabled = false);
ALTER TABLE toast_no_progress ALTER COLUMN message SET STORAGE EXTERNAL;
CREATE INDEX toast_no_progress_idx ON toast_no_progress USING paradedb (id, message)
    WITH (mutable_segment_rows = 1, target_segment_count = 1,
          layer_sizes = '0', background_layer_sizes = '0');
-- Consolidating multiple deferred inputs still makes progress.
SELECT format('INSERT INTO toast_no_progress VALUES (%s, %L)', id,
              'token ' || repeat(md5(id::text), 1000))
FROM generate_series(1, 6) id \gexec
SELECT dblink_connect('toast_snapshot', :'snapshot_connection') \gset
SELECT dblink_exec('toast_snapshot', 'BEGIN ISOLATION LEVEL REPEATABLE READ') \gset
SELECT * FROM dblink('toast_snapshot', 'SELECT txid_current() IS NOT NULL') AS snapshot(held bool);
DELETE FROM toast_no_progress;
ALTER INDEX toast_no_progress_idx SET (mutable_segment_rows = 0, layer_sizes = '100mb');
SELECT format('INSERT INTO toast_no_progress VALUES (%s, %L)', id, 'token newest')
FROM generate_series(7, :target + 8) id \gexec
SELECT count(*) AS mutable_segments, sum(num_docs)::bigint AS deferred_ctids
FROM paradedb.index_info('toast_no_progress_idx') WHERE mutable;
SELECT array_agg(segno ORDER BY segno)::text AS deferred_segments
FROM paradedb.index_info('toast_no_progress_idx') WHERE mutable \gset

-- An immutable merge proves the background worker got past its deferred mutable candidate.
ALTER INDEX toast_no_progress_idx SET (layer_sizes = '0');
SELECT format('INSERT INTO toast_no_progress VALUES (%s, %L)', id, 'token newest')
FROM generate_series(:target + 9, 5 * :target + 16) id \gexec
CREATE TEMP TABLE toast_no_progress_before AS
SELECT count(*) AS immutable_segments FROM paradedb.index_info('toast_no_progress_idx') WHERE NOT mutable;
SELECT format('ALTER INDEX toast_no_progress_idx SET (background_layer_sizes = %L)',
              max(byte_size)::bigint || ' bytes')
FROM paradedb.index_info('toast_no_progress_idx') WHERE NOT mutable \gexec
INSERT INTO toast_no_progress VALUES (5 * :target + 17, 'token newest');
DO $$
DECLARE
    deadline timestamptz := clock_timestamp() + interval '30 seconds';
    poll_interval constant double precision := 0.01;
BEGIN
    LOOP
        PERFORM pg_stat_clear_snapshot();
        EXIT WHEN (SELECT count(*) FROM paradedb.index_info('toast_no_progress_idx') WHERE NOT mutable)
                       < (SELECT immutable_segments FROM toast_no_progress_before)
                  AND NOT EXISTS (
                      SELECT FROM pg_stat_activity
                      WHERE backend_type = 'background merger for public.toast_no_progress_idx'
                        AND datname = current_database());
        IF clock_timestamp() > deadline THEN
            RAISE EXCEPTION 'background merge did not finish';
        END IF;
        PERFORM pg_sleep(poll_interval);
    END LOOP;
END
$$;
SELECT count(*) AS mutable_segments, sum(num_docs)::bigint AS deferred_ctids,
       array_agg(segno ORDER BY segno) = :'deferred_segments'::text[] AS unchanged_segments
FROM paradedb.index_info('toast_no_progress_idx') WHERE mutable;
SELECT ARRAY(SELECT id FROM toast_no_progress WHERE message ||| 'token' ORDER BY id)
       = ARRAY(SELECT generate_series(7, 5 * :target + 17)) AS current_rows;
SELECT * FROM dblink('toast_snapshot',
    $$SELECT id FROM toast_no_progress WHERE message ||| 'token' ORDER BY id$$) AS old_rows(id int)
ORDER BY id;
SELECT dblink_exec('toast_snapshot', 'ROLLBACK') \gset
SELECT dblink_disconnect('toast_snapshot') \gset
VACUUM toast_no_progress;
SELECT count(*) AS mutable_segments FROM paradedb.index_info('toast_no_progress_idx') WHERE mutable;
SELECT ARRAY(SELECT id FROM toast_no_progress WHERE message ||| 'token' ORDER BY id)
       = ARRAY(SELECT generate_series(7, 5 * :target + 17)) AS current_rows;
DROP TABLE toast_no_progress_before;
DROP TABLE toast_no_progress;
\set ECHO all
