\echo Use "ALTER EXTENSION pg_search UPDATE TO '0.28.0'" to load this file. \quit

-- Bridge v0.27.2 (which backported 7648.pdb_vector.sql after v0.28.0 was cut)
-- onto the v0.28.0 schema by applying the remaining v0.27.1 -> v0.28.0 fragments.

-- ============================================================================
-- Fragment: 7175.prox_not.sql
-- ============================================================================
CREATE FUNCTION pdb."prox_not"(
    "include" pdb.ProximityClause,
    "exclude" pdb.ProximityClause,
    "pre_distance" INT DEFAULT NULL,
    "post_distance" INT DEFAULT NULL
) RETURNS pdb.ProximityClause
IMMUTABLE PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'prox_not_wrapper';

-- ============================================================================
-- Fragment: 7672.remove_term_set_aggregate.sql
-- ============================================================================
DROP AGGREGATE IF EXISTS pdb.term_set(bigint);
DROP FUNCTION IF EXISTS pdb.term_set_agg_i_64_term_set_agg_i_64_state(internal, bigint);
DROP FUNCTION IF EXISTS pdb.term_set_agg_i_64_term_set_agg_i_64_combine(internal, internal);
DROP FUNCTION IF EXISTS pdb.term_set_agg_i_64_term_set_agg_i_64_finalize(internal);
