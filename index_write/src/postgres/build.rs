// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.
#![allow(unsafe_op_in_unsafe_fn)]

use crate::api::version::VersionInfo;
use crate::api::{CTID_FIELD_NAME, FieldName};
use crate::gucs;
use crate::index::index_settings;
use crate::index::mvcc::MvccSatisfies;
use crate::index::synonym_index::rule_field_options;
use crate::postgres::build_parallel::build_index;
use crate::postgres::build_partitioning::{
    check_fast_dims, normalized_dims, partition_vector_field,
};
use crate::postgres::options::BM25IndexOptions;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::custom_rmgr;
use crate::postgres::storage::metadata::MetaPage;
use crate::postgres::utils::{ExtractedFieldAttribute, extract_field_attributes};
use crate::schema::{MIN_QUANTIZATION_DIMENSIONS, SearchFieldConfig, SearchFieldType};
use anyhow::Result;
use pgrx::*;
use std::ffi::CStr;
use std::os::raw::c_char;
use std::ptr::null_mut;
use tantivy::Index;
use tantivy::schema::Schema;
use tantivy::schema::VectorOptions;

/// The steps of an index build. A variant's number is its `pg_stat_progress_create_index`
/// subphase, so variants are added only at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i64)]
pub(super) enum BuildPhase {
    Indexing = pg_sys::PROGRESS_CREATEIDX_SUBPHASE_INITIALIZE as i64 + 1,
    Sampling,
    Training,
    Clustering,
    Merging,
    Waiting,
    Finalizing,
    Scanning,
    Committing,
}

impl BuildPhase {
    pub(super) const ALL: [Self; 9] = [
        Self::Indexing,
        Self::Sampling,
        Self::Training,
        Self::Clustering,
        Self::Merging,
        Self::Waiting,
        Self::Finalizing,
        Self::Scanning,
        Self::Committing,
    ];

    pub(super) const COUNT: usize = Self::ALL.len();

    /// The phase's position in [`Self::ALL`].
    pub(super) fn index(self) -> usize {
        (self as i64 - Self::Indexing as i64) as usize
    }

    /// The phase's name in `pg_stat_progress_create_index`.
    fn name(self) -> &'static CStr {
        match self {
            Self::Indexing => c"indexing tuples",
            Self::Sampling => c"sampling partition boundaries",
            Self::Training => c"training vector partitions",
            Self::Clustering => c"clustering/training vectors",
            Self::Merging => c"merging segments",
            Self::Waiting => c"waiting for workers to finish indexing/clustering",
            Self::Finalizing => c"finalizing index",
            Self::Scanning => c"scanning table",
            Self::Committing => c"committing segment",
        }
    }

    /// The phase in one word, for the process title and a worker's activity line.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Indexing => "indexing",
            Self::Sampling => "sampling",
            Self::Training => "training",
            Self::Clustering => "clustering",
            Self::Merging => "merging",
            Self::Waiting => "waiting",
            Self::Finalizing => "finalizing",
            Self::Scanning => "scanning",
            Self::Committing => "committing",
        }
    }
}

#[pg_guard]
pub extern "C-unwind" fn ambuildphasename(phase: i64) -> *mut c_char {
    if phase == pg_sys::PROGRESS_CREATEIDX_SUBPHASE_INITIALIZE as i64 {
        return c"initializing".as_ptr().cast_mut();
    }
    BuildPhase::ALL
        .into_iter()
        .find(|candidate| *candidate as i64 == phase)
        .map_or(null_mut(), |phase| phase.name().as_ptr().cast_mut())
}

#[pg_guard]
pub extern "C-unwind" fn ambuild(
    heaprel: pg_sys::Relation,
    indexrel: pg_sys::Relation,
    index_info: *mut pg_sys::IndexInfo,
) -> *mut pg_sys::IndexBuildResult {
    let heap_relation = unsafe { PgSearchRelation::from_pg(heaprel) };
    let mut index_relation = unsafe { PgSearchRelation::from_pg(indexrel) };
    index_relation.set_is_create_index();

    // Capture the relation's inherent WAL-needed flag before suppressing WAL during build.
    let needs_wal = index_relation.need_wal();

    // Do not emit WAL records inside the tuple insertion/page building loop.
    // Instead, log all pages to the WAL at the end of the build via log_newpage_range.
    index_relation.set_need_wal(false);

    unsafe {
        build_empty(&index_relation);
    }

    // ensure we only allow one ParadeDB index on this relation, accounting for a REINDEX
    // and accounting for CONCURRENTLY.
    let index_tuple = unsafe { &*index_relation.rd_index };
    let is_reindex = !index_tuple.indisvalid;
    let is_concurrent = unsafe { (*index_info).ii_Concurrent };

    if !is_reindex && !is_concurrent {
        index_relation.refuse_second_index(&heap_relation);
    }

    let mut build = build_index(heap_relation, index_relation.clone(), is_concurrent)
        .unwrap_or_else(|e| panic!("{e}"));
    let heap_tuples = build.reltuples();

    build.leader.enter(BuildPhase::Finalizing);
    pgrx::debug1!("build_index: flushing buffers");

    // At the conclusion of the build, log all pages to the WAL if required.
    if needs_wal {
        let nblocks = unsafe {
            pg_sys::RelationGetNumberOfBlocksInFork(indexrel, pg_sys::ForkNumber::MAIN_FORKNUM)
        };

        pgrx::debug1!(
            "{heap_tuples} rows indexed.  Sending the newly created index to the WAL, totaling {nblocks} blocks, or about {} bytes",
            nblocks as usize * pg_sys::BLCKSZ as usize
        );

        unsafe {
            pg_sys::log_newpage_range(indexrel, pg_sys::ForkNumber::MAIN_FORKNUM, 0, nblocks, true)
        };
    }

    // `emit_init_record` checks `need_wal`; restore the flag suppressed above.
    index_relation.set_need_wal(needs_wal);
    custom_rmgr::emit_init_record(&index_relation);
    build.finish(index_relation.name()).report();

    let mut result = unsafe { PgBox::<pg_sys::IndexBuildResult>::alloc0() };
    result.heap_tuples = heap_tuples;
    result.index_tuples = heap_tuples;
    result.into_pg()
}

#[pg_guard]
pub unsafe extern "C-unwind" fn ambuildempty(index_relation: pg_sys::Relation) {
    let mut relation = PgSearchRelation::from_pg(index_relation);
    relation.set_fork_number(pg_sys::ForkNumber::INIT_FORKNUM);
    // INIT fork always needs WAL, even if the relation is unlogged
    relation.set_need_wal(true);
    build_empty(&relation);
}

unsafe fn build_empty(index_relation: &PgSearchRelation) {
    crate::postgres::storage::mutable_cache::invalidate_index(
        pg_sys::MyDatabaseId,
        index_relation.oid(),
    );
    unsafe {
        MetaPage::init(index_relation);
    }

    validate_index_config(index_relation);

    create_index(index_relation).unwrap_or_else(|e| panic!("{e}"));
}

unsafe fn validate_index_config(index_relation: &PgSearchRelation) {
    let created_by_version = index_relation.created_by_version();
    let options = index_relation.options();
    let text_configs = options.text_config();
    for (field_name, config) in text_configs.iter().flatten() {
        validate_field_config(field_name, config, options, |t| {
            matches!(t, SearchFieldType::Text(_) | SearchFieldType::Uuid(_))
        });
    }

    let inet_configs = options.inet_config();
    for (field_name, config) in inet_configs.iter().flatten() {
        validate_field_config(field_name, config, options, |t| {
            matches!(t, SearchFieldType::Inet(_))
        });
    }

    let numeric_configs = options.numeric_config();
    for (field_name, config) in numeric_configs.iter().flatten() {
        validate_field_config(field_name, config, options, |t| {
            matches!(
                t,
                SearchFieldType::I64(_)
                    | SearchFieldType::U64(_)
                    | SearchFieldType::F64(_)
                    | SearchFieldType::Numeric64(_, _)
                    | SearchFieldType::NumericBytes(..)
            )
        });
    }

    let boolean_configs = options.boolean_config();
    for (field_name, config) in boolean_configs.iter().flatten() {
        validate_field_config(field_name, config, options, |t| {
            matches!(t, SearchFieldType::Bool(_))
        });
    }

    let json_configs = options.json_config();
    for (field_name, config) in json_configs.iter().flatten() {
        validate_field_config(field_name, config, options, |t| {
            matches!(t, SearchFieldType::Json(_))
        });
    }

    let range_configs = options.range_config();
    for (field_name, config) in range_configs.iter().flatten() {
        validate_field_config(field_name, config, options, |t| {
            matches!(t, SearchFieldType::Range(_))
        });
    }

    if !created_by_version.stores_datetimes_in_i64() {
        for (field_name, config) in options.datetime_config().iter().flatten() {
            validate_field_config(field_name, config, options, |t| {
                matches!(t, SearchFieldType::Date(_))
            });
        }
    }

    for (field_name, attr) in options.attributes().iter() {
        if matches!(attr.tantivy_type, SearchFieldType::Vector(_, 0, _)) {
            pg_sys::ereport!(
                ERROR,
                PgSqlErrorCode::ERRCODE_INVALID_PARAMETER_VALUE,
                format!(
                    "vector field '{field_name}' must declare dimensions using pdb.vector(N) or vector(N)"
                )
            );
        }
    }

    // TODO: Support multiple vector fields in a single index after exploring what
    // partitioning on multiple vector fields would entail.
    if options
        .attributes()
        .values()
        .filter(|attr| matches!(attr.tantivy_type, SearchFieldType::Vector(..)))
        .count()
        > 1
    {
        panic!("a ParadeDB index may only index one vector field");
    }

    if options
        .quantization()
        .is_some_and(|config| config.layers().is_some())
    {
        for attribute in options.attributes().values() {
            if let SearchFieldType::Vector(_, dims, _) = attribute.tantivy_type
                && dims < MIN_QUANTIZATION_DIMENSIONS
            {
                panic!(
                    "quantization requires dimension ≥ 64; the quantization error model is not validated below this"
                );
            }
        }
    }

    index_relation.validate_index_type();

    // Validate that `sort_by` and `partition_by` fields are single-valued
    let check_single_valued = |field_name: &FieldName, context: &str| {
        if options.get_field_type(field_name).is_none() {
            panic!("`{field_name}` in `{context}` does not exist");
        }
        if options.is_multi_valued(field_name) {
            panic!(
                "`{field_name}` cannot be used in `{context}` because it is a multi-valued field"
            );
        }
    };

    let sort_by = options
        .sort_by()
        .into_iter()
        .map(|field| field.field_name)
        .collect::<Vec<_>>();
    for sort_field in &sort_by {
        check_single_valued(sort_field, "sort_by");
    }
    let partition_by = options.partition_by();
    for partition_field in &partition_by {
        check_single_valued(partition_field, "partition_by");
    }
    // The stored schema does not exist yet, so the checks read the one this build will write.
    let schema = planned_schema(index_relation);
    check_fast_dims(&schema, &sort_by, "sort_by").unwrap_or_else(|e| panic!("{e}"));

    // A scalar `partition_by` gives each range partition its own clusters, while vector search
    // routes and budgets probes as if the segments partitioned the vector space. A vector index
    // is partitioned by its vector field or not at all, unless the session sets
    // `paradedb.vector_allow_scalar_partition` for queries that each filter to one partition.
    let vector_partition =
        partition_vector_field(&schema, &partition_by).unwrap_or_else(|e| panic!("{e}"));
    let vector_field = options
        .attributes()
        .iter()
        .find(|(_, attr)| matches!(attr.tantivy_type, SearchFieldType::Vector(..)))
        .map(|(name, _)| name.clone());
    if let Some(vector_field) = vector_field
        && vector_partition.is_none()
        && !partition_by.is_empty()
        && !gucs::vector_allow_scalar_partition()
    {
        let fields = partition_by
            .iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        pg_sys::panic::ErrorReport::new(
            PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
            format!(
                "partition_by = '{fields}' is not supported on an index with a vector field"
            ),
            function_name!(),
        )
        .set_hint(format!(
            "Each partition gets its own clusters, so recall holds only for queries that filter to one partition; to build it anyway, SET paradedb.vector_allow_scalar_partition = on; otherwise leave partition_by unset (or set it to '{vector_field}') to partition by the vector field, or set partition_by = ''."
        ))
        .report(PgLogLevel::ERROR);
    }

    // `partition_by` cuts on the raw heap value and prunes on the columnar field, so a
    // normalized one leaves it with boundaries nothing can test against. `sort_by` only lays the
    // segment out, and a normalized one still orders it, so that costs pruning alone.
    if vector_partition.is_none() {
        check_fast_dims(&schema, &partition_by, "partition_by").unwrap_or_else(|e| panic!("{e}"));
        if let Some(dim) = normalized_dims(&schema, &partition_by).first() {
            panic!(
                "partition_by field '{dim}' must have a columnar field in raw order. Add it to the index with the 'raw' normalizer"
            );
        }
    }
    for dim in normalized_dims(&schema, &sort_by) {
        warning!(
            "sort_by field '{dim}' has a columnar field in normalized order, so its segments carry no bounds to prune on"
        );
    }

    for (name, ExtractedFieldAttribute { tantivy_type, .. }) in
        unsafe { extract_field_attributes(index_relation.as_ptr()) }
    {
        if matches!(tantivy_type, SearchFieldType::Ltree(_)) {
            warning!(
                "Direct indexing of `ltree` fields in ParadeDB is deprecated and will be removed in a future release. Use a PostgreSQL GiST index ('USING gist ({name})') alongside the ParadeDB index instead."
            );
        }
    }
}

fn validate_field_config(
    field_name: &FieldName,
    config: &SearchFieldConfig,
    options: &BM25IndexOptions,
    matches: fn(&SearchFieldType) -> bool,
) {
    if field_name.is_ctid() {
        panic!("the name `ctid` is reserved by pg_search");
    }

    if let Some(alias) = config.alias() {
        if options
            .get_field_type(&FieldName::from(alias.to_string()))
            .is_none()
        {
            panic!(
                "the column `{alias}` referenced by the field configuration for '{field_name}' does not exist"
            );
        }

        let config = options.field_config_or_default(&FieldName::from(alias.to_string()));
        if config.alias().is_some() {
            panic!("the column `{alias}` cannot alias an already aliased column");
        }
    }

    let field_name = config.alias().unwrap_or(field_name);
    let field_type = options
        .get_field_type(&FieldName::from(field_name.to_string()))
        .unwrap_or_else(|| panic!("the column `{field_name}` does not exist in the USING clause"));
    if !matches(&field_type) {
        panic!("`{field_name}` was configured with the wrong type");
    }
}

fn create_index(index_relation: &PgSearchRelation) -> Result<()> {
    let schema = planned_schema(index_relation);
    let directory = MvccSatisfies::Snapshot.directory(index_relation);

    let settings = index_settings(index_relation.options(), &schema)?;
    let _ = Index::create(directory, schema, settings)?;
    Ok(())
}

/// The tantivy schema this index will carry, from its reloptions and heap attributes. The
/// stored copy exists only after [`create_index`], so validation reads the schema from here.
fn planned_schema(index_relation: &PgSearchRelation) -> Schema {
    let options = index_relation.options();
    let mut builder = Schema::builder();

    for (
        name,
        ExtractedFieldAttribute {
            tantivy_type,
            normalizer,
            ..
        },
    ) in unsafe { extract_field_attributes(index_relation.as_ptr()) }
    {
        let mut config = options.field_config_or_default(&name);
        config.set_normalizer(normalizer);

        if options.synonym_rule_field().as_ref() == Some(&name) {
            config.set_synonym_rule_options();
            builder.add_text_field(name.as_ref(), rule_field_options(config));
            continue;
        }

        match tantivy_type {
            SearchFieldType::Text(_) => builder.add_text_field(name.as_ref(), config.clone()),
            SearchFieldType::Tokenized(_, _, inner_typoid)
                if inner_typoid == pg_sys::JSONOID || inner_typoid == pg_sys::JSONBOID =>
            {
                builder.add_json_field(name.as_ref(), config.clone())
            }
            SearchFieldType::Tokenized(..) => builder.add_text_field(name.as_ref(), config.clone()),
            SearchFieldType::Uuid(_) => builder.add_text_field(name.as_ref(), config.clone()),
            SearchFieldType::Ltree(_) => builder.add_facet_field(name.as_ref(), config.clone()),
            SearchFieldType::Inet(_) => builder.add_ip_addr_field(name.as_ref(), config.clone()),
            SearchFieldType::I64(_) => builder.add_i64_field(name.as_ref(), config.clone()),
            SearchFieldType::U64(_) => builder.add_u64_field(name.as_ref(), config.clone()),
            SearchFieldType::F64(_) => builder.add_f64_field(name.as_ref(), config.clone()),
            SearchFieldType::Bool(_) => builder.add_bool_field(name.as_ref(), config.clone()),
            SearchFieldType::Json(_) => builder.add_json_field(name.as_ref(), config.clone()),
            SearchFieldType::Range(_) => builder.add_json_field(name.as_ref(), config.clone()),
            SearchFieldType::Date(_) => builder.add_date_field(name.as_ref(), config.clone()),
            // NUMERIC with precision <= 18: stored as I64 with fixed-point scaling
            SearchFieldType::Numeric64(_, _) => {
                builder.add_i64_field(name.as_ref(), config.clone())
            }
            // NUMERIC with precision > 18 or unlimited: stored as sortable bytes
            // We use bytes storage with lexicographically sortable encoding from decimal-bytes.
            SearchFieldType::NumericBytes(..) => {
                builder.add_bytes_field(name.as_ref(), config.clone())
            }
            SearchFieldType::Vector(_, dims, metric) => {
                builder.add_vector_field(name.as_ref(), VectorOptions::new(dims, metric.into()))
            }
        };
    }

    // Now add any aliased fields
    for (name, config) in options.aliased_text_configs() {
        builder.add_text_field(name.as_ref(), config.clone());
    }
    for (name, config) in options.aliased_json_configs() {
        builder.add_json_field(name.as_ref(), config.clone());
    }

    // Add ctid field
    builder.add_u64_field(
        CTID_FIELD_NAME,
        options.field_config_or_default(&FieldName::from(CTID_FIELD_NAME)),
    );

    builder.build()
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::api::FieldName;
    use crate::postgres::options::{SortByDirection, SortByField};
    use crate::schema::SearchIndexSchema;
    use pgrx::pg_test;
    use tantivy::IndexSettings;
    use tantivy::index::Order;
    use tantivy::schema::{FAST, NumericOptions, Schema};

    #[pg_test]
    fn vector_index_rejects_unspecified_dimensions() {
        Spi::run("CREATE TABLE unspecified_vector_dims (id BIGINT, embedding pdb.vector);")
            .unwrap();
        for rows in ["", "(1, NULL)", "(1, '[1,2,3]')"] {
            Spi::run("TRUNCATE unspecified_vector_dims").unwrap();
            if !rows.is_empty() {
                Spi::run(&format!(
                    "INSERT INTO unspecified_vector_dims VALUES {rows}"
                ))
                .unwrap();
            }
            for partition_option in [
                "",
                ", partition_by = 'embedding'",
                ", partition_by = ''",
                ", partition_by = 'id'",
            ] {
                Spi::run(&format!(
                    r#"
                    DO $$
                    BEGIN
                        BEGIN
                            CREATE INDEX ON unspecified_vector_dims USING paradedb (id, embedding)
                            WITH (target_segment_count = 4{partition_option});
                        EXCEPTION WHEN invalid_parameter_value THEN
                            IF SQLERRM <> 'vector field ''embedding'' must declare dimensions using pdb.vector(N) or vector(N)' THEN
                                RAISE;
                            END IF;
                            RETURN;
                        END;
                        RAISE EXCEPTION 'index accepted unspecified vector dimensions';
                    END
                    $$;
                    "#,
                ))
                .unwrap();
            }
        }
    }

    #[pg_test]
    fn test_build_sort_by_field_empty() {
        let schema = Schema::builder().build();
        let result = SearchIndexSchema::build_sort_by_field(&[], &schema);
        assert!(result.is_none());
    }

    #[pg_test]
    fn test_build_sort_by_field_asc() {
        let mut builder = Schema::builder();
        builder.add_i64_field("score", FAST);
        let schema = builder.build();

        let sort_by = vec![SortByField::new(
            FieldName::from("score".to_string()),
            SortByDirection::Asc,
        )];

        let result = SearchIndexSchema::build_sort_by_field(&sort_by, &schema);
        assert!(result.is_some());
        let sort_field = result.unwrap();
        assert_eq!(sort_field.field, "score");
        assert_eq!(sort_field.order, Order::Asc);
    }

    #[pg_test]
    fn test_build_sort_by_field_desc() {
        let mut builder = Schema::builder();
        builder.add_i64_field("score", FAST);
        let schema = builder.build();

        let sort_by = vec![SortByField::new(
            FieldName::from("score".to_string()),
            SortByDirection::Desc,
        )];

        let result = SearchIndexSchema::build_sort_by_field(&sort_by, &schema);
        assert!(result.is_some());
        let sort_field = result.unwrap();
        assert_eq!(sort_field.field, "score");
        assert_eq!(sort_field.order, Order::Desc);
    }

    #[pg_test]
    #[should_panic(expected = "does not exist")]
    fn test_build_sort_by_field_nonexistent() {
        let schema = Schema::builder().build();

        let sort_by = vec![SortByField::new(
            FieldName::from("nonexistent".to_string()),
            SortByDirection::Asc,
        )];

        SearchIndexSchema::build_sort_by_field(&sort_by, &schema);
    }

    #[pg_test]
    #[should_panic(expected = "columnar")]
    fn test_build_sort_by_field_not_fast() {
        let mut builder = Schema::builder();
        // Add field without FAST flag
        builder.add_i64_field("score", NumericOptions::default());
        let schema = builder.build();

        let sort_by = vec![SortByField::new(
            FieldName::from("score".to_string()),
            SortByDirection::Asc,
        )];

        SearchIndexSchema::build_sort_by_field(&sort_by, &schema);
    }

    #[pg_test]
    fn test_build_sort_by_field_ctid_explicit() {
        let mut builder = Schema::builder();
        builder.add_u64_field(CTID_FIELD_NAME, FAST);
        let schema = builder.build();

        // Explicit ctid sort_by
        let sort_by = vec![SortByField::new(
            FieldName::from(CTID_FIELD_NAME),
            SortByDirection::Asc,
        )];

        let result = SearchIndexSchema::build_sort_by_field(&sort_by, &schema);
        assert!(result.is_some());
        let sort_field = result.unwrap();
        assert_eq!(sort_field.field, CTID_FIELD_NAME);
        assert_eq!(sort_field.order, Order::Asc);
    }

    // Note: Multi-field validation test moved to options.rs (parse_sort_by_string)

    #[pg_test]
    fn test_tantivy_index_receives_sort_settings() {
        use tantivy::directory::RamDirectory;
        use tantivy::index::IndexSortByField;

        // Build schema with fast field
        let mut builder = Schema::builder();
        builder.add_i64_field("score", FAST);
        builder.add_text_field("name", tantivy::schema::TEXT);
        let schema = builder.build();

        // Create sort_by configuration
        let sort_by_field = Some(IndexSortByField {
            field: "score".to_string(),
            order: Order::Desc,
        });

        // Create index with sort settings
        let settings = IndexSettings {
            sort_by_field,
            docstore_compress_dedicated_thread: false,
            ..IndexSettings::default()
        };

        let directory = RamDirectory::create();
        let index = Index::create(directory, schema, settings).unwrap();

        // Verify settings were stored
        let stored_settings = index.settings();
        assert!(stored_settings.sort_by_field.is_some());
        let sort_field = stored_settings.sort_by_field.as_ref().unwrap();
        assert_eq!(sort_field.field, "score");
        assert_eq!(sort_field.order, Order::Desc);
    }

    #[pg_test]
    fn test_router_quantization_option_persists_through_reindex() {
        use tantivy::directory::RamDirectory;

        Spi::run(
            "CREATE TABLE centroid_settings (id BIGSERIAL PRIMARY KEY, body TEXT);
             CREATE INDEX centroid_quantized_idx ON centroid_settings USING paradedb (id, body);
             CREATE TABLE centroid_full_precision_settings (id BIGSERIAL PRIMARY KEY, body TEXT);
             CREATE INDEX centroid_full_precision_idx ON centroid_full_precision_settings USING paradedb (id, body)
                 WITH (vector_router_quantization = false);",
        ).unwrap();
        let relation = |name: &str| {
            let oid = Spi::get_one::<pg_sys::Oid>(&format!("SELECT '{name}'::regclass::oid"))
                .unwrap()
                .unwrap();
            PgSearchRelation::open(oid)
        };
        let quantized = relation("centroid_quantized_idx");
        assert!(quantized.options().vector_router_quantization());
        assert!(quantized.settings().unwrap().vector_centroid_quantization);
        assert!(
            quantized
                .create_in_memory_index(RamDirectory::create())
                .unwrap()
                .settings()
                .vector_centroid_quantization
        );
        drop(quantized);
        assert!(
            !relation("centroid_full_precision_idx")
                .options()
                .vector_router_quantization()
        );
        assert!(
            !relation("centroid_full_precision_idx")
                .settings()
                .unwrap()
                .vector_centroid_quantization
        );

        // The reloption changes the next build, while existing segments retain
        // their persisted representation until the index is rebuilt.
        Spi::run("ALTER INDEX centroid_quantized_idx SET (vector_router_quantization = false);")
            .unwrap();
        let quantized = relation("centroid_quantized_idx");
        assert!(!quantized.options().vector_router_quantization());
        assert!(quantized.settings().unwrap().vector_centroid_quantization);
        drop(quantized);
        Spi::run("REINDEX INDEX centroid_quantized_idx;").unwrap();
        assert!(
            !relation("centroid_quantized_idx")
                .settings()
                .unwrap()
                .vector_centroid_quantization
        );

        Spi::run(
            "ALTER INDEX centroid_quantized_idx SET (vector_router_quantization = true);
                  REINDEX INDEX centroid_quantized_idx;",
        )
        .unwrap();
        assert!(
            relation("centroid_quantized_idx")
                .settings()
                .unwrap()
                .vector_centroid_quantization
        );
    }

    #[pg_test]
    fn test_new_index_uses_configured_codecs() {
        use tantivy::columnar::CodecType;
        use tantivy::directory::RamDirectory;

        let mut builder = Schema::builder();
        builder.add_u64_field("val", FAST);
        let schema = builder.build();

        let settings = IndexSettings {
            codec_types: vec![CodecType::Bitpacked, CodecType::BlockwiseLinearV2],
            ..IndexSettings::default()
        };

        let directory = RamDirectory::create();
        let index = Index::create(directory, schema, settings).unwrap();

        // Verify codec_types persisted and round-tripped
        let stored = index.settings();
        assert_eq!(
            stored.codec_types,
            vec![CodecType::Bitpacked, CodecType::BlockwiseLinearV2]
        );
        assert_eq!(
            stored.columnar_codec_types(),
            &[CodecType::Bitpacked, CodecType::BlockwiseLinearV2]
        );
    }

    /// A key with no columnar field has no values to cut on, so the build refuses it up front.
    #[pg_test(
        error = "partition_by field 'tenant_id' must be columnar. Add it to the index with 'columnar=true'"
    )]
    fn a_non_fast_partition_key_is_rejected() {
        Spi::run(
            r#"
            CREATE TABLE unroutable_key (id BIGSERIAL PRIMARY KEY, tenant_id TEXT, name TEXT);
            CREATE INDEX unroutable_key_idx ON unroutable_key USING paradedb (id, tenant_id, name) WITH (partition_by = 'tenant_id', target_segment_count = 4);
            "#,
        )
        .unwrap();
    }

    /// Every dimension has to carry its own box, so a key that mixes a usable dimension
    /// with a plain text one is refused as a whole.
    #[pg_test(
        error = "partition_by field 'name' must be columnar. Add it to the index with 'columnar=true'"
    )]
    fn a_partly_unroutable_key_is_rejected() {
        Spi::run(
            r#"
            CREATE TABLE mixed_key (id BIGSERIAL PRIMARY KEY, tenant_id BIGINT, name TEXT);
            CREATE INDEX mixed_key_idx ON mixed_key USING paradedb (id, tenant_id, name) WITH (partition_by = 'tenant_id, name', target_segment_count = 4);
            "#,
        )
        .unwrap();
    }

    /// A normalized columnar field still orders a segment, so `sort_by` keeps it and gives up
    /// only the bounds a scan would have pruned with.
    #[pg_test]
    fn a_normalized_sort_key_is_allowed() {
        Spi::run(
            r#"
            CREATE TABLE normalized_sort (id BIGSERIAL PRIMARY KEY, name TEXT);
            CREATE INDEX normalized_sort_idx ON normalized_sort USING paradedb (id, (name::pdb.unicode_words('normalizer=lowercase', 'columnar=true'))) WITH (sort_by = 'name ASC NULLS FIRST');
            INSERT INTO normalized_sort (name)
            SELECT 'Lorem Ipsum ' || i FROM generate_series(1, 500) i;
            "#,
        )
        .unwrap();
        assert_eq!(
            Spi::get_one::<i64>("SELECT count(*) FROM normalized_sort WHERE id @@@ pdb.all();")
                .unwrap()
                .unwrap(),
            500
        );
    }

    #[pg_test]
    fn test_vector_assignment_mode_gucs() {
        use tantivy::vector::clustering::{
            AssignmentMode, DEFAULT_APPROXIMATE_MESO_PROBE_FRACTION,
        };

        assert_eq!(
            Spi::get_one::<String>("SHOW paradedb.vector_assignment_mode")
                .unwrap()
                .as_deref(),
            Some("approximate")
        );
        assert_eq!(
            Spi::get_one::<String>("SHOW paradedb.vector_assignment_meso_probe_fraction")
                .unwrap()
                .as_deref(),
            Some("0.25")
        );
        assert_eq!(
            gucs::vector_assignment_mode(),
            AssignmentMode::Approximate {
                meso_probe_fraction: DEFAULT_APPROXIMATE_MESO_PROBE_FRACTION,
            }
        );

        Spi::run(
            r#"
            SET LOCAL paradedb.vector_clustering_threshold = 100;
            CREATE TABLE vector_assignment_guc_test (id BIGINT, emb pdb.vector(4));
            INSERT INTO vector_assignment_guc_test
            SELECT
                i,
                ARRAY[
                    ((i % 8) * 10)::real,
                    (((i / 8) % 8) * 10)::real,
                    ((i % 5) * 0.25)::real,
                    ((i % 7) * 0.1)::real
                ]::pdb.vector
            FROM generate_series(1, 300) i;
            CREATE INDEX vector_assignment_guc_idx
                ON vector_assignment_guc_test USING paradedb (id, emb pdb.vector_l2_ops);
            "#,
        )
        .unwrap();

        let assert_ivf_valid = || {
            assert_eq!(
                Spi::get_one::<bool>(
                    "SELECT bool_and(vector_format = 'ivf')
                     FROM pdb.vector_info('vector_assignment_guc_idx', 'emb')"
                )
                .unwrap(),
                Some(true)
            );
            assert_eq!(
                Spi::get_one::<i64>(
                    "SELECT count(*) FROM vector_assignment_guc_test WHERE id @@@ pdb.all()"
                )
                .unwrap(),
                Some(300)
            );
            assert_eq!(
                Spi::get_one::<i64>(
                    "SELECT count(*) FROM (
                        SELECT id FROM vector_assignment_guc_test
                        ORDER BY emb <-> '[0,0,0,0]'::pdb.vector
                        LIMIT 10
                     ) q"
                )
                .unwrap(),
                Some(10)
            );
        };

        assert_ivf_valid();

        Spi::run(
            "SET LOCAL paradedb.vector_assignment_meso_probe_fraction = 0.5;
             REINDEX INDEX vector_assignment_guc_idx;",
        )
        .unwrap();
        assert_eq!(
            gucs::vector_assignment_mode(),
            AssignmentMode::Approximate {
                meso_probe_fraction: 0.5,
            }
        );
        assert_ivf_valid();

        Spi::run(
            "SET LOCAL paradedb.vector_assignment_mode = 'exact';
             REINDEX INDEX vector_assignment_guc_idx;",
        )
        .unwrap();
        assert_eq!(gucs::vector_assignment_mode(), AssignmentMode::Exact);
        assert_ivf_valid();
    }
}
