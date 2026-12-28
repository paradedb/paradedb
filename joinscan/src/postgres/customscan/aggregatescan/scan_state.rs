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
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::api::{OrderByFeature, QueryVector};
use crate::customscan::aggregatescan::AggregateCSClause;
use crate::customscan::aggregatescan::exec::AggregationResultsRow;
use crate::index::reader::index::{SearchIndexManifest, SegmentPruningEstimate};
use crate::postgres::PgSearchRelation;
use crate::postgres::customscan::CustomScanState;
use crate::postgres::customscan::aggregatescan::explain::AggregateParallelism;
use crate::postgres::customscan::aggregatescan::join_targetlist::JoinAggregateTargetList;
use crate::postgres::customscan::aggregatescan::pdb_agg::PdbAggPlan;
use crate::postgres::customscan::aggregatescan::privdat::{DataFusionTopK, FilterExpr};
use crate::postgres::customscan::bitmap_intersection::BitmapExec;
use crate::postgres::customscan::joinscan::build::RelNode;
use crate::postgres::customscan::mpp::glue::{MppBudget, MppLaunchTiming, MppLifecycle};
use crate::postgres::customscan::mpp::interrupt::PgTokioRuntime;
use crate::postgres::customscan::solve_expr::SolvePostgresExpressions;
use crate::postgres::heap::VisibilityStats;
use crate::query::SearchQueryInput;
use crate::query::tid_bitmap_stream::BitmapCell;
use std::ptr::NonNull;
use std::sync::Arc;

use arrow_array::RecordBatch;
use datafusion::physical_plan::SendableRecordBatchStream;
use pgrx::pg_sys;
use planner::postgres::customscan::vector_cost::{VectorParallelInputs, vector_parallel_wins};

use super::AggIndexInfo;

#[derive(Default)]
pub enum ExecutionState {
    #[default]
    NotStarted,
    Emitting(std::vec::IntoIter<AggregationResultsRow>),
    Completed,
}

/// Pristine pre-solve copy of the DataFusion aggregate's query-bearing fields, kept only when
/// runtime expressions or parameters are present so rescans re-solve from the original trees
/// (mirrors `base_aggregate_clause` and `JoinScanState::base_join_clause`).
pub struct DataFusionAggBase {
    pub plan: RelNode,
    pub targetlist: JoinAggregateTargetList,
    pub having_filter: Option<FilterExpr>,
}

/// State for the DataFusion aggregate execution backend.
pub struct DataFusionAggState {
    /// DataFusion result stream (dropped first, before `physical_plan`, `mpp`, and `runtime`).
    pub stream: Option<SendableRecordBatchStream>,
    /// Current batch being consumed row-by-row.
    pub current_batch: Option<RecordBatch>,
    /// Row index within current_batch.
    pub batch_row_idx: usize,
    /// The executed physical plan, kept so EXPLAIN ANALYZE can merge the worker metrics that
    /// arrive over `coordinator_channel` into its display.
    pub physical_plan: Option<std::sync::Arc<dyn datafusion::physical_plan::ExecutionPlan>>,
    /// The `TaskContext` `physical_plan` executed with. Under MPP, EXPLAIN ANALYZE needs it to
    /// rewrite the plan with the dynamic filters its workers reported. Its session holds DSM
    /// stream references, so it is dropped together with `physical_plan`.
    pub physical_task_ctx: Option<std::sync::Arc<datafusion::execution::TaskContext>>,
    /// Runtime MPP lifecycle for this scan (#5667: the plan comes first; workers spawn only after
    /// it exists). Initialized from `PrivateData.parallel_mode_ok` and transitions to `Disabled`
    /// on budget rejection, launch fallback, or `EndCustomScan`.
    pub mpp: MppLifecycle,
    pub vector_parallel_inputs: Option<Box<VectorParallelInputs>>,
    /// Tokio runtime for async DataFusion execution (dropped after `stream`, `physical_plan`,
    /// and `mpp` so background tasks are quiesced and deferred drops are drained first).
    pub runtime: Option<PgTokioRuntime>,
    /// The join tree.
    pub plan: RelNode,
    /// GROUP BY columns and aggregate functions.
    pub targetlist: JoinAggregateTargetList,
    /// Optional TopK sort+limit pushed down from Postgres.
    pub topk: Option<DataFusionTopK>,
    /// Leading multi-table predicate Expr pointers sliced from `CustomScan.custom_exprs`
    /// (after setrefs transforms Var nodes to INDEX_VAR references). Trailing entries
    /// appended for PostgreSQL `finalize_plan` InitPlan tracking are excluded here.
    /// Used to translate non-@@@ cross-table predicates at execution time.
    pub custom_exprs: Vec<*mut pg_sys::Node>,
    /// Pre-setrefs `(rti, attno)` for each `custom_scan_tlist` entry, captured in
    /// `plan_custom_path` before `set_customscan_references` applies `rtoffset`.
    /// Used to resolve `INDEX_VAR` references in `custom_exprs` back to the
    /// source's pre-offset `(rti, attno)` during DataFusion expression translation.
    pub custom_scan_tlist_vars: Vec<Option<(pg_sys::Index, pg_sys::AttrNumber)>>,
    /// HAVING clause filter applied after aggregation.
    pub having_filter: Option<FilterExpr>,
    /// Pre-elision scan query for an InitPlan vector distinct source, restored if NULL.
    pub vector_pre_elision_query: Option<Arc<SearchQueryInput>>,
    /// Pristine pre-solve snapshot for rescans when runtime expressions or parameters exist.
    pub base: Option<DataFusionAggBase>,
    /// Dedicated context where this DataFusion aggregate solves runtime expressions and
    /// parameters; `None` when there is nothing to solve. Separate from `ps_ExprContext`, which
    /// is reset per emitted row: see the rules in `solve_expr.rs`.
    pub runtime_context: Option<NonNull<pg_sys::ExprContext>>,
    /// Mapping from `group_columns[i]` to its 0-based column index in DataFusion's
    /// output RecordBatch. Needed because DataFusion deduplicates grouping
    /// expressions (e.g. metadata.brand).
    pub group_df_indices: Vec<usize>,
    /// The number of grouping columns in DataFusion's output RecordBatch.
    pub num_group_exprs: usize,
    /// The `pdb.agg()` grouping-set layout, set when the query has any such call.
    pub pdb_plan: Option<PdbAggPlan>,
    /// `HAVING` of a scalar `pdb.agg()` query, judged on the assembled root row.
    pub pdb_root_having: Option<datafusion::logical_expr::Expr>,
    /// Assembled `pdb.agg()` documents for each row of `current_batch`, which then
    /// holds the SQL-level rows only.
    pub pdb_agg_json: Option<Vec<Vec<serde_json::Value>>>,
    /// Per-phase launch timing for `EXPLAIN ANALYZE`'s `MPP Launch` line. Set only when the
    /// query launched distributed.
    pub launch_timing: Option<MppLaunchTiming>,
    /// Set (at most once) by `build_task_context`'s `on_spill` callback the first time the
    /// leader's own local execution spills an operator to disk. Serial queries have no
    /// `ParallelScanState` to record this in, so it's tracked here instead; `shutdown_custom_scan`
    /// reads it directly for the serial case, and ORs it with `ParallelScanState::did_spill()`
    /// for the MPP case, since the leader can spill locally in addition to (or instead of) any
    /// worker.
    pub spilled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DataFusionAggState {
    pub(super) fn vector_allows_mpp(&self, budget: &MppBudget) -> bool {
        if self.plan.is_standalone_vector_distinct()
            && let RelNode::Scan(source) = &self.plan
        {
            return vector_parallel_wins(
                source.scan_info.mode.query().is_match_all(),
                self.vector_parallel_inputs.as_deref(),
                f64::from(budget.participants().get()),
            );
        }
        true
    }

    /// Visit every `SearchQueryInput` reachable from this aggregate: scan queries in `plan`,
    /// per-aggregate `FILTER` predicates in `targetlist`, and `having_filter`.
    /// `FilterExpr::SearchTag` locates its tag column by comparing its query against the scan's
    /// tagged copy, so both copies must be visited and solved together.
    pub fn visit_queries(&self, f: &mut impl FnMut(&SearchQueryInput)) {
        self.plan.visit_queries(f);
        for agg in &self.targetlist.aggregates {
            if let Some(filter) = agg.filter.as_ref() {
                filter.visit_queries(f);
            }
        }
        if let Some(having) = self.having_filter.as_ref() {
            having.visit_queries(f);
        }
    }

    /// Mutable counterpart of [`Self::visit_queries`].
    pub fn visit_queries_mut(&mut self, f: &mut impl FnMut(&mut SearchQueryInput)) {
        self.plan.visit_queries_mut(f);
        for agg in &mut self.targetlist.aggregates {
            if let Some(filter) = agg.filter.as_mut() {
                filter.visit_queries_mut(f);
            }
        }
        if let Some(having) = self.having_filter.as_mut() {
            having.visit_queries_mut(f);
        }
    }

    pub fn has_postgres_expressions(&self) -> bool {
        let mut found = self.plan.sources().into_iter().any(|s| {
            s.scan_info.vector_order_by.as_ref().is_some_and(|ob| {
                matches!(
                    ob.feature,
                    OrderByFeature::VectorDistance {
                        query_vector: QueryVector::Expr(_) | QueryVector::InitPlan(_),
                        ..
                    }
                )
            })
        });
        if !found {
            self.visit_queries(&mut |q| {
                if q.has_postgres_expressions() {
                    found = true;
                }
            });
        }
        found
    }

    pub fn has_parameters(&self) -> bool {
        let mut found = self.plan.sources().into_iter().any(|s| {
            s.scan_info.vector_order_by.as_ref().is_some_and(|ob| {
                matches!(
                    ob.feature,
                    OrderByFeature::VectorDistance {
                        query_vector: QueryVector::Param(_),
                        ..
                    }
                )
            })
        });
        if !found {
            self.visit_queries(&mut |q| {
                if q.has_parameters() {
                    found = true;
                }
            });
        }
        found
    }
}

/// Solves runtime Postgres expressions and parameters for the DataFusion aggregate path before
/// any execution or `PgTokioRuntime::block_on` entry (see `solve_expr.rs`).
impl SolvePostgresExpressions for DataFusionAggState {
    fn has_postgres_expressions(&mut self) -> bool {
        DataFusionAggState::has_postgres_expressions(self)
    }

    fn has_parameters(&mut self) -> bool {
        DataFusionAggState::has_parameters(self)
    }

    fn init_search_query_input(&mut self) {
        if let Some(base) = &self.base {
            self.plan = base.plan.clone();
            self.targetlist = base.targetlist.clone();
            self.having_filter = base.having_filter.clone();
        }
    }

    fn init_postgres_expressions(&mut self, planstate: *mut pg_sys::PlanState) {
        self.visit_queries_mut(&mut |q| {
            q.init_postgres_expressions(planstate);
        });
    }

    /// Resets `expr_context` once, then solves every query and `FILTER` without resetting
    /// (rule 2 in `solve_expr.rs`): a reset per query would free the trees solved before it.
    fn solve_postgres_expressions(&mut self, expr_context: *mut pg_sys::ExprContext) {
        assert!(
            !expr_context.is_null(),
            "expr_context was never initialized"
        );
        unsafe { pg_sys::MemoryContextReset((*expr_context).ecxt_per_tuple_memory) };
        self.visit_queries_mut(&mut |q| {
            q.solve_postgres_expressions_no_reset(expr_context);
        });
    }
}

#[derive(Default)]
pub struct AggregateScanState {
    pub state: ExecutionState,
    /// DataFusion backend state. When `Some`, the DataFusion path is active
    /// and the Tantivy-specific fields are unused. Declared before `source_manifests`,
    /// `bitmap_cell`, `bitmap_exec`, and `indexrel` so streams/runtime drop first.
    pub datafusion_state: Option<DataFusionAggState>,

    pub segment_pruning: SegmentPruningEstimate,
    pub visibility_stats: VisibilityStats,
    pub parallelism: Option<AggregateParallelism>,
    pub execution_rti: pg_sys::Index,
    pub aggregate_clause: AggregateCSClause,
    pub base_aggregate_clause: Option<AggregateCSClause>,
    /// Where the Tantivy path solves `aggregate_clause`; `None` when it has nothing to solve.
    /// Separate from `ps_ExprContext`, which per-row projection resets on each emitted row:
    /// see the rules in `solve_expr.rs`. Unused on the DataFusion path (which uses
    /// `DataFusionAggState::runtime_context`).
    pub runtime_context: Option<NonNull<pg_sys::ExprContext>>,

    /// Execution state for the child bitmap scan, if a bitmap intersection source was
    /// harvested at plan time.
    pub bitmap_cell: Option<BitmapCell>,
    pub bitmap_exec: Option<BitmapExec>,

    /// MPP-only: captured source manifests held by the leader. Serves two
    /// purposes (mirrors JoinScan):
    /// 1. Provides segment counts for DSM sizing in `estimate_dsm_custom_scan`
    ///    and segment readers for DSM population in `initialize_dsm_custom_scan`.
    /// 2. Keeps Tantivy buffer pins alive through `exec_custom_scan` so
    ///    background merges don't recycle the canonical segments before
    ///    workers can open them via `MvccSatisfies::ParallelWorker(ids)`.
    pub source_manifests: Vec<SearchIndexManifest>,

    pub indexrelid: pg_sys::Oid,
    pub indexrel: Option<(pg_sys::LOCKMODE, PgSearchRelation)>,

    /// A collection of things needed for result-rewriting decisions that
    /// are expensive to look up.
    precomputed_index_info: Option<AggIndexInfo>,
}

impl AggregateScanState {
    pub fn open_relations(&mut self, lockmode: pg_sys::LOCKMODE) {
        self.indexrel = Some((
            lockmode,
            PgSearchRelation::with_lock(self.indexrelid, lockmode),
        ));
        self.precomputed_index_info = Some(AggIndexInfo::from(self.indexrel()))
    }

    #[inline(always)]
    pub fn indexrel(&self) -> &PgSearchRelation {
        self.indexrel
            .as_ref()
            .map(|(_, rel)| rel)
            .expect("BaseScanState: indexrel should be initialized")
    }

    /// Returns true if the DataFusion backend is active.
    pub fn is_datafusion_backend(&self) -> bool {
        self.datafusion_state.is_some()
    }

    pub fn precomputed_index_info(&self) -> Option<&AggIndexInfo> {
        self.precomputed_index_info.as_ref()
    }
}

impl CustomScanState for AggregateScanState {
    fn init_exec_method(&mut self, _cstate: *mut pg_sys::CustomScanState) {
        // TODO: Unused currently. See the comment on `trait CustomScanState` regarding making this
        // more useful.
    }
}

/// Tantivy aggregate path only: `begin_custom_scan` and `exec_datafusion_aggregate` solve the
/// DataFusion path through [`DataFusionAggState`]'s own `SolvePostgresExpressions` impl instead
/// (see `solve_expr.rs`).
impl SolvePostgresExpressions for AggregateScanState {
    fn has_postgres_expressions(&mut self) -> bool {
        self.aggregate_clause.query_mut().has_postgres_expressions()
            || self
                .aggregate_clause
                .aggregates_mut()
                .any(|agg| agg.has_postgres_expressions())
    }

    fn has_parameters(&mut self) -> bool {
        self.aggregate_clause.query_mut().has_parameters()
            || self
                .aggregate_clause
                .aggregates_mut()
                .any(|agg| agg.has_parameters())
    }

    fn init_search_query_input(&mut self) {
        if let Some(base) = &self.base_aggregate_clause {
            self.aggregate_clause = base.clone();
        }
    }

    /// The aggregate's leader builds and streams privately; its MPP workers do
    /// not receive a cell yet and evaluate filters directly (correct, unpruned).
    fn bitmap_source_cell(&mut self, _planstate: *mut pg_sys::PlanState) -> Option<BitmapCell> {
        self.bitmap_exec.as_ref()?;
        // The cell is filled in `execute_aggregate`, which knows whether the
        // build must be private (count fast path) or shared (worker pool) —
        // building privately here would be thrown away by the shared rebuild.
        Some(
            self.bitmap_cell
                .get_or_insert_with(BitmapCell::default)
                .clone(),
        )
    }

    fn attach_bitmap_cell(&mut self, cell: &BitmapCell) {
        self.aggregate_clause.query_mut().attach_bitmap_cell(cell);
    }

    fn init_postgres_expressions(&mut self, planstate: *mut pg_sys::PlanState) {
        self.aggregate_clause
            .query_mut()
            .init_postgres_expressions(planstate);
        self.aggregate_clause
            .aggregates_mut()
            .for_each(|agg| agg.init_postgres_expressions(planstate));
    }

    /// Resets `expr_context` once, then solves the query and every `FILTER` without resetting
    /// (rule 2 in `solve_expr.rs`): a reset per query would free the trees solved before it.
    fn solve_postgres_expressions(&mut self, expr_context: *mut pg_sys::ExprContext) {
        assert!(
            !expr_context.is_null(),
            "expr_context was never initialized"
        );
        unsafe { pg_sys::MemoryContextReset((*expr_context).ecxt_per_tuple_memory) };
        self.aggregate_clause
            .query_mut()
            .solve_postgres_expressions_no_reset(expr_context);
        self.aggregate_clause
            .aggregates_mut()
            .for_each(|agg| agg.solve_postgres_expressions(expr_context));
    }
}
