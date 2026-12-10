-- A schema move keeps the OID, so the operators, casts, types, triggers and access methods
-- that use these functions stay valid.
ALTER FUNCTION paradedb._pgvector_compatibility(boolean, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb._pgvector_extension_event() SET SCHEMA pdb;
DO $compat$ BEGIN PERFORM pdb._pgvector_compatibility(true); END $compat$;
