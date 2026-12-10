CREATE FUNCTION pdb."boolean"(
    "must" pdb.query[] DEFAULT ARRAY[]::pdb.query[],
    "should" pdb.query[] DEFAULT ARRAY[]::pdb.query[],
    "must_not" pdb.query[] DEFAULT ARRAY[]::pdb.query[],
    "minimum_should_match" INT DEFAULT NULL
) RETURNS pdb.query
IMMUTABLE PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'pdb_boolean_wrapper';
