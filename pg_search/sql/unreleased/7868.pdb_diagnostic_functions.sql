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
