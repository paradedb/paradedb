-- Pushing an IN-list join filter must preserve the score and the top-ranked row.
SET client_min_messages = warning;
CREATE EXTENSION IF NOT EXISTS pg_search;
SET paradedb.enable_custom_scan = on;
SET paradedb.enable_join_custom_scan = on;
SET paradedb.enable_filter_pushdown = on;
SET paradedb.enable_rank_join = off;
SET paradedb.enable_range_partitioned_join = off;
SET max_parallel_workers_per_gather = 0;
SET paradedb.global_mutable_segment_rows = 0;
SET paradedb.rank_join_min_rows = 0;
SET paradedb.hash_join_filter_pushdown = off;

CREATE TABLE score_docs (id bigint PRIMARY KEY, age int, color text, shade text)
    WITH (autovacuum_enabled = false);
CREATE TABLE score_keys (id bigint PRIMARY KEY, age int, label text);
CREATE INDEX ON score_docs USING paradedb
    (id, age, (color::pdb.literal), (shade::pdb.literal))
    WITH (target_segment_count = 3, sort_by = 'age DESC NULLS LAST');
CREATE INDEX ON score_keys USING paradedb (id, age, (label::pdb.literal))
    WITH (target_segment_count = 1);
-- Matching documents are in segments with different term distributions.
INSERT INTO score_docs VALUES (1, 20, 'blue', 'blue');
INSERT INTO score_docs
SELECT id, id + 20, color, color
FROM generate_series(7, 41) AS id
CROSS JOIN LATERAL (SELECT CASE WHEN id <= 9 THEN 'blue' ELSE 'red' END AS color) AS colors;
INSERT INTO score_docs VALUES
    (2, 20, 'blue', 'blue'),
    (3, 30, 'blue', 'blue'),
    (4, 31, 'red', 'red'),
    (5, 32, 'red', 'red'),
    (6, 33, 'red', 'red');
INSERT INTO score_keys VALUES (1, 20, 'match'), (2, 999, 'other');
ANALYZE score_docs;
ANALYZE score_keys;

PREPARE top_doc AS
SELECT d.id, pdb.score(d.id)
FROM score_docs d JOIN score_keys k USING (age)
WHERE d.age = 20 AND d.id @@@ pdb.all()
    AND d.color = 'blue' AND d.shade = 'blue' AND k.label = 'match'
ORDER BY pdb.score(d.id) DESC, d.id LIMIT 1;

DO $$
DECLARE
    plan json;
    baseline record;
    actual record;
BEGIN
    EXECUTE 'EXECUTE top_doc' INTO STRICT baseline;

    SET LOCAL paradedb.hash_join_filter_pushdown = 'inlist';
    EXECUTE 'EXPLAIN (ANALYZE, FORMAT JSON) EXECUTE top_doc' INTO plan;
    IF strpos(plan::text, 'HashJoinExec') = 0
        OR plan::text !~ 'dynamic_filter_pushdown_(linear|gallop|bitset[a-z_]*)=1'
    THEN
        RAISE EXCEPTION 'expected HashJoinExec with IN-list pushdown';
    END IF;
    EXECUTE 'EXECUTE top_doc' INTO STRICT actual;
    IF actual IS DISTINCT FROM baseline THEN
        RAISE EXCEPTION 'IN-list pushdown changed the top result from % to %', baseline, actual;
    END IF;

    SET LOCAL paradedb.enable_rank_join = on;
    EXECUTE 'EXPLAIN (FORMAT JSON) EXECUTE top_doc' INTO plan;
    IF strpos(plan::text, 'RankJoinExec') = 0 THEN
        RAISE EXCEPTION 'expected RankJoinExec';
    END IF;
    EXECUTE 'EXECUTE top_doc' INTO STRICT actual;
    IF actual IS DISTINCT FROM baseline THEN
        RAISE EXCEPTION 'RankJoin changed the top result from % to %', baseline, actual;
    END IF;
END
$$;

DEALLOCATE top_doc;
DROP TABLE score_docs, score_keys;
