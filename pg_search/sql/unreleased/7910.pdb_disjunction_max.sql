CREATE FUNCTION pdb."disjunction_max"(
    "disjuncts" pdb.query[],
    "tie_breaker" real DEFAULT NULL
) RETURNS pdb.query
IMMUTABLE PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'pdb_disjunction_max_wrapper';
