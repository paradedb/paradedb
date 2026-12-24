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

//! The tantivy side of the component: what a segment write and a merge put in the file.
//!
//! One `CompositeFile` per segment, keyed by `(Field, idx)`. `idx = 0` holds the empirical
//! `min`/`max` of a fast field, `idx = 1` the box a partitioned build assigned to the segment's
//! partition, and `idx = 2` stays reserved for sketches. The footer maps each entry to a byte
//! range, so a reader touches only the entries it asks for.
//!
//! The two entries have different lifecycles. Empirical stats come from the segment's own
//! `.fast` file, so every immutable segment gets them, at write and at merge. Boxes come from
//! the build that routed the rows; a merge keeps them only when every source has one, widened
//! to the union box, which still holds every row.

use std::any::Any;
use std::io::Write;
use std::sync::Arc;

use serde::Serialize;
use tantivy::columnar::{
    Cardinality, ColumnType, ColumnarReader, DynamicColumn, DynamicColumnHandle, PlainBytesColumn,
};
use tantivy::directory::CompositeWrite;
use tantivy::directory::error::OpenReadError;
use tantivy::index::{Segment, SegmentComponent, SegmentReader};
use tantivy::indexer::DocIdMapping;
use tantivy::schema::{Field, FieldType, Schema};
use tantivy::{
    Index, PluginMergeContext, PluginWriter, PluginWriterContext, SegmentPlugin, TantivyError,
};

use super::{
    EMPIRICAL_IDX, EmpiricalStats, EmpiricalWire, LOGICAL_IDX, LogicalBounds, LogicalBoundsByField,
    LogicalWire, STATS_EXT, SegmentStats, VECTOR_PARTITION_IDX, VectorPartition,
};
use crate::api::HashMap;
use crate::postgres::datetime::PostgresDateTime;
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::schema::FastFieldNormalizerExt;

/// The plugin that writes and merges the `.stats` component.
struct StatsPlugin;

/// Attaches the plugin to an index. Every `Index` pg_search writes or merges through must call
/// this: tantivy restores only its built-in plugins, and the index metadata lists `stats` as
/// required. A read-only `Index` has no use for it.
pub fn register(index: &mut Index) {
    index.register_plugin(Arc::new(StatsPlugin));
}

impl SegmentPlugin for StatsPlugin {
    fn extensions(&self) -> &[&str] {
        &[STATS_EXT]
    }

    fn create_writer(&self, _ctx: &PluginWriterContext) -> tantivy::Result<Box<dyn PluginWriter>> {
        Ok(Box::new(StatsWriter {
            logical: None,
            vector_partition: None,
        }))
    }

    fn merge(&self, ctx: PluginMergeContext) -> tantivy::Result<()> {
        let (logical, vector_partition) = merged_partition_metadata(ctx.readers, ctx.schema)?;
        write_stats(
            ctx.target_segment,
            ctx.schema,
            logical.as_ref(),
            vector_partition.as_ref(),
        )
    }
}

/// Per-segment writer. It records nothing per document: the statistics come off the finished
/// `.fast` file, which the built-in plugins serialize before this one runs.
pub struct StatsWriter {
    logical: Option<Arc<LogicalBoundsByField>>,
    vector_partition: Option<Arc<VectorPartition<f32>>>,
}

impl StatsWriter {
    pub fn set_logical_bounds(&mut self, bounds: Arc<LogicalBoundsByField>) {
        self.logical = Some(bounds);
    }

    pub fn set_vector_partition(&mut self, partition: Arc<VectorPartition<f32>>) {
        self.vector_partition = Some(partition);
    }
}

impl PluginWriter for StatsWriter {
    fn serialize(
        self: Box<Self>,
        segment: &Segment,
        _doc_id_map: Option<&DocIdMapping>,
    ) -> tantivy::Result<()> {
        write_stats(
            segment,
            &segment.schema(),
            self.logical.as_deref(),
            self.vector_partition.as_deref(),
        )
    }

    fn mem_usage(&self) -> usize {
        0
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

pub(super) fn stats_component() -> SegmentComponent {
    SegmentComponent::Custom(STATS_EXT.to_string())
}

fn encode<T: Serialize>(value: &T) -> tantivy::Result<Vec<u8>> {
    postcard::to_allocvec(value).map_err(|e| TantivyError::InternalError(e.to_string()))
}

fn write_stats(
    segment: &Segment,
    schema: &Schema,
    logical: Option<&LogicalBoundsByField>,
    vector_partition: Option<&VectorPartition<f32>>,
) -> tantivy::Result<()> {
    let empirical = empirical_stats(segment, schema)?;
    let mut write = CompositeWrite::wrap(segment.open_write(stats_component())?);
    for (field, stats) in empirical {
        let bytes = encode(&EmpiricalWire::from(stats))?;
        write
            .for_field_with_idx(field, EMPIRICAL_IDX)
            .write_all(&bytes)?;
    }
    for (name, bounds) in logical.into_iter().flatten() {
        let Ok(field) = schema.get_field(name) else {
            continue;
        };
        if !logical_bounds_hold(schema, field) {
            continue;
        }
        let bytes = encode(&LogicalWire::from(bounds))?;
        write
            .for_field_with_idx(field, LOGICAL_IDX)
            .write_all(&bytes)?;
    }
    if let Some(partition) = vector_partition {
        let field = schema.get_field(&partition.field)?;
        let bytes = encode(&partition.centroid)?;
        write
            .for_field_with_idx(field, VECTOR_PARTITION_IDX)
            .write_all(&bytes)?;
    }
    write.close()?;
    Ok(())
}

/// The build routes on raw values, but a partition's range query runs on the fast column. A
/// text normalizer other than `raw` reorders that column, so a box in raw order could prune a
/// segment the query still needs.
pub fn logical_bounds_hold(schema: &Schema, field: Field) -> bool {
    match schema.get_field_entry(field).field_type() {
        FieldType::Str(options) => options.has_raw_fast_field(),
        _ => true,
    }
}

/// `min`/`max` of every fast field column of `segment`, read off its `.fast` file.
fn empirical_stats(
    segment: &Segment,
    schema: &Schema,
) -> tantivy::Result<Vec<(Field, EmpiricalStats)>> {
    let fast = match segment.open_read(SegmentComponent::FastFields) {
        Ok(fast) => fast,
        Err(OpenReadError::FileDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let columnar = ColumnarReader::open(fast)?;
    let mut by_field: HashMap<Field, Vec<DynamicColumnHandle>> = HashMap::default();
    for (name, handle) in columnar.iter_columns()? {
        // JSON subpaths carry no schema field of their own.
        let Ok(field) = schema.get_field(&name) else {
            continue;
        };
        by_field.entry(field).or_default().push(handle);
    }
    let mut stats = Vec::with_capacity(by_field.len());
    for (field, handles) in by_field {
        // A field spread over several typed columns has no single order to bound.
        let [handle] = handles.as_slice() else {
            continue;
        };
        if let Some(column_stats) = column_stats(handle)? {
            stats.push((field, column_stats));
        }
    }
    stats.sort_by_key(|(field, _)| field.field_id());
    Ok(stats)
}

pub(super) fn column_stats_without_dictionary(
    handle: &DynamicColumnHandle,
) -> tantivy::Result<Option<EmpiricalStats>> {
    if matches!(handle.column_type(), ColumnType::Bytes | ColumnType::Str) {
        return Ok(None);
    }
    column_stats(handle)
}

fn column_stats(handle: &DynamicColumnHandle) -> tantivy::Result<Option<EmpiricalStats>> {
    let (min, max, cardinality) = match handle.open()? {
        DynamicColumn::I64(c) => (
            PdbOwnedValue::I64(c.min_value()),
            PdbOwnedValue::I64(c.max_value()),
            c.get_cardinality(),
        ),
        DynamicColumn::U64(c) => (
            PdbOwnedValue::U64(c.min_value()),
            PdbOwnedValue::U64(c.max_value()),
            c.get_cardinality(),
        ),
        DynamicColumn::F64(c) => (
            PdbOwnedValue::F64(c.min_value()),
            PdbOwnedValue::F64(c.max_value()),
            c.get_cardinality(),
        ),
        DynamicColumn::Bool(c) => (
            PdbOwnedValue::Bool(c.min_value()),
            PdbOwnedValue::Bool(c.max_value()),
            c.get_cardinality(),
        ),
        DynamicColumn::DateTime(c) => {
            // A value Postgres can't represent has no place in a segment, but a statistic is
            // not worth failing the write over.
            let (Ok(min), Ok(max)) = (
                PostgresDateTime::try_from(c.min_value()),
                PostgresDateTime::try_from(c.max_value()),
            ) else {
                return Ok(None);
            };
            (
                PdbOwnedValue::Date(min),
                PdbOwnedValue::Date(max),
                c.get_cardinality(),
            )
        }
        DynamicColumn::IpAddr(c) => (
            PdbOwnedValue::IpAddr(c.min_value()),
            PdbOwnedValue::IpAddr(c.max_value()),
            c.get_cardinality(),
        ),
        DynamicColumn::Bytes(c) => {
            let num_terms = c.num_terms();
            if num_terms == 0 {
                return Ok(None);
            }
            let (mut min, mut max) = (Vec::new(), Vec::new());
            c.ord_to_bytes(0, &mut min)?;
            c.ord_to_bytes(num_terms as u64 - 1, &mut max)?;
            (
                PdbOwnedValue::Bytes(min),
                PdbOwnedValue::Bytes(max),
                c.ords().get_cardinality(),
            )
        }
        DynamicColumn::Str(c) => {
            let num_terms = c.num_terms();
            if num_terms == 0 {
                return Ok(None);
            }
            let (mut min, mut max) = (String::new(), String::new());
            c.ord_to_str(0, &mut min)?;
            c.ord_to_str(num_terms as u64 - 1, &mut max)?;
            (
                PdbOwnedValue::Str(min),
                PdbOwnedValue::Str(max),
                c.ords().get_cardinality(),
            )
        }
        DynamicColumn::PlainBytes(c) => {
            let Some((min, max)) = plain_bounds(&c)? else {
                return Ok(None);
            };
            (
                PdbOwnedValue::Bytes(min),
                PdbOwnedValue::Bytes(max),
                c.get_cardinality(),
            )
        }
        // No field is written as a plain `Str` column.
        DynamicColumn::PlainStr(_) => return Ok(None),
    };
    Ok(Some(EmpiricalStats {
        min,
        max,
        nullable: cardinality != Cardinality::Full,
    }))
}

/// How many values of a plain column one read of [`plain_bounds`] decodes.
const PLAIN_BOUNDS_BATCH: u32 = 4096;

/// The smallest and the largest value of a plain column. The column has no sorted dictionary
/// to read them from, so this takes one pass over the values.
fn plain_bounds(column: &PlainBytesColumn) -> tantivy::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let num_values = column.num_values();
    let mut reader = column.reader();
    let mut bounds: Option<(Vec<u8>, Vec<u8>)> = None;
    let (mut data, mut end_offsets) = (Vec::new(), Vec::new());
    let mut start = 0;
    while start < num_values {
        let end = num_values.min(start.saturating_add(PLAIN_BOUNDS_BATCH));
        data.clear();
        end_offsets.clear();
        end_offsets.push(0);
        reader.append_value_range(start..end, &mut data, &mut end_offsets)?;
        for value in end_offsets
            .windows(2)
            .map(|ends| &data[ends[0] as usize..ends[1] as usize])
        {
            match &mut bounds {
                None => bounds = Some((value.to_vec(), value.to_vec())),
                Some((min, _)) if value < min.as_slice() => {
                    min.clear();
                    min.extend_from_slice(value);
                }
                Some((_, max)) if value > max.as_slice() => {
                    max.clear();
                    max.extend_from_slice(value);
                }
                Some(_) => {}
            }
        }
        start = end;
    }
    Ok(bounds)
}

/// Unions proven bounds and retains a partition centroid only when every source shares it.
fn merged_partition_metadata(
    readers: &[SegmentReader],
    schema: &Schema,
) -> tantivy::Result<(Option<LogicalBoundsByField>, Option<VectorPartition<f32>>)> {
    let mut sources = Vec::with_capacity(readers.len());
    for reader in readers {
        match SegmentStats::of_reader(reader)? {
            Some(stats) => sources.push(stats),
            // A segment written before the component existed. The merge cannot claim a box it
            // cannot prove for it.
            None => return Ok((None, None)),
        }
    }
    if sources.is_empty() {
        return Ok((None, None));
    }
    let mut merged = LogicalBoundsByField::new();
    let mut vector_partition = None;
    'fields: for (field, entry) in schema.fields() {
        if matches!(entry.field_type(), FieldType::Vector(_)) {
            let Some(centroid) = sources[0].vector_partition(field)? else {
                continue;
            };
            for source in &sources[1..] {
                if source.vector_partition(field)?.as_ref() != Some(&centroid) {
                    continue 'fields;
                }
            }
            vector_partition = Some(VectorPartition {
                field: entry.name().to_string(),
                centroid,
            });
            continue;
        }
        let mut union: Option<LogicalBounds> = None;
        for source in &sources {
            let Some(bounds) = source.logical(field)? else {
                continue 'fields;
            };
            union = Some(match union {
                None => bounds,
                Some(current) => current.union(&bounds),
            });
        }
        if let Some(union) = union {
            merged.insert(entry.name().to_string(), union);
        }
    }
    Ok((Some(merged), vector_partition))
}
