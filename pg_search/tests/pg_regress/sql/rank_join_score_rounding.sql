-- The two leading rows match the middle table and exactly one outer table.
-- Adding the base score before the other scores breaks a float4 tie.
-- Dropping it makes id 1 win the tie-breaker instead of id 2 winning on score.
CREATE EXTENSION IF NOT EXISTS pg_search;
SET max_parallel_workers_per_gather = 0;
SET paradedb.enable_join_custom_scan = on;
SET paradedb.rank_join_min_rows = 0;
SET paradedb.global_mutable_segment_rows = 0;
CREATE TABLE rja (id int PRIMARY KEY, label text, qty int);
CREATE TABLE rjb (id int PRIMARY KEY, label text);
CREATE TABLE rjc (id int PRIMARY KEY, label text);
INSERT INTO rja SELECT i, CASE WHEN i BETWEEN 2 AND 7 THEN 'yes' ELSE 'no' END, 1 FROM generate_series(1,41) i;
INSERT INTO rjb SELECT i, CASE WHEN i <= 2 OR i > 41 THEN 'yes' ELSE 'no' END FROM generate_series(1,46) i;
INSERT INTO rjc SELECT i, CASE WHEN i = 1 OR i > 36 THEN 'yes' ELSE 'no' END FROM generate_series(1,41) i;
CREATE INDEX ON rja USING paradedb (id, (label::pdb.literal), qty);
CREATE INDEX ON rjb USING paradedb (id, (label::pdb.literal));
CREATE INDEX ON rjc USING paradedb (id, (label::pdb.literal));
ANALYZE rja;
ANALYZE rjb;
ANALYZE rjc;

PREPARE ranked AS
SELECT a.id, pdb.score(a.id) AS a_score, pdb.score(b.id) AS b_score, pdb.score(c.id) AS c_score
FROM rja a JOIN rjb b ON a.id = b.id JOIN rjc c ON b.id = c.id
WHERE a.qty IS NOT NULL AND a.id @@@ pdb.all()
  AND (a.label === 'yes' OR b.label === 'yes' OR c.label === 'yes')
ORDER BY pdb.score(a.id) + pdb.score(b.id) + pdb.score(c.id) DESC, a.id
LIMIT 1;

SET paradedb.planner_warnings = off;
DO $$
DECLARE
    baseline record;
    actual record;
    plan json;
BEGIN
    SET LOCAL paradedb.enable_rank_join = off;
    EXECUTE 'EXECUTE ranked' INTO STRICT baseline;
    SET LOCAL paradedb.enable_rank_join = on;
    EXECUTE 'EXPLAIN (FORMAT JSON) EXECUTE ranked' INTO plan;
    IF strpos(plan::text, 'RankJoinExec') = 0 THEN
        RAISE EXCEPTION 'expected RankJoinExec';
    END IF;
    EXECUTE 'EXECUTE ranked' INTO STRICT actual;
    IF actual IS DISTINCT FROM baseline THEN
        RAISE EXCEPTION 'RankJoin changed the top row from % to %', baseline, actual;
    END IF;
END
$$;

DEALLOCATE ranked;
-- Both base filters score. Only rows that match the OR may survive.
SET paradedb.enable_rank_join = on;
SELECT a.id, pdb.score(a.id) AS a_score
FROM rja a JOIN rjb b ON a.id = b.id
WHERE a.qty IS NOT NULL AND a.id @@@ pdb.all() AND b.id @@@ pdb.all()
  AND (a.label === 'missing' OR b.label === 'yes')
ORDER BY pdb.score(a.id) + pdb.score(b.id) DESC, a.id
LIMIT 10;

DROP TABLE rja, rjb, rjc;
