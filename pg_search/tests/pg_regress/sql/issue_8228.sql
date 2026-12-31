-- Issue #8228: a binary-compatible cast that changes the sort order (a RelabelType
-- such as int::oid, oid::int or int::regclass) must not be pushed down as a sort
-- on the inner column. oid compares as unsigned, so -1::oid sorts last.
--
-- varchar::text keeps the order and is still pushed down.

\i common/common_setup.sql
SET paradedb.enable_join_custom_scan = on;

CREATE TABLE issue_8228 (id int PRIMARY KEY, body text, n int, o oid, vc varchar);
INSERT INTO issue_8228 VALUES
    (1, 'doc', -1, 4294967295, 'c'),
    (2, 'doc', 1, 1, 'a'),
    (3, 'doc', 2, 2, 'b');
CREATE INDEX issue_8228_idx ON issue_8228
USING paradedb (id, body, n, o, (vc::pdb.literal_normalized('columnar=true')));

CREATE TABLE issue_8228_other (id int PRIMARY KEY, t_id int, body text);
INSERT INTO issue_8228_other VALUES (1, 1, 'doc'), (2, 2, 'doc'), (3, 3, 'doc');
CREATE INDEX issue_8228_other_idx ON issue_8228_other USING paradedb (id, t_id, body);

-- Top K: int::oid sorts -1 last.
EXPLAIN (COSTS OFF)
SELECT id, n::oid FROM issue_8228 WHERE body ||| 'doc' ORDER BY n::oid LIMIT 2;
SELECT id, n::oid FROM issue_8228 WHERE body ||| 'doc' ORDER BY n::oid LIMIT 2;

-- Top K: oid::int sorts 4294967295 (-1) first.
EXPLAIN (COSTS OFF)
SELECT id, o::int FROM issue_8228 WHERE body ||| 'doc' ORDER BY o::int LIMIT 2;
SELECT id, o::int FROM issue_8228 WHERE body ||| 'doc' ORDER BY o::int LIMIT 2;

-- Top K: int::regclass compares as oid.
SELECT id FROM issue_8228 WHERE body ||| 'doc' ORDER BY n::regclass LIMIT 2;

-- Join Scan.
EXPLAIN (COSTS OFF)
SELECT t.id, t.n::oid FROM issue_8228 t JOIN issue_8228_other u ON t.id = u.t_id
WHERE t.body ||| 'doc' ORDER BY t.n::oid LIMIT 2;
SELECT t.id, t.n::oid FROM issue_8228 t JOIN issue_8228_other u ON t.id = u.t_id
WHERE t.body ||| 'doc' ORDER BY t.n::oid LIMIT 2;

-- Aggregate Scan.
EXPLAIN (COSTS OFF)
SELECT n::oid, COUNT(*) FROM issue_8228 WHERE body ||| 'doc'
GROUP BY n::oid ORDER BY n::oid LIMIT 2;
SELECT n::oid, COUNT(*) FROM issue_8228 WHERE body ||| 'doc'
GROUP BY n::oid ORDER BY n::oid LIMIT 2;

-- Still pushed down: the column itself, and varchar::text.
EXPLAIN (COSTS OFF)
SELECT id, n FROM issue_8228 WHERE body ||| 'doc' ORDER BY n LIMIT 2;
SELECT id, n FROM issue_8228 WHERE body ||| 'doc' ORDER BY n LIMIT 2;

EXPLAIN (COSTS OFF)
SELECT id, vc FROM issue_8228 WHERE body ||| 'doc' ORDER BY vc::text COLLATE "C" LIMIT 2;
SELECT id, vc FROM issue_8228 WHERE body ||| 'doc' ORDER BY vc::text COLLATE "C" LIMIT 2;

DROP TABLE issue_8228_other;
DROP TABLE issue_8228;
\i common/common_cleanup.sql
