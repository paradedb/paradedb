\i common/common_setup.sql
SET paradedb.planner_warnings = off;

-- `<value> <op> ANY/ALL(<array column>)` must return the same rows whether
-- or not it is pushed down to the index. Only `= ANY` has a per-element term
-- query with the same meaning, the other operators have to be commuted
-- (`5 < ANY(ia)` means some element is greater than 5), and `ALL` and
-- `<> ANY` are left for Postgres to evaluate.
DROP TABLE IF EXISTS issue_7737;
CREATE TABLE issue_7737 (id int PRIMARY KEY, ia int[], ra real[]);
INSERT INTO issue_7737 VALUES
    (1, '{1}', '{1}'),
    (2, '{5}', '{5}'),
    (3, '{1,9}', '{1,9}'),
    (4, '{5,9}', '{5,9}'),
    (5, '{}', '{}'),
    (6, NULL, NULL),
    (7, '{NULL,9}', '{NULL,9}'),
    (8, '{NULL,1}', '{NULL,1}');
CREATE INDEX issue_7737_idx ON issue_7737 USING paradedb (id, ia, ra);

-- Each query is run with the custom scan and compared with plain Postgres.
CREATE OR REPLACE FUNCTION issue_7737_check(predicate text) RETURNS TABLE (pushdown int[], postgres int[], same bool)
LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE format('SELECT array_agg(id ORDER BY id) FROM issue_7737 WHERE id @@@ pdb.all() AND %s', predicate) INTO pushdown;
    EXECUTE format('SELECT array_agg(id ORDER BY id) FROM issue_7737 WHERE %s', predicate) INTO postgres;
    same := pushdown IS NOT DISTINCT FROM postgres;
    RETURN NEXT;
END;
$$;

SELECT p AS predicate, c.*
FROM unnest(ARRAY[
    '5 = ANY(ia)',
    '5 <> ANY(ia)',
    '5 < ANY(ia)',
    '5 <= ANY(ia)',
    '5 > ANY(ia)',
    '5 >= ANY(ia)',
    '5 = ALL(ia)',
    '5 <> ALL(ia)',
    '5 < ALL(ia)',
    '5 <= ALL(ia)',
    '5 > ALL(ia)',
    '5 >= ALL(ia)',
    '5 < ANY(ra)',
    '5 >= ANY(ra)',
    '5 = ALL(ra)',
    '5 <> ANY(ra)',
    '5::int8 < ANY(ia)',
    '5::int2 >= ANY(ia)'
]) WITH ORDINALITY AS t(p, n), LATERAL issue_7737_check(p) c
ORDER BY n;

-- The first query from the issue: the range must point the right way.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT id FROM issue_7737 WHERE id @@@ pdb.all() AND 5 < ANY(ia) ORDER BY id;
SELECT id FROM issue_7737 WHERE id @@@ pdb.all() AND 5 < ANY(ia) ORDER BY id;

-- `ALL` is left to PostgreSQL.
EXPLAIN (FORMAT TEXT, COSTS OFF, TIMING OFF, VERBOSE)
SELECT id FROM issue_7737 WHERE id @@@ pdb.all() AND 5 = ALL(ia) ORDER BY id;
SELECT id FROM issue_7737 WHERE id @@@ pdb.all() AND 5 = ALL(ia) ORDER BY id;

DROP FUNCTION issue_7737_check(text);
DROP TABLE issue_7737;
