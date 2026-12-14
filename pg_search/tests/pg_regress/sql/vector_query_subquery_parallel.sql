CREATE EXTENSION IF NOT EXISTS pg_search;
CREATE EXTENSION IF NOT EXISTS vector;

SET max_parallel_workers_per_gather = 2;
SET parallel_leader_participation = off;
SET parallel_setup_cost = 0;
SET parallel_tuple_cost = 0;
SET min_parallel_table_scan_size = 0;
SET plan_cache_mode = force_generic_plan;

CREATE TABLE vector_queries (id integer PRIMARY KEY, vec vector(3));
INSERT INTO vector_queries VALUES (1, '[1,0,0]'), (2, NULL);

CREATE TABLE vector_candidates (id integer PRIMARY KEY, category integer, vec pdb.vector(3))
WITH (parallel_workers = 2);
CREATE INDEX vector_candidates_idx ON vector_candidates USING paradedb (id, category, vec)
WITH (mutable_segment_rows = 0, layer_sizes = '100MB', background_layer_sizes = '0');

INSERT INTO vector_candidates
SELECT i, i % 16, ARRAY[i,0,0]::real[]::pdb.vector FROM generate_series(1,32) i;
INSERT INTO vector_candidates
SELECT i, i % 16, ARRAY[i,0,0]::real[]::pdb.vector FROM generate_series(33,64) i;
INSERT INTO vector_candidates
SELECT i, i % 16, ARRAY[i,0,0]::real[]::pdb.vector FROM generate_series(65,96) i;
ANALYZE vector_candidates;

-- Workers receive the cast InitPlan value, including NULL, through Gather Merge.
PREPARE parallel_nearest(integer) AS
SELECT id FROM vector_candidates
WHERE category < 2
ORDER BY vec <-> (SELECT vec FROM vector_queries WHERE id = $1)::pdb.vector, id DESC
LIMIT 3;
DO $$
DECLARE
    plan jsonb;
    query_id integer;
BEGIN
    FOREACH query_id IN ARRAY ARRAY[1,2] LOOP
        EXECUTE format('EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, FORMAT JSON) EXECUTE parallel_nearest(%s)', query_id) INTO plan;
        ASSERT plan @? '$.** ? (@."Node Type" == "Gather Merge" && @."Workers Launched" > 0)."Plans"[*] ? (@."Exec Method" == "TopKScanExecState" && @."   TopK Order By" == "vec <-> vector asc, id desc")';
    END LOOP;
END;
$$;
\pset format unaligned
EXECUTE parallel_nearest(1);
EXECUTE parallel_nearest(2);
\pset format aligned

DEALLOCATE parallel_nearest;
DROP TABLE vector_candidates, vector_queries;
