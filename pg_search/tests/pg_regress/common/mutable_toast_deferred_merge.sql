\set ECHO none
CREATE TABLE toast_merge (id int PRIMARY KEY, message text)
    WITH (autovacuum_enabled = false, toast.autovacuum_enabled = false);
ALTER TABLE toast_merge ALTER COLUMN message SET STORAGE EXTERNAL;
CREATE INDEX toast_merge_idx ON toast_merge USING paradedb (id, message)
    WITH (mutable_segment_rows = 2, target_segment_count = 1,
          layer_sizes = '0', background_layer_sizes = '0');
INSERT INTO toast_merge
    SELECT i, 'token ' || repeat(md5(i::text), 1000) FROM generate_series(1, 2) i;
-- Three mutable segments trigger foreground merging once layers are enabled.
ALTER INDEX toast_merge_idx SET (mutable_segment_rows = 1);
INSERT INTO toast_merge VALUES (3, 'token third');
INSERT INTO toast_merge VALUES (4, 'token fourth');
INSERT INTO toast_merge VALUES (5, 'token fifth');
INSERT INTO toast_merge VALUES (6, 'token sixth');
SELECT reltoastrelid::regclass::text AS toast_relation FROM pg_class
WHERE oid = 'toast_merge'::regclass \gset
SELECT dblink_connect('toast_snapshot', :'snapshot_connection') \gset
SELECT dblink_exec('toast_snapshot', format('SET paradedb.enable_mutable_segment_cache = %s',
                                         current_setting('paradedb.enable_mutable_segment_cache'))) \gset
SELECT dblink_exec('toast_snapshot', 'BEGIN ISOLATION LEVEL REPEATABLE READ') \gset
SELECT * FROM dblink('toast_snapshot', 'SELECT txid_current() IS NOT NULL') AS snapshot(held bool);
DELETE FROM toast_merge WHERE id = 1;
VACUUM :toast_relation;
\if :same_database
SELECT * FROM dblink('toast_snapshot',
    format('SELECT count(DISTINCT chunk_id) FROM %s', :'toast_relation')) AS toast_values(count bigint);
\else
SELECT count(DISTINCT chunk_id) FROM :toast_relation;
\endif
ALTER INDEX toast_merge_idx SET (mutable_segment_rows = 0, layer_sizes = '100mb');
SELECT format('INSERT INTO toast_merge VALUES (%s, %L)', id, 'token newest')
FROM generate_series(7, :target + 7) id \gexec
SELECT count(*) AS mutable_segments FROM paradedb.index_info('toast_merge_idx') WHERE mutable;
SELECT sum(num_docs)::bigint AS deferred_ctids
FROM paradedb.index_info('toast_merge_idx') WHERE mutable;
SELECT ARRAY(SELECT id FROM toast_merge WHERE message ||| 'token' ORDER BY id)
       = ARRAY(SELECT generate_series(2, :target + 7)) AS current_rows;
\if :same_database
SELECT * FROM dblink('toast_snapshot',
    $$SELECT id FROM toast_merge WHERE message ||| 'token' ORDER BY id$$) AS old_rows(id int)
ORDER BY id;
\endif
SELECT dblink_exec('toast_snapshot', 'ROLLBACK') \gset
SELECT dblink_disconnect('toast_snapshot') \gset
VACUUM toast_merge;
SELECT format('INSERT INTO toast_merge VALUES (%s, %L)', id, 'token newest')
FROM generate_series(:target + 8, 2 * :target + 8) id \gexec
SELECT count(*) AS mutable_segments FROM paradedb.index_info('toast_merge_idx') WHERE mutable;
SELECT ARRAY(SELECT id FROM toast_merge WHERE message ||| 'token' ORDER BY id)
       = ARRAY(SELECT generate_series(2, 2 * :target + 8)) AS current_rows;
DROP TABLE toast_merge;
\set ECHO all
