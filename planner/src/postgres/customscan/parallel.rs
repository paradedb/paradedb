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

use crate::aggregate::AggregateRequest;
use crate::api::Cardinality;
use crate::api::operator::{SelectivityAndCost, estimate_selectivity_and_cost};
use crate::index::mvcc::SegmentViewDocs;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::customscan::qual_inspect::Qual;
use crate::postgres::heap::BLOCKS_PER_DOC_FOR_LAZY_VISIBILITY;
use crate::postgres::rel::PgSearchRelation;
use crate::query::SearchQueryInput;
use crate::query::estimate::QueryEstimate;
pub use index_read::scan::info::RowEstimate;
use pgrx::pg_sys;
use serde::{Deserialize, Serialize};
use std::num::NonZeroUsize;
use std::sync::Arc;

/// Why a scan selected its worker budget.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum WorkerDecisionReason {
    /// Prunable primarily score-DESC ordering: Block-WAND keeps serial scoring sublinear (#4664), so
    /// workers would only add overhead.
    BlockWandPrunable,
    /// Vector TopK work policy, including its conservative fallback.
    VectorWork,
    /// Costable scan, no effective LIMIT: pg_search offered both paths and let PostgreSQL choose. (A
    /// costable scan with no workers to split across also lands here -- it just emits serial.)
    CostModel,
    /// Costable scan with an effective LIMIT (top-K / unsorted LIMIT): pg_search costed the Gather on
    /// `k` and forced the winner, because PostgreSQL over-costs a bounded Gather (see module docs).
    CostModelLimited,
    /// Use the segment-based worker budget when cost estimates are unavailable.
    PerSegment,
    /// A bare document count without MVCC filtering uses the serial count fast path.
    DocumentCount,
    /// The row-count heuristic (`compute_nworkers`): no ANALYZE stats, or an unsorted scan with no
    /// usable cost estimate. Caps workers so each gets at least `min_rows_per_worker` rows.
    RowHeuristic,
}

impl std::fmt::Display for WorkerDecisionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BlockWandPrunable => "Prunable top-K",
            Self::VectorWork => "Vector work",
            Self::CostModel => "Cost model",
            Self::CostModelLimited => "Cost model (LIMIT)",
            Self::PerSegment => "Per-segment",
            Self::DocumentCount => "Document count",
            Self::RowHeuristic => "Row-capped",
        })
    }
}

/// Per-table `parallel_workers` reloption (`ALTER TABLE ... SET (parallel_workers = N)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RelParallelWorkers {
    /// Reloption not set (`-1` in PostgreSQL).
    #[default]
    Unset,
    /// Explicitly set to `0`, disabling parallel workers on this relation.
    Disabled,
    /// Explicitly set to `N > 0`, capping workers to `N` and bypassing row/size heuristics.
    Fixed(NonZeroUsize),
}

impl RelParallelWorkers {
    pub fn from_pg(raw: i32) -> Self {
        if raw < 0 {
            Self::Unset
        } else {
            match NonZeroUsize::new(raw as usize) {
                Some(n) => Self::Fixed(n),
                None => Self::Disabled,
            }
        }
    }

    pub fn from_opt(opt: Option<u32>) -> Self {
        match opt {
            None => Self::Unset,
            Some(0) => Self::Disabled,
            Some(n) => Self::Fixed(NonZeroUsize::new(n as usize).expect("checked > 0")),
        }
    }
}

pub struct ParallelCost {
    pub estimated_work: f64,
    pub parallel_threshold: f64,
}

/// Workers plus a full share for the leader when it participates.
pub fn parallel_divisor(nworkers: NonZeroUsize, leader_participates: bool) -> f64 {
    if leader_participates {
        (nworkers.get() + 1) as f64
    } else {
        nworkers.get() as f64
    }
}

pub fn parallel_threshold(
    nworkers: NonZeroUsize,
    leader_participates: bool,
    transfer_cost: f64,
) -> f64 {
    let divisor = parallel_divisor(nworkers, leader_participates);
    if divisor > 1.0 {
        (unsafe { pg_sys::parallel_setup_cost } + transfer_cost) / (1.0 - 1.0 / divisor)
    } else {
        f64::INFINITY
    }
}

/// Compare divided work plus startup and transfer costs with serial work.
/// Transfer covers result rows for Top K, or one partial aggregate per worker.
pub fn parallel_scan_is_cheaper(
    work: f64,
    nworkers: NonZeroUsize,
    leader_participates: bool,
    transfer_cost: f64,
) -> bool {
    work > parallel_threshold(nworkers, leader_participates, transfer_cost)
}

/// Use workers when traversal, collector updates, and heap visibility checks cost
/// more than parallel startup and transferring one partial result per worker.
/// Unknown estimates keep the existing worker budget.
pub fn aggregate_nworkers(
    index: &PgSearchRelation,
    reader: &SearchIndexReader,
    query: Arc<SearchQueryInput>,
    aggregation: &AggregateRequest,
    solve_mvcc: bool,
) -> (usize, Option<ParallelCost>) {
    unsafe {
        let Some(heap) = index.heap_relation() else {
            return (0, None);
        };
        let rel_pw = RelParallelWorkers::from_opt(heap.parallel_workers());
        let mut nworkers = aggregate_segment_worker_budget(
            reader.segment_pruning_estimate().candidate_segments,
            pg_sys::max_parallel_workers_per_gather as usize,
            pg_sys::parallel_leader_participation,
        );
        match rel_pw {
            RelParallelWorkers::Disabled => return (0, None),
            RelParallelWorkers::Fixed(cap) => nworkers = nworkers.min(cap.get()),
            RelParallelWorkers::Unset => {}
        }
        let Some(workers) = NonZeroUsize::new(
            clamp_to_gather_limits(nworkers).min(pg_sys::max_worker_processes as usize),
        ) else {
            return (0, None);
        };
        let nworkers = workers.get();
        if query.has_heap_filters() || query.has_postgres_expressions() {
            return (nworkers, None);
        }
        let Some(updates_per_doc) = aggregation.updates_per_doc(reader) else {
            return (nworkers, None);
        };
        let total_rows = RowEstimate::from_reltuples(heap.reltuples().map(f64::from));
        let SelectivityAndCost {
            selectivity,
            query_cost: Some(cost),
            ..
        } = estimate_selectivity_and_cost(index, query.clone(), Some(reader), None)
        else {
            return (nworkers, None);
        };
        let rows = selectivity
            .zip(total_rows.known_rows())
            .map(|(selectivity, rows)| (selectivity * rows).ceil());
        if rows.is_none() && (updates_per_doc > 0 || solve_mvcc) {
            return (nworkers, None);
        }
        let rows = rows.unwrap_or(0.0);
        // The catalog visibility fraction can lag recent writes, as in PostgreSQL costing.
        let stats = &*heap.rd_rel;
        let all_visible = if crate::gucs::enable_visibility_map_shortcuts() && stats.relpages > 0 {
            (stats.relallvisible as f64 / stats.relpages as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let heap_checks = if solve_mvcc {
            rows * (1.0 - all_visible)
        } else {
            0.0
        };
        let fast_count = matches!(aggregation, AggregateRequest::Sql(clause)
            if clause.is_bare_doc_count() && clause.aggregates().all(|agg| agg.can_use_doc_count()))
            && reader.query().is_fast_count();
        let mut visibility_map_words = 0u64;
        if fast_count && solve_mvcc && crate::gucs::enable_visibility_map_shortcuts() {
            let view = reader.segment_view();
            let entries = view.entries();
            for (ord, segment) in reader.candidate_segment_readers() {
                let entry = &entries[ord as usize];
                let num_docs = entry.max_doc().saturating_sub(entry.num_deleted_docs());
                if !matches!(entry.docs, SegmentViewDocs::Immutable { .. }) || num_docs == 0 {
                    continue;
                }
                let Ok(Some(blocks)) = SearchIndexReader::block_bounds(segment) else {
                    return (nworkers, None);
                };
                if blocks.is_empty() || *blocks.end() == pg_sys::InvalidBlockNumber {
                    continue;
                }
                let (first, last) = (u64::from(*blocks.start()), u64::from(*blocks.end()));
                if last - first + 1 < BLOCKS_PER_DOC_FOR_LAZY_VISIBILITY * u64::from(num_docs) {
                    visibility_map_words += last / 32 - first / 32 + 1;
                }
            }
        }
        let mut traversal_work = cost as f64 * pg_sys::cpu_index_tuple_cost;
        if fast_count {
            traversal_work /= crate::gucs::count_parallel_threshold_multiplier();
        }
        let work = traversal_work
            + rows * updates_per_doc as f64 * pg_sys::cpu_operator_cost
            + visibility_map_words as f64 * pg_sys::cpu_operator_cost
            + heap_checks * pg_sys::cpu_tuple_cost;
        let transfer_cost = workers.get() as f64 * pg_sys::parallel_tuple_cost;
        let parallel_cost = ParallelCost {
            estimated_work: work,
            parallel_threshold: pg_sys::parallel_setup_cost + transfer_cost,
        };
        let use_parallel = work > parallel_cost.parallel_threshold;
        let nworkers = if use_parallel { nworkers } else { 0 };
        pgrx::debug1!(
            "aggregate traversal cost={cost}, matching rows={rows}, heap checks={heap_checks}, requested parallel workers={nworkers}"
        );
        (nworkers, Some(parallel_cost))
    }
}

fn aggregate_segment_worker_budget(
    candidate_segments: usize,
    max_parallel_workers_per_gather: usize,
    leader_participates: bool,
) -> usize {
    candidate_segments
        .saturating_sub(usize::from(leader_participates))
        .min(max_parallel_workers_per_gather)
}

fn clamp_to_gather_limits(nworkers: usize) -> usize {
    unsafe {
        nworkers
            .min(pg_sys::max_parallel_workers_per_gather as usize)
            .min(pg_sys::max_parallel_workers as usize)
    }
}

/// Whether a scan's quals depend on outer-relation values or correlated `PARAM_EXEC` nodes
/// that prevent normal parallel segment partitioning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualParallelDependency {
    Independent,
    ExternalVar,
    CorrelatedParam,
}

impl QualParallelDependency {
    /// Classify `quals` against `root` for parallel worker selection.
    ///
    /// # Safety
    /// `root` must point to a valid `PlannerInfo` for the duration of this call.
    pub unsafe fn from_quals(quals: &Qual, root: *mut pg_sys::PlannerInfo) -> Self {
        if quals.contains_external_var() {
            Self::ExternalVar
        } else if unsafe { quals.contains_correlated_param(root) } {
            Self::CorrelatedParam
        } else {
            Self::Independent
        }
    }
}

/// Structural parallelism inputs shared by [`compute_nworkers`] and [`max_useful_workers`].
#[derive(Clone, Copy, Debug)]
pub struct ScanParallelStructure {
    pub segment_count: usize,
    pub rel_parallel_workers: RelParallelWorkers,
    pub qual_dependency: QualParallelDependency,
}

/// Compute the number of workers that should be used for the given ExecMethod.
///
/// This calculation determines the "Parallel Awareness" of the path:
/// - If it returns `0`, the path is marked as `parallel_safe` but NOT `parallel_aware`.
///   PostgreSQL may run this scan in a worker (e.g. inner side of a join), but it will
///   be a "replicated" scan where every worker processes the full data set.
/// - If it returns `> 0`, the path is marked as BOTH `parallel_safe` and `parallel_aware`.
///   It becomes a "partial" path that coordinates with other workers via DSM to
///   partition segments and avoid duplicate work.
///
/// Note: PostgreSQL asserts that `parallel_aware` paths must have `parallel_workers > 0`.
pub fn compute_nworkers(
    declares_sorted_output: bool,
    limit: Option<Cardinality>,
    estimated_total_rows: RowEstimate,
    structure: ScanParallelStructure,
    is_join_context: bool,
) -> usize {
    let ScanParallelStructure {
        segment_count,
        rel_parallel_workers,
        qual_dependency,
    } = structure;
    let rel_worker_cap = match rel_parallel_workers {
        RelParallelWorkers::Disabled => return 0,
        RelParallelWorkers::Fixed(cap) => Some(cap.get()),
        RelParallelWorkers::Unset => None,
    };

    // Start with segment-based parallelism. The leader is not included in `nworkers`,
    // so exclude it here. For example: if we expect to need to query 1 segment, then
    // we don't need any workers.
    let mut nworkers = segment_count.saturating_sub(1);
    if let Some(cap) = rel_worker_cap {
        nworkers = nworkers.min(cap);
    }

    // For scans with reliable row estimates (RowEstimate::Known) we cap workers two
    // ways; an Unknown estimate (table not ANALYZEd) caps nothing, since we can't
    // trust it:
    //
    // 1. Limit-based (UNSORTED only): cap to the segments needed to reach LIMIT.
    //    Sorted output must scan every segment to produce a correct global order, so
    //    it is exempt (#4457).
    // 2. Row-based: cap so each worker processes at least `min_rows_per_worker` rows
    //    (~300K default), for both sorted and unsorted output. Skipped in join
    //    contexts to avoid preventing Parallel Hash Join, and bypassed when the user
    //    explicitly set the `parallel_workers` reloption on the table (matching
    //    PostgreSQL's `compute_parallel_worker`).
    //
    // See: https://github.com/paradedb/paradedb/issues/3055
    if let RowEstimate::Known(total_rows) = estimated_total_rows {
        // Cap to the number of segments needed to reach the LIMIT. Unsorted only:
        // sorted output needs every segment, so it is exempt (#4457).
        if let (false, Some(limit)) = (declares_sorted_output, limit) {
            let rows_per_segment = total_rows as f64 / segment_count.max(1) as f64;
            let segments_to_reach_limit = (limit / rows_per_segment).ceil() as usize;
            // The leader is not included in `nworkers`, so subtract 1.
            let nworkers_for_limited_segments = segments_to_reach_limit.saturating_sub(1);
            nworkers = nworkers.min(nworkers_for_limited_segments);
        }

        // Cap so each worker processes at least min_rows_per_worker rows.
        // Skipped for joins: failing to claim workers can prevent the planner from
        // choosing Parallel Hash Join, leading to inefficient serial plans.
        if !is_join_context && rel_worker_cap.is_none() {
            let min_rows_per_worker = crate::gucs::min_rows_per_worker() as u64;
            #[allow(clippy::manual_checked_ops)]
            if min_rows_per_worker > 0 {
                let max_workers_for_rows = (total_rows / min_rows_per_worker) as usize;
                nworkers = nworkers.min(max_workers_for_rows);
            }
        }
    }

    nworkers = clamp_to_gather_limits(nworkers);

    match qual_dependency {
        QualParallelDependency::Independent => {}
        QualParallelDependency::ExternalVar => {
            // Don't attempt to parallelize if we depend on external variables (e.g. inner side of a nested loop join).
            // This occurs when a qual contains a Param that references a value from another relation
            // (e.g. t1.val @@@ t2.val). In this case, we are likely executing a parameterized scan
            // where we are re-executed for every row of the outer relation. Parallelism here is
            // complex and often not desired.
            //
            // This is distinct from `is_join_context`, which indicates we are part of a join query
            // (e.g. Hash Join) but our scan keys are independent.
            //
            // TODO: Re-evaluate.
            nworkers = 0;
        }
        QualParallelDependency::CorrelatedParam => {
            // Don't attempt to parallelize when we have correlated PARAM_EXEC nodes. Uncorrelated
            // params are solved during BeginCustomScan and pushed down to parallel workers, but
            // correlated params need to be evaluated during the scan itself.
            // TODO: Implement proper correlated PARAM_EXEC param sharing with parallel workers.
            nworkers = 0;
        }
    }

    #[cfg(not(feature = "pg15"))]
    unsafe {
        if nworkers == 0 && pg_sys::debug_parallel_query != 0 {
            // force a parallel worker if the `debug_parallel_query` GUC is on
            nworkers = clamp_to_gather_limits(1);
        }
    }

    nworkers
}

/// Maximum number of useful parallel workers given structural constraints only.
///
/// Unlike `compute_nworkers`, this does NOT gate on row count or the
/// `min_rows_per_worker` GUC. The caller uses the returned upper bound in its
/// serial-vs-parallel cost comparison before emitting one chosen path (see
/// #4664).
///
/// Returns 0 if parallelism is structurally impossible:
/// - External quals (parameterized scan in a nested loop).
/// - Correlated PARAM_EXEC nodes.
/// - Per-table `parallel_workers = 0`.
///
/// Otherwise returns `min(segment_count - 1, rel_parallel_workers,
/// max_parallel_workers_per_gather, max_parallel_workers)` (with the leader
/// excluded from `segment_count - 1`), bumped to `clamp_to_gather_limits(1)`
/// on PG16+ when `debug_parallel_query != off` so single-segment tables still
/// exercise the parallel Gather path.
pub fn max_useful_workers(structure: ScanParallelStructure) -> usize {
    let ScanParallelStructure {
        segment_count,
        rel_parallel_workers,
        qual_dependency,
    } = structure;
    if !matches!(qual_dependency, QualParallelDependency::Independent) {
        return 0;
    }

    let mut structural = segment_count.saturating_sub(1);
    match rel_parallel_workers {
        RelParallelWorkers::Disabled => return 0,
        RelParallelWorkers::Fixed(cap) => structural = structural.min(cap.get()),
        RelParallelWorkers::Unset => {}
    }

    // Only the pg15+ `debug_parallel_query` block below mutates this; on pg15
    // that block is compiled out, leaving the binding immutable.
    #[cfg_attr(feature = "pg15", allow(unused_mut))]
    let mut nworkers = clamp_to_gather_limits(structural);

    #[cfg(not(feature = "pg15"))]
    unsafe {
        if nworkers == 0 && pg_sys::debug_parallel_query != 0 {
            nworkers = clamp_to_gather_limits(1);
        }
    }

    nworkers
}

pub use index_read::postgres::customscan::parallel::{checkout_segment_for_source, segment_view};

#[cfg(test)]
mod tests {
    use super::aggregate_segment_worker_budget;

    #[test]
    fn aggregate_budget_subtracts_leader_from_segments_before_gather_cap() {
        assert_eq!(aggregate_segment_worker_budget(8, 0, true), 0);
        assert_eq!(aggregate_segment_worker_budget(8, 1, true), 1);
        assert_eq!(aggregate_segment_worker_budget(8, 2, true), 2);
        assert_eq!(aggregate_segment_worker_budget(8, 4, true), 4);
        assert_eq!(aggregate_segment_worker_budget(8, 8, true), 7);
        assert_eq!(aggregate_segment_worker_budget(1, 2, true), 0);
        assert_eq!(aggregate_segment_worker_budget(1, 2, false), 1);
        assert_eq!(aggregate_segment_worker_budget(8, 8, false), 8);
    }
}
