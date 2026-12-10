-- A schema move keeps the OID, so the operators, casts, types, triggers and access methods
-- that use these functions stay valid.
ALTER FUNCTION paradedb._pgvector_compatibility(boolean, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb._pgvector_extension_event() SET SCHEMA pdb;
DO $compat$ BEGIN PERFORM pdb._pgvector_compatibility(true); END $compat$;

ALTER FUNCTION paradedb.atatat_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.lhs_prox(pdb.proximityclause, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.lhs_prox_in_order(pdb.proximityclause, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.placeholder_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.rhs_prox(pdb.proximityclause, pdb.proximityclause) SET SCHEMA pdb;
ALTER FUNCTION paradedb.rhs_prox_in_order(pdb.proximityclause, pdb.proximityclause) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_field_query_input(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_array(anyelement, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_boost(anyelement, pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_fuzzy(anyelement, pdb.fuzzy) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_pdb_query(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_array(anyelement, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_boost(anyelement, pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_fuzzy(anyelement, pdb.fuzzy) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_pdb_query(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_parse(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_array(anyelement, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_boost(anyelement, pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_pdb_query(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_slop(anyelement, pdb.slop) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_proximity_clause(anyelement, pdb.proximityclause) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_array(anyelement, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_boost(anyelement, pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_fuzzy(anyelement, pdb.fuzzy) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_pdb_query(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_support(internal) SET SCHEMA pdb;
