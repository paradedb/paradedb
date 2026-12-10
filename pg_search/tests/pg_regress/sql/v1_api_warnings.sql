-- Check V1 diagnostics before planner rewrites.
\set VERBOSITY default
\pset format unaligned
-- pg_search looks up the citext type once per backend. Create citext before the first index.
CREATE EXTENSION IF NOT EXISTS citext;
SHOW paradedb.planner_warnings;
CREATE TABLE v1_api_items (id integer PRIMARY KEY, body text);
INSERT INTO v1_api_items VALUES (1, 'running shoes'), (2, 'walking boots');
CREATE INDEX v1_api_idx ON v1_api_items USING bm25 (id, body)
WITH (key_field = 'id', text_fields = '{"body": {"tokenizer": {"type": "default"}}}');

-- key_field and datetime_fields no longer have an effect. An index with them is still built.
CREATE TABLE v1_api_noop (id integer, body text, created_at timestamptz);
INSERT INTO v1_api_noop VALUES (NULL, 'running shoes', '2026-01-01');
CREATE INDEX v1_api_noop_idx ON v1_api_noop USING paradedb (body, created_at)
WITH (key_field = 'nonexistent', datetime_fields = '{"created_at": {"fast": true}}');
SELECT body FROM v1_api_noop WHERE body ||| 'shoes' AND created_at >= '2026-01-01';
DROP TABLE v1_api_noop;

SELECT id, pdb.score(id) = paradedb.score(id) AS same_score,
       paradedb.snippet(body) AS snippet
FROM v1_api_items WHERE id @@@ paradedb.term('body', 'shoes');

WITH matches AS (
    SELECT id FROM v1_api_items WHERE body @@@ pdb.match('shoes')
)
SELECT id FROM matches;

SELECT id FROM v1_api_items WHERE id @@@ paradedb.term_with_operator('body', '=', 'shoes'::text);
-- A citext value has its own branch in this function, and no pdb form reaches it.
SELECT id FROM v1_api_items WHERE id @@@ paradedb.term_with_operator('body', '=', 'shoes'::citext);

-- Check V1 literals and builders.
SELECT '{"all":null}'::paradedb.searchqueryinput;
SELECT '{"all":null}'::jsonb::paradedb.searchqueryinput;
SELECT paradedb.searchqueryinput_in('"all"');
SELECT paradedb.disjunction_max(ARRAY[paradedb.all()]);
-- The V1 DisMax and pdb.disjunction_max give the same score.
SELECT id, pdb.score(id) FROM v1_api_items
WHERE id @@@ paradedb.disjunction_max(
    tie_breaker => 0.75,
    disjuncts => ARRAY[
        paradedb.boost(2.0, paradedb.match('body', 'shoes')),
        paradedb.match('body', 'running')
    ]
);
SELECT id, pdb.score(id) FROM v1_api_items
WHERE body @@@ pdb.disjunction_max(
    tie_breaker => 0.75,
    disjuncts => ARRAY[pdb.match('shoes')::pdb.boost(2), pdb.match('running')]
);

-- Check the V1 name of a diagnostic function.
SELECT count(*) AS segments FROM paradedb.index_info('v1_api_idx');

-- The planner does not run for the procedure of a CALL. Check the V1 name of a procedure.
CALL paradedb.create_paradedb_test_table(schema_name => 'public', table_name => 'v1_api_test_table');
DROP TABLE v1_api_test_table;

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
-- Each diagnostic function has a V1 name in the paradedb schema.
SELECT paradedb.schema('v1_api_idx'), paradedb.index_fields('v1_api_idx'),
       paradedb.index_info('v1_api_idx'), paradedb.vector_info('v1_api_idx', 'body'),
       paradedb.vector_config('v1_api_idx', 'body'), paradedb.vector_clusters('v1_api_idx', 'body'),
       paradedb.vector_estimator_info('v1_api_idx', 'body'), paradedb.vector_dims('[1,2]'),
       paradedb.merge_info('v1_api_idx'), paradedb.vacuum_info('v1_api_idx'),
       paradedb.layer_sizes('v1_api_idx'), paradedb.background_layer_sizes('v1_api_idx'),
       paradedb.combined_layer_sizes('v1_api_idx'), paradedb.storage_info('v1_api_idx'),
       paradedb.page_info('v1_api_idx', 0), paradedb.find_ctid('v1_api_idx', '(0,1)'),
       paradedb.index_created_at('v1_api_idx'), paradedb.index_created_by('v1_api_idx'),
       paradedb.version_info(), paradedb.merge_lock_garbage_collect('v1_api_idx'),
       paradedb.is_merging('v1_api_idx'), paradedb.validate_checksum('v1_api_idx'),
       paradedb.force_merge('v1_api_idx', 1), paradedb.fsm_info('v1_api_idx'),
       paradedb.fsm_size('v1_api_idx'), paradedb.reset_bgworker_state('v1_api_idx'),
       paradedb.bgmerger_state('v1_api_idx'), paradedb.random_words(1);
CALL paradedb.create_paradedb_test_table(schema_name => 'public', table_name => 'v1_api_test_table');
ALTER INDEX v1_api_idx SET (key_field = 'id', text_fields = '{}');
ALTER INDEX v1_api_idx SET (text_fields = '{}');
ALTER INDEX v1_api_idx SET (mutable_segment_rows = 0);
REINDEX INDEX v1_api_idx;
SELECT id FROM v1_api_items WHERE body ||| 'shoes' AND id = 1;
SELECT id FROM v1_api_items WHERE v1_api_items @@@ pdb.parse('body:shoes');
SELECT id, pdb.score(id) FROM v1_api_items
WHERE v1_api_items @@@ pdb.all()::pdb.const(0) ORDER BY id;
SELECT pdb.more_like_this(document => '{"body": "running shoes"}') IS NOT NULL AS has_query;
SELECT pdb.index_fields('v1_api_idx') IS NOT NULL AS has_fields;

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
