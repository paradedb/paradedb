-- Join Scan must not run an unbounded join inside a subquery.
--
-- Join Scan requires a LIMIT at the top level. A subquery used to be exempt
-- because "the parent plan provides the cardinality constraint", but a parent
-- that consumes every row (COUNT(*) over a UNION of joins, or over a
-- FROM-subquery join) provides no bound, so Join Scan ran the whole join inside
-- the work_mem pool and failed with "Resources exhausted". A subquery without a
-- LIMIT now uses Join Scan only when the enclosing query bounds it.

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
-- Unbounded: COUNT(*) over a UNION of two joins. Neither leg may use Join Scan.
-- =============================================================================
EXPLAIN (COSTS OFF)
SELECT count(*) FROM (
    SELECT h.file_id FROM jus_heads h JOIN jus_files f ON h.file_id = f.id
    WHERE h.title @@@ 'ledger' AND f.group_id @@@ '1'
    UNION
    SELECT p.file_id FROM jus_pages p JOIN jus_files f ON p.file_id = f.id
    WHERE p.body @@@ 'ledger' AND f.group_id @@@ '1'
) s;

-- With a small work_mem this used to fail with "Resources exhausted".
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
-- Unbounded: PostgreSQL plans a MATERIALIZED CTE to return every row, so it may
-- not use Join Scan either.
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
-- Bounded: a subquery with its own LIMIT still uses Join Scan.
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
-- Bounded: EXISTS needs only the first row, so Join Scan is still allowed.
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
