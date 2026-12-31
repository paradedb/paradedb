\i common/common_setup.sql

CREATE TABLE sfw_docs (id int PRIMARY KEY, body text, color text);
INSERT INTO sfw_docs
SELECT id, 'database', CASE WHEN id <= 18000 THEN 'blue' END
FROM generate_series(1, 52000) id;
CREATE INDEX sfw_docs_idx ON sfw_docs USING paradedb (id, body, (color::pdb.literal));

\set VERBOSITY default
\pset null 'NULL'
BEGIN;
SET LOCAL paradedb.planner_warnings = 'warning';
SET LOCAL enable_bitmapscan = off;
SET LOCAL work_mem = '64kB';
SET LOCAL paradedb.enable_custom_scan = off;
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 52000) ORDER BY id;
SET LOCAL paradedb.enable_custom_scan = on;
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 52000) ORDER BY id;

SET LOCAL enable_indexscan = on;
-- The constant search must not hide the warning for the nullable field.
SELECT id, body @@@ pdb.all() AS all_rows, color ||| 'red' AS matched
FROM sfw_docs WHERE id IN (1, 52000) ORDER BY id;

-- Each set gets its own `work_mem` budget, so the larger set determines the estimate.
PREPARE sfw_filter AS
SELECT id, color ||| 'blue' AS matched FROM sfw_docs WHERE id IN (1, 52000) ORDER BY id;
EXECUTE sfw_filter;
SET LOCAL work_mem = '2MB';

-- The aggregate warning must not suppress the filter warning on the cached plan.
SET LOCAL paradedb.enable_aggregate_custom_scan = on;
SELECT body, count(*) FROM sfw_docs WHERE body ||| 'database' GROUP BY body;
EXECUTE sfw_filter;
DEALLOCATE sfw_filter;

-- The primary key scan can return rows outside the partial index.
DROP INDEX sfw_docs_idx;
CREATE INDEX "sfw ""idx""" ON sfw_docs USING paradedb (id, body) WHERE color IS NOT NULL;
SET LOCAL enable_seqscan = off;
SET LOCAL paradedb.planner_warnings = 'error';
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 52000) ORDER BY id;
ROLLBACK;
\pset null ''
\set VERBOSITY terse

DROP TABLE sfw_docs;
\i common/common_cleanup.sql
