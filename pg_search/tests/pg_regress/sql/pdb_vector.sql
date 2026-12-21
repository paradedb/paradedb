SET client_min_messages = warning;
CREATE EXTENSION IF NOT EXISTS pg_search;
SET max_parallel_workers_per_gather = 0;

-- Parsing, array conversions, dimension checks, and rejection of invalid values
SELECT '[1, 2.5, -3e-2]'::pdb.vector AS vector,
       format_type('pdb.vector'::regtype, 3) AS vector_type;
SELECT ARRAY[1, 2, 3]::real[]::pdb.vector(3)::real[] AS floats;
SELECT ARRAY[1, 2, 3]::double precision[]::pdb.vector(3) AS vector;
SELECT '[1,2]'::pdb.vector(3);
SELECT '[1,2]'::pdb.vector::pdb.vector(3);
SELECT '[]'::pdb.vector;
SELECT '[1,]'::pdb.vector;
SELECT '[NaN]'::pdb.vector;
SELECT '[Infinity]'::pdb.vector;
SELECT '[1] trailing'::pdb.vector;
SELECT ARRAY[1, NULL]::real[]::pdb.vector;
SELECT ARRAY[[1, 2], [3, 4]]::real[]::pdb.vector;
SELECT ARRAY[1e100]::double precision[]::pdb.vector;
SELECT '[1]'::pdb.vector(0);
SELECT '[1]'::pdb.vector(16001);
SELECT '[1]'::pdb.vector(1, 2);

-- Lexicographic comparisons and signed-zero equality
SELECT '[1,2]'::pdb.vector < '[1,3]'::pdb.vector AS element_order,
       '[1,2]'::pdb.vector < '[1,2,0]'::pdb.vector AS prefix_order,
       '[0]'::pdb.vector = '[-0]'::pdb.vector AS equal_zero;

-- Distance operators and dimension mismatch validation
SELECT '[1,0]'::pdb.vector <-> '[4,4]' AS l2,
       '[1,2]'::pdb.vector <#> '[3,4]' AS negative_inner_product,
       '[1,0]'::pdb.vector <=> '[0,1]' AS cosine;
SELECT '[1,0]'::pdb.vector <-> '[1]';
SELECT '[3e38,0]'::pdb.vector <=> '[3e38,0]' AS large_cosine,
       '[1e-40,0]'::pdb.vector <=> '[1e-40,0]' AS tiny_cosine,
       '[0,0]'::pdb.vector <=> '[0,0]' AS zero_cosine;

-- Binary output and text round trips
SELECT encode(pdb.vector_send('[1,2]'::pdb.vector), 'hex') AS binary;
SELECT proisstrict AS receive_is_strict
FROM pg_proc WHERE oid = 'pdb.vector_recv(internal,oid,integer)'::regprocedure;
SELECT '[1.2345678,1e-40,3.4028235e38]'::pdb.vector::text::pdb.vector
       = '[1.2345678,1e-40,3.4028235e38]'::pdb.vector AS text_roundtrip;

-- Base-table scans, short varlena headers, NULLs, and all distance operators
CREATE TABLE scalar_vectors (id integer, vec pdb.vector(3));
INSERT INTO scalar_vectors VALUES (1, '[1,0,0]'), (2, '[0,1,0]'), (3, NULL);
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM scalar_vectors ORDER BY vec <-> '[1,0,0]' LIMIT 2;
SELECT id, pdb.vector_dims(vec) AS dimensions,
       vec <-> vec AS l2, vec <#> vec AS negative_inner_product,
       vec <=> vec AS cosine, pdb.vector_cmp(vec, vec) AS comparison
FROM scalar_vectors ORDER BY id;
DROP TABLE scalar_vectors;

-- Native vector indexing and TopK planning
CREATE TABLE native_vectors (id integer PRIMARY KEY, label text, vec pdb.vector(3));
INSERT INTO native_vectors VALUES
    (1, 'one', '[1,0,0]'), (2, 'two', '[0,2,0]'),
    (3, 'three', '[-1,0,0]'), (4, 'four', '[2,1,0]');
CREATE INDEX native_vectors_idx ON native_vectors USING paradedb
    (id, label, vec pdb.vector_cosine_ops) WITH (target_segment_count = 1);
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM native_vectors WHERE id @@@ pdb.all() ORDER BY vec <=> '[1,0,0]' LIMIT 3;
SELECT id FROM native_vectors WHERE id @@@ pdb.all() ORDER BY vec <=> '[1,0,0]' LIMIT 3;

-- Prepared queries and array-valued query vectors
SET plan_cache_mode = force_generic_plan;
PREPARE native_nearest(pdb.vector) AS
SELECT id FROM native_vectors WHERE id @@@ pdb.all() ORDER BY vec <=> $1 LIMIT 3;
EXPLAIN (COSTS OFF, TIMING OFF)
EXECUTE native_nearest('[1,0,0]');
EXECUTE native_nearest('[1,0,0]');
EXECUTE native_nearest('[0.1,1,0]');
DEALLOCATE native_nearest;
RESET plan_cache_mode;
SELECT id FROM native_vectors WHERE id @@@ pdb.all()
ORDER BY vec <=> ARRAY[1,0,0]::real[]::pdb.vector LIMIT 3;

-- A scalar subquery supplies the query vector at execution time.
\pset format unaligned
SET plan_cache_mode = force_generic_plan;
PREPARE native_nearest_by_id(integer) AS
SELECT id FROM native_vectors
ORDER BY vec <=> (SELECT vec FROM native_vectors WHERE id = $1) LIMIT 2;
DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) EXECUTE native_nearest_by_id(1)' INTO plan;
    ASSERT plan @? '$.** ? (@."Exec Method" == "TopKScanExecState" && @."   TopK Order By" == "vec <=> vector asc")';
END;
$$;
EXECUTE native_nearest_by_id(1);
EXECUTE native_nearest_by_id(2);
DEALLOCATE native_nearest_by_id;

PREPARE native_nulls_first(pdb.vector) AS
SELECT id FROM native_vectors ORDER BY vec <=> $1 NULLS FIRST LIMIT 1;
DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) EXECUTE native_nulls_first(''[1,0,0]'')' INTO plan;
    ASSERT plan @? '$.** ? (@."Node Type" == "Sort")';
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) SELECT id FROM native_vectors ORDER BY vec <=> ''[1,0,0]'' DESC LIMIT 1' INTO plan;
    ASSERT plan @? '$.** ? (@."Node Type" == "Sort")';
END;
$$;
DEALLOCATE native_nulls_first;
RESET plan_cache_mode;

-- Plain filters allow TopK, but DISTINCT prevents LIMIT pushdown.
DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (COSTS OFF, FORMAT JSON) SELECT id FROM native_vectors WHERE id > 1 ORDER BY vec <=> ''[1,0,0]'' DESC LIMIT 1' INTO plan;
    ASSERT plan @? '$.** ? (@."Node Type" == "Sort")';
END;
$$;
DO $$
BEGIN
    EXECUTE 'EXPLAIN SELECT DISTINCT vec <=> ''[1,0,0]'' AS distance FROM native_vectors ORDER BY distance DESC LIMIT 1';
END;
$$;

-- Rescan with a cast InitPlan result that alternates between a vector and NULL.
PREPARE native_nearest_lateral AS
SELECT source.id AS source_id, nearest.id AS nearest_id, nearest.distance IS NULL AS null_distance
FROM (VALUES (1), (0), (2)) AS source(id)
CROSS JOIN LATERAL (
    SELECT d.id, d.vec <=> (SELECT q.vec::text FROM native_vectors q WHERE q.id = source.id)::pdb.vector AS distance
    FROM native_vectors d
    ORDER BY distance, d.id DESC
    LIMIT 1
) nearest
ORDER BY source.id;
DO $$
DECLARE
    plan jsonb;
BEGIN
    EXECUTE 'EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, FORMAT JSON) EXECUTE native_nearest_lateral' INTO plan;
    ASSERT plan @? '$.** ? (@."Exec Method" == "TopKScanExecState" && @."Actual Loops" == 3 && @."   TopK Order By" == "vec <=> vector asc, id desc")';
END;
$$;
EXECUTE native_nearest_lateral;
DEALLOCATE native_nearest_lateral;

SELECT id FROM native_vectors
ORDER BY vec <=> (SELECT vec FROM native_vectors WHERE id <= 2) LIMIT 3;
\pset format aligned

-- Updates and reindexing
UPDATE native_vectors SET vec = '[3,0.5,0]' WHERE id = 2;
SELECT id FROM native_vectors WHERE id @@@ pdb.all() ORDER BY vec <=> '[0.1,1,0]' LIMIT 3;
REINDEX INDEX native_vectors_idx;
SELECT id FROM native_vectors WHERE id @@@ pdb.all() ORDER BY vec <=> '[0.1,1,0]' LIMIT 3;

-- Default L2 and explicit inner-product opclasses
DROP INDEX native_vectors_idx;
CREATE INDEX native_vectors_idx ON native_vectors USING paradedb (id, vec);
SELECT id FROM native_vectors WHERE id @@@ pdb.all() ORDER BY vec <-> '[1,0,0]' LIMIT 3;
DROP INDEX native_vectors_idx;
CREATE INDEX native_vectors_idx ON native_vectors USING paradedb (id, vec pdb.vector_ip_ops);
SELECT id FROM native_vectors WHERE id @@@ pdb.all() ORDER BY vec <#> '[1,0,0]' LIMIT 3;
-- A partial index that excludes some requested rows cannot serve the sort.
DROP INDEX native_vectors_idx;
CREATE INDEX native_vectors_idx ON native_vectors USING paradedb (id, vec pdb.vector_cosine_ops) WHERE id > 1;
DO $$
BEGIN
    EXECUTE 'EXPLAIN SELECT id FROM native_vectors ORDER BY vec <=> ''[1,0,0]'' DESC LIMIT 1';
END;
$$;
DROP TABLE native_vectors;

-- Large vectors stored through TOAST
CREATE TABLE native_vector_toast (vec pdb.vector(1024));
INSERT INTO native_vector_toast
SELECT array_agg((i % 13)::real ORDER BY i)::pdb.vector FROM generate_series(1,1024) i;
SELECT pdb.vector_dims(vec) AS dimensions,
       vec = vec::text::pdb.vector AS text_roundtrip,
       vec <-> vec AS self_distance,
       vec <#> vec AS negative_inner_product,
       vec <=> vec AS cosine FROM native_vector_toast;
ALTER TABLE native_vector_toast ALTER COLUMN vec SET STORAGE EXTENDED;
ALTER TABLE native_vector_toast ALTER COLUMN vec SET COMPRESSION pglz;
TRUNCATE native_vector_toast;
INSERT INTO native_vector_toast
SELECT array_agg((i % 13)::real ORDER BY i)::pdb.vector FROM generate_series(1,1024) i;
SELECT pdb.vector_dims(vec) AS dimensions,
       vec = vec::text::pdb.vector AS text_roundtrip,
       vec <-> vec AS self_distance,
       vec <#> vec AS negative_inner_product,
       vec <=> vec AS cosine FROM native_vector_toast;
DROP TABLE native_vector_toast;

SET client_min_messages = warning;

-- Isolated database for extension installation, removal, and schema relocation checks
SELECT current_database() AS orig_db \gset
CREATE DATABASE pdb_vector_lifecycle TEMPLATE template0;
\set QUIET 1
\c pdb_vector_lifecycle
\set QUIET 0
\set VERBOSITY terse
SET client_min_messages = warning;
SET max_parallel_workers_per_gather = 0;

-- Native vector search without pgvector installed
CREATE EXTENSION pg_search;
SELECT EXISTS (SELECT FROM pg_extension WHERE extname = 'vector') AS pgvector_installed;

-- Sample embeddings always use the native vector type
CALL pdb.create_paradedb_test_table(table_name => 'mock_items', schema_name => 'public');
SELECT format_type(atttypid, atttypmod) AS embedding_type
FROM pg_attribute WHERE attrelid = 'mock_items'::regclass AND attname = 'embedding';
SELECT count(*) AS rows, bool_and(pdb.vector_dims(embedding) = 8) AS dimensions_match
FROM mock_items;
DROP TABLE mock_items;
CREATE TABLE native_vectors (id integer PRIMARY KEY, embedding pdb.vector(3));
INSERT INTO native_vectors VALUES (1, '[1,0,0]'), (2, '[0,1,0]');
CREATE INDEX native_vectors_idx ON native_vectors
USING paradedb (id, embedding pdb.vector_cosine_ops);
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM native_vectors WHERE id @@@ pdb.all()
ORDER BY embedding <=> '[1,0,0]' LIMIT 2;
SELECT id FROM native_vectors WHERE id @@@ pdb.all()
ORDER BY embedding <=> '[1,0,0]' LIMIT 2;

-- Automatic compatibility registration when pgvector is installed after pg_search
CREATE EXTENSION vector;

-- Sample embeddings remain native when pgvector is installed
CALL pdb.create_paradedb_test_table(table_name => 'mock_items', schema_name => 'public');
SELECT format_type(atttypid, atttypmod) AS embedding_type
FROM pg_attribute WHERE attrelid = 'mock_items'::regclass AND attname = 'embedding';
SELECT count(*) AS rows, bool_and(pdb.vector_dims(embedding) = 8) AS dimensions_match
FROM mock_items;
DROP TABLE mock_items;

-- Unrelated DROP OWNED preserves extension-owned compatibility casts
CREATE ROLE pdb_vector_dropper;
SET ROLE pdb_vector_dropper;
DROP OWNED BY CURRENT_USER;
RESET ROLE;
DROP ROLE pdb_vector_dropper;
SELECT count(*) AS extension_owned_casts
FROM pg_cast c JOIN pg_depend d ON d.classid = 'pg_cast'::regclass AND d.objid = c.oid
WHERE d.deptype = 'e' AND d.refobjid = (SELECT oid FROM pg_extension WHERE extname = 'pg_search')
  AND ((c.castsource = 'vector'::regtype AND c.casttarget = 'pdb.vector'::regtype)
    OR (c.castsource = 'pdb.vector'::regtype AND c.casttarget = 'vector'::regtype));

-- Pgvector indexing and TopK planning through a binary-compatible cast
CREATE TABLE compatible_vectors (id integer PRIMARY KEY, embedding vector(3));
INSERT INTO compatible_vectors SELECT * FROM native_vectors;
CREATE INDEX compatible_vectors_idx ON compatible_vectors
USING paradedb (id, embedding vector_cosine_ops);
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM compatible_vectors WHERE id @@@ pdb.all()
ORDER BY embedding::pdb.vector <=> '[1,0,0]'::pdb.vector LIMIT 2;
SELECT id FROM compatible_vectors WHERE id @@@ pdb.all()
ORDER BY embedding::pdb.vector <=> '[1,0,0]'::pdb.vector LIMIT 2;

-- Binary COPY from pgvector to native vectors, NULLs, and dimension validation
INSERT INTO compatible_vectors VALUES (3, NULL);
SELECT current_setting('data_directory') || '/pdb_vector_lifecycle.copy' AS vector_copy_path \gset
COPY compatible_vectors TO :'vector_copy_path' (FORMAT BINARY);
CREATE TABLE binary_vectors (id integer, embedding pdb.vector(3));
COPY binary_vectors FROM :'vector_copy_path' (FORMAT BINARY);
SELECT * FROM binary_vectors ORDER BY id;
CREATE TABLE wrong_dimensions (id integer, embedding pdb.vector(2));
COPY wrong_dimensions FROM :'vector_copy_path' (FORMAT BINARY);

-- Dropping pgvector preserves native columns and indexes; reinstall restores compatibility
DROP TABLE compatible_vectors;
DROP EXTENSION vector CASCADE;
SELECT id FROM native_vectors WHERE id @@@ pdb.all()
ORDER BY embedding <=> '[1,0,0]' LIMIT 2;
CREATE EXTENSION vector;
SELECT '[1,2,3]'::vector::pdb.vector AS native;

-- Dropping pg_search preserves pgvector
DROP EXTENSION pg_search CASCADE;
SELECT EXISTS (SELECT FROM pg_extension WHERE extname = 'vector') AS pgvector_preserved;

-- Reinstalling pg_search restores compatibility and native vector search
CREATE EXTENSION pg_search;
SELECT '[1,2,3]'::vector::pdb.vector AS native;
CREATE TABLE recreated_native_vectors (id integer PRIMARY KEY, embedding pdb.vector(3));
INSERT INTO recreated_native_vectors VALUES (1, '[1,0,0]');
CREATE INDEX recreated_native_vectors_idx ON recreated_native_vectors
USING paradedb (id, embedding pdb.vector_cosine_ops);
SELECT id FROM recreated_native_vectors WHERE id @@@ pdb.all()
ORDER BY embedding <=> '[1,0,0]' LIMIT 1;
DROP EXTENSION pg_search CASCADE;
DROP EXTENSION vector;

SET max_parallel_workers_per_gather = 0;

-- Pgvector installed before pg_search, custom schemas, and extension relocation
CREATE SCHEMA vector_ext;
CREATE EXTENSION vector WITH SCHEMA vector_ext;
CREATE EXTENSION pg_search;
CREATE SCHEMA vector_moved;
ALTER EXTENSION vector SET SCHEMA vector_moved;
SELECT '[1,2,3]'::vector_moved.vector::pdb.vector AS native;
ALTER EXTENSION vector SET SCHEMA vector_ext;
CREATE TABLE relocated_vectors (id integer PRIMARY KEY, embedding vector_ext.vector(3));
INSERT INTO relocated_vectors VALUES (1, '[1,0,0]'), (2, '[0,1,0]');
CREATE INDEX relocated_vectors_idx ON relocated_vectors
USING paradedb (id, embedding vector_ext.vector_cosine_ops);
CREATE TABLE relocated_native_vectors (id integer PRIMARY KEY, embedding pdb.vector(3));
INSERT INTO relocated_native_vectors SELECT * FROM relocated_vectors;
CREATE INDEX relocated_native_vectors_idx ON relocated_native_vectors
USING paradedb (id, embedding pdb.vector_cosine_ops);
SELECT vector_ext.vector_send('[1.2345678,1e-40,3.4028235e38]'::vector_ext.vector)
       = pdb.vector_send('[1.2345678,1e-40,3.4028235e38]'::pdb.vector) AS binary_compatible;
EXPLAIN (COSTS OFF, TIMING OFF)
SELECT id FROM relocated_vectors WHERE id @@@ pdb.all()
ORDER BY embedding::pdb.vector <=> '[1,0,0]'::pdb.vector LIMIT 2;
SELECT id FROM relocated_vectors WHERE id @@@ pdb.all()
ORDER BY embedding::pdb.vector <=> '[1,0,0]'::pdb.vector LIMIT 2;

-- Dropping relocated pgvector or its schema preserves native indexes
DROP EXTENSION vector CASCADE;
SELECT id FROM relocated_native_vectors WHERE id @@@ pdb.all()
ORDER BY embedding <=> '[1,0,0]' LIMIT 2;
CREATE EXTENSION vector WITH SCHEMA vector_ext;
SELECT '[1,2,3]'::vector_ext.vector::pdb.vector AS native;
DROP SCHEMA vector_ext CASCADE;
SELECT id FROM relocated_native_vectors WHERE id @@@ pdb.all()
ORDER BY embedding <=> '[1,0,0]' LIMIT 2;
CREATE SCHEMA vector_ext;
CREATE EXTENSION vector WITH SCHEMA vector_ext;
-- Dropping compatibility aliases in public preserves native columns in other schemas
CREATE SCHEMA native_data;
CREATE TABLE native_data.native_vectors (id integer PRIMARY KEY, embedding pdb.vector(3));
INSERT INTO native_data.native_vectors VALUES (1, '[1,0,0]'), (2, '[0,1,0]');
CREATE INDEX native_vectors_idx ON native_data.native_vectors
USING paradedb (id, embedding pdb.vector_cosine_ops);
DROP SCHEMA public CASCADE;
SELECT EXISTS (SELECT FROM pg_extension WHERE extname = 'pg_search') AS pg_search_preserved;
SELECT id FROM native_data.native_vectors WHERE id @@@ pdb.all()
ORDER BY embedding <=> '[1,0,0]' LIMIT 2;
SELECT '[1,2,3]'::vector_ext.vector::pdb.vector AS native;
SELECT count(*) AS extension_owned_casts
FROM pg_cast c JOIN pg_depend d ON d.classid = 'pg_cast'::regclass AND d.objid = c.oid
WHERE d.deptype = 'e' AND d.refobjid = (SELECT oid FROM pg_extension WHERE extname = 'pg_search')
  AND ((c.castsource = 'vector_ext.vector'::regtype AND c.casttarget = 'pdb.vector'::regtype)
    OR (c.castsource = 'pdb.vector'::regtype AND c.casttarget = 'vector_ext.vector'::regtype));
SELECT count(*) AS extension_owned_opclasses
FROM pg_opclass c JOIN pg_depend d ON d.classid = 'pg_opclass'::regclass AND d.objid = c.oid
WHERE c.opcnamespace = 'vector_ext'::regnamespace
  AND d.deptype = 'e' AND d.refobjid = (SELECT oid FROM pg_extension WHERE extname = 'pg_search');
DROP EXTENSION pg_search CASCADE;
SELECT EXISTS (SELECT FROM pg_extension WHERE extname = 'vector') AS pgvector_preserved;

\set QUIET 1
\c :orig_db
\set QUIET 0
DROP DATABASE pdb_vector_lifecycle;
