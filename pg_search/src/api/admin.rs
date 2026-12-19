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

use crate::api::{CTID_FIELD_NAME, FieldName, HashMap, HashSet};
use crate::index::directory::utils::load_index_settings;
use crate::index::fast_fields_helper::{FFHelper, FFType};
use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::SearchIndexReader;
use crate::index::reader::open_vector_field;
use crate::index::stats::SegmentStats;
use crate::postgres::access::{IndexAccess, IndexOid};
use crate::postgres::heap::VisibilityChecker;
use crate::postgres::index::{IndexKind, is_partitioned_index, leaf_partition_index_accesses};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::{
    LinkedList, MVCCEntry, SegmentMetaEntry, SegmentMetaEntryContent,
};
use crate::postgres::storage::metadata::MetaPage;
use crate::postgres::utils::item_pointer_to_u64;
use crate::query::SearchQueryInput;
use crate::query::pdb_query::pdb as pdb_query;
use crate::schema::{FastFieldNormalizerExt, IndexRecordOption, SearchFieldType};
use anyhow::{Context, Result, bail, ensure};
use pgrx::JsonB;
use pgrx::datum::DatumWithOid;
use pgrx::itemptr::item_pointer_get_both;
use pgrx::prelude::*;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use tantivy::schema::{FieldType, Metric, VectorDType};
use tantivy::vector::diagnostics::VectorStorageFormat;

#[allow(clippy::type_complexity)]
#[pg_extern(schema = "pdb")]
pub fn schema(
    index: IndexOid,
) -> TableIterator<
    'static,
    (
        name!(name, String),
        name!(field_type, String),
        name!(stored, bool),
        name!(indexed, bool),
        name!(fast, bool),
        name!(fieldnorms, bool),
        name!(expand_dots, Option<bool>),
        name!(tokenizer, Option<String>),
        name!(record, Option<String>),
        name!(normalizer, Option<String>),
    ),
> {
    let index = index.read_metadata();

    // We only consider the first partition for the purposes of computing a schema.
    let index = IndexKind::for_index(index.clone())
        .unwrap()
        .partitions()
        .next()
        .expect("expected at least one partition of the index");

    let search_reader = SearchIndexReader::empty(&index, MvccSatisfies::Snapshot)
        .expect("could not open search index reader");
    let schema = search_reader.schema();

    let mut field_rows = Vec::new();
    for (_, field_entry) in schema.fields() {
        let (field_type, tokenizer, record, normalizer, expand_dots) =
            match field_entry.field_type() {
                FieldType::I64(_) => ("I64".to_string(), None, None, None, None),
                FieldType::U64(_) => ("U64".to_string(), None, None, None, None),
                FieldType::F64(_) => ("F64".to_string(), None, None, None, None),
                FieldType::Bool(_) => ("Bool".to_string(), None, None, None, None),
                FieldType::Str(text_options) => {
                    let indexing_options = text_options.get_indexing_options();
                    let tokenizer = indexing_options.map(|opt| opt.tokenizer().to_string());
                    let record = indexing_options
                        .map(|opt| IndexRecordOption::from(opt.index_option()).to_string());
                    let normalizer = text_options
                        .fast_field_normalizer_name()
                        .map(|s| s.to_string());
                    ("Str".to_string(), tokenizer, record, normalizer, None)
                }
                FieldType::JsonObject(json_options) => {
                    let indexing_options = json_options.get_text_indexing_options();
                    let tokenizer = indexing_options.map(|opt| opt.tokenizer().to_string());
                    let record = indexing_options
                        .map(|opt| IndexRecordOption::from(opt.index_option()).to_string());
                    let normalizer = json_options
                        .fast_field_normalizer_name()
                        .map(|s| s.to_string());
                    let expand_dots = Some(json_options.is_expand_dots_enabled());
                    (
                        "JsonObject".to_string(),
                        tokenizer,
                        record,
                        normalizer,
                        expand_dots,
                    )
                }
                FieldType::Date(_) => ("Date".to_string(), None, None, None, None),
                _ => ("Other".to_string(), None, None, None, None),
            };

        let row = (
            field_entry.name().to_string(),
            field_type,
            field_entry.is_stored(),
            field_entry.is_indexed(),
            field_entry.is_fast(),
            field_entry.has_fieldnorms(),
            expand_dots,
            tokenizer,
            record,
            normalizer,
        );

        field_rows.push(row);
    }

    // Sort field rows for consistent ordering
    field_rows.sort_by_key(|(name, _, _, _, _, _, _, _, _, _)| name.clone());
    TableIterator::new(field_rows)
}

#[pg_extern(schema = "pdb")]
pub unsafe fn index_fields(index: IndexOid) -> anyhow::Result<JsonB> {
    let index = index.read_metadata();
    let schema = index.schema()?;

    let mut name_and_config = HashMap::default();
    for (_, field_entry) in schema.fields() {
        let field_name = field_entry.name();
        let field_config = index
            .options()
            .field_config_or_default(&FieldName::from(field_name));
        name_and_config.insert(field_name, field_config);
    }

    Ok(JsonB(serde_json::to_value(name_and_config)?))
}

#[pg_extern(schema = "pdb")]
pub unsafe fn layer_sizes(index: IndexOid) -> Vec<AnyNumeric> {
    let index = index.read_metadata();
    index
        .options()
        .foreground_layer_sizes()
        .into_iter()
        .map(|layer_size| layer_size.into())
        .collect()
}

#[pg_extern(schema = "pdb")]
pub unsafe fn background_layer_sizes(index: IndexOid) -> Vec<AnyNumeric> {
    let index = index.read_metadata();
    index
        .options()
        .background_layer_sizes()
        .into_iter()
        .map(|layer_size| layer_size.into())
        .collect()
}

#[pg_extern(schema = "pdb")]
pub unsafe fn combined_layer_sizes(index: IndexOid) -> Vec<AnyNumeric> {
    let index = index.read_metadata();
    let mut sizes: Vec<_> = index
        .options()
        .foreground_layer_sizes()
        .into_iter()
        .chain(index.options().background_layer_sizes())
        .map(|layer_size| layer_size.into())
        .collect();

    sizes.sort_unstable();
    sizes.dedup();
    sizes.into_iter().collect()
}

/// Returns the wall-clock time the given ParadeDB index was built, or NULL for indices created
/// before build-time stamping was added.
#[pg_extern(schema = "pdb")]
pub fn index_created_at(index: IndexOid) -> Option<pgrx::datum::TimestampWithTimeZone> {
    let index = index.read_metadata();
    MetaPage::open(&index)
        .created_at()
        .and_then(|ts| pgrx::datum::TimestampWithTimeZone::try_from(ts).ok())
}

/// Returns the pg_search version that created the given ParadeDB index, or NULL for indices
/// created before version stamping was added.
#[pg_extern(schema = "pdb")]
pub fn index_created_by(index: IndexOid) -> Option<String> {
    let index = index.read_metadata();
    MetaPage::open(&index)
        .created_by_version()
        .map(|version| version.to_string())
}

#[pg_extern(schema = "pdb")]
unsafe fn merge_info(
    index: IndexOid,
) -> TableIterator<
    'static,
    (
        name!(index_name, String),
        name!(pid, i32),
        name!(xmin, pg_sys::TransactionId),
        name!(segno, String),
    ),
> {
    let index = index.read_metadata();
    let index_kind = IndexKind::for_index(index.clone()).unwrap();

    let mut result = Vec::new();
    for index in index_kind.partitions() {
        let metadata = MetaPage::open(&index);
        let merge_lock = metadata.acquire_merge_lock();
        let merge_entries = merge_lock.merge_list().list();
        result.extend(merge_entries.into_iter().flat_map(move |merge_entry| {
            let index_name = index.name().to_owned();
            merge_entry
                .segment_ids(&index)
                .into_iter()
                .map(move |segment_id| {
                    (
                        index_name.clone(),
                        merge_entry.pid,
                        merge_entry.xmin,
                        segment_id.short_uuid_string(),
                    )
                })
        }));
    }
    TableIterator::new(result)
}

/// Deprecated: Use `pdb.merge_info` instead.
#[pg_extern]
fn is_merging(index: IndexOid) -> bool {
    unsafe { merge_info(index).next().is_some() }
}

#[pg_extern(schema = "pdb")]
unsafe fn vacuum_info(
    index: IndexOid,
) -> TableIterator<'static, (name!(index_name, String), name!(segno, String))> {
    let index = index.read_metadata();
    let index_kind = IndexKind::for_index(index.clone()).unwrap();

    let mut result = Vec::new();
    for index in index_kind.partitions() {
        let metadata = MetaPage::open(&index);
        let vacuum_list = metadata.vacuum_list().read_list();
        result.extend(
            vacuum_list
                .iter()
                .map(|segment_id| (index.name().to_owned(), segment_id.short_uuid_string())),
        );
    }
    TableIterator::new(result)
}

#[allow(clippy::type_complexity)]
#[pg_extern(schema = "pdb")]
fn index_info(
    index: IndexOid,
    show_invisible: default!(bool, false),
) -> anyhow::Result<
    TableIterator<
        'static,
        (
            name!(index_name, String),
            name!(visible, bool),
            name!(recyclable, bool),
            name!(xmax, pg_sys::TransactionId),
            name!(segno, String),
            name!(mutable, bool),
            name!(byte_size, Option<AnyNumeric>),
            name!(num_docs, Option<AnyNumeric>),
            name!(num_deleted, Option<AnyNumeric>),
            name!(termdict_bytes, Option<AnyNumeric>),
            name!(postings_bytes, Option<AnyNumeric>),
            name!(positions_bytes, Option<AnyNumeric>),
            name!(columnar_bytes, Option<AnyNumeric>),
            name!(fieldnorms_bytes, Option<AnyNumeric>),
            name!(store_bytes, Option<AnyNumeric>),
            name!(deletes_bytes, Option<AnyNumeric>),
            name!(posting_bitmaps_bytes, Option<AnyNumeric>),
        ),
    >,
> {
    let index = index.read_metadata();
    let index_kind = IndexKind::for_index(index.clone())?;
    if !index.is_usable() {
        return Ok(TableIterator::new(Vec::new()));
    }

    let mut results = Vec::new();
    for index in index_kind.partitions() {
        if !index.is_usable() {
            continue;
        }

        // open the specified index
        let mut segment_components = MetaPage::open(&index).segment_metas();
        let all_entries = unsafe { segment_components.list(None) };

        for entry in all_entries {
            if !show_invisible && unsafe { !entry.visible() } {
                continue;
            }
            match entry.content {
                SegmentMetaEntryContent::Immutable(content) => {
                    results.push((
                        index.name().to_owned(),
                        unsafe { entry.visible() },
                        unsafe { entry.recyclable(segment_components.bman_mut()) },
                        entry.xmax(),
                        entry.segment_id().short_uuid_string(),
                        false,
                        Some(entry.byte_size().into()),
                        Some(entry.num_docs().into()),
                        Some(entry.num_deleted_docs().into()),
                        content.terms.map(|file| file.total_bytes.into()),
                        content.postings.map(|file| file.total_bytes.into()),
                        content.positions.map(|file| file.total_bytes.into()),
                        content.fast_fields.map(|file| file.total_bytes.into()),
                        content.field_norms.map(|file| file.total_bytes.into()),
                        content.store.map(|file| file.total_bytes.into()),
                        content
                            .delete
                            .map(|file| file.file_entry.total_bytes.into()),
                        content.posting_bitmaps.map(|file| file.total_bytes.into()),
                    ));
                }
                SegmentMetaEntryContent::Mutable(_) => {
                    results.push((
                        index.name().to_owned(),
                        unsafe { entry.visible() },
                        unsafe { entry.recyclable(segment_components.bman_mut()) },
                        entry.xmax(),
                        entry.segment_id().short_uuid_string(),
                        true,
                        None,
                        Some(entry.num_docs().into()),
                        Some(entry.num_deleted_docs().into()),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    ));
                }
            }
        }
    }

    Ok(TableIterator::new(results))
}

/// Per-segment vector statistics for a single vector `field` of `index`, one row
/// per segment that stores that field. Read-only companion to [`index_info`]:
/// the vector columns were split out here so each vector field can be inspected
/// explicitly rather than only the first one an index happens to carry. `segno`
/// aligns with [`index_info`]'s so the two can be joined.
///
/// The cluster and router columns are IVF-only (`NULL` for flat segments).
/// `vector_router_levels` counts centroids per router level, bottom to top;
/// the exact router has none.
#[allow(clippy::type_complexity)]
#[pg_extern(schema = "pdb")]
fn vector_info(
    index: IndexOid,
    field: String,
) -> anyhow::Result<
    TableIterator<
        'static,
        (
            name!(segno, String),
            name!(vector_field, String),
            name!(vector_format, String),
            name!(vector_num_vectors, AnyNumeric),
            name!(vector_num_centroids, Option<AnyNumeric>),
            name!(vector_min_cluster_size, Option<AnyNumeric>),
            name!(vector_max_cluster_size, Option<AnyNumeric>),
            name!(vector_avg_cluster_size, Option<f64>),
            name!(vector_empty_clusters, Option<AnyNumeric>),
            name!(vector_total_rows, Option<AnyNumeric>),
            name!(vector_router, Option<String>),
            name!(vector_router_levels, Option<Vec<i32>>),
            name!(quantized, bool),
            name!(layers, Option<Vec<i32>>),
            name!(quantizer_kinds, Option<Vec<String>>),
            name!(bytes_per_row, Option<i32>),
        ),
    >,
> {
    let index = index.read();
    let index_kind = IndexKind::for_index(index.clone())?;
    if !index.is_usable() {
        return Ok(TableIterator::new(Vec::new()));
    }

    let mut rows = Vec::new();
    for index in index_kind.partitions() {
        if !index.is_usable() {
            continue;
        }
        let (search_reader, vector_field, _) = open_vector_field(&index, &field)?;
        for segment_reader in search_reader.segment_readers() {
            let vector_index = segment_reader.vector_index(vector_field)?;
            let Some(info) = vector_index.info()? else {
                continue;
            };
            let quantized = info.quantized_layers.is_some();
            let layers = info
                .quantized_layers
                .as_ref()
                .map(|bits| bits.iter().map(|&bits| i32::from(bits)).collect());
            // A one-bit layer is a sign plane; wider layers are grids.
            let quantizer_kinds = info.quantized_layers.as_ref().map(|bits| {
                bits.iter()
                    .map(|&bits| if bits == 1 { "sign" } else { "grid" }.to_string())
                    .collect::<Vec<_>>()
            });
            let bytes_per_row = info
                .quantized_bytes_per_row
                .map(i32::try_from)
                .transpose()
                .context("quantized bytes per row exceeds SQL integer range")?;
            let router_levels = info
                .router_levels
                .as_ref()
                .map(|levels| levels.iter().map(|&size| i32::try_from(size)).collect())
                .transpose()
                .context("router level size exceeds SQL integer range")?;
            let cluster_stats = info.cluster_stats.as_ref();
            let total_rows = vector_index
                .cluster_sizes()?
                .map(|sizes| sizes.iter().map(|size| *size as u64).sum::<u64>());
            rows.push((
                segment_reader.segment_id().short_uuid_string(),
                field.clone(),
                match info.format {
                    VectorStorageFormat::Flat => "flat",
                    VectorStorageFormat::Ivf => "ivf",
                }
                .to_string(),
                info.num_vectors.into(),
                info.num_centroids.map(Into::into),
                cluster_stats.map(|stats| stats.min_cluster_size.into()),
                cluster_stats.map(|stats| stats.max_cluster_size.into()),
                cluster_stats.map(|stats| stats.avg_cluster_size),
                cluster_stats.map(|stats| stats.empty_clusters.into()),
                total_rows.map(Into::into),
                info.router.map(|router| router.to_string()),
                router_levels,
                quantized,
                layers,
                quantizer_kinds,
                bytes_per_row,
            ));
        }
    }

    Ok(TableIterator::new(rows))
}

#[derive(Serialize)]
struct VectorSnapshotSegment {
    id: String,
    mutable: bool,
    bytes: Option<u64>,
    centroid: Option<Vec<f32>>,
    format: Option<&'static str>,
    cells: usize,
    points: Vec<VectorSnapshotPoint>,
}

#[derive(Serialize)]
struct VectorSnapshotPoint {
    id: i64,
    ctid: String,
    xy: Option<[f32; 2]>,
    cells: Vec<usize>,
}

/// Reads live vectors and their segment and IVF assignments for Stressgres.
#[pg_extern(sql = false)]
fn stressgres_live_vector_snapshot(index: IndexOid, field: String, key: String) -> Result<JsonB> {
    ensure!(unsafe { pg_sys::superuser() }, "superuser required");
    let index = index.read();
    ensure!(
        index.is_usable() && !is_partitioned_index(index.oid()),
        "expected a usable ParadeDB index on one table"
    );
    let (reader, field, options) = open_vector_field(&index, &field)?;
    ensure!(
        options.dim() == 2 && options.metric() == Metric::L2 && options.dtype() == VectorDType::F32,
        "expected a two-dimensional L2 vector field"
    );
    let heap = index.heap_relation().context("missing heap relation")?;
    let mut visibility =
        VisibilityChecker::with_rel_and_snap(&heap, unsafe { pg_sys::GetActiveSnapshot() })
            .with_ffhelper(Arc::new(FFHelper::for_ctid(&reader)));
    let entries = reader.segment_meta_entries();
    let mut snapshot = Vec::new();
    for (ord, segment) in reader.segment_readers().iter().enumerate() {
        let id = segment.segment_id();
        let centroid = SegmentStats::of_reader(segment)?
            .map(|stats| stats.vector_partition(field))
            .transpose()?
            .flatten();
        let entry = entries.get(&id).context("missing segment entry")?;
        let mutable = entry.is_mutable();
        let bytes = (!mutable).then(|| entry.byte_size());
        let vectors = segment.vector_index(field)?;
        let info = vectors.info()?;
        let format = info.as_ref().map(|info| match info.format {
            VectorStorageFormat::Flat => "flat",
            VectorStorageFormat::Ivf => "ivf",
        });
        let cells = info.and_then(|info| info.num_centroids).unwrap_or_default();
        let keys = segment.fast_fields().i64(&key)?;
        let docs: Vec<_> = segment.doc_ids_alive().collect();
        let mut ctids = Vec::new();
        visibility.check_segment_docs(u32::try_from(ord)?, &docs, &mut ctids);
        let mut points = Vec::new();
        let mut point_by_doc = HashMap::default();
        for (doc, ctid) in docs.into_iter().zip(ctids) {
            let Some(ctid) = ctid else { continue };
            let mut item_pointer = pg_sys::ItemPointerData::default();
            u64_to_item_pointer(ctid, &mut item_pointer);
            let (block, offset) = item_pointer_get_both(item_pointer);
            let ctid = format!("({block},{offset})");
            let id = keys.first(doc).context("missing bigint key")?;
            point_by_doc.insert(doc, points.len());
            let xy = vectors
                .vector_bytes(doc)?
                .map(|bytes| -> Result<_> {
                    let ([x, y], []) = bytes.as_chunks::<{ size_of::<f32>() }>() else {
                        bail!("invalid 2D vector bytes");
                    };
                    Ok([f32::from_le_bytes(*x), f32::from_le_bytes(*y)])
                })
                .transpose()?;
            points.push(VectorSnapshotPoint {
                id,
                ctid,
                xy,
                cells: Vec::new(),
            });
        }
        for cell in 0..cells {
            let docs = vectors.cluster_doc_ids(cell)?.context("missing IVF cell")?;
            for doc in docs {
                if let Some(&point) = point_by_doc.get(&doc) {
                    points[point].cells.push(cell);
                }
            }
        }
        snapshot.push(VectorSnapshotSegment {
            id: id.uuid_string(),
            mutable,
            bytes,
            centroid,
            format,
            cells,
            points,
        });
    }
    Ok(JsonB(serde_json::to_value(snapshot)?))
}

/// The field's quantization build target. The format version describes settings serialization.
#[pg_extern(schema = "pdb")]
#[allow(clippy::type_complexity)]
fn vector_config(
    index: IndexOid,
    field: String,
) -> anyhow::Result<
    TableIterator<
        'static,
        (
            name!(index_oid, pg_sys::Oid),
            name!(quantized, bool),
            name!(layers, Option<Vec<i32>>),
            name!(bytes_per_row, Option<i32>),
            name!(settings_version, Option<i32>),
        ),
    >,
> {
    let index = index.read();
    let index_kind = IndexKind::for_index(index.clone())?;
    if !index.is_usable() {
        return Ok(TableIterator::new(Vec::new()));
    }
    let mut rows = Vec::new();
    for index in index_kind.partitions() {
        if !index.is_usable() {
            continue;
        }
        let schema = index.schema()?;
        anyhow::ensure!(
            matches!(
                schema.get_field_type(&field),
                Some(SearchFieldType::Vector(..))
            ),
            "`{field}` is not a vector field of the index"
        );
        let settings = load_index_settings(&index)?;
        let config = settings
            .as_ref()
            .into_iter()
            .flat_map(|settings| &settings.vector_quantization)
            .find(|config| config.field == field);
        let layers = config.map(|config| {
            config
                .layers
                .iter()
                .map(|layer| i32::from(layer.bits))
                .collect()
        });
        let bytes = config
            .map(|config| i32::try_from(config.bytes_per_row()))
            .transpose()
            .context("quantized bytes per row exceeds SQL integer range")?;
        let version = config
            .map(|config| i32::try_from(config.format_version))
            .transpose()
            .context("quantization format exceeds SQL integer range")?;
        rows.push((index.oid(), config.is_some(), layers, bytes, version));
    }
    Ok(TableIterator::new(rows))
}

/// Per-cluster posting-list sizes for a single vector
/// `field` of `index`, one row per segment that stores that field, in cluster
/// order.
#[pg_extern(schema = "pdb")]
#[allow(clippy::type_complexity)]
fn vector_clusters(
    index: IndexOid,
    field: String,
) -> anyhow::Result<
    TableIterator<'static, (name!(segno, String), name!(cluster_sizes, Option<Vec<i64>>))>,
> {
    let index = index.read();
    let index_kind = IndexKind::for_index(index.clone())?;
    if !index.is_usable() {
        return Ok(TableIterator::new(Vec::new()));
    }

    let mut rows = Vec::new();
    for index in index_kind.partitions() {
        if !index.is_usable() {
            continue;
        }
        let (search_reader, vector_field, _) = open_vector_field(&index, &field)?;
        for segment_reader in search_reader.segment_readers() {
            let vector_index = segment_reader.vector_index(vector_field)?;
            if vector_index.info()?.is_none() {
                continue;
            }
            let sizes = vector_index
                .cluster_sizes()?
                .map(|sizes| sizes.into_iter().map(i64::from).collect());
            rows.push((segment_reader.segment_id().short_uuid_string(), sizes));
        }
    }

    Ok(TableIterator::new(rows))
}

/// Returns the list of segments that contain the specified [`pg_sys::ItemPointerData]` heap tuple
/// identifier.
///
/// If the specified `ctid` is the result of a HOT chain update, then it's likely this function will
/// return NULL -- HOT chains cannot be "reverse searched".
///
/// Otherwise, if this function returns NULL that is likely indicative of a pg_search bug.  We wish
/// you luck in determining which is which.
#[pg_extern(schema = "pdb")]
fn find_ctid(index: IndexOid, ctid: pg_sys::ItemPointerData) -> Result<Option<Vec<String>>> {
    let index = index.read();
    let ctid_u64 = item_pointer_to_u64(ctid);
    let query = SearchQueryInput::FieldedQuery {
        field: CTID_FIELD_NAME.into(),
        query: pdb_query::Query::Term {
            value: ctid_u64.into(),
        },
    };
    let search_index =
        SearchIndexReader::open(&index, Arc::new(query), false, MvccSatisfies::Snapshot)?;
    let results = search_index.search();

    let results = results
        .map(|(_, doc_address)| {
            search_index.segment_readers()[doc_address.segment_ord as usize]
                .segment_id()
                .short_uuid_string()
        })
        .collect::<Vec<_>>();

    if results.is_empty() {
        panic!(
            "find_ctid: didn't find segment for: {:?}.  segments={:#?}",
            pgrx::itemptr::item_pointer_get_both(ctid),
            search_index.segment_ids()
        );
    } else {
        Ok(Some(results))
    }
}

/// Deprecated: Use `pdb.verify_index` instead, which includes checksum validation
/// along with additional integrity checks.
#[pg_extern]
fn validate_checksum(index: IndexOid) -> Result<SetOfIterator<'static, String>> {
    let index = index.read();
    pgrx::warning!(
        "validate_checksum is deprecated. Use pdb.verify_index('{}') instead, \
         which includes checksum validation along with additional integrity checks.",
        index.name()
    );

    // open the specified index
    let search_reader = SearchIndexReader::empty(&index, MvccSatisfies::Snapshot)?;

    let failed = search_reader.validate_checksum()?;
    Ok(SetOfIterator::new(
        failed.into_iter().map(|path| path.display().to_string()),
    ))
}

/// Outcome of the `heapallindexed` check.
struct HeapAllIndexedResult {
    /// Live index documents read.
    index_docs: usize,
    /// Live index documents with no ctid value, which means the index is corrupt.
    docs_without_ctid: usize,
    /// Heap tuples visible to the snapshot that the index should contain.
    heap_tuples: usize,
    /// How many of `heap_tuples` were checked after sampling.
    heap_tuples_checked: usize,
    /// (block, offset) of each checked heap tuple that has no index document.
    unindexed: Vec<(u32, u16)>,
}

/// Whether `ctid` falls in the sample. Both sides of the check sample by ctid, so a sampled
/// heap tuple is only ever compared against the sampled index documents that could match it.
fn ctid_in_sample(ctid: u64, threshold: Option<u32>) -> bool {
    threshold.is_none_or(|threshold| {
        let hash = (ctid.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as u32;
        hash <= threshold
    })
}

/// Postgres' Bloom filter (`lib/bloomfilter.h`), the one amcheck's `heapallindexed` uses.
/// pgrx does not bind it.
#[repr(C)]
struct BloomFilter {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn bloom_create(
        total_elems: i64,
        bloom_work_mem: std::ffi::c_int,
        seed: u64,
    ) -> *mut BloomFilter;
    fn bloom_free(filter: *mut BloomFilter);
    fn bloom_add_element(filter: *mut BloomFilter, elem: *mut u8, len: usize);
    fn bloom_lacks_element(filter: *mut BloomFilter, elem: *mut u8, len: usize) -> bool;
    fn bloom_prop_bits_set(filter: *mut BloomFilter) -> f64;
}

/// The ctids the index holds, fingerprinted into a Bloom filter as amcheck does: sized for
/// the expected number of elements, at most `maintenance_work_mem`, with a fresh random seed.
///
/// A Bloom filter never lacks an element it was given, so every heap tuple reported missing
/// is missing. It may claim elements it was never given, so it can miss a missing tuple; a
/// fresh seed each run keeps those misses from repeating.
///
/// The filter is allocated in the current memory context, which frees it if verification
/// errors out.
struct IndexedCtids(*mut BloomFilter);

impl IndexedCtids {
    fn new(expected: usize) -> Self {
        unsafe {
            let seed = pg_sys::pg_prng_uint64(&raw mut pg_sys::pg_global_prng_state);
            // amcheck never sizes for zero elements, and bloom_create divides by the count.
            IndexedCtids(bloom_create(
                expected.max(1) as i64,
                pg_sys::maintenance_work_mem,
                seed,
            ))
        }
    }

    fn insert(&mut self, ctid: u64) {
        let mut bytes = ctid.to_le_bytes();
        unsafe { bloom_add_element(self.0, bytes.as_mut_ptr(), bytes.len()) };
    }

    fn lacks(&self, ctid: u64) -> bool {
        let mut bytes = ctid.to_le_bytes();
        unsafe { bloom_lacks_element(self.0, bytes.as_mut_ptr(), bytes.len()) }
    }

    /// The fraction of the filter's bits that are set.
    fn prop_bits_set(&self) -> f64 {
        unsafe { bloom_prop_bits_set(self.0) }
    }

    fn free(self) {
        unsafe { bloom_free(self.0) };
    }
}

/// State for [`heapallindexed_callback`].
struct HeapAllIndexedScan {
    /// Ctids of the sampled live index documents.
    indexed: IndexedCtids,
    sample_threshold: Option<u32>,
    heap_tuples: usize,
    heap_tuples_checked: usize,
    unindexed: Vec<(u32, u16)>,
    report_progress: bool,
    progress_interval: usize,
}

#[pg_guard]
unsafe extern "C-unwind" fn heapallindexed_callback(
    _indexrel: pg_sys::Relation,
    ctid: pg_sys::ItemPointer,
    _values: *mut pg_sys::Datum,
    _isnull: *mut bool,
    _tuple_is_alive: bool,
    state: *mut std::os::raw::c_void,
) {
    let state = &mut *state.cast::<HeapAllIndexedScan>();
    state.heap_tuples += 1;
    if state.heap_tuples.is_multiple_of(10_000) {
        pgrx::check_for_interrupts();
    }

    // For a heap-only tuple the scan passes the ctid of its HOT chain's root, which is the
    // ctid the index holds for it.
    let ctid_u64 = item_pointer_to_u64(*ctid);
    if !ctid_in_sample(ctid_u64, state.sample_threshold) {
        return;
    }
    state.heap_tuples_checked += 1;
    if state.indexed.lacks(ctid_u64) {
        state
            .unindexed
            .push(pgrx::itemptr::item_pointer_get_both(*ctid));
    }

    if state.report_progress
        && state
            .heap_tuples_checked
            .is_multiple_of(state.progress_interval)
    {
        pgrx::notice!(
            "verify_index: Heap check progress: {} heap tuples checked, {} missing from index so far",
            state.heap_tuples_checked,
            state.unindexed.len()
        );
    }
}

/// Verifies that every heap tuple the index should contain has a document in the index,
/// mirroring amcheck's `heapallindexed`.
///
/// The ctids of the live documents in every segment `search_reader` sees are fingerprinted
/// first, into a Bloom filter sized like amcheck's (see [`IndexedCtids`]).
/// The heap is then scanned with `table_index_build_scan`, the scan an index build uses, under
/// the same MVCC snapshot the reader was opened with, so it yields exactly the tuples (HOT chain
/// roots, partial index predicate applied) that an index built from that snapshot would hold.
/// Each one whose ctid is not among the indexed ctids is reported.
///
/// Dead heap tuples are not visible to the snapshot and are not checked, so index documents
/// for them, which remain until VACUUM removes them, do not count as failures.
fn verify_heap_all_indexed(
    index_rel: &PgSearchRelation,
    heap_rel: &PgSearchRelation,
    search_reader: &SearchIndexReader,
    sample_rate: Option<f64>,
    report_progress: bool,
    verbose: bool,
) -> Result<HeapAllIndexedResult> {
    let sample_threshold = sample_rate.map(|r| (r * u32::MAX as f64) as u32);

    // Phase 1: fingerprint the ctids of the sampled live index documents.
    let live_docs: usize = search_reader
        .segment_readers()
        .iter()
        .map(|r| r.num_docs() as usize)
        .sum();
    let expected = (live_docs as f64 * sample_rate.unwrap_or(1.0)).ceil() as usize;
    let mut indexed = IndexedCtids::new(expected);
    let mut index_docs = 0usize;
    let mut docs_without_ctid = 0usize;
    for (seg_idx, segment_reader) in search_reader.segment_readers().iter().enumerate() {
        if verbose {
            pgrx::notice!(
                "verify_index: Heap check - reading ctids of segment {} (id={}, {} docs)",
                seg_idx,
                segment_reader.segment_id().short_uuid_string(),
                segment_reader.num_docs()
            );
        }
        let ctid_column = FFType::new_ctid(segment_reader.fast_fields());
        let alive_bitset = segment_reader.alive_bitset();
        for doc_id in 0..segment_reader.max_doc() {
            if let Some(bitset) = &alive_bitset
                && !bitset.is_alive(doc_id)
            {
                continue;
            }
            index_docs += 1;
            // Every indexed document must have a ctid.
            match ctid_column.as_u64(doc_id) {
                Some(ctid) if ctid_in_sample(ctid, sample_threshold) => indexed.insert(ctid),
                Some(_) => {}
                None => docs_without_ctid += 1,
            }
            if index_docs.is_multiple_of(10_000) {
                pgrx::check_for_interrupts();
            }
        }
    }

    if report_progress {
        pgrx::notice!(
            "verify_index: Heap check - fingerprinted the ctids of {} docs, scanning heap",
            index_docs
        );
    }

    let mut scan_state = HeapAllIndexedScan {
        indexed,
        sample_threshold,
        heap_tuples: 0,
        heap_tuples_checked: 0,
        unindexed: Vec::new(),
        report_progress,
        progress_interval: (index_docs / 20).max(100_000),
    };

    // Phase 2: scan the heap for the tuples the index should contain.
    unsafe {
        // The snapshot the reader was opened with: a heap tuple committed after it is absent
        // from the reader's segments without that being a fault.
        let snapshot = pg_sys::RegisterSnapshot(pg_sys::GetActiveSnapshot());

        // As amcheck does: under a transaction snapshot, an index whose pg_index row carries
        // indcheckxmin may lack entries for broken HOT chains that snapshot still sees.
        let index = index_rel.as_ptr();
        if pg_sys::XactIsoLevel >= pg_sys::XACT_REPEATABLE_READ as i32
            && (*(*index).rd_index).indcheckxmin
        {
            let index_xmin = (*(*(*index).rd_indextuple).t_data).t_choice.t_heap.t_xmin;
            if !pg_sys::TransactionIdPrecedes(index_xmin, (*snapshot).xmin) {
                pg_sys::UnregisterSnapshot(snapshot);
                anyhow::bail!(
                    "index \"{}\" cannot be verified using transaction snapshot",
                    index_rel.name()
                );
            }
        }

        let scan = pg_sys::table_beginscan_strat(
            heap_rel.as_ptr(),
            snapshot,
            0,
            std::ptr::null_mut(),
            true,
            true,
        );
        let index_info = index_rel.index_info();
        // An MVCC scan: only the tuples visible to `snapshot` reach the callback.
        (*index_info).ii_Concurrent = true;
        (*index_info).ii_Unique = false;
        (*index_info).ii_ExclusionOps = std::ptr::null_mut();
        (*index_info).ii_ExclusionProcs = std::ptr::null_mut();
        (*index_info).ii_ExclusionStrats = std::ptr::null_mut();

        // Ends `scan`, but leaves `snapshot` registered.
        pg_sys::table_index_build_scan(
            heap_rel.as_ptr(),
            index,
            index_info,
            true,
            false,
            Some(heapallindexed_callback),
            std::ptr::addr_of_mut!(scan_state).cast(),
            scan,
        );
        pg_sys::UnregisterSnapshot(snapshot);
    }

    if report_progress {
        pgrx::notice!(
            "verify_index: Heap check complete. Checked {} of {} heap tuples, {} missing from index{}",
            scan_state.heap_tuples_checked,
            scan_state.heap_tuples,
            scan_state.unindexed.len(),
            if docs_without_ctid > 0 {
                format!(
                    ", {} index docs without ctid (corruption)",
                    docs_without_ctid
                )
            } else {
                String::new()
            }
        );
    }

    // As amcheck does, report how full the filter was only at DEBUG1: the fuller, the more
    // likely a missing tuple went undetected.
    pgrx::debug1!(
        "finished verifying presence of {} tuples from table \"{}\" with bitset {:.2}% set",
        scan_state.heap_tuples_checked,
        heap_rel.name(),
        100.0 * scan_state.indexed.prop_bits_set()
    );
    scan_state.indexed.free();

    Ok(HeapAllIndexedResult {
        index_docs,
        docs_without_ctid,
        heap_tuples: scan_state.heap_tuples,
        heap_tuples_checked: scan_state.heap_tuples_checked,
        unindexed: scan_state.unindexed,
    })
}

#[pg_extern(sql = "")]
fn create_bm25_jsonb() {}

#[allow(clippy::type_complexity)]
#[pg_extern(schema = "pdb")]
fn storage_info(
    index: IndexOid,
) -> TableIterator<'static, (name!(block, i64), name!(max_offset, i32))> {
    let index = index.read();
    let segment_components = MetaPage::open(&index).segment_metas();
    let bman = segment_components.bman();
    let (mut blockno, mut buffer) = segment_components.get_start_blockno();
    let mut data = vec![];

    while blockno != pg_sys::InvalidBlockNumber {
        buffer = bman.get_buffer_exchange(blockno, buffer);
        let page = buffer.page();
        let max_offset = page.max_offset_number();
        data.push((blockno as i64, max_offset as i32));
        blockno = page.next_blockno();
    }

    TableIterator::new(data)
}

#[allow(clippy::type_complexity)]
#[pg_extern(schema = "pdb")]
fn page_info(
    index: IndexOid,
    blockno: i64,
) -> anyhow::Result<
    TableIterator<
        'static,
        (
            name!(offsetno, i32),
            name!(size, i32),
            name!(visible, bool),
            name!(recyclable, bool),
            name!(contents, JsonB),
        ),
    >,
> {
    let index = index.read();
    let mut segment_components = MetaPage::open(&index).segment_metas();
    let bman = segment_components.bman_mut();
    let buffer = bman.get_buffer(blockno as pg_sys::BlockNumber);
    let page = buffer.page();
    let max_offset = page.max_offset_number();

    if max_offset == pg_sys::InvalidOffsetNumber {
        return Ok(TableIterator::new(vec![]));
    }

    let mut data = vec![];

    for offsetno in pg_sys::FirstOffsetNumber..=max_offset {
        unsafe {
            if let Some((entry, size)) = page.deserialize_item::<SegmentMetaEntry>(offsetno) {
                data.push((
                    offsetno as i32,
                    size as i32,
                    entry.visible(),
                    entry.recyclable(bman),
                    JsonB(serde_json::to_value(entry)?),
                ))
            } else {
                data.push((offsetno as i32, 0_i32, false, false, JsonB(Value::Null)))
            }
        }
    }

    Ok(TableIterator::new(data))
}

#[pg_extern(schema = "pdb")]
fn version_info() -> TableIterator<'static, (name!(version, String), name!(build_mode, String))> {
    let version = option_env!("CARGO_PKG_VERSION")
        .unwrap_or("unknown")
        .to_string();

    let build_mode = if cfg!(debug_assertions) {
        "debug".to_string()
    } else {
        "release".to_string()
    };

    TableIterator::once((version, build_mode))
}

#[pg_extern(name = "force_merge")]
fn force_merge_pretty_bytes(
    _index: IndexOid,
    _oversized_layer_size_pretty: String,
) -> anyhow::Result<TableIterator<'static, (name!(new_segments, i64), name!(merged_segments, i64))>>
{
    anyhow::bail!("force_merge is deprecated, run `VACUUM` instead");
}

#[pg_extern(name = "force_merge")]
fn force_merge_raw_bytes(
    _index: IndexOid,
    _oversized_layer_size_bytes: i64,
) -> anyhow::Result<TableIterator<'static, (name!(new_segments, i64), name!(merged_segments, i64))>>
{
    anyhow::bail!("force_merge is deprecated, run `VACUUM` instead");
}

#[pg_extern(schema = "pdb")]
fn merge_lock_garbage_collect(index: IndexOid) -> SetOfIterator<'static, i32> {
    unsafe {
        let index = index.maintain();
        let metadata = MetaPage::open(&index);
        let merge_lock = metadata.acquire_merge_lock();
        let mut merge_list = merge_lock.merge_list();
        let before = merge_list.list();
        merge_list.garbage_collect(pg_sys::ReadNextFullTransactionId());
        let after = merge_list.list();
        drop(merge_lock);

        let before_pids = before
            .into_iter()
            .map(|entry| entry.pid)
            .collect::<HashSet<_>>();
        let after_pids = after
            .into_iter()
            .map(|entry| entry.pid)
            .collect::<HashSet<_>>();
        let mut garbage_collected_pids = before_pids
            .difference(&after_pids)
            .copied()
            .collect::<Vec<_>>();
        garbage_collected_pids.sort_unstable();
        SetOfIterator::new(garbage_collected_pids)
    }
}

// The V1 API has these functions in the `paradedb` schema. Each one runs the same C function as
// the `pdb` function of that name.
extension_sql!(
    r#"
CREATE FUNCTION "schema"(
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

CREATE FUNCTION "index_fields"(
    "index" regclass
) RETURNS jsonb
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'index_fields_wrapper';

CREATE FUNCTION "layer_sizes"(
    "index" regclass
) RETURNS NUMERIC[]
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'layer_sizes_wrapper';

CREATE FUNCTION "background_layer_sizes"(
    "index" regclass
) RETURNS NUMERIC[]
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'background_layer_sizes_wrapper';

CREATE FUNCTION "combined_layer_sizes"(
    "index" regclass
) RETURNS NUMERIC[]
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'combined_layer_sizes_wrapper';

CREATE FUNCTION "index_created_at"(
    "index" regclass
) RETURNS timestamp with time zone
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'index_created_at_wrapper';

CREATE FUNCTION "index_created_by"(
    "index" regclass
) RETURNS TEXT
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'index_created_by_wrapper';

CREATE FUNCTION "merge_info"(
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

CREATE FUNCTION "vacuum_info"(
    "index" regclass
) RETURNS TABLE (
    "index_name" TEXT,
    "segno" TEXT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'vacuum_info_wrapper';

CREATE FUNCTION "index_info"(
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

CREATE FUNCTION "vector_info"(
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

CREATE FUNCTION "vector_config"(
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

CREATE FUNCTION "vector_clusters"(
    "index" regclass,
    "field" TEXT
) RETURNS TABLE (
    "segno" TEXT,
    "cluster_sizes" bigint[]
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_clusters_wrapper';

CREATE FUNCTION "find_ctid"(
    "index" regclass,
    "ctid" tid
) RETURNS TEXT[]
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'find_ctid_wrapper';

CREATE FUNCTION "storage_info"(
    "index" regclass
) RETURNS TABLE (
    "block" bigint,
    "max_offset" INT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'storage_info_wrapper';

CREATE FUNCTION "page_info"(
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

CREATE FUNCTION "version_info"() RETURNS TABLE (
    "version" TEXT,
    "build_mode" TEXT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'version_info_wrapper';

CREATE FUNCTION "merge_lock_garbage_collect"(
    "index" regclass
) RETURNS SETOF INT
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'merge_lock_garbage_collect_wrapper';

CREATE FUNCTION "vector_dims"(
    "input" pdb.vector
) RETURNS INT
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_dims_wrapper';

CREATE FUNCTION "fsm_info"(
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

CREATE FUNCTION "fsm_size"(
    "index" regclass
) RETURNS bigint
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'fsm_size_wrapper';

CREATE FUNCTION "reset_bgworker_state"(
    "index" regclass
) RETURNS void
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'reset_bgworker_state_wrapper';

CREATE FUNCTION "bgmerger_state"(
    "index" regclass
) RETURNS TABLE (
    "pid" INT,
    "state" TEXT
)
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'bgmerger_state_wrapper';

CREATE FUNCTION "random_words"(
    "num_words" INT
) RETURNS TEXT
STRICT
LANGUAGE c
AS 'MODULE_PATHNAME', 'random_words_wrapper';

CREATE FUNCTION paradedb.vector_estimator_info(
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
"#,
    name = "v1_admin_functions",
    requires = ["pdb_vector_type"]
);

// Deprecated: Use `pdb.index_layer_info` instead.
extension_sql!(
    r#"create view paradedb.index_layer_info as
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

GRANT SELECT ON paradedb.index_layer_info TO PUBLIC;
"#,
    name = "index_layer_info",
    requires = [index_info, layer_sizes]
);

// `pdb.index_layer_info` supersedes `paradedb.index_layer_info`
// It shows both the foreground and background layer sizes, whereas
// `paradedb.index_layer_info` only shows the foreground layer sizes.
extension_sql!(
    r#"create view pdb.index_layer_info as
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

GRANT SELECT ON pdb.index_layer_info TO PUBLIC;
"#,
    name = "pdb_index_layer_info",
    requires = [index_info, combined_layer_sizes]
);

// =============================================================================
// pdb schema functions for index verification
// =============================================================================

#[pgrx::pg_schema]
pub mod pdb {
    use super::*;

    /// Verify the integrity of a ParadeDB index, similar to PostgreSQL's amcheck extension.
    ///
    /// This function performs various verification checks on the index:
    /// - Schema validation: Ensures the index schema can be loaded
    /// - Index readability: Verifies the index can be opened for reading
    /// - Segment checksum validation: Uses Tantivy's built-in checksums to detect corruption
    /// - Segment metadata consistency: Checks that segment metadata is internally consistent
    /// - Heap-all-indexed validation (optional): Like amcheck's `heapallindexed`, verifies that every
    ///   heap tuple visible to the current snapshot has a document in the index
    ///
    /// # Arguments
    /// * `index` - The ParadeDB index to verify (name or OID)
    /// * `heapallindexed` - If true, verify that every visible heap tuple is in the index.
    ///   This is expensive but thorough. Default: false
    /// * `sample_rate` - For large indexes, check only this fraction of documents (0.0-1.0).
    ///   Default: NULL (100%). Use lower values for quick spot checks.
    /// * `report_progress` - If true, emit progress messages via NOTICE. Default: false
    /// * `verbose` - If true, show detailed segment-by-segment progress and resume hints.
    ///   Useful for resuming after connection drops. Default: false
    /// * `on_error_stop` - If true, stop verification on first error found (like pg_amcheck
    ///   --on-error-stop). Default: false
    /// * `segment_ids` - Optional array of segment indices to verify (0-based). If NULL,
    ///   verify all segments. Use for manual parallelization across database connections.
    ///
    /// # Returns
    /// A table with columns:
    /// - `check_name`: Name of the verification check (e.g., "my_index: schema_valid")
    /// - `passed`: Whether the check passed (true/false)
    /// - `details`: Additional details about the check result
    ///
    /// # Example
    /// ```sql
    /// -- Basic verification
    /// SELECT * FROM pdb.verify_index('my_index');
    ///
    /// -- With heap reference validation (thorough but slower)
    /// SELECT * FROM pdb.verify_index('my_index', heapallindexed := true);
    ///
    /// -- For large indexes: sample 10% of documents with progress reporting
    /// SELECT * FROM pdb.verify_index('my_index',
    ///     heapallindexed := true,
    ///     sample_rate := 0.1,
    ///     report_progress := true);
    ///
    /// -- Verbose mode: show segment list and resume hints
    /// SELECT * FROM pdb.verify_index('my_index',
    ///     heapallindexed := true,
    ///     report_progress := true,
    ///     verbose := true);
    ///
    /// -- Manual parallelization: run from separate database connections
    /// -- First, list all segments:
    /// SELECT * FROM pdb.index_segments('my_index');
    /// -- Then split verification across connections:
    /// -- Connection 1:
    /// SELECT * FROM pdb.verify_index('my_index',
    ///     heapallindexed := true,
    ///     segment_ids := ARRAY[0,1,2]);
    /// -- Connection 2:
    /// SELECT * FROM pdb.verify_index('my_index',
    ///     heapallindexed := true,
    ///     segment_ids := ARRAY[3,4,5]);
    ///
    /// -- Stop on first error (like pg_amcheck --on-error-stop)
    /// SELECT * FROM pdb.verify_index('my_index', on_error_stop := true);
    /// ```
    #[allow(clippy::type_complexity)]
    #[pg_extern]
    pub fn verify_index(
        index: IndexOid,
        heapallindexed: default!(bool, false),
        sample_rate: default!(Option<f64>, "NULL"),
        report_progress: default!(bool, false),
        verbose: default!(bool, false),
        on_error_stop: default!(bool, false),
        segment_ids: default!(Option<Vec<i32>>, "NULL"),
    ) -> Result<
        TableIterator<
            'static,
            (
                name!(check_name, String),
                name!(passed, bool),
                name!(details, Option<String>),
            ),
        >,
    > {
        // Validate sample_rate (None means check all)
        let sample_rate = sample_rate.map(|r| r.clamp(0.0, 1.0));

        // Convert segment_ids to a HashSet for O(1) lookup
        let segment_filter: Option<HashSet<usize>> = segment_ids.map(|ids| {
            ids.into_iter()
                .filter(|&id| id >= 0)
                .map(|id| id as usize)
                .collect()
        });

        let index_rel = index.read();
        // Verification reads the heap, so each leaf opens after its table. Only the
        // requested relation is authorized, as a scan through the parent would be.
        let partitions: Box<dyn Iterator<Item = IndexAccess>> =
            if is_partitioned_index(index_rel.oid()) {
                Box::new(leaf_partition_index_accesses(&index_rel))
            } else {
                Box::new(std::iter::once(index_rel))
            };

        let mut results = Vec::new();
        for partition in partitions {
            let partition_name = partition.name().to_owned();

            if report_progress {
                pgrx::notice!("verify_index: Starting verification of {}", partition_name);
            }

            // Check 1: Schema validation
            let schema_result = partition.schema();
            match &schema_result {
                Ok(_schema) => {
                    results.push((
                        format!("{}: schema_valid", partition_name),
                        true,
                        Some("Index schema loaded successfully".to_string()),
                    ));
                }
                Err(e) => {
                    results.push((
                        format!("{}: schema_valid", partition_name),
                        false,
                        Some(format!("Failed to load index schema: {}", e)),
                    ));
                    // If schema fails, we can't do much more for this partition
                    if on_error_stop {
                        return Ok(TableIterator::new(results));
                    }
                    continue;
                }
            }

            // Check 2: Open index reader
            let reader_result = SearchIndexReader::empty(&partition, MvccSatisfies::Snapshot);
            let search_reader = match reader_result {
                Ok(reader) => {
                    results.push((
                        format!("{}: index_readable", partition_name),
                        true,
                        Some("Index reader opened successfully".to_string()),
                    ));
                    reader
                }
                Err(e) => {
                    results.push((
                        format!("{}: index_readable", partition_name),
                        false,
                        Some(format!("Failed to open index reader: {}", e)),
                    ));
                    if on_error_stop {
                        return Ok(TableIterator::new(results));
                    }
                    continue;
                }
            };

            // Check 3: Segment checksum validation
            if report_progress {
                pgrx::notice!("verify_index: Validating checksums for {}", partition_name);
            }
            let checksum_result = search_reader.validate_checksum();
            let mut checksum_failed = false;
            match checksum_result {
                Ok(failed_checksums) => {
                    if failed_checksums.is_empty() {
                        results.push((
                            format!("{}: checksums_valid", partition_name),
                            true,
                            Some("All segment checksums validated successfully".to_string()),
                        ));
                    } else {
                        checksum_failed = true;
                        let failed_files: Vec<_> = failed_checksums
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect();
                        results.push((
                            format!("{}: checksums_valid", partition_name),
                            false,
                            Some(format!(
                                "Checksum validation failed for {} files: {}",
                                failed_files.len(),
                                failed_files.join(", ")
                            )),
                        ));
                    }
                }
                Err(e) => {
                    checksum_failed = true;
                    results.push((
                        format!("{}: checksums_valid", partition_name),
                        false,
                        Some(format!("Checksum validation error: {}", e)),
                    ));
                }
            }
            if on_error_stop && checksum_failed {
                return Ok(TableIterator::new(results));
            }

            // Check 4: Segment metadata consistency
            let segment_readers = search_reader.segment_readers();
            let num_segments = segment_readers.len();
            let mut segment_issues = Vec::new();
            let mut segments_checked = 0usize;

            // Build list of all segments with their IDs for progress reporting
            let all_segments: Vec<(usize, String)> = segment_readers
                .iter()
                .enumerate()
                .map(|(idx, r)| (idx, r.segment_id().short_uuid_string()))
                .collect();

            // Determine which segments will be processed
            let segments_to_process: Vec<(usize, String)> = all_segments
                .iter()
                .filter(|(idx, _)| {
                    segment_filter
                        .as_ref()
                        .is_none_or(|filter| filter.contains(idx))
                })
                .cloned()
                .collect();

            // Log segment list at the start for resumability (only in verbose mode)
            if verbose {
                let all_segment_list: Vec<String> = all_segments
                    .iter()
                    .map(|(idx, id)| format!("{}:{}", idx, id))
                    .collect();
                pgrx::notice!(
                    "verify_index: {} has {} segments: [{}]",
                    partition_name,
                    num_segments,
                    all_segment_list.join(", ")
                );

                if segment_filter.is_some() {
                    let to_process_list: Vec<String> = segments_to_process
                        .iter()
                        .map(|(idx, id)| format!("{}:{}", idx, id))
                        .collect();
                    pgrx::notice!(
                        "verify_index: Will process {} of {} segments: [{}]",
                        segments_to_process.len(),
                        num_segments,
                        to_process_list.join(", ")
                    );

                    // Log which segments to use for resuming if connection drops
                    let remaining_indices: Vec<String> = segments_to_process
                        .iter()
                        .map(|(idx, _)| idx.to_string())
                        .collect();
                    pgrx::notice!(
                        "verify_index: To resume from start, use: segment_ids := ARRAY[{}]",
                        remaining_indices.join(", ")
                    );
                }
            } else if report_progress {
                // Basic progress: just show segment count
                if segment_filter.is_some() {
                    pgrx::notice!(
                        "verify_index: Verifying {} of {} segments",
                        segments_to_process.len(),
                        num_segments
                    );
                } else {
                    pgrx::notice!("verify_index: Verifying {} segments", num_segments);
                }
            }

            for (idx, segment_reader) in segment_readers.iter().enumerate() {
                // Skip segments not in the filter (if filter is specified)
                if let Some(ref filter) = segment_filter
                    && !filter.contains(&idx)
                {
                    continue;
                }

                segments_checked += 1;
                let segment_id = segment_reader.segment_id().short_uuid_string();
                let num_docs = segment_reader.num_docs();
                let max_doc = segment_reader.max_doc();

                // Log progress for each segment
                if verbose {
                    pgrx::notice!(
                        "verify_index: Processing segment {}/{} (index={}, id={}, docs={})",
                        segments_checked,
                        segments_to_process.len(),
                        idx,
                        segment_id,
                        num_docs
                    );
                }

                // Basic sanity check: num_docs should not exceed max_doc
                if num_docs > max_doc {
                    segment_issues.push(format!(
                        "Segment {} ({}): num_docs ({}) exceeds max_doc ({})",
                        idx, segment_id, num_docs, max_doc
                    ));
                }

                // Check if fast fields are accessible (specifically ctid)
                let fast_fields = segment_reader.fast_fields();
                if fast_fields.u64(CTID_FIELD_NAME).is_err() {
                    segment_issues.push(format!(
                        "Segment {} ({}): ctid columnar field not accessible",
                        idx, segment_id
                    ));
                }

                // Log completion and resume hint after each segment (verbose mode only)
                if verbose {
                    let remaining: Vec<String> = segments_to_process
                        .iter()
                        .filter(|(i, _)| *i > idx)
                        .map(|(i, _)| i.to_string())
                        .collect();
                    if remaining.is_empty() {
                        pgrx::notice!(
                            "verify_index: Completed segment {} (index={}, id={}). All segments done.",
                            segments_checked,
                            idx,
                            segment_id
                        );
                    } else {
                        pgrx::notice!(
                            "verify_index: Completed segment {} (index={}, id={}). To resume: segment_ids := ARRAY[{}]",
                            segments_checked,
                            idx,
                            segment_id,
                            remaining.join(", ")
                        );
                    }
                }
            }

            let segment_info = if segment_filter.is_some() {
                format!(
                    "{} of {} segments validated successfully",
                    segments_checked, num_segments
                )
            } else {
                format!("{} segments validated successfully", num_segments)
            };

            if segment_issues.is_empty() {
                results.push((
                    format!("{}: segment_metadata_valid", partition_name),
                    true,
                    Some(segment_info),
                ));
            } else {
                results.push((
                    format!("{}: segment_metadata_valid", partition_name),
                    false,
                    Some(segment_issues.join("; ")),
                ));
                if on_error_stop {
                    return Ok(TableIterator::new(results));
                }
            }

            // Check 5: Heap-all-indexed validation (optional, expensive). Like amcheck's
            // heapallindexed, verifies that every heap tuple the index should contain has a
            // document in it.
            if heapallindexed {
                let check_name = format!("{}: heap_references_valid", partition_name);
                // A heap tuple can be in any segment, so this check always reads every segment.
                let segment_note = if segment_filter.is_some() {
                    " (segment_ids does not apply to the heap check, which covers all segments)"
                } else {
                    ""
                };
                if report_progress {
                    let sample_pct = sample_rate.map(|r| r * 100.0).unwrap_or(100.0);
                    pgrx::notice!(
                        "verify_index: Starting heap-all-indexed check for {} (sample_rate: {:.0}%){}",
                        partition_name,
                        sample_pct,
                        segment_note
                    );
                }

                // An index that is not valid (one CREATE INDEX CONCURRENTLY has not finished
                // building) is still missing heap tuples, so amcheck refuses to check it.
                if !unsafe { (*(*partition.as_ptr()).rd_index).indisvalid } {
                    results.push((
                        check_name,
                        false,
                        Some(
                            "Index is not valid; cannot check that all heap tuples are indexed"
                                .to_string(),
                        ),
                    ));
                    if on_error_stop {
                        return Ok(TableIterator::new(results));
                    }
                    continue;
                }

                let heap_check_result = super::verify_heap_all_indexed(
                    &partition,
                    partition.heap(),
                    &search_reader,
                    sample_rate,
                    report_progress,
                    verbose,
                );
                match heap_check_result {
                    Ok(result) => {
                        // A live document without a ctid means the index is corrupt.
                        if result.docs_without_ctid > 0 {
                            results.push((
                                format!("{}: ctid_field_valid", partition_name),
                                false,
                                Some(format!(
                                    "{} documents missing ctid in index (corruption detected)",
                                    result.docs_without_ctid
                                )),
                            ));
                            if on_error_stop {
                                return Ok(TableIterator::new(results));
                            }
                        } else {
                            results.push((
                                format!("{}: ctid_field_valid", partition_name),
                                true,
                                Some(format!(
                                    "All {} documents have valid ctid",
                                    result.index_docs
                                )),
                            ));
                        }

                        let sample_info = if sample_rate.is_some_and(|r| r < 1.0) {
                            format!(
                                " (sampled {} of {} heap tuples)",
                                result.heap_tuples_checked, result.heap_tuples
                            )
                        } else {
                            String::new()
                        };
                        if result.unindexed.is_empty() {
                            results.push((
                                check_name,
                                true,
                                Some(format!(
                                    "All {} visible heap tuples are indexed{}{}",
                                    result.heap_tuples_checked, sample_info, segment_note
                                )),
                            ));
                        } else {
                            // Limit the number of reported ctids
                            let sample: Vec<_> = result
                                .unindexed
                                .iter()
                                .take(10)
                                .map(|ctid| format!("{:?}", ctid))
                                .collect();
                            let more = if result.unindexed.len() > 10 {
                                format!(" (and {} more)", result.unindexed.len() - 10)
                            } else {
                                String::new()
                            };
                            results.push((
                                check_name,
                                false,
                                Some(format!(
                                    "{} of {} visible heap tuples missing from index{}: {}{}{}",
                                    result.unindexed.len(),
                                    result.heap_tuples_checked,
                                    sample_info,
                                    sample.join(", "),
                                    more,
                                    segment_note
                                )),
                            ));
                            if on_error_stop {
                                return Ok(TableIterator::new(results));
                            }
                        }
                    }
                    Err(e) => {
                        results.push((
                            check_name,
                            false,
                            Some(format!("Heap check failed: {}", e)),
                        ));
                        if on_error_stop {
                            return Ok(TableIterator::new(results));
                        }
                    }
                }
            }

            if report_progress {
                pgrx::notice!("verify_index: Completed verification of {}", partition_name);
            }
        }

        Ok(TableIterator::new(results))
    }

    /// List all segments in a ParadeDB index.
    ///
    /// Returns information about each Tantivy segment in the index. This is useful for:
    /// - Understanding index structure and segment distribution
    /// - Planning parallel verification with `pdb.verify_index(..., segment_ids := ...)`
    /// - Automating multi-client index checks
    /// - Monitoring segment merging and index health
    ///
    /// # Arguments
    /// * `index` - The ParadeDB index to inspect (name or OID)
    ///
    /// # Returns
    /// A table with columns:
    /// - `partition_name`: Name of the index partition
    /// - `segment_idx`: Segment index (0-based, use with `segment_ids` parameter)
    /// - `segment_id`: Tantivy segment UUID (short form)
    /// - `num_docs`: Number of live documents in the segment
    /// - `num_deleted`: Number of deleted (but not yet purged) documents
    /// - `max_doc`: Maximum document ID in the segment
    ///
    /// # Example
    /// ```sql
    /// -- List all segments
    /// SELECT * FROM pdb.index_segments('my_index');
    ///
    /// -- Get segment count
    /// SELECT COUNT(*) FROM pdb.index_segments('my_index');
    ///
    /// -- Find segments with deleted documents
    /// SELECT * FROM pdb.index_segments('my_index') WHERE num_deleted > 0;
    ///
    /// -- Automate parallel verification: split segments across N workers
    /// -- Worker 1 (even segments):
    /// SELECT * FROM pdb.verify_index('my_index',
    ///     heapallindexed := true,
    ///     segment_ids := (SELECT array_agg(segment_idx)
    ///                     FROM pdb.index_segments('my_index')
    ///                     WHERE segment_idx % 2 = 0));
    /// -- Worker 2 (odd segments):
    /// SELECT * FROM pdb.verify_index('my_index',
    ///     heapallindexed := true,
    ///     segment_ids := (SELECT array_agg(segment_idx)
    ///                     FROM pdb.index_segments('my_index')
    ///                     WHERE segment_idx % 2 = 1));
    /// ```
    #[allow(clippy::type_complexity)]
    #[pg_extern]
    pub fn index_segments(
        index: IndexOid,
    ) -> Result<
        TableIterator<
            'static,
            (
                name!(partition_name, String),
                name!(segment_idx, i32),
                name!(segment_id, String),
                name!(num_docs, i64),
                name!(num_deleted, i64),
                name!(max_doc, i64),
            ),
        >,
    > {
        let index_rel = index.read_metadata();
        let index_kind = IndexKind::for_index(index_rel.clone())?;

        let mut results = Vec::new();

        for partition in index_kind.partitions() {
            let partition_name = partition.name().to_owned();

            // Try to open the index reader
            let search_reader = match SearchIndexReader::empty(&partition, MvccSatisfies::Snapshot)
            {
                Ok(reader) => reader,
                Err(_) => continue,
            };

            // Collect segment information
            for (idx, segment_reader) in search_reader.segment_readers().iter().enumerate() {
                let segment_id = segment_reader.segment_id().short_uuid_string();
                let num_docs = segment_reader.num_docs() as i64;
                let max_doc = segment_reader.max_doc() as i64;
                let num_deleted = segment_reader.num_deleted_docs() as i64;

                results.push((
                    partition_name.clone(),
                    idx as i32,
                    segment_id,
                    num_docs,
                    num_deleted,
                    max_doc,
                ));
            }
        }

        Ok(TableIterator::new(results))
    }

    /// List all ParadeDB indexes in the current database.
    ///
    /// Similar to pg_amcheck's index discovery, this function finds all ParadeDB indexes
    /// so they can be verified or inspected. Useful for automation and monitoring.
    ///
    /// # Returns
    /// A table with columns:
    /// - `schemaname`: Schema containing the index
    /// - `tablename`: Table the index is on
    /// - `indexname`: Name of the index
    /// - `indexrelid`: OID of the index (can be passed to verify_index)
    /// - `num_segments`: Number of Tantivy segments in the index
    /// - `total_docs`: Total documents across all segments
    ///
    /// # Example
    /// ```sql
    /// -- List all ParadeDB indexes
    /// SELECT * FROM pdb.indexes();
    ///
    /// -- Find large indexes (by document count)
    /// SELECT * FROM pdb.indexes() ORDER BY total_docs DESC;
    ///
    /// -- Find indexes with many segments (may benefit from optimization)
    /// SELECT * FROM pdb.indexes() WHERE num_segments > 10;
    ///
    /// -- Verify all ParadeDB indexes in a specific schema
    /// SELECT v.* FROM pdb.indexes() i
    /// CROSS JOIN LATERAL pdb.verify_index(i.indexrelid) v
    /// WHERE i.schemaname = 'public';
    /// ```
    #[allow(clippy::type_complexity)]
    #[pg_extern]
    pub fn indexes() -> Result<
        TableIterator<
            'static,
            (
                name!(schemaname, String),
                name!(tablename, String),
                name!(indexname, String),
                name!(indexrelid, pg_sys::Oid),
                name!(num_segments, i32),
                name!(total_docs, i64),
            ),
        >,
    > {
        let mut results = Vec::new();

        // Query pg_index joined with pg_class to find all ParadeDB indexes
        // TODO(#4391): Remove `'bm25'`, the V1 access method.
        let query = r#"
        SELECT
            n.nspname::text AS schemaname,
            t.relname::text AS tablename,
            i.relname::text AS indexname,
            i.oid AS indexrelid
        FROM pg_index idx
        JOIN pg_class i ON idx.indexrelid = i.oid
        JOIN pg_class t ON idx.indrelid = t.oid
        JOIN pg_namespace n ON i.relnamespace = n.oid
        JOIN pg_am am ON i.relam = am.oid
        WHERE am.amname IN ('paradedb', 'bm25')
        ORDER BY n.nspname, t.relname, i.relname
    "#;

        Spi::connect(|client| {
            let args: [DatumWithOid; 0] = [];
            let result = client.select(query, None, &args)?;

            for row in result {
                let schemaname: String = row.get_by_name("schemaname")?.unwrap_or_default();
                let tablename: String = row.get_by_name("tablename")?.unwrap_or_default();
                let indexname: String = row.get_by_name("indexname")?.unwrap_or_default();
                let indexrelid: pg_sys::Oid =
                    row.get_by_name("indexrelid")?.unwrap_or(pg_sys::InvalidOid);

                // Open the index to get segment information
                let Some(index_rel) = IndexOid::from(indexrelid).read_metadata_if_permitted()
                else {
                    continue;
                };
                let index_kind = match IndexKind::for_index(index_rel.clone()) {
                    Ok(k) => k,
                    Err(_) => continue,
                };

                let mut num_segments = 0i32;
                let mut total_docs = 0i64;

                for partition in index_kind.partitions() {
                    if let Ok(search_reader) =
                        SearchIndexReader::empty(&partition, MvccSatisfies::Snapshot)
                    {
                        for segment_reader in search_reader.segment_readers().iter() {
                            num_segments += 1;
                            total_docs += segment_reader.num_docs() as i64;
                        }
                    }
                }

                results.push((
                    schemaname,
                    tablename,
                    indexname,
                    indexrelid,
                    num_segments,
                    total_docs,
                ));
            }

            Ok::<_, pgrx::spi::Error>(())
        })?;

        Ok(TableIterator::new(results))
    }

    /// Verify all ParadeDB indexes in the current database.
    ///
    /// Similar to pg_amcheck's `--all` option, this function discovers and verifies
    /// all ParadeDB indexes in the database. Useful for scheduled health checks and
    /// post-upgrade validation.
    ///
    /// # Arguments
    /// * `schema_pattern` - Optional schema pattern to filter indexes (SQL LIKE pattern).
    ///   Example: 'public' or 'app_%'
    /// * `index_pattern` - Optional index name pattern to filter indexes (SQL LIKE pattern).
    ///   Example: 'search_%' or '%_idx'
    /// * `heapallindexed` - If true, verify every visible heap tuple is in the index.
    ///   Default: false
    /// * `sample_rate` - Fraction of documents to check (0.0-1.0). Default: NULL (100%)
    /// * `report_progress` - Emit progress messages. Default: false
    /// * `on_error_stop` - Stop on first error found. Default: false
    ///
    /// # Returns
    /// A table with columns:
    /// - `schemaname`: Schema containing the index
    /// - `indexname`: Name of the index
    /// - `check_name`: Name of the verification check
    /// - `passed`: Whether the check passed
    /// - `details`: Additional details about the check result
    ///
    /// # Example
    /// ```sql
    /// -- Verify all ParadeDB indexes
    /// SELECT * FROM pdb.verify_all_indexes();
    ///
    /// -- Verify only indexes in 'public' schema with full heap check
    /// SELECT * FROM pdb.verify_all_indexes(
    ///     schema_pattern := 'public',
    ///     heapallindexed := true);
    ///
    /// -- Quick spot check with 10% sampling
    /// SELECT * FROM pdb.verify_all_indexes(
    ///     sample_rate := 0.1,
    ///     report_progress := true);
    ///
    /// -- Verify indexes matching a name pattern
    /// SELECT * FROM pdb.verify_all_indexes(index_pattern := 'search_%');
    ///
    /// -- Stop on first corrupted index
    /// SELECT * FROM pdb.verify_all_indexes(
    ///     heapallindexed := true,
    ///     on_error_stop := true);
    ///
    /// -- Get summary of verification results
    /// SELECT indexname,
    ///        bool_and(passed) as all_passed,
    ///        count(*) filter (where not passed) as failed_checks
    /// FROM pdb.verify_all_indexes(heapallindexed := true)
    /// GROUP BY indexname;
    /// ```
    #[allow(clippy::type_complexity)]
    #[pg_extern]
    pub fn verify_all_indexes(
        schema_pattern: default!(Option<String>, "NULL"),
        index_pattern: default!(Option<String>, "NULL"),
        heapallindexed: default!(bool, false),
        sample_rate: default!(Option<f64>, "NULL"),
        report_progress: default!(bool, false),
        on_error_stop: default!(bool, false),
    ) -> Result<
        TableIterator<
            'static,
            (
                name!(schemaname, String),
                name!(indexname, String),
                name!(check_name, String),
                name!(passed, bool),
                name!(details, Option<String>),
            ),
        >,
    > {
        // Validate sample_rate (None means check all)
        let sample_rate = sample_rate.map(|r| r.clamp(0.0, 1.0));
        let mut results = Vec::new();

        // Build query with optional pattern filters
        // TODO(#4391): Remove `'bm25'`, the V1 access method.
        let mut query = String::from(
            r#"
        SELECT
            n.nspname::text AS schemaname,
            i.relname::text AS indexname,
            i.oid AS indexrelid
        FROM pg_index idx
        JOIN pg_class i ON idx.indexrelid = i.oid
        JOIN pg_class t ON idx.indrelid = t.oid
        JOIN pg_namespace n ON i.relnamespace = n.oid
        JOIN pg_am am ON i.relam = am.oid
        WHERE am.amname IN ('paradedb', 'bm25')
    "#,
        );

        if schema_pattern.is_some() {
            query.push_str(" AND n.nspname LIKE $1");
        }
        if index_pattern.is_some() {
            query.push_str(if schema_pattern.is_some() {
                " AND i.relname LIKE $2"
            } else {
                " AND i.relname LIKE $1"
            });
        }
        query.push_str(" ORDER BY n.nspname, i.relname");

        // Collect indexes to verify
        let indexes: Vec<(String, String, pg_sys::Oid)> = Spi::connect(|client| {
            let mut indexes = Vec::new();

            let result = match (&schema_pattern, &index_pattern) {
                (Some(sp), Some(ip)) => {
                    let args = unsafe {
                        [
                            DatumWithOid::new(sp.clone().into_datum(), pg_sys::TEXTOID),
                            DatumWithOid::new(ip.clone().into_datum(), pg_sys::TEXTOID),
                        ]
                    };
                    client.select(&query, None, &args)?
                }
                (Some(sp), None) => {
                    let args =
                        unsafe { [DatumWithOid::new(sp.clone().into_datum(), pg_sys::TEXTOID)] };
                    client.select(&query, None, &args)?
                }
                (None, Some(ip)) => {
                    let args =
                        unsafe { [DatumWithOid::new(ip.clone().into_datum(), pg_sys::TEXTOID)] };
                    client.select(&query, None, &args)?
                }
                (None, None) => {
                    let args: [DatumWithOid; 0] = [];
                    client.select(&query, None, &args)?
                }
            };

            for row in result {
                let schemaname: String = row.get_by_name("schemaname")?.unwrap_or_default();
                let indexname: String = row.get_by_name("indexname")?.unwrap_or_default();
                let indexrelid: pg_sys::Oid =
                    row.get_by_name("indexrelid")?.unwrap_or(pg_sys::InvalidOid);
                if IndexOid::from(indexrelid).is_readable() {
                    indexes.push((schemaname, indexname, indexrelid));
                }
            }

            Ok::<_, pgrx::spi::Error>(indexes)
        })?;

        let total_indexes = indexes.len();
        if report_progress {
            pgrx::notice!(
                "verify_all_indexes: Found {} ParadeDB indexes to verify",
                total_indexes
            );
        }

        // Verify each index
        for (idx_num, (schemaname, indexname, indexrelid)) in indexes.into_iter().enumerate() {
            if report_progress {
                pgrx::notice!(
                    "verify_all_indexes: Verifying {}/{}: {}.{}",
                    idx_num + 1,
                    total_indexes,
                    schemaname,
                    indexname
                );
            }

            // Call verify_index for this index
            let verification = verify_index(
                IndexOid::from(indexrelid),
                heapallindexed,
                sample_rate,
                false, // Don't double-report progress
                false, // Not verbose for bulk checks
                on_error_stop,
                None, // Check all segments
            );

            match verification {
                Ok(iter) => {
                    let mut had_error = false;
                    for (check_name, passed, details) in iter {
                        if !passed {
                            had_error = true;
                        }
                        results.push((
                            schemaname.clone(),
                            indexname.clone(),
                            check_name,
                            passed,
                            details,
                        ));
                    }
                    if on_error_stop && had_error {
                        return Ok(TableIterator::new(results));
                    }
                }
                Err(e) => {
                    results.push((
                        schemaname.clone(),
                        indexname.clone(),
                        "verification_error".to_string(),
                        false,
                        Some(format!("Failed to verify index: {}", e)),
                    ));
                    if on_error_stop {
                        return Ok(TableIterator::new(results));
                    }
                }
            }
        }

        if report_progress {
            let passed_count = results.iter().filter(|(_, _, _, p, _)| *p).count();
            let failed_count = results.len() - passed_count;
            pgrx::notice!(
                "verify_all_indexes: Complete. {} checks passed, {} failed",
                passed_count,
                failed_count
            );
        }

        Ok(TableIterator::new(results))
    }
}
