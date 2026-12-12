// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

//! Exact vector similarity scoring operator (`VectorScoreExec`).
//!
//! Sits above joins, visibility checks, and residual filters so full-precision `ExactRows` /
//! `Rows` I/O is performed only for surviving `DocAddress`es (deduplicated per segment to avoid
//! redundant reads under 1:N join fan-out).
//!
//! Operates in two modes:
//! - Two-pass Top-K (`upper_score_col_idx = Some(idx)`): drops rows whose conservative quantized
//!   upper bound `__vector_score_upper({table})` is already at or below the active Top-K cutoff
//!   `T` before reading exact vectors, replaces `__vector_score_upper({table})` in place with
//!   nullable `pdb.vector_score({table})`, and remaps lower-bound Top-K/static filters from
//!   `pdb.vector_score({table})` onto `__vector_score_upper({table})` down to
//!   [`VectorClusterScanExec`].
//! - Non-Top-K exact scoring (`upper_score_col_idx = None`): appends nullable
//!   `pdb.vector_score({table})` computed directly from `doc_address` (used for `DESC` distance
//!   sorts, secondary vector sort keys, combined BM25 + vector queries, `DISTINCT`, window
//!   functions, and unbounded vector projections).
//!
//! [`VectorClusterScanExec`]: crate::scan::vector_cluster_scan_exec::VectorClusterScanExec

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::{
    Array, ArrayRef, BooleanArray, Float32Array, RecordBatch, RecordBatchOptions, UInt64Array,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use arrow_select::filter::filter_record_batch;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DataFusionError, Result, ScalarValue, Statistics};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{BinaryExpr, Column, DynamicFilterPhysicalExpr, lit};
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr};
use datafusion::physical_plan::execution_plan::EmissionType;
use datafusion::physical_plan::filter_pushdown::{
    ChildFilterDescription, ChildPushdownResult, FilterDescription, FilterPushdownPhase,
    FilterPushdownPropagation, PushedDown,
};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, Count, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet, RecordOutput,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
};
use datafusion_proto::physical_plan::{
    PhysicalExtensionCodec, PhysicalPlanDecodeContext, PhysicalProtoConverterExtension,
};
use futures::StreamExt;
use pgrx::pg_sys;
use tantivy::vector::{ProbeSummary, VectorReadScratch};
use tantivy::{DocId, Score, SegmentOrdinal};

use crate::api::FieldName;
use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::customscan::mpp::{
    MainThread, check_for_interrupts_or_cancel, interrupted, run_on_main_thread,
    try_run_on_main_thread,
};
use crate::postgres::customscan::parallel::segment_view;
use crate::postgres::{ParallelScanState, PgSearchRelation};
use crate::query::SearchQueryInput;
use crate::scan::deferred_encode::unpack_doc_address;
use crate::scan::execution_plan::UnsafeSendStream;
use crate::scan::pre_filter::{ScoreNullability, extract_score_threshold};
use crate::scan::vector_metrics::{VectorScanMetrics, collects_vector_metrics};

/// Whether [`VectorScoreExec`] keeps or drops the input `doc_address` column after scoring
/// in two-pass Top-K mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DocAddressRetention {
    /// Keep `doc_address` in the output schema (e.g. a downstream consumer still reads it).
    Keep,
    /// Drop `doc_address` from the output schema so the output matches the original consumer
    /// schema before two-pass rewriting appended `doc_address`.
    DropAfterScoring,
}

/// Where [`VectorScoreExec`] places `pdb.vector_score({table})` in non-Top-K exact scoring mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ExactScorePlacement {
    /// Replace `doc_address_col_idx` in place with `pdb.vector_score({table})`, preserving all
    /// sibling column indices for upstream operators.
    ReplaceDocAddress,
    /// Append `pdb.vector_score({table})` as the last column while keeping `doc_address`.
    Append,
}

/// Execution mode of [`VectorScoreExec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum VectorScoreMode {
    /// Two-pass Top-K: prune rows via `__vector_score_upper` at `upper_score_col_idx`, replace
    /// it in place with exact `pdb.vector_score({table})`, and push conservative lower bounds
    /// down onto `__vector_score_upper`.
    TwoPass {
        upper_score_col_idx: usize,
        doc_address_retention: DocAddressRetention,
    },
    /// Non-Top-K exact scoring from `doc_address` without an upper-bound column.
    Exact { placement: ExactScorePlacement },
}

impl VectorScoreMode {
    pub fn upper_score_col_idx(self) -> Option<usize> {
        match self {
            Self::TwoPass {
                upper_score_col_idx,
                ..
            } => Some(upper_score_col_idx),
            Self::Exact { .. } => None,
        }
    }
}

/// Unary `ExecutionPlan` that computes exact `pdb.vector_score({table})` from `doc_address`.
pub struct VectorScoreExec {
    input: Arc<dyn ExecutionPlan>,
    indexrelid: u32,
    source_idx: Option<usize>,
    table_alias: String,
    vector_field: FieldName,
    query_vector: Arc<[f32]>,
    doc_address_col_idx: usize,
    mode: VectorScoreMode,
    score_col_name: String,
    score_col_idx: usize,
    /// Cloned from the leaf scan on the leader; rebuilt on workers from `indexrelid` + DSM
    /// `SegmentView` in `decode_for_dispatch`.
    reader: Option<MainThread<SearchIndexReader>>,
    /// Dynamic (and optional static lower-bound) filters referencing `self.score_col_idx`
    /// delivered from parent operators (`SortExec`, `SegmentedTopKExec`, `FilterExec`).
    dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    /// Dedicated single-column `DynamicFilterPhysicalExpr` on `__vector_score_upper` pushed down
    /// as a self-filter in two-pass mode so scalar Top-K cutoffs extracted from multi-column
    /// cross-join-side tie-breaker sorts still reach `VectorClusterScanExec` through `HashJoinExec`.
    upper_threshold_filter: Option<Arc<dyn PhysicalExpr>>,
    properties: Arc<PlanProperties>,
    metrics: ExecutionPlanMetricsSet,
}

impl std::fmt::Debug for VectorScoreExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorScoreExec")
            .field("table_alias", &self.table_alias)
            .field("vector_field", &self.vector_field)
            .field("mode", &self.mode)
            .field("score_col_idx", &self.score_col_idx)
            .finish()
    }
}

impl VectorScoreExec {
    #[allow(clippy::too_many_arguments)]
    pub fn try_new(
        input: Arc<dyn ExecutionPlan>,
        indexrelid: u32,
        source_idx: Option<usize>,
        table_alias: String,
        vector_field: FieldName,
        query_vector: Arc<[f32]>,
        doc_address_col_idx: usize,
        mode: VectorScoreMode,
        score_col_name: String,
        reader: Option<SearchIndexReader>,
    ) -> Result<Self> {
        let input_schema = input.schema();
        if doc_address_col_idx >= input_schema.fields().len() {
            return Err(DataFusionError::Internal(format!(
                "VectorScoreExec: doc_address_col_idx {doc_address_col_idx} out of range for schema width {}",
                input_schema.fields().len()
            )));
        }
        if let VectorScoreMode::TwoPass {
            upper_score_col_idx,
            doc_address_retention,
        } = mode
        {
            if upper_score_col_idx >= input_schema.fields().len() {
                return Err(DataFusionError::Internal(format!(
                    "VectorScoreExec: upper_score_col_idx {upper_score_col_idx} out of range for schema width {}",
                    input_schema.fields().len()
                )));
            }
            if doc_address_retention == DocAddressRetention::DropAfterScoring
                && upper_score_col_idx == doc_address_col_idx
            {
                return Err(DataFusionError::Internal(
                    "VectorScoreExec: upper_score_col_idx cannot equal doc_address_col_idx".into(),
                ));
            }
        }

        let (output_schema, score_col_idx) =
            build_output_schema(&input_schema, doc_address_col_idx, mode, &score_col_name);
        let properties = build_properties(&input, doc_address_col_idx, mode, output_schema);

        let upper_threshold_filter = mode.upper_score_col_idx().map(|u_idx| {
            let col_name = input_schema.field(u_idx).name().clone();
            Arc::new(DynamicFilterPhysicalExpr::new(
                vec![Arc::new(Column::new(&col_name, u_idx)) as Arc<dyn PhysicalExpr>],
                lit(true),
            )) as Arc<dyn PhysicalExpr>
        });

        Ok(Self {
            input,
            indexrelid,
            source_idx,
            table_alias,
            vector_field,
            query_vector,
            doc_address_col_idx,
            mode,
            score_col_name,
            score_col_idx,
            reader: reader.map(MainThread::new),
            dynamic_filters: Vec::new(),
            upper_threshold_filter,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
        })
    }

    pub fn input(&self) -> &Arc<dyn ExecutionPlan> {
        &self.input
    }

    pub fn indexrelid(&self) -> u32 {
        self.indexrelid
    }

    pub fn table_alias(&self) -> &str {
        &self.table_alias
    }

    pub fn vector_field(&self) -> &FieldName {
        &self.vector_field
    }

    pub fn score_col_idx(&self) -> usize {
        self.score_col_idx
    }

    pub fn upper_score_col_idx(&self) -> Option<usize> {
        self.mode.upper_score_col_idx()
    }

    fn output_to_input_non_score_map(&self) -> HashMap<usize, usize> {
        let input_len = self.input.schema().fields().len();
        let mut map = HashMap::with_capacity(input_len);
        let mut out_idx = 0usize;
        match self.mode {
            VectorScoreMode::TwoPass {
                upper_score_col_idx,
                doc_address_retention,
            } => {
                for in_idx in 0..input_len {
                    if doc_address_retention == DocAddressRetention::DropAfterScoring
                        && in_idx == self.doc_address_col_idx
                    {
                        continue;
                    }
                    if in_idx != upper_score_col_idx {
                        map.insert(out_idx, in_idx);
                    }
                    out_idx += 1;
                }
            }
            VectorScoreMode::Exact {
                placement: ExactScorePlacement::ReplaceDocAddress,
            } => {
                for in_idx in 0..input_len {
                    if in_idx != self.doc_address_col_idx {
                        map.insert(in_idx, in_idx);
                    }
                }
            }
            VectorScoreMode::Exact {
                placement: ExactScorePlacement::Append,
            } => {
                for in_idx in 0..input_len {
                    map.insert(in_idx, in_idx);
                }
            }
        }
        map
    }

    pub fn encode_for_dispatch(
        &self,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Vec<u8>> {
        let dynamic_filters = self
            .dynamic_filters
            .iter()
            .map(|f| {
                let node = proto_converter.physical_expr_to_proto(f, codec)?;
                Ok(prost::Message::encode_to_vec(&node))
            })
            .collect::<Result<Vec<_>>>()?;
        let upper_threshold_filter = self
            .upper_threshold_filter
            .as_ref()
            .map(|f| {
                let node = proto_converter.physical_expr_to_proto(f, codec)?;
                Ok::<_, DataFusionError>(prost::Message::encode_to_vec(&node))
            })
            .transpose()?;

        let descriptor = VectorScoreDispatchDescriptor {
            indexrelid: self.indexrelid,
            source_idx: self.source_idx,
            table_alias: self.table_alias.clone(),
            vector_field: self.vector_field.clone(),
            query_vector: self.query_vector.to_vec(),
            doc_address_col_idx: self.doc_address_col_idx,
            mode: self.mode,
            score_col_name: self.score_col_name.clone(),
            dynamic_filters,
            upper_threshold_filter,
        };
        serde_json::to_vec(&descriptor)
            .map_err(|e| DataFusionError::Internal(format!("VectorScore dispatch: serialize: {e}")))
    }

    pub fn decode_for_dispatch(
        buf: &[u8],
        inputs: &[Arc<dyn ExecutionPlan>],
        parallel_state: Option<*mut ParallelScanState>,
        ctx: &TaskContext,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if inputs.len() != 1 {
            return Err(DataFusionError::Internal(format!(
                "VectorScoreExec expects 1 child, got {}",
                inputs.len()
            )));
        }
        let descriptor: VectorScoreDispatchDescriptor =
            serde_json::from_slice(buf).map_err(|e| {
                DataFusionError::Internal(format!("VectorScore dispatch: deserialize: {e}"))
            })?;
        let input = Arc::clone(&inputs[0]);
        let input_schema = input.schema();

        let mvcc = match (descriptor.source_idx, parallel_state) {
            (None, Some(ps)) => MvccSatisfies::ParallelWorker(unsafe { segment_view(ps) }),
            (Some(idx), Some(ps)) => {
                let source_count = unsafe { (*ps).source_count() };
                if idx >= source_count {
                    return Err(DataFusionError::Internal(format!(
                        "VectorScore dispatch: source_idx {idx} >= DSM source_count {source_count}"
                    )));
                }
                MvccSatisfies::ParallelWorker(unsafe { (*ps).segment_view_for_source(idx) })
            }
            (_, None) => MvccSatisfies::Snapshot,
        };

        let index_rel = PgSearchRelation::open(pg_sys::Oid::from(descriptor.indexrelid));
        let reader = SearchIndexReader::open_with_context(
            &index_rel,
            Arc::new(SearchQueryInput::All),
            false,
            mvcc,
            None,
            None,
            false,
            None,
        )
        .map_err(|e| {
            DataFusionError::Internal(format!("VectorScore dispatch: open reader: {e}"))
        })?;

        let mut plan = Self::try_new(
            input,
            descriptor.indexrelid,
            descriptor.source_idx,
            descriptor.table_alias,
            descriptor.vector_field,
            Arc::from(descriptor.query_vector),
            descriptor.doc_address_col_idx,
            descriptor.mode,
            descriptor.score_col_name,
            Some(reader),
        )?;

        let decode_ctx = PhysicalPlanDecodeContext::new(ctx, codec);
        let output_schema = plan.schema();
        plan.dynamic_filters = descriptor
            .dynamic_filters
            .iter()
            .map(|bytes| {
                let node =
                    <datafusion_proto::protobuf::PhysicalExprNode as prost::Message>::decode(
                        bytes.as_slice(),
                    )
                    .map_err(|e| {
                        DataFusionError::Internal(format!(
                            "VectorScore dispatch: dynamic filter decode: {e}"
                        ))
                    })?;
                proto_converter.proto_to_physical_expr(&node, output_schema.as_ref(), &decode_ctx)
            })
            .collect::<Result<Vec<_>>>()?;

        if let Some(bytes) = descriptor.upper_threshold_filter {
            let node = <datafusion_proto::protobuf::PhysicalExprNode as prost::Message>::decode(
                bytes.as_slice(),
            )
            .map_err(|e| {
                DataFusionError::Internal(format!(
                    "VectorScore dispatch: upper threshold filter decode: {e}"
                ))
            })?;
            plan.upper_threshold_filter = Some(proto_converter.proto_to_physical_expr(
                &node,
                input_schema.as_ref(),
                &decode_ctx,
            )?);
        }

        Ok(Arc::new(plan))
    }

    fn execute_inner(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let input_stream = self.input.execute(partition, context.clone())?;
        let output_schema = self.schema();
        let baseline_metrics = BaselineMetrics::new(&self.metrics, partition);
        let upper_pruned =
            MetricBuilder::new(&self.metrics).counter("vector_score_upper_pruned", partition);
        let deduped_rows =
            MetricBuilder::new(&self.metrics).counter("vector_score_deduped_rows", partition);
        let exact_pruned =
            MetricBuilder::new(&self.metrics).counter("vector_score_exact_pruned", partition);
        let vector_metrics = collects_vector_metrics(context.session_config())
            .then(|| VectorScanMetrics::new(&self.metrics, partition));

        let reader = self.reader.clone().ok_or_else(|| {
            DataFusionError::Internal(format!(
                "VectorScoreExec({}) executed without a SearchIndexReader",
                self.table_alias
            ))
        })?;

        let upper_col_expr = self.mode.upper_score_col_idx().map(|u_idx| {
            let name = self.input.schema().field(u_idx).name().clone();
            Arc::new(Column::new(&name, u_idx)) as Arc<dyn PhysicalExpr>
        });

        let stream = build_vector_score_stream(VectorScoreStreamParams {
            input_stream,
            reader,
            vector_field: self.vector_field.clone(),
            query_vector: Arc::clone(&self.query_vector),
            doc_address_col_idx: self.doc_address_col_idx,
            mode: self.mode,
            score_col_idx: self.score_col_idx,
            output_schema: output_schema.clone(),
            dynamic_filters: self.dynamic_filters.clone(),
            upper_threshold_filter: self.upper_threshold_filter.clone(),
            upper_col_expr,
            baseline_metrics,
            upper_pruned,
            deduped_rows,
            exact_pruned,
            vector_metrics,
        });

        let send_stream = unsafe { UnsafeSendStream::new(stream, output_schema) };
        Ok(Box::pin(send_stream))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct VectorScoreDispatchDescriptor {
    indexrelid: u32,
    source_idx: Option<usize>,
    table_alias: String,
    vector_field: FieldName,
    query_vector: Vec<f32>,
    doc_address_col_idx: usize,
    mode: VectorScoreMode,
    score_col_name: String,
    dynamic_filters: Vec<Vec<u8>>,
    upper_threshold_filter: Option<Vec<u8>>,
}

fn build_output_schema(
    input_schema: &Schema,
    doc_address_col_idx: usize,
    mode: VectorScoreMode,
    score_col_name: &str,
) -> (SchemaRef, usize) {
    let score_field = Field::new(score_col_name, DataType::Float32, true);
    match mode {
        VectorScoreMode::TwoPass {
            upper_score_col_idx,
            doc_address_retention,
        } => {
            let mut fields = Vec::with_capacity(input_schema.fields().len());
            let mut score_col_idx = 0usize;
            for (in_idx, field) in input_schema.fields().iter().enumerate() {
                if doc_address_retention == DocAddressRetention::DropAfterScoring
                    && in_idx == doc_address_col_idx
                {
                    continue;
                }
                if in_idx == upper_score_col_idx {
                    score_col_idx = fields.len();
                    fields.push(score_field.clone());
                } else {
                    fields.push(field.as_ref().clone());
                }
            }
            (Arc::new(Schema::new(fields)), score_col_idx)
        }
        VectorScoreMode::Exact {
            placement: ExactScorePlacement::ReplaceDocAddress,
        } => {
            let mut fields: Vec<Field> = input_schema
                .fields()
                .iter()
                .map(|f| f.as_ref().clone())
                .collect();
            fields[doc_address_col_idx] = score_field;
            (Arc::new(Schema::new(fields)), doc_address_col_idx)
        }
        VectorScoreMode::Exact {
            placement: ExactScorePlacement::Append,
        } => {
            let mut fields: Vec<Field> = input_schema
                .fields()
                .iter()
                .map(|f| f.as_ref().clone())
                .collect();
            let score_col_idx = fields.len();
            fields.push(score_field);
            (Arc::new(Schema::new(fields)), score_col_idx)
        }
    }
}

fn input_to_output_non_score_map(
    input_len: usize,
    doc_address_col_idx: usize,
    mode: VectorScoreMode,
) -> HashMap<usize, usize> {
    let mut map = HashMap::with_capacity(input_len);
    let mut out_idx = 0usize;
    match mode {
        VectorScoreMode::TwoPass {
            upper_score_col_idx,
            doc_address_retention,
        } => {
            for in_idx in 0..input_len {
                if doc_address_retention == DocAddressRetention::DropAfterScoring
                    && in_idx == doc_address_col_idx
                {
                    continue;
                }
                if in_idx != upper_score_col_idx {
                    map.insert(in_idx, out_idx);
                }
                out_idx += 1;
            }
        }
        VectorScoreMode::Exact {
            placement: ExactScorePlacement::ReplaceDocAddress,
        } => {
            for in_idx in 0..input_len {
                if in_idx != doc_address_col_idx {
                    map.insert(in_idx, in_idx);
                }
            }
        }
        VectorScoreMode::Exact {
            placement: ExactScorePlacement::Append,
        } => {
            for in_idx in 0..input_len {
                map.insert(in_idx, in_idx);
            }
        }
    }
    map
}

fn remap_expr_to_output(
    expr: &Arc<dyn PhysicalExpr>,
    in_to_out: &HashMap<usize, usize>,
) -> Option<Arc<dyn PhysicalExpr>> {
    let mut valid = true;
    let mapped = Arc::clone(expr)
        .transform_down(|node| {
            if let Some(col) = node.downcast_ref::<Column>() {
                match in_to_out.get(&col.index()) {
                    Some(&out_idx) => {
                        return Ok(Transformed::yes(Arc::new(Column::new(col.name(), out_idx))));
                    }
                    None => {
                        valid = false;
                        return Ok(Transformed::no(node));
                    }
                }
            }
            Ok(Transformed::no(node))
        })
        .ok()?;
    valid.then_some(mapped.data)
}

fn build_properties(
    input: &Arc<dyn ExecutionPlan>,
    doc_address_col_idx: usize,
    mode: VectorScoreMode,
    output_schema: SchemaRef,
) -> Arc<PlanProperties> {
    let input_props = input.properties();
    let in_to_out =
        input_to_output_non_score_map(input.schema().fields().len(), doc_address_col_idx, mode);
    let partitioning = match input_props.output_partitioning() {
        Partitioning::Hash(exprs, n) => {
            let remapped: Option<Vec<Arc<dyn PhysicalExpr>>> = exprs
                .iter()
                .map(|e| remap_expr_to_output(e, &in_to_out))
                .collect();
            match remapped {
                Some(exprs) => Partitioning::Hash(exprs, *n),
                None => Partitioning::UnknownPartitioning(*n),
            }
        }
        other => other.clone(),
    };
    // Preserve input partitioning (rows stay on the same partition), but drop any ordering
    // referencing the replaced upper-bound column or dropped doc_address column.
    let eq_properties = EquivalenceProperties::new(output_schema);
    Arc::new(PlanProperties::new(
        eq_properties,
        partitioning,
        EmissionType::Incremental,
        input_props.boundedness,
    ))
}

/// Returns `true` if `expr` references column `col_idx`.
fn references_column(expr: &Arc<dyn PhysicalExpr>, col_idx: usize) -> bool {
    let mut found = false;
    let _ = expr.apply(|node| {
        if let Some(col) = node.downcast_ref::<Column>()
            && col.index() == col_idx
        {
            found = true;
            return Ok(datafusion::common::tree_node::TreeNodeRecursion::Stop);
        }
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    });
    found
}

/// Returns `true` if `expr` is a sound lower-bound predicate on `score_col_idx` (so substituting
/// `score <= upper` preserves all satisfying rows). Only allows `score > c`, `score >= c` (or
/// flipped `c < score`, `c <= score`), and `AND`/`OR` combinations of lower bounds and
/// non-score sub-expressions. Never allows `<`, `<=`, `=`, `!=`, `IS NULL`, or `NOT`.
fn is_conservative_lower_bound_on_score(
    expr: &Arc<dyn PhysicalExpr>,
    score_col_idx: usize,
) -> bool {
    if !references_column(expr, score_col_idx) {
        return true;
    }
    let Some(bin) = expr.downcast_ref::<BinaryExpr>() else {
        return false;
    };
    match bin.op() {
        Operator::And | Operator::Or => {
            is_conservative_lower_bound_on_score(bin.left(), score_col_idx)
                && is_conservative_lower_bound_on_score(bin.right(), score_col_idx)
        }
        Operator::Gt | Operator::GtEq => {
            bin.left()
                .downcast_ref::<Column>()
                .is_some_and(|c| c.index() == score_col_idx)
                && !references_column(bin.right(), score_col_idx)
        }
        Operator::Lt | Operator::LtEq => {
            bin.right()
                .downcast_ref::<Column>()
                .is_some_and(|c| c.index() == score_col_idx)
                && !references_column(bin.left(), score_col_idx)
        }
        _ => false,
    }
}

/// Rewrites references to `from_idx` into a synthetic column index `to_idx` so
/// `ChildFilterDescription::from_child_with_column_mapping` can route eligible lower-bound
/// predicates on `pdb.vector_score` onto `__vector_score_upper` while leaving upper-bound
/// predicates blocked.
fn rewrite_column_index(
    expr: Arc<dyn PhysicalExpr>,
    from_idx: usize,
    to_idx: usize,
) -> Result<Arc<dyn PhysicalExpr>> {
    expr.transform_down(|node| {
        if let Some(col) = node.downcast_ref::<Column>()
            && col.index() == from_idx
        {
            return Ok(Transformed::yes(Arc::new(Column::new(col.name(), to_idx))));
        }
        Ok(Transformed::no(node))
    })
    .map(|t| t.data)
}

impl DisplayAs for VectorScoreExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let mode = match self.mode {
            VectorScoreMode::TwoPass { .. } => "two_pass",
            VectorScoreMode::Exact { .. } => "exact",
        };
        write!(
            f,
            "VectorScoreExec: table={}, field={}, mode={}",
            self.table_alias, self.vector_field, mode
        )?;
        if !self.dynamic_filters.is_empty() {
            write!(f, ", dynamic_filters={}", self.dynamic_filters.len())?;
        }
        Ok(())
    }
}

impl ExecutionPlan for VectorScoreExec {
    fn name(&self) -> &str {
        "VectorScoreExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(
            &Arc<dyn PhysicalExpr>,
        ) -> Result<datafusion::common::tree_node::TreeNodeRecursion>,
    ) -> Result<datafusion::common::tree_node::TreeNodeRecursion> {
        let mut exprs = self.dynamic_filters.clone();
        if let Some(ref utf) = self.upper_threshold_filter {
            exprs.push(Arc::clone(utf));
        }
        datafusion::physical_plan::apply_expression_roots(&exprs, f)
    }

    fn dynamic_expressions_produced(&self) -> Vec<Arc<dyn PhysicalExpr>> {
        self.upper_threshold_filter.iter().cloned().collect()
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if children.len() != 1 {
            return Err(DataFusionError::Internal(format!(
                "VectorScoreExec expects 1 child, got {}",
                children.len()
            )));
        }
        let input = children.pop().unwrap();
        let input_schema = input.schema();
        let (output_schema, score_col_idx) = build_output_schema(
            &input_schema,
            self.doc_address_col_idx,
            self.mode,
            &self.score_col_name,
        );
        let properties =
            build_properties(&input, self.doc_address_col_idx, self.mode, output_schema);
        Ok(Arc::new(Self {
            input,
            indexrelid: self.indexrelid,
            source_idx: self.source_idx,
            table_alias: self.table_alias.clone(),
            vector_field: self.vector_field.clone(),
            query_vector: Arc::clone(&self.query_vector),
            doc_address_col_idx: self.doc_address_col_idx,
            mode: self.mode,
            score_col_name: self.score_col_name.clone(),
            score_col_idx,
            reader: self.reader.clone(),
            dynamic_filters: self.dynamic_filters.clone(),
            upper_threshold_filter: self.upper_threshold_filter.clone(),
            properties,
            metrics: self.metrics.clone(),
        }))
    }

    fn reset_state(self: Arc<Self>) -> Result<Arc<dyn ExecutionPlan>> {
        let input = Arc::clone(&self.input).reset_state()?;
        let input_schema = input.schema();
        let (output_schema, score_col_idx) = build_output_schema(
            &input_schema,
            self.doc_address_col_idx,
            self.mode,
            &self.score_col_name,
        );
        let properties =
            build_properties(&input, self.doc_address_col_idx, self.mode, output_schema);
        Ok(Arc::new(Self {
            input,
            indexrelid: self.indexrelid,
            source_idx: self.source_idx,
            table_alias: self.table_alias.clone(),
            vector_field: self.vector_field.clone(),
            query_vector: Arc::clone(&self.query_vector),
            doc_address_col_idx: self.doc_address_col_idx,
            mode: self.mode,
            score_col_name: self.score_col_name.clone(),
            score_col_idx,
            reader: self.reader.clone(),
            dynamic_filters: self.dynamic_filters.clone(),
            upper_threshold_filter: self.upper_threshold_filter.clone(),
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
        }))
    }

    #[allow(deprecated)]
    fn partition_statistics(&self, partition: Option<usize>) -> Result<Arc<Statistics>> {
        let mut stats = (*self.input.partition_statistics(partition)?).clone();
        stats.column_statistics = self
            .schema()
            .fields()
            .iter()
            .map(|_| datafusion::common::ColumnStatistics::default())
            .collect();
        Ok(Arc::new(stats))
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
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

        // Map all non-score output columns back to their input positions. `self.score_col_idx`
        // is deliberately absent so unsafe score predicates (e.g. `score < c`, `score = c`, or
        // any filter in non-Top-K mode) remain unsupported. Eligible lower-bound predicates on
        // `score_col_idx` in two-pass mode are rewritten to `upper_sentinel_idx`, which maps to
        // `upper_score_col_idx` in the child schema.
        let mut column_mapping = self.output_to_input_non_score_map();
        let upper_sentinel_idx = self.schema().fields().len();
        if let Some(u_idx) = self.mode.upper_score_col_idx() {
            column_mapping.insert(upper_sentinel_idx, u_idx);
        }

        let prepared_filters: Vec<Arc<dyn PhysicalExpr>> = parent_filters
            .into_iter()
            .map(|filter| {
                let touches_score = references_column(&filter, self.score_col_idx);
                // Dynamic score filters are intercepted by `VectorScoreExec` in
                // `handle_child_pushdown_result` and forwarded as a clean scalar lower bound
                // through `self.upper_threshold_filter`, so never push the raw parent
                // `DynamicFilterPhysicalExpr` (which may carry tie-breakers or `ASC` bounds)
                // down onto `__vector_score_upper`. Static lower bounds on `pdb.vector_score`
                // are remapped onto `__vector_score_upper` while staying `PushedDown::No`.
                if touches_score
                    && self.mode.upper_score_col_idx().is_some()
                    && !filter.is::<DynamicFilterPhysicalExpr>()
                    && is_conservative_lower_bound_on_score(&filter, self.score_col_idx)
                {
                    rewrite_column_index(filter, self.score_col_idx, upper_sentinel_idx)
                } else {
                    Ok(filter)
                }
            })
            .collect::<Result<Vec<_>>>()?;

        let mut child_desc = ChildFilterDescription::from_child_with_column_mapping(
            &prepared_filters,
            column_mapping,
            &self.input,
        )?;
        if let Some(ref utf) = self.upper_threshold_filter {
            child_desc = child_desc.with_self_filter(Arc::clone(utf));
        }
        Ok(FilterDescription::new().with_child(child_desc))
    }

    fn handle_child_pushdown_result(
        &self,
        phase: FilterPushdownPhase,
        child_pushdown_result: ChildPushdownResult,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        if !matches!(phase, FilterPushdownPhase::Post) {
            return Ok(FilterPushdownPropagation::if_all(child_pushdown_result));
        }

        let mut dynamic_filters = self.dynamic_filters.clone();
        let mut parent_results = Vec::with_capacity(child_pushdown_result.parent_filters.len());
        let mut changed = false;

        for filter_result in &child_pushdown_result.parent_filters {
            let filter = &filter_result.filter;
            let touches_score = references_column(filter, self.score_col_idx);

            if filter.is::<DynamicFilterPhysicalExpr>() && touches_score {
                let id = filter.expression_id();
                match dynamic_filters.iter_mut().find(|f| f.expression_id() == id) {
                    Some(slot) if !Arc::ptr_eq(filter, slot) => {
                        *slot = Arc::clone(filter);
                        changed = true;
                    }
                    Some(_) => {}
                    None => {
                        dynamic_filters.push(Arc::clone(filter));
                        changed = true;
                    }
                }
                parent_results.push(PushedDown::Yes);
            } else if touches_score {
                // Static filter on `pdb.vector_score`: record conservative lower bounds for
                // pre-I/O pruning if applicable, but ALWAYS report `PushedDown::No` so the parent
                // `FilterExec` still enforces the exact predicate on exact `pdb.vector_score`.
                if is_conservative_lower_bound_on_score(filter, self.score_col_idx)
                    && !dynamic_filters
                        .iter()
                        .any(|existing| Arc::ptr_eq(existing, filter))
                {
                    dynamic_filters.push(Arc::clone(filter));
                    changed = true;
                }
                parent_results.push(PushedDown::No);
            } else {
                parent_results.push(filter_result.any());
            }
        }

        if changed {
            let updated = Arc::new(Self {
                input: Arc::clone(&self.input),
                indexrelid: self.indexrelid,
                source_idx: self.source_idx,
                table_alias: self.table_alias.clone(),
                vector_field: self.vector_field.clone(),
                query_vector: Arc::clone(&self.query_vector),
                doc_address_col_idx: self.doc_address_col_idx,
                mode: self.mode,
                score_col_name: self.score_col_name.clone(),
                score_col_idx: self.score_col_idx,
                reader: self.reader.clone(),
                dynamic_filters,
                upper_threshold_filter: self.upper_threshold_filter.clone(),
                properties: Arc::clone(&self.properties),
                metrics: self.metrics.clone(),
            });
            Ok(
                FilterPushdownPropagation::with_parent_pushdown_result(parent_results)
                    .with_updated_node(updated as Arc<dyn ExecutionPlan>),
            )
        } else {
            Ok(FilterPushdownPropagation::with_parent_pushdown_result(
                parent_results,
            ))
        }
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        crate::postgres::customscan::mpp::catch_worker_panic(|| {
            self.execute_inner(partition, context)
        })
    }
}

struct VectorScoreStreamParams {
    input_stream: SendableRecordBatchStream,
    reader: MainThread<SearchIndexReader>,
    vector_field: FieldName,
    query_vector: Arc<[f32]>,
    doc_address_col_idx: usize,
    mode: VectorScoreMode,
    score_col_idx: usize,
    output_schema: SchemaRef,
    dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    upper_threshold_filter: Option<Arc<dyn PhysicalExpr>>,
    upper_col_expr: Option<Arc<dyn PhysicalExpr>>,
    baseline_metrics: BaselineMetrics,
    upper_pruned: Count,
    deduped_rows: Count,
    exact_pruned: Count,
    vector_metrics: Option<VectorScanMetrics>,
}

struct ExactScorerState {
    reader: SearchIndexReader,
    field: tantivy::schema::Field,
    prepared_query: tantivy::vector::PreparedVectorQuery<f32>,
    scratch: VectorReadScratch,
    unique_doc_ids: Vec<DocId>,
    scores_buf: Vec<Option<Score>>,
    summary: ProbeSummary,
    vector_metrics: Option<VectorScanMetrics>,
    published: bool,
}

impl ExactScorerState {
    fn init(
        reader: SearchIndexReader,
        vector_field: &FieldName,
        query_vector: &[f32],
        vector_metrics: Option<VectorScanMetrics>,
    ) -> Result<Self> {
        reader
            .validate_vector_segments()
            .map_err(|e| DataFusionError::External(e.into()))?;
        let field = reader
            .vector_field(vector_field)
            .map_err(|e| DataFusionError::External(e.into()))?;
        let prepared_query = reader
            .prepare_vector_query(vector_field, query_vector.to_vec())
            .map_err(|e| DataFusionError::External(e.into()))?;
        Ok(Self {
            reader,
            field,
            prepared_query,
            scratch: VectorReadScratch::default(),
            unique_doc_ids: Vec::new(),
            scores_buf: Vec::new(),
            summary: ProbeSummary::default(),
            vector_metrics,
            published: false,
        })
    }

    fn score_batch(
        &mut self,
        doc_addresses: &UInt64Array,
        deduped_rows: &Count,
    ) -> Result<Vec<Option<f32>>> {
        let num_rows = doc_addresses.len();
        let mut exact_scores: Vec<Option<f32>> = vec![None; num_rows];
        if num_rows == 0 {
            return Ok(exact_scores);
        }

        // Group valid rows by segment ordinal.
        let mut by_seg: HashMap<SegmentOrdinal, Vec<(usize, DocId)>> = HashMap::new();
        for row in 0..num_rows {
            if doc_addresses.is_valid(row) {
                let addr = unpack_doc_address(doc_addresses.value(row));
                by_seg
                    .entry(addr.segment_ord)
                    .or_default()
                    .push((row, addr.doc_id));
            }
        }
        if by_seg.is_empty() {
            return Ok(exact_scores);
        }

        let mut seg_ords: Vec<SegmentOrdinal> = by_seg.keys().copied().collect();
        seg_ords.sort_unstable();

        let mut dup_count = 0usize;
        for seg_ord in seg_ords {
            let mut entries = by_seg.remove(&seg_ord).unwrap();
            entries.sort_unstable_by_key(|&(_, doc_id)| doc_id);

            self.unique_doc_ids.clear();
            for &(_, doc_id) in &entries {
                if self.unique_doc_ids.last() != Some(&doc_id) {
                    self.unique_doc_ids.push(doc_id);
                } else {
                    dup_count += 1;
                }
            }

            let batch_stats = self
                .reader
                .score_vector_docs(
                    seg_ord,
                    self.field,
                    &self.prepared_query,
                    &self.unique_doc_ids,
                    &mut self.scratch,
                    &mut self.scores_buf,
                )
                .map_err(|e| DataFusionError::External(e.into()))?;

            if self.vector_metrics.is_some() {
                self.summary.add_exact_score_stats(&batch_stats);
            }

            // Scatter unique scores back to all matching row indices (handling 1:N fan-out).
            let mut u_idx = 0usize;
            for (row_idx, doc_id) in entries {
                while self.unique_doc_ids[u_idx] < doc_id {
                    u_idx += 1;
                }
                debug_assert_eq!(self.unique_doc_ids[u_idx], doc_id);
                exact_scores[row_idx] = self.scores_buf[u_idx];
            }
        }

        if dup_count > 0 {
            deduped_rows.add(dup_count);
        }
        Ok(exact_scores)
    }

    fn publish_metrics(&mut self) {
        if self.published {
            return;
        }
        self.published = true;
        if let Some(ref vm) = self.vector_metrics {
            vm.publish(&self.summary);
        }
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because `publish_metrics()` only updates
// in-memory DataFusion metric counters without calling Postgres FFI, and must flush metrics even
// when a stream is dropped early (e.g. by `LIMIT`).
impl Drop for ExactScorerState {
    fn drop(&mut self) {
        self.publish_metrics();
    }
}

fn publish_upper_threshold(
    upper_threshold_filter: &Option<Arc<dyn PhysicalExpr>>,
    upper_col_expr: &Option<Arc<dyn PhysicalExpr>>,
    last_published: &mut Option<f32>,
    threshold: Option<f32>,
) -> Result<()> {
    let (Some(utf), Some(col), Some(t)) = (upper_threshold_filter, upper_col_expr, threshold)
    else {
        return Ok(());
    };
    if last_published.is_some_and(|prev| t <= prev) {
        return Ok(());
    }
    if let Some(df) = utf.downcast_ref::<DynamicFilterPhysicalExpr>() {
        let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::clone(col),
            Operator::Gt,
            lit(ScalarValue::Float32(Some(t))),
        ));
        df.update(pred)?;
        *last_published = Some(t);
    }
    Ok(())
}

fn build_vector_score_stream(
    params: VectorScoreStreamParams,
) -> impl futures::Stream<Item = Result<RecordBatch>> {
    let VectorScoreStreamParams {
        mut input_stream,
        reader,
        vector_field,
        query_vector,
        doc_address_col_idx,
        mode,
        score_col_idx,
        output_schema,
        dynamic_filters,
        upper_threshold_filter,
        upper_col_expr,
        baseline_metrics,
        upper_pruned,
        deduped_rows,
        exact_pruned,
        vector_metrics,
    } = params;
    let upper_score_col_idx = mode.upper_score_col_idx();

    let mut scorer: MainThread<Option<ExactScorerState>> = MainThread::new(None);
    let mut reader_opt = Some(reader);
    let mut vector_metrics_opt = vector_metrics;
    let mut last_published_threshold: Option<f32> = None;

    async_stream::try_stream! {
        loop {
            // Propagate any threshold update produced by an upstream Top-K consumer (e.g.
            // `SortExec` / `SegmentedTopKExec`) immediately before pulling the next batch from
            // `input_stream`, so `VectorClusterScanExec` sees `T` with zero batch lag.
            let pre_poll_threshold = extract_score_threshold(
                &dynamic_filters,
                Some(score_col_idx),
                ScoreNullability::Nullable,
            )?;
            publish_upper_threshold(
                &upper_threshold_filter,
                &upper_col_expr,
                &mut last_published_threshold,
                pre_poll_threshold,
            )?;

            let Some(batch_res) = input_stream.next().await else {
                break;
            };
            if check_for_interrupts_or_cancel() {
                Err(interrupted())?;
            }
            let mut batch = batch_res?;
            if batch.num_rows() == 0 {
                continue;
            }

            let timer = baseline_metrics.elapsed_compute().timer();

            // 1. Re-poll the current Top-K / static lower-bound threshold (nullable semantics)
            //    in case another worker / distributed dynamic filter raised `T` while awaiting.
            let threshold = extract_score_threshold(
                &dynamic_filters,
                Some(score_col_idx),
                ScoreNullability::Nullable,
            )?;
            publish_upper_threshold(
                &upper_threshold_filter,
                &upper_col_expr,
                &mut last_published_threshold,
                threshold,
            )?;

            // 2. Pre-I/O pruning on `__vector_score_upper`: drop rows that cannot beat `T`.
            if let (Some(u_idx), Some(t)) = (upper_score_col_idx, threshold) {
                let upper_arr = batch
                    .column(u_idx)
                    .as_any()
                    .downcast_ref::<Float32Array>()
                    .ok_or_else(|| {
                        DataFusionError::Internal(format!(
                            "VectorScoreExec: expected Float32Array at upper_score_col_idx {u_idx}"
                        ))
                    })?;
                let mut keep_count = 0usize;
                let mut mask_vals = Vec::with_capacity(batch.num_rows());
                for row in 0..batch.num_rows() {
                    let keep = upper_arr.is_valid(row) && upper_arr.value(row) > t;
                    if keep {
                        keep_count += 1;
                    }
                    mask_vals.push(keep);
                }
                let dropped = batch.num_rows() - keep_count;
                if dropped > 0 {
                    upper_pruned.add(dropped);
                    if keep_count == 0 {
                        drop(timer);
                        continue;
                    }
                    let mask = BooleanArray::from(mask_vals);
                    batch = filter_record_batch(&batch, &mask)?;
                }
            }

            // 3. Lazy-init exact scorer on first surviving batch, then score deduplicated docs.
            if let Some(mut reader_mt) = reader_opt.take() {
                let vm = vector_metrics_opt.take();
                let initialized = try_run_on_main_thread(|token| {
                    let r = reader_mt.take(token).expect("reader present");
                    ExactScorerState::init(r, &vector_field, &query_vector, vm)
                })?;
                run_on_main_thread(|token| {
                    *scorer.get_mut(token) = Some(initialized);
                });
            }

            let doc_addr_arr = batch
                .column(doc_address_col_idx)
                .as_any()
                .downcast_ref::<UInt64Array>()
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "VectorScoreExec: expected UInt64Array at doc_address_col_idx {doc_address_col_idx}"
                    ))
                })?;

            let exact_scores = try_run_on_main_thread(|token| {
                let state = scorer.get_mut(token).as_mut().expect("scorer initialized");
                state.score_batch(doc_addr_arr, &deduped_rows)
            })?;

            // 4. Construct output batch according to `mode`.
            let exact_array = Float32Array::from(exact_scores);
            let exact_ref: ArrayRef = Arc::new(exact_array.clone());
            let mut out_cols = Vec::with_capacity(output_schema.fields().len());
            match mode {
                VectorScoreMode::TwoPass {
                    upper_score_col_idx,
                    doc_address_retention,
                } => {
                    for (in_idx, col) in batch.columns().iter().enumerate() {
                        if doc_address_retention == DocAddressRetention::DropAfterScoring
                            && in_idx == doc_address_col_idx
                        {
                            continue;
                        }
                        if in_idx == upper_score_col_idx {
                            out_cols.push(Arc::clone(&exact_ref));
                        } else {
                            out_cols.push(Arc::clone(col));
                        }
                    }
                }
                VectorScoreMode::Exact {
                    placement: ExactScorePlacement::ReplaceDocAddress,
                } => {
                    for (in_idx, col) in batch.columns().iter().enumerate() {
                        if in_idx == doc_address_col_idx {
                            out_cols.push(Arc::clone(&exact_ref));
                        } else {
                            out_cols.push(Arc::clone(col));
                        }
                    }
                }
                VectorScoreMode::Exact {
                    placement: ExactScorePlacement::Append,
                } => {
                    out_cols.extend(batch.columns().iter().cloned());
                    out_cols.push(Arc::clone(&exact_ref));
                }
            }

            let options = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
            let mut out_batch =
                RecordBatch::try_new_with_options(output_schema.clone(), out_cols, &options)?;

            // 5. Post-I/O exact threshold pruning against the latest `T`.
            let post_threshold = extract_score_threshold(
                &dynamic_filters,
                Some(score_col_idx),
                ScoreNullability::Nullable,
            )?;
            publish_upper_threshold(
                &upper_threshold_filter,
                &upper_col_expr,
                &mut last_published_threshold,
                post_threshold,
            )?;
            if let Some(t) = post_threshold {
                let mut keep_count = 0usize;
                let mut mask_vals = Vec::with_capacity(exact_array.len());
                for row in 0..exact_array.len() {
                    let keep = exact_array.is_valid(row) && exact_array.value(row) > t;
                    if keep {
                        keep_count += 1;
                    }
                    mask_vals.push(keep);
                }
                let dropped = exact_array.len() - keep_count;
                if dropped > 0 {
                    exact_pruned.add(dropped);
                    if keep_count == 0 {
                        drop(timer);
                        continue;
                    }
                    let mask = BooleanArray::from(mask_vals);
                    out_batch = filter_record_batch(&out_batch, &mask)?;
                }
            }

            drop(timer);
            yield out_batch.record_output(&baseline_metrics);
        }

        run_on_main_thread(|token| {
            if let Some(state) = scorer.get_mut(token).as_mut() {
                state.publish_metrics();
            }
        });
        baseline_metrics.done();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::common::ScalarValue;
    use datafusion::physical_expr::expressions::{IsNullExpr, NotExpr};

    #[test]
    fn conservative_lower_bound_predicate_classification() {
        let score: Arc<dyn PhysicalExpr> = Arc::new(Column::new("pdb.vector_score(c)", 1));
        let other: Arc<dyn PhysicalExpr> = Arc::new(Column::new("id", 0));
        let c = lit(ScalarValue::Float32(Some(0.5)));

        // Sound lower bounds (safe to remap onto `__vector_score_upper >= exact_score`).
        let gt: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(score.clone(), Operator::Gt, c.clone()));
        let gte: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(score.clone(), Operator::GtEq, c.clone()));
        let flipped_lt: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(c.clone(), Operator::Lt, score.clone()));
        let flipped_lte: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(c.clone(), Operator::LtEq, score.clone()));
        let other_eq: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(other.clone(), Operator::Eq, lit(42_i32)));
        let and_valid: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(gt.clone(), Operator::And, other_eq.clone()));
        let or_valid: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(gte.clone(), Operator::Or, other_eq.clone()));

        assert!(is_conservative_lower_bound_on_score(&gt, 1));
        assert!(is_conservative_lower_bound_on_score(&gte, 1));
        assert!(is_conservative_lower_bound_on_score(&flipped_lt, 1));
        assert!(is_conservative_lower_bound_on_score(&flipped_lte, 1));
        assert!(is_conservative_lower_bound_on_score(&and_valid, 1));
        assert!(is_conservative_lower_bound_on_score(&or_valid, 1));

        // Unsound predicates (must NEVER be remapped onto `__vector_score_upper`).
        let lt: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(score.clone(), Operator::Lt, c.clone()));
        let lte: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(score.clone(), Operator::LtEq, c.clone()));
        let eq: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(score.clone(), Operator::Eq, c.clone()));
        let neq: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(score.clone(), Operator::NotEq, c.clone()));
        let is_null: Arc<dyn PhysicalExpr> = Arc::new(IsNullExpr::new(score.clone()));
        let not_gt: Arc<dyn PhysicalExpr> = Arc::new(NotExpr::new(gt.clone()));
        let and_mixed: Arc<dyn PhysicalExpr> =
            Arc::new(BinaryExpr::new(gt.clone(), Operator::And, lt.clone()));

        assert!(!is_conservative_lower_bound_on_score(&lt, 1));
        assert!(!is_conservative_lower_bound_on_score(&lte, 1));
        assert!(!is_conservative_lower_bound_on_score(&eq, 1));
        assert!(!is_conservative_lower_bound_on_score(&neq, 1));
        assert!(!is_conservative_lower_bound_on_score(&is_null, 1));
        assert!(!is_conservative_lower_bound_on_score(&not_gt, 1));
        assert!(!is_conservative_lower_bound_on_score(&and_mixed, 1));
    }

    #[test]
    fn output_schema_modes_preserve_column_indices() {
        let input = Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("__vector_score_upper(c)", DataType::Float32, false),
            Field::new("doc_address", DataType::UInt64, false),
        ]);

        let (two_pass_drop, idx) = build_output_schema(
            &input,
            2,
            VectorScoreMode::TwoPass {
                upper_score_col_idx: 1,
                doc_address_retention: DocAddressRetention::DropAfterScoring,
            },
            "pdb.vector_score(c)",
        );
        assert_eq!(idx, 1);
        assert_eq!(two_pass_drop.fields().len(), 2);
        assert_eq!(two_pass_drop.field(1).name(), "pdb.vector_score(c)");
        assert!(two_pass_drop.field(1).is_nullable());

        let (two_pass_keep, idx) = build_output_schema(
            &input,
            2,
            VectorScoreMode::TwoPass {
                upper_score_col_idx: 1,
                doc_address_retention: DocAddressRetention::Keep,
            },
            "pdb.vector_score(c)",
        );
        assert_eq!(idx, 1);
        assert_eq!(two_pass_keep.fields().len(), 3);
        assert_eq!(two_pass_keep.field(2).name(), "doc_address");

        let exact_input = Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("__vector_exact_doc_address(c)", DataType::UInt64, false),
        ]);
        let (exact_replace, idx) = build_output_schema(
            &exact_input,
            1,
            VectorScoreMode::Exact {
                placement: ExactScorePlacement::ReplaceDocAddress,
            },
            "pdb.vector_score(c)",
        );
        assert_eq!(idx, 1);
        assert_eq!(exact_replace.fields().len(), 2);
        assert_eq!(exact_replace.field(1).name(), "pdb.vector_score(c)");
        assert_eq!(exact_replace.field(1).data_type(), &DataType::Float32);
    }

    #[test]
    fn dynamic_expressions_produced_exposes_upper_threshold_filter() -> Result<()> {
        let input_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("__vector_score_upper(c)", DataType::Float32, false),
            Field::new("doc_address", DataType::UInt64, false),
        ]));
        let input: Arc<dyn ExecutionPlan> = Arc::new(
            datafusion::physical_plan::empty::EmptyExec::new(input_schema),
        );
        let two_pass = VectorScoreExec::try_new(
            Arc::clone(&input),
            1,
            None,
            "c".to_string(),
            FieldName::from("embedding"),
            Arc::from(vec![1.0_f32]),
            2,
            VectorScoreMode::TwoPass {
                upper_score_col_idx: 1,
                doc_address_retention: DocAddressRetention::DropAfterScoring,
            },
            "pdb.vector_score(c)".to_string(),
            None,
        )?;
        let produced = two_pass.dynamic_expressions_produced();
        assert_eq!(produced.len(), 1);
        assert!(produced[0].is::<DynamicFilterPhysicalExpr>());
        assert!(produced[0].expression_id().is_some());

        let exact = VectorScoreExec::try_new(
            input,
            1,
            None,
            "c".to_string(),
            FieldName::from("embedding"),
            Arc::from(vec![1.0_f32]),
            2,
            VectorScoreMode::Exact {
                placement: ExactScorePlacement::ReplaceDocAddress,
            },
            "pdb.vector_score(c)".to_string(),
            None,
        )?;
        assert!(exact.dynamic_expressions_produced().is_empty());
        Ok(())
    }
}
