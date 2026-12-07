-- =====================================================================
-- Issue #7740: Volatile expressions must not be pushed down to the index
-- =====================================================================
-- Verifies that predicates comparing an indexed column with a volatile
-- expression (e.g. nextval()) are not pushed down and evaluated once at
-- scan startup, while STABLE expressions continue to be pushed down.

CREATE EXTENSION IF NOT EXISTS pg_search CASCADE;
SET max_parallel_workers_per_gather = 0;

CREATE TABLE volatile_filter (
    id int PRIMARY KEY,
    n int
);

INSERT INTO volatile_filter SELECT i, i FROM generate_series(1, 10) i;

CREATE INDEX volatile_filter_idx ON volatile_filter USING paradedb (id, n);

CREATE SEQUENCE volatile_filter_seq;

-- =====================================================================
-- Test 1: Volatile OpExpr (n = nextval(...)) must evaluate per row
-- Previously pushed down as term_with_operator(..., nextval(...)),
-- returning only 1 row (id=1) and advancing the sequence once.
-- =====================================================================
SELECT setval('volatile_filter_seq', 1, false);
SELECT id FROM volatile_filter
WHERE id @@@ pdb.all() AND n = nextval('volatile_filter_seq')
ORDER BY id;
SELECT last_value FROM volatile_filter_seq;

-- Native Postgres parity
SET paradedb.enable_custom_scan = off;
SELECT setval('volatile_filter_seq', 1, false);
SELECT id FROM volatile_filter
WHERE id @@@ pdb.all() AND n = nextval('volatile_filter_seq')
ORDER BY id;
SELECT last_value FROM volatile_filter_seq;
SET paradedb.enable_custom_scan = on;

-- =====================================================================
-- Test 2: Volatile ScalarArrayOpExpr (n = ANY(ARRAY[nextval(...)]))
-- =====================================================================
SELECT setval('volatile_filter_seq', 1, false);
SELECT id FROM volatile_filter
WHERE id @@@ pdb.all() AND n = ANY(ARRAY[nextval('volatile_filter_seq')])
ORDER BY id;
SELECT last_value FROM volatile_filter_seq;

-- =====================================================================
-- Test 3: STABLE function is still pushed down to the index
-- =====================================================================
CREATE FUNCTION volatile_filter_stable_val() RETURNS int
LANGUAGE plpgsql STABLE AS $$ BEGIN RETURN 5; END $$;

EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF)
SELECT id FROM volatile_filter
WHERE id @@@ pdb.all() AND n = volatile_filter_stable_val()
ORDER BY id;

SELECT id FROM volatile_filter
WHERE id @@@ pdb.all() AND n = volatile_filter_stable_val()
ORDER BY id;

-- Cleanup
DROP FUNCTION volatile_filter_stable_val();
DROP SEQUENCE volatile_filter_seq;
DROP TABLE volatile_filter CASCADE;
