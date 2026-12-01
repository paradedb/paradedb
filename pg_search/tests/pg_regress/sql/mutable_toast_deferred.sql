\i common/common_setup.sql

-- Keep an older snapshot open while mutable merges and VACUUM inspect deleted TOAST rows.
CREATE EXTENSION dblink;
SET paradedb.enable_mutable_segment_cache = on;
SELECT greatest(current_setting('paradedb.global_target_segment_count')::int, 1) AS target \gset
SELECT format('host=%L port=%s dbname=%L user=%L',
              split_part(current_setting('unix_socket_directories'), ',', 1),
              current_setting('port'), current_database(), current_user) AS same_database_connection,
       format('host=%L port=%s dbname=postgres user=%L',
              split_part(current_setting('unix_socket_directories'), ',', 1),
              current_setting('port'), current_user) AS other_database_connection \gset

-- VACUUM removes fully dead CTIDs, indexes readable rows, and retains deferred CTIDs.
\set snapshot_connection :same_database_connection
\set defer_all false
\set mutable_segment_rows 100
\i common/mutable_toast_deferred_vacuum.sql
\set mutable_segment_rows 1
\i common/mutable_toast_deferred_vacuum.sql

-- Publishing only deferred CTIDs must also replace the originals, without duplicates.
\set defer_all true
\set mutable_segment_rows 100
\i common/mutable_toast_deferred_vacuum.sql
\set mutable_segment_rows 1
\i common/mutable_toast_deferred_vacuum.sql

-- A background retry must preserve the remaining deferred segment after consolidation.
\i common/mutable_toast_deferred_no_progress.sql

-- A snapshot in another database can outlive cleanup of this database's TOAST chunks.
\set snapshot_connection :other_database_connection
\set same_database false
\i common/mutable_toast_deferred_merge.sql

-- A snapshot in this database must still see the deleted row.
\set snapshot_connection :same_database_connection
\set same_database true
\i common/mutable_toast_deferred_merge.sql

SET paradedb.enable_mutable_segment_cache = off;
\set snapshot_connection :other_database_connection
\set same_database false
\i common/mutable_toast_deferred_merge.sql
\set snapshot_connection :same_database_connection
\set same_database true
\i common/mutable_toast_deferred_merge.sql

DROP EXTENSION dblink;
RESET paradedb.enable_mutable_segment_cache;
