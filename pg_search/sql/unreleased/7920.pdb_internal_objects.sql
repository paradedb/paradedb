-- depends-on: 7868
-- A schema move doesn't change the OID, so the operators, casts, types, triggers and access
-- methods that use these functions are still valid.
ALTER FUNCTION paradedb._pgvector_compatibility(boolean, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb._pgvector_extension_event() SET SCHEMA pdb;
-- SchemaBot asks for this statement because the install script calls it from `pdb`.
-- It changes nothing after the move.
DO $compat$ BEGIN PERFORM pdb._pgvector_compatibility(true); END $compat$;

ALTER FUNCTION paradedb.atatat_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.lhs_prox(pdb.proximityclause, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.lhs_prox_in_order(pdb.proximityclause, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.placeholder_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.rhs_prox(pdb.proximityclause, pdb.proximityclause) SET SCHEMA pdb;
ALTER FUNCTION paradedb.rhs_prox_in_order(pdb.proximityclause, pdb.proximityclause) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_field_query_input(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_array(anyelement, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_boost(anyelement, pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_fuzzy(anyelement, pdb.fuzzy) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_pdb_query(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_conjunction_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_array(anyelement, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_boost(anyelement, pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_fuzzy(anyelement, pdb.fuzzy) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_pdb_query(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_match_disjunction_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_parse(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_array(anyelement, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_boost(anyelement, pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_pdb_query(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_slop(anyelement, pdb.slop) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_phrase_support(internal) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_proximity_clause(anyelement, pdb.proximityclause) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term(anyelement, text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_array(anyelement, text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_boost(anyelement, pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_fuzzy(anyelement, pdb.fuzzy) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_pdb_query(anyelement, pdb.query) SET SCHEMA pdb;
ALTER FUNCTION paradedb.search_with_term_support(internal) SET SCHEMA pdb;

ALTER FUNCTION paradedb.alias_typmod_in(cstring[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.boost_in(cstring, oid, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.boost_out(pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.boost_to_boost(pdb.boost, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.boost_to_fuzzy(pdb.boost, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.boost_to_query(pdb.boost) SET SCHEMA pdb;
ALTER FUNCTION paradedb.boost_typmod_in(cstring[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.boost_typmod_out(integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.const_in(cstring, oid, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.const_out(pdb.const) SET SCHEMA pdb;
ALTER FUNCTION paradedb.const_to_const(pdb.const, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.const_to_query(pdb.const) SET SCHEMA pdb;
ALTER FUNCTION paradedb.const_typmod_in(cstring[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.const_typmod_out(integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.float4_array_to_vector(real[], integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.float8_array_to_vector(double precision[], integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.fuzzy_in(cstring, oid, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.fuzzy_out(pdb.fuzzy) SET SCHEMA pdb;
ALTER FUNCTION paradedb.fuzzy_to_boost(pdb.fuzzy, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.fuzzy_to_const(pdb.fuzzy, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.fuzzy_to_fuzzy(pdb.fuzzy, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.fuzzy_to_query(pdb.fuzzy) SET SCHEMA pdb;
ALTER FUNCTION paradedb.fuzzy_typmod_in(cstring[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.fuzzy_typmod_out(integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.generic_typmod_in(cstring[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.generic_typmod_out(integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.literal_typmod_in(cstring[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.prox_to_boost(pdb.proximityclause, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.prox_to_const(pdb.proximityclause, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.query_to_boost(pdb.query, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.query_to_const(pdb.query, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.query_to_fuzzy(pdb.query, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.query_to_slop(pdb.query, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.slop_in(cstring, oid, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.slop_out(pdb.slop) SET SCHEMA pdb;
ALTER FUNCTION paradedb.slop_to_boost(pdb.slop, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.slop_to_const(pdb.slop, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.slop_to_query(pdb.slop) SET SCHEMA pdb;
ALTER FUNCTION paradedb.slop_to_slop(pdb.slop, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.slop_typmod_in(cstring[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.slop_typmod_out(integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.text_array_to_boost(text[], integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.text_array_to_const(text[], integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.text_array_to_fuzzy(text[], integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.text_array_to_prox_clause(text[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.text_array_to_slop(text[], integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.text_to_prox_clause(text) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_cmp(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_coerce(pdb.vector, integer, boolean) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_cosine_distance(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_eq(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_ge(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_gt(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_in(cstring, oid, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_l2_distance(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_le(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_lt(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_ne(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_negative_inner_product(pdb.vector, pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_out(pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_recv(internal, oid, integer) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_send(pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_to_float4_array(pdb.vector) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_typmod_in(cstring[]) SET SCHEMA pdb;
ALTER FUNCTION paradedb.vector_typmod_out(integer) SET SCHEMA pdb;

ALTER FUNCTION paradedb.bm25_handler(internal) SET SCHEMA pdb;

CREATE OR REPLACE VIEW paradedb.index_layer_info as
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
                             where c.relam IN (select oid from pg_am where amhandler = 'pdb.bm25_handler'::regproc)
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

CREATE OR REPLACE VIEW pdb.index_layer_info as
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
                             where c.relam IN (select oid from pg_am where amhandler = 'pdb.bm25_handler'::regproc)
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

ALTER FUNCTION paradedb.tantivyvalue_in(cstring) SET SCHEMA pdb;
ALTER FUNCTION paradedb.tantivyvalue_out(paradedb.tantivyvalue) SET SCHEMA pdb;
ALTER TYPE paradedb.tantivyvalue SET SCHEMA pdb;
ALTER TYPE paradedb.rangerelation SET SCHEMA pdb;
CREATE DOMAIN paradedb.rangerelation AS pdb.rangerelation;
ALTER TYPE paradedb.testtable SET SCHEMA pdb;

ALTER OPERATOR CLASS paradedb.anyelement_paradedb_ops USING paradedb SET SCHEMA pdb;
ALTER OPERATOR FAMILY paradedb.anyelement_paradedb_ops USING paradedb SET SCHEMA pdb;
ALTER OPERATOR CLASS paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;
ALTER OPERATOR FAMILY paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;
