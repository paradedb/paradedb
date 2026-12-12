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

//! Cluster-ordered quantized vector leaf scan (`VectorClusterScanExec`).
//!
//! Emits candidate documents cluster-by-cluster in best-first centroid order with a conservative
//! quantized upper bound (`__vector_score_upper({table}): Float32`) and packed `doc_address`,
//! deferring full-precision `ExactRows` scoring to an upstream [`VectorScoreExec`] placed above
//! joins and visibility checks.
//!
//! [`VectorScoreExec`]: crate::scan::vector_score_exec::VectorScoreExec

use std::sync::Arc;
use std::time::Duration;

use arrow_array::RecordBatch;
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use datafusion::common::{DataFusionError, Result, ScalarValue, Statistics};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::expressions::{DynamicFilterPhysicalExpr, Literal};
use datafusion::physical_expr::utils::collect_columns;
use datafusion::physical_expr::{
    DynamicFilterTracker, DynamicFilterTracking, EquivalenceProperties, PhysicalExpr,
};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::filter_pushdown::{
    ChildPushdownResult, FilterPushdownPhase, FilterPushdownPropagation,
};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, Count, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet, RecordOutput, Time,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
};
use datafusion_proto::physical_plan::{PhysicalExtensionCodec, PhysicalProtoConverterExtension};
use futures::Stream;
use pgrx::pg_sys;
use tantivy::DocId;
use tantivy::vector::{
    ClusterStep, ExternalFilterMode, MaxScanLevels, ProbeSummary, VectorClusterScannerConfig,
    VectorQuantizedClusterScanner, WarmupTargetRows,
};

use crate::api::{FieldName, HashMap, HashSet};
use crate::index::fast_fields_helper::{FFHelper, WhichFastField};
use crate::index::reader::index::{MultiSegmentSearchResults, SearchIndexReader};
use crate::index::reader::vector_router::{
    ClaimedWork, DsmVectorRouter, LocalVectorRouter, SegmentOwnershipMode, VectorRouter,
};
use crate::index::stats::{PartitionSegments, segments_for_partition};
use crate::postgres::ParallelScanState;
use crate::postgres::customscan::joinscan::VectorScoreUpperColumn;
use crate::postgres::customscan::mpp::{
    MainThread, check_for_interrupts_or_cancel, interrupted, run_on_main_thread,
    try_run_on_main_thread,
};
use crate::postgres::heap::VisibilityChecker;
use crate::scan::batch_scanner::Scanner;
use crate::scan::execution_plan::{
    DynamicFilterMerge, ExecutionState, FilterStepMetrics, IndexScanCore, IndexScanCoreDescriptor,
    PgSearchScanPlan, ReceivedClassification, ScanState, TakenExecutionState, TopKSelectivity,
    UnsafeSendStream, build_filters, declared_partitioning,
};
use crate::scan::pre_filter::{
    InListLinearFallback, PreFilter, PreFilters, ScoreNullability, extract_score_threshold,
};
use crate::scan::vector_metrics::{VectorScanMetrics, collects_vector_metrics};

/// Minimum and maximum warmup chunk target rows before the external threshold `T` arrives.
const MIN_WARMUP_TARGET_ROWS: usize = 64;
const MAX_WARMUP_TARGET_ROWS: usize = 2048;

/// Summary of upstream operators between [`VectorClusterScanExec`] and
/// [`VectorScoreExec`](crate::scan::vector_score_exec::VectorScoreExec), used to decide whether
/// adaptive probing (RateAPS) may run once build-side join dynamic filters have been pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UpstreamFilterShape {
    /// No row-dropping filter above the scan (standalone scan or probe-preserving outer join).
    None,
    /// Only single-column `Inner` / `Semi` equi-joins with no residual `JoinFilter`: if every
    /// build-side dynamic filter is pushed into Tantivy, probe rows survive and RateAPS is sound.
    PushableEquiJoinOnly,
    /// At least one residual `JoinFilter`, non-score `FilterExec`, multi-column equi-join, or
    /// `Anti` join sits above the scan, so post-scan filtering drops rows and RateAPS stays off.
    HasUnpushedFilter,
}

impl UpstreamFilterShape {
    /// Combines this shape with an outer `PushableEquiJoinOnly` hop.
    pub fn with_pushable_equi_join(self) -> Self {
        match self {
            Self::None => Self::PushableEquiJoinOnly,
            Self::PushableEquiJoinOnly | Self::HasUnpushedFilter => self,
        }
    }
}

/// Column positions produced when converting a [`PgSearchScanPlan`] into a
/// [`VectorClusterScanExec`].
#[derive(Debug, Clone, Copy)]
pub struct VectorClusterScanColumns {
    /// Column index of `__vector_score_upper({table})` in `VectorClusterScanExec`'s schema
    /// (same index as `pdb.vector_score({table})` in the original `PgSearchScanPlan`).
    pub upper_score_col_idx: usize,
    /// Column index of `doc_address` in `VectorClusterScanExec`'s schema.
    pub doc_address_col_idx: usize,
    /// Whether `doc_address` was newly appended (so `VectorScoreExec` should drop it after
    /// scoring to preserve the original consumer schema).
    pub appended_doc_address: bool,
}

/// Leaf `ExecutionPlan` for two-pass quantized vector scans.
///
/// Never declares an output ordering (`output_ordering() == None`) and never emits
/// `pdb.vector_score({table})`. Emits `__vector_score_upper({table}): Float32` (non-null) and
/// `doc_address: UInt64` alongside any scan-side join keys and payload columns.
pub struct VectorClusterScanExec {
    pub core: IndexScanCore,
    properties: Arc<PlanProperties>,
    vector_field: FieldName,
    query_vector: Arc<[f32]>,
    upper_score_col_idx: usize,
    topk_fetch: usize,
    upstream_join_selectivity: TopKSelectivity,
    upstream_filter_shape: UpstreamFilterShape,
}

impl Clone for VectorClusterScanExec {
    fn clone(&self) -> Self {
        Self {
            core: self.core.clone(),
            properties: Arc::clone(&self.properties),
            vector_field: self.vector_field.clone(),
            query_vector: Arc::clone(&self.query_vector),
            upper_score_col_idx: self.upper_score_col_idx,
            topk_fetch: self.topk_fetch,
            upstream_join_selectivity: self.upstream_join_selectivity,
            upstream_filter_shape: self.upstream_filter_shape,
        }
    }
}

impl std::fmt::Debug for VectorClusterScanExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorClusterScanExec")
            .field("table_alias", &self.core.table_alias)
            .field("vector_field", &self.vector_field)
            .field("topk_fetch", &self.topk_fetch)
            .finish()
    }
}

impl VectorClusterScanExec {
    /// Converts a leaf [`PgSearchScanPlan`] whose schema contains `pdb.vector_score({table})`
    /// at `score_col_idx` into a [`VectorClusterScanExec`].
    ///
    /// Replaces `WhichFastField::VectorScore` at `score_col_idx` with non-null
    /// `WhichFastField::VectorScoreUpper`, ensures `WhichFastField::DocAddress` is present, and
    /// clears any output ordering on `PlanProperties`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_pg_search_scan(
        scan: &PgSearchScanPlan,
        vector_field: FieldName,
        query_vector: Arc<[f32]>,
        score_col_idx: usize,
        topk_fetch: usize,
        upstream_join_selectivity: TopKSelectivity,
        upstream_filter_shape: UpstreamFilterShape,
    ) -> Result<(Self, VectorClusterScanColumns)> {
        let core = scan.core.clone();
        let upper_name = VectorScoreUpperColumn::new(&core.table_alias).to_string();

        let old_schema = scan.schema();
        if score_col_idx >= old_schema.fields().len() {
            return Err(DataFusionError::Internal(format!(
                "VectorClusterScanExec: score_col_idx {score_col_idx} out of range for schema width {}",
                old_schema.fields().len()
            )));
        }

        let mut fields: Vec<Field> = old_schema
            .fields()
            .iter()
            .map(|f| f.as_ref().clone())
            .collect();
        fields[score_col_idx] = Field::new(&upper_name, DataType::Float32, false);

        // Reuse an existing `DocAddress` fast field if already present; otherwise append one.
        let mut doc_address_col_idx = None;
        let mut appended_doc_address = false;
        {
            let mut state_guard = core
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. } = &mut *state_guard
            {
                run_on_main_thread(|token| {
                    let ss = scan_state.get_mut(token);
                    if let Some(wff) = ss.scanner_config.which_fast_fields.get_mut(score_col_idx) {
                        *wff = WhichFastField::VectorScoreUpper(Some(upper_name.clone()));
                    }
                    if let Some(existing_idx) = ss
                        .scanner_config
                        .which_fast_fields
                        .iter()
                        .position(|wff| matches!(wff, WhichFastField::DocAddress))
                    {
                        doc_address_col_idx = Some(existing_idx);
                    } else {
                        let new_idx = ss.scanner_config.which_fast_fields.len();
                        ss.scanner_config
                            .which_fast_fields
                            .push(WhichFastField::DocAddress);
                        doc_address_col_idx = Some(new_idx);
                        appended_doc_address = true;
                    }
                    ss.ffhelper = Arc::new(FFHelper::with_fields(
                        &ss.reader,
                        &ss.scanner_config.which_fast_fields,
                    ));
                });
            }
        }

        let doc_address_col_idx = match doc_address_col_idx {
            Some(idx) => {
                if appended_doc_address {
                    fields.push(Field::new("doc_address", DataType::UInt64, false));
                }
                idx
            }
            None => {
                // Uninitialized test scan with no live ScanState.
                let idx = fields.len();
                fields.push(Field::new("doc_address", DataType::UInt64, false));
                appended_doc_address = true;
                idx
            }
        };

        let schema = Arc::new(Schema::new(fields));
        let properties = Self::build_properties(&core, schema);
        let exec = Self {
            core,
            properties,
            vector_field,
            query_vector,
            upper_score_col_idx: score_col_idx,
            topk_fetch,
            upstream_join_selectivity,
            upstream_filter_shape,
        };
        Ok((
            exec,
            VectorClusterScanColumns {
                upper_score_col_idx: score_col_idx,
                doc_address_col_idx,
                appended_doc_address,
            },
        ))
    }

    fn build_properties(core: &IndexScanCore, schema: SchemaRef) -> Arc<PlanProperties> {
        let partitioning = if core.assigned_partition.is_some() {
            Partitioning::UnknownPartitioning(1)
        } else {
            declared_partitioning(
                &schema,
                core.global_partition_count,
                core.range_split_points.as_ref(),
            )
        };
        // Intentionally NO output ordering: emitted rows are quantized upper-bound candidates
        // whose final ordering is established after exact scoring in `VectorScoreExec`.
        Arc::new(PlanProperties::new(
            EquivalenceProperties::new(schema),
            partitioning,
            EmissionType::Incremental,
            Boundedness::Bounded,
        ))
    }

    pub fn indexrelid(&self) -> u32 {
        self.core.indexrelid
    }

    pub fn table_alias(&self) -> &str {
        self.core.table_alias()
    }

    pub fn vector_field(&self) -> &FieldName {
        &self.vector_field
    }

    pub fn query_vector(&self) -> &Arc<[f32]> {
        &self.query_vector
    }

    pub fn upper_score_col_idx(&self) -> usize {
        self.upper_score_col_idx
    }

    pub fn source_idx(&self) -> Option<usize> {
        self.core.source_idx()
    }

    pub fn deferred_fields(&self) -> &[crate::scan::late_materialization::DeferredField] {
        self.core.deferred_fields()
    }

    pub fn has_deferred_fields(&self) -> bool {
        self.core.has_deferred_fields()
    }

    pub fn ffhelper(&self) -> Option<Arc<FFHelper>> {
        self.core.ffhelper()
    }

    pub fn deferred_ctid_plan_position(&self) -> Option<usize> {
        self.core.deferred_ctid_plan_position()
    }

    /// Clones this scan's live [`SearchIndexReader`] for wiring into an upstream
    /// [`crate::scan::vector_score_exec::VectorScoreExec`]. Returns `None` if the scan state is uninitialized/consumed.
    pub fn clone_reader(&self) -> Option<SearchIndexReader> {
        let state_guard = self
            .core
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. } => {
                Some(run_on_main_thread(|token| {
                    scan_state.get(token).reader.clone()
                }))
            }
            ExecutionState::Consumed | ExecutionState::Uninitialized => None,
        }
    }

    pub fn repartition(&self, target_partitions: usize) -> Result<Arc<dyn ExecutionPlan>> {
        let (new_core, partitioning) = self.core.repartition_core(
            target_partitions,
            self.properties.eq_properties.schema(),
            "VectorClusterScanExec",
        )?;
        let new_properties = Arc::new(
            PlanProperties::clone(self.properties.as_ref()).with_partitioning(partitioning),
        );
        Ok(Arc::new(Self {
            core: new_core,
            properties: new_properties,
            vector_field: self.vector_field.clone(),
            query_vector: Arc::clone(&self.query_vector),
            upper_score_col_idx: self.upper_score_col_idx,
            topk_fetch: self.topk_fetch,
            upstream_join_selectivity: self.upstream_join_selectivity,
            upstream_filter_shape: self.upstream_filter_shape,
        }))
    }

    pub fn with_assigned_partition(&self, assigned: usize) -> Arc<Self> {
        self.assign_partition(assigned, None)
            .expect("assignment without a received classification cannot be rejected")
    }

    pub fn assign_partition(
        &self,
        assigned: usize,
        classified: Option<ReceivedClassification>,
    ) -> Result<Arc<Self>> {
        let variant_core =
            self.core
                .assign_partition_core(assigned, classified, "VectorClusterScanExec")?;
        let new_properties = Arc::new(
            PlanProperties::clone(self.properties.as_ref())
                .with_partitioning(Partitioning::UnknownPartitioning(1)),
        );
        Ok(Arc::new(Self {
            core: variant_core,
            properties: new_properties,
            vector_field: self.vector_field.clone(),
            query_vector: Arc::clone(&self.query_vector),
            upper_score_col_idx: self.upper_score_col_idx,
            topk_fetch: self.topk_fetch,
            upstream_join_selectivity: self.upstream_join_selectivity,
            upstream_filter_shape: self.upstream_filter_shape,
        }))
    }

    /// # Safety
    /// `ps` must point to initialized scan DSM that outlives this plan and its streams.
    pub unsafe fn set_parallel_state(&self, ps: *mut ParallelScanState) {
        unsafe { self.core.set_parallel_state_core(ps, true) };
    }

    pub fn with_deferred_placement(
        &self,
        fetch_at_scan: &[String],
        eager: &[String],
    ) -> Result<Arc<Self>> {
        let old_schema = self.properties.eq_properties.schema();
        let (core, new_schema) =
            self.core
                .with_deferred_placement_core(old_schema, fetch_at_scan, eager)?;
        let properties = match new_schema {
            Some(schema) => Self::build_properties(&core, schema),
            None => Arc::clone(&self.properties),
        };
        Ok(Arc::new(Self {
            core,
            properties,
            vector_field: self.vector_field.clone(),
            query_vector: Arc::clone(&self.query_vector),
            upper_score_col_idx: self.upper_score_col_idx,
            topk_fetch: self.topk_fetch,
            upstream_join_selectivity: self.upstream_join_selectivity,
            upstream_filter_shape: self.upstream_filter_shape,
        }))
    }

    pub fn encode_for_dispatch(
        &self,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Vec<u8>> {
        let schema = self.properties.eq_properties.schema();
        let core = self.core.encode_core_for_dispatch(
            schema,
            codec,
            proto_converter,
            "VectorClusterScan",
        )?;
        let descriptor = VectorClusterScanDispatchDescriptor {
            core,
            vector_field: self.vector_field.clone(),
            query_vector: self.query_vector.to_vec(),
            upper_score_col_idx: self.upper_score_col_idx,
            topk_fetch: self.topk_fetch,
            upstream_join_selectivity: self.upstream_join_selectivity,
            upstream_filter_shape: self.upstream_filter_shape,
        };
        serde_json::to_vec(&descriptor).map_err(|e| {
            DataFusionError::Internal(format!("VectorClusterScan dispatch: serialize: {e}"))
        })
    }

    pub fn decode_for_dispatch(
        buf: &[u8],
        parallel_state: Option<*mut ParallelScanState>,
        expr_context: Option<*mut pg_sys::ExprContext>,
        ctx: &TaskContext,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let descriptor: VectorClusterScanDispatchDescriptor =
            serde_json::from_slice(buf).map_err(|e| {
                DataFusionError::Internal(format!("VectorClusterScan dispatch: deserialize: {e}"))
            })?;
        let decoded = IndexScanCore::decode_core_for_dispatch(
            descriptor.core,
            parallel_state,
            expr_context,
            ctx,
            codec,
            proto_converter,
            "VectorClusterScan",
        )?;
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(decoded.schema),
            decoded.partitioning,
            EmissionType::Incremental,
            Boundedness::Bounded,
        ));
        let plan = Self {
            core: decoded.core,
            properties,
            vector_field: descriptor.vector_field,
            query_vector: Arc::from(descriptor.query_vector),
            upper_score_col_idx: descriptor.upper_score_col_idx,
            topk_fetch: descriptor.topk_fetch,
            upstream_join_selectivity: descriptor.upstream_join_selectivity,
            upstream_filter_shape: descriptor.upstream_filter_shape,
        };
        let final_plan = if let Some(assigned) = decoded.assigned_partition {
            plan.assign_partition(assigned, decoded.classified)?
        } else {
            Arc::new(plan)
        };
        Ok(final_plan)
    }

    fn execute_inner(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        #[cfg(debug_assertions)]
        try_run_on_main_thread(|_token| {
            if crate::gucs::mpp_test_panic_in_worker()
                && crate::postgres::customscan::mpp::is_parallel_worker()
            {
                pgrx::error!("artificial panic to test worker error propagation");
            }
            Ok(())
        })?;

        let Some(taken) = self.core.take_for_execute(
            partition,
            self.properties.output_partitioning().partition_count(),
            "VectorClusterScanExec",
        )?
        else {
            let schema = self.properties.eq_properties.schema().clone();
            return Ok(Box::pin(unsafe {
                UnsafeSendStream::new(futures::stream::empty(), schema)
            }));
        };

        let schema = self.properties.eq_properties.schema().clone();
        let has_dynamic_filters = !self.core.dynamic_filters.is_empty();
        let rows_scanned = has_dynamic_filters.then(|| {
            MetricBuilder::new(&self.core.metrics).counter("rows_scanned", taken.target_partition)
        });
        let rows_pruned = has_dynamic_filters.then(|| {
            MetricBuilder::new(&self.core.metrics).counter("rows_pruned", taken.target_partition)
        });
        let baseline_metrics = BaselineMetrics::new(&self.core.metrics, taken.target_partition);
        let plan_metrics = self.core.metrics.clone();
        let vector_metrics = collects_vector_metrics(context.session_config())
            .then(|| VectorScanMetrics::new(&self.core.metrics, taken.target_partition));
        let dynamic_filters = self.core.dynamic_filters.clone();
        let scan_fetched_fields: Vec<String> = self
            .core
            .deferred_fields
            .iter()
            .filter(|d| d.fetch_at_scan)
            .map(|d| d.name.clone())
            .collect();
        let assigned_partition_segments = self.core.partition_segments.clone();
        let remote_df_enabled = context
            .session_config()
            .options()
            .extensions
            .get::<datafusion_distributed::DistributedConfig>()
            .is_some_and(|dc| dc.remote_dynamic_filters)
            && context
                .session_config()
                .options()
                .optimizer
                .enable_dynamic_filter_pushdown;
        let build_filter_wait_policy = if remote_df_enabled {
            BuildFilterWaitPolicy::AwaitNonScoreDynamicFilters
        } else {
            BuildFilterWaitPolicy::Immediate
        };

        let stream_ctx = ClusterScanStreamContext {
            taken,
            vector_field: self.vector_field.clone(),
            query_vector: Arc::clone(&self.query_vector),
            upper_score_col_idx: self.upper_score_col_idx,
            topk_fetch: self.topk_fetch,
            upstream_join_selectivity: self.upstream_join_selectivity,
            upstream_filter_shape: self.upstream_filter_shape,
            schema: schema.clone(),
            dynamic_filters,
            scan_fetched_fields,
            assigned_partition_segments,
            plan_metrics,
            baseline_metrics,
            vector_metrics,
            rows_scanned,
            rows_pruned,
            vector_filtered: !self.core.resolved_query.is_match_all(),
            build_filter_wait_policy,
        };

        let stream = build_cluster_scan_stream(stream_ctx);
        let send_stream = unsafe { UnsafeSendStream::new(stream, schema) };
        Ok(Box::pin(send_stream))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct VectorClusterScanDispatchDescriptor {
    core: IndexScanCoreDescriptor,
    vector_field: FieldName,
    query_vector: Vec<f32>,
    upper_score_col_idx: usize,
    topk_fetch: usize,
    upstream_join_selectivity: TopKSelectivity,
    upstream_filter_shape: UpstreamFilterShape,
}

impl DisplayAs for VectorClusterScanExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.core.format_display_prefix("VectorClusterScan", f)?;
        write!(f, ", field={}, topk={}", self.vector_field, self.topk_fetch)?;
        self.core
            .format_display_suffix(self.properties.eq_properties.schema(), f)
    }
}

impl ExecutionPlan for VectorClusterScanExec {
    fn name(&self) -> &str {
        "VectorClusterScan"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn partition_statistics(&self, partition: Option<usize>) -> Result<Arc<Statistics>> {
        self.core.partition_statistics_core(
            self.properties.output_partitioning().partition_count(),
            self.properties.eq_properties.schema(),
            partition,
        )
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![]
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(
            &Arc<dyn PhysicalExpr>,
        ) -> Result<datafusion::common::tree_node::TreeNodeRecursion>,
    ) -> Result<datafusion::common::tree_node::TreeNodeRecursion> {
        datafusion::physical_plan::apply_expression_roots(&self.core.dynamic_filters, f)
    }

    fn with_new_children(
        self: Arc<Self>,
        _children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    fn reset_state(self: Arc<Self>) -> Result<Arc<dyn ExecutionPlan>> {
        let mut cloned = (*self).clone();
        cloned.core.metrics = ExecutionPlanMetricsSet::new();
        Ok(Arc::new(cloned))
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

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.core.metrics.clone_inner())
    }

    fn handle_child_pushdown_result(
        &self,
        phase: FilterPushdownPhase,
        child_pushdown_result: ChildPushdownResult,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        match self.core.merge_dynamic_filters(
            phase,
            &child_pushdown_result,
            "VectorClusterScanExec",
        )? {
            DynamicFilterMerge::Changed { new_core, filters } => {
                let new_plan = Arc::new(Self {
                    core: *new_core,
                    properties: Arc::clone(&self.properties),
                    vector_field: self.vector_field.clone(),
                    query_vector: Arc::clone(&self.query_vector),
                    upper_score_col_idx: self.upper_score_col_idx,
                    topk_fetch: self.topk_fetch,
                    upstream_join_selectivity: self.upstream_join_selectivity,
                    upstream_filter_shape: self.upstream_filter_shape,
                });
                Ok(
                    FilterPushdownPropagation::with_parent_pushdown_result(filters)
                        .with_updated_node(new_plan as Arc<dyn ExecutionPlan>),
                )
            }
            DynamicFilterMerge::Unchanged { filters } => Ok(
                FilterPushdownPropagation::with_parent_pushdown_result(filters),
            ),
            DynamicFilterMerge::NoDynamic => {
                Ok(FilterPushdownPropagation::if_all(child_pushdown_result))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildFilterWaitPolicy {
    /// Await completion of non-score dynamic filters (upstream `HashJoinExec` build filters)
    /// before initializing Tantivy pushdown and cluster routing so Stage 1 scans behind a
    /// `NetworkShuffleExec` observe merged remote build filters (e.g. `InList` unions, range
    /// bounds, or `lit(false)` for empty builds). Score-threshold dynamic filters referencing
    /// `upper_score_col_idx` are never awaited.
    AwaitNonScoreDynamicFilters,
    /// Initialize immediately on first `poll_next` (local execution where same-stage
    /// `HashJoinExec` completes its build side before polling probe).
    Immediate,
}

struct ClusterScanStreamContext {
    taken: TakenExecutionState,
    vector_field: FieldName,
    query_vector: Arc<[f32]>,
    upper_score_col_idx: usize,
    topk_fetch: usize,
    upstream_join_selectivity: TopKSelectivity,
    upstream_filter_shape: UpstreamFilterShape,
    schema: SchemaRef,
    dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    scan_fetched_fields: Vec<String>,
    assigned_partition_segments: Option<PartitionSegments>,
    plan_metrics: ExecutionPlanMetricsSet,
    baseline_metrics: BaselineMetrics,
    vector_metrics: Option<VectorScanMetrics>,
    rows_scanned: Option<Count>,
    rows_pruned: Option<Count>,
    vector_filtered: bool,
    build_filter_wait_policy: BuildFilterWaitPolicy,
}

/// Collects all [`DynamicFilterPhysicalExpr`] nodes in `dynamic_filters` that do NOT reference
/// `upper_score_col_idx` (i.e. build-side join dynamic filters, excluding `VectorScoreExec`'s
/// streaming `upper_threshold_filter`).
fn collect_non_score_dynamic_filters(
    dynamic_filters: &[Arc<dyn PhysicalExpr>],
    upper_score_col_idx: usize,
) -> Vec<Arc<DynamicFilterPhysicalExpr>> {
    let mut out = Vec::new();
    for root in dynamic_filters {
        if collect_columns(root)
            .iter()
            .any(|c| c.index() == upper_score_col_idx)
        {
            continue;
        }
        let _ = root.apply(|node| {
            let expr: Arc<dyn PhysicalExpr> = Arc::clone(node);
            if let Ok(df) = Arc::downcast::<DynamicFilterPhysicalExpr>(expr) {
                out.push(df);
            }
            Ok(TreeNodeRecursion::Continue)
        });
    }
    out
}

/// Checks whether any installed dynamic filter has resolved to `lit(false)` (e.g. an empty
/// hash-join build side), meaning the probe scan can terminate immediately without routing.
fn has_false_dynamic_filter(dynamic_filters: &[Arc<dyn PhysicalExpr>]) -> bool {
    for df in dynamic_filters {
        let resolved = df
            .downcast_ref::<DynamicFilterPhysicalExpr>()
            .and_then(|d| d.current().ok());
        let expr = resolved.as_ref().unwrap_or(df);
        if let Some(lit) = expr.downcast_ref::<Literal>()
            && matches!(lit.value(), ScalarValue::Boolean(Some(false)))
        {
            return true;
        }
    }
    false
}

/// Returns `true` when any build-side join dynamic filter remains unpushed (not rewritten to
/// `lit(true)` or `lit(false)` by `try_dynamic_filter_pushdown`).
fn has_unpushed_completed_dynamic_filter(dynamic_filters: &[Arc<dyn PhysicalExpr>]) -> bool {
    use datafusion::physical_plan::expressions::InListExpr;
    use datafusion::physical_plan::joins::HashTableLookupExpr;

    for df in dynamic_filters {
        match DynamicFilterTracking::classify(df) {
            DynamicFilterTracking::AllComplete => {
                let resolved = df
                    .downcast_ref::<DynamicFilterPhysicalExpr>()
                    .and_then(|d| d.current().ok());
                let expr = resolved.as_ref().unwrap_or(df);
                if let Some(lit) = expr.downcast_ref::<Literal>()
                    && matches!(lit.value(), ScalarValue::Boolean(Some(true | false)))
                {
                    continue;
                }
                return true;
            }
            DynamicFilterTracking::Static => {
                if df
                    .exists(|node| Ok(node.is::<InListExpr>() || node.is::<HashTableLookupExpr>()))
                    .unwrap_or(false)
                {
                    return true;
                }
            }
            DynamicFilterTracking::Watching(_) => {}
        }
    }
    false
}

/// Row-count bounds for coalescing small per-cluster batches before materializing.
///
/// Individual routed IVF clusters at low-to-medium join selectivity often yield only a few rows.
/// Coalescing consecutive clusters from the same segment up to
/// `topk_fetch.clamp(MIN_COALESCE_BATCH_ROWS, MAX_COALESCE_BATCH_ROWS)` rows keeps Top-K
/// threshold feedback responsive while giving downstream operators (`VisibilityFilterExec`,
/// `VectorScoreExec`, and `SortExec(TopK)`) larger, `DocId`-sorted batches.
const MIN_COALESCE_BATCH_ROWS: usize = 16;
const MAX_COALESCE_BATCH_ROWS: usize = 256;

struct PendingSegmentBatch {
    segment_ordinal: tantivy::SegmentOrdinal,
    doc_ids: Vec<DocId>,
    uppers: Vec<f32>,
    /// Set once more than one cluster batch has been appended, requiring an ascending `DocId`
    /// sort (and dedup keeping the tightest upper bound) before materialization so fast-field and
    /// full-precision reads stay sequential.
    needs_sort: bool,
}

impl PendingSegmentBatch {
    fn into_quantized_batch(mut self) -> tantivy::vector::QuantizedClusterBatch {
        if self.needs_sort && self.doc_ids.len() > 1 {
            let mut pairs: Vec<(DocId, f32)> = self.doc_ids.into_iter().zip(self.uppers).collect();
            pairs.sort_unstable_by_key(|&(doc_id, _)| doc_id);
            let mut doc_ids = Vec::with_capacity(pairs.len());
            let mut uppers = Vec::with_capacity(pairs.len());
            for (doc_id, upper) in pairs {
                if doc_ids.last() == Some(&doc_id) {
                    if let Some(prev) = uppers.last_mut()
                        && upper > *prev
                    {
                        *prev = upper;
                    }
                } else {
                    doc_ids.push(doc_id);
                    uppers.push(upper);
                }
            }
            self.doc_ids = doc_ids;
            self.uppers = uppers;
        }
        tantivy::vector::QuantizedClusterBatch {
            segment_ordinal: self.segment_ordinal,
            doc_ids: self.doc_ids,
            uppers: self.uppers,
        }
    }
}

struct PendingClusterBatches {
    target_rows: usize,
    segments: Vec<PendingSegmentBatch>,
}

impl PendingClusterBatches {
    fn new(topk_fetch: usize) -> Self {
        Self {
            target_rows: topk_fetch.clamp(MIN_COALESCE_BATCH_ROWS, MAX_COALESCE_BATCH_ROWS),
            segments: Vec::new(),
        }
    }

    fn total_rows(&self) -> usize {
        self.segments.iter().map(|s| s.doc_ids.len()).sum()
    }

    fn push(&mut self, batch: tantivy::vector::QuantizedClusterBatch) {
        if batch.doc_ids.is_empty() {
            return;
        }
        if let Some(entry) = self
            .segments
            .iter_mut()
            .find(|s| s.segment_ordinal == batch.segment_ordinal)
        {
            entry.needs_sort = true;
            entry.doc_ids.extend_from_slice(&batch.doc_ids);
            entry.uppers.extend_from_slice(&batch.uppers);
        } else {
            self.segments.push(PendingSegmentBatch {
                segment_ordinal: batch.segment_ordinal,
                doc_ids: batch.doc_ids,
                uppers: batch.uppers,
                needs_sort: false,
            });
        }
    }

    fn prune_below(&mut self, threshold: f32) {
        self.segments.retain_mut(|seg| {
            let mut write = 0usize;
            for read in 0..seg.doc_ids.len() {
                if seg.uppers[read] > threshold {
                    if write != read {
                        seg.doc_ids[write] = seg.doc_ids[read];
                        seg.uppers[write] = seg.uppers[read];
                    }
                    write += 1;
                }
            }
            seg.doc_ids.truncate(write);
            seg.uppers.truncate(write);
            !seg.doc_ids.is_empty()
        });
    }

    fn take_largest(&mut self) -> Option<tantivy::vector::QuantizedClusterBatch> {
        let idx = self
            .segments
            .iter()
            .enumerate()
            .max_by_key(|(_, seg)| seg.doc_ids.len())
            .map(|(idx, _)| idx)?;
        Some(self.segments.swap_remove(idx).into_quantized_batch())
    }

    /// Returns a coalesced batch once either a single segment reaches `target_rows` or the total
    /// buffered rows across interleaved segments hits the flush ceiling (`target_rows` during
    /// warmup before `T` is established, `2 * target_rows` once `T` is active).
    fn take_ready(&mut self, in_warmup: bool) -> Option<tantivy::vector::QuantizedClusterBatch> {
        if let Some(idx) = self
            .segments
            .iter()
            .position(|seg| seg.doc_ids.len() >= self.target_rows)
        {
            return Some(self.segments.swap_remove(idx).into_quantized_batch());
        }
        let multi_seg_limit = if in_warmup {
            self.target_rows
        } else {
            self.target_rows.saturating_mul(2)
        };
        if self.total_rows() >= multi_seg_limit {
            return self.take_largest();
        }
        None
    }
}

enum RuntimePhase {
    Running,
    /// Drain buffered cluster batches so downstream `SortExec(TopK)` can observe all epoch hits
    /// and update `T` before deciding whether to widen `epoch`.
    DrainingForEpoch {
        epoch: u32,
        can_widen: bool,
    },
    /// Drain remaining buffered cluster batches before finalizing metrics and ending the stream.
    DrainingToFinish,
    Done,
}

/// Mutable main-thread state driving a [`VectorClusterScanExec`] stream.
struct ClusterScanRuntime {
    reader: SearchIndexReader,
    scanner: Scanner,
    ffhelper: Arc<FFHelper>,
    visibility: Box<VisibilityChecker>,
    filter_weight: Arc<dyn tantivy::query::Weight>,
    segments_by_ord: HashMap<tantivy::SegmentOrdinal, tantivy::vector::VectorSegment>,
    router: Box<dyn VectorRouter>,
    shared_work: Option<Arc<dyn tantivy::vector::SharedVectorWork>>,
    quantized_scanner: Option<VectorQuantizedClusterScanner<f32>>,
    pending_batches: PendingClusterBatches,
    match_fraction_hint: f64,
    upper_score_col_idx: usize,
    schema: SchemaRef,
    dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    filter_trackers: Option<Vec<DynamicFilterTracker>>,
    pre_filters: Vec<PreFilter>,
    score_threshold: Option<tantivy::Score>,
    filter_metrics: FilterStepMetrics,
    plan_metrics: ExecutionPlanMetricsSet,
    target_partition: usize,
    rows_scanned: Option<Count>,
    rows_pruned: Option<Count>,
    vector_metrics: Option<VectorScanMetrics>,
    routing_time: Time,
    routing_wait_time: Time,
    routing_widens: Count,
    clusters_routed: Count,
    warmup_chunks: Count,
    metrics_published: bool,
    phase: RuntimePhase,
}

impl ClusterScanRuntime {
    fn init(
        ctx: ClusterScanStreamContext,
        token: crate::postgres::customscan::mpp::MainThreadToken,
    ) -> Result<Option<Self>> {
        let ClusterScanStreamContext {
            mut taken,
            vector_field,
            query_vector,
            upper_score_col_idx,
            topk_fetch,
            upstream_join_selectivity,
            upstream_filter_shape,
            schema,
            mut dynamic_filters,
            scan_fetched_fields,
            assigned_partition_segments,
            plan_metrics,
            baseline_metrics: _,
            vector_metrics,
            rows_scanned,
            rows_pruned,
            vector_filtered,
            build_filter_wait_policy: _,
        } = ctx;

        // Short-circuit empty build side before touching DSM routing or opening vector segments.
        if has_false_dynamic_filter(&dynamic_filters) {
            return Ok(None);
        }

        let ScanState {
            source_idx,
            planner_estimated_rows: _,
            scanner_config,
            ffhelper,
            visibility,
            mut reader,
        } = taken.scan_state.take(token).expect("ScanState present");

        let parallel_state = taken.parallel_state.map(|p| *p.get(token));
        let target_partition = taken.target_partition;

        // Push eligible build-side InList / HashTableLookupExpr dynamic filters into Tantivy.
        let pre_push_reader = (!dynamic_filters.is_empty()).then(|| reader.clone());
        let filter_metrics = FilterStepMetrics::init(
            &mut reader,
            &schema,
            &mut dynamic_filters,
            InListLinearFallback::PushToIndex,
        );
        let any_pushed = filter_metrics.any_pushed();

        // Re-check `lit(false)` in case pushdown observed an empty filter.
        if has_false_dynamic_filter(&dynamic_filters) {
            return Ok(None);
        }

        // Plan/re-plan `VectorFilterStrategy` with the post-pushdown weight.
        let (estimated_matches, base_match_fraction) = {
            let base_reader = pre_push_reader.as_ref().unwrap_or(&reader);
            let matches = if any_pushed {
                (base_reader.estimate_vector_matches() * upstream_join_selectivity.0).ceil()
                    as usize
            } else {
                reader.estimate_vector_matches().ceil() as usize
            };
            (matches, base_reader.estimate_vector_match_fraction())
        };
        let planned_strategy = reader
            .plan_vector_filter_with_matches(&vector_field, estimated_matches)
            .map_err(|e| DataFusionError::External(e.into()))?;
        reader.vector_filter_strategy = Some(planned_strategy);

        if let Some(ref vm) = vector_metrics
            && (vector_filtered || any_pushed)
        {
            vm.publish_filtering(crate::index::reader::vector::VectorFilterPlan::Planned(
                planned_strategy,
            ));
        }

        // Validate vector format headers once before touching storage.
        reader
            .validate_vector_segments()
            .map_err(|e| DataFusionError::External(e.into()))?;

        let field = reader
            .vector_field(&vector_field)
            .map_err(|e| DataFusionError::External(e.into()))?;
        let prepared_query = reader
            .prepare_vector_query(&vector_field, query_vector.to_vec())
            .map_err(|e| DataFusionError::External(e.into()))?;
        let all_segments = reader.vector_segments_for_field(field);
        if all_segments.is_empty() {
            return Ok(None);
        }

        // Determine partition-allowed segments and optional range filter query.
        let (allowed_segments, partition_bounds, constrained_segments) =
            if let Some(ref range_boundaries) = taken.range_boundaries {
                let partition_segments = assigned_partition_segments.unwrap_or_else(|| {
                    segments_for_partition(&reader, range_boundaries, target_partition)
                });
                let mut allowed = HashSet::default();
                let mut constrained = HashSet::default();
                for seg_id in partition_segments.included.iter() {
                    if let Some((ord, _)) = reader
                        .searcher()
                        .segment_readers()
                        .iter()
                        .enumerate()
                        .find(|(_, sr)| sr.segment_id() == *seg_id)
                    {
                        allowed.insert(ord as tantivy::SegmentOrdinal);
                    }
                }
                for seg_id in partition_segments.partially_included.iter() {
                    constrained.insert(*seg_id);
                    if let Some((ord, _)) = reader
                        .searcher()
                        .segment_readers()
                        .iter()
                        .enumerate()
                        .find(|(_, sr)| sr.segment_id() == *seg_id)
                    {
                        allowed.insert(ord as tantivy::SegmentOrdinal);
                    }
                }
                (
                    Some(allowed),
                    Some(range_boundaries.partition_bounds(target_partition)),
                    constrained,
                )
            } else {
                (None, None, HashSet::default())
            };

        let filter_weight =
            reader.vector_filter_weight(partition_bounds.as_ref(), constrained_segments);

        // Compute match_fraction_hint for initial router K sizing (matching `lazy_sort.rs`).
        let match_fraction_hint = match planned_strategy {
            tantivy::vector::VectorFilterStrategy::Post {
                stage: tantivy::vector::PostFilterStage::AfterQuantizedScoring,
                ..
            } => 1.0,
            _ if any_pushed => (base_match_fraction * upstream_join_selectivity.0).clamp(0.0, 1.0),
            _ => base_match_fraction.clamp(0.0, 1.0),
        };

        let budget = reader.vector_search_budget(&vector_field);
        let probe_params = reader.vector_probe_params();

        // Build `VectorRouter`: use `DsmVectorRouter` when parallel_state has a routing DSA
        // handle, falling back to `LocalVectorRouter` for serial execution.
        let (router, shared_work): (
            Box<dyn VectorRouter>,
            Option<Arc<dyn tantivy::vector::SharedVectorWork>>,
        ) = match parallel_state.filter(|ps| unsafe { (*(*ps)).vector_routing_dsa_handle() != 0 }) {
            Some(ps) => {
                let s_idx = source_idx.unwrap_or(0);
                let ownership = match allowed_segments {
                    Some(allowed) => SegmentOwnershipMode::Partitioned(allowed),
                    None => {
                        let participant_id =
                            unsafe { (*ps).vector_routing_next_participant_id(s_idx) };
                        SegmentOwnershipMode::DynamicClaim { participant_id }
                    }
                };
                let dsm_router = unsafe {
                    DsmVectorRouter::new(
                        ps,
                        s_idx,
                        ownership,
                        field,
                        query_vector.to_vec(),
                        probe_params.clone(),
                        budget,
                        all_segments.clone(),
                    )
                }
                .map_err(|e| DataFusionError::External(e.into()))?;
                let work = unsafe { crate::index::reader::vector::shared_vector_work(ps, s_idx) };
                (Box::new(dsm_router), Some(work))
            }
            None => {
                let local_segments = match allowed_segments {
                    Some(allowed) => all_segments
                        .iter()
                        .filter(|s| allowed.contains(&s.ordinal))
                        .cloned()
                        .collect(),
                    None => all_segments.clone(),
                };
                let local_router = LocalVectorRouter::new(
                    field,
                    query_vector.to_vec(),
                    probe_params.clone(),
                    budget,
                    local_segments,
                )
                .map_err(|e| DataFusionError::External(e.into()))?;
                (Box::new(local_router), None)
            }
        };

        // Size warmup chunks from Top-K fetch scaled by upstream join selectivity.
        let scaled_warmup = ((topk_fetch.max(1) as f64)
            / upstream_join_selectivity.0.clamp(0.05, 1.0))
        .ceil() as usize;
        let warmup_target =
            WarmupTargetRows(scaled_warmup.clamp(MIN_WARMUP_TARGET_ROWS, MAX_WARMUP_TARGET_ROWS));

        // Only disable RateAPS when an unpushed filter or join sits above this scan. When every
        // upstream join is a pushable single-column equi-join and dynamic filter pushdown pushed
        // all build-side keys into Tantivy, probe survival is ~100% and RateAPS is sound.
        let unpushed_above = match upstream_filter_shape {
            UpstreamFilterShape::HasUnpushedFilter => true,
            UpstreamFilterShape::PushableEquiJoinOnly => {
                !any_pushed || has_unpushed_completed_dynamic_filter(&dynamic_filters)
            }
            UpstreamFilterShape::None => has_unpushed_completed_dynamic_filter(&dynamic_filters),
        };
        let external_filter = if unpushed_above {
            ExternalFilterMode::SelectivePostFilter
        } else {
            ExternalFilterMode::None
        };

        let scanner_cfg = VectorClusterScannerConfig {
            probe_params,
            max_scan_levels: MaxScanLevels(crate::gucs::vector_max_scan_levels()),
            warmup_target,
            external_filter,
        };
        let quantized_scanner = VectorQuantizedClusterScanner::new(
            field,
            prepared_query,
            budget,
            scanner_cfg,
            shared_work.clone(),
        )
        .map_err(|e| DataFusionError::External(Box::new(e)))?;

        let mut scanner = Scanner::new(
            MultiSegmentSearchResults::empty(reader.searcher().clone()),
            scanner_config.batch_size_hint,
            scanner_config.which_fast_fields,
            scanner_config.heap_relid,
        );
        scanner.register_tagged_queries(&scanner_config.scan_mode, &reader, false)?;
        if !scan_fetched_fields.is_empty() {
            scanner.fetch_ordinals_in_scan(&scan_fetched_fields);
        }

        let segments_by_ord = all_segments
            .into_iter()
            .map(|seg| (seg.ordinal, seg))
            .collect();

        let routing_time =
            MetricBuilder::new(&plan_metrics).subset_time("vector_routing_time", target_partition);
        let routing_wait_time = MetricBuilder::new(&plan_metrics)
            .subset_time("vector_routing_wait_time", target_partition);
        let routing_widens =
            MetricBuilder::new(&plan_metrics).counter("vector_routing_widens", target_partition);
        let clusters_routed =
            MetricBuilder::new(&plan_metrics).counter("vector_clusters_routed", target_partition);
        let warmup_chunks =
            MetricBuilder::new(&plan_metrics).counter("vector_warmup_chunks", target_partition);

        Ok(Some(Self {
            reader,
            scanner,
            ffhelper,
            visibility,
            filter_weight,
            segments_by_ord,
            router,
            shared_work,
            quantized_scanner: Some(quantized_scanner),
            pending_batches: PendingClusterBatches::new(topk_fetch),
            match_fraction_hint,
            upper_score_col_idx,
            schema,
            dynamic_filters,
            filter_trackers: None,
            pre_filters: Vec::new(),
            score_threshold: None,
            filter_metrics,
            plan_metrics,
            target_partition,
            rows_scanned,
            rows_pruned,
            vector_metrics,
            routing_time,
            routing_wait_time,
            routing_widens,
            clusters_routed,
            warmup_chunks,
            metrics_published: false,
            phase: RuntimePhase::Running,
        }))
    }

    /// Refreshes non-score `PreFilter`s and the scalar lower-bound `score_threshold` on
    /// `__vector_score_upper` whenever any subscribed dynamic filter has updated.
    fn refresh_dynamic_filters(&mut self) -> Result<()> {
        let should_rebuild = match &mut self.filter_trackers {
            None => {
                let mut trackers = Vec::new();
                for df in &self.dynamic_filters {
                    if let DynamicFilterTracking::Watching(tracker) =
                        DynamicFilterTracking::classify(df)
                    {
                        trackers.push(tracker);
                    }
                }
                self.filter_trackers = Some(trackers);
                true
            }
            Some(trackers) => {
                let mut any_changed = false;
                for tracker in trackers.iter_mut() {
                    if tracker.changed() {
                        any_changed = true;
                    }
                }
                any_changed
            }
        };

        if !should_rebuild {
            return Ok(());
        }

        let (mut filters, _) = build_filters(
            &self.dynamic_filters,
            &self.schema,
            Some(self.upper_score_col_idx),
        )?;
        // Never evaluate `__vector_score_upper` in Arrow pre-filters: `VectorQuantizedClusterScanner`
        // already enforces the monotone lower bound `upper > T` directly during quantized scoring,
        // and filtering out score-referencing pre-filters prevents any non-monotone tie-breaker or
        // upper-bound expression from falsely pruning candidates on `__vector_score_upper`.
        filters.retain(|pf| !pf.required_columns.contains(&self.upper_score_col_idx));
        self.pre_filters = filters;

        let extracted = extract_score_threshold(
            &self.dynamic_filters,
            Some(self.upper_score_col_idx),
            ScoreNullability::NonNull,
        )?;
        // Threshold is monotonically non-decreasing; retain the tightest observed bound.
        if let Some(t) = extracted {
            self.score_threshold = Some(match self.score_threshold {
                Some(prev) => prev.max(t),
                None => t,
            });
        }
        Ok(())
    }

    fn materialize_cluster_batch(
        &mut self,
        batch: tantivy::vector::QuantizedClusterBatch,
    ) -> Result<Option<RecordBatch>> {
        let pre_filters = (!self.pre_filters.is_empty()).then_some(PreFilters {
            filters: &self.pre_filters,
            schema: &self.schema,
        });
        let rb = self.scanner.materialize_segment_batch_with_scores(
            batch.segment_ordinal,
            batch.doc_ids,
            batch.uppers,
            &self.ffhelper,
            &mut self.visibility,
            pre_filters.as_ref(),
            &self.schema,
        )?;
        self.filter_metrics.flush(
            &self.scanner,
            &self.plan_metrics,
            self.target_partition,
            &self.rows_scanned,
            &self.rows_pruned,
            false,
        );
        Ok(rb)
    }

    /// Produces the next non-empty `RecordBatch`, or `Ok(None)` when scanning terminates.
    fn next_batch(&mut self) -> Result<Option<RecordBatch>> {
        loop {
            if check_for_interrupts_or_cancel() {
                return Err(interrupted());
            }

            match self.phase {
                RuntimePhase::Done => return Ok(None),
                RuntimePhase::DrainingToFinish => {
                    self.refresh_dynamic_filters()?;
                    if let Some(t) = self.score_threshold {
                        self.pending_batches.prune_below(t);
                    }
                    if let Some(batch) = self.pending_batches.take_largest() {
                        if let Some(rb) = self.materialize_cluster_batch(batch)? {
                            return Ok(Some(rb));
                        }
                        continue;
                    }
                    self.finish();
                    return Ok(None);
                }
                RuntimePhase::DrainingForEpoch { epoch, can_widen } => {
                    self.refresh_dynamic_filters()?;
                    if let Some(t) = self.score_threshold {
                        self.pending_batches.prune_below(t);
                    }
                    if let Some(batch) = self.pending_batches.take_largest() {
                        if let Some(rb) = self.materialize_cluster_batch(batch)? {
                            return Ok(Some(rb));
                        }
                        continue;
                    }
                    let stopped = self
                        .quantized_scanner
                        .as_ref()
                        .and_then(VectorQuantizedClusterScanner::stopped_reason)
                        .is_some();
                    let work_charged = self.shared_work.as_ref().map_or(0.0, |w| w.charged());
                    if stopped || !can_widen || !self.router.should_widen(work_charged) {
                        self.finish();
                        return Ok(None);
                    }
                    // Observed per-cluster work is projected to underfill the global budget: widen
                    // the global cluster stream into the next epoch.
                    let widened = self
                        .router
                        .widen(epoch, &self.reader)
                        .map_err(|e| DataFusionError::External(e.into()))?;
                    if !widened {
                        self.finish();
                        return Ok(None);
                    }
                    self.phase = RuntimePhase::Running;
                    continue;
                }
                RuntimePhase::Running => {}
            }

            self.refresh_dynamic_filters()?;
            let threshold = self.score_threshold;
            if let Some(t) = threshold {
                self.pending_batches.prune_below(t);
            }

            // 1. Drain any pending multi-chunk cursor (flat segment, located segment, or warmup
            //    IVF cluster chunk) before claiming new work from the router.
            let has_pending = self
                .quantized_scanner
                .as_ref()
                .is_some_and(VectorQuantizedClusterScanner::has_pending_cursor);
            if has_pending {
                let step = {
                    let qscanner = self.quantized_scanner.as_mut().unwrap();
                    let was_warmup = threshold.is_none();
                    let step = qscanner
                        .advance_cursor(
                            self.filter_weight.as_ref(),
                            threshold,
                            |_seg_ord, _docs: &mut Vec<DocId>, _uppers: &mut Vec<f32>| Ok(()),
                        )
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if was_warmup && matches!(step, ClusterStep::Batch(_)) {
                        self.warmup_chunks.add(1);
                    }
                    step
                };
                match step {
                    ClusterStep::Batch(batch) => {
                        let seg_ord = batch.segment_ordinal;
                        self.reader.on_vector_segment_step(seg_ord);
                        self.pending_batches.push(batch);
                        if let Some(ready) = self.pending_batches.take_ready(threshold.is_none())
                            && let Some(rb) = self.materialize_cluster_batch(ready)?
                        {
                            return Ok(Some(rb));
                        }
                        continue;
                    }
                    ClusterStep::Empty => continue,
                    ClusterStep::Stopped(_) => {
                        self.phase = RuntimePhase::DrainingToFinish;
                        continue;
                    }
                }
            }

            // 2. Claim the next work item from the router.
            let work = self
                .router
                .next_work(self.match_fraction_hint, &self.reader)
                .map_err(|e| DataFusionError::External(e.into()))?;

            match work {
                ClaimedWork::FlatSegment { segment_ord } => {
                    let Some(segment) = self.segments_by_ord.get(&segment_ord) else {
                        continue;
                    };
                    self.quantized_scanner
                        .as_mut()
                        .unwrap()
                        .start_flat_segment(segment, self.filter_weight.as_ref())
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    self.reader.on_vector_segment_step(segment_ord);
                }
                ClaimedWork::Cluster {
                    segment_ord,
                    cluster_id,
                    centroid_sim,
                } => {
                    // If routed probing already hit Ceiling or QuantizedRecall, drain buffered
                    // rows and stop (flat segments always precede clusters in epoch 0).
                    if self
                        .quantized_scanner
                        .as_ref()
                        .and_then(VectorQuantizedClusterScanner::stopped_reason)
                        .is_some()
                    {
                        self.phase = RuntimePhase::DrainingToFinish;
                        continue;
                    }
                    let Some(segment) = self.segments_by_ord.get(&segment_ord) else {
                        continue;
                    };
                    let was_warmup = threshold.is_none();
                    let step = self
                        .quantized_scanner
                        .as_mut()
                        .unwrap()
                        .probe_cluster(
                            segment,
                            cluster_id,
                            centroid_sim,
                            self.filter_weight.as_ref(),
                            threshold,
                            |_seg_ord, _docs: &mut Vec<DocId>, _uppers: &mut Vec<f32>| Ok(()),
                        )
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    self.router.record_cluster_probed();
                    self.reader.on_vector_segment_step(segment_ord);
                    match step {
                        ClusterStep::Batch(batch) => {
                            if was_warmup {
                                self.warmup_chunks.add(1);
                            }
                            self.pending_batches.push(batch);
                            if let Some(ready) =
                                self.pending_batches.take_ready(threshold.is_none())
                                && let Some(rb) = self.materialize_cluster_batch(ready)?
                            {
                                return Ok(Some(rb));
                            }
                        }
                        ClusterStep::Empty => continue,
                        ClusterStep::Stopped(_) => {
                            self.phase = RuntimePhase::DrainingToFinish;
                            continue;
                        }
                    }
                }
                ClaimedWork::EpochExhausted { epoch, can_widen } => {
                    self.phase = RuntimePhase::DrainingForEpoch { epoch, can_widen };
                }
            }
        }
    }

    fn finish(&mut self) {
        self.phase = RuntimePhase::Done;
        self.publish_metrics();
    }

    fn publish_metrics(&mut self) {
        if self.metrics_published {
            return;
        }
        self.metrics_published = true;

        self.filter_metrics.flush(
            &self.scanner,
            &self.plan_metrics,
            self.target_partition,
            &self.rows_scanned,
            &self.rows_pruned,
            true,
        );

        let telemetry = self.router.telemetry();
        if telemetry.routing_time > Duration::ZERO {
            self.routing_time.add_duration(telemetry.routing_time);
        }
        if telemetry.wait_time > Duration::ZERO {
            self.routing_wait_time.add_duration(telemetry.wait_time);
        }
        if telemetry.widens > 0 {
            self.routing_widens.add(telemetry.widens);
        }
        if telemetry.clusters_routed > 0 {
            self.clusters_routed.add(telemetry.clusters_routed);
        }

        if let Some(ref vm) = self.vector_metrics {
            let mut summary = ProbeSummary::default();
            for stats in self.router.take_routing_stats() {
                summary.add_routing_stats(&stats);
            }
            if let Some(qscanner) = self.quantized_scanner.take() {
                for (_, _, stats) in qscanner.finish() {
                    summary.add(&stats);
                }
            }
            vm.publish(&summary);
        } else {
            self.quantized_scanner.take();
        }
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because `publish_metrics()` only updates
// in-memory DataFusion metric counters and drops pure-Rust scanner state without calling Postgres
// FFI, and must flush metrics even when a stream is dropped early (e.g. by `LIMIT`).
impl Drop for ClusterScanRuntime {
    fn drop(&mut self) {
        self.publish_metrics();
    }
}

fn build_cluster_scan_stream(
    ctx: ClusterScanStreamContext,
) -> impl Stream<Item = Result<RecordBatch>> {
    let baseline_metrics = ctx.baseline_metrics.clone();
    let mut runtime: MainThread<Option<ClusterScanRuntime>> = MainThread::new(None);
    let mut ctx_opt = Some(ctx);

    async_stream::try_stream! {
        // Initialize lazily on the first poll_next so upstream HashJoinExec build sides have
        // completed and published their dynamic filters before we push filters and route.
        // Under remote MPP dynamic filtering (e.g. `PartitionMode::Partitioned` behind
        // `NetworkShuffleExec`), wait for non-score build dynamic filters to complete before
        // initializing; score-threshold dynamic filters (`upper_score_col_idx`) are never awaited.
        if let Some(ctx) = ctx_opt.take() {
            if ctx.build_filter_wait_policy == BuildFilterWaitPolicy::AwaitNonScoreDynamicFilters {
                let pending = collect_non_score_dynamic_filters(
                    &ctx.dynamic_filters,
                    ctx.upper_score_col_idx,
                );
                for df in pending {
                    while !df.is_complete() {
                        if check_for_interrupts_or_cancel() {
                            Err(interrupted())?;
                        }
                        tokio::select! {
                            _ = df.wait_complete() => {}
                            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                        }
                    }
                }
            }
            let initialized = try_run_on_main_thread(|token| {
                let _timer = baseline_metrics.elapsed_compute().timer();
                ClusterScanRuntime::init(ctx, token)
            })?;
            match initialized {
                Some(rt) => run_on_main_thread(|token| {
                    *runtime.get_mut(token) = Some(rt);
                }),
                None => {
                    baseline_metrics.done();
                    return;
                }
            }
        }

        loop {
            if check_for_interrupts_or_cancel() {
                Err(interrupted())?;
            }
            let batch_opt = try_run_on_main_thread(|token| {
                let _timer = baseline_metrics.elapsed_compute().timer();
                let rt = runtime.get_mut(token).as_mut().expect("runtime initialized");
                rt.next_batch()
            })?;

            match batch_opt {
                Some(rb) => {
                    yield rb.record_output(&baseline_metrics);
                }
                None => break,
            }
        }

        baseline_metrics.done();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tantivy::vector::QuantizedClusterBatch;

    fn batch(seg: u32, docs: &[u32], uppers: &[f32]) -> QuantizedClusterBatch {
        QuantizedClusterBatch {
            segment_ordinal: seg,
            doc_ids: docs.to_vec(),
            uppers: uppers.to_vec(),
        }
    }

    #[test]
    fn pending_cluster_batches_coalesces_sorts_dedups_and_prunes() {
        let mut pending = PendingClusterBatches::new(10);
        assert_eq!(pending.target_rows, MIN_COALESCE_BATCH_ROWS);

        // Push two small out-of-order clusters from seg 0 with a duplicate doc_id (5).
        pending.push(batch(0, &[10, 20, 30, 5], &[0.5, 0.2, 0.8, 0.4]));
        assert!(pending.take_ready(false).is_none());
        pending.push(batch(0, &[1, 5, 15], &[0.9, 0.7, 0.1]));
        // Still below 16 rows for seg 0; prune_below(0.3) drops doc 20 (0.2) and doc 15 (0.1).
        pending.prune_below(0.3);
        let flushed = pending.take_largest().expect("seg 0 batch present");
        assert_eq!(flushed.segment_ordinal, 0);
        assert_eq!(flushed.doc_ids, vec![1, 5, 10, 30]);
        assert_eq!(flushed.uppers, vec![0.9, 0.7, 0.5, 0.8]);
        assert!(pending.take_largest().is_none());

        // Warmup flushes interleaved multi-segment batches once total rows hit target_rows (16),
        // while steady state waits until 2 * target_rows (32) unless one segment hits 16.
        pending.push(batch(0, &(0..10).collect::<Vec<_>>(), &[1.0; 10]));
        pending.push(batch(1, &(0..8).collect::<Vec<_>>(), &[1.0; 8]));
        assert!(pending.take_ready(false).is_none());
        let warmup_flush = pending
            .take_ready(true)
            .expect("warmup flushes at 18 >= 16");
        assert_eq!(warmup_flush.segment_ordinal, 0);
        assert_eq!(warmup_flush.doc_ids.len(), 10);
        assert_eq!(pending.take_largest().unwrap().segment_ordinal, 1);
    }

    #[test]
    fn collect_non_score_dynamic_filters_excludes_upper_score_threshold() {
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, lit};

        let join_col: Arc<dyn PhysicalExpr> = Arc::new(Column::new("post_id", 0));
        let score_col: Arc<dyn PhysicalExpr> = Arc::new(Column::new("__vector_score_upper(c)", 1));

        let build_df = Arc::new(DynamicFilterPhysicalExpr::new(
            vec![Arc::clone(&join_col)],
            lit(true),
        ));
        let score_df = Arc::new(DynamicFilterPhysicalExpr::new(
            vec![Arc::clone(&score_col)],
            lit(true),
        ));
        let composite_with_score: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::clone(&build_df) as Arc<dyn PhysicalExpr>,
            Operator::And,
            Arc::clone(&score_df) as Arc<dyn PhysicalExpr>,
        ));

        let collected = collect_non_score_dynamic_filters(
            &[
                Arc::clone(&build_df) as Arc<dyn PhysicalExpr>,
                Arc::clone(&score_df) as Arc<dyn PhysicalExpr>,
                composite_with_score,
            ],
            1,
        );
        assert_eq!(collected.len(), 1);
        assert!(Arc::ptr_eq(&collected[0], &build_df));
    }
}
