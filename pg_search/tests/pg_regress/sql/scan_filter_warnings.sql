\i common/common_setup.sql

CREATE TABLE sfw_docs (
    id int PRIMARY KEY,
    body text,
    keep boolean NOT NULL DEFAULT true,
    padding text
) WITH (autovacuum_enabled = false);
INSERT INTO sfw_docs
SELECT id, 'database ' || id, true, repeat('x', 600)
FROM generate_series(1, 20000) id;
CREATE INDEX sfw_docs_idx ON sfw_docs USING paradedb (id, body);
VACUUM sfw_docs;

SET paradedb.planner_warnings = 'warning';
SET enable_bitmapscan = off;
SET work_mem = '64kB';
-- Each warning has a HINT.
\set VERBOSITY default

-- With custom scans off, the HINT turns them on. Then the query runs without a warning.
SET paradedb.enable_custom_scan = off;
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 20000) ORDER BY id;
SET paradedb.enable_custom_scan = on;
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 20000) ORDER BY id;
RESET paradedb.enable_custom_scan;

-- An OR across two tables runs the search in a Join Filter. A Join Scan warning would replace
-- this one, so the Join Scan is off.
SET paradedb.enable_join_custom_scan = off;
CREATE TABLE sfw_tags (id int PRIMARY KEY, doc_id int, tag text);
INSERT INTO sfw_tags SELECT id, id, 'tag ' || id FROM generate_series(1, 10) id;
CREATE INDEX sfw_tags_idx ON sfw_tags USING paradedb (id, tag);
SELECT explain_redact_oid($$
SELECT d.id FROM sfw_docs d JOIN sfw_tags t ON t.doc_id = d.id
WHERE d.body ||| '7' OR t.tag ||| '3' ORDER BY d.id$$);
SELECT d.id FROM sfw_docs d JOIN sfw_tags t ON t.doc_id = d.id
WHERE d.body ||| '7' OR t.tag ||| '3' ORDER BY d.id;

-- Above the partitions, the warning names the partitioned table and index.
CREATE TABLE sfw_parts (id int, body text) PARTITION BY RANGE (id);
CREATE TABLE sfw_parts_1 PARTITION OF sfw_parts FOR VALUES FROM (1) TO (6);
CREATE TABLE sfw_parts_2 PARTITION OF sfw_parts FOR VALUES FROM (6) TO (11);
INSERT INTO sfw_parts SELECT id, 'database ' || id FROM generate_series(1, 10) id;
CREATE INDEX sfw_parts_idx ON sfw_parts USING paradedb (id, body);
SELECT p.id FROM sfw_parts p JOIN sfw_tags t ON t.doc_id = p.id
WHERE p.body ||| '7' OR t.tag ||| '3' ORDER BY p.id;
DROP TABLE sfw_parts;
DROP TABLE sfw_tags;
RESET paradedb.enable_join_custom_scan;

-- The query does not imply the partial index predicate, so an index scan filters with the
-- search, and the set of rows that it matches spills.
DROP INDEX sfw_docs_idx;
CREATE INDEX sfw_docs_partial_idx ON sfw_docs USING paradedb (id, body) WHERE keep;
SET enable_seqscan = off;
SET enable_indexscan = on;
SELECT explain_redact_oid($$
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 20000) ORDER BY id$$);
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 20000) ORDER BY id;

-- With work_mem set as the spill HINT shows, the set stays in memory and only the scan warning is
-- left.
SET work_mem = '1MB';
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 20000) ORDER BY id;

-- In error mode, the first warning is an error.
SET paradedb.planner_warnings = 'error';
SELECT id FROM sfw_docs WHERE body ||| 'database' AND id IN (1, 20000) ORDER BY id;

RESET enable_seqscan;
RESET enable_indexscan;
RESET enable_bitmapscan;
RESET work_mem;
RESET paradedb.planner_warnings;
\set VERBOSITY terse
DROP TABLE sfw_docs;
\i common/common_cleanup.sql
