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

//! JoinScan execution state: DataFusion plan construction, optimizer pipeline,
//! and result streaming.
//!
//! See the [JoinScan README](README.md) for the full architecture overview.
//!
//! # Parallel Partitioning Strategy & Correctness
//!
//! `JoinScan` implements parallel execution using a **Massively Parallel Processing (MPP)**
//! architecture. Instead of hardcoding which table is partitioned and which is replicated,
//! the physical plan is evaluated by DataFusion, which dynamically hash-partitions tables by
//! join key and shuffles intermediate rows between workers. This ensures that every row is
//! scanned exactly once while achieving distributed execution.
//!

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use datafusion::catalog::Session;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{
    Column, DFSchema, DataFusionError, Result, TableReference, internal_datafusion_err,
    internal_err, plan_err,
};
use datafusion::functions::expr_fn::get_field;
use datafusion::logical_expr::expr::WindowFunction;
use datafusion::logical_expr::expr_rewriter::unalias;
use datafusion::logical_expr::{
    AggregateUDF, Expr, ExprFunctionExt, LogicalPlan, LogicalPlanBuilder,
    LogicalPlanBuilderOptions, SortExpr, WindowFunctionDefinition, col,
};
use datafusion::optimizer::{Optimizer, OptimizerRule};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::{ExecutionPlan, ExecutionPlanProperties};
use datafusion::prelude::{DataFrame, SessionConfig, SessionContext};
use futures::future::{FutureExt, LocalBoxFuture};
use pgrx::pg_sys;

use super::window_func::{
    SqlWindowAggDef, SupportedWindowAggType, WINDOW_SENTINEL_VARNO, WindowAggColumn, WindowAggDef,
    WindowAggIndex,
};
use crate::api::{NullTestKind, OrderByFeature};
use crate::gucs;
use crate::index::fast_fields_helper::{FFHelper, FieldCardinality, WhichFastField};
use crate::postgres::customscan::aggregatescan::datafusion_exec::FilterExprExecContext;
use crate::postgres::customscan::aggregatescan::privdat::FilterExpr;
use crate::postgres::customscan::datafusion::memory::{build_runtime_env, create_memory_pool};
use crate::postgres::customscan::datafusion::pdb_agg_udaf::pdb_agg;
use crate::postgres::customscan::datafusion::topk_agg::{
    TOPK_AGG_ROWS_COL_NAME, TOPK_DISTINCT_EMPTY_PAYLOAD_COL_NAME, topk_as_agg,
};
use crate::postgres::customscan::joinscan::build::{
    self as build, CtidColumn, JoinCSClause, JoinSource, RelNode, RelationAlias, ScoreColumn,
    VectorScoreColumn,
};
use crate::postgres::customscan::limit_offset::LimitOffset;
use crate::postgres::customscan::pg_expr_udf::InputDecode;
use datafusion::execution::TaskContext;
use datafusion::physical_optimizer::filter_pushdown::FilterPushdown;

use crate::index::reader::index::SearchIndexManifest;
use crate::postgres::customscan::CustomScanState;
use crate::postgres::customscan::datafusion::translator::{
    ColumnMapper, CombinedMapper, PredicateTranslator, apply_join_level_filter,
    apply_relnode_unnest, build_join_df_with_filter, make_col, make_source_col,
    make_source_score_col, make_source_unnested_col, make_source_vector_score_col,
    translate_pg_node_string,
};
use crate::postgres::customscan::joinscan::privdat::{OutputColumnInfo, PrivateData};
use crate::postgres::heap::VisibilityChecker;
use crate::postgres::rel::PgSearchRelation;
use crate::scan::{PgSearchTableProvider, VisibilityMode};
use crate::schema::SearchFieldType;
use async_trait::async_trait;
use datafusion::execution::context::QueryPlanner;
use datafusion::execution::session_state::SessionStateBuilder;
use datafusion::functions_aggregate::expr_fn::min;
use datafusion::physical_planner::{DefaultPhysicalPlanner, PhysicalPlanner};

/// Resolve a PostgreSQL Var (`rti`, `attno`) to a DataFusion column expression (`col("...")`).
///
/// Uses `output_sources()` rather than `sources()` to ensure only output-visible relations
/// are targeted. For pruned relations (e.g. the pruned RHS of an Anti Join or pruned full join
/// inputs), their columns do not exist in the DataFusion plan schema and resolving against
/// them would trigger `FieldNotFound` schema errors during optimization or execution.
///
/// Returns `None` if no source maps the var — the caller decides whether to
/// fall back to a literal or propagate the absence.
fn resolve_var_to_df_col(
    join_clause: &JoinCSClause,
    rti: pg_sys::Index,
    attno: pg_sys::AttrNumber,
) -> Option<Expr> {
    // A window-aggregate sentinel Var (from rewrite_window_funcs_to_sentinels)
    // resolves to the window step's output column — except when the column
    // holds storage-encoded values (numeric-storage SQL aggregates or `pdb.agg`
    // JSON text; see `WindowAgg::requires_udf_decode`). Native DataFusion
    // operations over those would be wrong, so refuse here: per-node
    // translation then falls back to the PgExprUdf path, whose window inputs
    // decode via `JoinClauseMapper::udf_input`.
    if rti == WINDOW_SENTINEL_VARNO {
        let index = WindowAggIndex::from_sentinel_attno(attno)?;
        let window_agg = join_clause.window_aggs.get(index)?;
        if window_agg.requires_udf_decode() {
            return None;
        }
        let canonical = join_clause.window_aggs.canonical_index(index);
        return Some(col(canonical.as_col_name()));
    }
    if let Some(unnest_info) = join_clause.plan.find_lateral_unnest(rti) {
        let source = join_clause
            .plan
            .sources()
            .into_iter()
            .find(|s| s.contains_rti(unnest_info.source_rti.0))?;
        return Some(make_source_unnested_col(source, &unnest_info.field_name));
    }
    join_clause.plan.output_sources().iter().find_map(|source| {
        let mapped = source.map_var(rti, attno)?;
        let field = source.column_name(mapped)?;
        Some(make_source_col(source, &field))
    })
}

/// If a column cannot be resolved to an output DataFusion column, but its relation
/// participates in the join (e.g. the non-preserved side of an Anti Join that was pruned
/// from output), all its values in the join result are identically NULL.
fn null_if_source_exists(join_clause: &JoinCSClause, rti: pg_sys::Index) -> Option<Expr> {
    if join_clause
        .plan
        .sources()
        .iter()
        .any(|s| s.contains_rti(rti))
    {
        Some(datafusion::logical_expr::lit(
            datafusion::common::ScalarValue::Null,
        ))
    } else {
        None
    }
}

/// Resolves a Var to an output DataFusion column, falling back to NULL if the relation
/// is part of the join but was pruned from the join output.
fn resolve_var_or_pruned_null(
    join_clause: &JoinCSClause,
    rti: pg_sys::Index,
    attno: pg_sys::AttrNumber,
) -> Option<Expr> {
    resolve_var_to_df_col(join_clause, rti, attno)
        .or_else(|| null_if_source_exists(join_clause, rti))
}

/// The registered field type of `(rti, attno)` when it is a NUMERIC fast
/// field. Numeric columns arrive storage-encoded (scaled i64 or decimal
/// bytes), so they need decode-aware handling wherever raw values would be
/// consumed.
fn numeric_fast_field_type(
    join_clause: &JoinCSClause,
    rti: pg_sys::Index,
    attno: pg_sys::AttrNumber,
) -> Option<SearchFieldType> {
    join_clause.plan.output_sources().iter().find_map(|source| {
        let mapped = source.map_var(rti, attno)?;
        let field_info = source.scan_info.fields.iter().find(|f| f.attno == mapped)?;
        match &field_info.field {
            WhichFastField::Named {
                field_type: ft,
                cardinality: FieldCardinality::Scalar,
                ..
            } if ft.is_numeric() => Some(*ft),
            _ => None,
        }
    })
}

/// Adapter that lets `PredicateTranslator` resolve Vars against a `JoinCSClause`.
///
/// NOTE: This mapper is used exclusively by [`translate_child_projection_expr`] to
/// evaluate target-list output projections (`ChildProjection::Expression`).
/// For output projections, emitting NULL for columns of pruned relations (e.g.
/// the RHS of an Anti Join) is correct. Filter predicates do not use this mapper;
/// they use `CombinedMapper` where pruned columns are rejected.
struct JoinClauseMapper<'a> {
    join_clause: &'a JoinCSClause,
}

impl<'a> ColumnMapper for JoinClauseMapper<'a> {
    fn map_var(&self, varno: pg_sys::Index, varattno: pg_sys::AttrNumber) -> Option<Expr> {
        // NUMERIC fast-field columns are storage-encoded; native DataFusion
        // math over the raw column would be wrong. Refuse so per-node
        // translation falls back to the PgExprUdf path, where `udf_input`
        // supplies the decode. (Deliberately before the pruned-relation
        // NULL fallback below — a numeric column must not degrade to NULL.)
        if numeric_fast_field_type(self.join_clause, varno, varattno).is_some() {
            return None;
        }
        resolve_var_or_pruned_null(self.join_clause, varno, varattno)
    }

    fn udf_input(
        &self,
        varno: pg_sys::Index,
        varattno: pg_sys::AttrNumber,
    ) -> Option<(Expr, InputDecode)> {
        if varno == WINDOW_SENTINEL_VARNO {
            let index = WindowAggIndex::from_sentinel_attno(varattno)?;
            let window_agg = self.join_clause.window_aggs.get(index)?;
            let canonical = self.join_clause.window_aggs.canonical_index(index);
            return Some((col(canonical.as_col_name()), window_agg.udf_input_decode()));
        }
        let field_type = numeric_fast_field_type(self.join_clause, varno, varattno)?;
        let expr = resolve_var_to_df_col(self.join_clause, varno, varattno)?;
        Some((
            expr,
            InputDecode::StorageEncoded {
                is_avg: false,
                field_type: Some(field_type),
            },
        ))
    }
}

/// Translate a `ChildProjection::Expression` via `PredicateTranslator`.
///
/// Known `pg_catalog` functions (length, upper, abs, etc.) map to native
/// DataFusion functions; unknown functions fall back to `PgExprUdf` via
/// `try_wrap_as_udf`.
unsafe fn translate_child_projection_expr(
    pg_expr_string: &str,
    join_clause: &JoinCSClause,
) -> Result<Expr> {
    let sources = join_clause.plan.sources();
    let mapper = JoinClauseMapper { join_clause };
    translate_pg_node_string(
        pg_expr_string,
        &sources,
        Box::new(mapper),
        "ChildProjection::Expression",
    )
}

/// Query planner that lowers JoinScan's custom logical nodes
/// (`LateMaterializeNode`, `VisibilityFilterNode`) into executable plans.
///
/// JoinScan uses one `SessionContext` configuration for both logical planning
/// and execution. The optimized logical plan is still serialized between those
/// steps so EXPLAIN, the leader, and workers can all reconstruct the same
/// canonical plan. Execution-only bindings are still injected separately during
/// deserialization.
#[derive(Debug, Default)]
pub struct PgSearchQueryPlanner;

#[async_trait]
impl QueryPlanner for PgSearchQueryPlanner {
    async fn create_physical_plan(
        &self,
        logical_plan: &datafusion::logical_expr::LogicalPlan,
        session_state: &dyn Session,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let mut extension_planners: Vec<
            Arc<dyn datafusion::physical_planner::ExtensionPlanner + Send + Sync>,
        > = vec![Arc::new(
            crate::scan::late_materialization::LateMaterializePlanner {},
        )];
        extension_planners.push(Arc::new(
            super::visibility_filter::VisibilityExtensionPlanner::new(),
        ));
        let physical_planner = DefaultPhysicalPlanner::with_extension_planners(extension_planners);
        physical_planner
            .create_physical_plan(logical_plan, session_state)
            .await
    }
}

/// Execution state for a single base relation in a join.
pub struct RelationState {
    /// Keeps the relation open and locked during the scan.
    /// The relation is closed/unlocked when this struct is dropped.
    pub _heaprel: PgSearchRelation,
    pub visibility_checker: VisibilityChecker,
    pub fetch_slot: *mut pg_sys::TupleTableSlot,
    /// Index of the CTID column for this relation in the result RecordBatch.
    pub ctid_col_idx: Option<usize>,
    /// Fast-field helper for resolving deferred CTIDs in batch at the top of the plan.
    pub ffhelper: Option<Arc<FFHelper>>,
}

crate::impl_safe_drop!(RelationState, |self| {
    unsafe {
        if crate::postgres::utils::IsTransactionState() && !self.fetch_slot.is_null() {
            pg_sys::ExecDropSingleTupleTableSlot(self.fetch_slot);
            self.fetch_slot = std::ptr::null_mut();
        }
    }
});

/// The execution state for the JoinScan.
#[derive(Default)]
pub struct JoinScanState {
    /// The join clause from planning.
    pub join_clause: JoinCSClause,

    /// Pristine copy of the join clause as it came from planning, with any
    /// PostgresExpression/Param-backed SearchQueryInputs still unresolved.
    /// `None` for plans with no such nodes — see `create_custom_scan_state`, which is the
    /// only writer. Callers that need the unsolved clause (`init_search_query_input`, rescan)
    /// match on this instead of relying on a comment to remember it may be empty.
    pub base_join_clause: Option<JoinCSClause>,

    /// nodeToString'd custom_exprs snapshot from planning (pre-setrefs), used
    /// to re-bake the DataFusion logical plan for MPP after solving. See
    /// PrivateData::custom_exprs_string.
    pub custom_exprs_string: Option<String>,

    /// Map of source index (in plan.sources()) to relation execution state.
    pub relations: crate::api::HashMap<usize, RelationState>,

    /// Result tuple slot.
    pub result_slot: Option<*mut pg_sys::TupleTableSlot>,

    // === DataFusion State ===
    pub datafusion_stream: Option<datafusion::execution::SendableRecordBatchStream>,
    pub runtime: Option<tokio::runtime::Runtime>,
    pub current_batch: Option<arrow_array::RecordBatch>,
    pub batch_index: usize,

    /// Mapping of output column positions to their source (outer/inner) and original attribute numbers.
    /// Populated from PrivateData during create_custom_scan_state.
    pub output_columns: Vec<OutputColumnInfo>,

    /// Index of each output column in the result RecordBatch, populated once physical_plan is available.
    pub output_batch_col_indices: Vec<Option<usize>>,

    /// Serialized DataFusion LogicalPlan from planning phase.
    pub logical_plan: Option<bytes::Bytes>,

    /// Retained executed physical plan for EXPLAIN ANALYZE metrics extraction.
    pub physical_plan: Option<Arc<dyn ExecutionPlan>>,

    /// Per-phase MPP launch timing, filled during exec when the query runs distributed, for
    /// `EXPLAIN ANALYZE`. `None` when the query ran serially (no launch).
    pub launch_timing: Option<crate::postgres::customscan::mpp::glue::MppLaunchTiming>,

    /// When the distributed stream was built, used to time the first batch out (worker decode
    /// plus first scan plus the network hop to the leader).
    pub stream_built_at: Option<std::time::Instant>,

    /// Captured source manifests held by the leader. Serves two purposes:
    /// 1. Provides the segment views `launch_mpp` needs (via `ParallelScanArgs`) to size
    ///    and populate the shared `ParallelScanState` in DSM.
    /// 2. Keeps the underlying Tantivy buffer pins alive for the full duration of the
    ///    scan, preventing background merges from recycling the canonical segments.
    ///
    /// Must live on `JoinScanState` (not as a local in the launch) because the
    /// buffer pins must survive from DSM population through `exec_custom_scan`,
    /// where workers reopen the same segments via `MvccSatisfies::ParallelWorker(view)`.
    /// Dropping manifests early would release the pins and allow segment recycling
    /// before workers can open them.
    pub source_manifests: Vec<SearchIndexManifest>,

    /// Where MPP sits in its launch lifecycle for this scan: marked pending at begin, launched
    /// on first exec after runtime expressions are resolved and the built plan's stages are
    /// committed (#5667: the plan comes first; workers spawn only after it exists). Stays
    /// `Inactive` on the serial path.
    pub mpp: crate::postgres::customscan::mpp::launch::MppLifecycle,

    /// Captured from PostgreSQL's statement-wide `PlannerGlobal.parallelModeOK`. When false, this
    /// scan may still use DataFusion, but it must never launch MPP producer workers.
    pub parallel_mode_ok: bool,

    /// Set (at most once) by `build_task_context`'s `on_spill` callback the first time the
    /// leader's own local execution spills an operator to disk. Mirrors
    /// `DataFusionAggState::spilled` in AggregateScan -- see its doc comment for why this lives
    /// here rather than solely in `ParallelScanState`.
    pub spilled: Arc<std::sync::atomic::AtomicBool>,

    /// The memory context that the cached window agg data lives in. Cleared on reset.
    pub window_agg_ctx: Option<pg_sys::MemoryContext>,
    /// The cache of pdb.agg() window function json datums
    pub window_agg_datums: RefCell<HashMap<WindowAggIndex, Option<pg_sys::Datum>>>,
}

impl JoinScanState {
    /// Reset the scan state for a rescan. Also restores `join_clause` from
    /// `base_join_clause` when the plan has Param/SubPlan-backed SearchQueryInputs, so a
    /// correlated re-execution (e.g. this JoinScan sits under a lateral/subplan and runs once
    /// per outer row) re-solves against the new outer values instead of reusing whatever the
    /// previous row's `exec_custom_scan` already solved and rebaked into `join_clause` and
    /// `logical_plan`.
    ///
    /// Without this, `maybe_solve_and_rebake`'s gate
    /// (`source_queries_need_executor_state`) checks the *already-solved* `join_clause` on the
    /// next exec, finds no more Param/PostgresExpression nodes (they were replaced with
    /// resolved constants last time), and skips solving — silently re-running the previous
    /// row's stale plan.
    pub fn reset(&mut self) {
        self.datafusion_stream = None;
        self.runtime = None;
        self.current_batch = None;
        self.batch_index = 0;
        self.physical_plan = None;
        self.output_batch_col_indices.clear();

        self.window_agg_datums.get_mut().clear();
        if let Some(ctx) = self.window_agg_ctx {
            unsafe { pg_sys::MemoryContextReset(ctx) };
        }

        self.launch_timing = None;
        self.stream_built_at = None;
        // base_join_clause is only populated (in create_custom_scan_state) when the plan
        // actually has parameters/postgres expressions; None means there's nothing to
        // restore, so the compiler-enforced match replaces the old "left at default and
        // never read" comment with an actual guard.
        if let Some(base) = &self.base_join_clause {
            self.join_clause = base.clone();
            // Deliberately NOT clearing logical_plan here: exec_custom_scan reads it
            // unconditionally (`.expect("Logical plan is required")`) before
            // maybe_solve_and_rebake's gate is checked, so nulling it out would panic. Restoring
            // join_clause above is what makes that gate see unsolved expressions again and
            // re-run rebake_for_mpp, which overwrites logical_plan with the freshly-resolved
            // bytes before it's read.
        }
    }
}

impl CustomScanState for JoinScanState {
    fn init_exec_method(&mut self, _cstate: *mut pg_sys::CustomScanState) {
        // No special initialization needed for the plain exec method
    }
}

/// Optimizes a plan with the session's rules first and late materialization once those have
/// settled. DataFusion's rules cannot see through an extension node, so a rewrite they only
/// reach on a later pass (a semi join under a duplicate-insensitive aggregate, once the
/// projection above it is trimmed) would be lost to an anchor planted on the first pass.
/// When an anchor is planted, the session's rules get a last pass over it, as they would
/// have had in the next pass of one loop; when nothing is planted, the plan stays as it was.
/// The one way to optimize a logical plan here. `LateMaterializationRule` is not on the
/// session, so `SessionState::optimize` on its own plants no deferred column: the rule has
/// to run once the session's rules have settled, since a join DataFusion turns into a semi
/// join on a later pass would otherwise find the extension node in its way, and the
/// visibility rule has to see the ctid columns before that. New callers go through here.
pub fn optimize_logical_plan(df: DataFrame) -> Result<LogicalPlan> {
    let (state, plan) = df.into_parts();
    let plan = state.optimize(&plan)?;
    let late_materialization: Vec<Arc<dyn OptimizerRule + Send + Sync>> = vec![Arc::new(
        crate::scan::late_materialization::LateMaterializationRule::new(Some(
            pdb_agg_null_only_hook(),
        )),
    )];
    let planted =
        Optimizer::with_rules(late_materialization).optimize(plan.clone(), &state, |_, _| {})?;
    if planted == plan {
        return Ok(planted);
    }
    state.optimizer().optimize(planted, &state, |_, _| {})
}

<<<<<<< HEAD:pg_search/src/postgres/customscan/joinscan/scan_state.rs
=======
fn pdb_agg_null_only_hook() -> crate::scan::deferred_aggregate_rule::NullOnlyArgHook {
    Arc::new(crate::postgres::customscan::datafusion::pdb_agg_udaf::pdb_agg_null_only_arg_indices)
}

static BASE_SESSION_STATE: std::sync::LazyLock<datafusion::execution::SessionState> =
    std::sync::LazyLock::new(|| {
        use super::visibility_filter::VisibilityFilterOptimizerRule;
        use crate::scan::propagate_empty_unnest_rule::PropagateEmptyUnnestRule;
        use crate::scan::visibility_ctid_resolver_rule::VisibilityCtidResolverRule;

        let mut builder = SessionStateBuilder::new().with_default_features();

        builder
            .aggregate_functions()
            .get_or_insert_with(Vec::new)
            .extend(crate::postgres::customscan::datafusion::all_pg_search_udafs());
        builder
            .scalar_functions()
            .get_or_insert_with(Vec::new)
            .extend(crate::postgres::customscan::datafusion::all_pg_search_udfs());

        let mut optimizer_rules = datafusion::optimizer::optimizer::Optimizer::default().rules;
        let propagate_empty_pos = optimizer_rules
            .iter()
            .position(|r| r.name() == "propagate_empty_relation")
            .expect("propagate_empty_relation optimizer rule not found");
        optimizer_rules[propagate_empty_pos] = Arc::new(PropagateEmptyUnnestRule);

        let pos = optimizer_rules
            .iter()
            .position(|r| r.name() == "optimize_projections")
            .expect("optimize_projections optimizer rule not found");
        // TODO(https://github.com/apache/datafusion/issues/25642): Run an initial pass of
        // `OptimizeProjections` before `VisibilityFilterOptimizerRule` so that joins below
        // barriers have unused columns projected out before `VisibilityFilterNode` is inserted (working around
        // DataFusion dropping `projection_beneficial` across extension nodes).
        // The second pass of `OptimizeProjections` (at `pos + 2`) then prunes any unused `ctid_*` columns
        // above `VisibilityFilterNode`.
        optimizer_rules.insert(
            pos,
            Arc::new(datafusion::optimizer::optimize_projections::OptimizeProjections::new()),
        );
        optimizer_rules.insert(pos + 1, Arc::new(VisibilityFilterOptimizerRule::new()));
        optimizer_rules.push(Arc::new(
            super::range_partitioning_rule::RangePartitioningRule::new(),
        ));
        builder = builder.with_optimizer_rules(optimizer_rules);

        builder = builder.with_query_planner(Arc::new(PgSearchQueryPlanner));

        let mut physical_rules =
            datafusion::physical_optimizer::optimizer::PhysicalOptimizer::default().rules;
        let co_partitioned_rule =
            Arc::new(super::range_partitioning_rule::RangeCoPartitionedJoinRule);
        let rank_join_rule = Arc::new(crate::scan::rank_join_rule::RankJoinRule::new());
        let pos = physical_rules
            .iter()
            .position(|r| r.name() == "EnsureRequirements")
            .expect("EnsureRequirements physical optimizer rule not found");
        physical_rules.insert(pos, co_partitioned_rule);
        physical_rules.insert(pos + 1, rank_join_rule);
        builder = builder.with_physical_optimizer_rules(physical_rules);

        let null_only_hook = pdb_agg_null_only_hook();
        // Placement reads the final join sides and modes, so it follows the co-partitioning
        // flip; the resolver rule follows it because placement rebuilds the fetch nodes.
        builder
            .with_physical_optimizer_rule(Arc::new(
                crate::scan::deferred_placement_rule::DeferredPlacementRule::new(Some(Arc::clone(
                    &null_only_hook,
                ))),
            ))
            .with_physical_optimizer_rule(Arc::new(
                crate::scan::deferred_aggregate_rule::DeferredAggregateRule::new(Some(
                    null_only_hook,
                )),
            ))
            .with_physical_optimizer_rule(Arc::new(VisibilityCtidResolverRule))
            .with_physical_optimizer_rule(Arc::new(
                crate::scan::segmented_topk_rule::SegmentedTopKRule,
            ))
            .with_physical_optimizer_rule(Arc::new(FilterPushdown::new_post_optimization()))
            .with_physical_optimizer_rule(Arc::new(
                crate::scan::filter_passthrough_exec::UnwrapFilterPassthroughRule,
            ))
            .build()
    });

/// Pre-initializes [`BASE_SESSION_STATE`] in `postmaster` during `_PG_init` so forked backends
/// inherit the built function registries and optimizer rule lists via copy-on-write.
pub fn init_base_session_state() {
    std::sync::LazyLock::force(&BASE_SESSION_STATE);
}

>>>>>>> b771ec5 (perf: Defer decoding of strings used in counts. (#7796)):joinscan/src/postgres/customscan/joinscan/scan_state.rs
/// Build the shared core of a DataFusion [`SessionStateBuilder`] with:
/// - Visibility filtering (logical + physical)
/// - `PgSearchQueryPlanner`
/// - Registered `pg_search` UDAFs and scalar UDFs
///
/// Late materialization is not on the session; [`optimize_logical_plan`] runs it after the
/// session's rules, and visibility before it, so ctid lineage is analyzed while DeferredCtid
/// columns are still present in the logical plan.
pub fn build_base_session(mut config: SessionConfig) -> SessionStateBuilder {
    // Disable round-robin repartitioning: ParadeDB uses a single-threaded executor per
    // worker process. Partitioning is used exclusively for MPP task distribution, never for
    // intra-task CPU parallelization.
    config
        .options_mut()
        .optimizer
        .enable_round_robin_repartition = false;

    use super::visibility_filter::VisibilityFilterOptimizerRule;
    use crate::scan::propagate_empty_unnest_rule::PropagateEmptyUnnestRule;
    use crate::scan::visibility_ctid_resolver_rule::VisibilityCtidResolverRule;

    let mut builder = SessionStateBuilder::new()
        .with_config(config)
        .with_default_features();

    builder
        .aggregate_functions()
        .get_or_insert_with(Vec::new)
        .extend(crate::postgres::customscan::datafusion::all_pg_search_udafs());
    builder
        .scalar_functions()
        .get_or_insert_with(Vec::new)
        .extend(crate::postgres::customscan::datafusion::all_pg_search_udfs());

    let mut optimizer_rules = datafusion::optimizer::optimizer::Optimizer::default().rules;
    let propagate_empty_pos = optimizer_rules
        .iter()
        .position(|r| r.name() == "propagate_empty_relation")
        .expect("propagate_empty_relation optimizer rule not found");
    optimizer_rules[propagate_empty_pos] = Arc::new(PropagateEmptyUnnestRule);

    let pos = optimizer_rules
        .iter()
        .position(|r| r.name() == "optimize_projections")
        .expect("optimize_projections optimizer rule not found");
    // TODO(https://github.com/apache/datafusion/issues/25642): Run an initial pass of
    // `OptimizeProjections` before `VisibilityFilterOptimizerRule` so that joins below
    // barriers have unused columns projected out before `VisibilityFilterNode` is inserted (working around
    // DataFusion dropping `projection_beneficial` across extension nodes).
    // The second pass of `OptimizeProjections` (at `pos + 2`) then prunes any unused `ctid_*` columns
    // above `VisibilityFilterNode`.
    optimizer_rules.insert(
        pos,
        Arc::new(datafusion::optimizer::optimize_projections::OptimizeProjections::new()),
    );
    optimizer_rules.insert(pos + 1, Arc::new(VisibilityFilterOptimizerRule::new()));
    optimizer_rules.push(Arc::new(
        super::range_partitioning_rule::RangePartitioningRule::new(),
    ));
    builder = builder.with_optimizer_rules(optimizer_rules);

    builder = builder.with_query_planner(Arc::new(PgSearchQueryPlanner));

    let mut physical_rules =
        datafusion::physical_optimizer::optimizer::PhysicalOptimizer::default().rules;
    let co_partitioned_rule = Arc::new(super::range_partitioning_rule::RangeCoPartitionedJoinRule);
    let rank_join_rule = Arc::new(crate::scan::rank_join_rule::RankJoinRule::new());
    let pos = physical_rules
        .iter()
        .position(|r| r.name() == "EnsureRequirements")
        .expect("EnsureRequirements physical optimizer rule not found");
    physical_rules.insert(pos, co_partitioned_rule);
    physical_rules.insert(pos + 1, rank_join_rule);
    builder = builder.with_physical_optimizer_rules(physical_rules);

    // Placement reads the final join sides and modes, so it follows the co-partitioning
    // flip; the resolver rule follows it because placement rebuilds the fetch nodes.
    builder
        .with_physical_optimizer_rule(Arc::new(
            crate::scan::deferred_placement_rule::DeferredPlacementRule,
        ))
        .with_physical_optimizer_rule(Arc::new(
            crate::scan::deferred_aggregate_rule::DeferredAggregateRule,
        ))
        .with_physical_optimizer_rule(Arc::new(VisibilityCtidResolverRule))
}

/// Creates a DataFusion [`SessionContext`] with visibility filtering, late materialization,
/// `PgSearchQueryPlanner`, topk dynamic filtering, range partitioning, and post-optimization filter pushdown.
pub fn create_datafusion_session_context() -> SessionContext {
    let mut config = SessionConfig::new().with_target_partitions(1);

    // Configure dynamic filter pushdown thresholds from our GUCs
    config
        .options_mut()
        .optimizer
        .hash_join_inlist_pushdown_max_size =
        crate::gucs::hash_join_inlist_pushdown_max_size() as usize;
    // 0 is also DataFusion's kill switch: HashJoinExec rejects InList
    // materialization when num_of_distinct_key() > max_distinct_values, and
    // any non-empty build side has at least one distinct key. So setting
    // the GUC to 0 disables the InList path on both sides of the boundary
    // — paradedb's try_convert_in_list_to_query and DataFusion's hash-join
    // pushdown agree on disable semantics.
    config
        .options_mut()
        .optimizer
        .hash_join_inlist_pushdown_max_distinct_values =
        crate::gucs::hash_join_inlist_pushdown_max_distinct_values() as usize;
    config
        .options_mut()
        .optimizer
        .hash_join_single_partition_threshold_rows =
        crate::gucs::hash_join_single_partition_threshold_rows() as usize;
    config
        .options_mut()
        .optimizer
        .hash_join_single_partition_threshold =
        crate::gucs::hash_join_single_partition_threshold() as usize;
    config
        .options_mut()
        .optimizer
        .enable_topk_dynamic_filter_pushdown = true;

    let mut builder = build_base_session(config);

    builder = builder
        .with_physical_optimizer_rule(Arc::new(
            crate::scan::segmented_topk_rule::SegmentedTopKRule,
        ))
        .with_physical_optimizer_rule(Arc::new(FilterPushdown::new_post_optimization()));

    SessionContext::new_with_state(builder.build())
}

/// Build the DataFusion logical plan for the join.
/// Returns a LogicalPlan that can be serialized with datafusion_proto.
///
/// `force_serial`: bake every source with `mpp_source_idx = None` regardless of
/// `mpp_is_active()`. See `bake_logical_plan`'s doc comment for why this exists.
pub async fn build_joinscan_logical_plan(
    join_clause: &JoinCSClause,
    private_data: &PrivateData,
    custom_exprs: *mut pg_sys::List,
    force_serial: bool,
) -> Result<datafusion::logical_expr::LogicalPlan> {
    let ctx = create_datafusion_session_context();
    let is_parallel = !force_serial && crate::postgres::customscan::mpp::glue::mpp_is_active();
    let df = build_clause_df(&ctx, join_clause, private_data, custom_exprs, is_parallel).await?;
    optimize_logical_plan(df)
}

/// Convert a LogicalPlan to an ExecutionPlan.
///
/// The input logical plan is already fully optimized (visibility + late materialization
/// nodes injected at planning time). Physical planning reuses the shared
/// `SessionContext` configuration and lowers the stored plan after execution
/// has injected whatever runtime-only bindings are required during decode.
/// Register a [`PgSearchTableProvider`] under `alias` and return the resulting
/// [`DataFrame`].
///
/// Wraps the provider in an `Arc`, registers it on `ctx`, and awaits
/// `ctx.table(alias)`. Callers must finish configuring the provider
/// (deferred outputs, MPP source index, etc.) before handing it in;
/// this helper does not select or alias any columns.
///
/// Shared by JoinScan and AggregateScan `build_source_df` implementations.
pub async fn register_source_table(
    ctx: &SessionContext,
    alias: &str,
    provider: crate::scan::PgSearchTableProvider,
) -> Result<DataFrame> {
    let provider = Arc::new(provider);
    ctx.register_table(alias, provider)?;
    ctx.table(alias).await
}

/// Build a DataFusion physical plan from a logical plan.
///
/// Uses the session context's query planner and wraps multi-partition
/// output with `CoalescePartitionsExec`. Shared by JoinScan and AggregateScan.
pub async fn build_physical_plan(
    ctx: &SessionContext,
    plan: datafusion::logical_expr::LogicalPlan,
) -> Result<Arc<dyn ExecutionPlan>> {
    let state = ctx.state();

    let plan = state
        .query_planner()
        .create_physical_plan(&plan, &state)
        .await?;

    if plan.output_partitioning().partition_count() > 1 {
        Ok(Arc::new(CoalescePartitionsExec::new(plan)) as Arc<dyn ExecutionPlan>)
    } else {
        Ok(plan)
    }
}

/// Build the `TaskContext` used to execute a DataFusion physical plan.
///
/// Sizes a `PanicOnOOMMemoryPool` against the supplied `work_mem_bytes` and
/// `hash_mem_multiplier` (typically PostgreSQL's `work_mem * 1024` and
/// `hash_mem_multiplier` GUCs), bundles it into a fresh `RuntimeEnv`, and
/// pairs that with the session config from `ctx`.
///
/// Shared by JoinScan and AggregateScan; both call this immediately before
/// `physical_plan.execute(0, task_ctx)`.
pub fn build_task_context(
    ctx: &SessionContext,
    plan: &Arc<dyn ExecutionPlan>,
    work_mem_bytes: usize,
    hash_mem_multiplier: f64,
    on_spill: crate::postgres::customscan::datafusion::spill::SpillNotify,
) -> Arc<TaskContext> {
    let memory_pool = create_memory_pool(plan, work_mem_bytes, hash_mem_multiplier);
    Arc::new(TaskContext::from(ctx).with_runtime(build_runtime_env(memory_pool, on_spill)))
}

/// Clones `task_ctx` with an updated `SessionConfig`, preserving all function registries
/// (scalar, aggregate, window, higher-order), session ID, task ID, and runtime environment.
pub fn clone_task_context_with_config(
    task_ctx: &TaskContext,
    session_config: SessionConfig,
) -> TaskContext {
    TaskContext::new(
        task_ctx.task_id(),
        task_ctx.session_id(),
        session_config,
        task_ctx.scalar_functions().clone(),
        task_ctx.higher_order_functions().clone(),
        task_ctx.aggregate_functions().clone(),
        task_ctx.window_functions().clone(),
        task_ctx.runtime_env(),
    )
}

/// Context borrowed for the duration of a [`build_relnode_df`] traversal.
///
/// Bundles the references that don't change between recursive calls so the
/// recursion sites stay readable. Construct one at the entry point in
/// `build_clause_df` and pass it down by reference.
struct RelNodeBuildCtx<'a> {
    ctx: &'a SessionContext,
    is_parallel: bool,
    join_clause: &'a JoinCSClause,
    translated_exprs: &'a [Expr],
    custom_expr_idx: &'a std::cell::Cell<usize>,
    output_columns: &'a [OutputColumnInfo],
    lateral_unnests: &'a [build::LateralUnnestInfo],
}

/// Recursively lowers a `RelNode` tree into a DataFusion `DataFrame`.
///
/// This traversal maps the abstract relation operators (Scan, Join, Filter, Unnest) onto DataFusion's
/// logical planning APIs:
/// - **Scan**: Instantiates a `PgSearchTableProvider` containing the Tantivy index boundaries and
///   the set of required fields for a single relation, wrapping it in an aliased context.
/// - **Join**: Recursively executes left/right sub-trees, collecting separated `equi_keys` and
///   dynamically ensuring `Expr::eq(Expr)` assignments map left-bound columns to the left side
///   of the equality expression to avoid `SchemaError`s in DataFusion.
/// - **Filter**: Maps complex, cross-table PostgreSQL scalar expressions down to the DataFusion
///   engine for row-level execution.
/// - **Unnest**: Expands multi-valued array fast fields into rows via DataFusion's `unnest_columns_with_options`.
///
/// All references that don't change between recursive calls are bundled into
/// [`RelNodeBuildCtx`] so the recursive sites can stay terse.
fn build_relnode_df<'a>(
    rctx: &'a RelNodeBuildCtx<'a>,
    node: &'a RelNode,
) -> LocalBoxFuture<'a, Result<DataFrame>> {
    let f = async move {
        match node {
            RelNode::Scan(source) => {
                let plan_position = source.plan_position;
                let is_parallel = rctx.is_parallel;

                let mut df = build_source_df(
                    rctx.ctx,
                    source,
                    plan_position,
                    rctx.join_clause,
                    is_parallel,
                )
                .await?;
                let alias =
                    RelationAlias::new(source.scan_info.alias.as_deref()).execution(plan_position);
                df = df.alias(&alias)?;
                Ok(df)
            }
            RelNode::Join(join) => {
                let left_df = build_relnode_df(rctx, &join.left).await?;
                let right_df = build_relnode_df(rctx, &join.right).await?;
                let mut sources = join.left.sources();
                sources.extend(join.right.sources());
                build_join_df_with_filter(
                    left_df,
                    right_df,
                    join,
                    &sources,
                    rctx.output_columns,
                    rctx.lateral_unnests,
                )
            }
            RelNode::Filter(filter) => {
                let df = build_relnode_df(rctx, &filter.input).await?;
                let sources = filter.input.sources();
                // `custom_expr_idx` must be tracked and advanced across nested `RelNode::Filter`
                // nodes so that each join filter level consumes its own translated expressions
                // from `rctx.translated_exprs` instead of repeatedly consuming from index 0.
                let mut idx = rctx.custom_expr_idx.get();
                let df = apply_join_level_filter(
                    df,
                    &filter.predicate,
                    rctx.translated_exprs,
                    &mut idx,
                    &sources,
                    /* handle_mark = */ true,
                )?;
                rctx.custom_expr_idx.set(idx);
                Ok(df)
            }
            RelNode::Unnest(unnest) => {
                let df = build_relnode_df(rctx, &unnest.input).await?;
                apply_relnode_unnest(df, unnest)
            }
        }
    };
    f.boxed_local()
}

/// Maps relation and attribute or field to a `col_N` alias after a DISTINCT-style
/// GROUP BY rewrite. The score column uses sentinel `attno = 0` in `vars`. When
/// DISTINCT is not active the map is empty and downstream stages preserve their
/// original qualified column references.
#[derive(Default, Debug)]
struct DistinctColMap {
    vars: crate::api::HashMap<(pg_sys::Index, pg_sys::AttrNumber), String>,
    fields: crate::api::HashMap<(pg_sys::Index, String), String>,
}

impl DistinctColMap {
    fn is_empty(&self) -> bool {
        self.vars.is_empty() && self.fields.is_empty()
    }
}

enum DistinctColEntry {
    Var(pg_sys::Index, pg_sys::AttrNumber),
    Field(pg_sys::Index, String),
}

enum PathTaken {
    TopKAsAgg,
    Default,
}

fn build_clause_df<'a>(
    ctx: &'a SessionContext,
    join_clause: &'a JoinCSClause,
    private_data: &'a PrivateData,
    custom_exprs: *mut pg_sys::List,
    is_parallel: bool,
) -> LocalBoxFuture<'a, Result<DataFrame>> {
    let f = async move {
        let plan_sources = join_clause.plan.sources();
        if plan_sources.is_empty() {
            return Err(DataFusionError::Internal(
                "JoinScan requires at least 1 source".into(),
            ));
        }

        let lateral_unnests: Vec<build::LateralUnnestInfo> = join_clause
            .plan
            .lateral_unnests()
            .into_iter()
            .cloned()
            .collect();
        let mapper = CombinedMapper {
            sources: &plan_sources,
            output_columns: &private_data.output_columns,
            lateral_unnests: &lateral_unnests,
        };
        let translator = PredicateTranslator::new(&plan_sources).with_mapper(Box::new(mapper));
        let translated_exprs = unsafe { translate_custom_exprs(&translator, custom_exprs)? };
        // Drop the translator (and its borrow on `plan_sources`) before downstream
        // stages re-borrow `plan_sources` for projection / output assembly.
        drop(translator);

        let custom_expr_idx = std::cell::Cell::new(0);
        let rctx = RelNodeBuildCtx {
            ctx,
            is_parallel,
            join_clause,
            translated_exprs: &translated_exprs,
            custom_expr_idx: &custom_expr_idx,
            output_columns: &private_data.output_columns,
            lateral_unnests: &lateral_unnests,
        };
        let df = build_relnode_df(&rctx, &join_clause.plan).await?;

        // 4 + 5. DISTINCT and the sort. With the Top-K aggregate enabled, one
        // aggregate node does both and returns its (offset + k) rows already in
        // ORDER BY order, so there is no sort step: the limit below applies to the
        // unnest's output positionally, and the output projection resolves through
        // `distinct_col_map` as before. In non-DISTINCT, the output projection
        // resolves the original names
        //
        // When a query has a LIMIT, a query with window aggregates always takes this
        // path: they are computed in that same aggregate node (see `apply_topk_as_agg`).
        // A parameterized LIMIT or OFFSET leaves k unbound here, and execution binds it
        // (`bind_topk_agg_fetch`). Without a LIMIT, which only reaches here in a
        // subquery, there is no k, and the fallback path computes SQL window functions
        //
        // Otherwise DISTINCT is a GROUP BY and the sort is its own step.
        let (df, distinct_col_map, path_taken) = if (gucs::joinscan_force_topk_as_agg()
            || !join_clause.window_aggs.is_empty())
            && let Some(lo) = &join_clause.limit_offset
        {
            let (df, distinct_col_map) =
                apply_topk_as_agg(df, join_clause, &private_data.output_columns, lo)?;
            (df, distinct_col_map, PathTaken::TopKAsAgg)
        } else {
            // Without a LIMIT (or with neither window aggregates nor the GUC) there is no
            // Top-K aggregate, but SQL window functions can still be computed here.
            let df = apply_sql_window_functions(df, join_clause)?;

            let (df, distinct_col_map) =
                apply_distinct_group_by(df, join_clause, &private_data.output_columns)?;
            // 5. Apply Sort
            let df = apply_sort(df, join_clause, &distinct_col_map)?;
            (df, distinct_col_map, PathTaken::Default)
        };

        // 6. Apply Limit (only when BOTH limit and offset are statically known at
        // planning time). Parameterized LIMIT/OFFSET are injected at execution time in
        // `JoinScan::exec_custom_scan` after `EState` becomes available.
        let df = if let Some(lo) = &join_clause.limit_offset {
            if let (Some(fetch), Some(skip)) = (lo.static_limit(), lo.static_offset()) {
                df.limit(skip, Some(fetch))?
            } else {
                df
            }
        } else {
            df
        };

        // 7. Apply Output Projection
        apply_output_projection(
            df,
            join_clause,
            &distinct_col_map,
            &plan_sources,
            &private_data.output_columns,
            path_taken,
        )
    };
    f.boxed_local()
}

#[derive(PartialEq)]
struct QualifiedName(Option<TableReference>, String);
impl QualifiedName {
    fn as_col_expr(&self) -> Expr {
        Expr::Column(Column::new(self.0.clone(), self.1.clone()))
    }

    fn into_col_expr(self) -> Expr {
        Expr::Column(Column::new(self.0, self.1))
    }

    fn from_unqualified_name(name: &str, schema: &DFSchema) -> Result<Self> {
        let (qualifier, field) = schema.qualified_field_with_unqualified_name(name)?;
        Ok(Self(qualifier.cloned(), field.name().clone()))
    }
}
impl From<(Option<TableReference>, String)> for QualifiedName {
    fn from(value: (Option<TableReference>, String)) -> Self {
        Self(value.0, value.1)
    }
}

struct TopKAggSelectedExpressions<'a> {
    join_clause: &'a JoinCSClause,
    payload_cols: Vec<Expr>,
    payload_names: Vec<QualifiedName>,
    ctid_names: Vec<QualifiedName>,
    ctid_positions: Vec<usize>,
    sort_exprs: Vec<SortExpr>,
    extra_sort_cols: Vec<Expr>,
    /// Expressions (and their output names) to be computed alongside the top-k
    additional_aggs: Vec<(String, Expr)>,
    /// Constant expressions (and their output names) to be selected alongside the top-k
    constants: Vec<(String, Expr)>,
}
impl<'a> TopKAggSelectedExpressions<'a> {
    fn new(join_clause: &'a JoinCSClause) -> Self {
        Self {
            join_clause,
            payload_cols: Vec::new(),
            payload_names: Vec::new(),
            ctid_names: Vec::new(),
            ctid_positions: Vec::new(),
            sort_exprs: Vec::new(),
            extra_sort_cols: Vec::new(),
            additional_aggs: Vec::new(),
            constants: Vec::new(),
        }
    }

    /// Take payload expressions. In DISTINCT mode, we rename them as "col_i". In non-DISTINCT, we
    /// skip any placeholder columns and use their incoming qualified name.
    fn with_payload_exprs(mut self, payload_exprs: Vec<Expr>) -> Result<Self> {
        let projection = self
            .join_clause
            .output_projection
            .as_ref()
            .expect("should always exist by now");

        // if has_distinct, we map to the expected col_i names, assuming `distinct_key_exprs` is in
        // projection order. Otherwise we just use the names the columns would have had originally
        // Skip any "placeholder" expressions that don't need to be considered now
        for (i, (expr, proj)) in payload_exprs.into_iter().zip(projection.iter()).enumerate() {
            // A window aggregate is an output of the aggregate node itself, so an
            // entry that reads one is left for the output projection to compute. The
            // payload carries the other columns it reads, under their own names.
            if reads_window_agg(&expr, self.join_clause) {
                let mut inputs: Vec<&Column> = expr
                    .column_refs()
                    .into_iter()
                    .filter(|column| !is_window_agg_column(column, self.join_clause))
                    .collect();
                inputs.sort(); // sort is necessary to make column order deterministic
                // With DISTINCT the payload is the distinct key. An entry that reads
                // window aggregates alone has the same value on every row and stays
                // out of it. Any other input would have to be part of the key while the
                // entry's own value is not known until after the aggregate. Planning
                // declines that shape today (a DISTINCT pathkey with a Var fails the
                // ORDER BY validation); the error keeps that explicit should it change.
                if self.join_clause.has_distinct
                    && let Some(column) = inputs.first()
                {
                    return plan_err!(
                        "DISTINCT over an expression combining a window aggregate with column {column} is not supported"
                    );
                }
                for column in inputs {
                    let name = QualifiedName(column.relation.clone(), column.name.clone());
                    if self.payload_names.iter().all(|n| *n != name) {
                        self.payload_cols.push(Expr::Column(column.clone()));
                        self.payload_names.push(name);
                    }
                }
                continue;
            }

            if self.join_clause.has_distinct {
                self.payload_cols.push(expr);
                self.payload_names
                    .push(QualifiedName(None, format!("col_{}", i + 1)));
            } else {
                // A placeholder for a heap-fetched column: the output projection recreates
                // it and never reads it from the frame, so it has no business in the payload.
                let is_placeholder = !matches!(proj, build::ChildProjection::Expression { .. })
                    && expr.column_refs().is_empty();
                if is_placeholder {
                    continue;
                }

                // in the non-distinct case, we must be sure we've only selected a given column once
                let name = QualifiedName::from(expr.qualified_name());
                if self.payload_names.iter().all(|n| *n != name) {
                    self.payload_cols.push(expr);
                    self.payload_names.push(name);
                }
            }
        }

        // A DISTINCT target list of window aggregate entries alone leaves no key. Every
        // row is then one group, which a constant key expresses.
        if self.join_clause.has_distinct && self.payload_cols.is_empty() {
            self.payload_cols.push(datafusion::logical_expr::lit(true));
            self.payload_names.push(QualifiedName(
                None,
                TOPK_DISTINCT_EMPTY_PAYLOAD_COL_NAME.to_string(),
            ));
        }

        Ok(self)
    }

    /// Take the ctid names, qualifying them according to the provided schema
    fn with_ctids(mut self, ctid_names: Vec<String>, df_schema: &DFSchema) -> Result<Self> {
        for unqualified_name in ctid_names {
            let name = QualifiedName::from_unqualified_name(&unqualified_name, df_schema)?;
            self.ctid_names.push(name);
        }
        Ok(self)
    }

    fn with_sort_exprs(mut self, sorts: Vec<SortExpr>) -> Self {
        self.sort_exprs = sorts;
        self
    }

    /// Take the (column name, expr) pair of each additional aggregate to compute alongside the topk
    fn with_additional_aggs(mut self, additional: Vec<(String, Expr)>) -> Self {
        self.additional_aggs = additional;
        self
    }

    /// Take the (column name, expr) pair of each constant to project alongside the results
    fn with_constants(mut self, constants: Vec<(String, Expr)>) -> Self {
        self.constants = constants;
        self
    }

    /// Dedupe the ctids, removing any that are already in the payload columns. We also register
    /// the ctid positions in the final select list accordingly.
    ///
    /// NOTE: must only be called during `finalize`
    fn dedupe_ctids(&mut self) {
        let mut old_ctids = Vec::new();
        std::mem::swap(&mut old_ctids, &mut self.ctid_names);

        let mut next_ctid_position = self.payload_names.len();
        for name in old_ctids {
            // See if this ctid has already been selected, and track the position in the upcoming SELECT
            // either way
            if let Some(pos) = self.payload_names.iter().position(|en| name == *en) {
                self.ctid_positions.push(pos);
            } else {
                self.ctid_names.push(name);
                self.ctid_positions.push(next_ctid_position);
                next_ctid_position += 1;
            }
        }
    }

    /// Replace `self.sort_exprs` with a "rebased" set, transforming the expressions such that all
    /// referenced columns are either in the payload, or added to `self.extra_sort_cols` with the
    /// `sort_j` alias.
    fn finalize_sort_exprs(&mut self) -> Result<()> {
        // the projected key expressions, along with the name we map them to
        let projected: HashMap<Expr, Expr> = self
            .payload_cols
            .iter()
            .zip(self.payload_names.iter())
            .map(|(expr, name)| (expr.clone(), name.as_col_expr()))
            .collect();

        let mut old_sort_exprs = Vec::new();
        std::mem::swap(&mut old_sort_exprs, &mut self.sort_exprs);
        // sort expressions, now targeting the actual column names they'll operate on
        self.sort_exprs = old_sort_exprs
            .into_iter()
            .map(|s| {
                let expr = s
                    .expr
                    .transform(|e| {
                        let Expr::Column(_) = &e else {
                            return Ok(Transformed::no(e));
                        };
                        if let Some(mapped) = projected.get(&e) {
                            return Ok(Transformed::yes(mapped.clone()));
                        }
                        if self.join_clause.has_distinct {
                            return internal_err!("ORDER BY column {e} is not a DISTINCT key");
                        }
                        let j = self.extra_sort_cols.len() + 1;
                        self.extra_sort_cols.push(e.alias(format!("sort_{j}")));
                        Ok(Transformed::yes(col(format!("sort_{j}"))))
                    })?
                    .data;
                Ok(SortExpr { expr, ..s })
            })
            .collect::<Result<_>>()?;

        Ok(())
    }

    /// Construct the finalized set of things we need to actually perform the topK aggregation.
    fn finalize(mut self) -> Result<FinalizedTopKAgg> {
        self.dedupe_ctids();
        self.finalize_sort_exprs()?;

        let mut select_list: Vec<Expr> = self
            .payload_cols
            .iter()
            .zip(self.payload_names.iter())
            .map(|(expr, name)| expr.clone().alias_qualified(name.0.clone(), &name.1))
            .collect();
        select_list.extend(self.ctid_names.iter().map(|n| n.as_col_expr()));
        select_list.extend(self.extra_sort_cols);

        // The additional aggregates read the join's own columns, so those ride along
        // beside the payload unless it already selects them under their own name.
        let mut additional_agg_inputs: Vec<&Column> = self
            .additional_aggs
            .iter()
            .flat_map(|(_, agg)| agg.column_refs())
            .collect();
        additional_agg_inputs.sort();
        additional_agg_inputs.dedup();
        for column in additional_agg_inputs {
            let name = QualifiedName(column.relation.clone(), column.name.clone());
            if self
                .payload_names
                .iter()
                .chain(self.ctid_names.iter())
                .all(|n| *n != name)
            {
                select_list.push(name.into_col_expr());
            }
        }

        let additional_agg_list: Vec<Expr> = self
            .additional_aggs
            .iter()
            .map(|(name, expr)| expr.clone().alias(name))
            .collect();

        let mut topk_payload_list: Vec<Expr> =
            self.payload_names.iter().map(|n| n.as_col_expr()).collect();
        topk_payload_list.extend(self.ctid_names.iter().map(|n| n.as_col_expr()));

        let mut name_restoration_list: Vec<Expr> = self
            .payload_names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                get_field(col(TOPK_AGG_ROWS_COL_NAME), format!("c{i}"))
                    .alias_qualified(name.0.clone(), &name.1)
            })
            .collect();
        let n = self.payload_names.len();
        name_restoration_list.extend(self.ctid_names.iter().enumerate().map(|(i, name)| {
            get_field(col(TOPK_AGG_ROWS_COL_NAME), format!("c{}", n + i))
                .alias_qualified(name.0.clone(), &name.1)
        }));
        name_restoration_list.extend(
            self.additional_aggs
                .iter()
                .map(|(name, _)| col(name.as_str())),
        );
        name_restoration_list.extend(
            self.constants
                .iter()
                .map(|(name, expr)| expr.clone().alias(name)),
        );

        Ok(FinalizedTopKAgg {
            select_list,
            topk_payload_list,
            name_restoration_list,
            rebased_sort_exprs: self.sort_exprs,
            ctid_positions: self.ctid_positions,
            additional_agg_list,
        })
    }
}

struct FinalizedTopKAgg {
    /// The columns we select before doing the aggregation
    select_list: Vec<Expr>,
    /// The payload to the topk udaf
    topk_payload_list: Vec<Expr>,
    /// The set of expressions to restore the column names after unnest.
    name_restoration_list: Vec<Expr>,
    /// The sort expressions to provide to the aggregate, rebased on the selected columns from
    /// `select_list`
    rebased_sort_exprs: Vec<SortExpr>,
    /// The positions of the ctid columns in `payload_list`
    ctid_positions: Vec<usize>,
    additional_agg_list: Vec<Expr>,
}

/// The Top-K (and the DISTINCT, when there is one) as a single aggregate over the
/// projection, returning its `LIMIT + OFFSET` rows in ORDER BY order. A parameterized
/// LIMIT or OFFSET leaves the aggregate's k unbound until execution binds it (see
/// `bind_topk_agg_fetch`).
///
/// DISTINCT and non-DISTINCT take the same path: the columns the aggregate must
/// carry are the output projection's expressions either way, which is what
/// `distinct_key_exprs` produces. DISTINCT projects them to `col_N`, while non-distinct retains
/// their original names.
///
/// The two differ in the aggregate's DISTINCT flag, which turns the
/// payload into the distinct key, and in what a sort key outside the projection
/// means: without DISTINCT it is carried as an extra `sort_j` input, with DISTINCT it
/// cannot occur (Postgres requires the ORDER BY to be in the select list).
///
/// Every window aggregate is one more aggregate in the same node. With no group key
/// it sees every input row, which is the `OVER ()` frame, and the unnest fans its one
/// value out to each kept row. The output projection entries that read one stay out
/// of the payload and are computed after it.
fn apply_topk_as_agg(
    df: DataFrame,
    join_clause: &JoinCSClause,
    output_columns: &[OutputColumnInfo],
    limit_offset: &LimitOffset,
) -> Result<(DataFrame, DistinctColMap)> {
    let Some((distinct_key_exprs, distinct_col_map)) = distinct_key_exprs(join_clause)? else {
        return internal_err!("Bug: Unable to build distinct key expressions for topk aggregate");
    };

    // Only relations whose heap tuples are fetched need a ctid carried through,
    let needed_ctids = relations_needing_ctid(output_columns);
    let ctid_names: Vec<_> = surviving_ctid_columns(df.schema(), join_clause.plan.sources().len())
        .filter(|(pos, _)| needed_ctids.contains(pos))
        .map(|(_, name)| name)
        .collect();

    let sort_exprs = build_sort_exprs(join_clause, &DistinctColMap::default())?;

    // The window aggregates read the join's own columns, so their inputs ride
    // along beside the payload; the Top-K payload leaves them out.
    let all_window_exprs = window_agg_aggregate_exprs(join_clause)?;

    let finalized = TopKAggSelectedExpressions::new(join_clause)
        .with_payload_exprs(distinct_key_exprs)?
        .with_ctids(ctid_names, df.schema())?
        .with_sort_exprs(sort_exprs)
        .with_additional_aggs(all_window_exprs.exprs)
        .with_constants(all_window_exprs.consts)
        .finalize()?;

    // The actual projected columns we'll need for the aggregate.
    let df = df.select(finalized.select_list)?;

    let topk_agg = topk_as_agg(
        &finalized.topk_payload_list,
        finalized.rebased_sort_exprs,
        limit_offset,
        &finalized.ctid_positions,
        join_clause.has_distinct,
    );
    let mut aggregates = vec![topk_agg.alias(TOPK_AGG_ROWS_COL_NAME)];
    aggregates.extend(finalized.additional_agg_list);
    let df = df.aggregate(vec![], aggregates)?;
    let df = df.unnest_columns(&[TOPK_AGG_ROWS_COL_NAME])?;
    let df = df.select(finalized.name_restoration_list)?;

    Ok((df, distinct_col_map))
}

/// True for a `window_agg_N` column. It is not in the frame the Top-K aggregate
/// reads: the window aggregate is an output of that aggregate node.
fn is_window_agg_column(column: &Column, join_clause: &JoinCSClause) -> bool {
    column.relation.is_none()
        && WindowAggColumn::try_from(column.name.as_str())
            .ok()
            .and_then(|window_column| join_clause.window_aggs.get(window_column.index()))
            .is_some()
}

fn reads_window_agg(expr: &Expr, join_clause: &JoinCSClause) -> bool {
    expr.column_refs()
        .into_iter()
        .any(|column| is_window_agg_column(column, join_clause))
}

/// Translate every clause in `custom_exprs` (a Postgres `List*`) into a
/// DataFusion `Expr` using the provided `PredicateTranslator`.
unsafe fn translate_custom_exprs(
    translator: &PredicateTranslator,
    custom_exprs: *mut pg_sys::List,
) -> Result<Vec<Expr>> {
    use pgrx::PgList;
    let mut translated = Vec::new();
    let expr_list = PgList::<pg_sys::Node>::from_pg(custom_exprs);
    for (i, expr_node) in expr_list.iter_ptr().enumerate() {
        let expr = translator.translate(expr_node).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "Failed to translate custom expression at index {}",
                i
            ))
        })?;
        translated.push(expr);
    }
    Ok(translated)
}

/// Relations whose heap tuples must be fetched after DataFusion finishes execution.
/// Only `OutputColumnInfo::Var` accesses attributes from the PostgreSQL heap; other
/// output columns (Score, Unnested, WindowAgg, Expression, Pruned) read directly from
/// the DataFusion `RecordBatch`.
fn relations_needing_ctid(output_columns: &[OutputColumnInfo]) -> crate::api::HashSet<usize> {
    output_columns
        .iter()
        .filter_map(|col| match col {
            OutputColumnInfo::Var { plan_position, .. } => Some(*plan_position),
            _ => None,
        })
        .collect()
}

/// Helper to yield `(plan_position, ctid_name)` pairs for ctid columns that survived schema pruning
/// (e.g., were not discarded by a Semi/Anti join).
fn surviving_ctid_columns<'a>(
    schema: &'a datafusion::common::DFSchema,
    num_sources: usize,
) -> impl Iterator<Item = (usize, String)> + 'a {
    (0..num_sources).filter_map(move |i| {
        let ctid_name = CtidColumn::new(i).to_string();
        if schema.field_with_unqualified_name(&ctid_name).is_ok() {
            Some((i, ctid_name))
        } else {
            None
        }
    })
}

/// The output projection as expressions: exactly one per projection entry, in
/// target-list order, plus the map the sort and output projection use to find
/// those entries by their `col_{i}` names afterwards. This is the DISTINCT key when
/// there is a DISTINCT, and the Top-K aggregate's payload whether or not there is
/// one; callers decide which. `None` when there is no output projection.
fn distinct_key_exprs(join_clause: &JoinCSClause) -> Result<Option<(Vec<Expr>, DistinctColMap)>> {
    let mut distinct_col_map: DistinctColMap = Default::default();

    let Some(projection) = &join_clause.output_projection else {
        return Ok(None);
    };

    let mut key_exprs: Vec<Expr> = Vec::new();

    for (i, proj) in projection.iter().enumerate() {
        let col_alias = format!("col_{}", i + 1);

        let (expr, map_key) = match proj {
            build::ChildProjection::Expression { pg_expr_string, .. } => {
                let e = unsafe { translate_child_projection_expr(pg_expr_string, join_clause)? };
                // Expressions don't participate in sort-step column mapping
                (e, None)
            }
            build::ChildProjection::WindowAgg { .. } => {
                let e = build_projection_expr(proj, join_clause);
                (e, None)
            }
            build::ChildProjection::Score { rti } => {
                let e = build_projection_expr(proj, join_clause);
                (e, Some(DistinctColEntry::Var(*rti, 0)))
            }
            build::ChildProjection::Column { rti, attno } => {
                let e = build_projection_expr(proj, join_clause);
                (e, Some(DistinctColEntry::Var(*rti, *attno)))
            }
            build::ChildProjection::IndexedExpression { rti, field_name } => {
                let e = build_projection_expr(proj, join_clause);
                (e, Some(DistinctColEntry::Field(*rti, field_name.clone())))
            }
            build::ChildProjection::Unnested { function_rti, .. } => {
                let e = build_projection_expr(proj, join_clause);
                (e, Some(DistinctColEntry::Var(function_rti.0, 1)))
            }
        };

        key_exprs.push(expr);

        if let Some(key) = map_key {
            match key {
                DistinctColEntry::Var(rti, attno) => {
                    distinct_col_map.vars.insert((rti, attno), col_alias);
                }
                DistinctColEntry::Field(rti, field_name) => {
                    distinct_col_map.fields.insert((rti, field_name), col_alias);
                }
            }
        }
    }

    Ok(Some((key_exprs, distinct_col_map)))
}

/// Apply a DISTINCT rewrite as `GROUP BY` over the distinct key, taking the MIN
/// of each ctid column as a stable representative. Returns the rewritten
/// `DataFrame` plus the populated [`DistinctColMap`] used by the sort and
/// projection stages to resolve column references against the new aliases.
///
/// When there is no DISTINCT to apply the input frame is returned unchanged
/// with an empty map.
fn apply_distinct_group_by(
    df: DataFrame,
    join_clause: &JoinCSClause,
    output_columns: &[OutputColumnInfo],
) -> Result<(DataFrame, DistinctColMap)> {
    if !join_clause.has_distinct {
        return Ok((df, DistinctColMap::default()));
    }
    let Some((key_exprs, distinct_col_map)) = distinct_key_exprs(join_clause)? else {
        return Ok((df, DistinctColMap::default()));
    };

    let group_exprs: Vec<Expr> = key_exprs
        .into_iter()
        .enumerate()
        .map(|(i, expr)| expr.alias(format!("col_{}", i + 1)))
        .collect();

    // Postgres needs the ctids to fetch the actual tuples after DataFusion
    // completes. Since GROUP BY collapses multiple rows into one, we use
    // min(ctid) to arbitrarily select one representative tuple for the group.
    //
    // Note that we must filter out any ctids that no longer exist in the schema
    // (e.g. discarded by SEMI/ANTI join) and any relations whose heap tuples
    // do not need to be fetched (no Vars in output_columns).
    let needed_ctids = relations_needing_ctid(output_columns);
    let agg_exprs: Vec<Expr> =
        surviving_ctid_columns(df.schema(), join_clause.plan.sources().len())
            .filter(|(pos, _)| needed_ctids.contains(pos))
            .map(|(_, ctid_name)| min(col(&ctid_name)).alias(&ctid_name))
            .collect();

    // As in the aggregate scan: bypass `DataFrame::aggregate` so DataFusion does
    // not append functionally-dependent columns to the group key. If unique
    // constraints or functional dependencies are present, an expansion here
    // would pull dependent columns (such as each source's ctid) into the group key,
    // every input row would land in its own group, and the DISTINCT would stop
    // collapsing anything — while `min(ctid)` quietly became an identity.
    let options = LogicalPlanBuilderOptions::new().with_add_implicit_group_by_exprs(false);
    let (state, plan) = df.into_parts();
    let aggregated = LogicalPlanBuilder::from(plan)
        .with_options(options)
        .aggregate(group_exprs, agg_exprs)?
        .build()?;
    let df = DataFrame::new(state, aggregated);
    Ok((df, distinct_col_map))
}

/// Resolve a column reference after the DISTINCT GROUP BY has rewritten every
/// projection into a `col_N` alias. Score lookups try the exact RTI first, and
/// fall back to iterating the map (rather than exact-match) because the parse-time
/// `rti` may not survive cross-table OR predicate handling.
fn resolve_distinct_col(
    distinct_col_map: &DistinctColMap,
    is_score: bool,
    rti: pg_sys::Index,
    attno: pg_sys::AttrNumber,
) -> Option<Expr> {
    if is_score {
        distinct_col_map
            .vars
            .get(&(rti, 0))
            .or_else(|| {
                distinct_col_map
                    .vars
                    .iter()
                    .find(|((_, a), _)| *a == 0)
                    .map(|(_, alias)| alias)
            })
            .map(|alias| col(alias.as_str()))
    } else {
        distinct_col_map
            .vars
            .get(&(rti, attno))
            .map(|alias| col(alias.as_str()))
    }
}

fn resolve_distinct_field(
    distinct_col_map: &DistinctColMap,
    rti: pg_sys::Index,
    field_name: &str,
) -> Option<Expr> {
    distinct_col_map
        .fields
        .get(&(rti, field_name.to_string()))
        .or_else(|| {
            let bare_name = field_name
                .split_once('.')
                .map(|(_, col)| col.trim_matches('"'))?;
            distinct_col_map.fields.get(&(rti, bare_name.to_string()))
        })
        .map(|alias| col(alias.as_str()))
}

/// Resolve a non-NullTest `OrderByFeature` to a DataFusion `Expr`.
fn resolve_orderby_feature(
    feature: &OrderByFeature,
    join_clause: &JoinCSClause,
    distinct_col_map: &DistinctColMap,
) -> Result<Expr> {
    match feature {
        OrderByFeature::Score { rti } => {
            if !distinct_col_map.is_empty() {
                resolve_distinct_col(distinct_col_map, true, *rti, 0).ok_or_else(|| {
                    DataFusionError::Plan(format!(
                        "JoinScan: could not resolve DISTINCT score column for RTI {rti}"
                    ))
                })
            } else {
                join_clause
                    .plan
                    .output_sources()
                    .iter()
                    .find(|s| s.scan_info.heap_rti == *rti)
                    .map(|source| make_source_score_col(source))
                    .ok_or_else(|| {
                        DataFusionError::Plan(format!(
                            "JoinScan: could not find source for score RTI {rti}"
                        ))
                    })
            }
        }
        OrderByFeature::ScoreSum { expr, .. } => {
            fn build_score_order_expr(
                expr: &crate::api::ScoreOrderExpr,
                join_clause: &JoinCSClause,
                distinct_col_map: &DistinctColMap,
            ) -> Result<Expr> {
                match expr {
                    crate::api::ScoreOrderExpr::Score { rti } => {
                        if !distinct_col_map.is_empty() {
                            resolve_distinct_col(distinct_col_map, true, *rti, 0).ok_or_else(|| {
                                DataFusionError::Plan(format!(
                                    "JoinScan: could not resolve DISTINCT score column for RTI {rti} in score sum"
                                ))
                            })
                        } else {
                            join_clause
                                .plan
                                .output_sources()
                                .iter()
                                .find(|s| s.scan_info.heap_rti == *rti)
                                .map(|source| make_source_score_col(source))
                                .ok_or_else(|| {
                                    DataFusionError::Plan(format!(
                                        "JoinScan: could not find source for score sum RTI {rti}"
                                    ))
                                })
                        }
                    }
                    crate::api::ScoreOrderExpr::Constant(c) => {
                        Ok(datafusion::prelude::lit(*c as f32))
                    }
                    crate::api::ScoreOrderExpr::Add(l, r) => {
                        Ok(build_score_order_expr(l, join_clause, distinct_col_map)?
                            + build_score_order_expr(r, join_clause, distinct_col_map)?)
                    }
                    crate::api::ScoreOrderExpr::Mul(l, r) => {
                        Ok(build_score_order_expr(l, join_clause, distinct_col_map)?
                            * build_score_order_expr(r, join_clause, distinct_col_map)?)
                    }
                }
            }
            build_score_order_expr(expr, join_clause, distinct_col_map)
        }
        OrderByFeature::Field { name, rti } => {
            if !distinct_col_map.is_empty() {
                resolve_distinct_field(distinct_col_map, *rti, name.as_ref()).ok_or_else(|| {
                    DataFusionError::Plan(format!(
                        "JoinScan: could not resolve DISTINCT field column for RTI {rti}, field '{name}'"
                    ))
                })
            } else {
                join_clause
                    .plan
                    .output_sources()
                    .iter()
                    .find(|s| s.contains_rti(*rti))
                    .map(|source| make_source_col(source, name.as_ref()))
                    .or_else(|| null_if_source_exists(join_clause, *rti))
                    .ok_or_else(|| {
                        DataFusionError::Plan(format!(
                            "JoinScan: could not find source for RTI {rti} when building sort expression for field '{name}'"
                        ))
                    })
            }
        }
        OrderByFeature::Var { rti, attno, .. } => {
            if !distinct_col_map.is_empty() {
                resolve_distinct_col(distinct_col_map, false, *rti, *attno).ok_or_else(|| {
                    DataFusionError::Plan(format!(
                        "JoinScan: could not resolve DISTINCT var column for RTI {rti}, attno {attno}"
                    ))
                })
            } else {
                resolve_var_or_pruned_null(join_clause, *rti, *attno).ok_or_else(|| {
                    DataFusionError::Plan(format!(
                        "JoinScan: could not resolve var column for RTI {rti}, attno {attno}"
                    ))
                })
            }
        }
        OrderByFeature::NullTest { .. } => {
            unreachable!("NullTest is handled by apply_sort directly")
        }
        OrderByFeature::VectorDistance { rti, .. } => join_clause
            .plan
            .output_sources()
            .iter()
            .find(|s| s.scan_info.heap_rti == *rti)
            .map(|source| make_source_vector_score_col(source))
            .ok_or_else(|| {
                DataFusionError::Plan(format!(
                    "JoinScan: could not find source for vector ORDER BY RTI {rti}"
                ))
            }),
    }
}

/// Compute every extracted SQL window aggregate as a `window_agg_N` column.
/// Driven by `join_clause.window_aggs` rather than the output projection:
/// an aggregate embedded in an expression has no `ChildProjection::WindowAgg`
/// entry — only a sentinel Var referencing the column by name.
fn apply_sql_window_functions(mut df: DataFrame, join_clause: &JoinCSClause) -> Result<DataFrame> {
    let mut window_exprs: Vec<Expr> = Vec::new();
    // Materialize only canonical entries: duplicates share the canonical
    // column, and identical window expressions in one Window node trip
    // DataFusion's CSE (see WindowAggList::canonical_index).
    for (index, info) in join_clause
        .window_aggs
        .iter_indexed()
        .filter(|(index, _)| join_clause.window_aggs.canonical_index(*index) == *index)
    {
        let WindowAggDef::Sql(sql) = &info.agg_def else {
            continue;
        };
        let mut expr = window_expr(sql, join_clause)?;
        expr = maybe_apply_filter_to_expr(expr, info.filter.as_ref(), &join_clause.plan)?;
        if matches!(expr, Expr::WindowFunction(_)) {
            window_exprs.push(expr.alias(index.as_col_name()));
        } else {
            // A plan-time constant (the aggregate of a pruned argument
            // column): a Window node cannot carry non-window expressions,
            // so add it as a plain column instead.
            df = df.with_column(&index.as_col_name(), expr)?;
        }
    }

    if window_exprs.is_empty() {
        return Ok(df);
    }
    df.window(window_exprs)
}

fn maybe_apply_filter_to_expr(
    expr: Expr,
    filter: Option<&FilterExpr>,
    plan: &RelNode,
) -> Result<Expr> {
    let Some(f) = filter else {
        return Ok(expr);
    };
    let filter = f
        .to_datafusion(&FilterExprExecContext {
            targetlist: None,
            plan: Some(plan),
        })
        .ok_or(DataFusionError::Internal(
            "couldn't convert window function predicate to a datafusion predicate".to_string(),
        ))?;
    let expr = match expr {
        Expr::AggregateFunction(_) => expr.filter(filter).build()?,
        Expr::WindowFunction(mut wf) => {
            wf.params.filter = Some(Box::new(filter));
            Expr::WindowFunction(wf)
        }
        // the only other non-aggregate shape we expect is the constant shape from
        // `lower_sql_window_agg`.
        Expr::Literal(l, m) => Expr::Literal(l, m),
        other => {
            return internal_err!(
                "Found unexpected expression shape {other:?} when applying filter"
            );
        }
    };
    Ok(expr)
}

/// The extracted window aggregates, each paired with its `window_agg_N` column
/// name.
struct SeparatedWindowAggExprs {
    /// Aggregates over the join result; they join the Top-K aggregate node.
    exprs: Vec<(String, Expr)>,
    /// Plan-time constants (the aggregate of a pruned argument column); an
    /// aggregate node cannot carry them, so they are projected after it.
    consts: Vec<(String, Expr)>,
}

/// Every extracted window aggregate as `(window_agg_N, expression)`. Driven by
/// `join_clause.window_aggs` rather than the output projection: an aggregate
/// embedded in an expression has no `ChildProjection::WindowAgg` entry, only a
/// sentinel Var referencing the column by name. Only canonical entries are
/// materialized; duplicates resolve to the canonical column
/// (see `WindowAggList::canonical_index`).
fn window_agg_aggregate_exprs(join_clause: &JoinCSClause) -> Result<SeparatedWindowAggExprs> {
    let mut exprs = Vec::new();
    let mut consts = Vec::new();
    for (index, info) in join_clause.window_aggs.iter_indexed() {
        // only keep canonical definitions
        if join_clause.window_aggs.canonical_index(index) != index {
            continue;
        }
        let mut e = match &info.agg_def {
            WindowAggDef::Sql(sql) => aggregate_expr(sql, join_clause)?,
            WindowAggDef::PdbAgg(request) => pdb_agg(request, &join_clause.plan)?,
        };
        e = maybe_apply_filter_to_expr(e, info.filter.as_ref(), &join_clause.plan)?;
        match unalias(e.clone()) {
            Expr::AggregateFunction(_) => exprs.push((index.as_col_name(), e)),
            Expr::Literal(_, _) => consts.push((index.as_col_name(), e)),
            _ => {
                return internal_err!("Found invalid expression type {e:?} for a window aggregate");
            }
        }
    }
    Ok(SeparatedWindowAggExprs { exprs, consts })
}

/// What a [`SqlWindowAggDef`] lowers to.
enum LoweredSqlWindowAgg {
    /// The aggregate function and its arguments; the caller runs it as a plain
    /// aggregate or wraps it in a window function.
    Call(Arc<AggregateUDF>, Vec<Expr>),
    /// The aggregate of a pruned argument column, known without running it.
    Constant(Expr),
}

/// Lower a SQL window aggregate to its UDAF and arguments, or to a plan-time
/// constant when the argument column was pruned from the join output.
fn lower_sql_window_agg(
    info: &SqlWindowAggDef,
    join_clause: &JoinCSClause,
) -> Result<LoweredSqlWindowAgg> {
    let col_expr = match info.col_info() {
        Some(ci) => match resolve_var_to_df_col(join_clause, ci.rti, ci.attno) {
            Some(ce) => Some(ce),
            None => {
                // The argument's relation participates in the join but was
                // pruned from the output (e.g. the inner side of an Anti
                // Join): its values are identically NULL in every output
                // row, so the aggregate is a plan-time constant — 0 for
                // COUNT, NULL otherwise. This is the window-input analogue
                // of the `null_if_source_exists` fallback every other
                // pruned-column consumer applies.
                if null_if_source_exists(join_clause, ci.rti).is_some() {
                    return Ok(LoweredSqlWindowAgg::Constant(match info.agg_type() {
                        SupportedWindowAggType::Count => datafusion::logical_expr::lit(0_i64),
                        _ => datafusion::logical_expr::lit(datafusion::common::ScalarValue::Null),
                    }));
                }
                return Err(internal_datafusion_err!(
                    "Failed to map column to fast field and column expr. rti: {}, attno: {}",
                    ci.rti,
                    ci.attno
                ));
            }
        },
        None => None,
    };
    let numeric_field = numeric_window_field(info.agg_type(), info.arg_field_type())?;
    let (udaf, args) = info.agg_type().udaf_with_args(col_expr, numeric_field)?;
    Ok(LoweredSqlWindowAgg::Call(udaf, args))
}

/// The aggregate as a window function, for the Window-node fallback.
fn window_expr(info: &SqlWindowAggDef, join_clause: &JoinCSClause) -> Result<Expr> {
    Ok(match lower_sql_window_agg(info, join_clause)? {
        LoweredSqlWindowAgg::Constant(expr) => expr,
        LoweredSqlWindowAgg::Call(udaf, args) => Expr::from(WindowFunction::new(
            WindowFunctionDefinition::AggregateUDF(udaf),
            args,
        )),
    })
}

/// The aggregate as a plain aggregate function, for the Top-K aggregate node.
fn aggregate_expr(info: &SqlWindowAggDef, join_clause: &JoinCSClause) -> Result<Expr> {
    Ok(match lower_sql_window_agg(info, join_clause)? {
        LoweredSqlWindowAgg::Constant(expr) => expr,
        LoweredSqlWindowAgg::Call(udaf, args) => udaf.call(args),
    })
}

/// Determines if the field for this aggregate is a numeric and is supported for pushing
/// down this aggregate.
///
/// Returns:
/// - `Ok(None)` if the aggregate has no field requirements or this field is not numeric.
/// - `Ok(Some(_))` if the field is a supported numeric field
/// - `Err(_)` if the field is an unsupported numeric
pub fn numeric_window_field(
    agg_type: SupportedWindowAggType,
    field_type: Option<&SearchFieldType>,
) -> Result<Option<&SearchFieldType>> {
    match (agg_type, field_type) {
        (SupportedWindowAggType::Count | SupportedWindowAggType::CountStar, _) => Ok(None),
        (_, Some(ft)) => {
            let field_type = if ft.is_numeric() {
                ft
            } else {
                return Ok(None);
            };

            if field_type.numeric_scale().is_none() {
                return Err(DataFusionError::Plan(
                    "Non-count window aggregation on an unbounded NUMERIC column is not supported; declare a \
                     precision and scale to enable aggregate pushdown".to_string(),
                ));
            }

            Ok(Some(ft))
        }
        _ => Ok(None),
    }
}

/// Apply the join clause's `ORDER BY` to the data frame, choosing column
/// references from `distinct_col_map` when DISTINCT is active and from the
/// per-source resolution paths otherwise.
fn apply_sort(
    df: DataFrame,
    join_clause: &JoinCSClause,
    distinct_col_map: &DistinctColMap,
) -> Result<DataFrame> {
    if join_clause.order_by.is_empty() {
        return Ok(df);
    }

    let sort_exprs = build_sort_exprs(join_clause, distinct_col_map)?;
    // When LIMIT/OFFSET is parameterized, `df.limit(...)` is deferred until execution
    // (`bind_runtime_limit_offset`). Seed `Sort.fetch` with the planning estimate so
    // logical barrier/reduction rules (`VisibilityFilterOptimizerRule`,
    // `LateMaterializationRule`) and unbound `EXPLAIN (GENERIC_PLAN)` (`RankJoinRule`)
    // see a Top-K `Sort`; `bind_runtime_limit_offset` replaces `Sort.fetch` with the
    // resolved `skip + fetch` whenever parameter values are bound (`EXPLAIN EXECUTE` and
    // execution).
    let parameterized_fetch = join_clause
        .limit_offset
        .as_ref()
        .filter(|lo| lo.has_any_param())
        .map(|lo| (lo.planning_estimate().max(0.0) as usize).max(1));
    let (state, plan) = df.into_parts();
    let sorted = LogicalPlanBuilder::from(plan)
        .sort_with_limit(sort_exprs, parameterized_fetch)?
        .build()?;
    Ok(DataFrame::new(state, sorted))
}

fn build_sort_exprs(
    join_clause: &JoinCSClause,
    distinct_col_map: &DistinctColMap,
) -> Result<Vec<SortExpr>> {
    if join_clause.order_by.is_empty() {
        return Ok(Vec::new());
    }

    let mut sort_exprs = Vec::new();
    for info in &join_clause.order_by {
        let expr = match &info.feature {
            OrderByFeature::NullTest {
                inner,
                nulltesttype,
            } => {
                let inner_expr = resolve_orderby_feature(inner, join_clause, distinct_col_map)?;
                match nulltesttype {
                    NullTestKind::IsNull => inner_expr.is_null(),
                    NullTestKind::IsNotNull => inner_expr.is_not_null(),
                }
            }
            other => resolve_orderby_feature(other, join_clause, distinct_col_map)?,
        };

        if info.is_vector_distance() {
            // Vector similarity scores produced by `SearchIndexReader::search_top_k_in_segments`
            // are higher for closer vectors (smaller distance), so ascending vector distance
            // corresponds to descending similarity score (`DESC NULLS LAST`).
            sort_exprs.push(expr.sort(false, false));
        } else {
            sort_exprs.push(expr.sort(info.direction.is_asc(), info.direction.is_nulls_first()));
        }
    }

    Ok(sort_exprs)
}

/// Build the final SELECT list. When `output_projection` is set, every
/// projected column is aliased to `col_{i+1}` (the convention the result
/// builder expects), and CTID columns for sources whose heap tuples must be
/// fetched are carried forward. Without an `output_projection`, the entire
/// schema is selected as-is.
fn apply_output_projection(
    df: DataFrame,
    join_clause: &JoinCSClause,
    distinct_col_map: &DistinctColMap,
    plan_sources: &[&JoinSource],
    output_columns: &[OutputColumnInfo],
    path_taken: PathTaken,
) -> Result<DataFrame> {
    let mut final_cols = Vec::new();
    if let Some(projection) = &join_clause.output_projection {
        for (i, proj) in projection.iter().enumerate() {
            let col_alias = format!("col_{}", i + 1);
            let expr = if join_clause.has_distinct {
                match proj {
                    build::ChildProjection::Expression { .. }
                    | build::ChildProjection::WindowAgg { .. } => {
                        let e = match proj {
                            build::ChildProjection::Expression { pg_expr_string, .. } => unsafe {
                                translate_child_projection_expr(pg_expr_string, join_clause)?
                            },
                            _ => build_projection_expr(proj, join_clause),
                        };
                        // If the topk-as-agg path was taken, window aggs were evaluated alongside
                        // topk. However, if this expression takes a window agg as input, it'll
                        // still need to be evaluated here
                        match path_taken {
                            PathTaken::TopKAsAgg if reads_window_agg(&e, join_clause) => e,
                            _ => col(&col_alias),
                        }
                    }
                    build::ChildProjection::Score { rti } => {
                        resolve_distinct_col(distinct_col_map, true, *rti, 0)
                            .unwrap_or_else(|| col(&col_alias))
                    }
                    build::ChildProjection::Column { rti, attno } => {
                        resolve_distinct_col(distinct_col_map, false, *rti, *attno)
                            .unwrap_or_else(|| col(&col_alias))
                    }
                    build::ChildProjection::IndexedExpression { rti, field_name } => {
                        resolve_distinct_field(distinct_col_map, *rti, field_name)
                            .unwrap_or_else(|| col(&col_alias))
                    }
                    build::ChildProjection::Unnested { function_rti, .. } => {
                        resolve_distinct_col(distinct_col_map, false, function_rti.0, 1)
                            .unwrap_or_else(|| col(&col_alias))
                    }
                }
            } else {
                match proj {
                    build::ChildProjection::Expression { pg_expr_string, .. } => {
                        let e = unsafe {
                            translate_child_projection_expr(pg_expr_string, join_clause)?
                        };
                        // If the topk-as-agg path was taken, any expression that doesn't read a
                        // window agg output has already been evaluated.
                        match path_taken {
                            PathTaken::TopKAsAgg if !reads_window_agg(&e, join_clause) => {
                                let name = QualifiedName::from(e.qualified_name());
                                name.into_col_expr()
                            }
                            _ => e,
                        }
                    }
                    _ => build_projection_expr(proj, join_clause),
                }
            };
            final_cols.push(expr.alias(col_alias));
        }

        // Carry forward CTID columns only for sources whose heap tuples must be fetched.
        let needed_ctids = relations_needing_ctid(output_columns);
        for (plan_position, ctid_name) in surviving_ctid_columns(df.schema(), plan_sources.len()) {
            if needed_ctids.contains(&plan_position) {
                final_cols.push(col(&ctid_name));
            }
        }
    } else {
        for field in df.schema().fields() {
            final_cols.push(col(field.name()));
        }
    }
    df.select(final_cols)
}

/// Builds a DataFusion projection expression for a given child projection info.
///
/// This maps a `ChildProjection` (referencing an RTI and attribute number) to a DataFusion
/// column expression, taking into account aliases and special columns like scores.
fn build_projection_expr(
    proj: &crate::postgres::customscan::joinscan::build::ChildProjection,
    join_clause: &JoinCSClause,
) -> Expr {
    use crate::postgres::customscan::joinscan::build::ChildProjection;

    let plan_sources = join_clause.plan.output_sources();
    match proj {
        ChildProjection::Score { rti } => {
            for source in plan_sources.iter() {
                if source.contains_rti(*rti) {
                    return make_source_score_col(source);
                }
            }
        }
        ChildProjection::WindowAgg { agg_index } => {
            let canonical = join_clause.window_aggs.canonical_index(*agg_index);
            return col(canonical.as_col_name());
        }
        ChildProjection::Column { rti, attno } => {
            if let Some(expr) = resolve_var_to_df_col(join_clause, *rti, *attno) {
                return expr;
            }
        }
        ChildProjection::IndexedExpression { rti, field_name } => {
            if let Some(source) = plan_sources.iter().find(|s| s.contains_rti(*rti)) {
                return make_source_col(source, field_name);
            }
        }
        ChildProjection::Unnested {
            source_rti,
            field_name,
            ..
        } => {
            if let Some(source) = join_clause
                .plan
                .sources()
                .iter()
                .find(|s| s.contains_rti(source_rti.0))
            {
                let alias = RelationAlias::new(source.scan_info.alias.as_deref())
                    .execution(source.plan_position);
                return datafusion::logical_expr::col(format!("{}_{}", alias, field_name));
            }
        }
        ChildProjection::Expression { .. } => {
            unreachable!(
                "Expression projections are handled in apply_output_projection / apply_distinct"
            );
        }
    }
    datafusion::logical_expr::lit(datafusion::common::ScalarValue::Null)
}

/// Builds a DataFusion `DataFrame` for a given join source.
///
/// If the source is a base relation, it registers a `PgSearchTableProvider` and
/// selects the required fields, aliasing CTID and Score columns as needed.
/// If the source is another join, it recursively calls `build_clause_df`.
fn build_source_df<'a>(
    ctx: &'a SessionContext,
    source: &'a JoinSource,
    plan_position: usize,
    join_clause: &'a JoinCSClause,
    is_parallel: bool,
) -> LocalBoxFuture<'a, Result<DataFrame>> {
    async move {
        let scan_info = source.scan_info.clone();
        let alias = RelationAlias::new(source.scan_info.alias.as_deref()).execution(plan_position);
        let fields: Vec<WhichFastField> = source
            .scan_info
            .fields
            .iter()
            .map(|f| f.field.clone())
            .collect();

        /// Insert an ORDER BY field name into `required_early`, plus — when
        /// the same heap attno is registered under a different name — the
        /// registered name too.
        ///
        /// This matters when a column is indexed twice (once aliased, once
        /// as an unaliased expression): the ORDER BY feature carries the
        /// expression name (e.g. "company_name"), but the attno's
        /// schema-registered name may be the alias
        /// (e.g. "company_name_words"). Without also marking the registered
        /// name required-early, the table provider may defer the
        /// alias-named output that downstream DataFusion plans expect
        /// (#4850).
        fn insert_field_name_required_early(
            source: &JoinSource,
            name: &str,
            required_early: &mut crate::api::HashSet<String>,
        ) {
            required_early.insert(name.to_string());
            let context = source.to_source_context();
            let attno = context.get_attno_by_name(name);
            if let Some(attno) = attno
                && let Some(registered) = source.column_name(attno)
                && registered != name
            {
                required_early.insert(registered);
            }
        }

        let mut required_early: crate::api::HashSet<String> = Default::default();
        for jk in join_clause.plan.join_keys() {
            if source.contains_rti(jk.outer_rti)
                && let Some(col) = source.column_name(jk.outer_attno)
            {
                required_early.insert(col);
            }
            if source.contains_rti(jk.inner_rti)
                && let Some(col) = source.column_name(jk.inner_attno)
            {
                required_early.insert(col);
            }
        }
        // Columns referenced by `JoinNode.filter` (e.g. a disjunctive Semi/Anti
        // `PgExpression`) must also be materialized eagerly — the filter is
        // evaluated per row pair before the join emits anything.
        for (rti, attno) in join_clause.plan.filter_input_vars() {
            if source.contains_rti(rti)
                && let Some(col) = source.column_name(attno)
            {
                required_early.insert(col);
            }
        }

        // Both MPP and PG-parallel hash join need the canonical-segment-id
        // replication so every worker sees the full build side. The MPP
        // per-source claim counter goes on top of that and PG-parallel doesn't
        // want it.
        let source_idx = if is_parallel && crate::postgres::customscan::mpp::glue::mpp_is_active() {
            Some(plan_position)
        } else {
            None
        };
        let mut provider =
            PgSearchTableProvider::new(scan_info.clone(), fields.clone(), source_idx);
        if let crate::scan::ScanMode::Tagged { local_queries, .. } = &source.scan_info.mode {
            for tq in local_queries {
                provider.add_match_tag_column(&tq.tag_name);
            }
        }

        // When DISTINCT is present, indexed expression projections and ORDER BY must be
        // available early for DataFusion's AggregateExec and SortExec. Plain DISTINCT columns
        // remain deferred, as DataFusion's LateMaterializationRule anchors a decode below
        // the AggregateExec (after the join).
        if join_clause.has_distinct {
            if let Some(projections) = &join_clause.output_projection {
                for proj in projections {
                    if let build::ChildProjection::IndexedExpression { rti, field_name } = proj
                        && source.contains_rti(*rti)
                    {
                        insert_field_name_required_early(
                            source,
                            field_name.as_ref(),
                            &mut required_early,
                        );
                    }
                }
            }
            for info in &join_clause.order_by {
                match &info.feature {
                    OrderByFeature::Field { name, rti } => {
                        if source.contains_rti(*rti) {
                            insert_field_name_required_early(
                                source,
                                name.as_ref(),
                                &mut required_early,
                            );
                        }
                    }
                    OrderByFeature::Var { rti, attno, .. } => {
                        // TODO: PostgreSQL includes every SELECT DISTINCT column in
                        // `distinct_pathkeys` (which populates `join_clause.order_by`), so
                        // inserting `OrderByFeature::Var` here forces plain DISTINCT columns
                        // to be decoded eagerly in the scan. Relaxing this would allow
                        // extending `DeferredAggregateRule` and `FusedTopK`'s segmented mode
                        // to keep DISTINCT columns deferred through the join.
                        // Only insert columns belonging to THIS source
                        if source.contains_rti(*rti)
                            && let Some(col_name) = source.column_name(*attno)
                        {
                            required_early.insert(col_name);
                        }
                    }
                    OrderByFeature::Score { .. }
                    | OrderByFeature::ScoreSum { .. }
                    | OrderByFeature::VectorDistance { .. } => {}
                    OrderByFeature::NullTest { inner, .. } => match inner.as_ref() {
                        OrderByFeature::Field { name, rti } if source.contains_rti(*rti) => {
                            insert_field_name_required_early(
                                source,
                                name.as_ref(),
                                &mut required_early,
                            );
                        }
                        OrderByFeature::Var { rti, attno, .. } if source.contains_rti(*rti) => {
                            if let Some(col_name) = source.column_name(*attno) {
                                required_early.insert(col_name);
                            }
                        }
                        _ => {}
                    },
                }
            }
        }

        let display_alias =
            RelationAlias::new(source.scan_info.alias.as_deref()).display(plan_position);

        provider.set_score_alias(&ScoreColumn::new(&display_alias).to_string());
        provider.set_vector_score_alias(&VectorScoreColumn::new(&display_alias).to_string());
        provider.configure_deferred_outputs(
            &required_early,
            VisibilityMode::Deferred { plan_position },
        );

        let mut df = register_source_table(ctx, alias.as_str(), provider).await?;

        // Select fields AND ensure CTID is aliased uniquely
        let mut exprs = Vec::new();
        for df_field in df.schema().fields().iter() {
            let name = df_field.name();
            // NOTE: Matching on WhichFastField::Ctid specifically will fail if
            // the field list order doesn't match the DataFrame schema field order.
            let expr = match fields.iter().find(|w| w.name() == *name) {
                Some(WhichFastField::Ctid) => {
                    make_col(alias.as_str(), name).alias(CtidColumn::new(plan_position).to_string())
                }
                _ => make_col(alias.as_str(), name),
            };

            exprs.push(expr);
        }
        df = df.select(exprs)?;

        Ok(df)
    }
    .boxed_local()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::customscan::joinscan::privdat::OutputColumnInfo;

    #[test]
    fn test_relations_needing_ctid() {
        let output_cols = vec![
            OutputColumnInfo::Var {
                plan_position: 0,
                rti: 1,
                original_attno: 1,
            },
            OutputColumnInfo::Score {
                plan_position: 1,
                rti: 2,
            },
            OutputColumnInfo::Pruned,
            OutputColumnInfo::Expression,
            OutputColumnInfo::Var {
                plan_position: 0,
                rti: 1,
                original_attno: 2,
            },
        ];

        let needing = relations_needing_ctid(&output_cols);
        assert!(needing.contains(&0));
        assert!(!needing.contains(&1));
        assert_eq!(needing.len(), 1);
    }
}
