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

//! Lazy sorted scan configuration and stream execution for [`PgSearchScanPlan`].
//!
//! Supports iterative, expanding-window Sorted Access (`SA`) for `BaseScan` Top-K and
//! [`RankJoinExec`](crate::scan::rank_join_exec::RankJoinExec), as well as on-demand Random Access
//! (`RA`) join-key point lookups and tagless `ScanMode::Disjunctive` scoring.
//!
//! [`PgSearchScanPlan`]: crate::scan::execution_plan::PgSearchScanPlan

use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use arrow_array::RecordBatch;
use arrow_schema::SchemaRef;
use datafusion::common::tree_node::TreeNode;
use datafusion::common::{DataFusionError, Result, ScalarValue};
use datafusion::physical_expr::expressions::{DynamicFilterPhysicalExpr, Literal};
use datafusion::physical_expr::{DynamicFilterTracking, LexOrdering, PhysicalExpr};
use datafusion::physical_plan::expressions::InListExpr;
use datafusion::physical_plan::joins::HashTableLookupExpr;
use datafusion::physical_plan::metrics::{
    BaselineMetrics, Count, ExecutionPlanMetricsSet, MetricBuilder, RecordOutput,
};
use futures::Stream;
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tantivy::index::SegmentId;

use crate::api::{HashSet, OrderByFeature, OrderByInfo};
use crate::index::fast_fields_helper::FFHelper;
use crate::index::reader::index::{
    MultiSegmentSearchResults, RaLookupWeights, SearchIndexReader, TopKAuxiliaryCollector,
    TopKEmittedDocs, TopKLimit, TopKOffset, TopKSearch, TopKWindow, VectorRouting,
};
use crate::index::reader::vector::VectorFilterPlan;
use crate::index::reader::vector_scan_stats::VectorScanStats;
use crate::index::stats::{PartitionSegments, segments_for_partition};
use crate::postgres::ParallelScanState;
use crate::postgres::customscan::mpp::MainThreadToken;
use crate::postgres::customscan::mpp::interrupt::{
    check_for_cancel, check_for_interrupts_or_cancel,
};
use crate::postgres::customscan::parallel::checkout_segment_for_source;
use crate::postgres::heap::{TopKRetryState, VisibilityChecker};
use crate::query::SearchQueryInput;
use crate::scan::Scanner;
use crate::scan::dynamic_segment_pruner::DynamicSegmentPruner;
use crate::scan::execution_plan::{
    FilterStepMetrics, ScanState, ScanStreamContext, ScannerConfig, build_filters,
};
use crate::scan::pre_filter::{
    InListLinearFallback, PreFilter, PreFilters, RankLookupPhysicalExpr,
};
use crate::scan::range_partitioning::RangePartitioning;
use crate::scan::vector_metrics::VectorScanMetrics;

/// Controls how a non-range-partitioned (`ExecutionState::Shared`) lazy-sorted
/// `PgSearchScanPlan` interacts with `ParallelScanState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LazyParallelMode {
    /// Claims segments from the shared `ParallelScanState` worker pool (when present)
    /// and, for single-table `BaseScan` (`source_idx.is_none()`), shares the cross-worker
    /// Top-K threshold on the initial window pull.
    WorkerPool,
    /// Ignores `ParallelScanState` so a single-task `RankJoinExec` leaf scan searches all
    /// segments in the index without cross-worker segment claiming or threshold sharing.
    Unpartitioned,
}

/// Estimated probability `[0.0, 1.0]` that a candidate document from a Top-K scan
/// survives downstream filtering (e.g., MVCC heap visibility in `BaseScan`, `RA`
/// join probes and cross-table tag/base filters in `RankJoinExec`, or unpushed
/// `HashJoinExec` filters above a `lazy_sort` probe scan).
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize)]
pub struct TopKSelectivity(pub f64);

impl TopKSelectivity {
    pub const ALL: Self = Self(1.0);

    /// Estimates the MVCC visibility selectivity of `heaprelid` from PostgreSQL's
    /// live and dead tuple statistics using Laplace smoothing:
    /// `p_live = (1 + n_live) / ((1 + n_live) + (1 + n_dead))`.
    pub fn from_heap_visibility(heaprelid: pgrx::pg_sys::Oid) -> Self {
        let (n_dead, n_live) = unsafe {
            let n_dead = pgrx::direct_function_call::<i64>(
                pgrx::pg_sys::pg_stat_get_dead_tuples,
                &[pgrx::IntoDatum::into_datum(heaprelid)],
            )
            .unwrap();
            let n_live = pgrx::direct_function_call::<i64>(
                pgrx::pg_sys::pg_stat_get_live_tuples,
                &[pgrx::IntoDatum::into_datum(heaprelid)],
            )
            .unwrap();
            (n_dead.max(0) as f64, n_live.max(0) as f64)
        };
        let live = 1.0 + n_live;
        let dead = 1.0 + n_dead;
        Self(live / (live + dead))
    }

    /// Combines two independent survival selectivities conjunctively: `P(A and B) = P(A) * P(B)`.
    pub fn and(self, other: Self) -> Self {
        Self((self.0 * other.0).clamp(0.0, 1.0))
    }

    /// Combines two independent match probabilities disjunctively: `P(A or B) = 1 - (1 - P(A))(1 - P(B))`.
    pub fn or(self, other: Self) -> Self {
        let p_a = self.0.clamp(0.0, 1.0);
        let p_b = other.0.clamp(0.0, 1.0);
        Self((1.0 - (1.0 - p_a) * (1.0 - p_b)).clamp(0.0, 1.0))
    }

    /// Scales an existing `base_window` inversely by `self`, clamped to `max_topk_chunk_size`.
    fn scale_window(self, base_window: f64) -> f64 {
        if base_window <= 0.0 {
            return 0.0;
        }
        let max_window = crate::gucs::max_topk_chunk_size().max(1) as f64;
        let min_window = base_window.min(max_window);
        let s = self.0.clamp(0.0, 1.0);
        (base_window / s).clamp(min_window, max_window)
    }

    /// Computes the initial Top-K window size for a target `k` and base `fetch_multiplier`,
    /// scaled inversely by `self` and clamped to `max_topk_chunk_size`.
    pub fn compute_initial_window(self, k: usize, fetch_multiplier: f64) -> f64 {
        let base_window = ((k as f64) * fetch_multiplier).max(1.0);
        self.scale_window(base_window)
    }
}

/// Process-local telemetry and first-pull auxiliary collector hook for `BaseScan`'s `TopKScanExecState`.
#[derive(Default)]
pub struct LazySortTelemetryState {
    pub first_pull_aux_collector: Option<TopKAuxiliaryCollector>,
    pub queries_executed: usize,
    pub vector_stats: VectorScanStats,
    pub first_pull_aggregation: Option<(IntermediateAggregationResults, Option<usize>)>,
}

pub type LazySortTelemetry =
    Arc<Mutex<crate::postgres::customscan::mpp::MainThread<LazySortTelemetryState>>>;

/// Configures [`PgSearchScanPlan`](crate::scan::execution_plan::PgSearchScanPlan) for iterative,
/// expanding-window Sorted Access (`SA`) and/or on-demand Random Access (`RA`) join-key point
/// lookups within a single stream:
///
/// - **Interleaved `SA + RA` & Deduplication (`emitted_docs`)**:
///   Each stream poll first checks `dynamic_filters` for a
///   [`RankLookupPhysicalExpr`]. If present,
///   it executes a `TermSetQuery` point lookup (`SearchIndexReader::search_ra_lookup`) without
///   advancing the `SA` window offset. Otherwise, it pulls the next expanding `SA` Top-K window
///   `[offset .. offset + local_limit)` via `search_top_k_in_segments`. Both `SA` and `RA` pulls
///   share `emitted_docs` so no document is ever emitted twice.
/// - **`RA`-Only Mode (`initial_window == 0.0`)**:
///   Used for unscored (`NRJN`) inputs of [`RankJoinExec`](crate::scan::rank_join_exec::RankJoinExec).
///   `SA` is immediately marked exhausted (`lit(false)` on the parent `DynamicFilterPhysicalExpr`)
///   and the scan only executes `RA` point lookups requested by the parent join.
/// - **`ScanMode::Disjunctive` Scoring**:
///   `SA` searches the union of positive-score queries (`with_disjunctive_sa_queries`) so
///   `0.0`-score documents are never visited by `SA`, while `RA` point lookups score `ra_weights`
///   directly on matched `DocId`s (returning `0.0` when a document satisfies `base_query` and the
///   join key but none of `disjunct_queries`). A non-`All` `base_query` is a `0.0`-score filter on
///   both streams.
#[derive(Clone)]
pub struct LazySortConfig {
    /// Tantivy sort keys passed to `search_top_k_in_segments`.
    /// When `None`, the scan uses `search_top_k_unordered_in_segments` (or `RA`-only mode when
    /// `initial_window == 0.0`).
    pub orderby_info: Option<Vec<OrderByInfo>>,
    /// DataFusion physical ordering declared in `EquivalenceProperties` when `orderby_info` is `Some`.
    pub ordering: Option<LexOrdering>,
    /// Initial Top-K window size (`TopKSelectivity::compute_initial_window` for `BaseScan` and joins,
    /// or `0.0` for `RA`-only mode).
    pub initial_window: f64,
    /// Combined build-side selectivity of upstream `HashJoinExec` nodes along a `lazy_sort` probe
    /// spine. Used at stream initialization to scale `initial_window` when a join dynamic filter
    /// was not pushed into the Tantivy reader (e.g. a multi-column `HashTableLookupExpr` or
    /// unpushable join key), and to scale `estimate_vector_matches` when re-planning
    /// `VectorFilterStrategy` after pushing an `InList` (`TermSetQuery`) or `HashTableLookupExpr`
    /// (`TermPredicateQuery`) into a vector scan.
    pub unpushed_join_selectivity: TopKSelectivity,
    /// Controls how a non-range-partitioned (`ExecutionState::Shared`) scan interacts with
    /// `ParallelScanState` for segment claiming and first-pull cross-worker threshold sharing.
    pub parallel_mode: LazyParallelMode,
    /// Optional process-local telemetry and first-pull auxiliary collector hook for `BaseScan`.
    pub telemetry: Option<LazySortTelemetry>,
}

impl std::fmt::Debug for LazySortConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazySortConfig")
            .field("orderby_info", &self.orderby_info)
            .field("ordering", &self.ordering)
            .field("initial_window", &self.initial_window)
            .field("unpushed_join_selectivity", &self.unpushed_join_selectivity)
            .field("parallel_mode", &self.parallel_mode)
            .field("has_telemetry", &self.telemetry.is_some())
            .finish()
    }
}

/// Tracks the expanding window `[offset .. offset + limit)` across iterative Top-K pulls.
///
/// TODO: Make Sorted Access (`SA`) truly lazy/incremental across pulls instead of re-executing
/// `search_top_k_in_segments` (or `search_top_k_segments_with_range_filter`) from scratch with an
/// increasing `offset` on each retry: <https://github.com/paradedb/paradedb/issues/7243>.
/// Re-running `TopDocs` with `offset + limit` re-traverses and re-scores all `offset` previously
/// emitted documents on every pull; maintaining stateful per-segment cursors or passing the last
/// emitted `(sort_key, DocAddress)` bound into the collector would allow each pull to collect only
/// `limit` new documents.
enum WindowStep {
    FirstPull,
    Retry { chunk_size: usize },
    Exhausted,
}

struct WindowPull {
    window: TopKWindow,
    is_first_pull: bool,
}

struct TopKWindowCursor {
    initial_window: f64,
    next_offset: TopKOffset,
    step: WindowStep,
}

impl TopKWindowCursor {
    fn new(initial_window: f64) -> Self {
        Self {
            initial_window,
            next_offset: TopKOffset(0),
            step: if initial_window <= 0.0 {
                WindowStep::Exhausted
            } else {
                WindowStep::FirstPull
            },
        }
    }

    fn is_exhausted(&self) -> bool {
        matches!(self.step, WindowStep::Exhausted)
    }

    fn mark_exhausted(&mut self) {
        self.step = WindowStep::Exhausted;
    }

    fn next_window(&mut self) -> Option<WindowPull> {
        let (chunk_size, is_first_pull) = match self.step {
            WindowStep::Exhausted => return None,
            WindowStep::FirstPull => {
                self.step = WindowStep::Retry { chunk_size: 0 };
                (0, true)
            }
            WindowStep::Retry { chunk_size } => {
                let (retry_scale, max_chunk_size) =
                    crate::postgres::customscan::mpp::run_on_main_thread(|_| {
                        (
                            crate::gucs::topk_retry_scale_factor(),
                            crate::gucs::max_topk_chunk_size() as usize,
                        )
                    });
                let next_chunk_size = (chunk_size * retry_scale as usize)
                    .max((self.initial_window * retry_scale as f64) as usize)
                    .min(max_chunk_size);
                self.step = WindowStep::Retry {
                    chunk_size: next_chunk_size,
                };
                (next_chunk_size, false)
            }
        };
        let local_limit = self.initial_window.max(chunk_size as f64) as usize;
        if local_limit == 0 {
            self.step = WindowStep::Exhausted;
            return None;
        }
        let offset = self.next_offset;
        self.next_offset = TopKOffset(offset.0 + local_limit);
        Some(WindowPull {
            window: TopKWindow {
                limit: TopKLimit(local_limit),
                offset,
            },
            is_first_pull,
        })
    }
}

/// Encapsulates segment selection and Top-K window execution across iterative pulls.
enum LazySegmentTarget {
    /// Range-partitioned segment classification and partition bounds.
    RangePartitioned {
        target: Box<(PartitionSegments, SearchQueryInput)>,
    },
    /// Static disjoint segment assignment for remote TCP MPP tasks (no DSM `ParallelScanState`).
    Assigned { segments: Vec<SegmentId> },
    Dynamic {
        parallel_state: Option<*mut ParallelScanState>,
        source_idx: Option<usize>,
        claimed_segments: RefCell<Vec<SegmentId>>,
        all_segments_claimed: Cell<bool>,
        segment_pruner: Option<DynamicSegmentPruner>,
    },
}

impl LazySegmentTarget {
    fn new(
        reader: &SearchIndexReader,
        range_boundaries: Option<&RangePartitioning>,
        assigned_partition_segments: Option<PartitionSegments>,
        assigned_segments: Option<Vec<SegmentId>>,
        target_partition: usize,
        parallel_state: Option<*mut ParallelScanState>,
        source_idx: Option<usize>,
    ) -> Self {
        if let Some(rb) = range_boundaries {
            let segments = assigned_partition_segments
                .unwrap_or_else(|| segments_for_partition(reader, rb, target_partition));
            let bounds = rb.partition_bounds(target_partition);
            Self::RangePartitioned {
                target: Box::new((segments, bounds)),
            }
        } else if let Some(segments) = assigned_segments {
            Self::Assigned { segments }
        } else {
            Self::Dynamic {
                parallel_state,
                source_idx,
                claimed_segments: RefCell::new(if parallel_state.is_none() {
                    reader.segment_ids()
                } else {
                    Vec::new()
                }),
                all_segments_claimed: Cell::new(parallel_state.is_none()),
                segment_pruner: None,
            }
        }
    }

    /// Drops the segments `pruner` rules out and returns how many. Segments still to be claimed
    /// from a `ParallelScanState` are checked as they are claimed instead.
    ///
    /// `pruner` must not be refreshed afterwards: `TopKWindowCursor` offsets count the rows of
    /// earlier windows, so the segment set has to stay the same across pulls.
    fn prune(&mut self, reader: &SearchIndexReader, pruner: DynamicSegmentPruner) -> usize {
        match self {
            Self::RangePartitioned { target } => {
                let (segments, _) = target.as_mut();
                let rejected = rejected_segments(
                    reader,
                    &pruner,
                    segments
                        .included
                        .iter()
                        .chain(&segments.partially_included)
                        .copied(),
                );
                segments.included.retain(|id| !rejected.contains(id));
                segments
                    .partially_included
                    .retain(|id| !rejected.contains(id));
                rejected.len()
            }
            Self::Assigned { segments } => {
                let rejected = rejected_segments(reader, &pruner, segments.iter().copied());
                segments.retain(|id| !rejected.contains(id));
                rejected.len()
            }
            Self::Dynamic {
                parallel_state: None,
                claimed_segments,
                ..
            } => {
                let mut segments = claimed_segments.borrow_mut();
                let rejected = rejected_segments(reader, &pruner, segments.iter().copied());
                segments.retain(|id| !rejected.contains(id));
                rejected.len()
            }
            Self::Dynamic { segment_pruner, .. } => {
                *segment_pruner = Some(pruner);
                0
            }
        }
    }

    fn range_target(&self) -> Option<&(PartitionSegments, SearchQueryInput)> {
        match self {
            Self::RangePartitioned { target } => Some(target.as_ref()),
            Self::Assigned { .. } | Self::Dynamic { .. } => None,
        }
    }

    fn claimed_segment_count(&self) -> Option<usize> {
        match self {
            Self::Dynamic {
                parallel_state: Some(_),
                claimed_segments,
                ..
            } => Some(claimed_segments.borrow().len()),
            Self::Assigned { segments } => Some(segments.len()),
            _ => None,
        }
    }

    /// Adds the segments rejected while claiming to `segments_pruned`.
    fn search_window(
        &self,
        reader: &SearchIndexReader,
        lazy_sort: &LazySortConfig,
        pull: &WindowPull,
        routing: &VectorRouting,
        segments_pruned: &mut usize,
    ) -> TopKSearch {
        match self {
            Self::RangePartitioned { target } => {
                let (segments, bounds) = target.as_ref();
                if let Some(ref orderby_info) = lazy_sort.orderby_info {
                    reader.search_top_k_segments_with_range_filter(
                        segments,
                        bounds,
                        orderby_info,
                        pull.window,
                        routing,
                    )
                } else {
                    reader.search_top_k_unordered_segments_with_range_filter(
                        segments,
                        bounds,
                        pull.window,
                    )
                }
            }
            Self::Assigned { segments } => {
                let aux_collector = if pull.is_first_pull {
                    lazy_sort.telemetry.as_ref().and_then(|t| {
                        crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                            t.lock()
                                .unwrap()
                                .get_mut(token)
                                .first_pull_aux_collector
                                .take()
                        })
                    })
                } else {
                    None
                };
                let seg_iter = segments
                    .iter()
                    .copied()
                    .take_while(|_| !check_for_interrupts_or_cancel());
                if let Some(ref orderby_info) = lazy_sort.orderby_info {
                    reader.search_top_k_in_segments(
                        seg_iter,
                        orderby_info,
                        pull.window.limit.0,
                        pull.window.offset.0,
                        aux_collector,
                        None,
                        routing,
                    )
                } else {
                    let mut res = reader.search_top_k_unordered_in_segments(
                        seg_iter,
                        pull.window.limit.0,
                        pull.window.offset.0,
                    );
                    if !check_for_interrupts_or_cancel()
                        && let Some(aux) = aux_collector
                    {
                        let segs_for_agg = segments
                            .iter()
                            .copied()
                            .take_while(|_| !check_for_interrupts_or_cancel());
                        res.aggregation_results = Some(if let Some(vischeck) = aux.vischeck {
                            reader.collect_segments(
                                segs_for_agg,
                                crate::aggregate::mvcc_collector::MVCCFilterCollector::new(
                                    aux.aggregation_collector,
                                    vischeck,
                                ),
                            )
                        } else {
                            reader.collect_segments(segs_for_agg, aux.aggregation_collector)
                        });
                    }
                    res
                }
            }
            Self::Dynamic {
                parallel_state,
                source_idx,
                claimed_segments,
                all_segments_claimed,
                segment_pruner,
            } => {
                let aux_collector = if pull.is_first_pull {
                    lazy_sort.telemetry.as_ref().and_then(|t| {
                        crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                            t.lock()
                                .unwrap()
                                .get_mut(token)
                                .first_pull_aux_collector
                                .take()
                        })
                    })
                } else {
                    None
                };
                // Cross-worker DSM threshold sharing (`ParallelScanState::shared_threshold`) is
                // only valid for single-table `BaseScan` (`source_idx.is_none()`); in `JoinScan`
                // (`source_idx.is_some()`), passing `None` uses Tantivy's single-process shared
                // threshold within each worker's scan without pruning against another worker's
                // pre-join candidates.
                let shared_threshold_state = match lazy_sort.parallel_mode {
                    LazyParallelMode::WorkerPool if pull.is_first_pull && source_idx.is_none() => {
                        *parallel_state
                    }
                    LazyParallelMode::WorkerPool | LazyParallelMode::Unpartitioned => None,
                };
                let seg_iter = Self::dynamic_segment_iter(
                    reader,
                    *parallel_state,
                    source_idx.unwrap_or(0),
                    claimed_segments,
                    all_segments_claimed,
                    segment_pruner.as_ref(),
                    segments_pruned,
                );
                if let Some(ref orderby_info) = lazy_sort.orderby_info {
                    reader.search_top_k_in_segments(
                        seg_iter,
                        orderby_info,
                        pull.window.limit.0,
                        pull.window.offset.0,
                        aux_collector,
                        shared_threshold_state,
                        routing,
                    )
                } else {
                    let mut res = reader.search_top_k_unordered_in_segments(
                        seg_iter,
                        pull.window.limit.0,
                        pull.window.offset.0,
                    );
                    if !check_for_interrupts_or_cancel()
                        && let Some(aux) = aux_collector
                    {
                        res.aggregation_results = Some(Self::collect_unordered_aux_aggregation(
                            reader,
                            claimed_segments,
                            aux,
                        ));
                    }
                    res
                }
            }
        }
    }

    fn dynamic_segment_iter<'a>(
        reader: &'a SearchIndexReader,
        parallel_state: Option<*mut ParallelScanState>,
        claim_source_idx: usize,
        claimed_segments: &'a RefCell<Vec<SegmentId>>,
        all_segments_claimed: &'a Cell<bool>,
        segment_pruner: Option<&'a DynamicSegmentPruner>,
        segments_pruned: &'a mut usize,
    ) -> impl Iterator<Item = SegmentId> + 'a {
        let already_claimed = claimed_segments.borrow().clone();
        already_claimed
            .into_iter()
            .take_while(|_| !check_for_interrupts_or_cancel())
            .chain(std::iter::from_fn(move || {
                let ps = parallel_state?;
                loop {
                    if all_segments_claimed.get() || check_for_interrupts_or_cancel() {
                        return None;
                    }
                    let Some(segment_id) =
                        (unsafe { checkout_segment_for_source(ps, claim_source_idx) })
                    else {
                        all_segments_claimed.set(true);
                        return None;
                    };
                    if segment_pruner.is_some_and(|pruner| {
                        !rejected_segments(reader, pruner, std::iter::once(segment_id)).is_empty()
                    }) {
                        *segments_pruned += 1;
                        continue;
                    }
                    claimed_segments.borrow_mut().push(segment_id);
                    return Some(segment_id);
                }
            }))
    }

    fn collect_unordered_aux_aggregation(
        reader: &SearchIndexReader,
        claimed_segments: &RefCell<Vec<SegmentId>>,
        aux: TopKAuxiliaryCollector,
    ) -> IntermediateAggregationResults {
        let segs_for_agg = claimed_segments
            .borrow()
            .clone()
            .into_iter()
            .take_while(|_| !check_for_interrupts_or_cancel());
        if let Some(vischeck) = aux.vischeck {
            reader.collect_segments(
                segs_for_agg,
                crate::aggregate::mvcc_collector::MVCCFilterCollector::new(
                    aux.aggregation_collector,
                    vischeck,
                ),
            )
        } else {
            reader.collect_segments(segs_for_agg, aux.aggregation_collector)
        }
    }
}

/// The segments of `ids` that `pruner` rules out. Empty and statically pruned segments are
/// dropped by the search itself: leave them to it, so they are not read or counted here.
fn rejected_segments(
    reader: &SearchIndexReader,
    pruner: &DynamicSegmentPruner,
    ids: impl Iterator<Item = SegmentId>,
) -> HashSet<SegmentId> {
    let snapshot = reader.segment_stats_snapshot();
    let (ids, ordinals): (Vec<_>, Vec<_>) = ids
        .filter_map(|id| Some((id, snapshot.segment_ordinal(id)?)))
        .filter(|(_, ordinal)| reader.is_candidate(*ordinal))
        .unzip();
    ids.into_iter()
        .zip(pruner.prune(reader, &ordinals))
        .filter_map(|(id, keep)| (!keep).then_some(id))
        .collect()
}

fn record_segments_pruned(
    plan_metrics: &ExecutionPlanMetricsSet,
    target_partition: usize,
    segments_pruned: usize,
) {
    if segments_pruned > 0 {
        MetricBuilder::new(plan_metrics)
            .counter("segments_pruned_dynamic", target_partition)
            .add(segments_pruned);
    }
}

fn init_lazy_sort_scanner(
    reader: &SearchIndexReader,
    scanner_config: ScannerConfig,
    scan_fetched_fields: &[String],
) -> Result<Scanner> {
    let need_scores = scanner_config
        .which_fast_fields
        .iter()
        .any(|wff| wff.is_score());
    let mut scanner = Scanner::new(
        MultiSegmentSearchResults::empty(reader.searcher().clone()),
        scanner_config.batch_size_hint,
        scanner_config.which_fast_fields,
        scanner_config.heap_relid,
    );
    scanner.register_tagged_queries(&scanner_config.scan_mode, reader, need_scores)?;
    if !scan_fetched_fields.is_empty() {
        scanner.fetch_ordinals_in_scan(scan_fetched_fields);
    }
    Ok(scanner)
}

/// How a lazy-sorted scan interacts with a parent [`RankJoinExec`](crate::scan::rank_join_exec::RankJoinExec)
/// when Sorted Access (`SA`) reaches the end of the index.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExhaustionBehavior {
    /// Standalone `BaseScan` Top-K (no parent `RankJoinExec` sentinel).
    TerminateStream,
    /// `RankJoinExec` leaf whose `SA` and `RA` match sets are identical (`ScanMode::Standard`
    /// or `ScanMode::Tagged` with `initial_window > 0`): once `SA` is exhausted, signals
    /// `Boolean(None)` so the parent disables both `SA` and `RA`, then terminates.
    SignalBothExhausted,
    /// `RankJoinExec` leaf that must remain open for `RA` point lookups after `SA` is exhausted
    /// (`ScanMode::Disjunctive` or `RA`-only `initial_window <= 0.0`): signals `lit(false)` and
    /// yields empty `SA` batches until the parent drops the stream.
    KeepAliveForRa,
}

fn prepare_sa_and_ra(
    reader: &SearchIndexReader,
    scan_mode: &crate::scan::ScanMode,
    pushed: bool,
    range_target: Option<&(PartitionSegments, SearchQueryInput)>,
) -> (SearchIndexReader, RaLookupWeights, bool) {
    let (sa_reader, is_disjunctive_sa, base_is_match_all, ra_disjunct_queries) = match scan_mode {
        crate::scan::ScanMode::Disjunctive {
            base_query,
            disjunct_queries,
        } => {
            let has_disjuncts = !disjunct_queries.is_empty();
            let replace_query = matches!(base_query.as_ref(), SearchQueryInput::All) && !pushed;
            // The reader was opened with the unwrapped base, so the `0.0` score is applied here.
            // `RA` never scores the base when disjuncts exist (`prepare_ra_lookup_weights`), and
            // `RankJoinExec` bounds `RA`-only partners at `0.0`, so `SA` must not score it either.
            let sa = if has_disjuncts && replace_query {
                reader
                    .clone()
                    .with_disjunctive_sa_queries(true, disjunct_queries)
            } else if has_disjuncts {
                reader
                    .clone()
                    .with_constant_score(0.0)
                    .with_disjunctive_sa_queries(false, disjunct_queries)
            } else {
                reader.clone()
            };
            (
                sa,
                has_disjuncts,
                replace_query,
                disjunct_queries.as_slice(),
            )
        }
        crate::scan::ScanMode::Standard { query }
        | crate::scan::ScanMode::Tagged {
            base_query: query, ..
        } => (
            reader.clone(),
            false,
            matches!(query.as_ref(), SearchQueryInput::All) && !pushed,
            &[][..],
        ),
    };
    let ra_weights =
        reader.prepare_ra_lookup_weights(range_target, base_is_match_all, ra_disjunct_queries);
    (sa_reader, ra_weights, is_disjunctive_sa)
}

fn update_scanner_filters(
    scanner: &Scanner,
    dynamic_filters: &[Arc<dyn PhysicalExpr>],
    schema: &SchemaRef,
    score_column_schema_idx: Option<usize>,
) -> Result<(Vec<PreFilter>, Option<f32>)> {
    let (pre_filters, score_threshold) =
        build_filters(dynamic_filters, schema, score_column_schema_idx)?;
    let pushable_score_threshold = scanner
        .can_pushdown_score_threshold()
        .then_some(score_threshold)
        .flatten();
    Ok((pre_filters, pushable_score_threshold))
}

fn record_pull_telemetry(
    lazy_sort: &LazySortConfig,
    segment_target: &LazySegmentTarget,
    top_k_search: &mut TopKSearch,
    queries: &Count,
) {
    queries.add(1);
    if let Some(ref telemetry) = lazy_sort.telemetry {
        crate::postgres::customscan::mpp::run_on_main_thread(|token| {
            let mut guard = telemetry.lock().unwrap();
            let telem = guard.get_mut(token);
            telem.queries_executed += 1;
            if !top_k_search.vector_stats.is_empty() {
                telem
                    .vector_stats
                    .extend(std::mem::take(&mut top_k_search.vector_stats));
            }
            if let Some(agg_result) = top_k_search.aggregation_results.take() {
                telem.first_pull_aggregation =
                    Some((agg_result, segment_target.claimed_segment_count()));
            }
        });
    }
}

/// Returns `true` when an upstream `HashJoinExec` filter was not pushed into the Tantivy reader
/// (e.g. a multi-column `HashTableLookupExpr`, an unpushable `InListExpr`, or an expression join
/// key with no dynamic filter), excluding empty build sides (`lit(false)`).
///
/// Every entry in `PgSearchScanPlan::dynamic_filters` starts as a `DynamicFilterPhysicalExpr` and
/// only becomes `DynamicFilterTracking::Static` when `try_dynamic_filter_pushdown` pushes at least
/// one `InListExpr` or `HashTableLookupExpr` into `reader` and replaces it with `lit(true)`.
/// DataFusion wraps join dynamic filters with min/max bounds (`col >= min AND col <= max AND ...`),
/// leaving a redundant static `col >= min AND col <= max AND true` expression after pushdown; that
/// rewritten static expression only represents an unpushed filter if a sibling `InListExpr` or
/// `HashTableLookupExpr` remained unpushed.
fn has_unpushed_join_filter(pushed: bool, dynamic_filters: &[Arc<dyn PhysicalExpr>]) -> bool {
    let mut saw_unpushed_completed = false;
    for df in dynamic_filters {
        match DynamicFilterTracking::classify(df) {
            DynamicFilterTracking::AllComplete => {
                let resolved = df
                    .downcast_ref::<DynamicFilterPhysicalExpr>()
                    .and_then(|dyn_filter| dyn_filter.current().ok());
                let expr = resolved.as_ref().unwrap_or(df);
                if let Some(lit) = expr.downcast_ref::<Literal>() {
                    match lit.value() {
                        ScalarValue::Boolean(Some(false)) => return false,
                        ScalarValue::Boolean(Some(true)) => continue,
                        _ => {}
                    }
                }
                saw_unpushed_completed = true;
            }
            DynamicFilterTracking::Static => {
                if let Some(lit) = df.downcast_ref::<Literal>()
                    && matches!(lit.value(), ScalarValue::Boolean(Some(false)))
                {
                    return false;
                }
                if df
                    .exists(|node| Ok(node.is::<InListExpr>() || node.is::<HashTableLookupExpr>()))
                    .unwrap_or(false)
                {
                    saw_unpushed_completed = true;
                }
            }
            DynamicFilterTracking::Watching(_) => {}
        }
    }
    !pushed || saw_unpushed_completed
}

/// Mutable state machine driving a lazy-sorted [`PgSearchScanPlan`] stream across
/// interleaved Sorted Access (`SA`) Top-K windows and Random Access (`RA`) point lookups.
///
/// [`PgSearchScanPlan`]: crate::scan::execution_plan::PgSearchScanPlan
struct LazySortStreamState {
    lazy_sort: LazySortConfig,
    reader: SearchIndexReader,
    sa_reader: SearchIndexReader,
    ra_weights: RaLookupWeights,
    scanner: Scanner,
    ffhelper: Arc<FFHelper>,
    visibility: Box<VisibilityChecker>,
    segment_target: LazySegmentTarget,
    vector_routing: VectorRouting,
    window_cursor: TopKWindowCursor,
    retry_state: Option<TopKRetryState>,
    applied_rejections: usize,
    rejected_ranked_count: usize,
    filter_metrics: FilterStepMetrics,
    remote_vis_metrics: crate::scan::execution_plan::RemoteVisMetricFlusher,
    dynamic_filters: Vec<Arc<dyn PhysicalExpr>>,
    schema: SchemaRef,
    score_column_schema_idx: Option<usize>,
    target_partition: usize,
    plan_metrics: ExecutionPlanMetricsSet,
    baseline_metrics: BaselineMetrics,
    queries: Count,
    rows_scanned: Option<Count>,
    rows_pruned: Option<Count>,
    emitted_docs: TopKEmittedDocs,
    exhaustion_behavior: ExhaustionBehavior,
    /// The vector statistics of this partition's pulls and where they are published.
    vector: Option<(VectorScanMetrics, VectorScanStats)>,
}

impl LazySortStreamState {
    /// Pushes static/completed dynamic filters into the index reader before the first pull,
    /// then initializes the segment target, `SA`/`RA` readers, batch materializer, and
    /// expanding-window cursor.
    fn init(
        ctx: ScanStreamContext,
        lazy_sort: LazySortConfig,
        retry_state: Option<TopKRetryState>,
        token: MainThreadToken,
    ) -> Result<Self> {
        let ScanStreamContext {
            vector_metrics,
            vector_filtered,
            vector_routing,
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

        let ScanState {
            source_idx,
            planner_estimated_rows: _,
            scanner_config,
            ffhelper,
            mut visibility,
            mut reader,
        } = scan_state.take(token).expect("ScanState initialized once");
        visibility.set_topk_retry_state(retry_state.clone());
        if vector_metrics.is_some() {
            reader.vector_segment_info = true;
        }
        let parallel_state = parallel_state.map(|p| *p.get(token));
        let score_column_schema_idx = scanner_config
            .which_fast_fields
            .iter()
            .position(|wff| wff.is_score());

        let queries = MetricBuilder::new(&plan_metrics).counter("queries", target_partition);
        let vector_order_field = lazy_sort
            .orderby_info
            .as_deref()
            .and_then(|orders| orders.first())
            .and_then(OrderByInfo::as_vector_distance)
            .map(|(field, _, _)| field.clone());
        let pre_push_reader = vector_order_field
            .as_ref()
            .filter(|_| !dynamic_filters.is_empty())
            .map(|_| reader.clone());
        // Before pushdown rewrites the pushed filters to `true`.
        let segment_pruner = DynamicSegmentPruner::new(
            &dynamic_filters,
            &schema,
            &scanner_config.which_fast_fields,
            &reader,
        );
        let filter_metrics = FilterStepMetrics::init(
            &mut reader,
            &schema,
            &mut dynamic_filters,
            InListLinearFallback::PushToIndex,
        );
        let any_pushed = filter_metrics.any_pushed();
        if any_pushed
            && let (Some(field), Some(base_reader)) = (&vector_order_field, pre_push_reader)
        {
            // Re-plan `VectorFilterStrategy` after `AND`-ing `TermSetQuery` /
            // `TermPredicateQuery`: neither implements `QueryEstimate`, so scale the pre-push
            // match estimate by the join's `unpushed_join_selectivity` while inspecting the
            // updated `reader.weight()` (`uses_fast_fields()`).
            let estimated_matches = (base_reader.estimate_vector_matches()
                * lazy_sort.unpushed_join_selectivity.0)
                .ceil() as usize;
            reader.vector_filter_strategy = Some(
                reader
                    .plan_vector_filter_with_matches(field, estimated_matches)
                    .map_err(|e| DataFusionError::External(e.into_boxed_dyn_error()))?,
            );
        }
        let mut segment_target = LazySegmentTarget::new(
            &reader,
            range_boundaries.as_ref(),
            assigned_partition_segments,
            assigned_segments,
            target_partition,
            parallel_state,
            source_idx,
        );
        let (mut sa_reader, ra_weights, is_disjunctive_sa) = prepare_sa_and_ra(
            &reader,
            &scanner_config.scan_mode,
            any_pushed,
            segment_target.range_target(),
        );
        if is_disjunctive_sa && let Some(field) = &vector_order_field {
            sa_reader.vector_filter_strategy = Some(
                sa_reader
                    .plan_vector_filter(field)
                    .map_err(|e| DataFusionError::External(e.into_boxed_dyn_error()))?,
            );
        }
        let scanner = init_lazy_sort_scanner(&reader, scanner_config, &scan_fetched_fields)?;
        if let Some(metrics) = &vector_metrics
            && (vector_filtered || any_pushed)
            && let Some(strategy) = sa_reader.vector_filter_strategy
        {
            metrics.publish_filtering(VectorFilterPlan::Planned(strategy));
        }

        // `RankJoinRule` sets `LazyParallelMode::Unpartitioned`, and `RankJoinExec` pushes its
        // incomplete (`Watching`) lookup `DynamicFilterPhysicalExpr` to every child that can be
        // `RA`-probed (whereas a `HashJoinExec` build-side filter is already `Static` or
        // `AllComplete` before the probe stream is polled, and the scored child of a root
        // single-sided `NRJN` join has no lookup filter).
        let is_rank_join_leaf = matches!(lazy_sort.parallel_mode, LazyParallelMode::Unpartitioned)
            && dynamic_filters.iter().any(|df| {
                matches!(
                    DynamicFilterTracking::classify(df),
                    DynamicFilterTracking::Watching(_)
                )
            });
        if !is_rank_join_leaf && let Some(mut pruner) = segment_pruner {
            pruner.refresh();
            let segments_pruned = segment_target.prune(&sa_reader, pruner);
            record_segments_pruned(&plan_metrics, target_partition, segments_pruned);
        }
        let effective_initial_window = if !is_rank_join_leaf
            && lazy_sort.unpushed_join_selectivity.0 < 1.0
            && has_unpushed_join_filter(any_pushed, &dynamic_filters)
        {
            lazy_sort
                .unpushed_join_selectivity
                .scale_window(lazy_sort.initial_window)
                .min((reader.total_docs() as f64).max(lazy_sort.initial_window))
        } else {
            lazy_sort.initial_window
        };
        let window_cursor = TopKWindowCursor::new(effective_initial_window);
        let exhaustion_behavior = if !is_rank_join_leaf {
            ExhaustionBehavior::TerminateStream
        } else if is_disjunctive_sa || lazy_sort.initial_window <= 0.0 {
            ExhaustionBehavior::KeepAliveForRa
        } else {
            ExhaustionBehavior::SignalBothExhausted
        };

        Ok(Self {
            lazy_sort,
            reader,
            sa_reader,
            ra_weights,
            scanner,
            ffhelper,
            visibility,
            segment_target,
            vector_routing,
            window_cursor,
            retry_state,
            applied_rejections: 0,
            rejected_ranked_count: 0,
            filter_metrics,
            remote_vis_metrics: crate::scan::execution_plan::RemoteVisMetricFlusher::default(),
            dynamic_filters,
            schema,
            score_column_schema_idx,
            target_partition,
            plan_metrics,
            baseline_metrics,
            queries,
            rows_scanned,
            rows_pruned,
            emitted_docs: TopKEmittedDocs::default(),
            exhaustion_behavior,
            vector: vector_metrics.map(|metrics| (metrics, VectorScanStats::default())),
        })
    }

    /// Checks whether a parent `RankJoinExec` has published a [`RankLookupPhysicalExpr`] in
    /// `dynamic_filters`, consuming it by resetting the filter to `lit(true)`.
    fn take_pending_ra_lookup(&self) -> Option<RankLookupPhysicalExpr> {
        for df in &self.dynamic_filters {
            if let Some(dyn_filter) = df.downcast_ref::<DynamicFilterPhysicalExpr>()
                && let Ok(current_expr) = dyn_filter.current()
                && let Some(lookup) = current_expr.downcast_ref::<RankLookupPhysicalExpr>()
            {
                let local_cols = df.children().into_iter().cloned().collect();
                let cloned = lookup.clone().with_cols(local_cols);
                let _ = dyn_filter.update(datafusion::physical_expr::expressions::lit(true));
                return Some(cloned);
            }
        }
        None
    }

    /// Executes an on-demand Random Access (`RA`) join-key point lookup and materializes
    /// any newly matched documents.
    fn execute_ra_lookup(&mut self, lookup: &RankLookupPhysicalExpr) -> Result<RecordBatch> {
        let timer = self.baseline_metrics.elapsed_compute().timer();
        let (pre_filters, score_threshold) = update_scanner_filters(
            &self.scanner,
            &self.dynamic_filters,
            &self.schema,
            self.score_column_schema_idx,
        )?;
        let pre_filters_wrapper = (!pre_filters.is_empty()).then_some(PreFilters {
            filters: &pre_filters,
            schema: &self.schema,
        });

        let effective_ra_threshold = match (lookup.score_threshold(), score_threshold) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let ra_batch = if let Some(lookup_query) =
            crate::scan::pre_filter::try_convert_rank_lookup_to_query(
                lookup,
                &self.schema,
                self.reader.schema(),
                self.reader.index_created_by_version(),
                Some(self.filter_metrics.inlist_sink()),
            ) {
            let ra_results = self.reader.search_ra_lookup(
                &self.ra_weights,
                lookup_query,
                effective_ra_threshold,
                &mut self.emitted_docs,
            );
            check_for_cancel()?;
            self.queries.add(1);
            MetricBuilder::new(&self.plan_metrics)
                .counter("ra_queries", self.target_partition)
                .add(1);
            if !ra_results.is_empty() {
                let batch = self.scanner.materialize_topk_window(
                    &ra_results,
                    &self.ffhelper,
                    &mut self.visibility,
                    pre_filters_wrapper.as_ref(),
                    &self.schema,
                )?;
                check_for_cancel()?;
                batch
            } else {
                None
            }
        } else if lookup
            .keys()
            .iter()
            .any(|tuple| !tuple.is_empty() && tuple.iter().all(|s| !s.is_null()))
        {
            return Err(DataFusionError::Internal(format!(
                "Failed to convert non-null RankLookup keys to Tantivy query: {lookup}"
            )));
        } else {
            None
        };
        timer.done();

        self.filter_metrics.flush_ra(
            &self.scanner,
            &self.plan_metrics,
            self.target_partition,
            &self.rows_scanned,
            &self.rows_pruned,
            effective_ra_threshold,
        );
        self.remote_vis_metrics.flush(
            &self.plan_metrics,
            self.target_partition,
            self.visibility.remote_visibility_counters(),
        );

        Ok(ra_batch.unwrap_or_else(|| RecordBatch::new_empty(self.schema.clone())))
    }

    /// Advances the expanding `SA` window cursor, returning `None` once `SA` is exhausted.
    fn next_sa_window(&mut self) -> Option<WindowPull> {
        self.window_cursor.next_window()
    }

    /// Handles an `SA` poll after `SA` has been exhausted: when `KeepAliveForRa`, signals
    /// `lit(false)` to the parent `RankJoinExec` and returns an empty `RecordBatch`; otherwise
    /// returns `None` to terminate the stream.
    fn handle_exhausted_sa(&self) -> Option<RecordBatch> {
        if self.exhaustion_behavior == ExhaustionBehavior::KeepAliveForRa {
            self.signal_parent_sa_exhausted();
            Some(RecordBatch::new_empty(self.schema.clone()))
        } else {
            None
        }
    }

    /// Executes one expanding `SA` Top-K window pull, deduplicating against `emitted_docs`
    /// and materializing surviving rows.
    fn execute_sa_window(&mut self, mut pull: WindowPull) -> Result<Option<RecordBatch>> {
        let timer = self.baseline_metrics.elapsed_compute().timer();
        let distinct = matches!(
            self.lazy_sort.orderby_info.as_deref(),
            Some([
                OrderByInfo {
                    feature: OrderByFeature::VectorDistance {
                        distinct_by: Some(_),
                        ..
                    },
                    ..
                },
                ..
            ])
        );
        if !distinct && let Some(retry_state) = &self.retry_state {
            if let Some(docs) = retry_state.ignore_list_if_changed(self.applied_rejections) {
                self.applied_rejections = docs.len();
                self.rejected_ranked_count = docs
                    .iter()
                    .filter(|doc| self.emitted_docs.get(doc) == Some(&true))
                    .count();
                self.sa_reader.set_topk_rejected_docs(docs);
            }
            pull.window.offset.0 -= self.rejected_ranked_count;
        }
        let (pre_filters, _) = update_scanner_filters(
            &self.scanner,
            &self.dynamic_filters,
            &self.schema,
            self.score_column_schema_idx,
        )?;
        let pre_filters_wrapper = (!pre_filters.is_empty()).then_some(PreFilters {
            filters: &pre_filters,
            schema: &self.schema,
        });

        let (next_batch, exhausted) = loop {
            let mut segments_pruned = 0;
            let mut top_k_search = self.segment_target.search_window(
                &self.sa_reader,
                &self.lazy_sort,
                &pull,
                &self.vector_routing,
                &mut segments_pruned,
            );
            record_segments_pruned(&self.plan_metrics, self.target_partition, segments_pruned);
            check_for_cancel()?;
            if let Some((metrics, stats)) = &mut self.vector {
                stats.extend(std::mem::take(&mut top_k_search.vector_stats));
                metrics.publish(&stats.summary());
            }
            record_pull_telemetry(
                &self.lazy_sort,
                &self.segment_target,
                &mut top_k_search,
                &self.queries,
            );

            let exhausted = top_k_search.results.len() < pull.window.limit.0;
            top_k_search
                .results
                .retain(|(_, doc_addr)| match self.emitted_docs.entry(*doc_addr) {
                    Entry::Vacant(entry) => {
                        if !distinct {
                            entry.insert(true);
                        }
                        true
                    }
                    Entry::Occupied(mut entry) => {
                        entry.insert(true);
                        false
                    }
                });
            let next_batch = if !top_k_search.results.is_empty() {
                let batch = self.scanner.materialize_topk_window(
                    &top_k_search.results,
                    &self.ffhelper,
                    &mut self.visibility,
                    pre_filters_wrapper.as_ref(),
                    &self.schema,
                )?;
                check_for_cancel()?;
                batch
            } else {
                None
            };
            if distinct {
                if let Some(docs) = self
                    .retry_state
                    .as_ref()
                    .and_then(|state| state.ignore_list_if_changed(self.applied_rejections))
                {
                    // An invisible winner can hide a better key. Retry this window before yielding it.
                    self.applied_rejections = docs.len();
                    self.sa_reader.set_topk_rejected_docs(docs);
                    continue;
                }
                self.emitted_docs
                    .extend(top_k_search.results.iter().map(|(_, doc)| (*doc, true)));
            }
            break (next_batch, exhausted);
        };
        if exhausted {
            self.window_cursor.mark_exhausted();
        }
        timer.done();

        self.filter_metrics.flush(
            &self.scanner,
            &self.plan_metrics,
            self.target_partition,
            &self.rows_scanned,
            &self.rows_pruned,
            exhausted,
        );
        self.remote_vis_metrics.flush(
            &self.plan_metrics,
            self.target_partition,
            self.visibility.remote_visibility_counters(),
        );

        if next_batch.is_some() && self.window_cursor.is_exhausted() {
            self.signal_parent_sa_exhausted();
        }
        Ok(next_batch)
    }

    /// Returns `true` when an `SA` pull produced no rows, the index is exhausted, and the scan
    /// does not need to stay open for future `RA` point lookups.
    fn should_terminate_after_empty_sa(&self) -> bool {
        self.window_cursor.is_exhausted()
            && self.exhaustion_behavior != ExhaustionBehavior::KeepAliveForRa
    }

    /// Updates the first dynamic filter with the appropriate `SA`-exhaustion sentinel for a
    /// parent `RankJoinExec`.
    fn signal_parent_sa_exhausted(&self) {
        let sentinel = match self.exhaustion_behavior {
            ExhaustionBehavior::TerminateStream => return,
            ExhaustionBehavior::KeepAliveForRa => {
                datafusion::physical_expr::expressions::lit(false)
            }
            ExhaustionBehavior::SignalBothExhausted => datafusion::physical_expr::expressions::lit(
                datafusion::common::ScalarValue::Boolean(None),
            ),
        };
        // Find the `Watching` lookup filter pushed down by our parent `RankJoinExec` and
        // update it with the exhaustion sentinel.
        if let Some(dyn_filter) = self.dynamic_filters.iter().find_map(|df| {
            matches!(
                DynamicFilterTracking::classify(df),
                DynamicFilterTracking::Watching(_)
            )
            .then(|| df.downcast_ref::<DynamicFilterPhysicalExpr>())
            .flatten()
        }) {
            let _ = dyn_filter.update(sentinel);
        }
    }

    fn record_output(&self, batch: RecordBatch) -> RecordBatch {
        batch.record_output(&self.baseline_metrics)
    }

    fn finish(&self) {
        self.baseline_metrics.done();
    }
}

/// Builds the iterative `SA + RA` execution stream for a lazy-sorted [`PgSearchScanPlan`].
///
/// [`PgSearchScanPlan`]: crate::scan::execution_plan::PgSearchScanPlan
pub(super) fn build_lazy_sort_stream(
    ctx: ScanStreamContext,
    lazy_sort: LazySortConfig,
    retry_state: Option<TopKRetryState>,
) -> impl Stream<Item = Result<RecordBatch>> {
    enum LazySortStep {
        Yield(RecordBatch),
        Continue,
        Done,
    }

    let mut ctx_opt = Some(ctx);
    async_stream::try_stream! {
        let mut state = crate::postgres::customscan::mpp::try_run_on_main_thread(|token| {
            let ctx = ctx_opt.take().expect("ScanStreamContext initialized once");
            LazySortStreamState::init(ctx, lazy_sort, retry_state, token)
                .map(crate::postgres::customscan::mpp::MainThread::new)
        })?;

        loop {
            // `block_on_next` holds interrupts while this stream runs, so the collector's
            // own check can't fire. Bail out instead and let the caller act on the interrupt
            // once `block_on` has returned.
            check_for_cancel()?;

            let step = crate::postgres::customscan::mpp::try_run_on_main_thread(
                |token| -> Result<LazySortStep> {
                    let state = state.get_mut(token);

                    // 1. Service on-demand Random Access (`RA`) join-key point lookups from a parent
                    //    `RankJoinExec` without advancing the Sorted Access (`SA`) window cursor.
                    if let Some(lookup) = state.take_pending_ra_lookup() {
                        let batch = state.execute_ra_lookup(&lookup)?;
                        check_for_cancel()?;
                        return Ok(LazySortStep::Yield(state.record_output(batch)));
                    }

                    // 2. Pull the next expanding Sorted Access (`SA`) Top-K window `[offset .. offset + limit)`.
                    //    When `SA` is exhausted, either stay alive to service future `RA` probes (signaling
                    //    `lit(false)` to the parent `RankJoinExec`) or terminate the stream.
                    let Some(pull) = state.next_sa_window() else {
                        return Ok(match state.handle_exhausted_sa() {
                            Some(empty_batch) => {
                                LazySortStep::Yield(state.record_output(empty_batch))
                            }
                            None => LazySortStep::Done,
                        });
                    };

                    // 3. Execute the `SA` Top-K search, deduplicate against previously emitted `SA`/`RA`
                    //    documents, and materialize surviving rows.
                    let sa_batch = state.execute_sa_window(pull)?;
                    check_for_cancel()?;
                    if let Some(batch) = sa_batch {
                        Ok(LazySortStep::Yield(state.record_output(batch)))
                    } else if state.should_terminate_after_empty_sa() {
                        Ok(LazySortStep::Done)
                    } else {
                        Ok(LazySortStep::Continue)
                    }
                },
            )?;

            match step {
                LazySortStep::Yield(batch) => yield batch,
                LazySortStep::Continue => continue,
                LazySortStep::Done => break,
            }
        }
        crate::postgres::customscan::mpp::run_on_main_thread(|token| {
            state.get(token).finish();
        });
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::sync::{Arc, Mutex};

    use arrow_array::cast::AsArray;
    use arrow_array::types::Int64Type;
    use datafusion::common::config::ConfigOptions;
    use datafusion::execution::TaskContext;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_expr::expressions::{
        BinaryExpr, Column, DynamicFilterPhysicalExpr, lit,
    };
    use datafusion::physical_plan::ExecutionPlan;
    use datafusion::physical_plan::filter_pushdown::{
        ChildFilterPushdownResult, ChildPushdownResult, FilterPushdownPhase,
    };
    use datafusion::physical_plan::metrics::Count;
    use futures::StreamExt;
    use pgrx::prelude::*;
    use tantivy::index::SegmentId;
    use tantivy::vector::ProbeStats;

    use super::{
        LazyParallelMode, LazySegmentTarget, LazySortConfig, LazySortTelemetryState,
        TopKSelectivity, record_pull_telemetry,
    };
    use crate::api::{FieldName, OrderByFeature, OrderByInfo, SortDirection};
    use crate::index::fast_fields_helper::{FFHelper, WhichFastField, build_arrow_schema};
    use crate::index::mvcc::MvccSatisfies;
    use crate::index::reader::index::{SearchIndexReader, TopKSearch};
    use crate::postgres::customscan::mpp::interrupt::PgTokioRuntime;
    use crate::postgres::customscan::mpp::{MainThread, run_on_main_thread};
    use crate::postgres::heap::VisibilityChecker;
    use crate::postgres::rel::PgSearchRelation;
    use crate::postgres::test_support::parallel_state_for_view;
    use crate::query::SearchQueryInput;
    use crate::scan::execution_plan::{PgSearchScanPlan, ScanState, ScannerConfig};
    use crate::scan::range_partitioning::RangeSplitPoints;
    use crate::schema::SearchFieldType;

    /// Pulls that search a segment before telemetry is drained add their statistics.
    #[pg_test]
    fn pulls_before_a_drain_add_segment_stats() {
        let telemetry = Arc::new(Mutex::new(MainThread::new(
            LazySortTelemetryState::default(),
        )));
        let lazy_sort = LazySortConfig {
            orderby_info: None,
            ordering: None,
            initial_window: 1.0,
            unpushed_join_selectivity: TopKSelectivity::ALL,
            parallel_mode: LazyParallelMode::Unpartitioned,
            telemetry: Some(Arc::clone(&telemetry)),
        };
        let target = LazySegmentTarget::Dynamic {
            parallel_state: None,
            source_idx: None,
            claimed_segments: Default::default(),
            all_segments_claimed: Default::default(),
            segment_pruner: None,
        };
        let segment = SegmentId::from_bytes([1; 16]);
        let queries = Count::new();
        for scored in [10, 7] {
            let mut probe = ProbeStats::default();
            probe.candidates_scored = scored;
            let mut search = TopKSearch::new(Vec::new(), None);
            search.vector_stats.record(segment, probe);
            record_pull_telemetry(&lazy_sort, &target, &mut search, &queries);
        }

        let info = run_on_main_thread(|token| {
            telemetry
                .lock()
                .unwrap()
                .get_mut(token)
                .vector_stats
                .segment_info()
        });
        assert_eq!(info[&segment]["candidates_scored"], 17);
        assert_eq!(queries.value(), 2);
    }

    /// Windows re-run the search with one offset over all segments, so a filter that tightens
    /// between windows must not remove a segment that earlier windows already counted.
    #[pg_test]
    fn filter_tightening_between_windows_keeps_rows() {
        Spi::run(
            "CREATE TABLE tighten (id bigint, grp bigint) WITH (autovacuum_enabled = false);
             CREATE INDEX tighten_idx ON tighten USING paradedb (id, grp)
             WITH (target_segment_count = 8, background_layer_sizes = '0');
             SET LOCAL paradedb.global_mutable_segment_rows = 0;",
        )
        .unwrap();
        // One segment per statement. The first window (ids 1, 2, 3) takes rows from both.
        Spi::run("INSERT INTO tighten VALUES (1, 1), (4, 1), (7, 1)").unwrap();
        Spi::run(
            "INSERT INTO tighten SELECT g, 100 FROM generate_series(1, 20) g
             WHERE g NOT IN (1, 4, 7)",
        )
        .unwrap();
        let second_segment: Vec<i64> = (1..=20).filter(|id| ![1, 4, 7].contains(id)).collect();

        for source in [Source::Serial, Source::WorkerPool, Source::Range] {
            // Tightened after the first window: no row of the second segment is lost.
            let (ids, _) = run_tightening_scan(source, false);
            assert_eq!(ids[..3], [1, 2, 3], "{source:?}");
            let kept: Vec<i64> = ids
                .iter()
                .copied()
                .filter(|id| second_segment.contains(id))
                .collect();
            assert_eq!(kept, second_segment, "{source:?}");

            // Final before the first window, as a hash join's filter is: the first segment is
            // skipped, and counted once across all windows.
            let (ids, pruned) = run_tightening_scan(source, true);
            assert_eq!(ids, second_segment, "{source:?}");
            assert_eq!(pruned, 1, "{source:?}");
        }
    }

    /// How the lazy scan finds its segments.
    #[derive(Clone, Copy, Debug)]
    enum Source {
        Serial,
        WorkerPool,
        Range,
    }

    /// Scans `tighten` by `id` in windows starting at 3 rows, tightening its dynamic filter to
    /// `grp >= 100` before the first window or after it. Returns the ids and the segments pruned.
    fn run_tightening_scan(source: Source, before_first_window: bool) -> (Vec<i64>, usize) {
        let oid = |name: &str| {
            Spi::get_one::<pg_sys::Oid>(&format!("SELECT '{name}'::regclass::oid"))
                .unwrap()
                .unwrap()
        };
        let (heap_oid, index_oid) = (oid("tighten"), oid("tighten_idx"));
        let heap_rel = PgSearchRelation::open(heap_oid);
        let reader = SearchIndexReader::open(
            &PgSearchRelation::open(index_oid),
            Arc::new(SearchQueryInput::All),
            false,
            MvccSatisfies::Snapshot,
        )
        .unwrap();
        assert_eq!(reader.segment_readers().len(), 2);

        let bigint =
            |name: &str| WhichFastField::eager_scalar(name, SearchFieldType::I64(pg_sys::INT8OID));
        let fields = vec![bigint("id"), bigint("grp")];
        let ffhelper: Arc<FFHelper> = FFHelper::with_fields(&reader, &fields).into();
        let snapshot = unsafe {
            pg_sys::CommandCounterIncrement();
            pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot());
            pg_sys::GetActiveSnapshot()
        };
        let visibility = VisibilityChecker::with_rel_and_snap(&heap_rel, snapshot)
            .with_ffhelper(Arc::clone(&ffhelper));
        let parallel_state = matches!(source, Source::WorkerPool)
            .then(|| parallel_state_for_view(reader.segment_view_for_parallel_workers()));
        let state = ScanState {
            source_idx: Some(0),
            planner_estimated_rows: 20,
            scanner_config: ScannerConfig {
                which_fast_fields: fields.clone(),
                heap_relid: heap_oid.into(),
                batch_size_hint: None,
                score_needed: false,
                scan_mode: crate::scan::ScanMode::all(),
            },
            ffhelper,
            visibility: Box::new(visibility),
            reader,
        };
        let plan = PgSearchScanPlan::new(
            Some(state),
            build_arrow_schema(&fields),
            Arc::new(SearchQueryInput::All),
            Vec::new(),
            None,
            index_oid.into(),
            None,
            1,
            parallel_state,
            matches!(source, Source::Range).then(|| RangeSplitPoints {
                partition_by: FieldName::from("id"),
                points: vec![],
            }),
        )
        .with_lazy_sort(LazySortConfig {
            orderby_info: Some(vec![OrderByInfo {
                feature: OrderByFeature::Field {
                    name: FieldName::from("id"),
                    rti: 0,
                },
                direction: SortDirection::AscNullsLast,
            }]),
            ordering: None,
            initial_window: 3.0,
            unpushed_join_selectivity: TopKSelectivity::ALL,
            parallel_mode: LazyParallelMode::WorkerPool,
            telemetry: None,
        });

        let grp: Arc<dyn PhysicalExpr> = Arc::new(Column::new("grp", 1));
        let filter = Arc::new(DynamicFilterPhysicalExpr::new(
            vec![Arc::clone(&grp)],
            lit(true),
        ));
        let plan = plan
            .handle_child_pushdown_result(
                FilterPushdownPhase::Post,
                ChildPushdownResult {
                    parent_filters: vec![ChildFilterPushdownResult {
                        filter: Arc::clone(&filter) as _,
                        child_results: vec![],
                    }],
                    self_filters: vec![],
                },
                &ConfigOptions::default(),
            )
            .unwrap()
            .updated_node
            .expect("the scan accepts the dynamic filter");
        let tighten = || {
            filter
                .update(Arc::new(BinaryExpr::new(
                    Arc::clone(&grp),
                    Operator::GtEq,
                    lit(100i64),
                )))
                .unwrap()
        };

        if before_first_window {
            tighten();
        }
        let mut stream = plan.execute(0, Arc::new(TaskContext::default())).unwrap();
        let mut ids = Vec::new();
        PgTokioRuntime::new().unwrap().block_on(async {
            while let Some(batch) = stream.next().await {
                let first_batch = ids.is_empty();
                let batch = batch.unwrap();
                ids.extend_from_slice(batch.column(0).as_primitive::<Int64Type>().values());
                if first_batch && !before_first_window {
                    tighten();
                }
            }
        });
        let pruned = plan
            .metrics()
            .and_then(|metrics| metrics.sum_by_name("segments_pruned_dynamic"))
            .map_or(0, |value| value.as_usize());
        unsafe { pg_sys::PopActiveSnapshot() };
        (ids, pruned)
    }
}
