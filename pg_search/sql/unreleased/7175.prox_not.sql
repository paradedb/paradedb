CREATE FUNCTION pdb."prox_not"(
    "include" pdb.ProximityClause,
    "exclude" pdb.ProximityClause,
    "pre_distance" INT DEFAULT NULL,
    "post_distance" INT DEFAULT NULL
) RETURNS pdb.ProximityClause
IMMUTABLE PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'prox_not_wrapper';
