\echo Use "ALTER EXTENSION pg_search UPDATE TO '0.28.5'" to load this file. \quit

-- ============================================================================
-- Fragment: 8243.dismax.sql
-- ============================================================================
CREATE FUNCTION pdb.dismax_typmod_in(parts cstring[]) RETURNS integer
    AS 'MODULE_PATHNAME', 'dismax_typmod_in_wrapper' LANGUAGE c IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION pdb.dismax_typmod_out(typmod integer) RETURNS cstring
    AS 'MODULE_PATHNAME', 'dismax_typmod_out_wrapper' LANGUAGE c IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION pdb.dismax_query(queries searchqueryinput[], typmod integer)
    RETURNS searchqueryinput
    AS 'MODULE_PATHNAME', 'dismax_query_wrapper' LANGUAGE c IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION pdb.dismax_support(arg internal) RETURNS internal
    AS 'MODULE_PATHNAME', 'dismax_support_wrapper' LANGUAGE c IMMUTABLE PARALLEL SAFE;

CREATE TYPE pdb.dismax;
CREATE FUNCTION pdb.dismax_in(cstring) RETURNS pdb.dismax
    AS 'boolin' LANGUAGE internal IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION pdb.dismax_out(pdb.dismax) RETURNS cstring
    AS 'boolout' LANGUAGE internal IMMUTABLE STRICT PARALLEL SAFE;
CREATE TYPE pdb.dismax (
    INPUT = pdb.dismax_in, OUTPUT = pdb.dismax_out, LIKE = boolean,
    TYPMOD_IN = pdb.dismax_typmod_in, TYPMOD_OUT = pdb.dismax_typmod_out
);
CREATE FUNCTION pdb.bool_to_dismax(boolean, integer) RETURNS pdb.dismax
    AS 'MODULE_PATHNAME', 'dismax_unplanned_wrapper' LANGUAGE c IMMUTABLE STRICT PARALLEL SAFE;
CREATE FUNCTION pdb.dismax_to_bool(pdb.dismax) RETURNS boolean
    AS 'MODULE_PATHNAME', 'dismax_unplanned_wrapper' LANGUAGE c IMMUTABLE STRICT PARALLEL SAFE
    SUPPORT pdb.dismax_support;
CREATE CAST (boolean AS pdb.dismax) WITH FUNCTION pdb.bool_to_dismax(boolean, integer);
CREATE CAST (pdb.dismax AS boolean) WITH FUNCTION pdb.dismax_to_bool(pdb.dismax) AS ASSIGNMENT;
