-- The highest-scoring join rows need a lookup outside the first right-hand window.
-- The right-hand search uses a literal field with no stored term frequencies.
SET client_min_messages = warning;
CREATE EXTENSION IF NOT EXISTS pg_search;
SET max_parallel_maintenance_workers = 0;
SET paradedb.enable_join_custom_scan = on;
SET paradedb.enable_filter_pushdown = off;
SET paradedb.rank_join_min_rows = 0;
SET max_parallel_workers_per_gather = 0;

CREATE TABLE rj_left (id bigint PRIMARY KEY, age bigint, name text, color text);
CREATE TABLE rj_right (id bigint PRIMARY KEY, age bigint, color text);
INSERT INTO rj_left VALUES
    (1, 20, 'bob', 'blue'),
    (2, 20, 'bob', 'blue'),
    (3, 85, 'eve', 'blue'),
    (4, 1, 'eve', 'red'),
    (5, 2, 'eve', 'red');
INSERT INTO rj_left SELECT id, 100 + id, 'eve', 'red' FROM generate_series(6, 15) AS id;
INSERT INTO rj_left SELECT id, 100 + id, 'bob', 'red' FROM generate_series(16, 24) AS id;
INSERT INTO rj_right VALUES
    (1, 85, 'blue'),
    (2, 90, 'blue'),
    (3, 91, 'blue'),
    (4, 92, 'blue'),
    (5, 93, 'blue'),
    (6, 20, 'blue'),
    (7, 99, 'red');
INSERT INTO rj_right SELECT id, 1000 + id, 'red' FROM generate_series(8, 30) AS id;

CREATE INDEX ON rj_left USING paradedb (id, age, (name::pdb.literal), (color::pdb.literal))
    WITH (target_segment_count = 1);
CREATE INDEX ON rj_right USING paradedb (id, age, (color::pdb.literal))
    WITH (target_segment_count = 1);
ANALYZE rj_left;
ANALYZE rj_right;

SET paradedb.enable_rank_join = on;
PREPARE rank_join_literal_lookup AS
SELECT l.id AS left_id, r.id AS right_id
FROM rj_left l JOIN rj_right r USING (age)
WHERE l.name === 'bob' OR l.color === 'blue' OR r.color === 'blue'
ORDER BY pdb.score(l.id) + pdb.score(r.id) DESC, l.id, r.id LIMIT 2;

DO $$
DECLARE
    plan json;
BEGIN
    EXECUTE 'EXPLAIN (FORMAT JSON) EXECUTE rank_join_literal_lookup' INTO plan;
    IF position('RankJoinExec' IN plan::text) = 0 THEN
        RAISE EXCEPTION 'expected RankJoinExec';
    END IF;
END
$$;

\pset format unaligned
EXECUTE rank_join_literal_lookup;
DEALLOCATE rank_join_literal_lookup;
DROP TABLE rj_left, rj_right;
