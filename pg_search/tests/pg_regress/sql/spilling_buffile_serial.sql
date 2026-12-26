-- =====================================================================
-- Spill regression test for ParadeDB Aggregate Scan (serial path).
--
-- 20k distinct groups, a SERIAL AggregateExec (mode=Single; common_setup.sql
-- sets max_parallel_workers_per_gather=0), work_mem=1.25MB. Spilling is proven
-- via a boolean check on AggregateExec's spill_count metric, and
-- correctness is checked directly against size_bytes = (g * 17) % 4096,
-- one page per file.
--
-- Also checks that the same query still fails cleanly with
-- paradedb.spill_to_disk left off (the default).
--
-- The queries group on p.file_id, not f.id: with f's primary key in the keys,
-- f.title would be carried as a deferred term instead of grouped on, and the
-- groups would fit in work_mem without spilling.
-- =====================================================================
\i common/common_setup.sql
SET client_min_messages TO warning;
SET paradedb.enable_aggregate_custom_scan TO on;
SET paradedb.enable_join_custom_scan TO on;

DROP TABLE IF EXISTS spill_small_files CASCADE;
DROP TABLE IF EXISTS spill_small_pages CASCADE;

CREATE TABLE spill_small_files (
    id SERIAL PRIMARY KEY,
    title TEXT,
    content TEXT
);

CREATE TABLE spill_small_pages (
    id SERIAL PRIMARY KEY,
    file_id INTEGER,
    page_text TEXT,
    size_bytes INTEGER
);

CREATE INDEX spill_small_files_idx ON spill_small_files
USING paradedb (id, (title::pdb.unicode_words('columnar=true')), content);

CREATE INDEX spill_small_pages_idx ON spill_small_pages
USING paradedb (id, file_id, page_text, size_bytes);

SET paradedb.global_mutable_segment_rows = 0;

INSERT INTO spill_small_files (title, content)
SELECT
    'file-' || g,
    'Section ' || g || ' has content for spilling'
FROM generate_series(1, 20000) AS g;

INSERT INTO spill_small_pages (file_id, page_text, size_bytes)
SELECT
    g,
    'Page text for page ' || g,
    (g * 17) % 4096
FROM generate_series(1, 20000) AS g;

RESET paradedb.global_mutable_segment_rows;

ANALYZE spill_small_files;
ANALYZE spill_small_pages;

CREATE OR REPLACE FUNCTION explain_analyze_lines(q text)
RETURNS SETOF text AS $$
DECLARE
    r record;
BEGIN
    FOR r IN EXECUTE 'EXPLAIN (ANALYZE, VERBOSE, COSTS OFF, TIMING OFF, BUFFERS OFF) ' || q
    LOOP
        RETURN NEXT r."QUERY PLAN";
    END LOOP;
END
$$ LANGUAGE plpgsql;

-- GUC off (default): the aggregate can't spill, so the query fails. Spilling leaves
-- enough room, so the HINT gives paradedb.spill_to_disk.
SET work_mem = '1.25MB';
\set VERBOSITY default
SELECT p.file_id AS id, f.title, COUNT(*) AS cnt, SUM(p.size_bytes) AS total_size
FROM spill_small_files f
JOIN spill_small_pages p ON f.id = p.file_id
WHERE f.content @@@ 'Section'
GROUP BY p.file_id, f.title;
\set VERBOSITY terse

-- GUC on, as the error suggests: the aggregate spills and completes.
SET paradedb.spill_to_disk TO on;
CREATE TEMP TABLE spill_explain_output AS
SELECT line
FROM explain_analyze_lines(
    'SELECT f.title, COUNT(*), SUM(p.size_bytes)
     FROM spill_small_files f
     JOIN spill_small_pages p ON f.id = p.file_id
     WHERE f.content @@@ ''Section''
     GROUP BY f.title'
) AS line;
SELECT bool_or(
    line LIKE '%AggregateExec%' AND line ~ 'spill_count=\{?0?:?\s*[1-9]'
) AS aggregate_spilled
FROM spill_explain_output;
DROP TABLE spill_explain_output;

-- Correctness: exactly 20000 groups exist, and every group matches the
-- formula (one page per file, size_bytes = (g * 17) % 4096). id is
-- generated in insertion order and matches g exactly, since the table is
-- freshly created above.
SELECT
    COUNT(*) = 20000 AS all_groups_present,
    COUNT(*) FILTER (
        WHERE cnt <> 1 OR total_size <> ((id * 17) % 4096)
    ) = 0 AS all_groups_correct
FROM (
    SELECT p.file_id AS id, f.title, COUNT(*) AS cnt, SUM(p.size_bytes) AS total_size
    FROM spill_small_files f
    JOIN spill_small_pages p ON f.id = p.file_id
    WHERE f.content @@@ 'Section'
    GROUP BY p.file_id, f.title
) q;

-- GUC on, but enough work_mem for the same plan to stay in memory: the spill file
-- must never be created, so no warning is emitted.
SET work_mem = '64MB';
SELECT
    COUNT(*) = 20000 AS all_groups_present,
    COUNT(*) FILTER (
        WHERE cnt <> 1 OR total_size <> ((id * 17) % 4096)
    ) = 0 AS all_groups_correct
FROM (
    SELECT p.file_id AS id, f.title, COUNT(*) AS cnt, SUM(p.size_bytes) AS total_size
    FROM spill_small_files f
    JOIN spill_small_pages p ON f.id = p.file_id
    WHERE f.content @@@ 'Section'
    GROUP BY p.file_id, f.title
) q;

-- Spilling makes room for the aggregate, but merging its spill files needs more memory
-- than is left. The HINT gives a higher work_mem for that, and so does the next error.
CREATE TABLE spill_merge_files (id int PRIMARY KEY, title text, content text);
CREATE TABLE spill_merge_pages (id int PRIMARY KEY, file_id int, k text);
CREATE INDEX spill_merge_files_idx ON spill_merge_files
USING paradedb (id, (title::pdb.literal), content);
CREATE INDEX spill_merge_pages_idx ON spill_merge_pages
USING paradedb (id, file_id, (k::pdb.literal));
INSERT INTO spill_merge_files
SELECT g, 'file-' || g, 'Section ' || g FROM generate_series(1, 20000) g;
INSERT INTO spill_merge_pages
SELECT g, (g % 20000) + 1, 'key-payload-' || g FROM generate_series(1, 40000) g;
ANALYZE spill_merge_files;
ANALYZE spill_merge_pages;

SET work_mem = '1152kB';
SET paradedb.spill_to_disk TO off;
\set VERBOSITY default
SELECT count(*) FROM (
    SELECT p.k, f.title, count(*)
    FROM spill_merge_files f
    JOIN spill_merge_pages p ON f.id = p.file_id
    WHERE f.content @@@ 'Section'
    GROUP BY p.k, f.title
) s;
SET paradedb.spill_to_disk TO on;
SELECT count(*) FROM (
    SELECT p.k, f.title, count(*)
    FROM spill_merge_files f
    JOIN spill_merge_pages p ON f.id = p.file_id
    WHERE f.content @@@ 'Section'
    GROUP BY p.k, f.title
) s;
\set VERBOSITY terse
SET work_mem = '2304kB';
SELECT count(*) FROM (
    SELECT p.k, f.title, count(*)
    FROM spill_merge_files f
    JOIN spill_merge_pages p ON f.id = p.file_id
    WHERE f.content @@@ 'Section'
    GROUP BY p.k, f.title
) s;
DROP TABLE spill_merge_pages;
DROP TABLE spill_merge_files;

-- A spill that hits temp_file_limit must fail as a normal error. The write raises
-- inside the spill, so the file's Drop runs while that error unwinds and must not
-- flush again (a second raise there would abort the backend).
SET work_mem = '1.25MB';
SET temp_file_limit = '100kB';
-- The message names the GUC differently across PG versions; the SQLSTATE does not.
\set VERBOSITY sqlstate
SELECT p.file_id AS id, f.title, COUNT(*) AS cnt, SUM(p.size_bytes) AS total_size
FROM spill_small_files f
JOIN spill_small_pages p ON f.id = p.file_id
WHERE f.content @@@ 'Section'
GROUP BY p.file_id, f.title;
\set VERBOSITY default

-- The same failure under SPI: a subtransaction abort releases the resource owner's
-- files before it frees the scan state, so the Drop must not close a released file.
CREATE TABLE spill_limit_outcome (msg text);
DO $$
BEGIN
    PERFORM p.file_id, f.title, COUNT(*), SUM(p.size_bytes)
    FROM spill_small_files f
    JOIN spill_small_pages p ON f.id = p.file_id
    WHERE f.content @@@ 'Section'
    GROUP BY p.file_id, f.title;
    INSERT INTO spill_limit_outcome VALUES ('unexpected success under temp_file_limit');
EXCEPTION WHEN OTHERS THEN
    INSERT INTO spill_limit_outcome VALUES ('caught: ' || SQLSTATE);
END$$;
SELECT msg FROM spill_limit_outcome;
SELECT 1 AS backend_alive;
DROP TABLE spill_limit_outcome;
RESET temp_file_limit;

RESET work_mem;
RESET paradedb.spill_to_disk;
RESET client_min_messages;
RESET paradedb.enable_aggregate_custom_scan;
RESET paradedb.enable_join_custom_scan;

DROP FUNCTION explain_analyze_lines(text);
DROP TABLE spill_small_pages CASCADE;
DROP TABLE spill_small_files CASCADE;
