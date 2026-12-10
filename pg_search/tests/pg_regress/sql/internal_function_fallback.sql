\i common/common_setup.sql

-- The extension calls these functions by name. A database that has not run
-- ALTER EXTENSION pg_search UPDATE has them in the paradedb schema.
CREATE TABLE fallback_rules (rule pdb.synonym_rule NOT NULL);
INSERT INTO fallback_rules VALUES ('sofa, couch');
CREATE INDEX fallback_rules_idx ON fallback_rules USING paradedb (rule);

CREATE TABLE fallback_items (id int PRIMARY KEY, body text NOT NULL, keep boolean NOT NULL DEFAULT true);
INSERT INTO fallback_items VALUES (1, 'red couch'), (2, 'leather sofa'), (3, 'oak table');
CREATE INDEX fallback_items_idx ON fallback_items USING paradedb (id, body) WHERE keep;

BEGIN;
ALTER FUNCTION pdb.match_conjunction_search_query_input(paradedb.fieldname, pdb.query) SET SCHEMA paradedb;
ALTER FUNCTION pdb.match_disjunction_search_query_input(paradedb.fieldname, pdb.query) SET SCHEMA paradedb;
ALTER FUNCTION pdb.term_search_query_input(paradedb.fieldname, pdb.query) SET SCHEMA paradedb;
ALTER FUNCTION pdb.phrase_search_query_input(paradedb.fieldname, pdb.query) SET SCHEMA paradedb;
ALTER FUNCTION pdb.expand_with_index(text, regclass) SET SCHEMA paradedb;
ALTER FUNCTION pdb.ctid_is_valid(tid) SET SCHEMA paradedb;
ALTER FUNCTION pdb.xmin_is_visible(xid, oid, tid) SET SCHEMA paradedb;
ALTER FUNCTION pdb._save_typmod(text[]) SET SCHEMA paradedb;
ALTER FUNCTION pdb._pgvector_compatibility(boolean, text[]) SET SCHEMA paradedb;

-- Each search operator with a right-hand side that the planner cannot fold.
SET LOCAL plan_cache_mode = force_generic_plan;
PREPARE fallback_any(text) AS SELECT id FROM fallback_items
WHERE keep AND body ||| (SELECT pdb.expand($1, rule) FROM fallback_rules) ORDER BY id;
EXPLAIN (COSTS OFF) EXECUTE fallback_any('sofa');
EXECUTE fallback_any('sofa');
PREPARE fallback_all(text) AS SELECT id FROM fallback_items
WHERE keep AND body &&& (SELECT pdb.expand($1, rule) FROM fallback_rules) ORDER BY id;
EXECUTE fallback_all('red sofa');
PREPARE fallback_term(text) AS SELECT id FROM fallback_items
WHERE keep AND body === $1::pdb.boost(2) ORDER BY id;
EXECUTE fallback_term('sofa');
PREPARE fallback_phrase(text) AS SELECT id FROM fallback_items
WHERE keep AND body ### (SELECT pdb.expand($1, rule) FROM fallback_rules) ORDER BY id;
EXECUTE fallback_phrase('red sofa');

-- A search predicate that runs as a scan filter.
SELECT explain_redact_oid($$SELECT id FROM fallback_items WHERE body ||| 'couch' ORDER BY id$$);
SELECT id FROM fallback_items WHERE body ||| 'couch' ORDER BY id;

-- A tokenizer option that the typmod cache does not have yet.
SELECT 'Red Couch'::pdb.simple('alias=internal_function_fallback')::text[];
SELECT count(*) FROM paradedb._typmod_cache WHERE typmod = ARRAY['alias=internal_function_fallback'];

-- DROP SCHEMA fires the pgvector compatibility event trigger.
CREATE SCHEMA internal_function_fallback;
DROP SCHEMA internal_function_fallback;
ROLLBACK;

DROP TABLE fallback_items, fallback_rules;
