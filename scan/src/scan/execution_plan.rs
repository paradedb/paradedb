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
#![allow(clippy::missing_safety_doc, rustdoc::broken_intra_doc_links)]

//! DataFusion `ExecutionPlan` implementations for scanning `pg_search` indexes.
//!
//! See the [JoinScan README](../../postgres/customscan/joinscan/README.md) for
//! how `PgSearchScanPlan` integrates with the JoinScan physical plan and
//! dynamic filters.
//!
//! This module provides the `PgSearchScanPlan`, which scans `pg_search` index segments as a
//! single lazily-claimed partition: segments are claimed dynamically from `ParallelScanState`
//! in parallel execution, or chained end-to-end when serial.

use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};

use crate::index::reader::vector::{SharedVectorRouting, VectorRoutingResults};
use crate::scan::vector_metrics::{VectorScanMetrics, collects_vector_metrics};
use arrow_array::RecordBatch;
use arrow_schema::{DataType, Schema, SchemaRef};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use datafusion::common::stats::{ColumnStatistics, Precision};
use datafusion::common::{DataFusionError, Result, Statistics};
use datafusion::execution::{RecordBatchStream, SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::{
    DynamicFilterTracker, DynamicFilterTracking, EquivalenceProperties, LexOrdering, PhysicalExpr,
};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::expressions::DynamicFilterPhysicalExpr;
use datafusion::physical_plan::filter_pushdown::{
    ChildPushdownResult, FilterPushdownPhase, FilterPushdownPropagation, PushedDown,
};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, Count, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet, RecordOutput,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
};
use datafusion_distributed::{
    DesiredTaskCountEvent, DesiredTaskCountEventResponse, FloatGaugeMetricExt, MaxFloatGaugeMetric,
    NetworkBoundaryExt, ScaleUpLeafNodeEvent, ScaleUpLeafNodeEventResponse,
};
use datafusion_proto::physical_plan::{
    PhysicalExtensionCodec, PhysicalPlanDecodeContext, PhysicalProtoConverterExtension,
};
use futures::Stream;
use pgrx::pg_sys;
use tantivy::index::SegmentId;
use tantivy::vector::{Nulls, VectorFilterStrategy};
use tantivy::{Score, SegmentOrdinal};

use crate::api::{HashMap, HashSet, OrderByFeature, OrderByInfo};
use crate::index::fast_fields_helper::FFHelper;
use crate::index::fast_fields_helper::{FieldDelivery, WhichFastField};
use crate::index::mvcc::{MvccSatisfies, SegmentView, SegmentViewEntry};
use crate::index::reader::index::{SearchIndexReader, SegmentPruningEstimate, VectorRouting};
use crate::index::stats::{PartitionSegments, segments_for_partition};
use crate::postgres::ParallelScanState;
use crate::postgres::customscan::explain::ExplainFormat;
use crate::postgres::customscan::mpp::interrupt::check_for_cancel;
use crate::postgres::customscan::mpp::{run_on_main_thread, try_run_on_main_thread};
use crate::postgres::customscan::parallel::segment_view;
use crate::postgres::heap::{
    CoordinatorVisibilityMap, RemoteHeapVisibilityCallback, RemoteVisibilityCounters,
    TopKRetryState, VisibilityChecker,
};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::ExprContextGuard;
use crate::query::SearchQueryInput;
use crate::scan::Scanner;
use crate::scan::deferred_encode::is_deferred_field;
use crate::scan::deferred_lookup::{RelationOpenMode, decoded_data_type};
use crate::scan::dynamic_segment_pruner::DynamicSegmentPruner;
use crate::scan::filter_passthrough_exec::FilterPassthroughExec;
use crate::scan::late_materialization::DeferredField;
use crate::scan::lazy_sort::build_lazy_sort_stream;
pub use crate::scan::lazy_sort::{
    LazyParallelMode, LazySortConfig, LazySortTelemetry, LazySortTelemetryState, TopKSelectivity,
};
use crate::scan::pre_filter::{
    DynamicFilterPushdownEligibility, DynamicFilterPushdownOutcome, DynamicFilterStrategySinks,
    InListLinearFallback, PreFilter, classify_dynamic_filter_pushdown, collect_filters,
    try_dynamic_filter_pushdown,
};
use crate::scan::range_partitioning::{
    RangePartitioning, RangeSplitPoints, RangeSplitPointsDataFusionExt,
};
use crate::scan::rank_join_rule::RankJoinDeclineReason;

/// Ingredients needed to construct a Scanner for deferred search.
#[derive(Clone)]
pub struct ScannerConfig {
    pub which_fast_fields: Vec<WhichFastField>,
    pub heap_relid: u32,
    pub batch_size_hint: Option<usize>,
    /// `need_scores` the index reader was opened with. Carried so a leader-dispatched worker
    /// re-opens its reader with the same scoring behavior (the reader itself can't travel).
    pub score_needed: bool,
    /// Mode of the scan (e.g. Standard vs Tagged with optional lifted local query).
    pub scan_mode: crate::scan::ScanMode,
}

/// State for a scan partition.
///
/// Uses `Arc<FFHelper>` so the same FFHelper can be shared across multiple partitions.
///
/// Lazily claims segments from `ParallelScanState`. `source_idx = Some(i)` claims from source
/// `i`'s pool for MPP sources; `None` uses the single-counter `checkout_segment_for_source(0)`
/// for basescan and non-MPP parallel joins.
#[derive(Clone)]
pub struct ScanState {
    pub source_idx: Option<usize>,
    pub planner_estimated_rows: u64,
    pub scanner_config: ScannerConfig,
    pub ffhelper: Arc<FFHelper>,
    pub visibility: Box<VisibilityChecker>,
    pub reader: SearchIndexReader,
}

/// Execution state for a single `PgSearchScanPlan`.
///
/// Under distributed execution, a task-specialized variant exposes one local partition.
/// Its `assigned_partition` maps that local partition back to the global partition whose
/// state and range bounds it must consume exactly once.
/// `SessionConfig` extension enabling remote TCP MPP leaf specialization in
/// [`pg_search_scan_scale_up_leaf_node`].
#[derive(Clone, Debug, Default)]
pub struct RemotePlanConfig {
    /// Number of configured remote worker endpoints.
    pub remote_worker_count: usize,
}

/// How a remote-eligible `PgSearchScanPlan` checks MVCC visibility on a remote TCP worker.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RemoteScanVisibility {
    /// Skip heap/VM visibility checks (`VisibilityChecker::disabled_no_heap`): all assigned
    /// segments are proven all-visible, `visibility => 'raw'`, or visibility is deferred to
    /// `VisibilityFilterExec` (`defer_visibility == true`).
    Skip,
    /// Perform remote VM-only filtering using the coordinator-captured [`CoordinatorVisibilityMap`]
    /// and resolve dirty-block CTIDs via `CoordinatorVisibilityService` RPCs (`VisibilityChecker::remote`).
    CoordinatorVm(CoordinatorVisibilityMap),
}

/// Placement decision for a `PgSearchScanPlan` task variant under remote TCP MPP.
#[derive(Clone, Debug, Default)]
pub enum RemotePlacement {
    /// Local DSM MPP or serial scan (remote TCP mode inactive).
    #[default]
    Unset,
    /// Task variant must run on the coordinator (`worker-0` via `LocalWorkerContext`).
    CoordinatorOnly,
    /// Task variant may run on any remote TCP worker without local heap access.
    RemoteEligible {
        /// Leading immutable-only prefix of the coordinator's `SegmentView`, preserving
        /// canonical `SegmentOrdinal`s `0..k`.
        segment_view: Vec<SegmentViewEntry>,
        /// Visibility strategy for the assigned segments on the remote worker.
        visibility: RemoteScanVisibility,
    },
}

/// How [`PgSearchScanPlan::decode_for_dispatch`] opens relations and resolves MVCC views.
#[derive(Clone)]
pub enum ScanDecodeMode<'a> {
    /// Local DSM parallel worker (or serial/standalone decode when `parallel_state` is `None`).
    LocalDsm {
        parallel_state: Option<*mut ParallelScanState>,
        expr_context: Option<*mut pg_sys::ExprContext>,
    },
    /// Coordinator `worker-0` in remote TCP mode: opens locally with full segment views
    /// (including mutable segments) and the coordinator's real heap/snapshot.
    CoordinatorLocal {
        index_segment_views: &'a [SegmentView],
        expr_context: Option<*mut pg_sys::ExprContext>,
    },
    /// Persistent remote TCP worker: acquires `AccessShareLock` on the index relation, uses
    /// `MvccSatisfies::RemoteWorker` over the wire-carried immutable view, and checks dirty
    /// blocks via `visibility_callback` when `RemoteScanVisibility::CoordinatorVm` is set.
    RemoteWorker {
        visibility_callback: Arc<dyn RemoteHeapVisibilityCallback>,
    },
}

/// Lazily registers and increments `remote_vis_rpc_calls`, `remote_vis_rpc_blocks`,
/// `remote_vis_rpc_ctids`, and `remote_vis_cache_hits` counters only when non-zero so clean scans
/// emit no extra EXPLAIN lines.
#[derive(Default)]
pub(crate) struct RemoteVisMetricFlusher {
    flushed: RemoteVisibilityCounters,
    rpc_calls: Option<Count>,
    rpc_blocks: Option<Count>,
    rpc_ctids: Option<Count>,
    cache_hits: Option<Count>,
}

impl RemoteVisMetricFlusher {
    pub(crate) fn flush(
        &mut self,
        metrics: &ExecutionPlanMetricsSet,
        partition: usize,
        current: RemoteVisibilityCounters,
    ) {
        let d_calls = current.rpc_calls.saturating_sub(self.flushed.rpc_calls);
        if d_calls > 0 {
            self.rpc_calls
                .get_or_insert_with(|| {
                    MetricBuilder::new(metrics).counter("remote_vis_rpc_calls", partition)
                })
                .add(d_calls);
            self.flushed.rpc_calls = current.rpc_calls;
        }
        let d_blocks = current.rpc_blocks.saturating_sub(self.flushed.rpc_blocks);
        if d_blocks > 0 {
            self.rpc_blocks
                .get_or_insert_with(|| {
                    MetricBuilder::new(metrics).counter("remote_vis_rpc_blocks", partition)
                })
                .add(d_blocks);
            self.flushed.rpc_blocks = current.rpc_blocks;
        }
        let d_ctids = current.rpc_ctids.saturating_sub(self.flushed.rpc_ctids);
        if d_ctids > 0 {
            self.rpc_ctids
                .get_or_insert_with(|| {
                    MetricBuilder::new(metrics).counter("remote_vis_rpc_ctids", partition)
                })
                .add(d_ctids);
            self.flushed.rpc_ctids = current.rpc_ctids;
        }
        let d_hits = current.cache_hits.saturating_sub(self.flushed.cache_hits);
        if d_hits > 0 {
            self.cache_hits
                .get_or_insert_with(|| {
                    MetricBuilder::new(metrics).counter("remote_vis_cache_hits", partition)
                })
                .add(d_hits);
            self.flushed.cache_hits = current.cache_hits;
        }
    }
}

#[derive(Default, Clone)]
pub enum ExecutionState {
    /// In Shared mode, we optionally load-balance via ParallelScanState.
    /// The state is consumed at most once by this plan or one of its task variants.
    Shared {
        is_parallel: bool,
        parallel_state: Option<
            crate::postgres::customscan::mpp::MainThread<*mut crate::postgres::ParallelScanState>,
        >,
        scan_state: Box<crate::postgres::customscan::mpp::MainThread<ScanState>>,
    },
    /// In RangePartitioned mode, we static-partition using RangePartitioning.
    /// A task variant maps its sole local partition to one range before consuming the state.
    RangePartitioned {
        range_boundaries: RangePartitioning,
        scan_state: Box<crate::postgres::customscan::mpp::MainThread<ScanState>>,
    },
    /// Static disjoint segment assignment for remote TCP MPP tasks (no DSM `ParallelScanState`).
    AssignedSegments {
        segments: Vec<SegmentId>,
        scan_state: Box<crate::postgres::customscan::mpp::MainThread<ScanState>>,
    },
    /// The state has been consumed by a call to execute().
    Consumed,
    /// Uninitialized placeholder state.
    #[default]
    Uninitialized,
}

/// A DataFusion `ExecutionPlan` for scanning `pg_search` index segments.
///
/// Before task specialization, this plan's `output_partitioning` declares the planner-selected
/// global partition count. Each specialized variant then exposes one local partition while
/// retaining the global partition count and its `assigned_partition`, so local `execute(0)`
/// consumes exactly the assigned slice of the workload.
pub struct PgSearchScanPlan {
    /// State consumed exactly once by this plan or one of its task-specialized clones.
    ///
    /// Wrapped in a `Mutex` to allow taking ownership of the scanner during `execute()`, with
    /// inner Postgres/Tantivy fields wrapped in `MainThread` to satisfy `ExecutionPlan`'s
    /// `Send + Sync` bounds (`MainThread::clone`, `MainThread::drop`, and token-gated
    /// `run_on_main_thread` access route all inner operations to the backend's main thread).
    state: Mutex<ExecutionState>,
    /// Estimated row count, computed once at construction.
    /// Stored separately so `partition_statistics` is deterministic, even after
    /// the state has been consumed.
    planner_estimated_rows: u64,
    /// Candidate and pruned segment counts from this plan's static execution-time proof.
    /// Seeded from the reader when already cached and computed on demand for EXPLAIN.
    /// The reader still retains the full manifest/DSM view; this is an estimate and never
    /// a segment-identity authority.
    segment_pruning: OnceLock<SegmentPruningEstimate>,
    /// Number of partitions in the scan before task specialization. A specialized variant's
    /// `output_partitioning` is always one, so this count is serialized separately and used to
    /// rebuild the original range boundaries when the variant is decoded on its worker.
    global_partition_count: usize,
    properties: Arc<PlanProperties>,
    resolved_query: Arc<SearchQueryInput>,
    /// Dynamic filters pushed down from parent operators (e.g. Top K threshold
    /// from SortExec, join-key bounds from HashJoinExec). Each batch produced
    /// by the scanner is filtered against all of these expressions so that rows
    /// which cannot contribute to the final result are pruned early.
    dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    /// Metrics for EXPLAIN ANALYZE.
    metrics: ExecutionPlanMetricsSet,
    deferred_fields: Vec<DeferredField>,
    /// String columns the placement rule handed back to the scan to decode, kept for EXPLAIN
    /// so the decision is visible where it was made.
    eager_fields: Vec<String>,
    /// Shared FFHelper for deferred lookup and deferred visibility.
    ///
    /// A scan may participate in late materialization, deferred visibility, or both.
    /// Callers decide whether they should use it by checking the deferred metadata,
    /// and cloning the Arc is cheap.
    ffhelper: Option<Arc<FFHelper>>,
    pub indexrelid: u32,
    pub table_alias: String,
    /// The JoinScan source identity when visibility is deferred.
    deferred_ctid_plan_position: Option<usize>,
    range_split_points: Option<RangeSplitPoints>,
    /// Global partition selected for a task-specialized variant. When present, this plan
    /// exposes one local partition and maps `execute(0)` back to this global partition.
    pub assigned_partition: Option<usize>,
    pub partition_segments: Option<PartitionSegments>,
    pub scan_mode: crate::scan::ScanMode,
    /// Optional iterative Top-K windowing configuration.
    lazy_sort: Option<LazySortConfig>,
    topk_retry_state: Option<TopKRetryState>,
    /// Remote TCP MPP placement metadata populated by `pg_search_scan_scale_up_leaf_node`.
    remote_placement: RemotePlacement,
    /// Whether every segment in this scan is immutable and proven all-visible (for M0 remote bypass).
    all_segments_remote_eligible: bool,
    /// Whether this scan's segment view contains any mutable segments.
    has_mutable_segments: bool,
    /// Fallback ExprContext guard created during dispatch decode when heap filters are present
    /// but no external ExprContext was supplied through the codec. Kept alive on the plan so
    /// the underlying ExprContext remains valid across execution.
    _expr_context_guard:
        Option<Arc<crate::postgres::customscan::mpp::MainThread<ExprContextGuard>>>,
}

impl Clone for PgSearchScanPlan {
    fn clone(&self) -> Self {
        let state_guard = self.state.lock().unwrap();
        let new_state = state_guard.clone();
        Self {
            state: Mutex::new(new_state),
            planner_estimated_rows: self.planner_estimated_rows,
            segment_pruning: self.segment_pruning.clone(),
            global_partition_count: self.global_partition_count,
            properties: Arc::clone(&self.properties),
            resolved_query: self.resolved_query.clone(),
            dynamic_filters: self.dynamic_filters.clone(),
            metrics: self.metrics.clone(),
            deferred_fields: self.deferred_fields.clone(),
            eager_fields: self.eager_fields.clone(),
            ffhelper: self.ffhelper.clone(),
            indexrelid: self.indexrelid,
            table_alias: self.table_alias.clone(),
            deferred_ctid_plan_position: self.deferred_ctid_plan_position,
            range_split_points: self.range_split_points.clone(),
            assigned_partition: self.assigned_partition,
            partition_segments: self.partition_segments.clone(),
            scan_mode: self.scan_mode.clone(),
            lazy_sort: self.lazy_sort.clone(),
            topk_retry_state: self.topk_retry_state.clone(),
            remote_placement: self.remote_placement.clone(),
            all_segments_remote_eligible: self.all_segments_remote_eligible,
            has_mutable_segments: self.has_mutable_segments,
            _expr_context_guard: self._expr_context_guard.clone(),
        }
    }
}

impl std::fmt::Debug for PgSearchScanPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgSearchScanPlan")
            .field("properties", &self.properties)
            .finish()
    }
}

impl PgSearchScanPlan {
    /// Creates a new PgSearchScanPlan with pre-opened segments.
    ///
    /// # Arguments
    ///
    /// * `state` - The pre-opened scan state (or None for tests)
    /// * `schema` - Arrow schema for the output
    /// * `resolved_query` - The filter-combined, param-solved query the readers were opened
    ///   with. Used for EXPLAIN and shipped on dispatch.
    /// * `partition_count` - Planner-selected number of global partitions. Non-range scans cap
    ///   this at their segment count; range scans may expose more partitions than segments.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        state: Option<ScanState>,
        schema: SchemaRef,
        resolved_query: Arc<SearchQueryInput>,
        deferred_fields: Vec<DeferredField>,
        ffhelper: Option<Arc<FFHelper>>,
        indexrelid: u32,
        deferred_ctid_plan_position: Option<usize>,
        partition_count: usize,
        parallel_state: Option<*mut crate::postgres::ParallelScanState>,
        range_split_points: Option<RangeSplitPoints>,
    ) -> Self {
        let needs_ffhelper = !deferred_fields.is_empty() || deferred_ctid_plan_position.is_some();
        if needs_ffhelper && ffhelper.is_none() {
            panic!("deferred lookup/visibility requires an FFHelper, but ffhelper is None");
        }
        // The split points seat only so many partitions; a task past them would be empty.
        let partition_count = range_split_points
            .as_ref()
            .map_or(partition_count, |points| {
                points.partitions_for(partition_count)
            });
        // Output partitioning tells datafusion-distributed how many tasks this leaf can naturally split into.
        // If state is None, execute() will return an EmptyStream for this single partition.
        let range_boundaries = range_split_points
            .as_ref()
            .map(|s| s.build(partition_count));
        let partitioning =
            declared_partitioning(&schema, partition_count, range_split_points.as_ref());
        let eq_properties = build_equivalence_properties(schema, None);

        let properties = Arc::new(PlanProperties::new(
            eq_properties,
            partitioning,
            EmissionType::Incremental,
            Boundedness::Bounded,
        ));

        let planner_estimated_rows = state
            .as_ref()
            .map(|s| s.planner_estimated_rows)
            .unwrap_or(0);
        let segment_pruning = state
            .as_ref()
            .and_then(|s| s.reader.cached_segment_pruning_estimate());

        if range_split_points.is_none()
            && let Some(pruning) = segment_pruning
        {
            // A partition count exceeding the segment count indicates a bug in
            // pg_search_scan_desired_task_count, which should cap the tasks
            // to the segment count when range partitioning is off.
            assert!(
                partition_count <= pruning.candidate_segments.max(1),
                "partition_count {} exceeds segment_count {}",
                partition_count,
                pruning.candidate_segments
            );
        }

        let scan_mode = state
            .as_ref()
            .map(|s| s.scanner_config.scan_mode.clone())
            .unwrap_or_else(|| crate::scan::ScanMode::standard(resolved_query.clone()));

        let exec_state = match state {
            Some(s) => {
                if let Some(boundaries) = range_boundaries {
                    ExecutionState::RangePartitioned {
                        range_boundaries: boundaries,
                        scan_state: Box::new(crate::postgres::customscan::mpp::MainThread::new(s)),
                    }
                } else {
                    ExecutionState::Shared {
                        is_parallel: parallel_state.is_some(),
                        parallel_state: parallel_state
                            .map(crate::postgres::customscan::mpp::MainThread::new),
                        scan_state: Box::new(crate::postgres::customscan::mpp::MainThread::new(s)),
                    }
                }
            }
            None => ExecutionState::Uninitialized,
        };

        Self {
            state: Mutex::new(exec_state),
            planner_estimated_rows,
            segment_pruning: segment_pruning.map(OnceLock::from).unwrap_or_default(),
            global_partition_count: partition_count,
            properties,
            resolved_query,
            dynamic_filters: Vec::new(),
            metrics: ExecutionPlanMetricsSet::new(),
            deferred_fields,
            eager_fields: Vec::new(),
            ffhelper,
            indexrelid,
            table_alias: String::new(),
            deferred_ctid_plan_position,
            range_split_points,
            assigned_partition: None,
            partition_segments: None,
            scan_mode,
            lazy_sort: None,
            topk_retry_state: None,
            remote_placement: RemotePlacement::Unset,
            all_segments_remote_eligible: false,
            has_mutable_segments: false,
            _expr_context_guard: None,
        }
    }

    pub fn with_table_alias(mut self, table_alias: impl Into<String>) -> Self {
        self.table_alias = table_alias.into();
        self
    }

    /// Seeds `lazy_sort` with a vector distance `ORDER BY` pushed down to this scan.
    /// `RankJoinRule` later populates `ordering`, secondary tie-breakers, and `initial_window`.
    pub fn with_vector_order_by(mut self, vector_order_by: Option<OrderByInfo>) -> Self {
        if let Some(order_by) = vector_order_by {
            // Only the field: a parameter's query vector is resolved at execution, after a plain
            // EXPLAIN has built this plan.
            let OrderByFeature::VectorDistance { name: field, .. } = &order_by.feature else {
                panic!("vector ordering must reference a vector field");
            };
            run_on_main_thread(|token| {
                let mut state = self.state.lock().unwrap();
                let scan_state = match &mut *state {
                    ExecutionState::Shared { scan_state, .. }
                    | ExecutionState::RangePartitioned { scan_state, .. }
                    | ExecutionState::AssignedSegments { scan_state, .. } => {
                        scan_state.get_mut(token)
                    }
                    ExecutionState::Consumed | ExecutionState::Uninitialized => return,
                };
                let reader = &mut scan_state.reader;
                reader.vector_filter_strategy = Some(
                    reader
                        .plan_vector_filter(field)
                        .expect("vector filter planning should succeed"),
                );
            });
            self.lazy_sort = Some(LazySortConfig {
                orderby_info: Some(vec![order_by]),
                ordering: None,
                initial_window: 0.0,
                unpushed_join_selectivity: TopKSelectivity::ALL,
                parallel_mode: LazyParallelMode::Unpartitioned,
                telemetry: None,
            });
        }
        self
    }

    pub fn vector_order_by(&self) -> Option<&OrderByInfo> {
        self.lazy_sort
            .as_ref()?
            .orderby_info
            .as_deref()?
            .first()
            .filter(|ob| ob.is_vector_distance())
    }

    /// Visibility feedback shared with this scan's ranked stream.
    pub fn topk_retry_state(&self) -> Option<TopKRetryState> {
        self.topk_retry_state.clone()
    }

    /// Configures this scan to execute iterative, expanding-window Top-K pulls via
    /// `SearchIndexReader::search_top_k_in_segments` (or range-filtered variants when
    /// range-partitioned) instead of streaming segment-by-segment.
    pub fn with_lazy_sort(mut self, lazy_sort: LazySortConfig) -> Self {
        let schema = self.properties.eq_properties.schema().clone();
        if self.range_split_points.is_none()
            && lazy_sort.parallel_mode == LazyParallelMode::Unpartitioned
        {
            let mut state_guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let ExecutionState::Shared { parallel_state, .. } = &mut *state_guard {
                *parallel_state = None;
            }
        }
        if lazy_sort.orderby_info.is_some() && lazy_sort.initial_window > 0.0 {
            self.topk_retry_state
                .get_or_insert_with(TopKRetryState::default);
        }
        self.lazy_sort = Some(lazy_sort);
        self.rebuild_properties_with_schema(schema);
        self
    }

    /// Collapses a range-partitioned or multi-partition scan to a single `Shared` partition
    /// (`UnknownPartitioning(1)`). Used when a rank join cannot be co-partitioned in a single
    /// stage and therefore falls back to `PartitionMode::CollectLeft`
    /// (TODO: <https://github.com/paradedb/paradedb/issues/5559>,
    /// <https://github.com/paradedb/paradedb/issues/7242>).
    pub fn into_single_shared_partition(mut self) -> Self {
        self.global_partition_count = 1;
        self.range_split_points = None;
        self.assigned_partition = None;
        self.partition_segments = None;
        {
            let mut state_guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let new_state =
                match std::mem::replace(&mut *state_guard, ExecutionState::Uninitialized) {
                    ExecutionState::RangePartitioned { scan_state, .. }
                    | ExecutionState::Shared { scan_state, .. }
                    | ExecutionState::AssignedSegments { scan_state, .. } => {
                        ExecutionState::Shared {
                            is_parallel: false,
                            parallel_state: None,
                            scan_state,
                        }
                    }
                    other => other,
                };
            *state_guard = new_state;
        }
        let schema = self.properties.eq_properties.schema().clone();
        self.rebuild_properties_with_schema(schema);
        self
    }

    pub fn lazy_sort(&self) -> Option<&LazySortConfig> {
        self.lazy_sort.as_ref()
    }

    /// Returns a new copy of this plan resized to support exactly `target_partitions`.
    ///
    /// This allows distributed task specialization (`on_task_specialization_event`) to override
    /// the natural partition count of this plan when limited cluster resources prevent executing
    /// the original quantity.
    ///
    /// - For `Shared` mode, simply modifies the exposed metadata.
    /// - For `RangePartitioned` mode, it asks the internal `range_split_points` to
    ///   down-sample the partitioning bounds so the new partition count has roughly
    ///   uniformly distributed boundaries. The count never exceeds what the points seat.
    pub fn repartition(&self, target_partitions: usize) -> Result<Arc<dyn ExecutionPlan>> {
        if self.assigned_partition.is_some() {
            return Err(DataFusionError::Internal(
                "Cannot repartition a task-specialized PgSearchScanPlan".into(),
            ));
        }
        let target_partitions = self
            .range_split_points
            .as_ref()
            .map_or(target_partitions, |points| {
                points.partitions_for(target_partitions)
            });

        let new_state = {
            let state_guard = self.state.lock().unwrap();
            match &*state_guard {
                ExecutionState::Shared {
                    is_parallel,
                    parallel_state,
                    scan_state,
                } => ExecutionState::Shared {
                    is_parallel: *is_parallel,
                    parallel_state: parallel_state.clone(),
                    scan_state: scan_state.clone(),
                },
                ExecutionState::RangePartitioned { scan_state, .. } => {
                    ExecutionState::RangePartitioned {
                        range_boundaries: self
                            .range_split_points
                            .as_ref()
                            .unwrap()
                            .build(target_partitions),
                        scan_state: scan_state.clone(),
                    }
                }
                ExecutionState::AssignedSegments {
                    segments,
                    scan_state,
                } => ExecutionState::AssignedSegments {
                    segments: segments.clone(),
                    scan_state: scan_state.clone(),
                },
                ExecutionState::Uninitialized => ExecutionState::Uninitialized,
                ExecutionState::Consumed => {
                    return Err(DataFusionError::Internal(
                        "Cannot repartition a consumed PgSearchScanPlan".to_string(),
                    ));
                }
            }
        };

        let partitioning = declared_partitioning(
            self.properties.eq_properties.schema(),
            target_partitions,
            self.range_split_points.as_ref(),
        );
        let new_properties = Arc::new(
            PlanProperties::clone(self.properties.as_ref()).with_partitioning(partitioning),
        );

        Ok(self.with_overrides(
            new_state,
            new_properties,
            self.dynamic_filters.clone(),
            target_partitions,
        ))
    }

    fn with_overrides(
        &self,
        state: ExecutionState,
        properties: Arc<PlanProperties>,
        dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
        global_partition_count: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(state),
            planner_estimated_rows: self.planner_estimated_rows,
            segment_pruning: self.segment_pruning.clone(),
            global_partition_count,
            properties,
            resolved_query: self.resolved_query.clone(),
            dynamic_filters,
            metrics: self.metrics.clone(),
            deferred_fields: self.deferred_fields.clone(),
            eager_fields: self.eager_fields.clone(),
            ffhelper: self.ffhelper.clone(),
            indexrelid: self.indexrelid,
            table_alias: self.table_alias.clone(),
            deferred_ctid_plan_position: self.deferred_ctid_plan_position,
            range_split_points: self.range_split_points.clone(),
            assigned_partition: self.assigned_partition,
            partition_segments: self.partition_segments.clone(),
            scan_mode: self.scan_mode.clone(),
            lazy_sort: self.lazy_sort.clone(),
            topk_retry_state: self.topk_retry_state.clone(),
            remote_placement: self.remote_placement.clone(),
            all_segments_remote_eligible: self.all_segments_remote_eligible,
            has_mutable_segments: self.has_mutable_segments,
            _expr_context_guard: self._expr_context_guard.clone(),
        })
    }

    /// Returns a variant of this plan with its [`RemotePlacement`] set explicitly (used by unit
    /// tests verifying task routing and stage eligibility).
    pub fn with_remote_placement(mut self, remote_placement: RemotePlacement) -> Self {
        self.remote_placement = remote_placement;
        self
    }

    /// Returns a variant of this plan configured to execute assigned partition `assigned`.
    ///
    /// The variant declares `Partitioning::UnknownPartitioning(1)` so DataFusion treats
    /// it as a single-partition plan, while `assigned_partition` records which partition's
    /// workload (range bounds or parallel state assignment) this variant executes.
    pub fn with_assigned_partition(&self, assigned: usize) -> Arc<Self> {
        self.assign_partition(assigned, None)
            .expect("assignment without a received classification cannot be rejected")
    }

    /// Like [`Self::with_assigned_partition`], but reuses a received classification when it
    /// names exactly this reader's segment view; see [`ReceivedClassification`] for what a
    /// mismatch means.
    pub fn assign_partition(
        &self,
        assigned: usize,
        classified: Option<ReceivedClassification>,
    ) -> Result<Arc<Self>> {
        assert!(
            self.assigned_partition.is_none(),
            "PgSearchScanPlan is already task-specialized"
        );
        assert!(
            assigned < self.global_partition_count,
            "assigned partition {assigned} is outside global partition count {}",
            self.global_partition_count
        );
        let mut variant = self.clone();
        variant.assigned_partition = Some(assigned);
        if let ExecutionState::Shared { is_parallel, .. } = variant.state.get_mut().unwrap() {
            *is_parallel = true;
        }
        let new_properties = Arc::new(
            PlanProperties::clone(variant.properties.as_ref())
                .with_partitioning(Partitioning::UnknownPartitioning(1)),
        );
        variant.properties = new_properties;
        if let Some(ref range_split_points) = self.range_split_points {
            let boundaries = range_split_points.build(self.global_partition_count);
            let state = self.state.lock().unwrap();
            if let ExecutionState::RangePartitioned { scan_state, .. } = &*state {
                let partition_segments = crate::postgres::customscan::mpp::try_run_on_main_thread(
                    |token| -> Result<PartitionSegments> {
                        let reader = &scan_state.get(token).reader;
                        match classified {
                            Some(
                                ReceivedClassification::SharedView(segments)
                                | ReceivedClassification::Snapshot(segments),
                            ) if segments.covers_view(reader) => Ok(segments),
                            Some(ReceivedClassification::SharedView(_)) => {
                                Err(DataFusionError::Internal(
                                    "PgSearchScan dispatch: partition classification does not match \
                                     the worker's segment view"
                                        .into(),
                                ))
                            }
                            _ => Ok(segments_for_partition(reader, &boundaries, assigned)),
                        }
                    },
                )?;
                variant.partition_segments = Some(partition_segments);
            }
        }
        Ok(Arc::new(variant))
    }

    /// Returns a task-specialized variant with a static disjoint segment list for remote TCP MPP.
    fn with_assigned_segments(
        &self,
        assigned: usize,
        segments: Vec<SegmentId>,
        remote_placement: RemotePlacement,
        all_segments_remote_eligible: bool,
        has_mutable_segments: bool,
    ) -> Arc<Self> {
        assert!(
            self.assigned_partition.is_none(),
            "PgSearchScanPlan is already task-specialized"
        );
        let mut variant = self.clone();
        variant.assigned_partition = Some(assigned);
        variant.remote_placement = remote_placement;
        variant.all_segments_remote_eligible = all_segments_remote_eligible;
        variant.has_mutable_segments = has_mutable_segments;
        let state = variant.state.get_mut().unwrap();
        let scan_state = match std::mem::replace(state, ExecutionState::Uninitialized) {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::AssignedSegments { scan_state, .. } => scan_state,
            other => {
                *state = other;
                panic!("with_assigned_segments requires ExecutionState::Shared");
            }
        };
        *state = ExecutionState::AssignedSegments {
            segments,
            scan_state,
        };
        variant.properties = Arc::new(
            PlanProperties::clone(variant.properties.as_ref())
                .with_partitioning(Partitioning::UnknownPartitioning(1)),
        );
        Arc::new(variant)
    }

    /// True when this scan variant must execute on the coordinator (`worker-0`).
    pub fn requires_coordinator(&self) -> bool {
        !matches!(
            self.remote_placement,
            RemotePlacement::RemoteEligible { .. }
        )
    }

    pub fn remote_placement(&self) -> &RemotePlacement {
        &self.remote_placement
    }

    /// Heap relation OID scanned by this plan, if execution state is still initialized.
    pub fn heap_relid(&self) -> Option<u32> {
        let state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. }
            | ExecutionState::AssignedSegments { scan_state, .. } => {
                Some(run_on_main_thread(|token| {
                    scan_state.get(token).scanner_config.heap_relid
                }))
            }
            ExecutionState::Consumed | ExecutionState::Uninitialized => None,
        }
    }

    /// Late-bind the shared `ParallelScanState` into this scan's execution state (#5667).
    ///
    /// Under the plan-first MPP launch the leader builds its plan before the DSM exists, so
    /// `Shared` scans start with `parallel_state: None`. Once the DSM is created and populated,
    /// the launch stamps the leader's pointer in here — before the first `execute()`, which is
    /// the only reader of the field. Vector scans also bind their work counter to their source
    /// in the DSM, including range-partitioned scans.
    ///
    /// # Safety
    /// `ps` must point to initialized scan DSM that outlives this plan and its streams.
    pub unsafe fn set_parallel_state(&self, ps: *mut ParallelScanState) {
        let mut state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let ExecutionState::Shared {
            is_parallel,
            parallel_state,
            ..
        } = &mut *state_guard
        {
            *is_parallel = true;
            if self
                .lazy_sort
                .as_ref()
                .is_none_or(|ls| ls.parallel_mode != LazyParallelMode::Unpartitioned)
            {
                *parallel_state = Some(crate::postgres::customscan::mpp::MainThread::new(ps));
            }
        }
        run_on_main_thread(|token| {
            let scan_state = match &*state_guard {
                ExecutionState::Shared { scan_state, .. }
                | ExecutionState::RangePartitioned { scan_state, .. }
                | ExecutionState::AssignedSegments { scan_state, .. } => scan_state.get(token),
                _ => return,
            };
            if let Some(routing) = &scan_state.reader.vector_routing_plan {
                routing.work.get_or_init(|| unsafe {
                    crate::index::reader::vector::shared_vector_work(
                        ps,
                        scan_state.source_idx.unwrap_or(0),
                    )
                });
            }
        });
    }

    pub fn has_deferred_fields(&self) -> bool {
        !self.deferred_fields.is_empty()
    }

    /// The `ParallelScanState` pool this scan claims segments from; `None` for a serial scan.
    /// Only meaningful before execution: a consumed or never-initialized scan has no pool to
    /// report, and asking is a caller bug.
    pub fn source_idx(&self) -> Option<usize> {
        let state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. }
            | ExecutionState::AssignedSegments { scan_state, .. } => {
                crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                    scan_state.get(token).source_idx
                })
            }
            ExecutionState::Consumed | ExecutionState::Uninitialized => {
                pgrx::error!(
                    "PgSearchScan source_idx: scan {} has no execution state to read a pool from",
                    self.table_alias
                )
            }
        }
    }

    /// The planner's row estimate for this scan, whole-plan and never divided among the
    /// partitions the way `partition_statistics` divides it.
    pub fn planner_estimated_rows(&self) -> u64 {
        self.planner_estimated_rows
    }

    pub fn table_alias(&self) -> &str {
        &self.table_alias
    }

    fn segment_pruning(&self) -> SegmentPruningEstimate {
        *self.segment_pruning.get_or_init(|| {
            let state_guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*state_guard {
                ExecutionState::Shared { scan_state, .. }
                | ExecutionState::RangePartitioned { scan_state, .. }
                | ExecutionState::AssignedSegments { scan_state, .. } => {
                    crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                        scan_state.get(token).reader.segment_pruning_estimate()
                    })
                }
                ExecutionState::Consumed | ExecutionState::Uninitialized => {
                    SegmentPruningEstimate::default()
                }
            }
        })
    }

    /// Total document count across the opened index reader (falling back to
    /// `planner_estimated_rows` if execution state is uninitialized or consumed).
    pub fn total_docs(&self) -> u64 {
        let state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. }
            | ExecutionState::AssignedSegments { scan_state, .. } => {
                crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                    scan_state.get(token).reader.total_docs()
                })
            }
            ExecutionState::Consumed | ExecutionState::Uninitialized => self.planner_estimated_rows,
        }
    }

    /// Estimated fraction `[0.0, 1.0]` of index documents matched by this scan
    /// (`planner_estimated_rows / total_docs`).
    pub fn estimated_selectivity(&self) -> TopKSelectivity {
        let total_docs = self.total_docs();
        if total_docs == 0 {
            TopKSelectivity::ALL
        } else {
            TopKSelectivity(
                (self.planner_estimated_rows as f64 / total_docs as f64).clamp(0.0, 1.0),
            )
        }
    }

    /// For `ScanMode::Tagged`, estimates the fraction `[0.0, 1.0]` of documents in this scan
    /// matching at least one of its `local_queries` (`1 - prod_i (1 - s_i)`).
    /// Returns `None` when the scan is not in `ScanMode::Tagged`.
    pub fn estimated_tagged_selectivity(&self) -> Option<TopKSelectivity> {
        let crate::scan::ScanMode::Tagged { local_queries, .. } = &self.scan_mode else {
            return None;
        };
        if local_queries.is_empty() {
            return Some(TopKSelectivity(0.0));
        }
        let state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. }
            | ExecutionState::AssignedSegments { scan_state, .. } => {
                let combined = crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                    let reader = &scan_state.get(token).reader;
                    local_queries
                        .iter()
                        .map(|tq| TopKSelectivity(reader.estimate_query_selectivity(&tq.query)))
                        .fold(TopKSelectivity(0.0), TopKSelectivity::or)
                });
                Some(combined)
            }
            ExecutionState::Consumed | ExecutionState::Uninitialized => {
                drop(state_guard);
                Some(self.estimated_selectivity())
            }
        }
    }

    pub fn resolved_query(&self) -> &SearchQueryInput {
        &self.resolved_query
    }

    pub fn scan_mode(&self) -> &crate::scan::ScanMode {
        &self.scan_mode
    }

    /// Returns `true` when this scan is in `ScanMode::Disjunctive` (`RankJoinRule`
    /// elided predicate tagging for an eligible `RankJoinExec` subtree).
    pub fn is_tagless_disjunctive(&self) -> bool {
        matches!(self.scan_mode, crate::scan::ScanMode::Disjunctive { .. })
    }

    /// Converts a `ScanMode::Tagged` scan into a tagless `ScanMode::Disjunctive` scan for
    /// `RankJoinExec` if `base_query` is answered entirely by the index and all of its
    /// `local_queries` are in `elided_tags`. Strips the tag columns from the output schema and
    /// scanner configuration, records the matched tag names in `matched_tags`, and returns the
    /// positional `old_col_idx -> Option<new_col_idx>` mapping.
    ///
    /// The base query becomes a `0.0`-score filter (`prepare_sa_and_ra`), because `RankJoinExec`
    /// bounds a partner found only by `RA` at `0.0`. Only a constant-score restriction
    /// (`SearchQueryInput::is_pushdown_filter`) qualifies; a scored base, or one with heap
    /// filters that `SA` cannot apply before pulling a window, keeps `HashJoinExec` with its
    /// score intact.
    pub fn with_elided_disjunctive_tags(
        &self,
        elided_tags: &std::collections::BTreeSet<String>,
        matched_tags: &mut std::collections::BTreeSet<String>,
    ) -> std::result::Result<(Self, Vec<Option<usize>>), RankJoinDeclineReason> {
        let crate::scan::ScanMode::Tagged {
            base_query,
            local_queries,
        } = &self.scan_mode
        else {
            return Err(RankJoinDeclineReason::DisjunctiveFilterNotPureOr);
        };
        if local_queries.is_empty()
            || !local_queries
                .iter()
                .all(|tq| elided_tags.contains(&tq.tag_name))
        {
            return Err(RankJoinDeclineReason::DisjunctiveFilterNotPureOr);
        }
        if base_query.has_heap_filters() {
            return Err(RankJoinDeclineReason::DisjunctiveLeafHasHeapFilter {
                table: self.table_alias.clone(),
            });
        }
        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let is_pushdown = match &*state {
                ExecutionState::Shared { scan_state, .. }
                | ExecutionState::RangePartitioned { scan_state, .. }
                | ExecutionState::AssignedSegments { scan_state, .. } => {
                    crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                        let schema = scan_state.get(token).reader.schema();
                        base_query
                            .is_pushdown_filter(&|field| schema.is_term_filter_field(field.root()))
                    })
                }
                ExecutionState::Uninitialized | ExecutionState::Consumed => {
                    base_query.is_pushdown_filter(&|_| false)
                }
            };
            if !is_pushdown {
                return Err(
                    RankJoinDeclineReason::DisjunctiveLeafBaseNotPushdownFilter {
                        table: self.table_alias.clone(),
                    },
                );
            }
        }
        matched_tags.extend(local_queries.iter().map(|tq| tq.tag_name.clone()));
        let disjunct_queries = local_queries.iter().map(|tq| tq.query.clone()).collect();
        let new_scan_mode =
            crate::scan::ScanMode::disjunctive(base_query.clone(), disjunct_queries);

        let old_schema = self.properties.eq_properties.schema();
        let mut fields = Vec::with_capacity(old_schema.fields().len());
        let mut old_to_new = Vec::with_capacity(old_schema.fields().len());
        for f in old_schema.fields() {
            if elided_tags.contains(f.name()) {
                old_to_new.push(None);
            } else {
                old_to_new.push(Some(fields.len()));
                fields.push(f.as_ref().clone());
            }
        }

        let mut plan = self.clone();
        plan.scan_mode = new_scan_mode.clone();
        plan.rebuild_properties_with_schema(Arc::new(arrow_schema::Schema::new(fields)));

        let mut state = plan
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let ExecutionState::Shared { scan_state, .. }
        | ExecutionState::RangePartitioned { scan_state, .. }
        | ExecutionState::AssignedSegments { scan_state, .. } = &mut *state
        {
            crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                let ss = scan_state.get_mut(token);
                ss.scanner_config.which_fast_fields.retain(
                    |wff| !matches!(wff, WhichFastField::MatchTag(name) if elided_tags.contains(name)),
                );
                ss.scanner_config.scan_mode = new_scan_mode;
                ss.ffhelper = Arc::new(FFHelper::with_fields(
                    &ss.reader,
                    &ss.scanner_config.which_fast_fields,
                ));
            });
        }
        drop(state);
        Ok((plan, old_to_new))
    }

    fn rebuild_properties_with_schema(&mut self, schema: SchemaRef) {
        let partitioning = if self.assigned_partition.is_some() {
            Partitioning::UnknownPartitioning(1)
        } else {
            declared_partitioning(
                &schema,
                self.global_partition_count,
                self.range_split_points.as_ref(),
            )
        };
        self.properties = Arc::new(PlanProperties::new(
            build_equivalence_properties(schema, self.lazy_sort.as_ref()),
            partitioning,
            EmissionType::Incremental,
            Boundedness::Bounded,
        ));
    }

    pub fn deferred_fields(&self) -> &[DeferredField] {
        &self.deferred_fields
    }

    fn check_scalar_search_field(
        &self,
        col_idx: usize,
        pred: impl FnOnce(
            crate::index::fast_fields_helper::FieldDelivery,
            &crate::schema::SearchField,
        ) -> bool
        + Send,
    ) -> bool {
        let state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. }
            | ExecutionState::AssignedSegments { scan_state, .. } => {
                crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                    let ss = scan_state.get(token);
                    let Some(WhichFastField::Named {
                        name,
                        cardinality: crate::index::fast_fields_helper::FieldCardinality::Scalar,
                        delivery,
                        ..
                    }) = ss.scanner_config.which_fast_fields.get(col_idx)
                    else {
                        return false;
                    };
                    ss.reader
                        .schema()
                        .search_field(name)
                        .is_some_and(|sf| pred(*delivery, &sf))
                })
            }
            ExecutionState::Uninitialized | ExecutionState::Consumed => false,
        }
    }

    /// Returns `true` if `col_idx` refers to a scalar, non-deferred fast-field column backed by
    /// a static fast-value type (`U64`, `I64`, `F64`, `Bool`, or `Date`) that can be sorted via
    /// Tantivy's specialized `SortByStaticFastValue` Top-K collector in `LazySortMode`.
    ///
    /// TODO: Support `is_raw_sortable()` string and bytes fast fields as the primary sort key in
    /// `RankJoinExec` (`RankJoinRule`'s lazy-sorted probe path already does):
    /// <https://github.com/paradedb/paradedb/issues/7244>.
    pub fn is_sortable_fast_field(&self, col_idx: usize) -> bool {
        self.check_scalar_search_field(col_idx, |delivery, sf| {
            delivery == crate::index::fast_fields_helper::FieldDelivery::Eager
                && sf.is_numeric_fast()
                && sf.is_raw_sortable()
        })
    }

    /// Returns `true` if `col_idx` refers to a scalar, raw-sortable fast-field column that can be
    /// used as the sort key at `position` in `LazySortConfig`'s `orderby_info`.
    pub fn is_sortable_at_position(&self, col_idx: usize, position: usize) -> bool {
        self.check_scalar_search_field(col_idx, |_, sf| {
            sf.is_raw_sortable()
                && crate::postgres::customscan::orderby::sortable_at_position(
                    &sf.field_type(),
                    position,
                )
        })
    }

    fn check_scalar_eager_column(
        &self,
        col_idx: usize,
        check: impl FnOnce(&str, &DataType, &crate::schema::SearchIndexSchema) -> bool,
    ) -> bool {
        let schema = self.schema();
        let Some(arrow_field) = schema.fields().get(col_idx) else {
            return false;
        };
        let state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. }
            | ExecutionState::AssignedSegments { scan_state, .. } => {
                crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                    let ss = scan_state.get(token);
                    let Some(WhichFastField::Named {
                        name,
                        cardinality: crate::index::fast_fields_helper::FieldCardinality::Scalar,
                        delivery: crate::index::fast_fields_helper::FieldDelivery::Eager,
                        ..
                    }) = ss.scanner_config.which_fast_fields.get(col_idx)
                    else {
                        return false;
                    };
                    name == arrow_field.name()
                        && check(name, arrow_field.data_type(), ss.reader.schema())
                })
            }
            ExecutionState::Uninitialized | ExecutionState::Consumed => false,
        }
    }

    /// Returns `true` if `col_idx` refers to a scalar, eager index column whose name, Arrow
    /// [`DataType`], and [`crate::schema::SearchIndexSchema`] entry are supported by
    /// [`crate::scan::pre_filter::try_convert_rank_lookup_to_query`] for `RA` point lookups.
    pub fn supports_ra_lookup_column(&self, col_idx: usize) -> bool {
        self.check_scalar_eager_column(col_idx, crate::scan::pre_filter::supports_ra_lookup_column)
    }

    /// Returns `true` when `col_idx` is a scalar eager field supported for Tantivy dynamic join
    /// filter pushdown (`InListExpr` and `HashTableLookupExpr`) at any build-side cardinality.
    pub fn supports_probe_dynamic_filter_column(&self, col_idx: usize) -> bool {
        self.check_scalar_eager_column(
            col_idx,
            crate::scan::pre_filter::supports_probe_dynamic_filter_column,
        )
    }

    /// Rebuilds this scan with deferred columns moved into it: the `fetch_at_scan` names
    /// leave as term ordinals, the `eager` names leave decoded. An eager column changes the
    /// scan's output type, so its schema and properties are rebuilt and the scanner reads the
    /// column as a plain named field, which also gives it the larger decode batch.
    pub fn with_deferred_placement(
        &self,
        fetch_at_scan: &[String],
        eager: &[String],
    ) -> Result<Arc<Self>> {
        let mut plan = self.clone();
        for d in plan.deferred_fields.iter_mut() {
            if fetch_at_scan.contains(&d.name) {
                d.fetch_at_scan = true;
            }
        }
        if eager.is_empty() {
            return Ok(Arc::new(plan));
        }

        let eager_types: Vec<(String, DataType)> = plan
            .deferred_fields
            .iter()
            .filter(|d| eager.contains(&d.name))
            .map(|d| (d.name.clone(), decoded_data_type(d.terms, d.cardinality)))
            .collect();
        plan.deferred_fields.retain(|d| !eager.contains(&d.name));
        plan.eager_fields
            .extend(eager_types.iter().map(|(name, _)| name.clone()));

        let old_schema = self.properties.eq_properties.schema();
        let fields: Vec<arrow_schema::Field> = old_schema
            .fields()
            .iter()
            .map(
                |f| match eager_types.iter().find(|(name, _)| name == f.name()) {
                    Some((_, ty)) => arrow_schema::Field::new(f.name(), ty.clone(), true),
                    None => f.as_ref().clone(),
                },
            )
            .collect();
        plan.rebuild_properties_with_schema(Arc::new(arrow_schema::Schema::new(fields)));

        let mut state = plan.state.lock().unwrap();
        if let ExecutionState::Shared { scan_state, .. }
        | ExecutionState::RangePartitioned { scan_state, .. }
        | ExecutionState::AssignedSegments { scan_state, .. } = &mut *state
        {
            crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                for wff in scan_state
                    .get_mut(token)
                    .scanner_config
                    .which_fast_fields
                    .iter_mut()
                {
                    if let WhichFastField::Named { name, delivery, .. } = wff
                        && matches!(delivery, FieldDelivery::Deferred)
                        && eager.contains(name)
                    {
                        *delivery = FieldDelivery::Eager;
                    }
                }
            });
        }
        drop(state);
        Ok(Arc::new(plan))
    }

    pub fn ffhelper(&self) -> Option<Arc<FFHelper>> {
        self.ffhelper.clone()
    }

    pub fn deferred_ctid_plan_position(&self) -> Option<usize> {
        self.deferred_ctid_plan_position
    }

    /// Serialize this scan into a transport-neutral descriptor for leader dispatch.
    ///
    /// Only the recipe and the reader-rebuild inputs travel; the live `ScanState` (tantivy
    /// readers, visibility checkers) is process-local and gets rebuilt on the receiving worker
    /// from its own `ParallelScanState`. `scan_mode` carries the filter-combined,
    /// param-solved query the reader was opened with, so the receiver needs no `ExprContext`.
    ///
    /// Installed dynamic filters travel as proto expression nodes stamped with their
    /// `expression_id`; decoding the stage plan with a deduplicating proto converter re-shares
    /// each filter's inner state with the operator that updates it (see
    /// [`crate::scan::physical_codec::PgSearchPhysicalExtensionCodec::new_worker`]).
    pub fn encode_for_dispatch(
        &self,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Vec<u8>> {
        let state_guard = self
            .state
            .lock()
            .map_err(|e| DataFusionError::Internal(format!("lock PgSearchScanPlan state: {e}")))?;
        let (state, assigned_segments) = match &*state_guard {
            ExecutionState::Shared { scan_state, .. } => (scan_state, None),
            ExecutionState::RangePartitioned { scan_state, .. } => (scan_state, None),
            ExecutionState::AssignedSegments {
                segments,
                scan_state,
            } => (scan_state, Some(segments.clone())),
            _ => {
                return Err(DataFusionError::Internal(
                    "PgSearchScan dispatch: partition already consumed or uninitialized".into(),
                ));
            }
        };
        let (source_idx, planner_estimated_rows, scanner_config, check_visibility) =
            crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                let ss = state.get(token);
                (
                    ss.source_idx,
                    ss.planner_estimated_rows,
                    ss.scanner_config.clone(),
                    ss.visibility.checks_visibility(),
                )
            });

        let schema = self.properties.eq_properties.schema().clone();
        let schema_proto: datafusion_proto::protobuf::Schema =
            schema.as_ref().try_into().map_err(|e| {
                DataFusionError::Internal(format!("PgSearchScan dispatch: schema encode: {e}"))
            })?;

        let dynamic_filters = self
            .dynamic_filters
            .iter()
            .map(|f| {
                let node = proto_converter.physical_expr_to_proto(f, codec)?;
                Ok(prost::Message::encode_to_vec(&node))
            })
            .collect::<Result<Vec<_>>>()?;

        let lazy_sort = match self.lazy_sort() {
            Some(ls) => {
                let ordering_proto = match &ls.ordering {
                    Some(ordering) => {
                        let sort_proto = datafusion_proto::physical_plan::to_proto::serialize_physical_sort_exprs(
                            ordering.iter().cloned(),
                            codec,
                            proto_converter,
                        )?;
                        Some(
                            sort_proto
                                .iter()
                                .map(prost::Message::encode_to_vec)
                                .collect(),
                        )
                    }
                    None => None,
                };
                Some(LazySortConfigDescriptor {
                    orderby_info: ls.orderby_info.clone(),
                    ordering_proto,
                    initial_window: ls.initial_window,
                    unpushed_join_selectivity: ls.unpushed_join_selectivity,
                    parallel_mode: ls.parallel_mode,
                })
            }
            None => None,
        };

        let vector_routing_plan = try_run_on_main_thread(|token| {
            state
                .get(token)
                .reader
                .vector_routing_plan
                .as_ref()
                .map(|provider| {
                    let plan = provider
                        .get()
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    serde_cbor::to_vec(plan)
                        .map(|bytes| STANDARD.encode(bytes))
                        .map_err(|e| DataFusionError::External(Box::new(e)))
                })
                .transpose()
        })?;

        let (remote_segment_view, remote_visibility, requires_coordinator) =
            match &self.remote_placement {
                RemotePlacement::RemoteEligible {
                    segment_view,
                    visibility,
                } => (Some(segment_view.clone()), Some(visibility.clone()), false),
                RemotePlacement::CoordinatorOnly => (None, None, true),
                RemotePlacement::Unset => (None, None, false),
            };

        let descriptor = ScanDispatchDescriptor {
            schema_proto: prost::Message::encode_to_vec(&schema_proto),
            dynamic_filters,
            score_needed: scanner_config.score_needed,
            indexrelid: self.indexrelid,
            table_alias: self.table_alias.clone(),
            deferred_fields: self.deferred_fields.clone(),
            eager_fields: self.eager_fields.clone(),
            deferred_ctid_plan_position: self.deferred_ctid_plan_position,
            which_fast_fields: scanner_config.which_fast_fields,
            heap_relid: scanner_config.heap_relid,
            batch_size_hint: scanner_config.batch_size_hint,
            source_idx,
            planner_estimated_rows,
            global_partition_count: self.global_partition_count,
            range_split_points: self.range_split_points.clone(),
            assigned_partition: self.assigned_partition,
            partition_segments: self.partition_segments.clone(),
            assigned_segments,
            remote_segment_view,
            remote_visibility,
            requires_coordinator,
            scan_mode: scanner_config.scan_mode,
            lazy_sort,
            vector_routing_plan,
            vector_filter_strategy: try_run_on_main_thread(|token| {
                Ok(state.get(token).reader.vector_filter_strategy)
            })?,
            check_visibility,
        };
        serde_json::to_vec(&descriptor).map_err(|e| {
            DataFusionError::Internal(format!("PgSearchScan dispatch: serialize: {e}"))
        })
    }

    /// Rebuild a scan from a dispatch descriptor, injecting the receiving worker's runtime
    /// state. Mirrors the tail of `PgSearchTableProvider::scan_inner`: open the index reader
    /// under the worker's MVCC view, build the fast-field helper + visibility checker, and wrap
    /// a single lazy partition that claims segments at runtime from `parallel_state` (or runs
    /// its static `assigned_segments` in remote TCP mode).
    ///
    /// Dynamic filters decode through `proto_converter` — the fragment-wide deduplicating
    /// deserializer — so the rebuilt instances share inner state with the copies decoded
    /// inside the operators that update them (hash-join bounds, aggregate group filters).
    pub fn decode_for_dispatch(
        buf: &[u8],
        decode_mode: ScanDecodeMode<'_>,
        ctx: &TaskContext,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let descriptor: ScanDispatchDescriptor = serde_json::from_slice(buf).map_err(|e| {
            DataFusionError::Internal(format!("PgSearchScan dispatch: deserialize: {e}"))
        })?;

        let (parallel_state, expr_context) = match &decode_mode {
            ScanDecodeMode::LocalDsm {
                parallel_state,
                expr_context,
            } => (*parallel_state, *expr_context),
            ScanDecodeMode::CoordinatorLocal { expr_context, .. } => (None, *expr_context),
            ScanDecodeMode::RemoteWorker { .. } => {
                if descriptor.requires_coordinator {
                    return Err(DataFusionError::Internal(
                        "PgSearchScan dispatch: coordinator-only scan was routed to a remote worker"
                            .into(),
                    ));
                }
                (None, None)
            }
        };

        if parallel_state.is_some()
            && descriptor.lazy_sort.as_ref().is_some_and(|sort| {
                sort.orderby_info
                    .as_ref()
                    .and_then(|orders| orders.first())
                    .is_some_and(OrderByInfo::is_vector_distance)
            })
            && descriptor.vector_routing_plan.is_none()
        {
            return Err(DataFusionError::Internal(
                "PgSearchScan dispatch: vector scan is missing its global routing plan".into(),
            ));
        }

        let schema_proto = <datafusion_proto::protobuf::Schema as prost::Message>::decode(
            descriptor.schema_proto.as_slice(),
        )
        .map_err(|e| {
            DataFusionError::Internal(format!("PgSearchScan dispatch: schema decode: {e}"))
        })?;
        let schema: SchemaRef = Arc::new((&schema_proto).try_into().map_err(|e| {
            DataFusionError::Internal(format!("PgSearchScan dispatch: schema parse: {e}"))
        })?);

        let decode_ctx = PhysicalPlanDecodeContext::new(ctx, codec);
        let dynamic_filters = descriptor
            .dynamic_filters
            .iter()
            .map(|bytes| {
                let node =
                    <datafusion_proto::protobuf::PhysicalExprNode as prost::Message>::decode(
                        bytes.as_slice(),
                    )
                    .map_err(|e| {
                        DataFusionError::Internal(format!(
                            "PgSearchScan dispatch: dynamic filter decode: {e}"
                        ))
                    })?;
                proto_converter.proto_to_physical_expr(&node, schema.as_ref(), &decode_ctx)
            })
            .collect::<Result<Vec<_>>>()?;

        let index_open_mode = match &decode_mode {
            ScanDecodeMode::RemoteWorker { .. } => RelationOpenMode::RemoteAccessShareLock,
            ScanDecodeMode::LocalDsm { .. } | ScanDecodeMode::CoordinatorLocal { .. } => {
                RelationOpenMode::LocalOpen
            }
        };
        let index_rel = index_open_mode.open_relation(pg_sys::Oid::from(descriptor.indexrelid));

        // MVCC view:
        // - RemoteWorker: immutable wire-carried view (`MvccSatisfies::RemoteWorker`).
        // - CoordinatorLocal: coordinator's full source views (`MvccSatisfies::ParallelWorker`).
        // - LocalDsm: per-source or single-source frozen segment view from `ParallelScanState`.
        let mvcc = match &decode_mode {
            ScanDecodeMode::RemoteWorker { .. } => {
                let entries = descriptor.remote_segment_view.clone().ok_or_else(|| {
                    DataFusionError::Internal(
                        "PgSearchScan dispatch: remote worker scan missing wire segment view"
                            .into(),
                    )
                })?;
                MvccSatisfies::RemoteWorker(SegmentView::new(entries))
            }
            ScanDecodeMode::CoordinatorLocal {
                index_segment_views,
                ..
            } => match descriptor.source_idx {
                Some(idx) if !index_segment_views.is_empty() => MvccSatisfies::ParallelWorker(
                    index_segment_views[idx % index_segment_views.len()].clone(),
                ),
                _ => MvccSatisfies::Snapshot,
            },
            ScanDecodeMode::LocalDsm { parallel_state, .. } => {
                match (descriptor.source_idx, *parallel_state) {
                    (None, Some(ps)) => MvccSatisfies::ParallelWorker(unsafe { segment_view(ps) }),
                    (Some(idx), Some(ps)) => {
                        let source_count = unsafe { (*ps).source_count() };
                        if idx >= source_count {
                            return Err(DataFusionError::Internal(format!(
                                "PgSearchScan dispatch: scan claims from segment pool {idx} but the DSM holds {source_count} pools"
                            )));
                        }
                        MvccSatisfies::ParallelWorker(unsafe { (*ps).segment_view_for_source(idx) })
                    }
                    (_, None) => MvccSatisfies::Snapshot,
                }
            }
        };

        let query = descriptor.scan_mode.query();
        if matches!(decode_mode, ScanDecodeMode::RemoteWorker { .. }) && query.has_heap_filters() {
            return Err(DataFusionError::Internal(
                "PgSearchScan dispatch: heap filters cannot execute on a remote worker".into(),
            ));
        }
        let needs_tokenizer = descriptor.scan_mode.needs_tokenizer();
        // If heap filters are present but no ExprContext was threaded through the codec
        // (e.g. during internal plan roundtrips or standalone deserialization), allocate a fallback
        // ExprContextGuard and retain it on the plan so the context lives for the duration of execution.
        let (fallback_guard, effective_expr_context) = match expr_context {
            Some(ptr) => (None, Some(ptr)),
            None if query.has_heap_filters() => {
                let guard = ExprContextGuard::new();
                let ptr = guard.as_ptr();
                (
                    Some(Arc::new(crate::postgres::customscan::mpp::MainThread::new(
                        guard,
                    ))),
                    Some(ptr),
                )
            }
            None => (None, None),
        };
        let mut reader = SearchIndexReader::open_with_context(
            &index_rel,
            query.clone(),
            descriptor.score_needed,
            mvcc,
            effective_expr_context.and_then(std::ptr::NonNull::new),
            // TODO: MPP is currently disabled when a scan requires parameter solving: see
            // https://github.com/paradedb/paradedb/issues/5445.
            None,
            needs_tokenizer,
            None,
        )
        .map_err(|e| {
            DataFusionError::Internal(format!("PgSearchScan dispatch: open reader: {e}"))
        })?;

        reader.vector_filter_strategy = descriptor.vector_filter_strategy;
        reader.vector_routing_plan = descriptor
            .vector_routing_plan
            .map(|encoded| {
                let bytes = STANDARD
                    .decode(encoded)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                serde_cbor::from_slice::<VectorRoutingResults>(&bytes)
                    .map(|plan| {
                        let routing = SharedVectorRouting::from(plan);
                        if let Some(state) = parallel_state {
                            routing.work.get_or_init(|| unsafe {
                                crate::index::reader::vector::shared_vector_work(
                                    state,
                                    descriptor.source_idx.unwrap_or(0),
                                )
                            });
                        }
                        Arc::new(routing)
                    })
                    .map_err(|e| DataFusionError::External(Box::new(e)))
            })
            .transpose()?;
        let ffhelper = Arc::new(FFHelper::with_fields(
            &reader,
            &descriptor.which_fast_fields,
        ));
        let visibility = match &decode_mode {
            ScanDecodeMode::RemoteWorker {
                visibility_callback,
            } => {
                let defer_visibility = descriptor
                    .which_fast_fields
                    .iter()
                    .any(|wff| matches!(wff, WhichFastField::DeferredCtid(_)));
                match descriptor.remote_visibility.clone() {
                    Some(RemoteScanVisibility::Skip) => {
                        if descriptor.check_visibility && !defer_visibility {
                            // Allowed only when all assigned segments were proven all-visible on
                            // the coordinator.
                        }
                        VisibilityChecker::disabled_no_heap().with_ffhelper(Arc::clone(&ffhelper))
                    }
                    Some(RemoteScanVisibility::CoordinatorVm(coord_vm)) => {
                        if !descriptor.check_visibility || defer_visibility {
                            VisibilityChecker::disabled_no_heap()
                                .with_ffhelper(Arc::clone(&ffhelper))
                        } else {
                            VisibilityChecker::remote(
                                descriptor.heap_relid,
                                coord_vm,
                                Arc::clone(visibility_callback),
                            )
                            .with_ffhelper(Arc::clone(&ffhelper))
                        }
                    }
                    None => {
                        if descriptor.check_visibility && !defer_visibility {
                            return Err(DataFusionError::Internal(
                                "PgSearchScan dispatch: remote worker scan missing remote_visibility"
                                    .into(),
                            ));
                        }
                        VisibilityChecker::disabled_no_heap().with_ffhelper(Arc::clone(&ffhelper))
                    }
                }
            }
            ScanDecodeMode::LocalDsm { .. } | ScanDecodeMode::CoordinatorLocal { .. } => {
                let heap_rel = PgSearchRelation::open(pg_sys::Oid::from(descriptor.heap_relid));
                let snapshot = unsafe { pg_sys::GetActiveSnapshot() };
                VisibilityChecker::with_rel_and_snap(&heap_rel, snapshot)
                    .with_check_visibility(descriptor.check_visibility)
                    .with_ffhelper(Arc::clone(&ffhelper))
            }
        };

        let scanner_config = ScannerConfig {
            which_fast_fields: descriptor.which_fast_fields,
            heap_relid: descriptor.heap_relid,
            batch_size_hint: descriptor.batch_size_hint,
            score_needed: descriptor.score_needed,
            scan_mode: descriptor.scan_mode,
        };
        let state = ScanState {
            source_idx: descriptor.source_idx,
            planner_estimated_rows: descriptor.planner_estimated_rows,
            scanner_config,
            ffhelper: Arc::clone(&ffhelper),
            visibility: Box::new(visibility) as Box<VisibilityChecker>,
            reader: reader.clone(),
        };

        let deferred = descriptor.deferred_fields;
        let deferred_ctid_plan_position = descriptor.deferred_ctid_plan_position;
        let ffhelper_arg = if deferred.is_empty() && deferred_ctid_plan_position.is_none() {
            None
        } else if deferred.is_empty() {
            Some(ffhelper)
        } else {
            let width = deferred
                .iter()
                .map(|d| d.canonical.ff_index + 1)
                .max()
                .unwrap_or(0);
            let mut which: Vec<WhichFastField> = vec![WhichFastField::Junk(String::new()); width];
            for d in &deferred {
                if let Some(ref rb) = d.rebuild {
                    which[d.canonical.ff_index] =
                        WhichFastField::eager_scalar(rb.field_name.clone(), rb.field_type);
                }
            }
            Some(Arc::new(FFHelper::with_fields(&reader, &which)))
        };

        let decoded_lazy_sort = match descriptor.lazy_sort {
            Some(ls) => {
                let ordering = match ls.ordering_proto {
                    Some(sort_bytes) => {
                        let sort_proto = sort_bytes
                            .iter()
                            .map(|b| {
                                <datafusion_proto::protobuf::PhysicalSortExprNode as prost::Message>::decode(
                                    b.as_slice(),
                                )
                            })
                            .collect::<std::result::Result<Vec<_>, _>>()
                            .map_err(|e| {
                                DataFusionError::Internal(format!(
                                    "PgSearchScan dispatch: lazy_sort ordering decode: {e}"
                                ))
                            })?;
                        let exprs =
                            datafusion_proto::physical_plan::from_proto::parse_physical_sort_exprs(
                                &sort_proto,
                                &decode_ctx,
                                schema.as_ref(),
                                proto_converter,
                            )?;
                        LexOrdering::new(exprs)
                    }
                    None => None,
                };
                Some(LazySortConfig {
                    orderby_info: ls.orderby_info,
                    ordering,
                    initial_window: ls.initial_window,
                    unpushed_join_selectivity: ls.unpushed_join_selectivity,
                    parallel_mode: ls.parallel_mode,
                    telemetry: None,
                })
            }
            None => None,
        };

        let mut plan = PgSearchScanPlan::new(
            Some(state),
            schema,
            query,
            deferred,
            ffhelper_arg,
            descriptor.indexrelid,
            descriptor.deferred_ctid_plan_position,
            descriptor.global_partition_count,
            parallel_state,
            descriptor.range_split_points,
        )
        .with_table_alias(descriptor.table_alias);
        if let Some(ls) = decoded_lazy_sort {
            plan = plan.with_lazy_sort(ls);
        }
        plan.dynamic_filters = dynamic_filters;
        plan.eager_fields = descriptor.eager_fields;
        plan.remote_placement = match (descriptor.remote_segment_view, descriptor.remote_visibility)
        {
            (Some(segment_view), Some(visibility)) => RemotePlacement::RemoteEligible {
                segment_view,
                visibility,
            },
            (Some(segment_view), None) => RemotePlacement::RemoteEligible {
                segment_view,
                visibility: RemoteScanVisibility::Skip,
            },
            (None, _) if descriptor.requires_coordinator => RemotePlacement::CoordinatorOnly,
            (None, _) => RemotePlacement::Unset,
        };
        plan._expr_context_guard = fallback_guard;
        let final_plan = if let Some(segments) = descriptor.assigned_segments {
            let assigned = descriptor.assigned_partition.unwrap_or(0);
            let placement = plan.remote_placement.clone();
            plan.with_assigned_segments(assigned, segments, placement, false, false)
        } else if let Some(assigned) = descriptor.assigned_partition {
            let is_shared_view = parallel_state.is_some()
                || matches!(
                    decode_mode,
                    ScanDecodeMode::CoordinatorLocal { .. } | ScanDecodeMode::RemoteWorker { .. }
                );
            let classified = descriptor.partition_segments.map(|segments| {
                if is_shared_view {
                    ReceivedClassification::SharedView(segments)
                } else {
                    ReceivedClassification::Snapshot(segments)
                }
            });
            plan.assign_partition(assigned, classified)?
        } else {
            Arc::new(plan)
        };
        Ok(final_plan)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LazySortConfigDescriptor {
    orderby_info: Option<Vec<OrderByInfo>>,
    ordering_proto: Option<Vec<Vec<u8>>>,
    initial_window: f64,
    unpushed_join_selectivity: TopKSelectivity,
    parallel_mode: LazyParallelMode,
}

/// Transport-neutral description of a `PgSearchScanPlan` for leader dispatch. Carries the
/// recipe plus the inputs needed to re-open the reader on the receiving worker; the live tantivy
/// state is rebuilt there from the worker's own `ParallelScanState`.
#[derive(serde::Serialize, serde::Deserialize)]
struct ScanDispatchDescriptor {
    /// Arrow schema, `datafusion_proto::protobuf::Schema`-encoded (arrow schema isn't serde).
    schema_proto: Vec<u8>,
    /// Installed dynamic filters (join-key bounds, top-k thresholds), each a prost-encoded
    /// `PhysicalExprNode`. Their `expr_id` lets a deduplicating decode re-share one instance
    /// with the operator that updates it.
    dynamic_filters: Vec<Vec<u8>>,
    score_needed: bool,
    indexrelid: u32,
    table_alias: String,
    deferred_fields: Vec<DeferredField>,
    eager_fields: Vec<String>,
    deferred_ctid_plan_position: Option<usize>,
    which_fast_fields: Vec<WhichFastField>,
    heap_relid: u32,
    batch_size_hint: Option<usize>,
    /// `Some(i)` for an MPP source (claims from source `i`'s pool); `None` for
    /// single-counter checkout (basescan and non-MPP parallel joins). All-sources position.
    source_idx: Option<usize>,
    planner_estimated_rows: u64,
    /// Number of partitions before task specialization. This remains global even when an
    /// assigned variant advertises one local output partition to DataFusion.
    global_partition_count: usize,
    range_split_points: Option<RangeSplitPoints>,
    /// Whether the scan checks the heap for snapshot visibility. Decided on the
    /// leader; see `PgSearchTableProvider::scan_inner`.
    check_visibility: bool,
    assigned_partition: Option<usize>,
    /// The leader's segment classification for `assigned_partition`, so a reconstructed task
    /// neither reopens statistics nor classifies again. Absent for unassigned plans.
    partition_segments: Option<PartitionSegments>,
    /// Static disjoint segment list assigned by the coordinator in remote TCP MPP mode.
    #[serde(default)]
    assigned_segments: Option<Vec<SegmentId>>,
    /// Wire-carried immutable-only `SegmentView` entries for remote workers (no DSM).
    #[serde(default)]
    remote_segment_view: Option<Vec<SegmentViewEntry>>,
    /// Remote visibility strategy (`Skip` or `CoordinatorVm`) for remote workers.
    #[serde(default)]
    remote_visibility: Option<RemoteScanVisibility>,
    /// Defensive guard indicating this task must only decode/execute on the coordinator.
    #[serde(default)]
    requires_coordinator: bool,
    scan_mode: crate::scan::ScanMode,
    lazy_sort: Option<LazySortConfigDescriptor>,
    vector_routing_plan: Option<String>,
    vector_filter_strategy: Option<VectorFilterStrategy>,
}

/// A classification received with a dispatched task, tagged by the view it is checked
/// against. Under the shared parallel state the view is the leader's, so a mismatch is a
/// view-identity bug and an error; without it, as for a display plan, the view may be newer,
/// so a mismatch classifies again from local statistics.
pub enum ReceivedClassification {
    SharedView(PartitionSegments),
    Snapshot(PartitionSegments),
}

/// The output partitioning a scan declares to DataFusion.
///
/// `Partitioning::Range` is declared only when the points translate faithfully to
/// DataFusion's sample-backed range model. Otherwise `UnknownPartitioning` preserves
/// the requested count.
fn declared_partitioning(
    schema: &SchemaRef,
    partition_count: usize,
    range_split_points: Option<&RangeSplitPoints>,
) -> Partitioning {
    if partition_count > 1
        && let Some(points) = range_split_points
        && let Some(partitioning) = points.to_datafusion(schema, partition_count)
    {
        return partitioning;
    }
    Partitioning::UnknownPartitioning(partition_count)
}

/// Build `EquivalenceProperties` with the specified sort ordering.
///
/// When `lazy_sort` is `Some`, the stream ordering is governed by `lazy_sort.ordering`
/// (the cross-segment Top-K collector ordering).
fn build_equivalence_properties(
    schema: SchemaRef,
    lazy_sort: Option<&LazySortConfig>,
) -> EquivalenceProperties {
    let mut eq_properties = EquivalenceProperties::new(schema);

    if let Some(lazy_sort) = lazy_sort
        && let Some(ref ordering) = lazy_sort.ordering
    {
        eq_properties.add_ordering(ordering.iter().cloned());
    }

    eq_properties
}

/// Translate a `tantivy::query::StrategyTag` back into the human-readable
/// strategy name surfaced in `EXPLAIN ANALYZE` output.
fn strategy_name(strategy: tantivy::query::StrategyTag) -> &'static str {
    use tantivy::query::StrategyTag;
    match strategy {
        StrategyTag::None => "none",
        StrategyTag::Gallop => "gallop",
        StrategyTag::Linear => "linear",
        StrategyTag::Bitset => "bitset_from_postings",
        StrategyTag::Automaton => "automaton",
        StrategyTag::Empty => "empty",
    }
}

impl DisplayAs for PgSearchScanPlan {
    fn fmt_as(&self, t: DisplayFormatType, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if let Some(ref partition_segments) = self.partition_segments {
            write!(
                f,
                "PgSearchScan: table={}, segments={{partial={}, included={}, pruned={}}}",
                self.table_alias,
                partition_segments.partially_included.len(),
                partition_segments.included.len(),
                partition_segments.pruned.len()
            )?;
        } else {
            let segment_pruning = self.segment_pruning();
            if segment_pruning.pruned_segments > 0 {
                write!(
                    f,
                    "PgSearchScan: table={}, segments={{included={}, pruned={}}}",
                    self.table_alias,
                    segment_pruning.candidate_segments,
                    segment_pruning.pruned_segments
                )?;
            } else {
                write!(
                    f,
                    "PgSearchScan: table={}, segments={}",
                    self.table_alias, segment_pruning.candidate_segments
                )?;
            }
        }
        if let Some(range_split_points) = &self.range_split_points {
            if let Some(assigned) = self.assigned_partition {
                let partitioning = range_split_points.build(self.global_partition_count);

                let lower = if assigned > 0 && assigned - 1 < partitioning.split_points.len() {
                    partitioning.split_points[assigned - 1]
                        .plain_display()
                        .to_string()
                } else {
                    "-∞".to_string()
                };

                let upper = if assigned < partitioning.split_points.len() {
                    partitioning.split_points[assigned]
                        .plain_display()
                        .to_string()
                } else {
                    "∞".to_string()
                };

                write!(
                    f,
                    ", partition={}[{}..{})",
                    range_split_points.partition_by.as_ref(),
                    lower,
                    upper
                )?;
            } else {
                write!(
                    f,
                    ", partition_by={}",
                    range_split_points.partition_by.as_ref()
                )?;
            }
        }
        if let Some(ref lazy_sort) = self.lazy_sort {
            write!(f, ", lazy_sort={}", lazy_sort.initial_window as usize)?;
        }
        if let Some(OrderByFeature::VectorDistance {
            distinct_by: Some(key),
            ..
        }) = self.vector_order_by().map(|order_by| &order_by.feature)
        {
            write!(f, ", distinct_by={}", key.field)?;
            if key.nulls == Nulls::Exclude {
                write!(f, " (excludes nulls)")?;
            }
        }
        // Only a projected deferred column leaves the scan as ordinals; a string column the
        // plan did not defer is decoded here whatever the setting says.
        let schema = self.properties.eq_properties.schema();
        let scan_fetched: Vec<&str> = self
            .deferred_fields
            .iter()
            .filter(|d| {
                d.fetch_at_scan
                    && schema
                        .column_with_name(&d.name)
                        .is_some_and(|(_, f)| is_deferred_field(f))
            })
            .map(|d| d.name.as_str())
            .collect();
        if !scan_fetched.is_empty() {
            write!(f, ", fetch=[{}]", scan_fetched.join(", "))?;
        }
        if !self.eager_fields.is_empty() {
            write!(f, ", eager=[{}]", self.eager_fields.join(", "))?;
        }
        if !self.dynamic_filters.is_empty() {
            match t {
                // EXPLAIN ANALYZE displays the plan in `Verbose`: each filter with the value it
                // ended with, or `DynamicFilter [ empty ]` if its producer (e.g. a `HashJoinExec`
                // build side or a `SortExec` Top K) never published one. Long `IN` lists are
                // shortened.
                DisplayFormatType::Verbose => write!(
                    f,
                    ", dynamic_filters={}",
                    crate::scan::dynamic_filter_display::display_dynamic_filters(
                        &self.dynamic_filters
                    )
                )?,
                // Before execution (plain EXPLAIN), every filter is still empty: count them.
                DisplayFormatType::Default | DisplayFormatType::TreeRender => {
                    write!(f, ", dynamic_filters={}", self.dynamic_filters.len())?
                }
            }
        }
        // A deferred check is already named by the `VisibilityFilterExec` that
        // runs it. A scan that checks itself has no such witness, so only that
        // case is marked.
        if self.deferred_ctid_plan_position.is_none() {
            write!(f, ", visibility=eager")?;
        }
        match &self.scan_mode {
            crate::scan::ScanMode::Standard { .. } => {
                write!(f, ", query={}", self.resolved_query.explain_format())?;
            }
            crate::scan::ScanMode::Tagged {
                base_query,
                local_queries,
            } => {
                if !matches!(**base_query, SearchQueryInput::All) {
                    write!(f, ", query={}", base_query.explain_format())?;
                } else if local_queries.is_empty() {
                    write!(f, ", query=\"all\"")?;
                }
                for tq in local_queries {
                    write!(f, ", tag_{}={}", tq.tag_idx.0, tq.query.explain_format())?;
                }
            }
            crate::scan::ScanMode::Disjunctive {
                base_query,
                disjunct_queries,
            } => {
                let has_base = !matches!(**base_query, SearchQueryInput::All);
                if has_base {
                    write!(f, ", query={}", base_query.explain_format())?;
                } else if disjunct_queries.is_empty() {
                    write!(f, ", query=\"all\"")?;
                }
                for q in disjunct_queries {
                    write!(f, ", disjunct={}", q.explain_format())?;
                }
            }
        }
        Ok(())
    }
}

impl ExecutionPlan for PgSearchScanPlan {
    fn name(&self) -> &str {
        "PgSearchScan"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn partition_statistics(&self, partition: Option<usize>) -> Result<Arc<Statistics>> {
        let local_partition_count = self.properties.output_partitioning().partition_count();
        if let Some(partition) = partition
            && partition >= local_partition_count
        {
            return Err(DataFusionError::Internal(format!(
                "Partition {} out of range (have {} partitions)",
                partition, local_partition_count
            )));
        }

        // `None` means the whole visible plan. For a specialized variant, that whole plan is its
        // one assigned global partition; for the original plan it is all global partitions.
        let global_partition = self.assigned_partition.or(partition);
        let num_rows = match global_partition {
            None => Precision::Inexact(self.planner_estimated_rows as usize),
            Some(_) => Precision::Inexact(
                self.planner_estimated_rows as usize / self.global_partition_count.max(1),
            ),
        };

        let column_statistics = self
            .properties
            .eq_properties
            .schema()
            .fields
            .iter()
            .map(|_| ColumnStatistics::default())
            .collect();

        Ok(Arc::new(Statistics {
            num_rows,
            total_byte_size: Precision::Absent,
            column_statistics,
        }))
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
        datafusion::physical_plan::apply_expression_roots(&self.dynamic_filters, f)
    }

    fn with_new_children(
        self: Arc<Self>,
        _children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    fn reset_state(self: Arc<Self>) -> Result<Arc<dyn ExecutionPlan>> {
        // When `parallel_leader_participation = on`, `datafusion-distributed` runs stages assigned
        // to `worker-0` in-process via `LocalWorkerContext`, calling `isolate_stage_plan_state` ->
        // `ExecutionPlan::reset_state` per task. Because `PgSearchScanPlan::with_new_children` is a
        // leaf no-op (`Ok(self)`), override `reset_state` to clone a fresh `ExecutionState` and
        // `ExecutionPlanMetricsSet` so in-process tasks do not share `Consumed` state or metrics.
        let mut cloned = (*self).clone();
        cloned.metrics = ExecutionPlanMetricsSet::new();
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
        Some(self.metrics.clone_inner())
    }

    fn handle_child_pushdown_result(
        &self,
        phase: FilterPushdownPhase,
        child_pushdown_result: ChildPushdownResult,
        _config: &datafusion::common::config::ConfigOptions,
    ) -> Result<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        // Only handle dynamic filters in the Post phase (Top K pushdown happens here).
        if !matches!(phase, FilterPushdownPhase::Post) {
            return Ok(FilterPushdownPropagation::if_all(child_pushdown_result));
        }

        // Collect all DynamicFilterPhysicalExpr instances from the parent filters.
        // Multiple sources may push dynamic filters (e.g. Top K from SortExec,
        // join-key bounds from HashJoinExec). We accept and apply all of them.
        //
        // The pushdown pass can potentially run more than once. Producers assume
        // pushed-down filters remain installed between passes and may not re-push
        // already-pushed filters on subsequent passes. To handle this, we merge and
        // dedupe the filter list on each pass.
        //
        // Dedupe by `expression_id`, not pointer identity: remapping a filter's
        // columns on its way down the tree (`DynamicFilterPhysicalExpr::
        // with_new_children`) mints a fresh wrapper per pass, but wrappers of the
        // same logical filter share an id. On a match, keep the incoming wrapper —
        // its column remap reflects the current tree shape.
        let mut dynamic_filters = self.dynamic_filters.clone();
        let mut filters = Vec::with_capacity(child_pushdown_result.parent_filters.len());
        let mut saw_dynamic = false;
        let mut changed = false;

        for filter_result in &child_pushdown_result.parent_filters {
            if filter_result.filter.is::<DynamicFilterPhysicalExpr>() {
                saw_dynamic = true;
                let incoming = &filter_result.filter;
                let id = incoming.expression_id();
                match dynamic_filters.iter_mut().find(|f| f.expression_id() == id) {
                    Some(slot) if !Arc::ptr_eq(incoming, slot) => {
                        *slot = Arc::clone(incoming);
                        changed = true;
                    }
                    Some(_) => {}
                    None => {
                        dynamic_filters.push(Arc::clone(incoming));
                        changed = true;
                    }
                };
                filters.push(PushedDown::Yes);
            } else {
                filters.push(filter_result.any());
            }
        }

        if changed {
            // Transfer state from the old plan to the new one.
            let state = std::mem::take(&mut *self.state.lock().map_err(|e| {
                DataFusionError::Internal(format!(
                    "Failed to lock PgSearchScanPlan state during filter pushdown: {e}"
                ))
            })?);

            let new_plan = self.with_overrides(
                state,
                self.properties.clone(),
                dynamic_filters,
                self.global_partition_count,
            );
            Ok(
                FilterPushdownPropagation::with_parent_pushdown_result(filters)
                    .with_updated_node(new_plan as Arc<dyn ExecutionPlan>),
            )
        } else if saw_dynamic {
            // Every delivered dynamic filter was already installed by an earlier
            // pass; acknowledge them without rebuilding the node.
            Ok(FilterPushdownPropagation::with_parent_pushdown_result(
                filters,
            ))
        } else {
            Ok(FilterPushdownPropagation::if_all(child_pushdown_result))
        }
    }
}

impl PgSearchScanPlan {
    fn execute_inner(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        #[cfg(debug_assertions)]
        crate::postgres::customscan::mpp::try_run_on_main_thread(|_token| {
            // Gate on `is_parallel_worker()` so `mpp_test_panic_in_worker` tests remote background
            // worker error propagation over DSM/gRPC even when the leader also participates as
            // `worker-0`.
            if crate::gucs::mpp_test_panic_in_worker()
                && crate::postgres::customscan::mpp::is_parallel_worker()
            {
                pgrx::error!("artificial panic to test worker error propagation");
            }
            Ok(())
        })?;

        let mut state_guard = self.state.lock().map_err(|e| {
            DataFusionError::Internal(format!("Failed to lock PgSearchScanPlan state: {e}"))
        })?;

        if partition >= self.properties.output_partitioning().partition_count() {
            return Err(DataFusionError::Internal(format!(
                "Partition {} out of range (have {} partitions)",
                partition,
                self.properties.output_partitioning().partition_count()
            )));
        }

        let target_partition = self.assigned_partition.unwrap_or(partition);
        let state = std::mem::replace(&mut *state_guard, ExecutionState::Consumed);
        drop(state_guard);

        // Handle state transitions for execution.
        let (scan_state, parallel_state, range_boundaries, assigned_segments, is_parallel) =
            match state {
                ExecutionState::Shared {
                    is_parallel,
                    parallel_state,
                    scan_state,
                } => (scan_state, parallel_state, None, None, is_parallel),
                ExecutionState::RangePartitioned {
                    range_boundaries,
                    scan_state,
                } => {
                    // The plan never declares more partitions than its split points seat.
                    if target_partition > range_boundaries.split_points.len() {
                        return Err(DataFusionError::Internal(format!(
                            "partition {target_partition} lies past the {} split points",
                            range_boundaries.split_points.len()
                        )));
                    }

                    (scan_state, None, Some(range_boundaries), None, true)
                }
                ExecutionState::AssignedSegments {
                    segments,
                    scan_state,
                } => (scan_state, None, None, Some(segments), true),
                ExecutionState::Consumed => {
                    return Err(DataFusionError::Internal(format!(
                        "PgSearchScanPlan partition {target_partition} executed more than once"
                    )));
                }
                ExecutionState::Uninitialized => {
                    let schema = self.properties.eq_properties.schema().clone();
                    return Ok(Box::pin(unsafe {
                        UnsafeSendStream::new(futures::stream::empty(), schema)
                    }));
                }
            };

        let lazy_sort = self.lazy_sort.clone();
        if lazy_sort.is_none()
            && matches!(self.scan_mode, crate::scan::ScanMode::Disjunctive { .. })
        {
            return Err(DataFusionError::Internal(
                "ScanMode::Disjunctive cannot execute without lazy_sort (RankJoinExec)".to_string(),
            ));
        }
        // `WhichFastField::VectorScore` is currently only populated via `TopDocs::order_by_similarity`
        // in `search_top_k_in_segments` (<https://github.com/paradedb/paradedb/issues/7141>).
        if lazy_sort.as_ref().is_none_or(|ls| ls.initial_window <= 0.0)
            && (self.vector_order_by().is_some()
                || crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                    scan_state
                        .get(token)
                        .scanner_config
                        .which_fast_fields
                        .iter()
                        .any(|wff| wff.is_vector_score())
                }))
        {
            return Err(DataFusionError::Internal(
                "vector distance ORDER BY cannot execute without lazy_sort".to_string(),
            ));
        }

        let has_dynamic_filters = !self.dynamic_filters.is_empty();
        let rows_scanned = has_dynamic_filters
            .then(|| MetricBuilder::new(&self.metrics).counter("rows_scanned", target_partition));
        let rows_pruned = has_dynamic_filters
            .then(|| MetricBuilder::new(&self.metrics).counter("rows_pruned", target_partition));
        let baseline_metrics = BaselineMetrics::new(&self.metrics, target_partition);
        let plan_metrics = self.metrics.clone();
        let schema = self.properties.eq_properties.schema().clone();
        let dynamic_filters = self.dynamic_filters.clone();
        let scan_fetched_fields: Vec<String> = self
            .deferred_fields
            .iter()
            .filter(|d| d.fetch_at_scan)
            .map(|d| d.name.clone())
            .collect();
        let assigned_partition_segments = self.partition_segments.clone();

        let vector_routing = if self.vector_order_by().is_some() && is_parallel {
            crate::postgres::customscan::mpp::try_run_on_main_thread(|token| {
                scan_state
                    .get(token)
                    .reader
                    .vector_routing_plan
                    .clone()
                    .map(|plan| VectorRouting::Shared(plan, Default::default()))
                    .ok_or_else(|| {
                        DataFusionError::Internal(
                            "shared vector scan requires a prepared global routing plan".into(),
                        )
                    })
            })?
        } else {
            VectorRouting::Local
        };

        let vector_metrics = (self.vector_order_by().is_some()
            && collects_vector_metrics(context.session_config()))
        .then(|| VectorScanMetrics::new(&self.metrics, target_partition));

        let stream_ctx = ScanStreamContext {
            vector_metrics,
            vector_filtered: !self.resolved_query.is_match_all(),
            vector_routing,
            scan_state,
            parallel_state,
            range_boundaries,
            assigned_partition_segments,
            assigned_segments,
            target_partition,
            schema,
            dynamic_filters,
            scan_fetched_fields,
            plan_metrics,
            baseline_metrics,
            rows_scanned,
            rows_pruned,
        };

        let stream: Pin<Box<dyn Stream<Item = Result<RecordBatch>>>> = match lazy_sort {
            Some(lazy_sort) => Box::pin(build_lazy_sort_stream(
                stream_ctx,
                lazy_sort,
                self.topk_retry_state.clone(),
            )),
            None => Box::pin(build_standard_stream(stream_ctx)),
        };

        // SAFETY: `build_standard_stream` and `build_lazy_sort_stream` wrap their Postgres/Tantivy
        // resources in `MainThread` and execute all FFI/reader work via `run_on_main_thread`,
        // while `UnsafeSendStream` drops the stream on the main thread via `drop_on_main_thread`.
        let send_stream = unsafe {
            UnsafeSendStream::new(stream, self.properties.eq_properties.schema().clone())
        };
        Ok(Box::pin(send_stream))
    }
}

pub(super) struct ScanStreamContext {
    /// Where a vector Top-K publishes its statistics, when EXPLAIN ANALYZE asked for them.
    pub(super) vector_metrics: Option<VectorScanMetrics>,
    /// Whether the scan's own query filters the vector search.
    pub(super) vector_filtered: bool,
    pub(super) vector_routing: VectorRouting,
    pub(super) scan_state: Box<crate::postgres::customscan::mpp::MainThread<ScanState>>,
    pub(super) parallel_state:
        Option<crate::postgres::customscan::mpp::MainThread<*mut ParallelScanState>>,
    pub(super) range_boundaries: Option<RangePartitioning>,
    pub(super) assigned_partition_segments: Option<PartitionSegments>,
    pub(super) assigned_segments: Option<Vec<SegmentId>>,
    pub(super) target_partition: usize,
    pub(super) schema: SchemaRef,
    pub(super) dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    pub(super) scan_fetched_fields: Vec<String>,
    pub(super) plan_metrics: ExecutionPlanMetricsSet,
    pub(super) baseline_metrics: BaselineMetrics,
    pub(super) rows_scanned: Option<Count>,
    pub(super) rows_pruned: Option<Count>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PushdownMetricState {
    NotPushed,
    PendingRecord,
    Recorded,
}

struct PushdownMetricChannel {
    metric_prefix: &'static str,
    sink: Arc<AtomicU8>,
    state: PushdownMetricState,
}

impl PushdownMetricChannel {
    fn new(metric_prefix: &'static str, pushed: bool, sink: Arc<AtomicU8>) -> Self {
        Self {
            metric_prefix,
            sink,
            state: if pushed {
                PushdownMetricState::PendingRecord
            } else {
                PushdownMetricState::NotPushed
            },
        }
    }

    fn is_pushed(&self) -> bool {
        self.state != PushdownMetricState::NotPushed
    }

    fn record(&mut self, plan_metrics: &ExecutionPlanMetricsSet, target_partition: usize, tag: u8) {
        let strategy =
            tantivy::query::StrategyTag::try_from(tag).unwrap_or(tantivy::query::StrategyTag::None);
        let metric_name = if matches!(strategy, tantivy::query::StrategyTag::None) {
            self.metric_prefix.to_string()
        } else {
            format!("{}_{}", self.metric_prefix, strategy_name(strategy))
        };
        MetricBuilder::new(plan_metrics)
            .counter(metric_name, target_partition)
            .add(1);
        self.state = PushdownMetricState::Recorded;
    }

    fn flush(
        &mut self,
        plan_metrics: &ExecutionPlanMetricsSet,
        target_partition: usize,
        exhausted: bool,
    ) {
        if self.state != PushdownMetricState::PendingRecord {
            return;
        }
        let tag = self.sink.load(Ordering::Relaxed);
        if tag > 0 || exhausted {
            self.record(plan_metrics, target_partition, tag);
        }
    }

    fn flush_ra(&mut self, plan_metrics: &ExecutionPlanMetricsSet, target_partition: usize) {
        if self.state == PushdownMetricState::Recorded {
            return;
        }
        let tag = self.sink.load(Ordering::Relaxed);
        if tag > 0 {
            self.record(plan_metrics, target_partition, tag);
        }
    }
}

pub(super) struct FilterStepMetrics {
    inlist: PushdownMetricChannel,
    hash: PushdownMetricChannel,
    /// The highest score threshold pushed into the scorer, registered once one is pushed.
    score_threshold: Option<MaxFloatGaugeMetric>,
    flushed_rows_scanned: usize,
    flushed_rows_pruned: usize,
}

impl FilterStepMetrics {
    pub(super) fn init(
        reader: &mut SearchIndexReader,
        scan_schema: &Schema,
        dynamic_filters: &mut Vec<Arc<dyn PhysicalExpr>>,
        linear_fallback: InListLinearFallback,
    ) -> Self {
        // Optimized Search Integration:
        // Initialize the search inside the stream so that for HashJoin this block is
        // evaluated lazily during the first `poll_next`, after the build side has completed
        // and dynamic filters are published.
        let inlist_sink = Arc::new(AtomicU8::new(0));
        let hash_sink = Arc::new(AtomicU8::new(0));
        let outcome = if !dynamic_filters.is_empty() {
            try_dynamic_filter_pushdown(
                reader,
                scan_schema,
                dynamic_filters,
                DynamicFilterStrategySinks::new(Some(inlist_sink.clone()), Some(hash_sink.clone())),
                linear_fallback,
            )
        } else {
            DynamicFilterPushdownOutcome::default()
        };
        Self {
            inlist: PushdownMetricChannel::new(
                "dynamic_filter_pushdown",
                outcome.inlist,
                inlist_sink,
            ),
            hash: PushdownMetricChannel::new(
                "dynamic_filter_pushdown_hash",
                outcome.hash,
                hash_sink,
            ),
            score_threshold: None,
            flushed_rows_scanned: 0,
            flushed_rows_pruned: 0,
        }
    }

    pub(super) fn any_pushed(&self) -> bool {
        self.inlist.is_pushed() || self.hash.is_pushed()
    }

    pub(super) fn inlist_sink(&self) -> Arc<AtomicU8> {
        Arc::clone(&self.inlist.sink)
    }

    pub(super) fn flush(
        &mut self,
        scanner: &Scanner,
        plan_metrics: &ExecutionPlanMetricsSet,
        target_partition: usize,
        rows_scanned: &Option<Count>,
        rows_pruned: &Option<Count>,
        exhausted: bool,
    ) {
        self.inlist.flush(plan_metrics, target_partition, exhausted);
        self.hash.flush(plan_metrics, target_partition, exhausted);

        if let Some(threshold) = scanner.max_pushed_score_threshold {
            self.record_score_threshold(plan_metrics, target_partition, threshold);
        }

        if let Some(counter) = rows_scanned {
            let delta = scanner.pre_filter_rows_scanned - self.flushed_rows_scanned;
            if delta > 0 {
                counter.add(delta);
                self.flushed_rows_scanned = scanner.pre_filter_rows_scanned;
            }
        }
        if let Some(counter) = rows_pruned {
            let delta = scanner.pre_filter_rows_pruned - self.flushed_rows_pruned;
            if delta > 0 {
                counter.add(delta);
                self.flushed_rows_pruned = scanner.pre_filter_rows_pruned;
            }
        }
    }

    pub(super) fn flush_ra(
        &mut self,
        scanner: &Scanner,
        plan_metrics: &ExecutionPlanMetricsSet,
        target_partition: usize,
        rows_scanned: &Option<Count>,
        rows_pruned: &Option<Count>,
        ra_score_threshold: Option<Score>,
    ) {
        self.inlist.flush_ra(plan_metrics, target_partition);
        if let Some(threshold) = ra_score_threshold {
            self.record_score_threshold(plan_metrics, target_partition, threshold);
        }
        self.flush(
            scanner,
            plan_metrics,
            target_partition,
            rows_scanned,
            rows_pruned,
            false,
        );
    }

    /// Records `threshold` in `dynamic_filter_pushdown_score`, which displays the highest score
    /// threshold that a Top K dynamic filter pushed into the scorer. Thresholds only rise, so
    /// that is the last one.
    fn record_score_threshold(
        &mut self,
        plan_metrics: &ExecutionPlanMetricsSet,
        target_partition: usize,
        threshold: Score,
    ) {
        self.score_threshold
            .get_or_insert_with(|| {
                MetricBuilder::new(plan_metrics)
                    .with_partition(target_partition)
                    .max_float_gauge("dynamic_filter_pushdown_score")
            })
            .set_max(f64::from(threshold));
    }
}

/// Builds the standard segment-by-segment stream for a `PgSearchScanPlan` when `lazy_sort` is `None`.
fn build_standard_stream(ctx: ScanStreamContext) -> impl Stream<Item = Result<RecordBatch>> {
    let ScanStreamContext {
        vector_metrics: _,
        vector_filtered: _,
        vector_routing: _,
        mut scan_state,
        parallel_state,
        range_boundaries,
        assigned_partition_segments,
        assigned_segments,
        target_partition,
        schema,
        mut dynamic_filters,
        scan_fetched_fields,
        plan_metrics,
        baseline_metrics,
        rows_scanned,
        rows_pruned,
    } = ctx;

    let mut scanner: crate::postgres::customscan::mpp::MainThread<Option<Scanner>> =
        crate::postgres::customscan::mpp::MainThread::new(None);
    let mut score_column_schema_idx: Option<usize> = None;

    async_stream::try_stream! {
        let (mut filter_metrics, mut segment_pruner) =
            crate::postgres::customscan::mpp::try_run_on_main_thread(|token| -> Result<_> {
                let ss = scan_state.get_mut(token);
                let segment_pruner = DynamicSegmentPruner::new(
                    &dynamic_filters,
                    &schema,
                    &ss.scanner_config.which_fast_fields,
                    &ss.reader,
                );
                let filter_metrics = FilterStepMetrics::init(
                    &mut ss.reader,
                    &schema,
                    &mut dynamic_filters,
                    InListLinearFallback::KeepAsPreFilter,
                );

                score_column_schema_idx = ss
                    .scanner_config
                    .which_fast_fields
                    .iter()
                    .position(|wff| wff.is_score());
                let need_scores = score_column_schema_idx.is_some();

                let search_results = if let Some(range_boundaries) = &range_boundaries {
                    // In range-partitioned mode, each partition searches segments classified by
                    // their bounds: fully included segments omit the partition RangeQuery,
                    // while partially included segments retain it.
                    let partition_segments = assigned_partition_segments.unwrap_or_else(|| {
                        segments_for_partition(&ss.reader, range_boundaries, target_partition)
                    });

                    ss.reader.search_segments_with_range_filter(
                        &partition_segments,
                        &range_boundaries.partition_bounds(target_partition),
                    )
                } else if let Some(segments) = assigned_segments {
                    ss.reader.search_segments(segments.into_iter())
                } else {
                    // Standard mode delegates to the parallel state if present
                    match parallel_state.as_ref().map(|ps| *ps.get(token)) {
                        Some(ps) => {
                            ss.reader
                                .search_lazy(ps, ss.source_idx, ss.planner_estimated_rows)
                        }
                        // No shared scan state even though the plan may carry per-source claim
                        // markers: the serial fallback (size gate, short launch). The plan was
                        // built while MPP was eligible but executes as a plain serial scan, so
                        // search everything. Two takers are legitimate here: the leader's serial
                        // fallback, and a parallel-safe scan replicated whole into a PG worker
                        // (each worker runs the full serial plan, so a full search is correct).
                        // MPP-dispatched fragments cannot land here: their decode always injects
                        // the state, and the worker entrypoint errors when the DSM lacks it.
                        None => ss.reader.search(),
                    }
                };
                let mut new_scanner = Scanner::new(
                    search_results,
                    ss.scanner_config.batch_size_hint,
                    std::mem::take(&mut ss.scanner_config.which_fast_fields),
                    ss.scanner_config.heap_relid,
                );
                new_scanner.register_tagged_queries(
                    &ss.scanner_config.scan_mode,
                    &ss.reader,
                    need_scores,
                )?;
                let df_batch_size = crate::gucs::dynamic_filter_batch_size();
                if df_batch_size > 0 {
                    new_scanner.set_batch_size(df_batch_size as usize);
                } else if ss.visibility.is_remote_with_dirty_blocks()
                    && ss.scanner_config.batch_size_hint.is_none()
                    && unsafe { pg_sys::work_mem >= 4096 }
                {
                    // Amortize CoordinatorVisibilityService RPC roundtrips and coordinator buffer
                    // locks on remote dirty eager scans (at 0.5% dirty, 8192-doc batches only
                    // accumulate ~40-55 dirty CTIDs per RPC; 65536 raises that 8x while staying
                    // under MAX_BATCH_SIZE).
                    const REMOTE_DIRTY_SCAN_BATCH_SIZE: usize = 65_536;
                    new_scanner.ensure_min_batch_size(REMOTE_DIRTY_SCAN_BATCH_SIZE);
                }
                if !scan_fetched_fields.is_empty() {
                    new_scanner.fetch_ordinals_in_scan(&scan_fetched_fields);
                }
                *scanner.get_mut(token) = Some(new_scanner);
                Ok((filter_metrics, segment_pruner))
            })?;
        let mut segments_pruned_dynamic = None;
        // The segment being read was kept by the current snapshot: re-check it only after a
        // rebuild. A rejected segment is dropped by the scanner and never offered again.
        let mut kept_segment: Option<SegmentOrdinal> = None;

        // Rebuild `PreFilter`s only on the first batch or when an incomplete dynamic filter
        // publishes a new expression. Reusing `pre_filters` across batches while filters are
        // unchanged avoids re-walking the filter AST on every batch and preserves each
        // `PreFilter`'s per-segment rewritten expression cache.
        //
        // `DynamicFilterTracking::classify` walks each filter tree once and subscribes only to
        // still-incomplete `DynamicFilterPhysicalExpr`s: filters rewritten to static
        // expressions by `try_dynamic_filter_pushdown` (`Static`) or already marked complete by
        // a finished `HashJoinExec` build (`AllComplete`) produce no tracker, and
        // `DynamicFilterTracker::changed` automatically drops subscriptions as filters complete.
        let mut filter_trackers: Option<Vec<DynamicFilterTracker>> = None;
        let mut pre_filters: Vec<PreFilter> = Vec::new();
        let mut score_threshold: Option<Score> = None;
        let mut remote_vis_metrics = RemoteVisMetricFlusher::default();
        loop {
            // `block_on_next` holds interrupts while this stream runs, so the scanner's own
            // checks can't fire. Bail out instead and let the caller act on the interrupt
            // once `block_on` has returned.
            check_for_cancel()?;

            let batch_opt =
                crate::postgres::customscan::mpp::try_run_on_main_thread(|token| -> Result<Option<RecordBatch>> {
                    let ss = scan_state.get_mut(token);
                    let scanner = scanner.get_mut(token).as_mut().expect("scanner initialized");
                    let timer = baseline_metrics.elapsed_compute().timer();
                    if !dynamic_filters.is_empty() {
                        // Subscribe (on the first batch) or poll `changed()` (on subsequent batches)
                        // *before* calling `build_filters` so an update cannot land between reading
                        // `current()` and recording the observed generation. Use `fold` rather than
                        // `any` so every tracker advances its observed generation before `build_filters`
                        // reads `current()` across all filters.
                        let should_rebuild = match &mut filter_trackers {
                            None => {
                                filter_trackers = Some(
                                    dynamic_filters
                                        .iter()
                                        .filter_map(|df| match DynamicFilterTracking::classify(df) {
                                            DynamicFilterTracking::Watching(tracker) => Some(tracker),
                                            DynamicFilterTracking::Static
                                            | DynamicFilterTracking::AllComplete => None,
                                        })
                                        .collect(),
                                );
                                true
                            }
                            Some(trackers) => trackers
                                .iter_mut()
                                .fold(false, |changed, tracker| changed | tracker.changed()),
                        };
                        if should_rebuild {
                            (pre_filters, score_threshold) =
                                build_filters(&dynamic_filters, &schema, score_column_schema_idx)?;
                        }
                    }
                    let pre_filters_wrapper = if pre_filters.is_empty() {
                        None
                    } else {
                        Some(crate::scan::pre_filter::PreFilters {
                            filters: &pre_filters,
                            schema: &schema,
                        })
                    };

                    if scanner.can_pushdown_score_threshold() {
                        scanner.set_score_threshold(score_threshold);
                    }
                    let rebuilt = segment_pruner
                        .as_mut()
                        .is_some_and(DynamicSegmentPruner::refresh);
                    let mut skipped = 0;
                    let next_batch = scanner.next(
                        &ss.ffhelper,
                        &mut ss.visibility,
                        pre_filters_wrapper.as_ref(),
                        |segment| {
                            let Some(pruner) = segment_pruner.as_ref() else {
                                return true;
                            };
                            if !rebuilt && kept_segment == Some(segment) {
                                return true;
                            }
                            let keep = pruner.can_match(&ss.reader, segment);
                            if keep {
                                kept_segment = Some(segment);
                            } else {
                                skipped += 1;
                            }
                            keep
                        },
                    )?;
                    timer.done();
                    // Publish before yielding, so a parent LIMIT cannot hide skips.
                    if skipped > 0 {
                        segments_pruned_dynamic
                            .get_or_insert_with(|| {
                                MetricBuilder::new(&plan_metrics)
                                    .counter("segments_pruned_dynamic", target_partition)
                            })
                            .add(skipped);
                    }
                    check_for_cancel()?;

                    let exhausted = next_batch.is_none();
                    filter_metrics.flush(
                        scanner,
                        &plan_metrics,
                        target_partition,
                        &rows_scanned,
                        &rows_pruned,
                        exhausted,
                    );
                    remote_vis_metrics.flush(
                        &plan_metrics,
                        target_partition,
                        ss.visibility.remote_visibility_counters(),
                    );

                    Ok(next_batch.map(|batch| batch.to_record_batch(&schema)))
                })?;

            match batch_opt {
                Some(record_batch) => {
                    yield record_batch.record_output(&baseline_metrics);
                }
                None => break,
            }
        }
        baseline_metrics.done();
    }
}

/// Evaluate the current dynamic filter expressions and convert them into
/// [`PreFilter`]s that the `Scanner` can apply before column materialization.
///
/// While doing that, we also attempt to extract a top-k score threshold if one exists.
/// We process the threshold-containing expression as we do the rest of the expressions.
/// The threshold-containing expression may be top-level, so we need to allow for
/// the rest of the expression to be applied.
///
/// This is re-invoked whenever any `DynamicFilterTracker::changed()` reports an update so that
/// tightening thresholds (e.g. from Top K) are picked up on the next batch while keeping
/// per-segment expression caches intact across batches when the filter has not changed.
///
/// Only filter predicates that can be lowered to fast-field or term-ordinal
/// comparisons are retained. Anything else (unsupported types, non-comparison
/// operators) is silently dropped — the parent operator is still responsible
/// for enforcing the full predicate, so correctness is not affected.
pub(super) fn build_filters(
    dynamic_filters: &[Arc<dyn PhysicalExpr>],
    schema: &SchemaRef,
    score_col_schema_idx: Option<usize>,
) -> datafusion::error::Result<(Vec<PreFilter>, Option<Score>)> {
    let mut filters = Vec::new();
    let mut score_threshold = None;
    for df in dynamic_filters {
        if let Some(dynamic) = df.downcast_ref::<DynamicFilterPhysicalExpr>() {
            let current_expr = dynamic.current()?;
            collect_filters(
                &current_expr,
                schema,
                &mut filters,
                score_col_schema_idx,
                &mut score_threshold,
            )?;
        } else {
            collect_filters(
                df,
                schema,
                &mut filters,
                score_col_schema_idx,
                &mut score_threshold,
            )?;
        }
    }
    Ok((filters, score_threshold))
}

/// A wrapper that implements `Send` for a stream whose inner Tantivy/Postgres state is accessed
/// exclusively on the Postgres main thread via `run_on_main_thread` and dropped on the main
/// thread via `drop_on_main_thread`.
///
/// The inner stream is heap-pinned (`Pin<Box<T>>`) at construction so `Drop` can transfer the
/// `Box` pointer to `drop_on_main_thread` without ever moving a pinned `!Unpin` `async_stream`
/// coroutine after it has been polled (preserving self-referential pointers across cancellation).
pub struct UnsafeSendStream<T: 'static> {
    stream: Option<Pin<Box<T>>>,
    schema: SchemaRef,
    failed: bool,
}

impl<T: 'static> UnsafeSendStream<T> {
    pub unsafe fn new(stream: T, schema: SchemaRef) -> Self {
        Self {
            stream: Some(Box::pin(stream)),
            schema,
            failed: false,
        }
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only forwards the pinned
// heap box to `drop_on_main_thread`, where its own `Drop` impls handle unwinding and process exit.
impl<T: 'static> Drop for UnsafeSendStream<T> {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            crate::postgres::customscan::mpp::drop_on_main_thread(stream);
        }
    }
}

unsafe impl<T: 'static> Send for UnsafeSendStream<T> {}

impl<T: Stream<Item = Result<RecordBatch>> + 'static> Stream for UnsafeSendStream<T> {
    type Item = Result<RecordBatch>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(None);
        }
        let Some(stream) = this.stream.as_mut() else {
            return Poll::Ready(None);
        };
        let poll = match crate::postgres::customscan::mpp::catch_worker_panic(|| {
            Ok(stream.as_mut().poll_next(cx))
        }) {
            Ok(poll) => poll,
            Err(err) => Poll::Ready(Some(Err(err))),
        };
        if matches!(poll, Poll::Ready(Some(Err(_)))) {
            this.failed = true;
        }
        poll
    }
}

impl<T: Stream<Item = Result<RecordBatch>> + 'static> RecordBatchStream for UnsafeSendStream<T> {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

/// Caps a `PgSearchScanPlan` or `RankJoinExec` stage at its `output_partitioning().partition_count()`
/// tasks: `1` task for single-partition (`CollectLeft` / `Shared` lazy-sort) plans so all
/// components of a non-co-partitioned rank join execute in a single task, and `N` tasks for
/// range-partitioned (`Partitioned` / `RangePartitioned`) plans.
pub fn pg_search_scan_desired_task_count(
    ev: DesiredTaskCountEvent,
) -> Option<datafusion::error::Result<DesiredTaskCountEventResponse>> {
    if !ev.plan.is::<crate::scan::rank_join_exec::RankJoinExec>()
        && !ev.plan.is::<PgSearchScanPlan>()
    {
        return None;
    }
    let partition_count = ev.plan.properties().output_partitioning().partition_count();
    let partition_count = NonZeroUsize::new(partition_count)?;
    // `maximum` rather than `desired`: `partition_count` is already clamped to the number
    // of physical index segments (when range partitioning is off). A single segment cannot
    // be concurrently scanned by multiple workers, so scaling the stage past it would just
    // starve tasks with useless setup work (like building empty hash tables) for zero rows.
    Some(Ok(DesiredTaskCountEventResponse::max(
        partition_count,
        partition_count.get(),
    )))
}

/// Longest-Processing-Time-first (LPT) bin packing of weighted segments across `num_buckets`
/// buckets. Sorts descending by `(weight, segment_id)` for deterministic tie-breaking, then
/// places each segment into the bucket with the smallest current total weight.
pub fn lpt_partition_segments(
    segments: &[(SegmentId, u64)],
    num_buckets: usize,
) -> Vec<Vec<SegmentId>> {
    if num_buckets == 0 {
        return Vec::new();
    }
    let mut sorted = segments.to_vec();
    sorted.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let mut buckets: Vec<Vec<SegmentId>> = vec![Vec::new(); num_buckets];
    let mut loads: Vec<u64> = vec![0; num_buckets];
    for (seg_id, weight) in sorted {
        let target = loads
            .iter()
            .enumerate()
            .min_by_key(|&(idx, &load)| (load, idx))
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        buckets[target].push(seg_id);
        loads[target] = loads[target].saturating_add(weight);
    }
    buckets
}

struct ScanRemoteClassification {
    immutable_view: SegmentView,
    immutable_ids: HashSet<SegmentId>,
    has_mutable_segments: bool,
    all_immutable_all_visible: bool,
    max_dirty_fraction: f64,
    defer_visibility: bool,
    checks_visibility: bool,
    coord_vm: CoordinatorVisibilityMap,
    local_only: Vec<(SegmentId, u64)>,
    remote_eligible: Vec<(SegmentId, u64)>,
}

impl ScanRemoteClassification {
    fn visibility_for_segments(&self, segments: &[SegmentId]) -> RemoteScanVisibility {
        if !self.checks_visibility || self.defer_visibility {
            return RemoteScanVisibility::Skip;
        }
        let allowed: HashSet<SegmentId> = segments.iter().copied().collect();
        let filtered = self.coord_vm.filter_segments(&allowed);
        if filtered.is_all_visible() {
            RemoteScanVisibility::Skip
        } else {
            RemoteScanVisibility::CoordinatorVm(filtered)
        }
    }
}

fn classify_scan_segments_for_remote(scan: &PgSearchScanPlan) -> Option<ScanRemoteClassification> {
    let force_local = scan.resolved_query().has_heap_filters() || scan.vector_order_by().is_some();
    let dirty_pin_threshold = crate::gucs::distributed_dirty_pin_threshold();
    let mut state_guard = scan.state.lock().unwrap();
    run_on_main_thread(|token| {
        let scan_state = match &mut *state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. }
            | ExecutionState::AssignedSegments { scan_state, .. } => scan_state.get_mut(token),
            ExecutionState::Consumed | ExecutionState::Uninitialized => return None,
        };
        let full_view = scan_state.reader.segment_view();
        let immutable_view = full_view.immutable_prefix();
        let immutable_ids: HashSet<SegmentId> = immutable_view.ids().collect();
        let has_mutable_segments = immutable_view.len() < full_view.len();
        let checks_visibility = scan_state.visibility.checks_visibility();
        let defer_visibility = scan_state
            .scanner_config
            .which_fast_fields
            .iter()
            .any(|wff| matches!(wff, WhichFastField::DeferredCtid(_)));

        let mut local_only = Vec::new();
        let mut remote_eligible = Vec::new();
        let mut immutable_meta: Vec<(SegmentOrdinal, SegmentId, u64)> =
            Vec::with_capacity(immutable_ids.len());

        for (seg_ord, seg_reader) in scan_state.reader.segment_readers().iter().enumerate() {
            let seg_id = seg_reader.segment_id();
            let weight = u64::from(seg_reader.max_doc());
            if !immutable_ids.contains(&seg_id) {
                local_only.push((seg_id, weight));
            } else {
                immutable_meta.push((seg_ord as SegmentOrdinal, seg_id, weight));
            }
        }

        let immutable_ords: Vec<SegmentOrdinal> =
            immutable_meta.iter().map(|&(ord, _, _)| ord).collect();
        let captured = scan_state
            .visibility
            .capture_table_visibility_map(&immutable_ords)
            .ok()?;

        let mut all_immutable_all_visible = true;
        let mut max_dirty_fraction = 0.0f64;

        for ((_, seg_id, weight), (_, seg_is_all_visible, dirty_frac)) in
            immutable_meta.into_iter().zip(captured.segment_summaries)
        {
            all_immutable_all_visible &= seg_is_all_visible;
            let eff_dirty_frac = dirty_frac.unwrap_or(1.0);
            if eff_dirty_frac > max_dirty_fraction {
                max_dirty_fraction = eff_dirty_frac;
            }
            let is_remote_eligible = !force_local
                && (!checks_visibility
                    || defer_visibility
                    || seg_is_all_visible
                    || dirty_pin_threshold >= 1.0
                    || dirty_frac.is_some_and(|frac| frac < dirty_pin_threshold));
            if is_remote_eligible {
                remote_eligible.push((seg_id, weight));
            } else {
                local_only.push((seg_id, weight));
            }
        }
        Some(ScanRemoteClassification {
            immutable_view,
            immutable_ids,
            has_mutable_segments,
            all_immutable_all_visible,
            max_dirty_fraction,
            defer_visibility,
            checks_visibility,
            coord_vm: captured.coord_vm,
            local_only,
            remote_eligible,
        })
    })
}

/// Quickly checks whether a `RangePartitioned` scan has mutable segments covering every partition
/// (or unsupported remote features), allowing `pg_search_scan_scale_up_leaf_node` to emit
/// `CoordinatorOnly` variants without touching Postgres's visibility map.
fn try_short_circuit_local_range_variants(
    scan: &PgSearchScanPlan,
    task_count: usize,
) -> Option<Vec<Arc<dyn ExecutionPlan>>> {
    let force_local = scan.resolved_query().has_heap_filters() || scan.vector_order_by().is_some();
    let (immutable_ids, has_mutable_segments) = {
        let mut state_guard = scan.state.lock().unwrap();
        if !matches!(*state_guard, ExecutionState::RangePartitioned { .. }) {
            return None;
        }
        run_on_main_thread(|token| {
            let ExecutionState::RangePartitioned { scan_state, .. } = &mut *state_guard else {
                unreachable!()
            };
            let full_view = scan_state.get_mut(token).reader.segment_view();
            let immutable_view = full_view.immutable_prefix();
            let has_mutable = immutable_view.len() < full_view.len();
            let ids: HashSet<SegmentId> = immutable_view.ids().collect();
            (ids, has_mutable)
        })
    };
    if !force_local && !has_mutable_segments {
        return None;
    }
    let mut variants: Vec<PgSearchScanPlan> = Vec::with_capacity(task_count);
    let mut all_blocked = true;
    for i in 0..task_count {
        let mut variant = (*scan.with_assigned_partition(i)).clone();
        variant.has_mutable_segments = has_mutable_segments;
        variant.all_segments_remote_eligible = false;
        variant.remote_placement = RemotePlacement::CoordinatorOnly;
        if !force_local {
            let partition_all_immutable = variant.partition_segments.as_ref().is_some_and(|ps| {
                ps.included
                    .iter()
                    .chain(&ps.partially_included)
                    .all(|id| immutable_ids.contains(id))
            });
            if partition_all_immutable {
                all_blocked = false;
                break;
            }
        }
        variants.push(variant);
    }
    all_blocked.then(|| {
        variants
            .into_iter()
            .map(|v| Arc::new(v) as Arc<dyn ExecutionPlan>)
            .collect()
    })
}

/// Replaces a `PgSearchScanPlan` leaf with per-task variants once its stage's task
/// count is final. One partition per task is the distributed contract: the plan is
/// repartitioned so the counts match, and each variant consumes exactly its own
/// partition. The split points cap the count, so no task is empty.
pub fn pg_search_scan_scale_up_leaf_node(
    ev: ScaleUpLeafNodeEvent,
) -> Option<datafusion::error::Result<ScaleUpLeafNodeEventResponse>> {
    let scan_plan = ev.plan.downcast_ref::<PgSearchScanPlan>()?;

    let scale = || -> datafusion::error::Result<ScaleUpLeafNodeEventResponse> {
        let current_partitions = ev.plan.properties().output_partitioning().partition_count();
        let final_plan = if ev.task_count != current_partitions {
            scan_plan.repartition(ev.task_count)?
        } else {
            Arc::clone(ev.plan)
        };

        // Downcast back because repartition returns `Arc<dyn ExecutionPlan>`
        let final_scan_plan = final_plan.downcast_ref::<PgSearchScanPlan>().unwrap();

        let is_remote_mode = ev
            .session_config
            .get_extension::<RemotePlanConfig>()
            .is_some();
        if !is_remote_mode {
            // Assign each task its explicit execution partition to ensure it is the only one
            // executing it.
            let variants = (0..ev.task_count)
                .map(|i| final_scan_plan.with_assigned_partition(i) as Arc<dyn ExecutionPlan>)
                .collect::<Vec<_>>();

            return Ok(ScaleUpLeafNodeEventResponse::new(Arc::new(
                datafusion_distributed::DistributedLeafExec::try_new(final_plan, variants)?,
            )));
        }

        if let Some(variants) =
            try_short_circuit_local_range_variants(final_scan_plan, ev.task_count)
        {
            return Ok(ScaleUpLeafNodeEventResponse::new(Arc::new(
                datafusion_distributed::DistributedLeafExec::try_new(final_plan, variants)?,
            )));
        }

        let Some(class) = classify_scan_segments_for_remote(final_scan_plan) else {
            let variants = (0..ev.task_count)
                .map(|i| final_scan_plan.with_assigned_partition(i) as Arc<dyn ExecutionPlan>)
                .collect::<Vec<_>>();
            return Ok(ScaleUpLeafNodeEventResponse::new(Arc::new(
                datafusion_distributed::DistributedLeafExec::try_new(final_plan, variants)?,
            )));
        };

        let all_remote_eligible = class.local_only.is_empty();
        let remote_eligible_ids: HashSet<SegmentId> =
            class.remote_eligible.iter().map(|(id, _)| *id).collect();
        let is_range_partitioned = matches!(
            *final_scan_plan.state.lock().unwrap(),
            ExecutionState::RangePartitioned { .. }
        );

        let variants: Vec<Arc<dyn ExecutionPlan>> = if is_range_partitioned {
            (0..ev.task_count)
                .map(|i| {
                    let mut variant = (*final_scan_plan.with_assigned_partition(i)).clone();
                    variant.all_segments_remote_eligible =
                        !class.has_mutable_segments && class.all_immutable_all_visible;
                    variant.has_mutable_segments = class.has_mutable_segments;
                    let can_run_remote = variant.partition_segments.as_ref().is_some_and(|ps| {
                        ps.included
                            .iter()
                            .chain(&ps.partially_included)
                            .all(|id| remote_eligible_ids.contains(id))
                    });
                    if can_run_remote {
                        let active_segs: Vec<SegmentId> = variant
                            .partition_segments
                            .as_ref()
                            .map(|ps| {
                                ps.included
                                    .iter()
                                    .chain(&ps.partially_included)
                                    .copied()
                                    .collect()
                            })
                            .unwrap_or_default();
                        if let Some(ps) = variant.partition_segments.as_mut() {
                            ps.pruned.retain(|id| class.immutable_ids.contains(id));
                        }
                        variant.remote_placement = RemotePlacement::RemoteEligible {
                            segment_view: class.immutable_view.entries().to_vec(),
                            visibility: class.visibility_for_segments(&active_segs),
                        };
                    } else {
                        variant.remote_placement = RemotePlacement::CoordinatorOnly;
                    }
                    Arc::new(variant) as Arc<dyn ExecutionPlan>
                })
                .collect()
        } else if final_scan_plan
            .lazy_sort
            .as_ref()
            .is_some_and(|ls| ls.parallel_mode == LazyParallelMode::Unpartitioned)
        {
            // Unpartitioned lazy-sort (e.g. RankJoin CollectLeft) runs all segments in one task.
            let all_segments: Vec<SegmentId> = class
                .local_only
                .iter()
                .chain(&class.remote_eligible)
                .map(|(id, _)| *id)
                .collect();
            let placement = if all_remote_eligible && !all_segments.is_empty() {
                RemotePlacement::RemoteEligible {
                    segment_view: class.immutable_view.entries().to_vec(),
                    visibility: class.visibility_for_segments(&all_segments),
                }
            } else {
                RemotePlacement::CoordinatorOnly
            };
            (0..ev.task_count)
                .map(|i| {
                    let (segs, place) = if i == 0 {
                        (all_segments.clone(), placement.clone())
                    } else {
                        (Vec::new(), RemotePlacement::CoordinatorOnly)
                    };
                    final_scan_plan.with_assigned_segments(
                        i,
                        segs,
                        place,
                        !class.has_mutable_segments && class.all_immutable_all_visible,
                        class.has_mutable_segments,
                    ) as Arc<dyn ExecutionPlan>
                })
                .collect()
        } else if class.local_only.is_empty() {
            let buckets = lpt_partition_segments(&class.remote_eligible, ev.task_count);
            buckets
                .into_iter()
                .enumerate()
                .map(|(i, segs)| {
                    let placement = if segs.is_empty() {
                        RemotePlacement::CoordinatorOnly
                    } else {
                        RemotePlacement::RemoteEligible {
                            segment_view: class.immutable_view.entries().to_vec(),
                            visibility: class.visibility_for_segments(&segs),
                        }
                    };
                    final_scan_plan.with_assigned_segments(
                        i,
                        segs,
                        placement,
                        !class.has_mutable_segments && class.all_immutable_all_visible,
                        class.has_mutable_segments,
                    ) as Arc<dyn ExecutionPlan>
                })
                .collect()
        } else if ev.task_count <= 1 {
            let all_segments: Vec<SegmentId> = class
                .local_only
                .iter()
                .chain(&class.remote_eligible)
                .map(|(id, _)| *id)
                .collect();
            vec![final_scan_plan.with_assigned_segments(
                0,
                all_segments,
                RemotePlacement::CoordinatorOnly,
                !class.has_mutable_segments && class.all_immutable_all_visible,
                class.has_mutable_segments,
            ) as Arc<dyn ExecutionPlan>]
        } else {
            // Bucket 0 stays on the coordinator for mutable and heavily-dirty segments;
            // buckets 1..task_count receive LPT-packed remote-eligible immutable segments.
            let local_segs: Vec<SegmentId> = class.local_only.iter().map(|(id, _)| *id).collect();
            let remote_buckets = lpt_partition_segments(&class.remote_eligible, ev.task_count - 1);
            let mut out = Vec::with_capacity(ev.task_count);
            out.push(final_scan_plan.with_assigned_segments(
                0,
                local_segs,
                RemotePlacement::CoordinatorOnly,
                !class.has_mutable_segments && class.all_immutable_all_visible,
                class.has_mutable_segments,
            ) as Arc<dyn ExecutionPlan>);
            for (idx, segs) in remote_buckets.into_iter().enumerate() {
                let placement = if segs.is_empty() {
                    RemotePlacement::CoordinatorOnly
                } else {
                    RemotePlacement::RemoteEligible {
                        segment_view: class.immutable_view.entries().to_vec(),
                        visibility: class.visibility_for_segments(&segs),
                    }
                };
                out.push(final_scan_plan.with_assigned_segments(
                    idx + 1,
                    segs,
                    placement,
                    !class.has_mutable_segments && class.all_immutable_all_visible,
                    class.has_mutable_segments,
                ) as Arc<dyn ExecutionPlan>);
            }
            out
        };

        Ok(ScaleUpLeafNodeEventResponse::new(Arc::new(
            datafusion_distributed::DistributedLeafExec::try_new(final_plan, variants)?,
        )))
    };
    Some(scale())
}

/// Returns `true` if any operator within a specialized stage task plan (stopping at child
/// network boundaries) requires coordinator-local execution.
pub fn stage_task_requires_coordinator(
    plan: &Arc<dyn ExecutionPlan>,
    mutable_source_indices: &HashSet<usize>,
) -> bool {
    stage_task_index_requires_coordinator(plan, None, mutable_source_indices)
}

/// Returns `true` if task `task_idx` of a stage plan (containing [`DistributedLeafExec`]
/// wrappers when `task_idx` is `Some`, or already specialized when `None`) requires
/// coordinator-local execution.
pub fn stage_task_index_requires_coordinator(
    plan: &Arc<dyn ExecutionPlan>,
    task_idx: Option<usize>,
    mutable_source_indices: &HashSet<usize>,
) -> bool {
    use crate::postgres::customscan::joinscan::visibility_filter::VisibilityFilterExec;
    use crate::scan::segmented_topk_exec::SegmentedTopKExec;
    use crate::scan::tantivy_decode_exec::TantivyDecodeExec;
    use crate::scan::tantivy_fetch_exec::TantivyFetchExec;

    if plan.as_ref().as_network_boundary().is_some() {
        // Child stages behind a network boundary are routed independently.
        return false;
    }
    if let Some(leaf) = plan.downcast_ref::<datafusion_distributed::DistributedLeafExec>() {
        return match task_idx {
            Some(idx) => leaf.variants().get(idx).is_none_or(|variant| {
                stage_task_index_requires_coordinator(variant, Some(idx), mutable_source_indices)
            }),
            None => true,
        };
    }
    if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>()
        && scan.requires_coordinator()
    {
        return true;
    }
    if let Some(vis) = plan.downcast_ref::<VisibilityFilterExec>()
        && vis.requires_coordinator()
    {
        return true;
    }
    if !mutable_source_indices.is_empty() {
        if let Some(fetch) = plan.downcast_ref::<TantivyFetchExec>()
            && fetch.fetch_fields().iter().any(|f| {
                f.rebuild
                    .as_ref()
                    .and_then(|rb| rb.source_idx)
                    .is_some_and(|idx| mutable_source_indices.contains(&idx))
            })
        {
            return true;
        }
        if let Some(decode) = plan.downcast_ref::<TantivyDecodeExec>()
            && decode.deferred_fields().iter().any(|f| {
                f.rebuild
                    .as_ref()
                    .and_then(|rb| rb.source_idx)
                    .is_some_and(|idx| mutable_source_indices.contains(&idx))
            })
        {
            return true;
        }
        if let Some(topk) = plan.downcast_ref::<SegmentedTopKExec>()
            && topk.deferred_columns().iter().any(|f| {
                f.rebuild
                    .as_ref()
                    .and_then(|rb| rb.source_idx)
                    .is_some_and(|idx| mutable_source_indices.contains(&idx))
            })
        {
            return true;
        }
    }
    if let Some(fp) = plan.downcast_ref::<FilterPassthroughExec>() {
        return stage_task_index_requires_coordinator(fp.inner(), task_idx, mutable_source_indices);
    }
    plan.children()
        .into_iter()
        .any(|child| stage_task_index_requires_coordinator(child, task_idx, mutable_source_indices))
}

fn plan_has_remote_eligible_stage_task(
    node: &Arc<dyn ExecutionPlan>,
    mutable_source_indices: &HashSet<usize>,
) -> bool {
    if let Some(nb) = node.as_ref().as_network_boundary() {
        let stage = nb.input_stage();
        if let Some(stage_plan) = stage.local_plan() {
            let tasks = stage.task_count();
            if (0..tasks).any(|task_idx| {
                !stage_task_index_requires_coordinator(
                    stage_plan,
                    Some(task_idx),
                    mutable_source_indices,
                )
            }) {
                return true;
            }
            if plan_has_remote_eligible_stage_task(stage_plan, mutable_source_indices) {
                return true;
            }
        }
        return false;
    }
    if let Some(leaf) = node.downcast_ref::<datafusion_distributed::DistributedLeafExec>() {
        return leaf
            .variants()
            .iter()
            .any(|v| plan_has_remote_eligible_stage_task(v, mutable_source_indices));
    }
    if let Some(fp) = node.downcast_ref::<FilterPassthroughExec>() {
        return plan_has_remote_eligible_stage_task(fp.inner(), mutable_source_indices);
    }
    node.children()
        .into_iter()
        .any(|c| plan_has_remote_eligible_stage_task(c, mutable_source_indices))
}

/// Visit executable [`PgSearchScanPlan`] nodes without re-visiting `DistributedLeafExec::original()`
/// when per-task variants have already been materialized.
fn visit_executable_scan_nodes(
    plan: &Arc<dyn ExecutionPlan>,
    visit: &mut impl FnMut(&PgSearchScanPlan),
) {
    if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>() {
        visit(scan);
    }
    if let Some(leaf) = plan.downcast_ref::<datafusion_distributed::DistributedLeafExec>() {
        if leaf.variants().is_empty() {
            visit_executable_scan_nodes(leaf.original(), visit);
        } else {
            for variant in leaf.variants() {
                visit_executable_scan_nodes(variant, visit);
            }
        }
        return;
    }
    if let Some(fp) = plan.downcast_ref::<FilterPassthroughExec>() {
        visit_executable_scan_nodes(fp.inner(), visit);
        return;
    }
    for child in plan.children() {
        visit_executable_scan_nodes(child, visit);
    }
}

/// Summary of remote-execution eligibility computed across a distributed physical plan.
#[derive(Clone, Debug, Default)]
pub struct RemotePlanSummary {
    /// Source indices whose segment views contain at least one mutable segment. Deferred lookup
    /// nodes (`TantivyFetchExec`, `TantivyDecodeExec`, `SegmentedTopKExec`) referencing these
    /// sources must run on the coordinator because remote workers only load the immutable prefix.
    pub mutable_source_indices: HashSet<usize>,
    /// Distinct heap relation OIDs that may receive `CoordinatorVisibilityService` RPCs from
    /// remote workers (eager `CoordinatorVm` scans and Mode B `VisibilityFilterExec`s).
    pub remote_heap_oids: Vec<u32>,
    /// True if at least one non-head stage task in the plan can actually route to a remote worker
    /// (not blocked by a sibling coordinator-only scan, Mode A `VisibilityFilterExec`, or mutable
    /// deferred lookup in the same stage).
    pub has_remote_eligible_stage_task: bool,
    /// True if any scan uses features not supported in remote TCP mode (heap filters or vector
    /// distance ordering, which requires DSM `SharedVectorRouting`).
    pub has_unsupported_remote_features: bool,
    /// True when the physical plan's scan states and variants were left unchanged relative to
    /// local DSM planning (no `AssignedSegments` and no `RemoteEligible` mutations), so a local
    /// DSM fallback with identical `MppBudget` can reuse this physical plan without rebuilding it.
    pub can_reuse_for_local_dsm: bool,
}

#[derive(Clone, Debug)]
struct DeferredSourceVisibilityInfo {
    has_mutable: bool,
    all_visible: bool,
    max_dirty_fraction: f64,
    coord_vm: CoordinatorVisibilityMap,
}

/// Inspects a distributed physical plan built under [`RemotePlanConfig`] and configures
/// [`VisibilityFilterExec`] placement (all-visible bypass, Mode A coordinator-pinned, or Mode B
/// remote coordinator VM + batched RPC) and collects coordinator heap OIDs requiring RPC backing.
pub fn prepare_remote_plan(plan: &Arc<dyn ExecutionPlan>) -> RemotePlanSummary {
    use crate::gucs::DistributedVisibilityMode;
    use crate::postgres::customscan::joinscan::visibility_filter::{
        RemoteVisibilityFilterMode, VisibilityFilterExec,
    };

    let mut summary = RemotePlanSummary {
        can_reuse_for_local_dsm: true,
        ..Default::default()
    };
    let mut remote_heap_oid_set: HashSet<u32> = HashSet::default();
    let mut source_vis_by_plan_pos: HashMap<usize, DeferredSourceVisibilityInfo> =
        HashMap::default();

    visit_executable_scan_nodes(plan, &mut |scan| {
        if scan.resolved_query().has_heap_filters() || scan.vector_order_by().is_some() {
            summary.has_unsupported_remote_features = true;
        }
        if matches!(
            *scan.state.lock().unwrap(),
            ExecutionState::AssignedSegments { .. }
        ) {
            summary.can_reuse_for_local_dsm = false;
        }
        if let RemotePlacement::RemoteEligible { visibility, .. } = &scan.remote_placement {
            summary.can_reuse_for_local_dsm = false;
            if matches!(visibility, RemoteScanVisibility::CoordinatorVm(_))
                && let Some(heap_oid) = scan.heap_relid()
            {
                remote_heap_oid_set.insert(heap_oid);
            }
        }

        let has_mutable = if let Some(plan_pos) = scan.deferred_ctid_plan_position() {
            // Capture the full per-source CoordinatorVisibilityMap once per plan_position for
            // VisibilityFilterExec Mode A/B selection (hits VisibilityChecker's table_vm_scan cache
            // if `classify_scan_segments_for_remote` already ran during leaf specialization).
            if let std::collections::hash_map::Entry::Vacant(entry) =
                source_vis_by_plan_pos.entry(plan_pos)
            {
                let info = match classify_scan_segments_for_remote(scan) {
                    Some(class) => DeferredSourceVisibilityInfo {
                        has_mutable: class.has_mutable_segments,
                        all_visible: !class.has_mutable_segments && class.all_immutable_all_visible,
                        max_dirty_fraction: class.max_dirty_fraction,
                        coord_vm: class.coord_vm,
                    },
                    None => DeferredSourceVisibilityInfo {
                        has_mutable: true,
                        all_visible: false,
                        max_dirty_fraction: 1.0,
                        coord_vm: CoordinatorVisibilityMap::default(),
                    },
                };
                let m = info.has_mutable;
                entry.insert(info);
                m
            } else {
                source_vis_by_plan_pos[&plan_pos].has_mutable
            }
        } else if matches!(scan.remote_placement, RemotePlacement::Unset) {
            classify_scan_segments_for_remote(scan).is_none_or(|c| c.has_mutable_segments)
        } else {
            scan.has_mutable_segments
        };

        if has_mutable && let Some(source_idx) = scan.source_idx() {
            summary.mutable_source_indices.insert(source_idx);
        }
    });

    let vis_mode_guc = crate::gucs::distributed_visibility_mode();
    let dirty_pin_threshold = crate::gucs::distributed_dirty_pin_threshold();

    fn stamp_visibility_filters(
        node: &Arc<dyn ExecutionPlan>,
        in_head_stage: bool,
        stage_task_count: usize,
        vis_mode_guc: DistributedVisibilityMode,
        dirty_pin_threshold: f64,
        source_vis_by_plan_pos: &HashMap<usize, DeferredSourceVisibilityInfo>,
        remote_heap_oid_set: &mut HashSet<u32>,
    ) {
        if let Some(nb) = node.as_ref().as_network_boundary() {
            let stage = nb.input_stage();
            let child_tasks = stage.task_count();
            if let Some(stage_plan) = stage.local_plan() {
                stamp_visibility_filters(
                    stage_plan,
                    false,
                    child_tasks,
                    vis_mode_guc,
                    dirty_pin_threshold,
                    source_vis_by_plan_pos,
                    remote_heap_oid_set,
                );
            }
            return;
        }
        if let Some(vis) = node.downcast_ref::<VisibilityFilterExec>() {
            let mode = if vis.plan_pos_oids().is_empty() {
                RemoteVisibilityFilterMode::CoordinatorPinned
            } else if vis.plan_pos_oids().iter().all(|(pos, _)| {
                source_vis_by_plan_pos
                    .get(pos)
                    .is_some_and(|info| info.all_visible)
            }) {
                RemoteVisibilityFilterMode::AllVisibleBypass
            } else if vis.plan_pos_oids().iter().any(|(pos, _)| {
                source_vis_by_plan_pos
                    .get(pos)
                    .is_none_or(|info| info.has_mutable)
            }) {
                // Mutable segments cannot be resolved on remote workers.
                RemoteVisibilityFilterMode::CoordinatorPinned
            } else {
                // All checked sources are 100% immutable, with at least one dirty block.
                let use_remote_rpc = match vis_mode_guc {
                    DistributedVisibilityMode::Coordinator => false,
                    DistributedVisibilityMode::RemoteRpc => !in_head_stage,
                    DistributedVisibilityMode::Auto => {
                        !in_head_stage
                            && stage_task_count >= 2
                            && (dirty_pin_threshold >= 1.0
                                || vis.plan_pos_oids().iter().all(|(pos, _)| {
                                    source_vis_by_plan_pos.get(pos).is_some_and(|info| {
                                        info.all_visible
                                            || info.max_dirty_fraction < dirty_pin_threshold
                                    })
                                }))
                    }
                };
                if use_remote_rpc {
                    let maps: Vec<(usize, CoordinatorVisibilityMap)> = vis
                        .plan_pos_oids()
                        .iter()
                        .filter_map(|&(pos, heap_oid)| {
                            let info = source_vis_by_plan_pos.get(&pos)?;
                            if !info.all_visible {
                                remote_heap_oid_set.insert(heap_oid.to_u32());
                            }
                            Some((pos, info.coord_vm.clone()))
                        })
                        .collect();
                    RemoteVisibilityFilterMode::RemoteCoordinatorVm(maps)
                } else {
                    RemoteVisibilityFilterMode::CoordinatorPinned
                }
            };
            vis.set_remote_mode(mode);
        }
        if let Some(leaf) = node.downcast_ref::<datafusion_distributed::DistributedLeafExec>() {
            stamp_visibility_filters(
                leaf.original(),
                in_head_stage,
                stage_task_count,
                vis_mode_guc,
                dirty_pin_threshold,
                source_vis_by_plan_pos,
                remote_heap_oid_set,
            );
            for variant in leaf.variants() {
                stamp_visibility_filters(
                    variant,
                    in_head_stage,
                    stage_task_count,
                    vis_mode_guc,
                    dirty_pin_threshold,
                    source_vis_by_plan_pos,
                    remote_heap_oid_set,
                );
            }
            return;
        }
        if let Some(fp) = node.downcast_ref::<FilterPassthroughExec>() {
            stamp_visibility_filters(
                fp.inner(),
                in_head_stage,
                stage_task_count,
                vis_mode_guc,
                dirty_pin_threshold,
                source_vis_by_plan_pos,
                remote_heap_oid_set,
            );
            return;
        }
        for child in node.children() {
            stamp_visibility_filters(
                child,
                in_head_stage,
                stage_task_count,
                vis_mode_guc,
                dirty_pin_threshold,
                source_vis_by_plan_pos,
                remote_heap_oid_set,
            );
        }
    }

    stamp_visibility_filters(
        plan,
        true,
        1,
        vis_mode_guc,
        dirty_pin_threshold,
        &source_vis_by_plan_pos,
        &mut remote_heap_oid_set,
    );
    summary.has_remote_eligible_stage_task =
        plan_has_remote_eligible_stage_task(plan, &summary.mutable_source_indices);
    summary.remote_heap_oids = remote_heap_oid_set.into_iter().collect();
    summary.remote_heap_oids.sort_unstable();
    summary
}

/// Stamp the leader's `ParallelScanState` pointer into every `PgSearchScanPlan` reachable from
/// `plan` (#5667).
///
/// The plan-first MPP launch builds the leader's plan before the DSM exists; this walk binds the
/// pointer afterwards, mirroring core PG's `ExecParallelInitializeDSM` (plans are address-free,
/// execution state binds late). Network boundaries expose their stage plan through `children()`,
/// so the walk reaches nested stages too — stamping worker-bound stage plans is inert: dispatch
/// encodes are context-free recipes and workers inject their own pointer at decode.
///
/// `DistributedLeafExec` needs explicit descent: its `children()` is empty, and when
/// `scale_up_leaf_node` repartitioned the scan, the wrapper's `original`/`variants` are a *new*
/// `PgSearchScanPlan` instance — the wrapper is the only live path to it. The leader executes
/// `original` (its `DistributedTaskContext` is `task_count = 1`), but stamp the variants too:
/// they are usually clones of the same instance, and a future divergence must not silently
/// un-stamp them.
///
/// # Safety
/// `ps` must point to initialized scan DSM that outlives the plan and its streams.
pub unsafe fn stamp_parallel_state(plan: &Arc<dyn ExecutionPlan>, ps: *mut ParallelScanState) {
    visit_scan_nodes(plan, &mut |scan| unsafe { scan.set_parallel_state(ps) });
}

/// Visit every [`PgSearchScanPlan`] reachable from `plan`, including scans wrapped in
/// [`DistributedLeafExec`] — whose `children()` is empty, and whose `original`/`variants` may be
/// a repartitioned instance not present anywhere else in the tree. Split from
/// [`stamp_parallel_state`] so the traversal is unit-testable without a live
/// `ParallelScanState`.
///
/// [`DistributedLeafExec`]: datafusion_distributed::DistributedLeafExec
pub fn visit_scan_nodes(plan: &Arc<dyn ExecutionPlan>, visit: &mut impl FnMut(&PgSearchScanPlan)) {
    if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>() {
        visit(scan);
    }
    if let Some(leaf) = plan.downcast_ref::<datafusion_distributed::DistributedLeafExec>() {
        visit_scan_nodes(leaf.original(), visit);
        for variant in leaf.variants() {
            visit_scan_nodes(variant, visit);
        }
        return;
    }
    // `FilterPassthroughExec::children()` forwards to its inner node's children, skipping the
    // inner node itself. Today it only ever wraps `SortPreservingMergeExec` (never a scan), so
    // the plain walk would still reach every scan — but that invariant lives in
    // `segmented_topk_rule`, not here. Descend through `inner()` explicitly so a future
    // wrapping of a scan cannot silently escape the stamp.
    if let Some(fp) = plan.downcast_ref::<FilterPassthroughExec>() {
        visit_scan_nodes(fp.inner(), visit);
        return;
    }
    for child in plan.children() {
        visit_scan_nodes(child, visit);
    }
}

#[derive(Clone, Copy, Debug)]
struct RoutingSelectivityInputs {
    base_match_fraction: f64,
    join_filter: DynamicJoinFilter,
}

#[derive(Clone, Copy, Debug)]
enum DynamicJoinFilter {
    /// No pushable dynamic join filter exists on this scan; the static query is final.
    None,
    /// A dynamic join filter can push down on workers with estimated selectivity
    /// `join_selectivity` and known shortlist post-filter eligibility.
    Present {
        join_selectivity: TopKSelectivity,
        shortlist_post_filter: ShortlistPostFilter,
        pushdown: JoinFilterPushdownCertainty,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JoinFilterPushdownCertainty {
    /// Pushdown is guaranteed regardless of build-side cardinality (`Auto` / `Hash`).
    Guaranteed,
    /// Pushdown depends on runtime build-side cardinality fitting in `InListExpr`; route
    /// conservatively for the smaller of the pushed and unpushed match fractions so workers
    /// never under-provision clusters if pushdown does not fire.
    Conditional,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShortlistPostFilter {
    /// Workers will select `PostFilterStage::AfterQuantizedScoring` (each opened cluster charges
    /// `1.0` work unit regardless of true join selectivity).
    Eligible,
    /// Workers will use `Pre` or `PostFilterStage::BeforeQuantizedScoring`.
    Ineligible,
}

fn routing_match_fraction(inputs: RoutingSelectivityInputs) -> f64 {
    let base = inputs.base_match_fraction.clamp(0.0, 1.0);
    match inputs.join_filter {
        DynamicJoinFilter::None => base,
        DynamicJoinFilter::Present {
            join_selectivity,
            shortlist_post_filter,
            pushdown,
        } => {
            let pushed = match shortlist_post_filter {
                ShortlistPostFilter::Eligible => 1.0,
                ShortlistPostFilter::Ineligible => (base * join_selectivity.0).clamp(0.0, 1.0),
            };
            match pushdown {
                JoinFilterPushdownCertainty::Guaranteed => pushed,
                JoinFilterPushdownCertainty::Conditional => pushed.min(base),
            }
        }
    }
}

fn estimate_routing_match_fraction(
    scan: &PgSearchScanPlan,
    reader: &SearchIndexReader,
    field_name: &crate::api::FieldName,
) -> f64 {
    let base_match_fraction = reader.estimate_vector_match_fraction();
    let eligibility = classify_dynamic_filter_pushdown(
        &scan.dynamic_filters,
        &scan.schema(),
        reader.schema(),
        crate::gucs::hash_join_filter_pushdown(),
    );

    let (pushdown, dyn_uses_fast_fields) = match eligibility {
        DynamicFilterPushdownEligibility::None => {
            return routing_match_fraction(RoutingSelectivityInputs {
                base_match_fraction,
                join_filter: DynamicJoinFilter::None,
            });
        }
        DynamicFilterPushdownEligibility::Conditional { uses_fast_fields } => {
            (JoinFilterPushdownCertainty::Conditional, uses_fast_fields)
        }
        DynamicFilterPushdownEligibility::Guaranteed { uses_fast_fields } => {
            (JoinFilterPushdownCertainty::Guaranteed, uses_fast_fields)
        }
    };

    let join_selectivity = scan
        .lazy_sort()
        .map_or(TopKSelectivity::ALL, |ls| ls.unpushed_join_selectivity);
    let estimated_matches = (reader.estimate_vector_matches() * join_selectivity.0).ceil() as usize;
    let static_uses_fast_fields = match reader.vector_filter_strategy {
        Some(VectorFilterStrategy::Post { .. }) => true,
        Some(VectorFilterStrategy::Pre { uses_fast_fields }) => uses_fast_fields,
        None => reader.weight().uses_fast_fields(),
    };
    let uses_fast_fields = static_uses_fast_fields || dyn_uses_fast_fields;
    let shortlist_post_filter = if reader
        .supports_shortlist_post_filter(field_name, estimated_matches, uses_fast_fields)
        .unwrap_or(false)
    {
        ShortlistPostFilter::Eligible
    } else {
        ShortlistPostFilter::Ineligible
    };

    routing_match_fraction(RoutingSelectivityInputs {
        base_match_fraction,
        join_filter: DynamicJoinFilter::Present {
            join_selectivity,
            shortlist_post_filter,
            pushdown,
        },
    })
}

pub fn prepare_vector_routing(plan: &Arc<dyn ExecutionPlan>) {
    run_on_main_thread(|token| {
        let mut plans = HashMap::default();
        visit_scan_nodes(plan, &mut |scan| {
            let Some((name, query, _)) = scan
                .lazy_sort()
                .and_then(|sort| sort.orderby_info.as_ref())
                .and_then(|orders| orders.first())
                .and_then(OrderByInfo::as_vector_distance)
            else {
                return;
            };
            let mut state = scan.state.lock().unwrap();
            let scan_state = match &mut *state {
                ExecutionState::Shared { scan_state, .. }
                | ExecutionState::RangePartitioned { scan_state, .. }
                | ExecutionState::AssignedSegments { scan_state, .. } => scan_state.get_mut(token),
                ExecutionState::Consumed | ExecutionState::Uninitialized => return,
            };
            let match_fraction = estimate_routing_match_fraction(scan, &scan_state.reader, name);
            let key = serde_json::to_vec(&(
                scan_state.source_idx,
                scan.indexrelid,
                name,
                query,
                scan.resolved_query(),
                match_fraction.to_bits(),
            ))
            .expect("vector routing identity must serialize");
            let plan = plans.entry(key).or_insert_with(|| {
                Arc::new(SharedVectorRouting::from(
                    scan_state.reader.vector_routing_plan(
                        name,
                        query,
                        match_fraction,
                        scan_state.reader.vector_search_budget(name),
                    ),
                ))
            });
            scan_state.reader.vector_routing_plan = Some(Arc::clone(plan) as Arc<_>);
        });
    });
}

/// The index relation OID and [`FFHelper`] needed to resolve deferred packed `DocAddress` values
/// into real CTIDs for a specific table in a multi-table or deferred scan.
///
/// Wired by `VisibilityCtidResolverRule` from the source [`PgSearchScanPlan`] into the physical
/// execution node performing visibility checking (`VisibilityFilterExec`), and into `JoinScanState`
/// to resolve deferred CTIDs returned to PostgreSQL.
#[derive(Clone)]
pub struct CtidResolver {
    pub indexrelid: u32,
    pub ffhelper: Arc<FFHelper>,
    pub topk_retry_state: Option<TopKRetryState>,
}

impl std::fmt::Debug for CtidResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CtidResolver")
            .field("indexrelid", &self.indexrelid)
            .finish_non_exhaustive()
    }
}

impl CtidResolver {
    pub fn new(
        indexrelid: u32,
        ffhelper: Arc<FFHelper>,
        topk_retry_state: Option<TopKRetryState>,
    ) -> Self {
        Self {
            indexrelid,
            ffhelper,
            topk_retry_state,
        }
    }
}

/// Search the subtree for a [`PgSearchScanPlan`] whose deferred ctid metadata matches
/// the given plan position. Returns its index relid and [`FFHelper`] if found.
pub fn find_ctid_resolver_for_plan_position(
    plan: &Arc<dyn ExecutionPlan>,
    plan_position: usize,
) -> Option<CtidResolver> {
    let mut found = None;
    visit_scan_nodes(plan, &mut |scan| {
        if found.is_none()
            && scan.deferred_ctid_plan_position() == Some(plan_position)
            && let Some(ffhelper) = scan.ffhelper()
        {
            found = Some(CtidResolver::new(
                scan.indexrelid,
                ffhelper,
                scan.topk_retry_state(),
            ));
        }
    });
    found
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::sync::Arc;

    use arrow_schema::{Schema, SchemaRef};
    use pgrx::prelude::*;

    use crate::query::SearchQueryInput;

    use super::PgSearchScanPlan;

    fn empty_schema() -> SchemaRef {
        Arc::new(Schema::empty())
    }

    /// #5667: `DistributedLeafExec::children()` is empty, and after `repartition()` its
    /// `original`/`variants` can be a scan instance not present anywhere else in the tree — so
    /// a `children()`-only walk silently misses it and the leader would execute an unstamped
    /// scan. This pins the explicit descent.
    #[pg_test]
    fn visit_scan_nodes_descends_through_distributed_leaf_exec() {
        use datafusion::physical_plan::ExecutionPlan;
        use datafusion_distributed::DistributedLeafExec;

        fn make_scan() -> Arc<dyn ExecutionPlan> {
            Arc::new(PgSearchScanPlan::new(
                None,
                empty_schema(),
                Arc::new(SearchQueryInput::All),
                Vec::new(),
                None,
                0,
                None,
                1,
                None,
                None,
            ))
        }

        // Distinct instances on purpose: `repartition()` gives the wrapper a scan that exists
        // nowhere else in the tree, so the visitor must reach `original` and each variant
        // independently — not merely alias the same node twice.
        let leaf: Arc<dyn ExecutionPlan> = Arc::new(
            DistributedLeafExec::try_new(make_scan(), [make_scan()]).expect("leaf construction"),
        );

        let mut visited = 0usize;
        super::visit_scan_nodes(&leaf, &mut |_| visited += 1);
        assert_eq!(
            visited, 2,
            "visit_scan_nodes must descend through DistributedLeafExec \
             (original + 1 distinct variant); its children() is empty"
        );
    }

    #[pg_test]
    #[should_panic(expected = "deferred lookup/visibility requires an FFHelper")]
    fn deferred_visibility_requires_ffhelper() {
        let _ = PgSearchScanPlan::new(
            None,
            empty_schema(),
            Arc::new(SearchQueryInput::All),
            Vec::new(),
            None,
            0,
            Some(1),
            1,
            None,
            None,
        );
    }

    #[pg_test]
    fn can_construct_plan() {
        let _ = PgSearchScanPlan::new(
            None,
            empty_schema(),
            Arc::new(SearchQueryInput::All),
            Vec::new(),
            None,
            0,
            None,
            1,
            None,
            None,
        );
    }

    #[pg_test]
    fn display_shows_pruned_segments_only_when_nonzero() {
        use crate::index::reader::index::SegmentPruningEstimate;

        let render = |estimate: SegmentPruningEstimate| {
            let mut plan = PgSearchScanPlan::new(
                None,
                empty_schema(),
                Arc::new(SearchQueryInput::All),
                Vec::new(),
                None,
                0,
                None,
                1,
                None,
                None,
            )
            .with_table_alias("items");
            plan.segment_pruning = std::sync::OnceLock::from(estimate);
            format!(
                "{}",
                datafusion::physical_plan::display::DisplayableExecutionPlan::new(&plan).one_line()
            )
        };

        let unpruned = render(SegmentPruningEstimate {
            candidate_segments: 4,
            pruned_segments: 0,
            candidate_docs: 40,
        });
        assert!(
            unpruned.contains("PgSearchScan: table=items, segments=4,"),
            "unexpected display when pruned_segments == 0: {unpruned}"
        );

        let pruned = render(SegmentPruningEstimate {
            candidate_segments: 1,
            pruned_segments: 3,
            candidate_docs: 10,
        });
        assert!(
            pruned.contains("PgSearchScan: table=items, segments={included=1, pruned=3},"),
            "unexpected display when pruned_segments > 0: {pruned}"
        );
    }

    #[pg_test]
    fn lazy_sort_declares_output_ordering() {
        use arrow_schema::{DataType, Field, SortOptions};
        use datafusion::physical_expr::{LexOrdering, PhysicalSortExpr};
        use datafusion::physical_plan::ExecutionPlan;
        use datafusion::physical_plan::expressions::Column;

        use super::{LazyParallelMode, LazySortConfig, TopKSelectivity};

        let schema = Arc::new(Schema::new(vec![
            Field::new("__paradedb_ctid", DataType::UInt64, false),
            Field::new("_pdb_score", DataType::Float32, false),
        ]));
        let ordering = LexOrdering::new(vec![PhysicalSortExpr {
            expr: Arc::new(Column::new("_pdb_score", 1)),
            options: SortOptions {
                descending: true,
                nulls_first: false,
            },
        }]);
        let plan = PgSearchScanPlan::new(
            None,
            schema,
            Arc::new(SearchQueryInput::All),
            Vec::new(),
            None,
            0,
            None,
            1,
            None,
            None,
        )
        .with_lazy_sort(LazySortConfig {
            orderby_info: None,
            ordering: ordering.clone(),
            initial_window: 25.0,
            unpushed_join_selectivity: TopKSelectivity::ALL,
            parallel_mode: LazyParallelMode::Unpartitioned,
            telemetry: None,
        });

        assert_eq!(plan.lazy_sort().map(|ls| ls.initial_window), Some(25.0));
        assert_eq!(plan.properties().output_ordering(), ordering.as_ref());
    }
}

#[cfg(test)]
mod remote_unit_tests {
    use super::*;

    #[test]
    fn lpt_partition_segments_covers_disjoint_balanced_and_edge_cases() {
        let seg = |b: u8| SegmentId::from_bytes([b; 16]);
        // Zero buckets returns empty.
        assert!(lpt_partition_segments(&[(seg(1), 10)], 0).is_empty());

        // Parameterized workloads: skewed, equal, fewer segments than buckets, empty.
        let cases: &[(&[(u8, u64)], usize)] = &[
            (&[], 4),
            (&[(1, 100)], 3),
            (&[(1, 100), (2, 100), (3, 100), (4, 100)], 2),
            (&[(1, 10), (2, 90), (3, 40), (4, 50), (5, 30), (6, 20)], 3),
            (&[(1, 1000), (2, 500), (3, 500), (4, 1), (5, 1)], 2),
        ];

        for &(spec, num_buckets) in cases {
            let input: Vec<(SegmentId, u64)> = spec.iter().map(|&(b, w)| (seg(b), w)).collect();
            let weights: HashMap<SegmentId, u64> = input.iter().copied().collect();
            let buckets = lpt_partition_segments(&input, num_buckets);
            assert_eq!(buckets.len(), num_buckets);

            // Disjoint union equals input set exactly.
            let mut seen = HashSet::default();
            for bucket in &buckets {
                for &id in bucket {
                    assert!(seen.insert(id), "duplicate segment in LPT buckets");
                }
            }
            assert_eq!(seen.len(), input.len());

            // Deterministic across repeated calls.
            assert_eq!(buckets, lpt_partition_segments(&input, num_buckets));

            // For the classic 2-bucket [1000, 500, 500, 1, 1] case, max load <= 1002.
            if spec.len() == 5 && num_buckets == 2 {
                let loads: Vec<u64> = buckets
                    .iter()
                    .map(|b| b.iter().map(|id| weights[id]).sum())
                    .collect();
                assert!(
                    loads.iter().all(|&l| (1000..=1002).contains(&l)),
                    "{loads:?}"
                );
            }
        }
    }
}
