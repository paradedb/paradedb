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

use crate::scan::vector_metrics::{VectorScanMetrics, collects_vector_metrics};
use arrow_array::RecordBatch;
use arrow_schema::{DataType, Schema, SchemaRef};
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
    DesiredTaskCountEvent, DesiredTaskCountEventResponse, ScaleUpLeafNodeEvent,
    ScaleUpLeafNodeEventResponse,
};
use datafusion_proto::physical_plan::{
    PhysicalExtensionCodec, PhysicalPlanDecodeContext, PhysicalProtoConverterExtension,
};
use futures::Stream;
use pgrx::pg_sys;
use tantivy::Score;
use tantivy::vector::VectorFilterStrategy;

use crate::api::{OrderByFeature, OrderByInfo};
use crate::index::fast_fields_helper::FFHelper;
use crate::index::fast_fields_helper::{FieldDelivery, WhichFastField};
use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::{SearchIndexReader, SegmentPruningEstimate};
use crate::index::stats::{PartitionSegments, segments_for_partition};
use crate::postgres::ParallelScanState;
use crate::postgres::customscan::explain::ExplainFormat;
use crate::postgres::customscan::mpp::interrupt::check_for_cancel;
use crate::postgres::customscan::mpp::run_on_main_thread;
use crate::postgres::customscan::parallel::segment_view;
use crate::postgres::heap::VisibilityChecker;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::ExprContextGuard;
use crate::query::SearchQueryInput;
use crate::scan::Scanner;
use crate::scan::deferred_encode::is_deferred_field;
use crate::scan::deferred_lookup::decoded_data_type;
use crate::scan::filter_passthrough_exec::FilterPassthroughExec;
use crate::scan::late_materialization::DeferredField;
use crate::scan::lazy_sort::build_lazy_sort_stream;
pub use crate::scan::lazy_sort::{
    LazyParallelMode, LazySortConfig, LazySortTelemetry, LazySortTelemetryState, TopKSelectivity,
};
use crate::scan::pre_filter::{
    DynamicFilterPushdownOutcome, DynamicFilterStrategySinks, InListLinearFallback, PreFilter,
    collect_filters, try_dynamic_filter_pushdown,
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
    /// `parallel_state` is stamped on MPP/parallel runs so vector routing can share the DSM
    /// `VectorRoutingSlot` across range partitions without re-running global routing per task.
    RangePartitioned {
        range_boundaries: RangePartitioning,
        parallel_state: Option<
            crate::postgres::customscan::mpp::MainThread<*mut crate::postgres::ParallelScanState>,
        >,
        scan_state: Box<crate::postgres::customscan::mpp::MainThread<ScanState>>,
    },
    /// The state has been consumed by a call to execute().
    Consumed,
    /// Uninitialized placeholder state.
    #[default]
    Uninitialized,
}

/// Shared leaf-scan state, metadata, dynamic filters, deferred columns, partitioning, and
/// dispatch serialization plumbing shared between [`PgSearchScanPlan`] and
/// [`crate::scan::vector_cluster_scan_exec::VectorClusterScanExec`].
pub struct IndexScanCore {
    /// State consumed exactly once by this plan or one of its task-specialized clones.
    pub(crate) state: Mutex<ExecutionState>,
    /// Estimated row count, computed once at construction.
    pub(crate) planner_estimated_rows: u64,
    /// Candidate and pruned segment counts from this plan's static execution-time proof.
    pub(crate) segment_pruning: OnceLock<SegmentPruningEstimate>,
    /// Number of partitions in the scan before task specialization.
    pub(crate) global_partition_count: usize,
    pub(crate) resolved_query: Arc<SearchQueryInput>,
    /// Dynamic filters pushed down from parent operators (Top-K thresholds, join-key bounds).
    pub(crate) dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    /// Metrics for EXPLAIN ANALYZE.
    pub(crate) metrics: ExecutionPlanMetricsSet,
    pub(crate) deferred_fields: Vec<DeferredField>,
    /// String columns the placement rule handed back to the scan to decode, kept for EXPLAIN.
    pub(crate) eager_fields: Vec<String>,
    /// Shared FFHelper for deferred lookup and deferred visibility.
    pub(crate) ffhelper: Option<Arc<FFHelper>>,
    pub indexrelid: u32,
    pub table_alias: String,
    /// The JoinScan source identity when visibility is deferred.
    pub(crate) deferred_ctid_plan_position: Option<usize>,
    pub(crate) range_split_points: Option<RangeSplitPoints>,
    /// Global partition selected for a task-specialized variant.
    pub assigned_partition: Option<usize>,
    pub partition_segments: Option<PartitionSegments>,
    pub scan_mode: crate::scan::ScanMode,
    /// Fallback ExprContext guard created during dispatch decode when heap filters are present.
    pub(crate) _expr_context_guard:
        Option<Arc<crate::postgres::customscan::mpp::MainThread<ExprContextGuard>>>,
}

impl Clone for IndexScanCore {
    fn clone(&self) -> Self {
        let state_guard = self.state.lock().unwrap();
        let new_state = state_guard.clone();
        Self {
            state: Mutex::new(new_state),
            planner_estimated_rows: self.planner_estimated_rows,
            segment_pruning: self.segment_pruning.clone(),
            global_partition_count: self.global_partition_count,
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
            _expr_context_guard: self._expr_context_guard.clone(),
        }
    }
}

/// Unpacked execution state returned by [`IndexScanCore::take_for_execute`].
pub(crate) struct TakenExecutionState {
    pub(crate) target_partition: usize,
    pub(crate) scan_state: Box<crate::postgres::customscan::mpp::MainThread<ScanState>>,
    pub(crate) parallel_state:
        Option<crate::postgres::customscan::mpp::MainThread<*mut ParallelScanState>>,
    pub(crate) range_boundaries: Option<RangePartitioning>,
    pub(crate) is_parallel: bool,
}

/// Outcome of merging parent dynamic filters in `handle_child_pushdown_result`.
pub(crate) enum DynamicFilterMerge {
    Changed {
        new_core: Box<IndexScanCore>,
        filters: Vec<PushedDown>,
    },
    Unchanged {
        filters: Vec<PushedDown>,
    },
    NoDynamic,
}

/// Transport-neutral descriptor for [`IndexScanCore`], embedded inside both
/// `PgSearchScanPlan` and `VectorClusterScanExec` dispatch payloads.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct IndexScanCoreDescriptor {
    pub(crate) schema_proto: Vec<u8>,
    pub(crate) dynamic_filters: Vec<Vec<u8>>,
    pub(crate) score_needed: bool,
    pub(crate) indexrelid: u32,
    pub(crate) table_alias: String,
    pub(crate) deferred_fields: Vec<DeferredField>,
    pub(crate) eager_fields: Vec<String>,
    pub(crate) deferred_ctid_plan_position: Option<usize>,
    pub(crate) which_fast_fields: Vec<WhichFastField>,
    pub(crate) heap_relid: u32,
    pub(crate) batch_size_hint: Option<usize>,
    pub(crate) source_idx: Option<usize>,
    pub(crate) planner_estimated_rows: u64,
    pub(crate) global_partition_count: usize,
    pub(crate) range_split_points: Option<RangeSplitPoints>,
    pub(crate) check_visibility: bool,
    pub(crate) assigned_partition: Option<usize>,
    pub(crate) partition_segments: Option<PartitionSegments>,
    pub(crate) scan_mode: crate::scan::ScanMode,
    pub(crate) vector_filter_strategy: Option<VectorFilterStrategy>,
}

/// Result of decoding an [`IndexScanCoreDescriptor`] on a worker.
pub(crate) struct DecodedIndexScanCore {
    pub(crate) core: IndexScanCore,
    pub(crate) schema: SchemaRef,
    pub(crate) partitioning: Partitioning,
    pub(crate) assigned_partition: Option<usize>,
    pub(crate) classified: Option<ReceivedClassification>,
}

impl IndexScanCore {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        state: Option<ScanState>,
        schema: &SchemaRef,
        resolved_query: Arc<SearchQueryInput>,
        deferred_fields: Vec<DeferredField>,
        ffhelper: Option<Arc<FFHelper>>,
        indexrelid: u32,
        deferred_ctid_plan_position: Option<usize>,
        partition_count: usize,
        parallel_state: Option<*mut crate::postgres::ParallelScanState>,
        range_split_points: Option<RangeSplitPoints>,
    ) -> (Self, Partitioning) {
        let needs_ffhelper = !deferred_fields.is_empty() || deferred_ctid_plan_position.is_some();
        if needs_ffhelper && ffhelper.is_none() {
            panic!("deferred lookup/visibility requires an FFHelper, but ffhelper is None");
        }
        let partition_count = range_split_points
            .as_ref()
            .map_or(partition_count, |points| {
                points.partitions_for(partition_count)
            });
        let range_boundaries = range_split_points
            .as_ref()
            .map(|s| s.build(partition_count));
        let partitioning =
            declared_partitioning(schema, partition_count, range_split_points.as_ref());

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
                        parallel_state: parallel_state
                            .map(crate::postgres::customscan::mpp::MainThread::new),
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

        let core = Self {
            state: Mutex::new(exec_state),
            planner_estimated_rows,
            segment_pruning: segment_pruning.map(OnceLock::from).unwrap_or_default(),
            global_partition_count: partition_count,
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
            _expr_context_guard: None,
        };
        (core, partitioning)
    }

    pub(crate) fn repartition_core(
        &self,
        target_partitions: usize,
        schema: &SchemaRef,
        op_name: &str,
    ) -> Result<(Self, Partitioning)> {
        if self.assigned_partition.is_some() {
            return Err(DataFusionError::Internal(format!(
                "Cannot repartition a task-specialized {op_name}"
            )));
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
                ExecutionState::RangePartitioned {
                    parallel_state,
                    scan_state,
                    ..
                } => ExecutionState::RangePartitioned {
                    range_boundaries: self
                        .range_split_points
                        .as_ref()
                        .unwrap()
                        .build(target_partitions),
                    parallel_state: parallel_state.clone(),
                    scan_state: scan_state.clone(),
                },
                ExecutionState::Uninitialized => ExecutionState::Uninitialized,
                ExecutionState::Consumed => {
                    return Err(DataFusionError::Internal(format!(
                        "Cannot repartition a consumed {op_name}"
                    )));
                }
            }
        };

        let partitioning =
            declared_partitioning(schema, target_partitions, self.range_split_points.as_ref());
        let mut new_core = self.clone_with_state(new_state, self.dynamic_filters.clone());
        new_core.global_partition_count = target_partitions;
        Ok((new_core, partitioning))
    }

    pub(crate) fn clone_with_state(
        &self,
        state: ExecutionState,
        dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    ) -> Self {
        Self {
            state: Mutex::new(state),
            planner_estimated_rows: self.planner_estimated_rows,
            segment_pruning: self.segment_pruning.clone(),
            global_partition_count: self.global_partition_count,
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
            _expr_context_guard: self._expr_context_guard.clone(),
        }
    }

    pub(crate) fn assign_partition_core(
        &self,
        assigned: usize,
        classified: Option<ReceivedClassification>,
        op_name: &str,
    ) -> Result<Self> {
        assert!(
            self.assigned_partition.is_none(),
            "{op_name} is already task-specialized"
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
                                Err(DataFusionError::Internal(format!(
                                    "{op_name} dispatch: partition classification does not match \
                                     the worker's segment view"
                                )))
                            }
                            _ => Ok(segments_for_partition(reader, &boundaries, assigned)),
                        }
                    },
                )?;
                variant.partition_segments = Some(partition_segments);
            }
        }
        Ok(variant)
    }

    pub(crate) unsafe fn set_parallel_state_core(
        &self,
        ps: *mut ParallelScanState,
        bind_shared_parallel_state: bool,
    ) {
        let mut state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &mut *state_guard {
            ExecutionState::Shared {
                is_parallel,
                parallel_state,
                ..
            } => {
                *is_parallel = true;
                if bind_shared_parallel_state {
                    *parallel_state = Some(crate::postgres::customscan::mpp::MainThread::new(ps));
                }
            }
            ExecutionState::RangePartitioned { parallel_state, .. } => {
                *parallel_state = Some(crate::postgres::customscan::mpp::MainThread::new(ps));
            }
            _ => {}
        }
    }

    pub fn has_deferred_fields(&self) -> bool {
        !self.deferred_fields.is_empty()
    }

    pub fn deferred_fields(&self) -> &[DeferredField] {
        &self.deferred_fields
    }

    pub fn ffhelper(&self) -> Option<Arc<FFHelper>> {
        self.ffhelper.clone()
    }

    pub fn deferred_ctid_plan_position(&self) -> Option<usize> {
        self.deferred_ctid_plan_position
    }

    pub fn table_alias(&self) -> &str {
        &self.table_alias
    }

    pub fn planner_estimated_rows(&self) -> u64 {
        self.planner_estimated_rows
    }

    pub fn resolved_query(&self) -> &SearchQueryInput {
        &self.resolved_query
    }

    pub fn scan_mode(&self) -> &crate::scan::ScanMode {
        &self.scan_mode
    }

    pub fn source_idx(&self) -> Option<usize> {
        let state_guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. } => {
                crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                    scan_state.get(token).source_idx
                })
            }
            ExecutionState::Consumed | ExecutionState::Uninitialized => {
                pgrx::error!(
                    "IndexScan source_idx: scan {} has no execution state to read a pool from",
                    self.table_alias
                )
            }
        }
    }

    pub(crate) fn segment_pruning(&self) -> SegmentPruningEstimate {
        *self.segment_pruning.get_or_init(|| {
            let state_guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*state_guard {
                ExecutionState::Shared { scan_state, .. }
                | ExecutionState::RangePartitioned { scan_state, .. } => {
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

    pub fn estimated_selectivity(&self) -> TopKSelectivity {
        let total_docs = {
            let state_guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*state_guard {
                ExecutionState::Shared { scan_state, .. }
                | ExecutionState::RangePartitioned { scan_state, .. } => {
                    crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                        scan_state.get(token).reader.total_docs()
                    })
                }
                ExecutionState::Consumed | ExecutionState::Uninitialized => {
                    self.planner_estimated_rows
                }
            }
        };
        if total_docs == 0 {
            TopKSelectivity::ALL
        } else {
            TopKSelectivity(
                (self.planner_estimated_rows as f64 / total_docs as f64).clamp(0.0, 1.0),
            )
        }
    }

    pub(crate) fn with_deferred_placement_core(
        &self,
        old_schema: &SchemaRef,
        fetch_at_scan: &[String],
        eager: &[String],
    ) -> Result<(Self, Option<SchemaRef>)> {
        let mut core = self.clone();
        for d in core.deferred_fields.iter_mut() {
            if fetch_at_scan.contains(&d.name) {
                d.fetch_at_scan = true;
            }
        }
        if eager.is_empty() {
            return Ok((core, None));
        }

        let eager_types: Vec<(String, DataType)> = core
            .deferred_fields
            .iter()
            .filter(|d| eager.contains(&d.name))
            .map(|d| (d.name.clone(), decoded_data_type(d.terms, d.cardinality)))
            .collect();
        core.deferred_fields.retain(|d| !eager.contains(&d.name));
        core.eager_fields
            .extend(eager_types.iter().map(|(name, _)| name.clone()));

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
        let new_schema = Arc::new(arrow_schema::Schema::new(fields));

        let mut state = core.state.lock().unwrap();
        if let ExecutionState::Shared { scan_state, .. }
        | ExecutionState::RangePartitioned { scan_state, .. } = &mut *state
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
        Ok((core, Some(new_schema)))
    }

    pub(crate) fn merge_dynamic_filters(
        &self,
        phase: FilterPushdownPhase,
        child_pushdown_result: &ChildPushdownResult,
        op_name: &str,
    ) -> Result<DynamicFilterMerge> {
        if !matches!(phase, FilterPushdownPhase::Post) {
            return Ok(DynamicFilterMerge::NoDynamic);
        }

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
            let state = std::mem::take(&mut *self.state.lock().map_err(|e| {
                DataFusionError::Internal(format!(
                    "Failed to lock {op_name} state during filter pushdown: {e}"
                ))
            })?);
            let new_core = Box::new(self.clone_with_state(state, dynamic_filters));
            Ok(DynamicFilterMerge::Changed { new_core, filters })
        } else if saw_dynamic {
            Ok(DynamicFilterMerge::Unchanged { filters })
        } else {
            Ok(DynamicFilterMerge::NoDynamic)
        }
    }

    pub(crate) fn partition_statistics_core(
        &self,
        local_partition_count: usize,
        schema: &SchemaRef,
        partition: Option<usize>,
    ) -> Result<Arc<Statistics>> {
        if let Some(partition) = partition
            && partition >= local_partition_count
        {
            return Err(DataFusionError::Internal(format!(
                "Partition {} out of range (have {} partitions)",
                partition, local_partition_count
            )));
        }

        let global_partition = self.assigned_partition.or(partition);
        let num_rows = match global_partition {
            None => Precision::Inexact(self.planner_estimated_rows as usize),
            Some(_) => Precision::Inexact(
                self.planner_estimated_rows as usize / self.global_partition_count.max(1),
            ),
        };

        let column_statistics = schema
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

    pub(crate) fn take_for_execute(
        &self,
        partition: usize,
        local_partition_count: usize,
        op_name: &str,
    ) -> Result<Option<TakenExecutionState>> {
        let mut state_guard = self.state.lock().map_err(|e| {
            DataFusionError::Internal(format!("Failed to lock {op_name} state: {e}"))
        })?;

        if partition >= local_partition_count {
            return Err(DataFusionError::Internal(format!(
                "Partition {} out of range (have {} partitions)",
                partition, local_partition_count
            )));
        }

        let target_partition = self.assigned_partition.unwrap_or(partition);
        let state = std::mem::replace(&mut *state_guard, ExecutionState::Consumed);
        drop(state_guard);

        match state {
            ExecutionState::Shared {
                is_parallel,
                parallel_state,
                scan_state,
            } => Ok(Some(TakenExecutionState {
                target_partition,
                scan_state,
                parallel_state,
                range_boundaries: None,
                is_parallel,
            })),
            ExecutionState::RangePartitioned {
                range_boundaries,
                parallel_state,
                scan_state,
            } => {
                if target_partition > range_boundaries.split_points.len() {
                    return Err(DataFusionError::Internal(format!(
                        "partition {target_partition} lies past the {} split points",
                        range_boundaries.split_points.len()
                    )));
                }
                Ok(Some(TakenExecutionState {
                    target_partition,
                    scan_state,
                    parallel_state,
                    range_boundaries: Some(range_boundaries),
                    is_parallel: true,
                }))
            }
            ExecutionState::Consumed => Err(DataFusionError::Internal(format!(
                "{op_name} partition {target_partition} executed more than once"
            ))),
            ExecutionState::Uninitialized => Ok(None),
        }
    }

    pub(crate) fn encode_core_for_dispatch(
        &self,
        schema: &SchemaRef,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
        op_name: &str,
    ) -> Result<IndexScanCoreDescriptor> {
        let state_guard = self
            .state
            .lock()
            .map_err(|e| DataFusionError::Internal(format!("lock {op_name} state: {e}")))?;
        let state = match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. } => scan_state,
            _ => {
                return Err(DataFusionError::Internal(format!(
                    "{op_name} dispatch: partition already consumed or uninitialized"
                )));
            }
        };
        let (
            source_idx,
            planner_estimated_rows,
            scanner_config,
            check_visibility,
            vector_filter_strategy,
        ) = crate::postgres::customscan::mpp::run_on_main_thread(|token| {
            let ss = state.get(token);
            (
                ss.source_idx,
                ss.planner_estimated_rows,
                ss.scanner_config.clone(),
                ss.visibility.checks_visibility(),
                ss.reader.vector_filter_strategy,
            )
        });

        let schema_proto: datafusion_proto::protobuf::Schema =
            schema.as_ref().try_into().map_err(|e| {
                DataFusionError::Internal(format!("{op_name} dispatch: schema encode: {e}"))
            })?;

        let dynamic_filters = self
            .dynamic_filters
            .iter()
            .map(|f| {
                let node = proto_converter.physical_expr_to_proto(f, codec)?;
                Ok(prost::Message::encode_to_vec(&node))
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(IndexScanCoreDescriptor {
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
            check_visibility,
            assigned_partition: self.assigned_partition,
            partition_segments: self.partition_segments.clone(),
            scan_mode: scanner_config.scan_mode,
            vector_filter_strategy,
        })
    }

    pub(crate) fn decode_core_for_dispatch(
        descriptor: IndexScanCoreDescriptor,
        parallel_state: Option<*mut ParallelScanState>,
        expr_context: Option<*mut pg_sys::ExprContext>,
        ctx: &TaskContext,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
        op_name: &str,
    ) -> Result<DecodedIndexScanCore> {
        let schema_proto = <datafusion_proto::protobuf::Schema as prost::Message>::decode(
            descriptor.schema_proto.as_slice(),
        )
        .map_err(|e| {
            DataFusionError::Internal(format!("{op_name} dispatch: schema decode: {e}"))
        })?;
        let schema: SchemaRef = Arc::new((&schema_proto).try_into().map_err(|e| {
            DataFusionError::Internal(format!("{op_name} dispatch: schema parse: {e}"))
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
                            "{op_name} dispatch: dynamic filter decode: {e}"
                        ))
                    })?;
                proto_converter.proto_to_physical_expr(&node, schema.as_ref(), &decode_ctx)
            })
            .collect::<Result<Vec<_>>>()?;

        let index_rel = PgSearchRelation::open(pg_sys::Oid::from(descriptor.indexrelid));
        let heap_rel = PgSearchRelation::open(pg_sys::Oid::from(descriptor.heap_relid));

        let mvcc = match (descriptor.source_idx, parallel_state) {
            (None, Some(ps)) => MvccSatisfies::ParallelWorker(unsafe { segment_view(ps) }),
            (Some(idx), Some(ps)) => {
                let source_count = unsafe { (*ps).source_count() };
                if idx >= source_count {
                    return Err(DataFusionError::Internal(format!(
                        "{op_name} dispatch: scan claims from segment pool {idx} but the DSM holds {source_count} pools"
                    )));
                }
                MvccSatisfies::ParallelWorker(unsafe { (*ps).segment_view_for_source(idx) })
            }
            (_, None) => MvccSatisfies::Snapshot,
        };

        let query = descriptor.scan_mode.query();
        let needs_tokenizer = descriptor.scan_mode.needs_tokenizer();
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
            None,
            needs_tokenizer,
            None,
        )
        .map_err(|e| DataFusionError::Internal(format!("{op_name} dispatch: open reader: {e}")))?;
        reader.vector_filter_strategy = descriptor.vector_filter_strategy;

        let ffhelper = Arc::new(FFHelper::with_fields(
            &reader,
            &descriptor.which_fast_fields,
        ));
        let snapshot = unsafe { pg_sys::GetActiveSnapshot() };
        let visibility = VisibilityChecker::with_rel_and_snap(&heap_rel, snapshot)
            .with_check_visibility(descriptor.check_visibility)
            .with_ffhelper(Arc::clone(&ffhelper));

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

        let (mut core, partitioning) = IndexScanCore::new(
            Some(state),
            &schema,
            query,
            deferred,
            ffhelper_arg,
            descriptor.indexrelid,
            deferred_ctid_plan_position,
            descriptor.global_partition_count,
            parallel_state,
            descriptor.range_split_points,
        );
        core.table_alias = descriptor.table_alias;
        core.dynamic_filters = dynamic_filters;
        core.eager_fields = descriptor.eager_fields;
        core._expr_context_guard = fallback_guard;

        let classified = descriptor.partition_segments.map(|segments| {
            if parallel_state.is_some() {
                ReceivedClassification::SharedView(segments)
            } else {
                ReceivedClassification::Snapshot(segments)
            }
        });
        Ok(DecodedIndexScanCore {
            core,
            schema,
            partitioning,
            assigned_partition: descriptor.assigned_partition,
            classified,
        })
    }

    pub(crate) fn format_display_prefix(
        &self,
        op_name: &str,
        f: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
        if let Some(ref partition_segments) = self.partition_segments {
            write!(
                f,
                "{op_name}: table={}, segments={{partial={}, included={}, pruned={}}}",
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
                    "{op_name}: table={}, segments={{included={}, pruned={}}}",
                    self.table_alias,
                    segment_pruning.candidate_segments,
                    segment_pruning.pruned_segments
                )?;
            } else {
                write!(
                    f,
                    "{op_name}: table={}, segments={}",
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
        Ok(())
    }

    pub(crate) fn format_display_suffix(
        &self,
        schema: &SchemaRef,
        f: &mut std::fmt::Formatter,
    ) -> std::fmt::Result {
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
            write!(f, ", dynamic_filters={}", self.dynamic_filters.len())?;
        }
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

/// A DataFusion `ExecutionPlan` for scanning `pg_search` index segments.
///
/// Before task specialization, this plan's `output_partitioning` declares the planner-selected
/// global partition count. Each specialized variant then exposes one local partition while
/// retaining the global partition count and its `assigned_partition`, so local `execute(0)`
/// consumes exactly the assigned slice of the workload.
pub struct PgSearchScanPlan {
    pub core: IndexScanCore,
    properties: Arc<PlanProperties>,
    /// Optional iterative Top-K windowing configuration.
    lazy_sort: Option<LazySortConfig>,
}

impl Clone for PgSearchScanPlan {
    fn clone(&self) -> Self {
        Self {
            core: self.core.clone(),
            properties: Arc::clone(&self.properties),
            lazy_sort: self.lazy_sort.clone(),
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
        let (core, partitioning) = IndexScanCore::new(
            state,
            &schema,
            resolved_query,
            deferred_fields,
            ffhelper,
            indexrelid,
            deferred_ctid_plan_position,
            partition_count,
            parallel_state,
            range_split_points,
        );
        let eq_properties = build_equivalence_properties(schema, None);
        let properties = Arc::new(PlanProperties::new(
            eq_properties,
            partitioning,
            EmissionType::Incremental,
            Boundedness::Bounded,
        ));
        Self {
            core,
            properties,
            lazy_sort: None,
        }
    }

    pub fn with_table_alias(mut self, table_alias: impl Into<String>) -> Self {
        self.core.table_alias = table_alias.into();
        self
    }

    pub fn indexrelid(&self) -> u32 {
        self.core.indexrelid
    }

    pub fn partition_segments(&self) -> Option<&PartitionSegments> {
        self.core.partition_segments.as_ref()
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
                let mut state = self.core.state.lock().unwrap();
                let scan_state = match &mut *state {
                    ExecutionState::Shared { scan_state, .. }
                    | ExecutionState::RangePartitioned { scan_state, .. } => {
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

    /// Converts an unconfigured vector-ordered `PgSearchScanPlan` (whose `lazy_sort` has no
    /// finalized ordering) into a plain `PgSearchScanPlan` emitting `WhichFastField::DocAddress`
    /// in place of `WhichFastField::VectorScore`, returning the metadata needed to wrap it in
    /// [`crate::scan::vector_score_exec::VectorScoreExec`] (`Exact { ReplaceDocAddress }`).
    #[allow(clippy::type_complexity)]
    pub fn into_exact_vector_doc_address_scan(
        &self,
    ) -> Result<
        Option<(
            Self,
            usize,
            String,
            crate::api::FieldName,
            Arc<[f32]>,
            Option<usize>,
            Option<SearchIndexReader>,
        )>,
    > {
        let Some(ob) = self.vector_order_by() else {
            return Ok(None);
        };
        let Some((field, query, _)) = ob.as_vector_distance() else {
            return Ok(None);
        };
        let old_schema = self.properties.eq_properties.schema();
        let Some(score_col_idx) = old_schema.fields().iter().position(|f| {
            crate::postgres::customscan::joinscan::VectorScoreColumn::is_vector_score_column(
                f.name(),
            )
        }) else {
            return Ok(None);
        };
        let score_col_name = old_schema.field(score_col_idx).name().clone();
        let mut fields: Vec<arrow_schema::Field> = old_schema
            .fields()
            .iter()
            .map(|f| f.as_ref().clone())
            .collect();
        fields[score_col_idx] = arrow_schema::Field::new(
            format!("__vector_exact_doc_address({})", self.core.table_alias),
            arrow_schema::DataType::UInt64,
            false,
        );

        let mut plan = self.clone();
        plan.lazy_sort = None;
        let mut source_idx = None;
        let mut reader = None;
        {
            let mut state_guard = plan
                .core
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. } = &mut *state_guard
            {
                run_on_main_thread(|token| {
                    let ss = scan_state.get_mut(token);
                    source_idx = ss.source_idx;
                    reader = Some(ss.reader.clone());
                    if let Some(wff) = ss.scanner_config.which_fast_fields.get_mut(score_col_idx) {
                        *wff = WhichFastField::DocAddress;
                    }
                    ss.ffhelper = Arc::new(FFHelper::with_fields(
                        &ss.reader,
                        &ss.scanner_config.which_fast_fields,
                    ));
                });
            }
        }
        plan.rebuild_properties_with_schema(Arc::new(arrow_schema::Schema::new(fields)));
        Ok(Some((
            plan,
            score_col_idx,
            score_col_name,
            field.clone(),
            Arc::from(query),
            source_idx,
            reader,
        )))
    }

    /// Configures this scan to execute iterative, expanding-window Top-K pulls via
    /// `SearchIndexReader::search_top_k_in_segments` (or range-filtered variants when
    /// range-partitioned) instead of streaming segment-by-segment.
    pub fn with_lazy_sort(mut self, lazy_sort: LazySortConfig) -> Self {
        let schema = self.properties.eq_properties.schema().clone();
        if self.core.range_split_points.is_none()
            && lazy_sort.parallel_mode == LazyParallelMode::Unpartitioned
        {
            let mut state_guard = self
                .core
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let ExecutionState::Shared { parallel_state, .. } = &mut *state_guard {
                *parallel_state = None;
            }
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
        self.core.global_partition_count = 1;
        self.core.range_split_points = None;
        self.core.assigned_partition = None;
        self.core.partition_segments = None;
        {
            let mut state_guard = self
                .core
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let new_state =
                match std::mem::replace(&mut *state_guard, ExecutionState::Uninitialized) {
                    ExecutionState::RangePartitioned { scan_state, .. }
                    | ExecutionState::Shared { scan_state, .. } => ExecutionState::Shared {
                        is_parallel: false,
                        parallel_state: None,
                        scan_state,
                    },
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

    pub fn repartition(&self, target_partitions: usize) -> Result<Arc<dyn ExecutionPlan>> {
        let (new_core, partitioning) = self.core.repartition_core(
            target_partitions,
            self.properties.eq_properties.schema(),
            "PgSearchScanPlan",
        )?;
        let new_properties = Arc::new(
            PlanProperties::clone(self.properties.as_ref()).with_partitioning(partitioning),
        );
        Ok(Arc::new(Self {
            core: new_core,
            properties: new_properties,
            lazy_sort: self.lazy_sort.clone(),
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
                .assign_partition_core(assigned, classified, "PgSearchScanPlan")?;
        let new_properties = Arc::new(
            PlanProperties::clone(self.properties.as_ref())
                .with_partitioning(Partitioning::UnknownPartitioning(1)),
        );
        Ok(Arc::new(Self {
            core: variant_core,
            properties: new_properties,
            lazy_sort: self.lazy_sort.clone(),
        }))
    }

    /// # Safety
    /// `ps` must point to initialized scan DSM that outlives this plan and its streams.
    pub unsafe fn set_parallel_state(&self, ps: *mut ParallelScanState) {
        let bind_shared = self
            .lazy_sort
            .as_ref()
            .is_none_or(|ls| ls.parallel_mode != LazyParallelMode::Unpartitioned);
        unsafe { self.core.set_parallel_state_core(ps, bind_shared) };
    }

    pub fn has_deferred_fields(&self) -> bool {
        self.core.has_deferred_fields()
    }

    pub fn source_idx(&self) -> Option<usize> {
        self.core.source_idx()
    }

    pub fn planner_estimated_rows(&self) -> u64 {
        self.core.planner_estimated_rows()
    }

    pub fn table_alias(&self) -> &str {
        self.core.table_alias()
    }

    pub fn estimated_selectivity(&self) -> TopKSelectivity {
        self.core.estimated_selectivity()
    }

    pub fn estimated_tagged_selectivity(&self) -> Option<TopKSelectivity> {
        let crate::scan::ScanMode::Tagged { local_queries, .. } = &self.core.scan_mode else {
            return None;
        };
        if local_queries.is_empty() {
            return Some(TopKSelectivity(0.0));
        }
        let state_guard = self
            .core
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. } => {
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
        self.core.resolved_query()
    }

    pub fn scan_mode(&self) -> &crate::scan::ScanMode {
        self.core.scan_mode()
    }

    pub fn is_tagless_disjunctive(&self) -> bool {
        matches!(
            self.core.scan_mode,
            crate::scan::ScanMode::Disjunctive { .. }
        )
    }

    pub fn with_elided_disjunctive_tags(
        &self,
        elided_tags: &std::collections::BTreeSet<String>,
        matched_tags: &mut std::collections::BTreeSet<String>,
    ) -> std::result::Result<(Self, Vec<Option<usize>>), RankJoinDeclineReason> {
        let crate::scan::ScanMode::Tagged {
            base_query,
            local_queries,
        } = &self.core.scan_mode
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
                table: self.core.table_alias.clone(),
            });
        }
        {
            let state = self
                .core
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let is_pushdown = match &*state {
                ExecutionState::Shared { scan_state, .. }
                | ExecutionState::RangePartitioned { scan_state, .. } => {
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
                        table: self.core.table_alias.clone(),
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
        plan.core.scan_mode = new_scan_mode.clone();
        plan.rebuild_properties_with_schema(Arc::new(arrow_schema::Schema::new(fields)));

        let mut state = plan
            .core
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let ExecutionState::Shared { scan_state, .. }
        | ExecutionState::RangePartitioned { scan_state, .. } = &mut *state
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
        let partitioning = if self.core.assigned_partition.is_some() {
            Partitioning::UnknownPartitioning(1)
        } else {
            declared_partitioning(
                &schema,
                self.core.global_partition_count,
                self.core.range_split_points.as_ref(),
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
        self.core.deferred_fields()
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
            .core
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. } => {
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

    pub fn is_sortable_fast_field(&self, col_idx: usize) -> bool {
        self.check_scalar_search_field(col_idx, |delivery, sf| {
            delivery == crate::index::fast_fields_helper::FieldDelivery::Eager
                && sf.is_numeric_fast()
                && sf.is_raw_sortable()
        })
    }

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
            .core
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*state_guard {
            ExecutionState::Shared { scan_state, .. }
            | ExecutionState::RangePartitioned { scan_state, .. } => {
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

    pub fn supports_ra_lookup_column(&self, col_idx: usize) -> bool {
        self.check_scalar_eager_column(col_idx, crate::scan::pre_filter::supports_ra_lookup_column)
    }

    pub fn supports_probe_dynamic_filter_column(&self, col_idx: usize) -> bool {
        self.check_scalar_eager_column(
            col_idx,
            crate::scan::pre_filter::supports_probe_dynamic_filter_column,
        )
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
        let mut plan = Self {
            core,
            properties: Arc::clone(&self.properties),
            lazy_sort: self.lazy_sort.clone(),
        };
        if let Some(schema) = new_schema {
            plan.rebuild_properties_with_schema(schema);
        }
        Ok(Arc::new(plan))
    }

    pub fn ffhelper(&self) -> Option<Arc<FFHelper>> {
        self.core.ffhelper()
    }

    pub fn deferred_ctid_plan_position(&self) -> Option<usize> {
        self.core.deferred_ctid_plan_position()
    }

    pub fn encode_for_dispatch(
        &self,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Vec<u8>> {
        let schema = self.properties.eq_properties.schema();
        let core =
            self.core
                .encode_core_for_dispatch(schema, codec, proto_converter, "PgSearchScan")?;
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

        let descriptor = ScanDispatchDescriptor { core, lazy_sort };
        serde_json::to_vec(&descriptor).map_err(|e| {
            DataFusionError::Internal(format!("PgSearchScan dispatch: serialize: {e}"))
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
        let descriptor: ScanDispatchDescriptor = serde_json::from_slice(buf).map_err(|e| {
            DataFusionError::Internal(format!("PgSearchScan dispatch: deserialize: {e}"))
        })?;

        let decoded = IndexScanCore::decode_core_for_dispatch(
            descriptor.core,
            parallel_state,
            expr_context,
            ctx,
            codec,
            proto_converter,
            "PgSearchScan",
        )?;

        let decode_ctx = PhysicalPlanDecodeContext::new(ctx, codec);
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
                                decoded.schema.as_ref(),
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

        let eq_properties = build_equivalence_properties(decoded.schema, None);
        let properties = Arc::new(PlanProperties::new(
            eq_properties,
            decoded.partitioning,
            EmissionType::Incremental,
            Boundedness::Bounded,
        ));
        let mut plan = Self {
            core: decoded.core,
            properties,
            lazy_sort: None,
        };
        if let Some(ls) = decoded_lazy_sort {
            plan = plan.with_lazy_sort(ls);
        }
        let final_plan = if let Some(assigned) = decoded.assigned_partition {
            plan.assign_partition(assigned, decoded.classified)?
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

#[derive(serde::Serialize, serde::Deserialize)]
struct ScanDispatchDescriptor {
    core: IndexScanCoreDescriptor,
    lazy_sort: Option<LazySortConfigDescriptor>,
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
pub(crate) fn declared_partitioning(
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
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.core.format_display_prefix("PgSearchScan", f)?;
        if let Some(ref lazy_sort) = self.lazy_sort {
            write!(f, ", lazy_sort={}", lazy_sort.initial_window as usize)?;
        }
        self.core
            .format_display_suffix(self.properties.eq_properties.schema(), f)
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
        match self
            .core
            .merge_dynamic_filters(phase, &child_pushdown_result, "PgSearchScanPlan")?
        {
            DynamicFilterMerge::Changed { new_core, filters } => {
                let new_plan = Arc::new(Self {
                    core: *new_core,
                    properties: self.properties.clone(),
                    lazy_sort: self.lazy_sort.clone(),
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

impl PgSearchScanPlan {
    fn execute_inner(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        #[cfg(debug_assertions)]
        crate::postgres::customscan::mpp::try_run_on_main_thread(|_token| {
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
            "PgSearchScanPlan",
        )?
        else {
            let schema = self.properties.eq_properties.schema().clone();
            return Ok(Box::pin(unsafe {
                UnsafeSendStream::new(futures::stream::empty(), schema)
            }));
        };
        let TakenExecutionState {
            target_partition,
            scan_state,
            parallel_state,
            range_boundaries,
            is_parallel,
        } = taken;

        let lazy_sort = self.lazy_sort.clone();
        if lazy_sort.is_none()
            && matches!(
                self.core.scan_mode,
                crate::scan::ScanMode::Disjunctive { .. }
            )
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

        let has_dynamic_filters = !self.core.dynamic_filters.is_empty();
        let rows_scanned = has_dynamic_filters.then(|| {
            MetricBuilder::new(&self.core.metrics).counter("rows_scanned", target_partition)
        });
        let rows_pruned = has_dynamic_filters.then(|| {
            MetricBuilder::new(&self.core.metrics).counter("rows_pruned", target_partition)
        });
        let baseline_metrics = BaselineMetrics::new(&self.core.metrics, target_partition);
        let plan_metrics = self.core.metrics.clone();
        let schema = self.properties.eq_properties.schema().clone();
        let dynamic_filters = self.core.dynamic_filters.clone();
        let scan_fetched_fields: Vec<String> = self
            .core
            .deferred_fields
            .iter()
            .filter(|d| d.fetch_at_scan)
            .map(|d| d.name.clone())
            .collect();
        let assigned_partition_segments = self.core.partition_segments.clone();

        let vector_metrics = (self.vector_order_by().is_some()
            && collects_vector_metrics(context.session_config()))
        .then(|| VectorScanMetrics::new(&self.core.metrics, target_partition));

        let stream_ctx = ScanStreamContext {
            vector_metrics,
            vector_filtered: !self.core.resolved_query.is_match_all(),
            is_parallel,
            scan_state,
            parallel_state,
            range_boundaries,
            assigned_partition_segments,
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
            Some(lazy_sort) => Box::pin(build_lazy_sort_stream(stream_ctx, lazy_sort)),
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
    pub(super) is_parallel: bool,
    pub(super) scan_state: Box<crate::postgres::customscan::mpp::MainThread<ScanState>>,
    pub(super) parallel_state:
        Option<crate::postgres::customscan::mpp::MainThread<*mut ParallelScanState>>,
    pub(super) range_boundaries: Option<RangePartitioning>,
    pub(super) assigned_partition_segments: Option<PartitionSegments>,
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
    score_pushdown_metric_recorded: bool,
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
            score_pushdown_metric_recorded: false,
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

        if scanner.score_threshold_pushed && !self.score_pushdown_metric_recorded {
            self.record_score_metric(plan_metrics, target_partition);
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
        ra_score_pushed: bool,
    ) {
        self.inlist.flush_ra(plan_metrics, target_partition);
        if ra_score_pushed && !self.score_pushdown_metric_recorded {
            self.record_score_metric(plan_metrics, target_partition);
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

    fn record_score_metric(
        &mut self,
        plan_metrics: &ExecutionPlanMetricsSet,
        target_partition: usize,
    ) {
        MetricBuilder::new(plan_metrics)
            .counter("dynamic_filter_pushdown_score", target_partition)
            .add(1);
        self.score_pushdown_metric_recorded = true;
    }
}

/// Builds the standard segment-by-segment stream for a `PgSearchScanPlan` when `lazy_sort` is `None`.
fn build_standard_stream(ctx: ScanStreamContext) -> impl Stream<Item = Result<RecordBatch>> {
    let ScanStreamContext {
        vector_metrics: _,
        vector_filtered: _,
        is_parallel: _,
        mut scan_state,
        parallel_state,
        range_boundaries,
        assigned_partition_segments,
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
        let mut filter_metrics =
            crate::postgres::customscan::mpp::try_run_on_main_thread(|token| -> Result<_> {
                let ss = scan_state.get_mut(token);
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
                }
                if !scan_fetched_fields.is_empty() {
                    new_scanner.fetch_ordinals_in_scan(&scan_fetched_fields);
                }
                *scanner.get_mut(token) = Some(new_scanner);
                Ok(filter_metrics)
            })?;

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
                    let next_batch = scanner.next(
                        &ss.ffhelper,
                        &mut ss.visibility,
                        pre_filters_wrapper.as_ref(),
                    )?;
                    timer.done();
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
pub struct UnsafeSendStream<T: 'static> {
    stream: std::mem::ManuallyDrop<T>,
    schema: SchemaRef,
    failed: bool,
}

impl<T: 'static> UnsafeSendStream<T> {
    pub unsafe fn new(stream: T, schema: SchemaRef) -> Self {
        Self {
            stream: std::mem::ManuallyDrop::new(stream),
            schema,
            failed: false,
        }
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only forwards the inner
// stream to `drop_on_main_thread`, where its own `Drop` impls handle unwinding and process exit.
impl<T: 'static> Drop for UnsafeSendStream<T> {
    fn drop(&mut self) {
        let stream = unsafe { std::mem::ManuallyDrop::take(&mut self.stream) };
        crate::postgres::customscan::mpp::drop_on_main_thread(stream);
    }
}

unsafe impl<T: 'static> Send for UnsafeSendStream<T> {}

impl<T: Stream<Item = Result<RecordBatch>> + 'static> Stream for UnsafeSendStream<T> {
    type Item = Result<RecordBatch>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = unsafe { self.get_unchecked_mut() };
        if this.failed {
            return Poll::Ready(None);
        }
        let poll = match crate::postgres::customscan::mpp::catch_worker_panic(|| {
            Ok(unsafe { Pin::new_unchecked(&mut *this.stream).poll_next(cx) })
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

/// Borrowed handle to any leaf index scan execution plan ([`PgSearchScanPlan`] or
/// [`crate::scan::vector_cluster_scan_exec::VectorClusterScanExec`]).
#[derive(Clone, Copy)]
pub enum IndexScanNodeRef<'a> {
    PgSearch(&'a PgSearchScanPlan),
    VectorCluster(&'a crate::scan::vector_cluster_scan_exec::VectorClusterScanExec),
}

impl<'a> IndexScanNodeRef<'a> {
    pub fn from_plan(plan: &'a Arc<dyn ExecutionPlan>) -> Option<Self> {
        if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>() {
            Some(Self::PgSearch(scan))
        } else {
            plan.downcast_ref::<crate::scan::vector_cluster_scan_exec::VectorClusterScanExec>()
                .map(Self::VectorCluster)
        }
    }

    pub fn core(&self) -> &'a IndexScanCore {
        match self {
            Self::PgSearch(s) => &s.core,
            Self::VectorCluster(s) => &s.core,
        }
    }

    pub fn indexrelid(&self) -> u32 {
        self.core().indexrelid
    }

    pub fn table_alias(&self) -> &'a str {
        &self.core().table_alias
    }

    pub fn planner_estimated_rows(&self) -> u64 {
        self.core().planner_estimated_rows()
    }

    pub fn deferred_fields(&self) -> &'a [DeferredField] {
        self.core().deferred_fields()
    }

    pub fn has_deferred_fields(&self) -> bool {
        self.core().has_deferred_fields()
    }

    pub fn ffhelper(&self) -> Option<Arc<FFHelper>> {
        self.core().ffhelper()
    }

    pub fn deferred_ctid_plan_position(&self) -> Option<usize> {
        self.core().deferred_ctid_plan_position()
    }

    pub fn repartition(&self, target_partitions: usize) -> Result<Arc<dyn ExecutionPlan>> {
        match self {
            Self::PgSearch(s) => s.repartition(target_partitions),
            Self::VectorCluster(s) => s.repartition(target_partitions),
        }
    }

    pub fn with_assigned_partition(&self, assigned: usize) -> Arc<dyn ExecutionPlan> {
        match self {
            Self::PgSearch(s) => s.with_assigned_partition(assigned) as Arc<dyn ExecutionPlan>,
            Self::VectorCluster(s) => s.with_assigned_partition(assigned) as Arc<dyn ExecutionPlan>,
        }
    }

    pub fn with_deferred_placement(
        &self,
        fetch_at_scan: &[String],
        eager: &[String],
    ) -> Result<Arc<dyn ExecutionPlan>> {
        match self {
            Self::PgSearch(s) => Ok(s.with_deferred_placement(fetch_at_scan, eager)?),
            Self::VectorCluster(s) => Ok(s.with_deferred_placement(fetch_at_scan, eager)?),
        }
    }

    /// # Safety
    /// `ps` must point to initialized scan DSM that outlives this plan and its streams.
    pub unsafe fn set_parallel_state(&self, ps: *mut ParallelScanState) {
        match self {
            Self::PgSearch(s) => unsafe { s.set_parallel_state(ps) },
            Self::VectorCluster(s) => unsafe { s.set_parallel_state(ps) },
        }
    }
}

/// Caps a `PgSearchScanPlan`, `VectorClusterScanExec`, or `RankJoinExec` stage at its
/// `output_partitioning().partition_count()` tasks.
pub fn pg_search_scan_desired_task_count(
    ev: DesiredTaskCountEvent,
) -> Option<datafusion::error::Result<DesiredTaskCountEventResponse>> {
    if !ev.plan.is::<crate::scan::rank_join_exec::RankJoinExec>()
        && IndexScanNodeRef::from_plan(ev.plan).is_none()
    {
        return None;
    }
    let partition_count = ev.plan.properties().output_partitioning().partition_count();
    let partition_count = NonZeroUsize::new(partition_count)?;
    Some(Ok(DesiredTaskCountEventResponse::max(
        partition_count,
        partition_count.get(),
    )))
}

/// Replaces a leaf index scan (`PgSearchScanPlan` or `VectorClusterScanExec`) with per-task
/// variants once its stage's task count is final.
pub fn pg_search_scan_scale_up_leaf_node(
    ev: ScaleUpLeafNodeEvent,
) -> Option<datafusion::error::Result<ScaleUpLeafNodeEventResponse>> {
    let scan_plan = IndexScanNodeRef::from_plan(ev.plan)?;

    let scale = || -> datafusion::error::Result<ScaleUpLeafNodeEventResponse> {
        let current_partitions = ev.plan.properties().output_partitioning().partition_count();
        let final_plan = if ev.task_count != current_partitions {
            scan_plan.repartition(ev.task_count)?
        } else {
            Arc::clone(ev.plan)
        };

        let final_scan_plan = IndexScanNodeRef::from_plan(&final_plan).unwrap();

        let variants = (0..ev.task_count)
            .map(|i| final_scan_plan.with_assigned_partition(i))
            .collect::<Vec<_>>();

        Ok(ScaleUpLeafNodeEventResponse::new(Arc::new(
            datafusion_distributed::DistributedLeafExec::try_new(final_plan, variants)?,
        )))
    };
    Some(scale())
}

/// Stamp the leader's `ParallelScanState` pointer into every leaf index scan reachable from
/// `plan` (#5667).
///
/// # Safety
/// `ps` must point to initialized scan DSM that outlives the plan and its streams.
pub unsafe fn stamp_parallel_state(plan: &Arc<dyn ExecutionPlan>, ps: *mut ParallelScanState) {
    visit_index_scans(plan, &mut |scan| unsafe { scan.set_parallel_state(ps) });
}

/// Visit every leaf index scan (`PgSearchScanPlan` or `VectorClusterScanExec`) reachable from
/// `plan`, descending into `DistributedLeafExec` and `FilterPassthroughExec`.
pub fn visit_index_scans(
    plan: &Arc<dyn ExecutionPlan>,
    visit: &mut impl FnMut(IndexScanNodeRef<'_>),
) {
    if let Some(scan) = IndexScanNodeRef::from_plan(plan) {
        visit(scan);
    }
    if let Some(leaf) = plan.downcast_ref::<datafusion_distributed::DistributedLeafExec>() {
        visit_index_scans(leaf.original(), visit);
        for variant in leaf.variants() {
            visit_index_scans(variant, visit);
        }
        return;
    }
    if let Some(fp) = plan.downcast_ref::<FilterPassthroughExec>() {
        visit_index_scans(fp.inner(), visit);
        return;
    }
    for child in plan.children() {
        visit_index_scans(child, visit);
    }
}

/// Visit every [`PgSearchScanPlan`] reachable from `plan`, including scans wrapped in
/// [`DistributedLeafExec`].
pub fn visit_scan_nodes(plan: &Arc<dyn ExecutionPlan>, visit: &mut impl FnMut(&PgSearchScanPlan)) {
    visit_index_scans(plan, &mut |scan| {
        if let IndexScanNodeRef::PgSearch(pg_scan) = scan {
            visit(pg_scan);
        }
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
}

impl std::fmt::Debug for CtidResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CtidResolver")
            .field("indexrelid", &self.indexrelid)
            .finish_non_exhaustive()
    }
}

impl CtidResolver {
    pub fn new(indexrelid: u32, ffhelper: Arc<FFHelper>) -> Self {
        Self {
            indexrelid,
            ffhelper,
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
    visit_index_scans(plan, &mut |scan| {
        if found.is_none()
            && scan.deferred_ctid_plan_position() == Some(plan_position)
            && let Some(ffhelper) = scan.ffhelper()
        {
            found = Some(CtidResolver::new(scan.indexrelid(), ffhelper));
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
            plan.core.segment_pruning = std::sync::OnceLock::from(estimate);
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
