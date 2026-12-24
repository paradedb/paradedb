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

//! Per-segment Top K with global threshold pruning.
//!
//! See the [JoinScan README](../../postgres/customscan/joinscan/README.md) for
//! how this node fits into the overall physical plan and pruning pipeline.
//!
//! `SegmentedTopKExec` sits below the deferred lookup (`TantivyDecodeExec`, and the
//! `TantivyFetchExec` under it when the scan emits doc addresses) in the physical
//! plan. It delegates per-segment bucketing, SIMD cutoff prefiltering, compaction,
//! and leading non-deferred `prefix_cutoff` pruning to the shared `SegmentedTopK`
//! core in `segmented_topk`, and layers three `ExecutionPlan`-specific capabilities
//! on top:
//!
//! 1. State 0 -> State 1 ordinal fetching via `tantivy_fetch_exec::fetch_term_ordinals`
//!    for deferred sort columns when sitting below `TantivyFetchExec`.
//! 2. Global threshold publishing via `DynamicFilterPhysicalExpr`: once a segment
//!    bucket reaches `K` rows, its worst key's deferred ordinals are decoded via
//!    `tantivy_decode_exec::decode_term_ordinals` and the tightest upper bound across
//!    full segments is pushed down to `PgSearchScanPlan`'s `PreFilter`.
//! 3. Final cross-segment merge at EOF: surviving candidates (`<= K * segments`) have
//!    their deferred sort columns bulk-decoded via `decode_term_ordinals`, sorted with
//!    `lexsort_to_indices(..., Some(K))`, and projected back to the input schema so
//!    the lookup above only fetches/decodes `K` payload rows.
//!
//! A row of a plain segment has no term ordinal, so the core keeps it out of the buckets and
//! this node sorts those rows by their decoded values and keeps the best `K`.

use std::sync::Arc;

use arrow_array::{Array, ArrayRef, RecordBatch, RecordBatchOptions};
use arrow_schema::{DataType, Field, FieldRef, Schema};
use arrow_select::take::take_record_batch;
use datafusion::arrow::compute::{SortColumn, concat, lexsort_to_indices};
use datafusion::common::float_semantics::normalize_floats;
use datafusion::common::{DataFusionError, Result, ScalarValue};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::expressions::{Column, DynamicFilterPhysicalExpr, lit};
use datafusion::physical_expr::{EquivalenceProperties, LexOrdering, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::filter_pushdown::{
    ChildFilterDescription, ChildPushdownResult, FilterDescription, FilterPushdownPhase,
    FilterPushdownPropagation,
};
use datafusion::physical_plan::metrics::{
    Count, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties, apply_expression_roots,
};
use tantivy::SegmentOrdinal;

use crate::api::{HashMap, HashSet};
use crate::index::fast_fields_helper::{FFHelper, TermKind};
use crate::scan::deferred_lookup::{
    LookupRebuildContext, PhysicalDeferredField, rebuild_missing_ffhelpers,
};
use crate::scan::execution_plan::UnsafeSendStream;
use crate::scan::segmented_topk::{SegmentedTopK, TopKConfig};
use crate::scan::tantivy_decode_exec::decode_term_ordinals;
use crate::scan::tantivy_fetch_exec::fetch_term_ordinals;

/// The plain rows held before a sort keeps the best `k`. A few thousand keep the sorts rare
/// and the memory small.
const PLAIN_ROWS_SORT_THRESHOLD: usize = 4096;

pub struct SegmentedTopKExec {
    input: Arc<dyn ExecutionPlan>,
    /// The sort expressions defining the Top K order.
    sort_exprs: LexOrdering,
    /// The deferred string/bytes columns that are part of the Top K order.
    deferred_columns: Vec<PhysicalDeferredField>,
    /// FFHelper for Tantivy fast field access (shared with the deferred lookup nodes).
    ffhelper: Arc<FFHelper>,
    /// Maximum rows to keep per segment.
    k: usize,
    /// Dynamic filter pushed down through DataFusion's standard filter pushdown
    /// mechanism. Updated at runtime with a global threshold (materialized
    /// string literals) that the scanner's `try_rewrite_binary` translates to
    /// per-segment ordinal bounds. Stored as `Arc<dyn PhysicalExpr>` so the
    /// same instance can round-trip through the deduplicating proto converter
    /// on worker dispatch and stay identity-shared with the scans below.
    dynamic_filter: Arc<dyn PhysicalExpr>,
    properties: Arc<PlanProperties>,
    metrics: ExecutionPlanMetricsSet,
}

impl std::fmt::Debug for SegmentedTopKExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sort_exprs_str = self
            .sort_exprs
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        f.debug_struct("SegmentedTopKExec")
            .field("expr", &sort_exprs_str)
            .field("k", &self.k)
            .field("deferred_columns", &self.deferred_columns)
            .finish()
    }
}

impl SegmentedTopKExec {
    pub fn new(
        input: Arc<dyn ExecutionPlan>,
        sort_exprs: LexOrdering,
        deferred_columns: Vec<PhysicalDeferredField>,
        ffhelper: Arc<FFHelper>,
        k: usize,
        parent_filter: Option<Arc<dyn PhysicalExpr>>,
    ) -> Self {
        let mut eq_props = EquivalenceProperties::new(input.schema());
        eq_props.add_ordering(sort_exprs.clone());
        let output_partitioning = input.properties().output_partitioning().clone();

        let properties = Arc::new(PlanProperties::new(
            eq_props,
            output_partitioning,
            EmissionType::Final,
            Boundedness::Bounded,
        ));

        // When the enclosing SortExec has already minted a `DynamicFilterPhysicalExpr`
        // (via `SortExec::with_filter`), take ownership of it instead of minting a
        // fresh one. The scans below have already been wired to this filter by the
        // standard `FilterPushdown` pass, so subsequent `update()`s from this node's
        // heap propagate to the same recipients the SortExec would have driven. If no
        // parent filter is provided (e.g. worker decode path with no shipped filter),
        // fall back to minting. See #5635.
        let dynamic_filter: Arc<dyn PhysicalExpr> = parent_filter.unwrap_or_else(|| {
            let children: Vec<Arc<dyn PhysicalExpr>> =
                sort_exprs.iter().map(|e| Arc::clone(&e.expr)).collect();
            Arc::new(DynamicFilterPhysicalExpr::new(children, lit(true)))
        });

        Self {
            input,
            sort_exprs,
            deferred_columns,
            ffhelper,
            k,
            dynamic_filter,
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
        }
    }

    /// Serialize for leader dispatch. The `ffhelper` is live and doesn't travel; the worker
    /// pulls it from the scan in its decoded subtree. The `dynamic_filter` ships as an
    /// identity-stamped proto expression so that decoding through the fragment's
    /// deduplicating proto converter re-shares one instance with the same filter shipped
    /// by the scan below (see #5766), keeping the worker's top-k threshold wired to its
    /// scan's `PreFilter`.
    pub fn encode_for_dispatch(
        &self,
        codec: &dyn datafusion_proto::physical_plan::PhysicalExtensionCodec,
        proto_converter: &dyn datafusion_proto::physical_plan::PhysicalProtoConverterExtension,
    ) -> Result<Vec<u8>> {
        let sort_proto = datafusion_proto::physical_plan::to_proto::serialize_physical_sort_exprs(
            self.sort_exprs.iter().cloned(),
            codec,
            proto_converter,
        )?;
        let sort_bytes: Vec<Vec<u8>> = sort_proto
            .iter()
            .map(prost::Message::encode_to_vec)
            .collect();
        // Ship the dynamic filter as a proto expression. The deduplicating converter
        // re-shares it on decode with the scans below via `expr_id` (see #5766).
        let dynamic_filter_bytes = {
            let node = proto_converter.physical_expr_to_proto(&self.dynamic_filter, codec)?;
            prost::Message::encode_to_vec(&node)
        };
        let payload = (
            sort_bytes,
            self.deferred_columns.clone(),
            self.k,
            dynamic_filter_bytes,
        );
        serde_json::to_vec(&payload).map_err(|e| {
            DataFusionError::Internal(format!("SegmentedTopKExec dispatch: serialize: {e}"))
        })
    }

    pub fn decode_for_dispatch(
        buf: &[u8],
        input: Arc<dyn ExecutionPlan>,
        mut ffhelpers: HashMap<u32, Arc<FFHelper>>,
        ctx: &TaskContext,
        parallel_state: Option<*mut crate::postgres::ParallelScanState>,
        codec: &dyn datafusion_proto::physical_plan::PhysicalExtensionCodec,
        proto_converter: &dyn datafusion_proto::physical_plan::PhysicalProtoConverterExtension,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let (sort_bytes, deferred_columns, k, dynamic_filter_bytes): (
            Vec<Vec<u8>>,
            Vec<PhysicalDeferredField>,
            usize,
            Vec<u8>,
        ) = serde_json::from_slice(buf).map_err(|e| {
            DataFusionError::Internal(format!("SegmentedTopKExec dispatch: deserialize: {e}"))
        })?;
        // The deferred sort columns all resolve against one index (the sorted relation), and
        // `ff_index` is relative to that index's fast-field list. Rebuild the helper if its
        // scan sits behind a network boundary, then pick it by `indexrelid`.
        rebuild_missing_ffhelpers(
            &deferred_columns,
            &mut ffhelpers,
            LookupRebuildContext { parallel_state },
        )?;
        let ffhelper = match deferred_columns.first() {
            Some(first) => ffhelpers
                .get(&first.canonical.indexrelid)
                .cloned()
                .ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "SegmentedTopKExec dispatch: no ffhelper for indexrelid {} and no \
                         rebuild info",
                        first.canonical.indexrelid
                    ))
                })?,
            None => ffhelpers
                .into_values()
                .next()
                .unwrap_or_else(|| Arc::new(FFHelper::empty())),
        };
        let sort_proto = sort_bytes
            .iter()
            .map(|b| {
                <datafusion_proto::protobuf::PhysicalSortExprNode as prost::Message>::decode(
                    b.as_slice(),
                )
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| {
                DataFusionError::Internal(format!("SegmentedTopKExec dispatch: sort decode: {e}"))
            })?;
        let decode_ctx =
            datafusion_proto::physical_plan::PhysicalPlanDecodeContext::new(ctx, codec);
        let input_schema = input.schema();
        let exprs = datafusion_proto::physical_plan::from_proto::parse_physical_sort_exprs(
            &sort_proto,
            &decode_ctx,
            input_schema.as_ref(),
            proto_converter,
        )?;
        let sort_exprs = LexOrdering::new(exprs).ok_or_else(|| {
            DataFusionError::Internal("SegmentedTopKExec dispatch: empty sort order".into())
        })?;
        // Decode the shipped dynamic filter through the deduplicating proto converter so
        // that the returned Arc is the same instance the scans below decoded (see #5766).
        // This re-wires the worker's top-k threshold to its own scan's `PreFilter` without
        // needing a trailing `FilterPushdown(Post)` pass on the decoded fragment.
        let parent_filter: Option<Arc<dyn PhysicalExpr>> = {
            let node = <datafusion_proto::protobuf::PhysicalExprNode as prost::Message>::decode(
                dynamic_filter_bytes.as_slice(),
            )
            .map_err(|e| {
                DataFusionError::Internal(format!(
                    "SegmentedTopKExec dispatch: dynamic filter decode: {e}"
                ))
            })?;
            let expr = proto_converter.proto_to_physical_expr(
                &node,
                input.schema().as_ref(),
                &decode_ctx,
            )?;
            Some(expr)
        };
        Ok(Arc::new(SegmentedTopKExec::new(
            input,
            sort_exprs,
            deferred_columns,
            ffhelper,
            k,
            parent_filter,
        )))
    }
}

impl DisplayAs for SegmentedTopKExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let sort_exprs_str = self
            .sort_exprs
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        write!(
            f,
            "SegmentedTopKExec: expr=[{}], k={}",
            sort_exprs_str, self.k
        )
    }
}

impl ExecutionPlan for SegmentedTopKExec {
    fn name(&self) -> &str {
        "SegmentedTopKExec"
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
        apply_expression_roots([&self.dynamic_filter], f)
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        // Preserve the existing dynamic filter so that filter pushdown wiring
        // (which already holds a reference) stays connected.
        let new = SegmentedTopKExec::new(
            children.remove(0),
            self.sort_exprs.clone(),
            self.deferred_columns.clone(),
            Arc::clone(&self.ffhelper),
            self.k,
            Some(Arc::clone(&self.dynamic_filter)),
        );
        Ok(Arc::new(new))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let mut input_stream = self.input.execute(partition, context)?;
        let rows_input = MetricBuilder::new(&self.metrics).counter("rows_input", partition);
        let rows_output = MetricBuilder::new(&self.metrics).counter("rows_output", partition);
        let segments_seen = MetricBuilder::new(&self.metrics).counter("segments_seen", partition);

        let input_schema = self.input.schema();
        let num_payload_fields = input_schema.fields().len();
        let mut fields: Vec<FieldRef> = input_schema.fields().iter().cloned().collect();
        let mut sort = Vec::with_capacity(self.sort_exprs.len());
        let mut deferred_at_sort_pos = Vec::with_capacity(self.sort_exprs.len());
        let mut deferred_sort_cols = Vec::new();
        let mut first_deferred_sort = None;

        for (i, sort_expr) in self.sort_exprs.iter().enumerate() {
            let deferred = sort_expr
                .expr
                .downcast_ref::<Column>()
                .and_then(|c| {
                    self.deferred_columns
                        .iter()
                        .find(|d| d.col_idx == c.index())
                })
                .cloned();
            let col_pos = num_payload_fields + i;
            let data_type = if deferred.is_some() {
                first_deferred_sort.get_or_insert(i);
                deferred_sort_cols.push(col_pos);
                DataType::UInt64
            } else {
                sort_expr.expr.data_type(&input_schema)?
            };
            fields.push(Arc::new(Field::new(
                format!("__stk_sort_{i}"),
                data_type,
                true,
            )));
            sort.push((col_pos, Some(sort_expr.options)));
            deferred_at_sort_pos.push(deferred);
        }

        let cfg = TopKConfig::new(
            Arc::new(Schema::new(fields)),
            sort,
            Vec::new(),
            self.k,
            false,
            num_payload_fields,
        )?;
        let prefix_len = first_deferred_sort.unwrap_or(self.sort_exprs.len());
        let segmented_topk = SegmentedTopK::new(deferred_sort_cols, prefix_len);

        let mut state = crate::postgres::customscan::mpp::MainThread::new(SegmentedTopKState {
            sort_exprs: self.sort_exprs.clone(),
            deferred_columns: self.deferred_columns.clone(),
            deferred_at_sort_pos,
            ffhelper: Arc::clone(&self.ffhelper),
            cfg,
            segmented_topk,
            dynamic_filter: Arc::clone(&self.dynamic_filter),
            cached_cutoffs: HashMap::default(),
            looked_for_plain_segments: false,
            plain_cutoff: None,
            last_published_global: None,
            rows_input,
            rows_output,
            segments_seen,
        });

        let stream_gen = async_stream::try_stream! {
            use futures::StreamExt;
            while let Some(batch_res) = input_stream.next().await {
                let batch = batch_res?;
                crate::postgres::customscan::mpp::try_run_on_main_thread(|token| -> Result<()> {
                    state.get_mut(token).collect_batch(batch)
                })?;
            }

            // All input consumed: decode surviving sort keys, perform final sort + limit.
            let final_batch = crate::postgres::customscan::mpp::try_run_on_main_thread(
                |token| -> Result<Option<RecordBatch>> {
                    let state = state.get_mut(token);
                    let batch = state.emit_final_topk()?;
                    if let Some(ref b) = batch {
                        state.rows_output.add(b.num_rows());
                    }
                    Ok(batch)
                },
            )?;
            if let Some(batch) = final_batch {
                yield batch;
            }
        };

        // SAFETY: all `FFHelper` accesses inside `stream_gen` run on the Postgres main thread via
        // `run_on_main_thread`, and `UnsafeSendStream` drops the inner stream on the main thread
        // via `drop_on_main_thread`.
        let stream = unsafe {
            UnsafeSendStream::new(stream_gen, self.properties.eq_properties.schema().clone())
        };
        Ok(Box::pin(stream))
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    /// Pushes `SegmentedTopKExec`'s own [`DynamicFilterPhysicalExpr`] (the global
    /// threshold with materialized string literals) down to child nodes via
    /// DataFusion's standard filter pushdown mechanism.
    fn gather_filters_for_pushdown(
        &self,
        phase: FilterPushdownPhase,
        parent_filters: Vec<Arc<dyn PhysicalExpr>>,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterDescription> {
        // Only push filters in the Post phase (same as SortExec).
        if !matches!(phase, FilterPushdownPhase::Post) {
            return Ok(FilterDescription::all_unsupported(
                &parent_filters,
                &self.children(),
            ));
        }

        // Route parent filters to our child based on column compatibility,
        // and add our own dynamic filter as a self-filter.
        let child_desc = ChildFilterDescription::from_child(&parent_filters, &self.input)?
            .with_self_filter(Arc::clone(&self.dynamic_filter));
        Ok(FilterDescription::new().with_child(child_desc))
    }

    fn handle_child_pushdown_result(
        &self,
        _phase: FilterPushdownPhase,
        child_pushdown_result: ChildPushdownResult,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        // Pass through: report parent filter support based on what the child accepted.
        Ok(FilterPushdownPropagation::if_all(child_pushdown_result))
    }
}

/// Cached resolved worst-row cutoff for one full segment bucket.
struct CachedCutoff {
    raw_scalars: Vec<ScalarValue>,
    decoded_cols: Vec<ArrayRef>,
    decoded_scalars: Vec<ScalarValue>,
}

struct SegmentedTopKState {
    sort_exprs: LexOrdering,
    deferred_columns: Vec<PhysicalDeferredField>,
    deferred_at_sort_pos: Vec<Option<PhysicalDeferredField>>,
    ffhelper: Arc<FFHelper>,
    cfg: TopKConfig,
    segmented_topk: SegmentedTopK,
    /// Dynamic filter updated with global thresholds (materialized strings).
    /// Pushed down through DataFusion's standard filter pushdown to the scanner.
    dynamic_filter: Arc<dyn PhysicalExpr>,
    cached_cutoffs: HashMap<Option<SegmentOrdinal>, CachedCutoff>,
    /// Set by the first batch. `execute` can run off the main thread, where a column cannot
    /// be opened.
    looked_for_plain_segments: bool,
    /// The worst of the `k` plain rows kept by `sort_plain_rows`, already decoded.
    plain_cutoff: Option<CachedCutoff>,
    last_published_global: Option<Vec<ScalarValue>>,
    rows_input: Count,
    rows_output: Count,
    /// Counts non-NULL segment buckets seen by `segmented_topk`.
    segments_seen: Count,
}

impl SegmentedTopKState {
    /// Resolve State 0 deferred sort columns to State 1, evaluate non-deferred sort
    /// expressions, ingest the batch into `SegmentedTopK`, and publish any improved
    /// global threshold.
    fn collect_batch(&mut self, batch: RecordBatch) -> Result<()> {
        let num_rows = batch.num_rows();
        self.rows_input.add(num_rows);
        if self.cfg.k == 0 || num_rows == 0 {
            return Ok(());
        }

        if !self.looked_for_plain_segments {
            self.looked_for_plain_segments = true;
            let has_plain_segment = self
                .deferred_at_sort_pos
                .iter()
                .flatten()
                .filter(|field| field.terms == TermKind::Uuid)
                .any(|field| self.ffhelper.has_plain_segment(field.canonical.ff_index));
            if has_plain_segment {
                self.segmented_topk.split_plain_rows();
            }
        }

        let mut columns = batch.columns().to_vec();
        let mut fetched = HashSet::default();
        for field in &self.deferred_columns {
            if fetched.insert(field.col_idx) {
                columns[field.col_idx] =
                    fetch_term_ordinals(&self.ffhelper, field, &columns[field.col_idx])?;
            }
        }
        for (i, sort_expr) in self.sort_exprs.iter().enumerate() {
            let col = match &self.deferred_at_sort_pos[i] {
                Some(field) => Arc::clone(&columns[field.col_idx]),
                None => sort_expr.expr.evaluate(&batch)?.into_array(num_rows)?,
            };
            columns.push(col);
        }

        let options = RecordBatchOptions::new().with_row_count(Some(num_rows));
        let combined =
            RecordBatch::try_new_with_options(Arc::clone(&self.cfg.schema), columns, &options)?;
        let updated_segs = self.segmented_topk.absorb(&self.cfg, combined)?;
        let plain_cutoff_changed = self.sort_plain_rows()?;
        if !updated_segs.is_empty() || plain_cutoff_changed {
            self.publish_global_threshold(&updated_segs, plain_cutoff_changed)?;
        }
        Ok(())
    }

    /// Sorts the plain rows down to the best `k` once they outnumber the threshold and `2 * k`.
    /// Returns whether the worst row kept changed, since it is a cutoff for every row.
    fn sort_plain_rows(&mut self) -> Result<bool> {
        if self.segmented_topk.num_plain_rows() <= PLAIN_ROWS_SORT_THRESHOLD.max(2 * self.cfg.k) {
            return Ok(false);
        }
        let plain_rows = self.segmented_topk.take_plain_rows(&self.cfg)?;
        let sort_columns = self.decoded_sort_columns(&plain_rows)?;
        let order = lexsort_to_indices(&sort_columns, Some(self.cfg.k))?;
        self.segmented_topk
            .put_plain_rows(&self.cfg, take_record_batch(&plain_rows, &order)?)?;

        let worst = order.value(order.len() - 1) as usize;
        let decoded_scalars: Vec<ScalarValue> = sort_columns
            .iter()
            .map(|c| ScalarValue::try_from_array(&c.values, worst))
            .collect::<Result<_>>()?;
        if self
            .plain_cutoff
            .as_ref()
            .is_some_and(|prev| prev.decoded_scalars == decoded_scalars)
        {
            return Ok(false);
        }
        let decoded_cols: Vec<ArrayRef> = decoded_scalars
            .iter()
            .map(ScalarValue::to_array)
            .collect::<Result<_>>()?;
        self.plain_cutoff = Some(CachedCutoff {
            // Only a bucket has a raw worst key.
            raw_scalars: Vec::new(),
            decoded_cols,
            decoded_scalars,
        });
        Ok(true)
    }

    /// The sort columns of `batch` with the deferred ones decoded, in `cfg.sort` order.
    fn decoded_sort_columns(&self, batch: &RecordBatch) -> Result<Vec<SortColumn>> {
        self.cfg
            .sort
            .iter()
            .enumerate()
            .map(|(i, &(col_pos, options))| {
                let values = match &self.deferred_at_sort_pos[i] {
                    Some(field) => {
                        decode_term_ordinals(&self.ffhelper, field, batch.column(col_pos))?
                    }
                    None => normalize_floats(batch.column(col_pos)),
                };
                Ok(SortColumn { values, options })
            })
            .collect()
    }

    /// Build a chained lexicographic filter expression from threshold values.
    ///
    /// For `ORDER BY a ASC, b ASC` with thresholds `(t_a, t_b)`, produces:
    ///   `a < t_a OR (a = t_a AND b < t_b)`
    ///
    /// Handles NULL semantics via IS NULL / IS NOT NULL based on NULLS FIRST/LAST.
    fn build_lexicographic_filter(
        sort_exprs: &LexOrdering,
        values: &[ScalarValue],
    ) -> Option<Arc<dyn PhysicalExpr>> {
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::expressions::{BinaryExpr, is_not_null, is_null};

        let mut filters = Vec::with_capacity(values.len());
        let mut prev_eq: Option<Arc<dyn PhysicalExpr>> = None;

        for (sort_expr, value) in sort_exprs.iter().zip(values) {
            let col_expr = &sort_expr.expr;
            let op = if sort_expr.options.descending {
                Operator::Gt
            } else {
                Operator::Lt
            };

            let value_null = value.is_null();

            let comparison = Arc::new(BinaryExpr::new(
                Arc::clone(col_expr),
                op,
                lit(value.clone()),
            )) as Arc<dyn PhysicalExpr>;

            let filter = match (sort_expr.options.nulls_first, value_null) {
                (true, true) => lit(false),
                (true, false) => {
                    let is_null_expr = is_null(Arc::clone(col_expr)).ok()?;
                    Arc::new(BinaryExpr::new(is_null_expr, Operator::Or, comparison))
                        as Arc<dyn PhysicalExpr>
                }
                (false, true) => is_not_null(Arc::clone(col_expr)).ok()?,
                (false, false) => comparison,
            };

            let mut eq_expr = if value_null {
                is_null(Arc::clone(col_expr)).ok()?
            } else {
                Arc::new(BinaryExpr::new(
                    Arc::clone(col_expr),
                    Operator::Eq,
                    lit(value.clone()),
                )) as Arc<dyn PhysicalExpr>
            };

            match prev_eq.take() {
                None => {
                    filters.push(filter);
                }
                Some(p) => {
                    filters.push(Arc::new(BinaryExpr::new(
                        Arc::clone(&p),
                        Operator::And,
                        filter,
                    )));
                    eq_expr = Arc::new(BinaryExpr::new(p, Operator::And, eq_expr));
                }
            }
            prev_eq = Some(eq_expr);
        }

        filters
            .into_iter()
            .reduce(|a, b| Arc::new(BinaryExpr::new(a, Operator::Or, b)) as Arc<dyn PhysicalExpr>)
    }

    /// Re-resolve cutoffs for any updated full bucket, find the tightest ("best of the worst")
    /// cutoff of the full buckets and the plain rows, and push it to `dynamic_filter` if improved.
    fn publish_global_threshold(
        &mut self,
        updated_segs: &[Option<SegmentOrdinal>],
        plain_cutoff_changed: bool,
    ) -> Result<()> {
        let mut any_changed = plain_cutoff_changed;
        for &seg in updated_segs {
            let Some(raw_worst) = self.segmented_topk.bucket_worst_key(seg, self.cfg.k) else {
                continue;
            };
            let raw_scalars: Vec<ScalarValue> = raw_worst
                .iter()
                .map(|arr| ScalarValue::try_from_array(arr, 0))
                .collect::<Result<_>>()?;
            if self
                .cached_cutoffs
                .get(&seg)
                .is_some_and(|prev| prev.raw_scalars == raw_scalars)
            {
                continue;
            }
            let decoded_cols: Vec<ArrayRef> = raw_worst
                .iter()
                .enumerate()
                .map(|(i, arr)| match &self.deferred_at_sort_pos[i] {
                    Some(field) => decode_term_ordinals(&self.ffhelper, field, arr),
                    None => Ok(Arc::clone(arr)),
                })
                .collect::<Result<_>>()?;
            let decoded_scalars: Vec<ScalarValue> = decoded_cols
                .iter()
                .map(|arr| ScalarValue::try_from_array(arr, 0))
                .collect::<Result<_>>()?;
            self.cached_cutoffs.insert(
                seg,
                CachedCutoff {
                    raw_scalars,
                    decoded_cols,
                    decoded_scalars,
                },
            );
            any_changed = true;
        }

        let entries: Vec<&CachedCutoff> = self
            .cached_cutoffs
            .values()
            .chain(&self.plain_cutoff)
            .collect();
        if !any_changed || entries.is_empty() {
            return Ok(());
        }
        let best_scalars = if entries.len() == 1 {
            &entries[0].decoded_scalars
        } else {
            let sort_columns: Vec<SortColumn> = self
                .cfg
                .sort
                .iter()
                .enumerate()
                .map(|(i, &(_, options))| {
                    let refs: Vec<&dyn Array> =
                        entries.iter().map(|e| e.decoded_cols[i].as_ref()).collect();
                    Ok(SortColumn {
                        values: concat(&refs)?,
                        options,
                    })
                })
                .collect::<Result<_>>()?;
            let order = lexsort_to_indices(&sort_columns, Some(1))?;
            &entries[order.value(0) as usize].decoded_scalars
        };

        if self.last_published_global.as_ref() == Some(best_scalars) {
            return Ok(());
        }
        if let Some(expr) = Self::build_lexicographic_filter(&self.sort_exprs, best_scalars)
            && let Some(df) = self
                .dynamic_filter
                .downcast_ref::<DynamicFilterPhysicalExpr>()
        {
            let _ = df.update(expr);
            self.last_published_global = Some(best_scalars.clone());
        }
        Ok(())
    }

    /// Perform the final cross-segment decode + sort + limit after all input is consumed.
    fn emit_final_topk(&mut self) -> Result<Option<RecordBatch>> {
        self.segments_seen.add(self.segmented_topk.num_segments());
        let candidates = self.segmented_topk.drain_to_batch(&self.cfg)?;
        if candidates.num_rows() == 0 {
            return Ok(None);
        }

        let sort_columns = self.decoded_sort_columns(&candidates)?;
        let order = lexsort_to_indices(&sort_columns, Some(self.cfg.k))?;
        let payload_indices: Vec<usize> = (0..self.cfg.num_payload_fields).collect();
        let payload = candidates.project(&payload_indices)?;
        Ok(Some(take_record_batch(&payload, &order)?))
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;

    // Disambiguate the `Array` trait (glob-imported via `super::*` from multiple arrow
    // re-exports) so `array.is_valid`/`len`/`value` resolve unambiguously.
    use arrow_array::Array;
    use std::collections::BTreeSet;

    use crate::index::fast_fields_helper::{
        CanonicalColumn, FieldCardinality, TermKind, WhichFastField,
    };
    use crate::index::mvcc::MvccSatisfies;
    use crate::index::reader::index::SearchIndexReader;
    use crate::postgres::rel::PgSearchRelation;
    use crate::query::SearchQueryInput;
    use crate::scan::deferred_encode::{build_state_doc_address, deferred_field};
    use crate::scan::deferred_lookup::DecodeTarget;
    use crate::schema::SearchFieldType;

    use arrow_schema::{Field, Schema};
    use datafusion::execution::TaskContext;
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
    use datafusion::physical_plan::ExecutionPlan;
    use datafusion::physical_plan::test::TestMemoryExec;
    use futures::StreamExt;
    use pgrx::prelude::*;
    use proptest::prelude::*;

    fn setup_test_table() {
        Spi::run(
            r#"
            DROP TABLE IF EXISTS segmented_topk_test;
            CREATE TABLE segmented_topk_test (
                id SERIAL PRIMARY KEY,
                name TEXT,
                sort_col TEXT
            );
            -- The segment count of the build depends on the heap size, so `name` makes the rows
            -- wide. No query reads `name`, and one long token is fast to index.
            INSERT INTO segmented_topk_test (name, sort_col)
            SELECT repeat('x', 445),
                   'val_' || lpad(id::text, 6, '0')
            FROM generate_series(1, 35000) id;
            "#,
        )
        .expect("failed to setup test table");
    }

    #[pg_test]
    fn test_segmented_topk_exec() {
        setup_test_table();

        // Force the single builder to create many segments by artificially restricting memory.
        Spi::run("SET max_parallel_workers = 0;").unwrap();
        Spi::run("SET max_parallel_maintenance_workers = 0;").unwrap();
        Spi::run("SET maintenance_work_mem = '15MB';").unwrap();

        // Create an index with target_segment_count = 4 to guarantee multiple segments.
        Spi::run(
            r#"
            CREATE INDEX segmented_topk_test_idx ON segmented_topk_test 
            USING paradedb (id, name, (sort_col::pdb.unicode_words('columnar=true'))) WITH (target_segment_count = 4);
            "#,
        )
        .unwrap();

        let index_oid =
            Spi::get_one::<pgrx::pg_sys::Oid>("SELECT 'segmented_topk_test_idx'::regclass;")
                .unwrap()
                .unwrap();
        let index_rel = PgSearchRelation::open(index_oid);

        let reader = SearchIndexReader::open(
            &index_rel,
            Arc::new(SearchQueryInput::All),
            false,
            MvccSatisfies::Snapshot,
        )
        .unwrap();

        assert_eq!(reader.total_segment_count(), 4);

        let fields = vec![
            WhichFastField::eager_scalar(
                "sort_col".to_string(),
                SearchFieldType::Text(pgrx::pg_sys::TEXTOID),
            ),
            WhichFastField::eager_scalar(
                "id".to_string(),
                SearchFieldType::I64(pgrx::pg_sys::INT4OID),
            ),
        ];
        let ffhelper = Arc::new(crate::index::fast_fields_helper::FFHelper::with_fields(
            &reader, &fields,
        ));

        let schema = Arc::new(Schema::new(vec![
            deferred_field("sort_col"),
            Field::new("id", arrow_schema::DataType::Int64, true),
        ]));

        let segment_readers = reader.segment_readers();

        let max_docs_per_segment: Vec<u32> =
            segment_readers.iter().map(|sr| sr.max_doc()).collect();

        // Proptest to pick random subsets of doc_ids from the existing segments
        proptest!(|(
            subset_selector in proptest::collection::vec(
                proptest::collection::vec(any::<bool>(), 0..1000),
                max_docs_per_segment.len()
            )
        )| {
            let mut batches = vec![];
            let mut all_selected_ids = BTreeSet::new();

            for (seg_ord, segment_reader) in segment_readers.iter().enumerate() {
                let max_doc = segment_reader.max_doc();
                let ffr = segment_reader.fast_fields();
                let id_col = ffr.i64("id").expect("id field missing");

                let mut doc_ids = vec![];

                // Use the random boolean selector to pick doc_ids
                let selectors = subset_selector.get(seg_ord);
                for doc_id in 0..max_doc {
                    // Default to selecting the document if we don't have enough booleans
                    let should_select = selectors.and_then(|s| s.get(doc_id as usize)).copied().unwrap_or(true);
                    if should_select {
                        doc_ids.push(doc_id);
                        let val = id_col.first(doc_id).unwrap_or_default();
                        all_selected_ids.insert(val);
                    }
                }

                if doc_ids.is_empty() {
                    continue;
                }

                let name_array = build_state_doc_address(seg_ord as u32, &doc_ids);
                let mut id_builder = arrow_array::builder::Int64Builder::with_capacity(doc_ids.len());

                for doc_id in &doc_ids {
                    let val = id_col.first(*doc_id).unwrap_or_default();
                    id_builder.append_value(val);
                }
                let id_array = Arc::new(id_builder.finish()) as ArrayRef;

                let batch = RecordBatch::try_new(schema.clone(), vec![name_array, id_array]).unwrap();
                batches.push(batch);
            }

            if batches.is_empty() {
                return Ok(());
            }

            let memory_exec = TestMemoryExec::try_new_exec(&[batches], schema.clone(), None).unwrap();

            let sort_exprs = LexOrdering::new(vec![
                PhysicalSortExpr {
                    expr: Arc::new(Column::new("sort_col", 0)),
                    options: datafusion::arrow::compute::SortOptions {
                        descending: false,
                        nulls_first: false,
                    },
                }
            ]).unwrap();

            let deferred_columns = vec![PhysicalDeferredField {
                col_idx: 0,
                target: DecodeTarget::Column,
                display_name: "sort_col".to_string(),
                terms: TermKind::Str,
                cardinality: FieldCardinality::Scalar,
                canonical: CanonicalColumn {
                    indexrelid: index_oid.to_u32(),
                    ff_index: 0,
                },
                heap_rti: 1,
                rebuild: None,
            }];

            let topk_exec = SegmentedTopKExec::new(
                memory_exec,
                sort_exprs,
                deferred_columns,
                ffhelper.clone(),
                10,
                None,
            );

            let task_ctx = Arc::new(TaskContext::default());
            let mut stream = topk_exec.execute(0, task_ctx).unwrap();

            let runtime =
                crate::postgres::customscan::mpp::interrupt::PgTokioRuntime::new().unwrap();

            let mut result_ids = vec![];

            runtime.block_on(async {
                while let Some(batch) = stream.next().await {
                    let batch = batch.unwrap();
                    let col = batch.column(1); // 'id' column
                    let array = col.as_any().downcast_ref::<arrow_array::Int64Array>().unwrap();
                    for i in 0..array.len() {
                        if array.is_valid(i) {
                            result_ids.push(array.value(i));
                        }
                    }
                }
            });

            let expected_limit = all_selected_ids.len().min(10);
            prop_assert_eq!(result_ids.len(), expected_limit);

            // Because sort_col is lpad(id, 6, '0'), numeric sort matches string sort!
            // We just grab the smallest K items from our BTreeSet.
            let expected_ids: Vec<i64> = all_selected_ids.into_iter().take(expected_limit).collect();
            prop_assert_eq!(result_ids, expected_ids);
        });
    }
}
