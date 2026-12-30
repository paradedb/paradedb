-- When Join Scan runs in a subquery, a CTE or a UNION branch.
--
-- Each needs its own LIMIT. The exception is a subquery that PostgreSQL plans for
-- a known number of rows, such as EXISTS.

CREATE EXTENSION IF NOT EXISTS pg_search;

SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_join_custom_scan = on;

DROP TABLE IF EXISTS jus_pages CASCADE;
DROP TABLE IF EXISTS jus_heads CASCADE;
DROP TABLE IF EXISTS jus_files CASCADE;

CREATE TABLE jus_files (id INTEGER PRIMARY KEY, group_id INTEGER, name TEXT);
CREATE TABLE jus_heads (id INTEGER PRIMARY KEY, file_id INTEGER, title TEXT);
CREATE TABLE jus_pages (id INTEGER PRIMARY KEY, file_id INTEGER, body TEXT);

INSERT INTO jus_files SELECT i, 1, 'doc ' || i FROM generate_series(1, 2000) i;
INSERT INTO jus_heads SELECT i, i, 'ledger ' || i FROM generate_series(1, 2000) i;
INSERT INTO jus_pages SELECT i, (i % 2000) + 1, 'ledger page ' || i FROM generate_series(1, 20000) i;

CREATE INDEX jus_files_bm25 ON jus_files USING paradedb (id, group_id, name);
CREATE INDEX jus_heads_bm25 ON jus_heads USING paradedb (id, file_id, title);
CREATE INDEX jus_pages_bm25 ON jus_pages USING paradedb (id, file_id, body);

ANALYZE jus_files, jus_heads, jus_pages;

-- =============================================================================
-- COUNT(*) reads every row of the UNION, so neither branch uses Join Scan.
-- =============================================================================
EXPLAIN (COSTS OFF)
SELECT count(*) FROM (
    SELECT h.file_id FROM jus_heads h JOIN jus_files f ON h.file_id = f.id
    WHERE h.title @@@ 'ledger' AND f.group_id @@@ '1'
    UNION
    SELECT p.file_id FROM jus_pages p JOIN jus_files f ON p.file_id = f.id
    WHERE p.body @@@ 'ledger' AND f.group_id @@@ '1'
) s;

-- The query completes with a small work_mem.
SET work_mem = '64kB';
SELECT count(*) FROM (
    SELECT h.file_id FROM jus_heads h JOIN jus_files f ON h.file_id = f.id
    WHERE h.title @@@ 'ledger' AND f.group_id @@@ '1'
    UNION
    SELECT p.file_id FROM jus_pages p JOIN jus_files f ON p.file_id = f.id
    WHERE p.body @@@ 'ledger' AND f.group_id @@@ '1'
) s;
RESET work_mem;

-- =============================================================================
-- PostgreSQL plans a MATERIALIZED CTE to return every row, so it doesn't use
-- Join Scan.
-- =============================================================================
EXPLAIN (COSTS OFF)
WITH j AS MATERIALIZED (
    SELECT p.file_id FROM jus_pages p JOIN jus_files f ON p.file_id = f.id
    WHERE p.body @@@ 'ledger' AND f.group_id @@@ '1'
)
SELECT count(*) FROM j;

WITH j AS MATERIALIZED (
    SELECT p.file_id FROM jus_pages p JOIN jus_files f ON p.file_id = f.id
    WHERE p.body @@@ 'ledger' AND f.group_id @@@ '1'
)
SELECT count(*) FROM j;

-- =============================================================================
-- A cursor can read every row. PostgreSQL plans it for a fraction of the rows
-- (cursor_tuple_fraction), which is only a cost hint, so neither branch uses Join
-- Scan.
-- =============================================================================
EXPLAIN (COSTS OFF)
DECLARE jus_cursor CURSOR FOR
SELECT h.file_id FROM jus_heads h JOIN jus_files f ON h.file_id = f.id
WHERE h.title @@@ 'ledger' AND f.group_id @@@ '1'
UNION ALL
SELECT p.file_id FROM jus_pages p JOIN jus_files f ON p.file_id = f.id
WHERE p.body @@@ 'ledger' AND f.group_id @@@ '1';

-- =============================================================================
-- A subquery with its own LIMIT uses Join Scan.
-- =============================================================================
EXPLAIN (COSTS OFF)
SELECT count(*) FROM (
    SELECT p.id FROM jus_pages p JOIN jus_files f ON p.file_id = f.id
    WHERE p.body @@@ 'ledger' AND f.group_id @@@ '1'
    ORDER BY p.id LIMIT 10
) s;

SELECT count(*) FROM (
    SELECT p.id FROM jus_pages p JOIN jus_files f ON p.file_id = f.id
    WHERE p.body @@@ 'ledger' AND f.group_id @@@ '1'
    ORDER BY p.id LIMIT 10
) s;

-- =============================================================================
-- EXISTS needs only the first row, so its subquery uses Join Scan without a LIMIT.
-- =============================================================================
EXPLAIN (COSTS OFF)
SELECT count(*) FROM jus_files
WHERE EXISTS (
    SELECT 1 FROM jus_pages p JOIN jus_heads h ON p.file_id = h.file_id
    WHERE p.body @@@ 'ledger' AND h.title @@@ 'ledger'
);

SELECT count(*) FROM jus_files
WHERE EXISTS (
    SELECT 1 FROM jus_pages p JOIN jus_heads h ON p.file_id = h.file_id
    WHERE p.body @@@ 'ledger' AND h.title @@@ 'ledger'
);

DROP TABLE jus_pages;
DROP TABLE jus_heads;
DROP TABLE jus_files;

RESET paradedb.enable_join_custom_scan;
RESET max_parallel_workers_per_gather;
