CREATE FUNCTION pdb.s3_storage(profile text)
RETURNS TABLE (active_bytes bigint, unreferenced_bytes bigint, local_index_bytes bigint)
AS 'MODULE_PATHNAME', 's3_storage_wrapper' LANGUAGE c STRICT;
