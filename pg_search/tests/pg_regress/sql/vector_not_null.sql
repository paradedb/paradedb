SET client_min_messages = WARNING;
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS pg_search;

SET paradedb.planner_warnings = 'off';

-- The ANN scan supplies the null check for its own vector column.
CREATE TABLE ann_null_test (id int PRIMARY KEY, embedding vector(3), other_embedding vector(3));
INSERT INTO ann_null_test VALUES
    (1, '[1,0,0]', NULL),
    (2, '[0,1,0]', '[1,0,0]'),
    (3, NULL, '[0,1,0]');
CREATE INDEX ann_null_test_idx ON ann_null_test
USING paradedb (id, embedding vector_l2_ops);

DO $$
DECLARE
    plan jsonb;
    base_query text := $query$
        SELECT id FROM ann_null_test WHERE embedding IS NOT NULL
        ORDER BY embedding <-> '[1,0,0]' LIMIT 3
    $query$;
    other_filter_query text := $query$
        SELECT id FROM ann_null_test WHERE embedding IS NOT NULL AND other_embedding IS NOT NULL
        ORDER BY embedding <-> '[1,0,0]' LIMIT 3
    $query$;
    fallback_query text := $query$
        SELECT id FROM ann_null_test WHERE id @@@ pdb.all() AND embedding IS NOT NULL
        AND id > (SELECT ann_null_test.id - 1)
        ORDER BY embedding <-> '[1,0,0]' LIMIT 3
    $query$;
    ids int[];
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) ' || base_query INTO plan;
    ASSERT jsonb_path_query_first(plan, '$.**."Exec Method"') = '"TopKScanExecState"'::jsonb;
    ASSERT (jsonb_path_query_first(plan, '$.**."Tantivy Query"') #>> '{}')::jsonb = '"all"'::jsonb;
    EXECUTE 'SELECT ARRAY(' || base_query || ')' INTO ids;
    ASSERT ids = ARRAY[1, 2];

    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) ' || other_filter_query INTO plan;
    ASSERT jsonb_path_query_first(plan, '$.**."Exec Method"') = '"TopKScanExecState"'::jsonb;
    ASSERT plan::text LIKE '%heap_filter%';
    ASSERT plan::text NOT LIKE '%(embedding IS NOT NULL)%';
    EXECUTE 'SELECT ARRAY(' || other_filter_query || ')' INTO ids;
    ASSERT ids = ARRAY[2];

    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) ' || fallback_query INTO plan;
    ASSERT jsonb_path_query_first(plan, '$.**."Exec Method"') IS DISTINCT FROM '"TopKScanExecState"'::jsonb;
    EXECUTE 'SELECT ARRAY(' || fallback_query || ')' INTO ids;
    ASSERT ids = ARRAY[1, 2];

    SET LOCAL paradedb.enable_filter_pushdown = off;
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) ' || base_query INTO plan;
    ASSERT jsonb_path_query_first(plan, '$.**."Exec Method"') = '"TopKScanExecState"'::jsonb;
    ASSERT (jsonb_path_query_first(plan, '$.**."Tantivy Query"') #>> '{}')::jsonb = '"all"'::jsonb;
    EXECUTE 'SELECT ARRAY(' || base_query || ')' INTO ids;
    ASSERT ids = ARRAY[1, 2];
END
$$;

DROP TABLE ann_null_test;
RESET paradedb.planner_warnings;
