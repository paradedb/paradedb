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

//! The dictionary-decode half of a deferred lookup.
//!
//! `TantivyDecodeExec` turns a deferred column's term ordinals (State 1) into the
//! `Utf8View` / `BinaryView` / `FixedSizeBinary` values the rest of the plan expects. For a
//! scalar column it never reads a fast-field column: a row that still carries a doc address is
//! a planning error, because the fetch has its own node (`TantivyFetchExec`) or ran inside the
//! scan.
//!
//! A list column is the exception. One row of it holds many terms, so a list has no ordinal
//! state: it reaches this node as doc addresses, and each segment's lists are read and decoded
//! here in one step, the way the scan reads an eager list.
//!
//! A segment that stores the column with the plain codec is the other exception. It has no
//! dictionary, so its rows reach this node as doc addresses and the values are read here.
//!
//! Dictionary lookups are random access whatever the row order, and an ordinal is far
//! narrower than the string it names, so this node is the half of the lookup that can be
//! pushed above joins and shuffles without changing its cost per row. In addition to
//! top-level columns ([`DecodeTarget::Column`]), it can decode targeted fields inside a
//! `List<Struct<...>>` column ([`DecodeTarget::ListStructField`]) so
//! `DeferredAggregateRule` can decode surviving `topk_as_agg` state rows above `Partial`.

use std::sync::Arc;

use crate::api::HashMap;
use crate::index::fast_fields_helper::{
    FFHelper, FFType, FieldCardinality, TermKind, for_each_segment,
};
use crate::scan::deferred_encode::{DeferredColumn, DeferredValue};
use crate::scan::deferred_lookup::{
    DecodeTarget, LookupRebuildContext, PhysicalDeferredField, ffhelper_for, preserved_ordering,
    rebuild_missing_ffhelpers,
};
use crate::scan::execution_plan::UnsafeSendStream;

use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, ListArray, RecordBatch, StructArray, UInt64Array, new_null_array,
};
use arrow_schema::{DataType, Field, FieldRef, Fields, Schema, SchemaRef};
use arrow_select::interleave::interleave;
use datafusion::common::{DataFusionError, Result, exec_err, internal_err, plan_err};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::filter_pushdown::{
    ChildFilterDescription, ChildPushdownResult, FilterDescription, FilterPushdownPhase,
    FilterPushdownPropagation,
};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, ExecutionPlanMetricsSet, MetricsSet, RecordOutput,
};
use datafusion::physical_plan::{DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties};
use tantivy::termdict::TermOrdinal;
use tantivy::{DocAddress, DocId, SegmentOrdinal};

pub struct TantivyDecodeExec {
    input: Arc<dyn ExecutionPlan>,
    deferred_fields: Vec<PhysicalDeferredField>,
    /// Keyed by index relid; see `TantivyFetchExec::ffhelpers` for the self-join aliasing.
    ffhelpers: HashMap<u32, Arc<FFHelper>>,
    properties: Arc<PlanProperties>,
    metrics: ExecutionPlanMetricsSet,
}

impl std::fmt::Debug for TantivyDecodeExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TantivyDecodeExec")
            .field("decode", &self.deferred_fields.len())
            .finish()
    }
}

impl TantivyDecodeExec {
    pub fn new(
        input: Arc<dyn ExecutionPlan>,
        deferred_fields: Vec<PhysicalDeferredField>,
        ffhelpers: HashMap<u32, Arc<FFHelper>>,
    ) -> Result<Self> {
        let output_schema = build_output_schema(input.schema(), &deferred_fields)?;
        let properties = Arc::new(PlanProperties::new(
            preserved_ordering(&input, output_schema),
            input.properties().output_partitioning().clone(),
            EmissionType::Incremental,
            Boundedness::Bounded,
        ));
        Ok(Self {
            input,
            deferred_fields,
            ffhelpers,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
        })
    }

    pub fn deferred_fields(&self) -> &[PhysicalDeferredField] {
        &self.deferred_fields
    }

    pub fn ffhelper(&self, indexrelid: u32) -> Option<&Arc<FFHelper>> {
        self.ffhelpers.get(&indexrelid)
    }

    /// Whether `field` can reach this node as doc addresses of a plain segment. It is `true` for
    /// an index this node cannot read, since a plain segment cannot be ruled out.
    pub fn may_read_plain_segment(&self, field: &PhysicalDeferredField) -> bool {
        field.terms == TermKind::Uuid
            && self
                .ffhelper(field.canonical.indexrelid)
                .filter(|ffhelper| ffhelper.lays_out(field.canonical.ff_index))
                .is_none_or(|ffhelper| ffhelper.has_plain_segment(field.canonical.ff_index))
    }

    pub fn ffhelpers(&self) -> &HashMap<u32, Arc<FFHelper>> {
        &self.ffhelpers
    }

    /// Rebuilds this node over `input` with `deferred_fields`.
    pub fn with_input_and_fields(
        &self,
        input: Arc<dyn ExecutionPlan>,
        deferred_fields: Vec<PhysicalDeferredField>,
    ) -> Result<Self> {
        TantivyDecodeExec::new(input, deferred_fields, self.ffhelpers.clone())
    }

    /// Serialize for leader dispatch. The `ffhelpers` are live and don't travel; the worker
    /// pulls them from the scans in its decoded subtree, keyed by index relid.
    pub fn encode_for_dispatch(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(&self.deferred_fields).map_err(|e| {
            DataFusionError::Internal(format!("TantivyDecodeExec dispatch: serialize: {e}"))
        })
    }

    pub fn decode_for_dispatch(
        buf: &[u8],
        input: Arc<dyn ExecutionPlan>,
        mut ffhelpers: HashMap<u32, Arc<FFHelper>>,
        parallel_state: Option<*mut crate::postgres::ParallelScanState>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let deferred_fields: Vec<PhysicalDeferredField> =
            serde_json::from_slice(buf).map_err(|e| {
                DataFusionError::Internal(format!("TantivyDecodeExec dispatch: deserialize: {e}"))
            })?;
        rebuild_missing_ffhelpers(
            &deferred_fields,
            &mut ffhelpers,
            LookupRebuildContext { parallel_state },
        )?;
        Ok(Arc::new(TantivyDecodeExec::new(
            input,
            deferred_fields,
            ffhelpers,
        )?))
    }
}

fn list_struct_fields(dt: &DataType) -> Option<(&FieldRef, &Fields)> {
    let DataType::List(item) = dt else {
        return None;
    };
    let DataType::Struct(fields) = item.data_type() else {
        return None;
    };
    Some((item, fields))
}

fn decode_field(field: &Field, d: &PhysicalDeferredField) -> Result<Field> {
    if field.data_type() != &DataType::UInt64 {
        return plan_err!(
            "TantivyDecodeExec: column {} ('{}') is {:?}, expected deferred UInt64",
            d.col_idx,
            d.display_name,
            field.data_type()
        );
    }
    Ok(Field::new(field.name(), d.output_data_type(), true))
}

/// The input schema with each deferred column (or nested `List<Struct>` slot) replaced by its
/// decoded type.
fn build_output_schema(
    input_schema: SchemaRef,
    deferred: &[PhysicalDeferredField],
) -> Result<SchemaRef> {
    let mut fields: Vec<Field> = input_schema
        .fields()
        .iter()
        .map(|f| f.as_ref().clone())
        .collect();
    for d in deferred {
        let Some(field) = fields.get_mut(d.col_idx) else {
            return plan_err!(
                "TantivyDecodeExec: column {} ('{}') is past the input schema",
                d.col_idx,
                d.display_name
            );
        };
        match d.target {
            DecodeTarget::Column => *field = decode_field(field, d)?,
            DecodeTarget::ListStructField(struct_idx) => {
                let Some((item_field, struct_fields)) = list_struct_fields(field.data_type())
                else {
                    return plan_err!(
                        "TantivyDecodeExec: column {} ('{}') is {:?}, expected List<Struct<...>>",
                        d.col_idx,
                        d.display_name,
                        field.data_type()
                    );
                };
                let mut new_struct_fields: Vec<FieldRef> = struct_fields.iter().cloned().collect();
                let Some(target_sf) = new_struct_fields.get_mut(struct_idx) else {
                    return plan_err!(
                        "TantivyDecodeExec: struct field {struct_idx} ('{}') is past column {}'s struct ({} fields)",
                        d.display_name,
                        d.col_idx,
                        struct_fields.len()
                    );
                };
                *target_sf = Arc::new(decode_field(target_sf, d)?);
                let new_item = Arc::new(
                    item_field
                        .as_ref()
                        .clone()
                        .with_data_type(DataType::Struct(Fields::from(new_struct_fields))),
                );
                *field = field.clone().with_data_type(DataType::List(new_item));
            }
        }
    }
    Ok(Arc::new(Schema::new(fields)))
}

impl DisplayAs for TantivyDecodeExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let items: Vec<String> = self
            .deferred_fields
            .iter()
            .map(|d| match d.target {
                DecodeTarget::Column => d.display_name.clone(),
                DecodeTarget::ListStructField(idx) => format!("{}[c{idx}]", d.display_name),
            })
            .collect();
        write!(f, "TantivyDecodeExec: decode=[{}]", items.join(", "))
    }
}

impl ExecutionPlan for TantivyDecodeExec {
    fn name(&self) -> &str {
        "TantivyDecodeExec"
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(
            &Arc<dyn PhysicalExpr>,
        ) -> Result<datafusion::common::tree_node::TreeNodeRecursion>,
    ) -> Result<datafusion::common::tree_node::TreeNodeRecursion> {
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(TantivyDecodeExec::new(
            children.remove(0),
            self.deferred_fields.clone(),
            self.ffhelpers.clone(),
        )?))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let mut input_stream = self.input.execute(partition, context)?;
        let baseline_metrics = BaselineMetrics::new(&self.metrics, partition);
        let deferred_fields = self.deferred_fields.clone();
        let ffhelpers = self.ffhelpers.clone();
        let schema = self.properties.eq_properties.schema().clone();

        let stream_gen = async_stream::try_stream! {
            use futures::StreamExt;
            while let Some(batch_res) = input_stream.next().await {
                let timer = baseline_metrics.elapsed_compute().timer();
                let result = batch_res.and_then(|batch| {
                    crate::postgres::customscan::mpp::try_run_on_main_thread(|_| {
                        decode_batch(batch, &deferred_fields, &ffhelpers, &schema)
                    })
                });
                timer.done();

                yield result.record_output(&baseline_metrics)?;
            }
            baseline_metrics.done();
        };

        let stream = unsafe {
            UnsafeSendStream::new(stream_gen, self.properties.eq_properties.schema().clone())
        };
        Ok(Box::pin(stream))
    }

    fn gather_filters_for_pushdown(
        &self,
        phase: FilterPushdownPhase,
        parent_filters: Vec<Arc<dyn PhysicalExpr>>,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterDescription> {
        if !matches!(phase, FilterPushdownPhase::Post) {
            return Ok(FilterDescription::all_unsupported(
                &parent_filters,
                &self.children(),
            ));
        }
        let child_desc = ChildFilterDescription::from_child(&parent_filters, &self.input)?;
        Ok(FilterDescription::new().with_child(child_desc))
    }

    fn handle_child_pushdown_result(
        &self,
        _phase: FilterPushdownPhase,
        child_pushdown_result: ChildPushdownResult,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        Ok(FilterPushdownPropagation::if_all(child_pushdown_result))
    }
}

fn decode_array(
    ffhelpers: &HashMap<u32, Arc<FFHelper>>,
    field: &PhysicalDeferredField,
    column: &ArrayRef,
) -> Result<ArrayRef> {
    let ffhelper = ffhelper_for(ffhelpers, field)?;
    match field.cardinality {
        FieldCardinality::Scalar => decode_term_ordinals(ffhelper, field, column),
        FieldCardinality::List => decode_lists(ffhelper, field, column),
    }
}

fn decode_batch(
    batch: RecordBatch,
    deferred_fields: &[PhysicalDeferredField],
    ffhelpers: &HashMap<u32, Arc<FFHelper>>,
    schema: &SchemaRef,
) -> Result<RecordBatch> {
    let mut columns = batch.columns().to_vec();
    let mut list_struct_targets: HashMap<usize, Vec<(usize, &PhysicalDeferredField)>> =
        HashMap::default();
    for field in deferred_fields {
        match field.target {
            DecodeTarget::Column => {
                columns[field.col_idx] = decode_array(ffhelpers, field, &columns[field.col_idx])?;
            }
            DecodeTarget::ListStructField(struct_idx) => {
                list_struct_targets
                    .entry(field.col_idx)
                    .or_default()
                    .push((struct_idx, field));
            }
        }
    }
    for (col_idx, targets) in list_struct_targets {
        let Some(list_arr) = columns[col_idx].as_list_opt::<i32>() else {
            return exec_err!(
                "TantivyDecodeExec: column {col_idx} is {:?}, expected ListArray",
                columns[col_idx].data_type()
            );
        };
        let Some(struct_arr) = list_arr.values().as_struct_opt() else {
            return exec_err!(
                "TantivyDecodeExec: column {col_idx} list values are {:?}, expected StructArray",
                list_arr.values().data_type()
            );
        };
        let Some((out_item, out_struct_fields)) =
            list_struct_fields(schema.field(col_idx).data_type())
        else {
            return internal_err!(
                "TantivyDecodeExec: output column {col_idx} is not List<Struct<...>>"
            );
        };
        let mut struct_cols = struct_arr.columns().to_vec();
        for (struct_idx, field) in targets {
            struct_cols[struct_idx] = decode_array(ffhelpers, field, &struct_cols[struct_idx])?;
        }
        let new_struct = StructArray::try_new(
            out_struct_fields.clone(),
            struct_cols,
            struct_arr.nulls().cloned(),
        )?;
        let new_list = ListArray::try_new(
            Arc::clone(out_item),
            list_arr.offsets().clone(),
            Arc::new(new_struct),
            list_arr.nulls().cloned(),
        )?;
        columns[col_idx] = Arc::new(new_list);
    }
    Ok(RecordBatch::try_new(schema.clone(), columns)?)
}

/// Decodes a State 1 deferred column into the array its term kind reads as. A row of a plain
/// segment has no State 1, so its value is read by doc address.
///
/// Rows are grouped by segment for one bulk dictionary lookup per segment, and
/// [`interleave_rows`] puts them back in their original order.
pub(crate) fn decode_term_ordinals(
    ffhelper: &FFHelper,
    field: &PhysicalDeferredField,
    column: &ArrayRef,
) -> Result<ArrayRef> {
    let deferred = DeferredColumn::try_new(column.as_ref())?;
    let num_rows = column.len();
    let num_segments = ffhelper.num_segments();
    let mut by_segment: Vec<Vec<(usize, TermOrdinal)>> = vec![Vec::new(); num_segments];
    let mut plain_rows: Vec<(usize, DocAddress)> = Vec::new();
    let mut null_rows: Vec<usize> = Vec::new();
    let is_plain_segment = |segment_ord: SegmentOrdinal| {
        (segment_ord as usize) < num_segments
            && ffhelper
                .column(segment_ord, field.canonical.ff_index)
                .is_plain()
    };
    for (row, value) in deferred.values().enumerate() {
        match value {
            DeferredValue::TermOrdinal {
                segment_ord,
                term_ord,
            } => {
                let entry = by_segment.get_mut(segment_ord as usize).ok_or_else(|| {
                    DataFusionError::Execution(format!(
                        "TantivyDecodeExec: column '{}' row {row} names segment {segment_ord}, but its index has {num_segments} segments",
                        field.display_name
                    ))
                })?;
                entry.push((row, term_ord));
            }
            DeferredValue::Null => null_rows.push(row),
            DeferredValue::DocAddress(doc_address) if is_plain_segment(doc_address.segment_ord) => {
                plain_rows.push((row, doc_address));
            }
            DeferredValue::DocAddress(_) => {
                return Err(DataFusionError::Internal(format!(
                    "TantivyDecodeExec: column '{}' row {row} still carries a doc address; a TantivyFetchExec must resolve it first",
                    field.display_name
                )));
            }
        }
    }

    let mut segments: Vec<(ArrayRef, Vec<usize>)> = Vec::new();
    for_each_segment(num_segments, plain_rows.into_iter(), |segment_ord, rows| {
        let FFType::PlainUuid(column) = ffhelper.column(segment_ord, field.canonical.ff_index)
        else {
            unreachable!("only a plain segment's rows are collected");
        };
        let ids: Vec<DocId> = rows.iter().map(|(_, doc_id)| *doc_id).collect();
        segments.push((
            column.first_values(&ids)?,
            rows.into_iter().map(|(row, _)| row).collect(),
        ));
        Ok(())
    })?;
    for (segment_ord, rows) in by_segment.into_iter().enumerate() {
        if rows.is_empty() {
            continue;
        }
        let ords_array = UInt64Array::from_iter_values(rows.iter().map(|(_, ord)| *ord));
        let column = ffhelper.column(segment_ord as SegmentOrdinal, field.canonical.ff_index);
        let array = field.terms.decode(column, &ords_array).map_err(|e| {
            DataFusionError::Execution(format!(
                "TantivyDecodeExec: column '{}' at fast-field index {}: {e}",
                field.display_name, field.canonical.ff_index
            ))
        })?;
        segments.push((array, rows.into_iter().map(|(row, _)| row).collect()));
    }
    interleave_rows(&field.output_data_type(), num_rows, null_rows, segments)
}

/// Decodes a deferred list column from its doc addresses (State 0). A list has no ordinal
/// state, so each segment's lists are read and decoded here in one step, the way the scan
/// reads an eager list.
fn decode_lists(
    ffhelper: &FFHelper,
    field: &PhysicalDeferredField,
    column: &ArrayRef,
) -> Result<ArrayRef> {
    let deferred = DeferredColumn::try_new(column.as_ref())?;
    let num_segments = ffhelper.num_segments();
    let mut doc_addresses: Vec<(usize, DocAddress)> = Vec::new();
    let mut null_rows: Vec<usize> = Vec::new();
    for (row, value) in deferred.values().enumerate() {
        match value {
            DeferredValue::DocAddress(doc_address) => {
                let segment_ord = doc_address.segment_ord;
                if segment_ord as usize >= num_segments {
                    return Err(DataFusionError::Execution(format!(
                        "TantivyDecodeExec: column '{}' row {row} names segment {segment_ord}, but its index has {num_segments} segments",
                        field.display_name
                    )));
                }
                doc_addresses.push((row, doc_address));
            }
            DeferredValue::Null => null_rows.push(row),
            DeferredValue::TermOrdinal { .. } => {
                return Err(DataFusionError::Internal(format!(
                    "TantivyDecodeExec: list column '{}' row {row} carries a term ordinal; a list is decoded from its doc address",
                    field.display_name
                )));
            }
        }
    }

    let output_type = field.output_data_type();
    let mut segments: Vec<(ArrayRef, Vec<usize>)> = Vec::new();
    for_each_segment(
        num_segments,
        doc_addresses.into_iter(),
        |segment_ord, rows| {
            let ids: Vec<DocId> = rows.iter().map(|(_, doc_id)| *doc_id).collect();
            let array = ffhelper
                .list_values(segment_ord, field.canonical.ff_index, &ids)?
                // No column in this segment: every row is a NULL list.
                .unwrap_or_else(|| new_null_array(&output_type, ids.len()));
            segments.push((array, rows.into_iter().map(|(row, _)| row).collect()));
            Ok(())
        },
    )?;
    interleave_rows(&output_type, column.len(), null_rows, segments)
}

/// Puts a decoded column back in input row order. Each of `segments` pairs an array with the
/// input rows its values belong to, in order, and the rows in `null_rows` read as NULL. Arrow's
/// `interleave` does it without copying the view buffers.
fn interleave_rows(
    data_type: &DataType,
    num_rows: usize,
    null_rows: Vec<usize>,
    segments: Vec<(ArrayRef, Vec<usize>)>,
) -> Result<ArrayRef> {
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(segments.len() + 1);
    let mut indices: Vec<(usize, usize)> = vec![(0, 0); num_rows];
    if !null_rows.is_empty() {
        arrays.push(new_null_array(data_type, 1));
        for row in null_rows {
            indices[row] = (0, 0);
        }
    }
    for (array, rows) in segments {
        for (idx_within_segment, row) in rows.into_iter().enumerate() {
            indices[row] = (arrays.len(), idx_within_segment);
        }
        arrays.push(array);
    }
    if arrays.is_empty() {
        return Ok(new_null_array(data_type, num_rows));
    }
    let arrays_refs: Vec<&dyn Array> = arrays.iter().map(|a| a.as_ref()).collect();
    interleave(&arrays_refs, &indices).map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}
