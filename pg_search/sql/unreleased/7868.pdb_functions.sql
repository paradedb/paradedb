CREATE FUNCTION pdb."schema"(
    "index" regclass
) RETURNS TABLE (
    "name" TEXT,
    "field_type" TEXT,
    "stored" bool,
    "indexed" bool,
    "fast" bool,
    "fieldnorms" bool,
    "expand_dots" bool,
    "tokenizer" TEXT,
    "record" TEXT,
    "normalizer" TEXT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'schema_wrapper';

CREATE FUNCTION pdb."index_fields"(
    "index" regclass
) RETURNS jsonb
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'index_fields_wrapper';

CREATE FUNCTION pdb."layer_sizes"(
    "index" regclass
) RETURNS NUMERIC[]
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'layer_sizes_wrapper';

CREATE FUNCTION pdb."background_layer_sizes"(
    "index" regclass
) RETURNS NUMERIC[]
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'background_layer_sizes_wrapper';

CREATE FUNCTION pdb."combined_layer_sizes"(
    "index" regclass
) RETURNS NUMERIC[]
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'combined_layer_sizes_wrapper';

CREATE FUNCTION pdb."index_created_at"(
    "index" regclass
) RETURNS timestamp with time zone
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'index_created_at_wrapper';

CREATE FUNCTION pdb."index_created_by"(
    "index" regclass
) RETURNS TEXT
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'index_created_by_wrapper';

CREATE FUNCTION pdb."merge_info"(
    "index" regclass
) RETURNS TABLE (
    "index_name" TEXT,
    "pid" INT,
    "xmin" xid,
    "segno" TEXT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'merge_info_wrapper';

CREATE FUNCTION pdb."vacuum_info"(
    "index" regclass
) RETURNS TABLE (
    "index_name" TEXT,
    "segno" TEXT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'vacuum_info_wrapper';

CREATE FUNCTION pdb."index_info"(
    "index" regclass,
    "show_invisible" bool DEFAULT false
) RETURNS TABLE (
    "index_name" TEXT,
    "visible" bool,
    "recyclable" bool,
    "xmax" xid,
    "segno" TEXT,
    "mutable" bool,
    "byte_size" NUMERIC,
    "num_docs" NUMERIC,
    "num_deleted" NUMERIC,
    "termdict_bytes" NUMERIC,
    "postings_bytes" NUMERIC,
    "positions_bytes" NUMERIC,
    "columnar_bytes" NUMERIC,
    "fieldnorms_bytes" NUMERIC,
    "store_bytes" NUMERIC,
    "deletes_bytes" NUMERIC,
    "posting_bitmaps_bytes" NUMERIC
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'index_info_wrapper';

CREATE FUNCTION pdb."vector_info"(
    "index" regclass,
    "field" TEXT
) RETURNS TABLE (
    "segno" TEXT,
    "vector_field" TEXT,
    "vector_format" TEXT,
    "vector_num_vectors" NUMERIC,
    "vector_num_centroids" NUMERIC,
    "vector_min_cluster_size" NUMERIC,
    "vector_max_cluster_size" NUMERIC,
    "vector_avg_cluster_size" double precision,
    "vector_empty_clusters" NUMERIC,
    "vector_total_rows" NUMERIC,
    "vector_router" TEXT,
    "vector_router_levels" INT[],
    "quantized" bool,
    "layers" INT[],
    "quantizer_kinds" TEXT[],
    "bytes_per_row" INT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_info_wrapper';

CREATE FUNCTION pdb."vector_config"(
    "index" regclass,
    "field" TEXT
) RETURNS TABLE (
    "index_oid" oid,
    "quantized" bool,
    "layers" INT[],
    "bytes_per_row" INT,
    "settings_version" INT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_config_wrapper';

CREATE FUNCTION pdb."vector_clusters"(
    "index" regclass,
    "field" TEXT
) RETURNS TABLE (
    "segno" TEXT,
    "cluster_sizes" bigint[]
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_clusters_wrapper';

CREATE FUNCTION pdb."find_ctid"(
    "index" regclass,
    "ctid" tid
) RETURNS TEXT[]
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'find_ctid_wrapper';

CREATE FUNCTION pdb."storage_info"(
    "index" regclass
) RETURNS TABLE (
    "block" bigint,
    "max_offset" INT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'storage_info_wrapper';

CREATE FUNCTION pdb."page_info"(
    "index" regclass,
    "blockno" bigint
) RETURNS TABLE (
    "offsetno" INT,
    "size" INT,
    "visible" bool,
    "recyclable" bool,
    "contents" jsonb
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'page_info_wrapper';

CREATE FUNCTION pdb."version_info"() RETURNS TABLE (
    "version" TEXT,
    "build_mode" TEXT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'version_info_wrapper';

CREATE FUNCTION pdb."merge_lock_garbage_collect"(
    "index" regclass
) RETURNS SETOF INT
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'merge_lock_garbage_collect_wrapper';

CREATE FUNCTION pdb."vector_dims"(
    "input" pdb.vector
) RETURNS INT
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_dims_wrapper';

CREATE FUNCTION pdb.vector_estimator_info(
    index regclass,
    field text,
    queries pdb.vector[] DEFAULT NULL
) RETURNS TABLE(
    depth integer,
    bias real,
    spread real,
    sample_rows integer,
    query_count integer,
    query_source text
)
STABLE PARALLEL UNSAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_estimator_info_internal_wrapper';

CREATE OR REPLACE VIEW paradedb.index_layer_info AS
select relname::text,
       layer_size,
       low,
       high,
       byte_size,
       case when segments = ARRAY [NULL] then 0 else count end       as count,
       case when segments = ARRAY [NULL] then NULL else segments end as segments
from (select relname,
             coalesce(pg_size_pretty(case when low = 0 then null else low end), '') || '..' ||
             coalesce(pg_size_pretty(case when high = 9223372036854775807 then null else high end), '') as layer_size,
             count(*),
             coalesce(sum(byte_size), 0)                                                                as byte_size,
             min(low)                                                                                   as low,
             max(high)                                                                                  as high,
             array_agg(segno)                                                                           as segments
      from (with indexes as (select c.oid::regclass as relname
                             from pg_class c
                                      join pg_index i on i.indexrelid = c.oid
                             where c.relam IN (select oid from pg_am where amhandler = 'paradedb.bm25_handler'::regproc)
                               and i.indisvalid
                               and i.indisready
                               and i.indislive),
                 segments as (select relname, index_info.*
                              from indexes
                                       inner join pdb.index_info(indexes.relname, true) on true),
                 layer_sizes as (select relname, coalesce(lead(unnest) over (), 0) low, unnest as high
                                 from indexes
                                          inner join lateral (select unnest(0 || pdb.layer_sizes(indexes.relname) || 9223372036854775807)
                                                              order by 1 desc) x on true)
            select layer_sizes.relname, layer_sizes.low, layer_sizes.high, segments.segno, segments.byte_size
            from layer_sizes
                     left join segments on layer_sizes.relname = segments.relname and
                                           (byte_size * 1.33)::bigint between low and high) x
      where low < high
      group by relname, low, high
      order by relname, low desc) x;

CREATE OR REPLACE VIEW pdb.index_layer_info AS
select relname::text,
       layer_size,
       low,
       high,
       byte_size,
       case when segments = ARRAY [NULL] then 0 else count end       as count,
       case when segments = ARRAY [NULL] then NULL else segments end as segments
from (select relname,
             coalesce(pg_size_pretty(case when low = 0 then null else low end), '') || '..' ||
             coalesce(pg_size_pretty(case when high = 9223372036854775807 then null else high end), '') as layer_size,
             count(*),
             coalesce(sum(byte_size), 0)                                                                as byte_size,
             min(low)                                                                                   as low,
             max(high)                                                                                  as high,
             array_agg(segno)                                                                           as segments
      from (with indexes as (select c.oid::regclass as relname
                             from pg_class c
                                      join pg_index i on i.indexrelid = c.oid
                             where c.relam IN (select oid from pg_am where amhandler = 'paradedb.bm25_handler'::regproc)
                               and i.indisvalid
                               and i.indisready
                               and i.indislive),
                 segments as (select relname, index_info.*
                              from indexes
                                       inner join pdb.index_info(indexes.relname, true) on true),
                 layer_sizes as (select relname, coalesce(lead(unnest) over (), 0) low, unnest as high
                                 from indexes
                                          inner join lateral (select unnest(0 || pdb.combined_layer_sizes(indexes.relname) || 9223372036854775807)
                                                              order by 1 desc) x on true)
            select layer_sizes.relname, layer_sizes.low, layer_sizes.high, segments.segno, segments.byte_size
            from layer_sizes
                     left join segments on layer_sizes.relname = segments.relname and
                                           (byte_size * 1.33)::bigint between low and high) x
      where low < high
      group by relname, low, high
      order by relname, low desc) x;

CREATE FUNCTION pdb."fsm_info"(
    "index" regclass
) RETURNS TABLE (
    "xid" xid,
    "fsm_blockno" bigint,
    "tag" bigint,
    "free_blockno" bigint
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'fsm_info_wrapper';

CREATE FUNCTION pdb."fsm_size"(
    "index" regclass
) RETURNS bigint
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'fsm_size_wrapper';

CREATE FUNCTION pdb."reset_bgworker_state"(
    "index" regclass
) RETURNS void
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'reset_bgworker_state_wrapper';

CREATE FUNCTION pdb."bgmerger_state"(
    "index" regclass
) RETURNS TABLE (
    "pid" INT,
    "state" TEXT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'bgmerger_state_wrapper';

CREATE FUNCTION pdb."random_words"(
    "num_words" INT
) RETURNS TEXT
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'random_words_wrapper';

CREATE FUNCTION pdb."match_conjunction_search_query_input"(
    "field" FieldName,
    "query" pdb.Query
) RETURNS SearchQueryInput
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'match_conjunction_search_query_input_wrapper';

CREATE FUNCTION pdb."match_disjunction_search_query_input"(
    "field" FieldName,
    "query" pdb.Query
) RETURNS SearchQueryInput
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'match_disjunction_search_query_input_wrapper';

CREATE FUNCTION pdb."term_search_query_input"(
    "field" FieldName,
    "query" pdb.Query
) RETURNS SearchQueryInput
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'term_search_query_input_wrapper';

CREATE FUNCTION pdb."phrase_search_query_input"(
    "field" FieldName,
    "query" pdb.Query
) RETURNS SearchQueryInput
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'phrase_search_query_input_wrapper';

CREATE FUNCTION pdb."expand_with_index"(
    "query" TEXT,
    "index" regclass
) RETURNS pdb.Query
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'expand_with_index_wrapper';

CREATE FUNCTION pdb."ctid_is_valid"(
    "ctid" tid
) RETURNS bool
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'ctid_is_valid_wrapper';

CREATE FUNCTION pdb."xmin_is_visible"(
    "xmin" xid,
    "tableoid" oid,
    "ctid" tid
) RETURNS bool
STRICT STABLE PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'xmin_is_visible_wrapper';

CREATE OR REPLACE PROCEDURE pdb.create_paradedb_test_table(table_name VARCHAR DEFAULT 'bm25_test_table', schema_name VARCHAR DEFAULT 'paradedb', table_type paradedb.TestTable DEFAULT 'Items')
LANGUAGE c AS 'MODULE_PATHNAME', 'create_paradedb_test_table_wrapper';

CREATE OR REPLACE FUNCTION pdb._save_typmod(typmod_in text[])
RETURNS integer SECURITY DEFINER STRICT VOLATILE PARALLEL UNSAFE
SET search_path = pg_catalog, pg_temp
LANGUAGE plpgsql AS $$
DECLARE
    v_id integer;
BEGIN
    INSERT INTO paradedb._typmod_cache (typmod)
    VALUES (typmod_in)
    ON CONFLICT (typmod) DO NOTHING
    RETURNING id INTO v_id;

    IF v_id IS NOT NULL THEN
        RETURN v_id;
    END IF;

    -- someone else inserted it concurrently, go read it again
    SELECT id INTO v_id
    FROM paradedb._typmod_cache
    WHERE typmod = typmod_in;

    IF v_id IS NULL THEN
        RAISE EXCEPTION 'typmod "%" not found after upsert', typmod_in;
    END IF;

    RETURN v_id;
END;
$$;

-- SchemaBot accepts a DROP only when it names the function as the old extension SQL does.
-- There, pgrx writes its functions with no schema. `_save_typmod` is hand-written with `paradedb`.
DROP FUNCTION IF EXISTS match_conjunction_search_query_input(fieldname, pdb.query);
DROP FUNCTION IF EXISTS match_disjunction_search_query_input(fieldname, pdb.query);
DROP FUNCTION IF EXISTS term_search_query_input(fieldname, pdb.query);
DROP FUNCTION IF EXISTS phrase_search_query_input(fieldname, pdb.query);
DROP FUNCTION IF EXISTS expand_with_index(text, regclass);
DROP FUNCTION IF EXISTS ctid_is_valid(tid);
DROP FUNCTION IF EXISTS xmin_is_visible(xid, oid, tid);
DROP FUNCTION IF EXISTS paradedb._save_typmod(text[]);
