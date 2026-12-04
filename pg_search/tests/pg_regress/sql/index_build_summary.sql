-- A build that takes at least paradedb.index_build_summary_min_duration ends with one
-- NOTICE. Its text carries timings, so only its SQLSTATE is shown.
CREATE EXTENSION IF NOT EXISTS pg_search;
SET client_min_messages TO notice;
\set VERBOSITY sqlstate

-- Without the option, the first CREATE INDEX also raises a NOTICE when it sets it.
CREATE TABLE build_summary (id bigint, body text) WITH (vacuum_index_cleanup = on);
INSERT INTO build_summary SELECT i, 'row ' || i FROM generate_series(1, 100) i;

-- The default, a minute, is longer than this build.
CREATE INDEX build_summary_idx ON build_summary USING paradedb (id, body);
DROP INDEX build_summary_idx;

-- 0 prints the summary for every build.
SET paradedb.index_build_summary_min_duration = 0;
CREATE INDEX build_summary_idx ON build_summary USING paradedb (id, body);
DROP INDEX build_summary_idx;

-- -1 prints it for none.
SET paradedb.index_build_summary_min_duration = -1;
CREATE INDEX build_summary_idx ON build_summary USING paradedb (id, body);

RESET paradedb.index_build_summary_min_duration;
\set VERBOSITY default
RESET client_min_messages;
DROP TABLE build_summary;
