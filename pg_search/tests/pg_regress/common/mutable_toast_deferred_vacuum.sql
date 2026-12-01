\set ECHO none
CREATE TABLE toast_vacuum (id int PRIMARY KEY, message text)
    WITH (autovacuum_enabled = false, toast.autovacuum_enabled = false);
ALTER TABLE toast_vacuum ALTER COLUMN message SET STORAGE EXTERNAL;
CREATE INDEX toast_vacuum_idx ON toast_vacuum USING paradedb (id, message)
    WITH (mutable_segment_rows = 100, layer_sizes = '0', background_layer_sizes = '0');
ALTER INDEX toast_vacuum_idx SET (mutable_segment_rows = :mutable_segment_rows);
INSERT INTO toast_vacuum VALUES (1, 'token ' || repeat(md5('1'), 1000));
INSERT INTO toast_vacuum VALUES (2, 'token ' || repeat(md5('2'), 1000));
INSERT INTO toast_vacuum VALUES (3, 'token ' || repeat(md5('3'), 1000));
INSERT INTO toast_vacuum VALUES (4, 'token ' || repeat(md5('4'), 1000));
DELETE FROM toast_vacuum WHERE id <= 2;
SELECT dblink_connect('toast_snapshot', :'snapshot_connection') \gset
SELECT dblink_exec('toast_snapshot', 'BEGIN ISOLATION LEVEL REPEATABLE READ') \gset
SELECT * FROM dblink('toast_snapshot', 'SELECT txid_current() IS NOT NULL') AS snapshot(held bool);
DELETE FROM toast_vacuum WHERE id = 3 OR (:'defer_all'::boolean AND id = 4);
VACUUM (INDEX_CLEANUP ON) toast_vacuum;
SELECT sum(num_docs)::bigint AS surviving_ctids FROM paradedb.index_info('toast_vacuum_idx');
SELECT coalesce(sum(num_docs) FILTER (WHERE mutable), 0)::bigint AS deferred_ctids,
       coalesce(sum(num_docs) FILTER (WHERE NOT mutable), 0)::bigint AS indexed_rows,
       bool_and(num_docs <= :mutable_segment_rows) FILTER (WHERE mutable) AS bounded
FROM paradedb.index_info('toast_vacuum_idx');
SELECT * FROM dblink('toast_snapshot',
    $$SELECT id FROM toast_vacuum WHERE message ||| 'token' ORDER BY id$$) AS old_rows(id int)
ORDER BY id;
INSERT INTO toast_vacuum VALUES (5, 'token newest');
SELECT id FROM toast_vacuum WHERE message ||| 'token' ORDER BY id;
SELECT dblink_exec('toast_snapshot', 'ROLLBACK') \gset
SELECT dblink_disconnect('toast_snapshot') \gset
VACUUM (INDEX_CLEANUP ON) toast_vacuum;
SELECT count(*) AS mutable_segments FROM paradedb.index_info('toast_vacuum_idx') WHERE mutable;
SELECT id FROM toast_vacuum WHERE message ||| 'token' ORDER BY id;
DROP TABLE toast_vacuum;
\set ECHO all
