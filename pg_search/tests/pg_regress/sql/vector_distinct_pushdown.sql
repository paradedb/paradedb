-- Distinct vector top-K: `GROUP BY key ORDER BY MIN(vec <op> q) LIMIT K`.
--
-- The scan returns one row per key, its nearest, and the aggregate keeps the best per key.
-- Every pushed query first shows its plan and is then compared with the same query under
-- custom scans off, distances rounded to 5 decimals. `vdp` has keys with several chunks, a NULL
-- key, a row with no vector, and a key whose nearest chunk equals the query vector. Every key
-- has a vector, and no LIMIT cuts between keys that tie on a distance.

CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

-- Disable workers except in the section that checks the parallel decision.
SET max_parallel_workers_per_gather = 0;

CREATE TABLE vdp (
    id       int PRIMARY KEY,
    doc_id   int,
    doc_name text,
    doc_uuid uuid,
    tags     int[],
    vec      vector(3)
);

INSERT INTO vdp (id, doc_id, vec) VALUES
    (1,  1,    '[1,    0,    0]'),
    (2,  1,    '[0,    1,    0]'),
    (3,  1,    '[0.5,  0.5,  0]'),
    (4,  2,    '[0.9,  0.1,  0]'),
    (5,  2,    '[0.95, 0.05, 0]'),
    (6,  3,    '[0,    0,    1]'),
    (7,  3,    '[0.2,  0,    0.8]'),
    (8,  3,    NULL),
    (9,  4,    '[0.7,  0.7,  0]'),
    (10, NULL, '[0.99, 0,    0.01]'),
    (11, NULL, '[0,    0.9,  0.1]'),
    (12, 5,    '[-1,   0,    0]'),
    (13, 6,    '[0.6,  0,    0.4]'),
    (14, 6,    '[0.6,  0.1,  0.3]');
UPDATE vdp SET
    doc_name = 'doc-' || doc_id,
    doc_uuid = ('00000000-0000-0000-0000-00000000000' || doc_id)::uuid,
    tags = ARRAY[doc_id];
VACUUM FULL vdp;

-- The query's keys and distances as one string, pushed and with custom scans off.
CREATE FUNCTION vdp_compare(q text)
RETURNS TABLE (pushed text, reference text, same boolean)
LANGUAGE plpgsql AS $$
DECLARE
    listed constant text := 'SELECT string_agg(format(''%%s:%%s'', coalesce(k::text, ''NULL''), '
        'round(d::numeric, 5)), '', '') FROM (%s) s(k, d)';
BEGIN
    EXECUTE format(listed, q) INTO pushed;
    SET LOCAL paradedb.enable_custom_scan = off;
    SET LOCAL paradedb.enable_aggregate_custom_scan = off;
    SET LOCAL paradedb.enable_join_custom_scan = off;
    EXECUTE format(listed, q) INTO reference;
    same := pushed IS NOT DISTINCT FROM reference;
    RETURN NEXT;
END
$$;

-- The query's Vector Search counters, with the detail counters, and the number of windows the
-- distinct scan pulled.
CREATE FUNCTION vdp_vector_search(q text)
RETURNS SETOF text
LANGUAGE plpgsql AS $$
DECLARE
    line text;
    in_group boolean := false;
BEGIN
    FOR line IN EXECUTE
        'EXPLAIN (ANALYZE, VERBOSE, COSTS OFF, TIMING OFF, BUFFERS OFF, SUMMARY OFF) ' || q
    LOOP
        in_group := (in_group OR line LIKE '%Vector Search:%')
            AND line NOT LIKE '%DataFusion Physical Plan%';
        IF in_group THEN
            RETURN NEXT ltrim(line);
        ELSIF line ~ 'PgSearchScan: .*distinct_by=' THEN
            RETURN NEXT 'Windows: ' || substring(line FROM ' queries=(\d+)');
        END IF;
    END LOOP;
END
$$;

-- ============================================================
-- vector_l2_ops
-- ============================================================
CREATE INDEX vdp_idx ON vdp
    USING paradedb (id, doc_id, (doc_name::pdb.literal), doc_uuid, tags, vec vector_l2_ops);

-- The collector includes a single NULL group by default.
\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp GROUP BY doc_id ORDER BY d, doc_id LIMIT 5'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- An optional IS NOT NULL also permits a NULL group.
\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp WHERE doc_id IS NOT NULL OR id = 10 GROUP BY doc_id ORDER BY d, doc_id LIMIT 5'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- The closest NULL key can be skipped by the collector when the query excludes it.
\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d, doc_id LIMIT 5'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');
SELECT * FROM vdp_vector_search(:'q');

-- Elide both null checks while retaining the unrelated heap filter.
\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp WHERE doc_id IS NOT NULL AND vec IS NOT NULL AND id % 2 = 1 GROUP BY doc_id ORDER BY d, doc_id LIMIT 5'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- A non-nullable key needs no predicate.
EXPLAIN (COSTS OFF)
SELECT id, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY id ORDER BY d, id LIMIT 5;

-- An unvalidated NOT NULL constraint still allows old rows to form a NULL group.
DO $$
BEGIN
    IF current_setting('server_version_num')::int >= 180000 THEN
        PERFORM set_config('paradedb.planner_warnings', 'off', true);
        EXECUTE 'ALTER TABLE vdp ADD CONSTRAINT vdp_doc_id_nn NOT NULL doc_id NOT VALID';
        IF NOT EXISTS (
            SELECT FROM (
                SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d
                FROM vdp GROUP BY doc_id ORDER BY d, doc_id LIMIT 5
            ) AS nearest
            WHERE doc_id IS NULL
        ) THEN
            RAISE EXCEPTION 'the unvalidated NOT NULL constraint hid the NULL group';
        END IF;
        ALTER TABLE vdp DROP CONSTRAINT vdp_doc_id_nn;
    END IF;
END
$$;

-- OFFSET, a search predicate, and the distance as the only sort key.
\set q 'SELECT doc_id, MIN(vec <-> ''[0,0,1]'') AS d FROM vdp WHERE id @@@ pdb.all() AND doc_id IS NOT NULL GROUP BY doc_id ORDER BY d LIMIT 3 OFFSET 1'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- A query vector bound as a parameter.
PREPARE vdp_prep(vector) AS
SELECT doc_id, MIN(vec <-> $1) AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d, doc_id LIMIT 4;
SET plan_cache_mode = force_generic_plan;
EXPLAIN (COSTS OFF) EXECUTE vdp_prep('[0,1,0]');
CREATE TEMP TABLE vdp_prepared AS EXECUTE vdp_prep('[0,1,0]');
RESET plan_cache_mode;
DEALLOCATE vdp_prep;
SELECT string_agg(format('%s:%s', coalesce(doc_id::text, 'NULL'), round(d::numeric, 5)), ', ') AS prepared
FROM vdp_prepared;
\set q 'SELECT doc_id, MIN(vec <-> ''[0,1,0]'') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d, doc_id LIMIT 4'
SELECT * FROM vdp_compare(:'q');
DROP TABLE vdp_prepared;

-- A missing text key forms a group without decoding a dictionary term.
\set q 'SELECT doc_name, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp GROUP BY doc_name ORDER BY d, doc_name LIMIT 5'
SELECT * FROM vdp_compare(:'q');

-- Exclude the missing text key.
\set q 'SELECT doc_name, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp WHERE doc_name IS NOT NULL GROUP BY doc_name ORDER BY d, doc_name LIMIT 5'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');
SELECT * FROM vdp_vector_search(:'q');

-- A uuid key.
\set q 'SELECT doc_uuid, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp WHERE doc_uuid IS NOT NULL GROUP BY doc_uuid ORDER BY d, doc_uuid LIMIT 5'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');
SELECT * FROM vdp_vector_search(:'q');

-- ============================================================
-- Under a join: the key is the vector table's join key, and the join drops the twelve nearest
-- keys. The vector table has two segments, with a chunk of every key in each.
-- ============================================================
CREATE TABLE vdj (
    id     int PRIMARY KEY,
    doc_id int,
    vec    vector(3)
);
CREATE INDEX vdj_idx ON vdj USING paradedb (id, doc_id, vec vector_l2_ops);
SET paradedb.global_mutable_segment_rows = 0;
INSERT INTO vdj
SELECT k, k, format('[1,%s,0]', k / 100.0)::vector FROM generate_series(1, 30) k
UNION ALL SELECT 0, NULL, '[1,0,0]'::vector;
INSERT INTO vdj
SELECT 100 + k, k, format('[1,%s,0.5]', k / 100.0)::vector FROM generate_series(1, 30) k
UNION ALL SELECT 100, NULL, '[1,0,0]'::vector;
RESET paradedb.global_mutable_segment_rows;

CREATE TABLE vdj_docs (
    id       int PRIMARY KEY,
    category text
);
INSERT INTO vdj_docs SELECT k, CASE WHEN k <= 12 THEN 'drop' ELSE 'keep' END FROM generate_series(1, 30) k;
CREATE INDEX vdj_docs_idx ON vdj_docs USING paradedb (id, category);
ANALYZE vdj;
ANALYZE vdj_docs;

SET paradedb.enable_join_custom_scan = on;
\set q 'SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdj c JOIN vdj_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' AND c.vec IS NOT NULL GROUP BY c.doc_id ORDER BY d, c.doc_id LIMIT 4'

-- The hash join hands the scan the keys that pass, so its first window holds the four nearest
-- of them.
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');
SELECT * FROM vdp_vector_search(:'q');

-- With the join's keys kept out of the scan, the first window of eight keys is all dropped by
-- the join and the scan pulls a second.
SET paradedb.hash_join_filter_pushdown = off;
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');
SELECT * FROM vdp_vector_search(:'q');
RESET paradedb.hash_join_filter_pushdown;

BEGIN;
DELETE FROM vdj WHERE id = 13;
\set q 'SELECT c.doc_id, MIN(c.vec <-> ''[1,0.132,0.2499]'') AS d FROM vdj c JOIN vdj_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' GROUP BY c.doc_id ORDER BY d, c.doc_id LIMIT 4'
\pset format unaligned
SELECT line FROM vdp_vector_search(:'q') AS line WHERE line LIKE 'Windows:%';
SELECT * FROM vdp_compare(:'q');
\pset format aligned
ROLLBACK;

-- ============================================================
-- Both queries qualify under the MPP row gate. The standalone six-probe query stays serial,
-- and the joined query still splits the two segments across tasks.
-- ============================================================
SET max_parallel_workers_per_gather = 3;
SET max_parallel_workers = 8;
SET min_parallel_table_scan_size = 0;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SET paradedb.mpp_min_rows = 0;
SET paradedb.vector_cluster_max_probe = 6;

-- The MatchAll scan keeps one NULL group.
\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdj GROUP BY doc_id ORDER BY d, doc_id LIMIT 4'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- MatchAll stays serial even when the row estimate and probe budget would justify workers.
BEGIN;
UPDATE pg_class SET reltuples = 10000000 WHERE oid = 'vdj'::regclass;
SET LOCAL paradedb.vector_cluster_max_probe = 65536;
\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdj WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d, doc_id LIMIT 4'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');
ROLLBACK;

RESET paradedb.vector_cluster_max_probe;
\set q 'SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdj c JOIN vdj_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' GROUP BY c.doc_id ORDER BY d, c.doc_id LIMIT 4'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

SET max_parallel_workers_per_gather = 0;
RESET max_parallel_workers;
RESET min_parallel_table_scan_size;
RESET parallel_setup_cost;
RESET parallel_tuple_cost;
RESET paradedb.mpp_min_rows;

-- ============================================================
-- RankJoinExec under DistinctKeyLimitExec: selectivity threshold switches between
-- RankJoinExec and HashJoinExec for 2-table and 3-table grouped vector joins.
-- ============================================================
CREATE TABLE vdj_posts (
    id       int PRIMARY KEY,
    owner_id int,
    category text
);
INSERT INTO vdj_posts
SELECT k, ((k - 1) % 10) + 1, CASE WHEN k <= 12 THEN 'drop' ELSE 'keep' END
FROM generate_series(1, 30) k;
CREATE INDEX vdj_posts_idx ON vdj_posts USING paradedb (id, owner_id, category);

CREATE TABLE vdj_owners (
    id   int PRIMARY KEY,
    tier text
);
INSERT INTO vdj_owners
SELECT k, CASE WHEN k <= 3 THEN 'active' ELSE 'inactive' END
FROM generate_series(1, 10) k;
CREATE INDEX vdj_owners_idx ON vdj_owners USING paradedb (id, tier);
ANALYZE vdj_posts;
ANALYZE vdj_owners;

SET paradedb.rank_join_min_rows = 1;

-- 2-table join (18 / 30 = 60% >= default 0.40): chooses RankJoinExec under DistinctKeyLimitExec.
\set q 'SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdj c JOIN vdj_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' AND c.vec IS NOT NULL GROUP BY c.doc_id ORDER BY d, c.doc_id LIMIT 4'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- 3-table chain (c -> p -> o; 18/30 * 3/10 = 18% < default 0.40): threshold 0.0 forces
-- RankJoinExec; resetting to default 0.40 switches back to HashJoinExec.
\set q 'SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdj c JOIN vdj_posts p ON c.doc_id = p.id JOIN vdj_owners o ON p.owner_id = o.id WHERE p.category @@@ ''keep'' AND o.tier @@@ ''active'' AND c.vec IS NOT NULL GROUP BY c.doc_id ORDER BY d, c.doc_id LIMIT 4'
SET paradedb.vector_rank_join_unscored_selectivity_threshold = 0.0;
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

RESET paradedb.vector_rank_join_unscored_selectivity_threshold;
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

RESET paradedb.rank_join_min_rows;
DROP TABLE vdj_owners;
DROP TABLE vdj_posts;

-- ============================================================
-- Secondary tiebreaker across LIMIT K boundary (exact distance ties across two segments).
-- Keys are inserted out of order so DocAddress order disagrees with both ASC and DESC.
-- ============================================================
CREATE TABLE vdt_ties (
    id     int PRIMARY KEY,
    doc_id int,
    vec    vector(3)
);
CREATE INDEX vdt_ties_idx ON vdt_ties USING paradedb (id, doc_id, vec vector_l2_ops);
SET paradedb.global_mutable_segment_rows = 0;
INSERT INTO vdt_ties VALUES
    (1, 18,   '[0,1,0]'),
    (2, 17,   '[0,1,0]'),
    (3, NULL, '[0,1,0]');
INSERT INTO vdt_ties VALUES
    (4, 14,   '[0,1,0]'),
    (5, 16,   '[0,1,0]'),
    (6, 13,   '[0,1,0]'),
    (7, 15,   '[1,0,0]');
RESET paradedb.global_mutable_segment_rows;
ANALYZE vdt_ties;

-- Single-table ties: ASC NULLS LAST, DESC NULLS LAST, and ASC NULLS FIRST.
SELECT * FROM vdp_compare('SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdt_ties GROUP BY doc_id ORDER BY d, doc_id ASC NULLS LAST LIMIT 3');
SELECT * FROM vdp_compare('SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdt_ties GROUP BY doc_id ORDER BY d, doc_id DESC NULLS LAST LIMIT 3');
SELECT * FROM vdp_compare('SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdt_ties GROUP BY doc_id ORDER BY d, doc_id ASC NULLS FIRST LIMIT 3');

-- Joined ties under both RankJoinExec and HashJoinExec.
SET paradedb.rank_join_min_rows = 1;
SET paradedb.vector_rank_join_unscored_selectivity_threshold = 0.0;
SELECT * FROM vdp_compare('SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdt_ties c JOIN vdj_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' GROUP BY c.doc_id ORDER BY d, c.doc_id ASC LIMIT 3');
SELECT * FROM vdp_compare('SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdt_ties c JOIN vdj_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' GROUP BY c.doc_id ORDER BY d, c.doc_id DESC LIMIT 3');
RESET paradedb.vector_rank_join_unscored_selectivity_threshold;
RESET paradedb.rank_join_min_rows;

SET paradedb.enable_rank_join = off;
SELECT * FROM vdp_compare('SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdt_ties c JOIN vdj_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' GROUP BY c.doc_id ORDER BY d, c.doc_id ASC LIMIT 3');
SELECT * FROM vdp_compare('SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdt_ties c JOIN vdj_docs p ON c.doc_id = p.id WHERE p.category @@@ ''keep'' GROUP BY c.doc_id ORDER BY d, c.doc_id DESC LIMIT 3');
RESET paradedb.enable_rank_join;

DROP TABLE vdt_ties;

-- ============================================================
-- Shapes that fall back to ordinary aggregation
-- ============================================================
-- A second aggregate.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d, count(*) FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d LIMIT 3;

-- Two group columns.
EXPLAIN (COSTS OFF)
SELECT doc_id, id, MIN(vec <-> '[1,0,0]') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id, id ORDER BY d LIMIT 3;

-- HAVING.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id HAVING MIN(vec <-> '[1,0,0]') < 1
ORDER BY d LIMIT 3;

-- A FILTER clause.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') FILTER (WHERE id > 1) AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id
ORDER BY d LIMIT 3;

-- Descending distance.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d DESC LIMIT 3;

-- The key before the distance.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY doc_id, d LIMIT 3;

-- No LIMIT.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d;

-- A LIMIT bound as a parameter.
PREPARE vdp_limit(int) AS
SELECT doc_id, MIN(vec <-> '[1,0,0]') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d LIMIT $1;
SET plan_cache_mode = force_generic_plan;
EXPLAIN (COSTS OFF) EXECUTE vdp_limit(3);
RESET plan_cache_mode;
DEALLOCATE vdp_limit;

-- MAX of the distance.
EXPLAIN (COSTS OFF)
SELECT doc_id, MAX(vec <-> '[1,0,0]') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d LIMIT 3;

-- Grouped by a column of the other table.
EXPLAIN (COSTS OFF)
SELECT p.id, MIN(c.vec <-> '[1,0,0]') AS d FROM vdj c JOIN vdj_docs p ON c.doc_id = p.id
WHERE p.category @@@ 'keep' GROUP BY p.id ORDER BY d LIMIT 3;

-- A join condition on the vector table beyond the equi-key.
EXPLAIN (COSTS OFF)
SELECT c.doc_id, MIN(c.vec <-> '[1,0,0]') AS d FROM vdj c JOIN vdj_docs p ON c.doc_id = p.id AND c.id > p.id
WHERE p.category @@@ 'keep' GROUP BY c.doc_id ORDER BY d LIMIT 3;

-- A keyless inner join on a sibling branch (if pushed, DataFusion's EliminateCrossJoin would
-- lift it above the vector scan).
\set q 'SELECT c.doc_id, MIN(c.vec <-> ''[1,0,0]'') AS d FROM vdj c JOIN vdj_docs p ON c.doc_id = p.id JOIN vdj_docs o ON p.id < o.id WHERE c.id @@@ pdb.all() AND p.category @@@ ''drop'' AND p.id <= 5 AND o.category @@@ ''drop'' AND o.id <= 5 GROUP BY c.doc_id ORDER BY d, c.doc_id LIMIT 3'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

-- An array key.
EXPLAIN (COSTS OFF)
SELECT tags, MIN(vec <-> '[1,0,0]') AS d FROM vdp GROUP BY tags ORDER BY d, tags LIMIT 3;

-- An operator that is not the index's metric.
EXPLAIN (COSTS OFF)
SELECT doc_id, MIN(vec <=> '[1,0,0]') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d LIMIT 3;

RESET paradedb.enable_join_custom_scan;
DROP TABLE vdj;
DROP TABLE vdj_docs;
DROP INDEX vdp_idx;

-- ============================================================
-- vector_cosine_ops: key 5's chunk is the query vector, distance 0, and key 2's chunks point
-- away from it, distance near 2.
-- ============================================================
CREATE INDEX vdp_idx ON vdp USING paradedb (id, doc_id, vec vector_cosine_ops);

\set q 'SELECT doc_id, MIN(vec <=> ''[-1,0,0]'') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d, doc_id LIMIT 7'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

DROP INDEX vdp_idx;

-- ============================================================
-- vector_ip_ops: distances are negated inner products.
-- ============================================================
CREATE INDEX vdp_idx ON vdp USING paradedb (id, doc_id, vec vector_ip_ops);

\set q 'SELECT doc_id, MIN(vec <#> ''[1,0.5,0]'') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d, doc_id LIMIT 4'
EXPLAIN (COSTS OFF) :q;
SELECT * FROM vdp_compare(:'q');

DROP INDEX vdp_idx;

-- ============================================================
-- Row visibility before and after VACUUM: key 1's nearest row is deleted and key 2's is moved
-- away, so each key ranks by its next chunk.
-- ============================================================
CREATE INDEX vdp_idx ON vdp USING paradedb (id, doc_id, vec vector_l2_ops);
DELETE FROM vdp WHERE id = 1;
UPDATE vdp SET vec = '[0, 0.2, 0.8]' WHERE id = 5;
\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d, doc_id LIMIT 5'
\pset format unaligned
SELECT line FROM vdp_vector_search(:'q') AS line WHERE line LIKE 'Windows:%';
SELECT * FROM vdp_compare(:'q');
\pset format aligned
VACUUM vdp;

-- The plan without its segment count, which depends on when the updated row's segment merges.
CREATE FUNCTION vdp_plan(q text)
RETURNS SETOF text
LANGUAGE plpgsql AS $$
DECLARE
    line text;
BEGIN
    FOR line IN EXECUTE 'EXPLAIN (COSTS OFF) ' || q LOOP
        RETURN NEXT regexp_replace(line, 'segments=\d+', 'segments=N');
    END LOOP;
END
$$;

\set q 'SELECT doc_id, MIN(vec <-> ''[1,0,0]'') AS d FROM vdp WHERE doc_id IS NOT NULL GROUP BY doc_id ORDER BY d, doc_id LIMIT 5'
SELECT * FROM vdp_plan(:'q');
SELECT * FROM vdp_compare(:'q');

DROP FUNCTION vdp_plan;

DROP FUNCTION vdp_vector_search;
DROP FUNCTION vdp_compare;
DROP TABLE vdp;
RESET max_parallel_workers_per_gather;
