-- Check V1 diagnostics before planner rewrites.
\set VERBOSITY default
\pset format unaligned
SHOW paradedb.planner_warnings;
CREATE TABLE v1_api_items (id integer PRIMARY KEY, body text);
INSERT INTO v1_api_items VALUES (1, 'running shoes'), (2, 'walking boots');
CREATE INDEX v1_api_idx ON v1_api_items USING bm25 (id, body)
WITH (key_field = 'id', text_fields = '{"body": {"tokenizer": {"type": "default"}}}');

SELECT id, pdb.score(id) = paradedb.score(id) AS same_score,
       paradedb.snippet(body) AS snippet
FROM v1_api_items WHERE id @@@ paradedb.term('body', 'shoes');

WITH matches AS (
    SELECT id FROM v1_api_items WHERE body @@@ pdb.match('shoes')
)
SELECT id FROM matches;

SELECT id FROM v1_api_items WHERE id @@@ paradedb.term_with_operator('body', '=', 'shoes'::text);

-- Check V1 literals and builders.
SELECT '{"all":null}'::paradedb.searchqueryinput;
SELECT '{"all":null}'::jsonb::paradedb.searchqueryinput;
SELECT paradedb.searchqueryinput_in('"all"');
SELECT paradedb.disjunction_max(ARRAY[paradedb.all()]);

-- Citus sends the planner's scan filter to a worker. The paradedb.* calls in it are not V1 usage.
DO $$
DECLARE
    plan json;
    ids integer[];
BEGIN
    SET LOCAL paradedb.enable_custom_scan = off;
    EXECUTE 'EXPLAIN (FORMAT JSON) SELECT id FROM v1_api_items WHERE body ||| body' INTO plan;
    EXECUTE format('SELECT ARRAY(SELECT id FROM v1_api_items WHERE %s ORDER BY id)',
                   plan #>> '{0,Plan,Filter}') INTO ids;
    ASSERT ids = ARRAY[1, 2], 'the replayed filter must match both rows';
END;
$$;

-- Legacy indexes remain usable in error mode.
SET paradedb.planner_warnings = 'off';
SELECT id FROM v1_api_items WHERE id @@@ paradedb.term('body', 'shoes');
SET plan_cache_mode = force_generic_plan;
PREPARE v1_api_search(text) AS
SELECT id FROM v1_api_items WHERE id @@@ paradedb.term('body', $1);
EXECUTE v1_api_search('shoes');

SET paradedb.planner_warnings = 'error';
EXECUTE v1_api_search('shoes');
PREPARE v1_api_literal AS SELECT paradedb.all();
EXPLAIN (COSTS OFF) EXECUTE v1_api_literal;
EXECUTE v1_api_literal;
DEALLOCATE v1_api_literal;
EXPLAIN (ANALYZE, COSTS OFF) SELECT paradedb.all();
-- One error lists every deprecated feature of the statement.
SELECT id, paradedb.score(id), paradedb.snippet(body)
FROM v1_api_items WHERE id @@@ paradedb.term('body', 'shoes');
ALTER INDEX v1_api_idx SET (key_field = 'id', text_fields = '{}');
ALTER INDEX v1_api_idx SET (text_fields = '{}');
ALTER INDEX v1_api_idx SET (mutable_segment_rows = 0);
REINDEX INDEX v1_api_idx;
SELECT id FROM v1_api_items WHERE body ||| 'shoes' AND id = 1;
SELECT id FROM v1_api_items WHERE v1_api_items @@@ pdb.parse('body:shoes');
SELECT id, pdb.score(id) FROM v1_api_items
WHERE v1_api_items @@@ pdb.all()::pdb.const(0) ORDER BY id;
SELECT pdb.more_like_this(document => '{"body": "running shoes"}') IS NOT NULL AS has_query;
SELECT paradedb.index_fields('v1_api_idx') IS NOT NULL AS has_fields;

CREATE FUNCTION public.all() RETURNS integer LANGUAGE sql IMMUTABLE RETURN 1;
SELECT public.all();
DROP FUNCTION public.all();

SET paradedb.planner_warnings = 'off';
ALTER INDEX v1_api_idx SET (key_field = 'id');
SELECT paradedb.all();
DEALLOCATE v1_api_search;
DROP TABLE v1_api_items;
RESET plan_cache_mode;
RESET paradedb.planner_warnings;
