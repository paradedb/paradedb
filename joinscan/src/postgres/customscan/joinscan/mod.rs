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
#![allow(
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    unsafe_op_in_unsafe_fn
)]

//! JoinScan: Custom scan operator for optimizing joins with BM25 full-text search.
//!
//! JoinScan intercepts PostgreSQL join operations and executes them using Tantivy's
//! search capabilities combined with a join algorithm, providing significant
//! performance improvements for queries that combine full-text search with joins.
//!
//! # Activation Conditions
//!
//! JoinScan is proposed by the planner when **all** of the following conditions are met.
//! These restrictions ensure that we can execute the join efficiently using Tantivy's
//! columnar storage (fast fields) and minimize expensive heap access.
//!
//! The core strategy is **late materialization**:
//! 1. Execute the search and join using ONLY the index (fast fields).
//! 2. Apply sorting and limits on the joined index data.
//! 3. Only access the PostgreSQL heap (materialize) for the final result rows (Top K).
//!
//! This strategy requires that all data needed for the join, filter, and sort phases
//! resides in fast fields, and that the result set size is small enough (via LIMIT)
//! that the random heap access cost doesn't outweigh the join benefit.
//!
//! 1. **GUC enabled**: `paradedb.enable_join_custom_scan = on` (default: on)
//!
//! 2. **Join type**: INNER, LEFT, RIGHT, FULL, SEMI, and ANTI joins are supported
//!
//! 3. **LIMIT clause**: Query must have a LIMIT clause
//!    - This ensures we only pay the cost of "late materialization" (random heap access)
//!      for a small number of rows. Without LIMIT, scanning the entire index and fetching
//!      all rows from the heap is often slower than PostgreSQL's native execution.
//!    - A subquery, CTE or `UNION` branch needs its own LIMIT. The exceptions are an
//!      `EXISTS` subquery, and a subquery that PostgreSQL plans for the row count of a
//!      constant outer LIMIT.
//!    - Future work will allow no-limit joins when both sides have search predicates.
//!
//! 4. **Search predicate**: At least one side must have:
//!    - A ParadeDB index on the table
//!    - A `@@@` search predicate in the WHERE clause
//!
//! 5. **Multi-level Joins**: JoinScan supports multi-level joins (e.g., `(A JOIN B) JOIN C`).
//!    It achieves this by reconstructing the join tree from PostgreSQL's plan or parse tree.
//!
//! 6. **Fast-field columns**: All columns used in the join must be fast fields in their
//!    respective ParadeDB indexes. This allows the join to be executed entirely within the index:
//!    - Equi-join keys (e.g., `a.id = b.id`) must be fast fields for join execution
//!    - Multi-table predicates (e.g., `a.price > b.min_price`) must reference fast fields
//!    - ORDER BY expressions must be fast-field columns, indexed expressions, `pdb.score()` /
//!      sums of `pdb.score()`, or ascending vector distance expressions (`<->`, `<=>`, `<#>`)
//!      with a `LIMIT` on the preserved side of `INNER` / `SEMI` equi-joins
//!    - If any required column is not a fast field, we would need to access the heap
//!      during the join, breaking the late materialization strategy.
//!
//! 7. **Equi-join or filter conditions**: Joins must have either equi-join keys or
//!    translatable filter conditions that can be evaluated in DataFusion.
//!
//! # Example Queries
//!
//! ```sql
//! -- JoinScan IS proposed (has LIMIT, has @@@ predicate)
//! SELECT p.name, s.name
//! FROM products p
//! JOIN suppliers s ON p.supplier_id = s.id
//! WHERE p.description @@@ 'wireless'
//! LIMIT 10;
//!
//! -- JoinScan IS proposed for outer joins
//! SELECT p.name, s.name
//! FROM products p
//! LEFT JOIN suppliers s ON p.supplier_id = s.id
//! WHERE p.description @@@ 'wireless'
//! LIMIT 10;
//!
//! -- JoinScan is NOT proposed (no LIMIT)
//! SELECT p.name, s.name
//! FROM products p
//! JOIN suppliers s ON p.supplier_id = s.id
//! WHERE p.description @@@ 'wireless';
//!
//! -- JoinScan IS proposed if price/min_price are fast fields in ParadeDB indexes
//! SELECT p.name, s.name
//! FROM products p
//! JOIN suppliers s ON p.supplier_id = s.id
//! WHERE p.description @@@ 'wireless' AND p.price > s.min_price
//! LIMIT 10;
//!
//! -- JoinScan is NOT proposed if price is NOT a fast field
//! -- (falls back to PostgreSQL's native join)
//! ```
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────┐     ┌──────────────────┐     ┌─────────────────────┐
//! │   PostgreSQL    │     │    JoinScan      │     │     DataFusion      │
//! │   Planner       │────▶│   Custom Scan    │────▶│   Execution Plan    │
//! │ (UPPERREL_FINAL)│     │   (planning +    │     │                     │
//! │                 │     │    execution)    │     │                     │
//! └─────────────────┘     └──────────────────┘     └─────────────────────┘
//!                                                             │
//!                                                             ▼
//!                                                  ┌─────────────────────┐
//!                                                  │      Tantivy        │
//!                                                  │    (Scan + Search)  │
//!                                                  └─────────────────────┘
//! ```
//!
//! ## Execution Strategy
//!
//! 1. **Planning**: During PostgreSQL planning, `JoinScan` hooks into `create_upper_paths_hook`
//!    at `UPPERREL_FINAL`. It identifies potential search joins, extracts predicates,
//!    evaluates DISTINCT / ORDER BY / LIMIT, and builds a `JoinCSClause`.
//! 2. **Execution**: A DataFusion logical plan is constructed from the `JoinCSClause`.
//!    This plan defines the join, filters, sorts, and limits.
//! 3. **DataFusion**: The plan is executed by DataFusion, which chooses the best join algorithm.
//!    - Scans results from Tantivy for all relations, filtering by search predicates where applicable.
//! 4. **Result**: Joined tuples are returned to PostgreSQL via the Custom Scan interface.
//!
//! # Submodules
//!
//! - [`build`]: Data structures for planning serialization.
//! - [`planning`]: Cost estimation, condition extraction, field collection, pathkey handling.
//! - [`predicate`]: Transform PostgreSQL expressions to evaluable expression trees.
//! - [`scan_state`]: Execution state and DataFusion plan building.
//! - `translator`: Maps PostgreSQL expressions/columns to DataFusion expressions.
//! - [`privdat`]: Private data serialization between planning and execution.
//! - `explain`: EXPLAIN output formatting.

pub mod build;
pub mod planning;
pub mod predicate;
pub mod privdat;
pub mod scan_state;
pub(crate) mod vector_explain;
pub mod window_func;

use self::build::{FunctionRti, JoinCSClause, PlannerRootId, RelNode, RelationAlias};
use self::planning::{
    collect_join_sources_base_rel, collect_required_fields, ensure_score_bubbling, extract_orderby,
    get_score_func_rti, pathkey_uses_scores_from_source, rewrite_and_validate_join_keys,
    validate_order_by,
};
use self::privdat::{LogicalPlanMode, PrivateData};
use self::window_func::{
    SupportedWindowAggType, WindowAggDef, extract_window_agg, is_supported_window_agg_node,
};
use crate::postgres::customscan::datafusion::explain::{
    explain_physical_plan, format_join_level_expr, get_plan_with_merged_metrics,
};
use crate::postgres::customscan::datafusion::memory::report_execution_error;
use crate::postgres::node::NodeExt;
pub use ::scan::postgres::customscan::joinscan::{
    CtidColumn, ScoreColumn, VectorScoreColumn, range_partitioning_rule, visibility_filter,
};

use self::scan_state::{
    JoinScanState, build_joinscan_logical_plan, build_physical_plan, build_task_context,
    create_datafusion_session_context, create_serial_execution_context, numeric_window_field,
};
use crate::api::{HashSet, OrderByFeature, QueryVector};
use crate::index::mvcc::{MvccSatisfies, SegmentView};
use crate::index::reader::index::SearchIndexManifest;
use crate::postgres::customscan::basescan::projections::window_agg::uuid_bytes_window_field;
use crate::postgres::customscan::builders::custom_path::{CustomPathBuilder, Flags};
use crate::postgres::customscan::builders::custom_scan::CustomScanBuilder;
use crate::postgres::customscan::builders::custom_state::{
    CustomScanStateBuilder, CustomScanStateWrapper,
};
use crate::postgres::customscan::explain_score_funcoid;
use crate::postgres::customscan::explainer::Explainer;
use crate::postgres::customscan::expr_eval::PreparedPgExpr;
use crate::postgres::customscan::joinscan::planning::{
    distinct_collations_are_deterministic, distinct_columns_are_fast_fields,
};
use crate::postgres::customscan::limit_offset::LimitOffset;
use crate::postgres::customscan::mpp::glue::{
    MppBudget, MppLifecycle, MppTeardown, debug_parallel_query_is_regress,
    mpp_plan_has_data_parallelism, shutdown_mpp_scan, sources_and_exprs_allow_parallel,
    teardown_mpp_scan,
};
use crate::postgres::customscan::mpp::interrupt::{PgTokioRuntime, block_on_next};
use crate::postgres::customscan::mpp::launch::{exec_mpp_budget, mpp_budget};
use crate::postgres::customscan::mpp::worker::{
    MppMetricsCollection, build_mpp_exec_context, build_mpp_plan_context,
};
use crate::postgres::customscan::vector_sort::VectorSortDecline;
use crate::scan::deferred_encode::DeferredCtid;
use arrow_array::{Array, ArrayRef, RecordBatch, UInt64Array};
use arrow_buffer::ScalarBuffer;
use datafusion::logical_expr::LogicalPlan;

use crate::postgres::ParallelScanArgs;
use crate::postgres::customscan::aggregatescan::datafusion_build;
use crate::postgres::customscan::parameterized_value::ParameterizedValue;
use crate::postgres::customscan::{CreateUpperPathsHookArgs, CustomScan};
use crate::postgres::heap::VisibilityChecker;
use crate::postgres::pgstat::count_index_scan;
use crate::postgres::planner_warnings::WarningText;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::search_operator_relations;
use crate::postgres::serializable::predicate_lock_read;
use crate::query::QueryError;
use crate::scan::codec::{
    deserialize_logical_plan_for_explain, deserialize_logical_plan_with_runtime,
    serialize_logical_plan,
};
use crate::{DEFAULT_PARAMETERIZED_LIMIT_ESTIMATE, nodecast};

use datafusion::physical_plan::ExecutionPlan;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgList, PgLogLevel, PgMemoryContexts, PgSqlErrorCode, pg_sys};
use std::ffi::CStr;
use std::sync::Arc;

use super::aggregatescan::datafusion_project::datafusion_agg_to_datum;
use super::datafusion::pdb_agg_udaf::{debug_assert_single_document, json_document_to_datum};
use super::datafusion::topk_agg::bind_topk_agg_fetch;

#[derive(Default)]
pub struct JoinScan;

/// Output of [`JoinScan::try_build_join_custom_path`] when activation succeeds.
struct BuiltJoinPath {
    path: pg_sys::CustomPath,
    aliases: Vec<String>,
    multi_table_clauses: Vec<*mut pg_sys::Expr>,
}

/// Why the join scan declined to produce a custom path.
///
/// `Quiet` is for the early "this isn't even a candidate join" gates;
/// `Warn` is for validation failures past the "considered interesting"
/// boundary, where we owe the planner a `WARNING`.
enum JoinPathDecline {
    Quiet,
    Warn {
        reason: JoinDeclineReason,
        aliases: Vec<String>,
    },
    /// PostgreSQL cannot run the query without this scan, so the query fails with `message`.
    Error {
        message: String,
        reason: JoinDeclineReason,
    },
}

/// Specific reason a `JoinPathDecline::Warn` or `Error` was raised. Wraps a specific
/// warning message and any optional details (e.g., unsupported join types)
/// to be emitted as a planner warning, or as the `DETAIL` of the error.
#[derive(Clone, Debug)]
pub enum JoinDeclineReason {
    ContainsAggregate,
    Message {
        message: WarningText,
        details: Option<Vec<String>>,
    },
    /// The vector index does not serve the join's vector distance ORDER BY.
    VectorSort(VectorSortDecline),
}

impl JoinDeclineReason {
    pub fn new(message: impl Into<WarningText>) -> Self {
        Self::Message {
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(self, new_details: Vec<String>) -> Self {
        match self {
            Self::ContainsAggregate | Self::VectorSort(_) => {
                debug_assert!(false, "Cannot add details to {self:?}");
                self
            }
            Self::Message {
                message,
                details: _,
            } => Self::Message {
                message,
                details: Some(new_details),
            },
        }
    }

    fn emit(&self, aliases: &[String]) {
        if crate::gucs::planner_warnings() == crate::gucs::PlannerWarnings::Off {
            return;
        }
        match self {
            Self::ContainsAggregate => {
                if crate::gucs::enable_aggregate_custom_scan() {
                    // We currently suppress this warning if the aggregate scan is enabled, assuming
                    // it will handle the query. If the aggregate scan later declines it, the user
                    // won't see a JoinScan warning.
                    // TODO: https://github.com/paradedb/paradedb/issues/5285 will fix this by allowing
                    // the joinscan to propose itself even when aggregates are present.
                    return;
                }
                JoinScan::add_planner_warning(
                    "JoinScan not used: aggregates are not supported. Enable paradedb.enable_aggregate_custom_scan to optimize this query.",
                    aliases,
                );
            }
            Self::Message { message, details } => {
                if let Some(details) = details {
                    JoinScan::add_detailed_planner_warning(
                        message.clone(),
                        aliases,
                        details.clone(),
                    );
                } else {
                    JoinScan::add_planner_warning(message.clone(), aliases);
                }
            }
            Self::VectorSort(decline) => {
                JoinScan::add_planner_warning(decline.warning(), aliases);
            }
        }
    }

    /// The reason as the `DETAIL` and `HINT` of an error. A planner warning does not reach the
    /// client when the query fails during planning.
    fn detail(&self) -> WarningText {
        match self {
            Self::ContainsAggregate => "JoinScan not used: aggregates are not supported".into(),
            Self::Message { message, .. } => message.clone(),
            Self::VectorSort(decline) => decline.warning(),
        }
    }
}

/// Collect all SubPlan `plan_id`s present in `baserestrictinfo` of the
/// given base relations.
unsafe fn collect_all_subplan_ids_from_baserestrictinfo(
    root: *mut pg_sys::PlannerInfo,
    absorbed_rtis: &[pg_sys::Index],
) -> HashSet<i32> {
    let mut all_ids = HashSet::default();
    for rti in absorbed_rtis {
        let rel = pg_sys::find_base_rel(root, *rti as i32);
        let ri_list = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        for ri in ri_list.iter_ptr() {
            let clause = (*ri).clause as *mut pg_sys::Node;
            clause.collect_subplan_ids(&mut all_ids);
        }
    }
    all_ids
}

/// Collect the `plan_id`s of SubPlans that JoinScan absorbed into
/// Semi/Anti/LeftMark join nodes in the `RelNode` tree.
fn collect_absorbed_subplan_ids(plan: &RelNode) -> HashSet<i32> {
    let mut ids = HashSet::default();
    walk_relnode_for_subplan_ids(plan, &mut ids);
    ids
}

fn walk_relnode_for_subplan_ids(node: &RelNode, ids: &mut HashSet<i32>) {
    match node {
        RelNode::Join(j) => {
            if let Some(plan_id) = j.subplan_id {
                ids.insert(plan_id);
            }
            walk_relnode_for_subplan_ids(&j.left, ids);
            walk_relnode_for_subplan_ids(&j.right, ids);
        }
        RelNode::Filter(f) => walk_relnode_for_subplan_ids(&f.input, ids),
        RelNode::Unnest(u) => walk_relnode_for_subplan_ids(&u.input, ids),
        RelNode::Scan(_) => {}
    }
}

/// Check whether it is safe to push LIMIT into the JoinScan plan.
///
/// Returns `true` when ALL of:
/// 1. No plan node above the join consumes the full row set:
///    set-returning functions in the target list and GROUP BY /
///    GROUPING SETS / HAVING all need every joined row, so a LIMIT
///    applied inside the scan starves them (issue #5561: an
///    unpartitioned `count(*) OVER ()` returned the LIMIT instead of
///    the true match count). `grouping_planner` sets `limit_tuples = -1` for exactly
///    these queries; the parse flags are checked directly because
///    `limit_tuples == -1` also means "parameterized LIMIT", which is
///    safe to push.
/// 2. JoinScan absorbed every base relation in the query (no outer
///    relations that could add post-filters above JoinScan).
/// 3. Every SubPlan in `baserestrictinfo` of absorbed relations was also
///    absorbed into the `RelNode` tree (Semi/Anti/LeftMark joins).
///    Un-absorbed SubPlans would become Postgres post-filters above
///    the capped output.
/// 4. No volatile functions in `baserestrictinfo` of absorbed relations
///    (volatile functions can never be pushed into Tantivy).
///
/// DISTINCT is not declined here: JoinScan absorbs and implements it
/// (#4669). `hasAggs` queries were already declined before this point.
unsafe fn is_limit_pushdown_safe(
    root: *mut pg_sys::PlannerInfo,
    join_clause: &JoinCSClause,
) -> Result<(), JoinDeclineReason> {
    // 1. Nothing above the join may need more rows than the LIMIT keeps.
    let parse = (*root).parse;
    if (*parse).hasTargetSRFs {
        return Err(JoinDeclineReason::new(
            "JoinScan not used: LIMIT pushdown is unsafe due to set-returning functions in the target list",
        ));
    }
    if !(*parse).groupClause.is_null() || !(*parse).groupingSets.is_null() || (*root).hasHavingQual
    {
        return Err(JoinDeclineReason::new(
            "JoinScan not used: LIMIT pushdown is unsafe due to GROUP BY or HAVING",
        ));
    }

    let absorbed_rtis: Vec<pg_sys::Index> = join_clause.plan.absorbed_rtis();

    // 2. Did JoinScan absorb ALL base relations? `all_baserels`, not
    // `all_query_rels`: the latter also carries outer-join relids (PG16+),
    // which are join identities rather than relations and can never appear
    // in `absorbed_rtis`.
    let all_rels = (*root).all_baserels;

    let mut absorbed_bms: *mut pg_sys::Bitmapset = std::ptr::null_mut();
    for rti in &absorbed_rtis {
        absorbed_bms = pg_sys::bms_add_member(absorbed_bms, *rti as i32);
    }
    if !pg_sys::bms_is_subset(all_rels, absorbed_bms) {
        return Err(JoinDeclineReason::new(
            "JoinScan not used: LIMIT pushdown is unsafe due to un-absorbed relations",
        ));
    }

    // 3. Every SubPlan in baserestrictinfo must have been absorbed.
    let all_subplan_ids = collect_all_subplan_ids_from_baserestrictinfo(root, &absorbed_rtis);
    let absorbed_subplan_ids = collect_absorbed_subplan_ids(&join_clause.plan);
    for id in &all_subplan_ids {
        if !absorbed_subplan_ids.contains(id) {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: LIMIT pushdown is unsafe due to un-absorbed SubPlans",
            ));
        }
    }

    // 4. No volatile functions (these can never be absorbed).
    for rti in &absorbed_rtis {
        let rel = pg_sys::find_base_rel(root, *rti as i32);
        let ri_list = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        for ri in ri_list.iter_ptr() {
            let clause = (*ri).clause as *mut pg_sys::Node;
            if pg_sys::contain_volatile_functions(clause) {
                return Err(JoinDeclineReason::new(
                    "JoinScan not used: LIMIT pushdown is unsafe due to volatile functions",
                ));
            }
        }
    }

    Ok(())
}
/// Try to create JoinScan `CustomPath`s for a single base relation that contains
/// SubPlan-based join opportunities (e.g. `col IN (SELECT ...) OR col IS NULL`).
///
/// Called from `set_rel_pathlist_hook` after BaseScan has been considered.
/// When PostgreSQL keeps a subquery as a SubPlan instead of flattening it into
/// a join, standard join planning does not see it as a multi-relation join.
/// This function gives JoinScan a chance to handle those patterns.
pub unsafe fn try_create_subplan_join_paths(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    rti: pg_sys::Index,
) -> Vec<pg_sys::CustomPath> {
    use crate::postgres::customscan::range_table::bms_iter;

    // Do not generate subplan join paths for relations proven empty (dummy rels).
    if pg_sys::is_dummy_rel(rel) {
        return Vec::new();
    }

    if !crate::gucs::enable_join_custom_scan() {
        return Vec::new();
    }

    // Only consider base relations (single RTI).
    let relids = (*rel).relids;
    if relids.is_null() || pg_sys::bms_num_members(relids) != 1 {
        return Vec::new();
    }
    let base_rti = match bms_iter(relids).next() {
        Some(r) => r,
        None => return Vec::new(),
    };
    if base_rti != rti {
        return Vec::new();
    }

    // Quick pre-check: only proceed if baserestrictinfo contains an OR expression
    // with a SubPlan inside. This avoids interfering with normal queries where
    // joins are planned at UPPERREL_FINAL.
    {
        use crate::postgres::customscan::qual_inspect::is_subplan;
        let bri = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        let has_or_subplan = bri.iter_ptr().any(|ri| {
            let clause = (*ri).clause as *mut pg_sys::Node;
            if clause.is_null() {
                return false;
            }
            // Check if the clause itself is an OR BoolExpr containing a SubPlan.
            // Flattened subqueries are handled at UPPERREL_FINAL.
            if (*clause).type_ == pg_sys::NodeTag::T_BoolExpr {
                let bexpr = clause as *mut pg_sys::BoolExpr;
                (*bexpr).boolop == pg_sys::BoolExprType::OR_EXPR && is_subplan(clause, root)
            } else {
                false
            }
        });
        if !has_or_subplan {
            return Vec::new();
        }
    }

    // Try to extract SubPlan-based joins from baserestrictinfo.
    let collected = match collect_join_sources_base_rel(root, rel, rti) {
        Some(res) => res,
        None => return Vec::new(),
    };
    let plan = collected.plan;

    // Only proceed if the plan actually contains a join (from SubPlan extraction).
    if !plan.has_semi_or_anti() {
        return Vec::new();
    }

    let decline = |reason: JoinDeclineReason| {
        let aliases: Vec<String> = plan
            .sources()
            .iter()
            .map(|s| {
                RelationAlias::new(s.scan_info.alias.as_deref())
                    .warning_context(s.scan_info.heaprelid)
            })
            .collect();
        reason.emit(&aliases);
        Vec::new()
    };

    // Postgres keeps its own WindowAgg above a base-relation path, so the scan cannot own
    // the window aggregates here: a pushed LIMIT would starve that node, and the columns it
    // reads would come out NULL.
    if (*(*root).parse).hasWindowFuncs {
        return decline(JoinDeclineReason::new(
            "JoinScan not used: window functions are not supported with an OR-nested subquery",
        ));
    }

    // Phase 1: validate + build JoinCSClause.
    let has_distinct = !(*(*root).parse).distinctClause.is_null();
    let (join_clause, limit_offset) =
        match JoinScan::validate_and_build_clause(root, plan.clone(), has_distinct) {
            Ok(res) => res,
            Err(reason) => return decline(reason),
        };

    // No join-level predicate extraction needed for SubPlan-based paths.

    // Phase 2: finalize into CustomPath.
    match JoinScan::finalize_clause_into_path(root, rel, join_clause, &limit_offset) {
        Some(path) => vec![path],
        None => Vec::new(),
    }
}

impl JoinScan {
    /// Phase 1: Validate a `RelNode` plan against JoinScan activation requirements
    /// and build a `JoinCSClause` with score bubbling and partitioning applied.
    ///
    /// Returns `Err` with a descriptive message if any activation check fails.
    /// The search predicates of the plan and of the window `FILTER`s are tagged
    /// before returning, so a caller cannot add predicates to the clause afterwards.
    unsafe fn validate_and_build_clause(
        root: *mut pg_sys::PlannerInfo,
        mut plan: RelNode,
        has_distinct: bool,
    ) -> Result<(JoinCSClause, Option<LimitOffset>), JoinDeclineReason> {
        let all_sources = plan.sources();

        // --- Activation checks ---
        // NOTE: We do NOT check has_search_predicate here. The caller is
        // responsible for checking `plan.has_search_predicate()`.

        if all_sources
            .iter()
            .any(|s| s.scan_info.indexrelid == pg_sys::InvalidOid)
        {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: at least one relation lacks a ParadeDB index",
            ));
        }

        if (*(*root).parse).hasAggs {
            return Err(JoinDeclineReason::ContainsAggregate);
        }

        // Only the Base Scan has the document and the query that an explanation needs.
        if (*(*root).parse)
            .targetList
            .contains_functions(&[explain_score_funcoid()])
        {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: pdb.explain_score is not supported",
            ));
        }

        if (*(*root).parse).limitOption == pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: FETCH FIRST ... WITH TIES is not supported",
            ));
        }

        // Require LIMIT for top-level queries (without it, JoinScan's TopK
        // optimization has no bound). Either a static or parameterized LIMIT
        // is sufficient — the latter is resolved at execution time from
        // EState::es_param_list_info. A subquery without its own LIMIT is
        // exempt only when PostgreSQL plans it for a known number of rows
        // (`tuple_fraction >= 1`): a constant outer LIMIT, or EXISTS.
        //
        // Below 1, the enclosing query can read every row. 0 means that it
        // does (a UNION branch or a FROM-subquery under an aggregate, a
        // MATERIALIZED CTE). A fraction is only a cost hint: a cursor
        // (`cursor_tuple_fraction`), `IN (<subquery>)` (0.5), or an outer LIMIT
        // that is unknown at planning time (0.1).
        //
        // This is not a memory limit. A LIMIT bounds the rows read from the
        // join, not the hash join's build side, which is loaded in full first,
        // so a bounded Join Scan can still exceed `work_mem`.
        let limit_offset = LimitOffset::from_root(root);
        let is_subquery = !(*root).parent_root.is_null();
        if limit_offset.is_none() && !is_subquery {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: LIMIT is required for top-level queries",
            ));
        }
        if limit_offset.is_none() && (*root).tuple_fraction < 1.0 {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: a subquery, CTE or UNION branch needs its own LIMIT",
            ));
        }

        if has_distinct && (*(*root).parse).hasDistinctOn {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: DISTINCT ON is not supported",
            ));
        }

        if has_distinct && !distinct_collations_are_deterministic(root) {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: DISTINCT on a nondeterministic collation is not supported",
            ));
        }

        if has_distinct && distinct_columns_are_fast_fields(root, &plan).is_none() {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: DISTINCT columns must be columnar indexed",
            ));
        }

        if has_distinct {
            let parse = (*root).parse;
            let distinct_list = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).distinctClause);
            let target_list = PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList);
            let distinct_count = distinct_list.iter_ptr().count();
            let tlist_count = target_list.iter_ptr().filter(|te| !(**te).resjunk).count();
            if distinct_count > tlist_count {
                return Err(JoinDeclineReason::new(
                    "JoinScan not used: DISTINCT clause has more expressions than target list",
                ));
            }
        }

        // Verify that every target list entry can be evaluated and projected by JoinScan.
        // At UPPERREL_FINAL, no upper projection node exists to compute unhandled expressions.
        let parse = &*(*root).parse;
        let target_list = PgList::<pg_sys::TargetEntry>::from_pg(parse.targetList);
        let mut window_aggs = Vec::new();
        let mut pg_projected_resnos = Vec::new();
        for te in target_list.iter_ptr() {
            let te = &*te;
            if te.resjunk {
                if pg_sys::contain_window_function(te.expr.cast()) {
                    return Err(JoinDeclineReason::new(
                        "JoinScan not used: non-SELECTed window functions are not supported",
                    ));
                }
                continue;
            }
            let check_expr = crate::postgres::utils::strip_wrappers(te.expr.cast());
            if (*check_expr).type_ == pg_sys::NodeTag::T_Var {
                let var = check_expr as *mut pg_sys::Var;
                let rti = (*var).varno as pg_sys::Index;
                let is_source_var = all_sources.iter().any(|s| s.contains_rti(rti));
                let is_lateral_unnest =
                    crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                        root,
                        FunctionRti(rti),
                    )
                    .is_some_and(|u| all_sources.iter().any(|s| s.contains_rti(u.source_rti.0)));
                if !is_source_var && !is_lateral_unnest {
                    return Err(JoinDeclineReason::new(
                        "JoinScan not used: target list references a relation outside the join",
                    ));
                }
            } else if let Some(score_rti) = get_score_func_rti(check_expr.cast()) {
                if !all_sources.iter().any(|s| s.contains_rti(score_rti)) {
                    return Err(JoinDeclineReason::new(
                        "JoinScan not used: score function references a relation outside the join",
                    ));
                }
            } else if let Some(wf) = nodecast!(WindowFunc, check_expr) {
                let window_agg = match extract_window_agg(
                    wf,
                    root,
                    &plan,
                    window_func::WindowAggId::bare(te.resno as pg_sys::AttrNumber),
                ) {
                    Ok(wa) => wa,
                    Err(e) => {
                        return Err(JoinDeclineReason::new(
                            e.text(|reason| format!("JoinScan not used: {reason}")),
                        ));
                    }
                };
                window_aggs.push(window_agg);
            } else {
                match planning::resolve_target_entry_expr(check_expr, root, &plan, !has_distinct) {
                    Err(reason) => return Err(reason),
                    Ok(planning::ResolvedExpr::PgProjected) => {
                        pg_projected_resnos.push(te.resno);
                    }
                    Ok(planning::ResolvedExpr::Expression { window_deps, .. })
                        if !window_deps.is_empty() =>
                    {
                        // Stamp the placeholder ids with the owning entry's
                        // resno (ordinals were assigned in walker visit
                        // order during resolution).
                        for (ordinal, mut wa) in window_deps.into_iter().enumerate() {
                            wa.id = window_func::WindowAggId::nested(te.resno, ordinal);
                            window_aggs.push(wa);
                        }
                    }
                    Ok(_) => {}
                }
            }
        }

        // pdb.agg() window functions computed inside the Top-K aggregate node, which
        // needs a LIMIT
        let has_pdb_agg = window_aggs
            .iter()
            .any(|agg| agg.agg_def.pdb_agg().is_some());
        if has_pdb_agg && limit_offset.is_none() {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: pdb.agg(...) window functions require a LIMIT",
            ));
        }

        // The fields of a `pdb.agg()` have to come from a source the join still
        // puts out: the aggregate reads the join's rows.
        let root_id = PlannerRootId::from(root);
        for window_agg in &mut window_aggs {
            if let WindowAggDef::PdbAgg(request) = &mut window_agg.agg_def {
                request
                    .assign_plan_positions(|field| {
                        plan.plan_position(root_id, field.rti, field.attno)
                    })
                    .map_err(|e| JoinDeclineReason::new(format!("JoinScan not used: {e}")))?;
            }
        }

        rewrite_and_validate_join_keys(&mut plan, root)
            .map_err(|e| JoinDeclineReason::new(format!("JoinScan not used: {e}")))?;

        // --- Build JoinCSClause ---
        let mut join_clause = JoinCSClause::new(plan)
            .with_limit_offset(limit_offset.clone())
            .with_distinct(has_distinct)
            .with_window_aggs(window_aggs)
            .with_pg_projected_resnos(pg_projected_resnos);

        validate_order_by(root, &join_clause)?;

        for source in join_clause.plan.sources_mut() {
            let score_in_tlist = source.contains_score((*root).processed_tlist.cast());
            let score_in_pathkey = pathkey_uses_scores_from_source(root, source);
            if score_in_tlist || score_in_pathkey {
                ensure_score_bubbling(source);
            }
        }

        // Safety check: bail out if an upper plan node needs the full row set,
        // or if un-absorbed relations/SubPlans or volatile predicates could
        // change the capped output.
        if join_clause.limit_offset.is_some() {
            is_limit_pushdown_safe(root, &join_clause)?;
        }

        let mut predicates = join_clause.plan.search_predicates();
        for p in join_clause.window_agg_filter_predicates() {
            if !predicates.contains(&p) {
                predicates.push(p);
            }
        }
        crate::postgres::customscan::joinscan::build::assign_tagged_queries(
            join_clause.plan.sources_mut(),
            &predicates,
        );

        Ok((join_clause, limit_offset))
    }

    /// Phase 2: Finalize a validated `JoinCSClause` into a `CustomPath` by
    /// extracting ORDER BY, computing costs/parallel workers, and building the
    /// `pg_sys::CustomPath` struct.
    ///
    /// Row count estimates are NOT divided by the number of parallel workers here.
    /// Since the custom scan natively manages its own parallel execution via MPP and
    /// communicates directly with the leader without a Postgres `Gather` node, Postgres
    /// sees a single path emitting the full `result_rows`. Similarly, DataFusion's
    /// optimizer requires the undivided `estimated_rows_per_worker` to accurately assess
    /// the full scale of the data and choose partitioned joins appropriately.
    ///
    /// Returns `None` if ORDER BY extraction fails.
    #[allow(clippy::needless_update)]
    unsafe fn finalize_clause_into_path(
        root: *mut pg_sys::PlannerInfo,
        rel: *mut pg_sys::RelOptInfo,
        mut join_clause: JoinCSClause,
        limit_offset: &Option<LimitOffset>,
    ) -> Option<pg_sys::CustomPath> {
        let output_rtis = join_clause.plan.output_rtis();
        let current_sources = join_clause.plan.sources();
        let order_by = extract_orderby(
            root,
            &current_sources,
            &output_rtis,
            join_clause.has_distinct,
        )?;
        join_clause = join_clause.with_order_by(order_by);

        // --- Cost estimation ---
        // TODO: Model PostgreSQL's `parallel_setup_cost` and `parallel_tuple_cost` GUCs when
        // costing MPP-eligible JoinScan paths.

        let startup_cost = crate::DEFAULT_STARTUP_COST;
        let total_cost = startup_cost + 1.0;
        let result_rows = limit_offset
            .as_ref()
            .map(|lo| lo.planning_estimate())
            .unwrap_or(DEFAULT_PARAMETERIZED_LIMIT_ESTIMATE);

        let has_order_by = !join_clause.order_by.is_empty();
        let order_by_len = join_clause.order_by.len();
        let query_pathkeys_len = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys).len();
        let mut hazard_exprs = Vec::new();
        join_clause.collect_parallel_hazard_exprs(&mut hazard_exprs);
        let parallel_mode_ok = sources_and_exprs_allow_parallel(
            root,
            join_clause
                .plan
                .sources()
                .into_iter()
                .map(|s| s.scan_info.heaprelid),
            hazard_exprs,
        );
        let private_data = PrivateData::new(join_clause, parallel_mode_ok);
        // The target list for UPPERREL_FINAL lives in root->upper_targets, while
        // rel (final_rel) has an empty reltarget created by fetch_upper_rel.
        // We set path.pathtarget directly without mutating shared (*rel).reltarget.
        let pathtarget = {
            let final_target =
                (*root).upper_targets[pg_sys::UpperRelationKind::UPPERREL_FINAL as usize];
            if !final_target.is_null() {
                final_target
            } else {
                (*rel).reltarget
            }
        };
        let mut custom_path = pg_sys::CustomPath {
            path: pg_sys::Path {
                type_: pg_sys::NodeTag::T_CustomPath,
                pathtype: pg_sys::NodeTag::T_CustomScan,
                parent: rel,
                pathtarget,
                param_info: if (*rel).reloptkind == pg_sys::RelOptKind::RELOPT_BASEREL {
                    pg_sys::get_baserel_parampathinfo(
                        root,
                        rel,
                        pg_sys::bms_copy((*rel).lateral_relids),
                    )
                } else {
                    std::ptr::null_mut()
                },
                rows: result_rows,
                startup_cost,
                total_cost,
                ..Default::default()
            },
            flags: Flags::Force as u32,
            methods: JoinScan::custom_path_methods(),
            custom_private: private_data.into(),
            custom_paths: std::ptr::null_mut(),
            ..Default::default()
        };

        if has_order_by && order_by_len == query_pathkeys_len {
            custom_path.path.pathkeys = (*root).query_pathkeys;
        }

        Some(custom_path)
    }
}

impl JoinScan {
    /// Capture lightweight segment manifests for all join sources.
    ///
    /// Uses `SearchIndexManifest::capture` instead of opening full `SearchIndexReader`s:
    /// manifests are cheap, hold the Tantivy segment pins the launch and workers rely on,
    /// and avoid calling `into_tantivy_query` on each source's `scan_info.query` — which
    /// fails for parameterized predicates (prepared statements, initplan-backed subqueries)
    /// that require a `PlanState` to evaluate.
    ///
    /// Manifests also provide consistent segment counts for both DSM sizing and DSM
    /// population, avoiding the divergence that can occur when planning-time counts
    /// (from `scan_info.segment_count`) differ from execution-time counts due to
    /// concurrent inserts.
    fn ensure_source_manifests(state: &mut CustomScanStateWrapper<Self>) {
        if !state.custom_state().source_manifests.is_empty() {
            return;
        }

        let manifests = state
            .custom_state()
            .join_clause
            .plan
            .sources()
            .iter()
            .map(|source| {
                let rel = PgSearchRelation::open(source.scan_info.indexrelid);
                SearchIndexManifest::capture(&rel, MvccSatisfies::Snapshot).unwrap_or_else(|e| {
                    panic!(
                        "Failed to capture source manifest for indexrelid {}: {e}",
                        source.scan_info.indexrelid
                    )
                })
            })
            .collect();

        state.custom_state_mut().source_manifests = manifests;
    }

    /// Build the plan_position → segment view list every reader of a source replays.
    ///
    /// This is keyed by plan_position rather than indexrelid because it is a
    /// per-source contract, not just a per-index one. The same index can appear
    /// more than once in one JoinScan plan; in parallel execution those source
    /// copies can also carry different canonical segment sets (partitioned vs
    /// replicated). If this were keyed only by indexrelid, one source could
    /// inject another source's segment set and make packed DocAddresses resolve
    /// against the wrong segment ordering.
    ///
    /// The manifests are also what populates the DSM, so the leader's providers and every
    /// worker reader open the same view.
    fn build_source_manifests(
        state: &mut CustomScanStateWrapper<Self>,
        _join_clause: &JoinCSClause,
        plan_sources: &[&build::JoinSource],
    ) -> Vec<SearchIndexManifest> {
        Self::ensure_source_manifests(state);
        (0..plan_sources.len())
            .map(|plan_position| {
                state
                    .custom_state()
                    .source_manifests
                    .get(plan_position)
                    .unwrap_or_else(|| {
                        panic!(
                            "missing source manifest for join source at plan_position \
                             {plan_position}"
                        )
                    })
                    .clone()
            })
            .collect()
    }

    /// Whether any `SearchQueryInput` reachable from `join_clause` — scan-node queries AND
    /// `join_level_predicates` — still carries a Param or PostgresExpression(SubPlan) the
    /// executor needs to resolve. Clause-wide (not per-source): a cross-relation predicate
    /// (e.g. an `OR` spanning two joined tables) lives in `join_level_predicates`, outside
    /// every source's `scan_info.query`, so a per-source-only check misses it.
    fn source_queries_need_executor_state(join_clause: &JoinCSClause) -> bool {
        join_clause.has_postgres_expressions() || join_clause.has_parameters()
    }
}

impl JoinScan {
    /// Build the leader's distributed planning `SessionContext` for this `JoinScan` query, seeded
    /// with [`create_datafusion_session_context`].
    fn build_mpp_plan_context(
        budget: MppBudget,
        metrics: MppMetricsCollection,
    ) -> datafusion::prelude::SessionContext {
        build_mpp_plan_context(create_datafusion_session_context(), budget, metrics)
    }

    /// Leader-side solve of Param/SubPlan-backed expressions on initial execution and rescans,
    /// re-estimation of affected `JoinSource`s (`reestimate_solved_rows`, reusing
    /// `source_manifests` across rescans), MPP budget evaluation (`exec_mpp_budget`), and rebaking
    /// of the logical plan when either expressions were solved or `target_mode` (`Serial` vs `Mpp`)
    /// differs from the mode `logical_plan` was baked in. Called before `build_plan` in
    /// `exec_custom_scan`, ahead of the plan-first MPP launch (#5667). Rebaking failures abort at
    /// the operation that violated the invariant rather than being represented as a recoverable
    /// absence of plan bytes.
    fn maybe_solve_and_rebake(state: &mut CustomScanStateWrapper<Self>) -> Option<MppBudget> {
        let needs_solve =
            Self::source_queries_need_executor_state(&state.custom_state().join_clause);

        if needs_solve {
            Self::ensure_source_manifests(state);
            let estate = state.csstate.ss.ps.state;
            let planstate = state.planstate();
            // Solved in `ps_ExprContext`: JoinScan never resets it per row (see `solve_expr.rs`).
            let expr_context = state.csstate.ss.ps.ps_ExprContext;

            let custom_state = state.custom_state_mut();
            custom_state.join_clause = custom_state
                .base_join_clause
                .clone()
                .expect("runtime expression solving requires a pristine JoinScan clause");
            custom_state
                .join_clause
                .init_postgres_expressions(planstate);
            custom_state
                .join_clause
                .solve_postgres_expressions(expr_context);
            // A NULL InitPlan query vector makes every distance tie. Drop the vector key and
            // keep sorting by any remaining tiebreakers.
            custom_state
                .join_clause
                .order_by
                .retain_mut(|ob| unsafe { ob.resolve_query_vector(estate, planstate) });
            let JoinScanState {
                join_clause,
                source_manifests,
                ..
            } = custom_state;
            for source in join_clause.plan.sources_mut() {
                if let Some(ref mut vec_ob) = source.scan_info.vector_order_by
                    && !unsafe { vec_ob.resolve_query_vector(estate, planstate) }
                {
                    source.scan_info.vector_order_by = None;
                    source
                        .scan_info
                        .fields
                        .retain(|f| !f.field.is_vector_score());
                }
                let manifest = source_manifests.get(source.plan_position);
                source.reestimate_solved_rows(manifest);
            }
        }

        // Evaluate MPP eligibility after solving/re-estimating (`ExecutePlan` has now set
        // `estate->es_use_parallel_mode`, which is still `false` during `ExecutorStart` and
        // remains `false` for partial portal fetches, cursors, and PL/pgSQL `FOR` loops). Leaving
        // `cs.mpp` as `Eligible` when `exec_mpp_budget` gates off lets a later correlated rescan
        // whose `reestimate_solved_rows` exceeds `mpp_min_rows` still engage MPP, whereas a
        // `launch_mpp` fallback transitions `cs.mpp` to `Disabled`.
        let estate = state.csstate.ss.ps.state;
        let mpp_budget = {
            let cs = state.custom_state();
            if cs.logical_plan.is_some() {
                unsafe { exec_mpp_budget(estate, cs.mpp.is_eligible(), &cs.join_clause.plan) }
            } else {
                None
            }
        };
        let target_mode = if mpp_budget.is_some() {
            LogicalPlanMode::Mpp
        } else {
            LogicalPlanMode::Serial
        };

        if needs_solve || state.custom_state().logical_plan_mode != target_mode {
            let bytes = unsafe { Self::rebake_logical_plan(state, target_mode) };
            // Keep the leader's own execution in sync with what's dispatched to workers:
            // exec_custom_scan's build_plan closure deserializes this same field.
            let custom_state = state.custom_state_mut();
            custom_state.logical_plan = Some(bytes::Bytes::from(bytes));
            custom_state.logical_plan_mode = target_mode;
        }

        mpp_budget
    }

    /// Plan-first MPP launch (#5667). Called with the leader's already-built physical plan:
    /// sizes the worker pool from the plan's widest stage, builds the DSM, stamps the shared
    /// scan state into the plan, and spawns the needed background workers. `None` means run
    /// serially: the plan had nothing to distribute (no workers were forked at all) or the
    /// launch fell back.
    fn launch_mpp(
        state: &mut CustomScanStateWrapper<Self>,
        budget: MppBudget,
        physical: &Arc<dyn ExecutionPlan>,
        runtime: &PgTokioRuntime,
    ) -> Option<crate::postgres::customscan::mpp::glue::MppLeaderState> {
        Self::ensure_source_manifests(state);
        let all_sources: Vec<SegmentView> = state
            .custom_state()
            .source_manifests
            .iter()
            .map(|manifest| manifest.segment_view_for_parallel_workers())
            .collect();
        let args = ParallelScanArgs {
            all_sources,
            with_aggregates: false,
            with_segment_info: false,
        };
        unsafe {
            crate::postgres::customscan::mpp::launch::launch_mpp(
                state.csstate.ss.ps.state,
                budget,
                physical,
                args,
                runtime.shutdown_handle(),
            )
        }
    }

    /// Re-bake the DataFusion logical plan in `mode` from the current `join_clause` and
    /// `custom_exprs_string` snapshot. Used when expressions are solved at execution time, when the
    /// execution mode (`Serial` vs `Mpp`) differs from the cached plan's `logical_plan_mode`, or
    /// when a short-launch decline falls back from `Mpp` to `Serial`.
    unsafe fn rebake_logical_plan(
        state: &CustomScanStateWrapper<Self>,
        mode: LogicalPlanMode,
    ) -> Vec<u8> {
        let custom_exprs: *mut pg_sys::List = match &state.custom_state().custom_exprs_string {
            Some(s) => {
                let cstr = std::ffi::CString::new(s.as_str())
                    .expect("nodeToString snapshot cannot contain an interior NUL");
                pg_sys::stringToNode(cstr.as_ptr()).cast()
            }
            None => std::ptr::null_mut(),
        };

        let mut private_data = PrivateData::new(
            state.custom_state().join_clause.clone(),
            // Temporary wrapper for `bake_logical_plan`; its `parallel_mode_ok` field is unread.
            false,
        );
        private_data.output_columns = state.custom_state().output_columns.clone();

        bake_logical_plan(&mut private_data, custom_exprs, mode);
        private_data
            .logical_plan
            .expect("rebaking must produce serialized logical plan bytes")
            .to_vec()
    }

    fn finish_mpp_execution(state: &mut CustomScanStateWrapper<Self>, teardown: MppTeardown) {
        let cs = state.custom_state_mut();
        teardown_mpp_scan(
            &mut cs.datafusion_stream,
            &mut cs.current_batch,
            &mut cs.physical_plan,
            &mut cs.physical_task_ctx,
            &mut cs.runtime,
            &mut cs.mpp,
            &cs.spilled,
            teardown,
        );
    }
}
impl CustomScan for JoinScan {
    const NAME: &'static CStr = c"ParadeDB Join Scan";
    type Args = CreateUpperPathsHookArgs;
    type State = JoinScanState;
    type PrivateData = PrivateData;

    fn exec_methods() -> pg_sys::CustomExecMethods {
        pg_sys::CustomExecMethods {
            CustomName: Self::NAME.as_ptr(),
            BeginCustomScan: Some(crate::postgres::customscan::exec::begin_custom_scan::<Self>),
            ExecCustomScan: Some(crate::postgres::customscan::exec::exec_custom_scan::<Self>),
            EndCustomScan: Some(crate::postgres::customscan::exec::end_custom_scan::<Self>),
            ReScanCustomScan: Some(crate::postgres::customscan::exec::rescan_custom_scan::<Self>),
            MarkPosCustomScan: None,
            RestrPosCustomScan: None,
            EstimateDSMCustomScan: None,
            InitializeDSMCustomScan: None,
            ReInitializeDSMCustomScan: None,
            InitializeWorkerCustomScan: None,
            ShutdownCustomScan: Some(
                crate::postgres::customscan::exec::shutdown_custom_scan::<Self>,
            ),
            ExplainCustomScan: Some(crate::postgres::customscan::exec::explain_custom_scan::<Self>),
        }
    }

    fn create_custom_path(builder: CustomPathBuilder<Self>) -> Vec<pg_sys::CustomPath> {
        let stage = builder.args().stage;
        if stage != pg_sys::UpperRelationKind::UPPERREL_FINAL {
            return Vec::new();
        }
        if !crate::gucs::enable_join_custom_scan() {
            return Vec::new();
        }

        unsafe {
            match Self::try_build_join_custom_path(&builder) {
                Ok(BuiltJoinPath {
                    path,
                    aliases,
                    multi_table_clauses,
                }) => {
                    let mut path = path;
                    if !multi_table_clauses.is_empty() {
                        let mut private_list = PgList::<pg_sys::Node>::from_pg(path.custom_private);
                        for clause in multi_table_clauses {
                            private_list.push(clause.cast());
                        }
                        path.custom_private = private_list.into_pg();
                    }
                    Self::mark_contexts_successful(&aliases);
                    vec![path]
                }
                Err(JoinPathDecline::Quiet) => Vec::new(),
                Err(JoinPathDecline::Warn { reason, aliases }) => {
                    reason.emit(&aliases);
                    Vec::new()
                }
                Err(JoinPathDecline::Error { message, reason }) => {
                    let detail = reason.detail();
                    let mut report = ErrorReport::new(
                        PgSqlErrorCode::ERRCODE_INTERNAL_ERROR,
                        message,
                        pgrx::function_name!(),
                    )
                    .set_detail(detail.message);
                    if let Some(hint) = detail.hint {
                        report = report.set_hint(hint);
                    }
                    report.report(PgLogLevel::ERROR);
                    unreachable!("an ERROR does not return")
                }
            }
        }
    }

    fn visit_plan_queries(
        private_data: &Self::PrivateData,
        visit: &mut impl FnMut(pg_sys::Oid, &crate::query::SearchQueryInput),
    ) {
        for source in private_data.join_clause.plan.sources() {
            for query in source.scan_info.mode.queries() {
                visit(source.scan_info.heaprelid, query);
            }
        }
    }

    fn plan_custom_path(mut builder: CustomScanBuilder<Self>) -> pg_sys::CustomScan {
        // For joins, scanrelid must be 0 (it's not scanning a single relation)
        builder.set_scanrelid(0);

        // Get best_path before builder is consumed
        let best_path = builder.args().best_path;
        let root = builder.args().root;

        let mut node = builder.build();

        unsafe {
            // At UPPERREL_FINAL, scan.plan.targetlist describes the final output columns
            // and must match root->processed_tlist 1:1. We provide a fresh copy to avoid
            // corrupting the original.
            let tlist_ptr =
                pg_sys::copyObjectImpl(node.scan.plan.targetlist.cast()).cast::<pg_sys::List>();
            node.scan.plan.targetlist = tlist_ptr;

            let mut private_data = PrivateData::from(node.custom_private);

            let mut custom_scan_tlist = PgList::<pg_sys::TargetEntry>::from_pg(
                pg_sys::copyObjectImpl(tlist_ptr.cast()).cast(),
            );
            // replace pg_projected slots with NULL placeholders, and add their inputs to the tlist.
            let mut pg_projected_exprs =
                Vec::with_capacity(private_data.join_clause.pg_projected_resnos.len());
            for resno in &private_data.join_clause.pg_projected_resnos {
                let te = custom_scan_tlist
                    .get_ptr(((*resno) - 1) as usize)
                    .expect("pg-projected resno must be in the target list");
                assert_eq!((*te).resno, *resno);

                let expr = (*te).expr.cast::<pg_sys::Node>();
                (*te).expr = pg_sys::makeNullConst(
                    pg_sys::exprType(expr),
                    pg_sys::exprTypmod(expr),
                    pg_sys::exprCollation(expr),
                )
                .cast();
                pg_projected_exprs.push(expr);
            }
            for expr in pg_projected_exprs {
                add_vars_and_scores_to_tlist(expr, &mut custom_scan_tlist);
            }

            let path_private_full = PgList::<pg_sys::Node>::from_pg((*best_path).custom_private);
            for i in 1..path_private_full.len() {
                if let Some(node_ptr) = path_private_full.get_ptr(i) {
                    crate::postgres::utils::add_vars_to_tlist(node_ptr, &mut custom_scan_tlist);
                }
            }
            let custom_scan_tlist_ptr = custom_scan_tlist.into_pg();
            node.custom_scan_tlist = custom_scan_tlist_ptr;

            // Add multi-table predicate clauses (from custom_private) to custom_exprs
            // so they get transformed by set_customscan_references. The Vars in these
            // expressions will be converted to INDEX_VAR references into custom_scan_tlist.
            node.custom_exprs = splice_path_private_into_list(node.custom_exprs, best_path);

            // Extract the column mappings from custom_scan_tlist (including any added
            // custom_exprs Vars) so INDEX_VAR references can be resolved.
            private_data.output_columns =
                compute_output_columns(&private_data.join_clause, node.custom_scan_tlist, root);

            let updated_entries = PgList::<pg_sys::TargetEntry>::from_pg(tlist_ptr);
            build_output_projection(&mut private_data, &updated_entries, root);
            // Replace any remaining non-projected `Pruned` entries (such as resjunk
            // `ORDER BY` expressions evaluated inside DataFusion) with `NULL` placeholders
            // in both `scan.plan.targetlist` and `custom_scan_tlist`. This prevents
            // PostgreSQL's `set_customscan_references` (`search_indexed_tlist_for_non_var`)
            // from rewriting matching subexpressions in `pg_projected_resnos` to an
            // `INDEX_VAR` pointing at a `NULL` resjunk slot, while also avoiding unresolved
            // `Var` references in the absorbed resjunk entry itself.
            for tlist in [tlist_ptr, node.custom_scan_tlist] {
                let entries = PgList::<pg_sys::TargetEntry>::from_pg(tlist);
                for (idx, col_info) in private_data.output_columns.iter().enumerate() {
                    if matches!(col_info, privdat::OutputColumnInfo::Pruned)
                        && let Some(te) = entries.get_ptr(idx)
                        && !private_data
                            .join_clause
                            .pg_projected_resnos
                            .contains(&(*te).resno)
                    {
                        let expr = (*te).expr.cast::<pg_sys::Node>();
                        if (*expr).type_ != pg_sys::NodeTag::T_Const {
                            (*te).expr = pg_sys::makeNullConst(
                                pg_sys::exprType(expr),
                                pg_sys::exprTypmod(expr),
                                pg_sys::exprCollation(expr),
                            )
                            .cast();
                        }
                    }
                }
            }
            // Snapshot custom_exprs before setrefs rewrites it, for execution-time rebaking.
            // Needed for any of: maybe_solve_and_rebake (resolves Param/PostgresExpression
            // nodes or switches between Serial and Mpp logical plan modes) or the short-launch
            // decline fallback in exec_custom_scan. All funnel into translate_custom_exprs,
            // which also resolves JoinLevelExpr::MultiTablePredicate nodes (cross-relation
            // predicates like `users.age < products.age`) by indexing into custom_exprs — so
            // this is required whenever the plan has params, postgres expressions, OR
            // multi-table predicates, not just the first two.
            let needs_rebake_snapshot = private_data.join_clause.has_parameters()
                || private_data.join_clause.has_postgres_expressions()
                || private_data.join_clause.has_multi_table_predicates();
            private_data.custom_exprs_string =
                if !needs_rebake_snapshot || node.custom_exprs.is_null() {
                    None
                } else {
                    Some(crate::postgres::deparse::node_to_string_owned(
                        node.custom_exprs.cast(),
                    ))
                };

            // Collect all required fields for execution
            collect_required_fields(
                &mut private_data.join_clause,
                &private_data.output_columns,
                node.custom_exprs,
            );

            // Re-verify pushed-down expressions now that `node.custom_exprs` carries the
            // multi-table predicate clauses and `output_projection` is built, and notify
            // PostgreSQL (`parallelModeNeeded = true`) so `ExecutePlan` enables
            // `estate->es_use_parallel_mode` only on full portal runs (and leaves it false for
            // cursors / partial `FETCH N` portals).
            let mut hazard_exprs = Vec::new();
            private_data
                .join_clause
                .collect_parallel_hazard_exprs(&mut hazard_exprs);
            for expr_ptr in PgList::<pg_sys::Node>::from_pg(node.custom_exprs).iter_ptr() {
                hazard_exprs.push(expr_ptr);
            }
            private_data.parallel_mode_ok = private_data.parallel_mode_ok
                && sources_and_exprs_allow_parallel(
                    root,
                    private_data
                        .join_clause
                        .plan
                        .sources()
                        .into_iter()
                        .map(|s| s.scan_info.heaprelid),
                    hazard_exprs,
                );
            if private_data.parallel_mode_ok && !(*root).glob.is_null() {
                (*(*root).glob).parallelModeNeeded = true;
            }

            let initial_mode = if mpp_budget(
                private_data.parallel_mode_ok,
                &private_data.join_clause.plan,
            )
            .is_some()
            {
                LogicalPlanMode::Mpp
            } else {
                LogicalPlanMode::Serial
            };
            bake_logical_plan(&mut private_data, node.custom_exprs, initial_mode);

            // Register InitPlan query vector expressions in custom_exprs after baking and
            // snapshotting multi-table predicates so PostgreSQL's finalize_plan tracks their
            // PARAM_EXEC dependencies for rescans without feeding them into
            // translate_custom_exprs.
            let mut custom_exprs_list = PgList::<pg_sys::Node>::from_pg(node.custom_exprs);
            for ob in &private_data.join_clause.order_by {
                if let OrderByFeature::VectorDistance {
                    query_vector: QueryVector::InitPlan(expr),
                    ..
                } = &ob.feature
                {
                    let prepared = PreparedPgExpr::from_serialized(expr, &[]);
                    custom_exprs_list.push(prepared.as_ptr().cast());
                }
            }
            node.custom_exprs = custom_exprs_list.into_pg();

            // PG18's EXPLAIN cannot deparse a WindowFunc without a WindowAgg
            // plan node (commit 8b1b342544b6 removed the `OVER (?)` fallback),
            // and the scan absorbs the window so none exists. Swap every
            // WindowFunc in both target lists for a typed
            // `paradedb.window_agg('<description>')` placeholder — applied
            // identically to both copies so setrefs' whole-entry equality
            // match still rewrites the outer occurrence to an INDEX_VAR into
            // the scan output, meaning the placeholder is never executed.
            // This must run after compute_output_columns and
            // build_output_projection, which match on the original
            // WindowFunc nodes.
            if !private_data.join_clause.window_aggs.is_empty() {
                let mut rewriter = window_func::PlaceholderRewriter::new(root);
                for tlist in [tlist_ptr, node.custom_scan_tlist] {
                    let entries = PgList::<pg_sys::TargetEntry>::from_pg(tlist);
                    for te in entries.iter_ptr() {
                        if pg_sys::contain_window_function((*te).expr.cast()) {
                            (*te).expr = rewriter.rewrite_expr((*te).expr.cast()).cast();
                        }
                    }
                }
            }

            // Convert PrivateData back to a list and preserve the restrictlist.
            let private_list = PrivateData::into(private_data);
            node.custom_private = splice_path_private_into_list(private_list, best_path);
        }
        node
    }

    fn create_custom_scan_state(
        mut builder: CustomScanStateBuilder<Self, Self::PrivateData>,
    ) -> *mut CustomScanStateWrapper<Self> {
        let join_clause = builder.custom_private().join_clause.clone();
        let has_params = join_clause.has_parameters() || join_clause.has_postgres_expressions();

        builder.custom_state().base_join_clause = if has_params {
            Some(join_clause.clone())
        } else {
            None
        };
        builder.custom_state().join_clause = join_clause;

        builder.custom_state().output_columns = builder.custom_private().output_columns.clone();
        builder.custom_state().logical_plan = builder.custom_private().logical_plan.clone();
        builder.custom_state().logical_plan_mode = builder.custom_private().logical_plan_mode;
        builder.custom_state().custom_exprs_string =
            builder.custom_private().custom_exprs_string.clone();
        builder.custom_state().mpp =
            MppLifecycle::from_plan(builder.custom_private().parallel_mode_ok);
        builder.build()
    }

    fn explain_custom_scan(
        state: &CustomScanStateWrapper<Self>,
        _ancestors: *mut pg_sys::List,
        explainer: &mut Explainer,
    ) {
        let join_clause = &state.custom_state().join_clause;
        explainer.add_text("Relation Tree", join_clause.plan.explain());

        let mut contexts = Vec::new();
        join_clause.collect_source_contexts(&mut contexts);

        fn collect_join_cond_strings(node: &RelNode, acc: &mut Vec<String>) {
            match node {
                RelNode::Scan(_) => {}
                RelNode::Filter(filter) => collect_join_cond_strings(&filter.input, acc),
                RelNode::Unnest(unnest) => collect_join_cond_strings(&unnest.input, acc),
                RelNode::Join(join) => {
                    for jk in &join.equi_keys {
                        let ((left_source, left_attno), (right_source, right_attno)) = jk
                            .resolve_against(&join.left, &join.right)
                            .unwrap_or_else(|| {
                                panic!(
                                    "Failed to resolve join key to current join sides: outer_rti={}, inner_rti={}",
                                    jk.outer_rti, jk.inner_rti
                                )
                            });

                        let (outer_source, outer_attno, inner_source, inner_attno) =
                            if join.left.contains_rti(jk.outer_rti)
                                && join.right.contains_rti(jk.inner_rti)
                            {
                                (left_source, left_attno, right_source, right_attno)
                            } else {
                                (right_source, right_attno, left_source, left_attno)
                            };

                        let outer_alias =
                            RelationAlias::new(outer_source.scan_info.alias.as_deref())
                                .display(outer_source.plan_position);
                        let inner_alias =
                            RelationAlias::new(inner_source.scan_info.alias.as_deref())
                                .display(inner_source.plan_position);

                        acc.push(format!(
                            "{} = {}",
                            outer_source
                                .to_source_context()
                                .get_attname_for_display(outer_attno, &outer_alias),
                            inner_source
                                .to_source_context()
                                .get_attname_for_display(inner_attno, &inner_alias)
                        ));
                    }

                    collect_join_cond_strings(&join.left, acc);
                    collect_join_cond_strings(&join.right, acc);
                }
            }
        }

        fn collect_join_filter_strings(
            node: &RelNode,
            join_clause: &JoinCSClause,
            explainer: &Explainer,
            acc: &mut Vec<String>,
        ) {
            match node {
                RelNode::Scan(_) => {}
                RelNode::Filter(filter) => {
                    collect_join_filter_strings(&filter.input, join_clause, explainer, acc);
                }
                RelNode::Unnest(unnest) => {
                    collect_join_filter_strings(&unnest.input, join_clause, explainer, acc);
                }
                RelNode::Join(join) => {
                    if let Some(filter) = &join.filter {
                        acc.push(format_join_level_expr(filter, join_clause, explainer));
                    }
                    collect_join_filter_strings(&join.left, join_clause, explainer, acc);
                    collect_join_filter_strings(&join.right, join_clause, explainer, acc);
                }
            }
        }

        let mut keys_str = Vec::new();
        collect_join_cond_strings(&join_clause.plan, &mut keys_str);
        if !keys_str.is_empty() {
            explainer.add_text("Join Cond", keys_str.join(", "));
        }

        let mut filters_str = Vec::new();
        collect_join_filter_strings(&join_clause.plan, join_clause, explainer, &mut filters_str);
        if !filters_str.is_empty() {
            explainer.add_text("Join Filter", filters_str.join(" AND "));
        }

        if let Some(expr) = join_clause.plan.join_level_expr() {
            explainer.add_text(
                "Join Predicate",
                format_join_level_expr(expr, join_clause, explainer),
            );
        }

        if let Some(lo) = &join_clause.limit_offset {
            explainer.add_text("Limit", lo.limit.to_string());
            if let Some(off) = &lo.offset {
                // Suppress an explicit "0" OFFSET to match prior EXPLAIN output.
                let suppress = matches!(off, ParameterizedValue::Static(0));
                if !suppress {
                    explainer.add_text("Offset", off.to_string());
                }
            }
        }

        if join_clause.has_distinct {
            explainer.add_text("Distinct", "true");
        }

        let display_order_by = &state
            .custom_state()
            .base_join_clause
            .as_ref()
            .unwrap_or(join_clause)
            .order_by;
        if !display_order_by.is_empty() {
            let score_name = |rti: &pg_sys::Index| {
                join_clause
                    .plan
                    .sources()
                    .iter()
                    .find(|s| s.contains_rti(*rti))
                    .map(|s| ScoreColumn::new(s.display_alias()).to_string())
                    .unwrap_or_else(|| ScoreColumn::new("?").to_string())
            };

            explainer.add_text(
                "Order By",
                display_order_by
                    .iter()
                    .map(|oi| match &oi.feature {
                        OrderByFeature::Field { name: f, .. } => {
                            format!("{} {}", f, oi.direction.as_ref())
                        }
                        OrderByFeature::Score { rti } => {
                            format!("{} {}", score_name(rti), oi.direction.as_ref())
                        }
                        OrderByFeature::ScoreSum { expr, .. } => {
                            format!(
                                "{} {}",
                                expr.format_with(&score_name),
                                oi.direction.as_ref()
                            )
                        }
                        OrderByFeature::Var { rti, attno, name } => {
                            if let Some(context) = contexts.iter().find(|i| i.heap_rti == *rti) {
                                let col_name = context.get_attname_for_display(
                                    *attno,
                                    context.alias.as_deref().unwrap_or("?"),
                                );
                                format!("{} {}", col_name, oi.direction.as_ref())
                            } else {
                                format!(
                                    "{} {}",
                                    name.as_deref().unwrap_or("?"),
                                    oi.direction.as_ref()
                                )
                            }
                        }
                        other => {
                            format!("{other} {}", oi.direction.as_ref())
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }

        // The DataFusion plan prints the query of each source, which leaves the synonym indexes out.
        let mut synonym_indexes = Vec::new();
        join_clause.visit_queries(&mut |query| synonym_indexes.extend(query.synonym_indexes()));
        explainer.add_synonym_indexes(synonym_indexes);

        if explainer.is_analyze() {
            // For EXPLAIN ANALYZE, render the plan with metrics inline.
            // VERBOSE includes timing; without VERBOSE, timing is stripped for stable output.
            if let Some(ref physical_plan) = state.custom_state().physical_plan {
                // Under MPP the workers reported their `TaskMetrics` over `coordinator_channel`
                // when `c2w_stream` closed; fold them in so the stage boxes show more than the
                // leader's own nodes.
                let plan = get_plan_with_merged_metrics(
                    physical_plan,
                    state.custom_state().physical_task_ctx.as_ref(),
                    state.custom_state().mpp.is_active(),
                    state.custom_state().runtime.is_some(),
                    explainer,
                );
                vector_explain::explain_vector_tables(&plan, explainer);
                explain_physical_plan(&plan, explainer);
            }

            // The MPP launch floor (worker spawn, ring attach, plan dispatch) lives outside the
            // DataFusion plan, so surface its per-phase breakdown separately when the query ran
            // distributed (unless `debug_parallel_query = regress` requests serial-compatible
            // EXPLAIN output).
            if explainer.is_verbose()
                && !debug_parallel_query_is_regress()
                && let Some(t) = state.custom_state().launch_timing
            {
                explainer.add_text("MPP Launch", t.explain_text());
            }
        } else if let Some(ref logical_plan) = state.custom_state().logical_plan {
            // For plain EXPLAIN, reconstruct the physical plan without executor state using the
            // same session configuration as execution so operators like `VisibilityFilterExec`
            // match EXPLAIN ANALYZE.
            let expr_context = crate::postgres::utils::ExprContextGuard::new();
            let runtime = PgTokioRuntime::new().expect("Failed to create tokio runtime");
            let runtime_limit_offset = join_clause
                .limit_offset
                .as_ref()
                .filter(|lo| lo.has_any_param())
                .and_then(|lo| {
                    let mut resolved = lo.clone();
                    resolved.resolve_mut(state.csstate.ss.ps.state)?;
                    Some((resolved.static_offset()?, resolved.static_limit()?))
                });
            let build_with = |ctx: &datafusion::prelude::SessionContext, bytes: &[u8]| {
                let logical_plan = deserialize_logical_plan_for_explain(
                    bytes,
                    &ctx.task_ctx(),
                    expr_context.as_ptr(),
                )
                .expect("Failed to deserialize logical plan");
                let logical_plan = bind_runtime_limit_offset(logical_plan, runtime_limit_offset);
                runtime
                    .block_on(build_physical_plan(ctx, logical_plan))
                    .expect("Failed to create execution plan")
            };
            // Cached generic plans may have been baked under a different `LogicalPlanMode` than
            // current session GUCs, so rebake `logical_plan` when the target mode differs.
            let bytes_for_mode = |mode: LogicalPlanMode| -> std::borrow::Cow<'_, [u8]> {
                if state.custom_state().logical_plan_mode == mode {
                    std::borrow::Cow::Borrowed(logical_plan.as_ref())
                } else {
                    std::borrow::Cow::Owned(unsafe { Self::rebake_logical_plan(state, mode) })
                }
            };

            let mpp_plan = mpp_budget(state.custom_state().mpp.is_eligible(), &join_clause.plan)
                .map(|budget| {
                    // Case 1: MPP is eligible and budgeted; build against the participant ceiling
                    // (plain EXPLAIN spawns no workers).
                    let mpp_bytes = bytes_for_mode(LogicalPlanMode::Mpp);
                    build_with(
                        &Self::build_mpp_plan_context(budget, MppMetricsCollection::Disabled),
                        &mpp_bytes,
                    )
                })
                // Case 2: Distributed planning produced `< 2` producer tasks (e.g. single-segment
                // sources, #5784), so `launch_mpp` will decline at execution time; discard the
                // distributed plan and fall through to serial.
                .filter(mpp_plan_has_data_parallelism);

            // Case 3: Either `mpp_budget` was `None` (`!parallel_mode_ok`, insufficient worker
            // cap, or `mpp_min_rows`) or Case 2 discarded a non-parallel `DistributedExec` plan.
            let physical_plan = mpp_plan.unwrap_or_else(|| {
                let serial_bytes = bytes_for_mode(LogicalPlanMode::Serial);
                build_with(&create_datafusion_session_context(), &serial_bytes)
            });
            explain_physical_plan(&physical_plan, explainer);
        }
    }

    fn begin_custom_scan(
        state: &mut CustomScanStateWrapper<Self>,
        estate: *mut pg_sys::EState,
        eflags: i32,
    ) {
        if eflags & (pg_sys::EXEC_FLAG_EXPLAIN_ONLY as i32) == 0 {
            for window_agg in state.custom_state().join_clause.window_aggs.iter() {
                window_agg.agg_def.refuse_non_default_visibility(estate);
            }
            unsafe {
                let planstate = state.planstate();
                // Always assign an ExprContext — heap filters, runtime
                // expressions, and pushed-down predicates may all need it.
                pg_sys::ExecAssignExprContext(estate, planstate);
                state.custom_state_mut().result_slot = Some(state.csstate.ss.ps.ps_ResultTupleSlot);

                // Assign child memory context for window aggs
                let window_agg_ctx = pg_sys::AllocSetContextCreateExtended(
                    (*estate).es_query_cxt,
                    c"ParadeDB Join Scan window aggs".as_ptr(),
                    pg_sys::ALLOCSET_DEFAULT_MINSIZE as usize,
                    pg_sys::ALLOCSET_DEFAULT_INITSIZE as usize,
                    pg_sys::ALLOCSET_DEFAULT_MAXSIZE as usize,
                );
                assert!(state.custom_state_mut().window_agg_ctx.is_none());
                state.custom_state_mut().window_agg_ctx = Some(window_agg_ctx);
            }
        }
    }

    fn rescan_custom_scan(state: &mut CustomScanStateWrapper<Self>) {
        Self::finish_mpp_execution(state, MppTeardown::Rescan);
        state.custom_state_mut().relations.clear();
        state.custom_state_mut().reset();
    }

    fn exec_custom_scan(state: &mut CustomScanStateWrapper<Self>) -> *mut pg_sys::TupleTableSlot {
        let mut launch_us = crate::postgres::customscan::mpp::glue::MppLaunchTiming::default();
        unsafe {
            if state.custom_state().datafusion_stream.is_none() {
                let mpp_budget = Self::maybe_solve_and_rebake(state);

                let runtime = PgTokioRuntime::new().unwrap();
                let mut join_clause = state.custom_state().join_clause.clone();
                let snapshot = state.csstate.ss.ps.state.as_ref().unwrap().es_snapshot;

                let plan_sources = join_clause.plan.sources();
                for (plan_position, source) in plan_sources.iter().enumerate() {
                    if source.scan_info.indexrelid != pg_sys::InvalidOid {
                        count_index_scan(&PgSearchRelation::open(source.scan_info.indexrelid));
                    }
                    let heaprelid = source.scan_info.heaprelid;
                    let heaprel = PgSearchRelation::open(heaprelid);
                    predicate_lock_read(&heaprel, snapshot);
                    let visibility_checker =
                        VisibilityChecker::with_rel_and_snap(&heaprel, snapshot);
                    let slot_owner = crate::postgres::resowner::ResourceOwnerStamp::current();
                    let fetch_slot = crate::postgres::utils::make_tuple_table_slot(
                        heaprel.rd_att,
                        &pg_sys::TTSOpsBufferHeapTuple,
                    );
                    state.custom_state_mut().relations.insert(
                        plan_position,
                        scan_state::RelationState {
                            _heaprel: heaprel,
                            visibility_checker,
                            fetch_slot,
                            slot_owner,
                            ctid_col_idx: None,
                            ffhelper: None,
                        },
                    );
                }

                // Clone plan_bytes to release the immutable borrow on `state`
                // before the mutable borrow in ensure_source_manifests below.
                let plan_bytes = state
                    .custom_state()
                    .logical_plan
                    .clone()
                    .expect("Logical plan is required");

                let source_manifests =
                    Self::build_source_manifests(state, &join_clause, &plan_sources);

                // For parameterized LIMIT/OFFSET, the planning-time logical plan has no Limit
                // node (and `Sort.fetch` holds a planning-time placeholder). Resolve the fetch
                // once; each planning pass below injects it into `Sort.fetch` / `__topk_agg`
                // and wraps the plan in `Limit` before physical planning so `RankJoinRule` and
                // `SegmentedTopKRule` detect `SortExec(fetch=K)`. Static cases were already
                // pushed in `build_clause_df`.
                let runtime_limit_offset = {
                    let estate = state.csstate.ss.ps.state;
                    join_clause
                        .limit_offset
                        .as_mut()
                        .filter(|lo| lo.has_any_param())
                        .map(|lo| {
                            let lo = lo
                                .resolve_mut(estate)
                                .expect("LIMIT must be resolvable from EState");
                            let fetch = lo
                                .static_limit()
                                .expect("static_limit must succeed after resolve_mut");
                            let skip = lo
                                .static_offset()
                                .expect("static_offset must succeed after resolve_mut");
                            (skip, fetch)
                        })
                };

                // Raw pointers precomputed so the planning closure below never borrows `state`.
                let runtime_context = state.csstate.ss.ps.ps_ExprContext;
                let build_plan =
                    |ctx: &datafusion::prelude::SessionContext| -> Arc<dyn ExecutionPlan> {
                        let logical_plan = deserialize_logical_plan_with_runtime(
                            &plan_bytes,
                            &ctx.task_ctx(),
                            // Plans build address-free (#5667): on the MPP path `launch_mpp`
                            // stamps the shared scan state into the built plan once the DSM
                            // exists; serial plans never have one.
                            None,
                            Some(runtime_context),
                            source_manifests.clone(),
                        )
                        .expect("Failed to deserialize logical plan");
                        let logical_plan =
                            bind_runtime_limit_offset(logical_plan, runtime_limit_offset);
                        runtime
                            .block_on(build_physical_plan(ctx, logical_plan))
                            .expect("Failed to create execution plan")
                    };

                let mpp_metrics =
                    MppMetricsCollection::from_instrument(state.csstate.ss.ps.instrument);
                let remote_candidate = mpp_budget.and_then(|base_budget| {
                    let has_unsupported = plan_sources.iter().any(|s| {
                        s.scan_info.mode.query().has_heap_filters()
                            || s.scan_info.vector_order_by.is_some()
                    });
                    if has_unsupported {
                        return None;
                    }
                    let target =
                        crate::postgres::customscan::mpp::remote_transport::resolve_remote_workers_for_current_db()?;
                    target.effective_budget(base_budget)
                });
                // Leader session context: on an MPP attempt, layer the distributed-planner
                // knobs over the Join profile so the resulting physical plan is a
                // `DistributedExec`, with the scan's participant ceiling as `target_partitions`.
                // The channel resolver is an execute-time concern; the exec session below
                // carries it once the workers are committed.
                let plan_ctx = if let Some((remote_budget, ref remote_urls)) = remote_candidate {
                    crate::postgres::customscan::mpp::remote_worker::build_remote_mpp_plan_context(
                        create_datafusion_session_context(),
                        remote_budget,
                        remote_urls,
                        mpp_metrics,
                    )
                } else if let Some(budget) = mpp_budget {
                    Self::build_mpp_plan_context(budget, mpp_metrics)
                } else {
                    create_serial_execution_context(mpp_metrics.is_enabled())
                };
                let t_plan = std::time::Instant::now();
                let plan = build_plan(&plan_ctx);
                launch_us.plan_us = t_plan.elapsed().as_micros() as u64;

                // Try remote TCP MPP first when configured and the plan has at least one
                // remote-eligible stage task; otherwise fall back cleanly to local DSM MPP (or
                // serial when `< 2` producer tasks).
                let remote_participants = remote_candidate.as_ref().map(|(b, _)| b.participants());
                let mut can_reuse_for_local_dsm = false;
                let remote_started = if let Some((remote_budget, remote_urls)) = remote_candidate {
                    if !mpp_plan_has_data_parallelism(&plan) {
                        Some(None)
                    } else {
                        let summary = crate::scan::execution_plan::prepare_remote_plan(&plan);
                        can_reuse_for_local_dsm = summary.can_reuse_for_local_dsm;
                        if !summary.has_unsupported_remote_features
                            && summary.has_remote_eligible_stage_task
                        {
                            let full_source_views: Vec<crate::index::mvcc::SegmentView> =
                                source_manifests
                                    .iter()
                                    .map(|m| m.segment_view_for_parallel_workers())
                                    .collect();
                            match crate::postgres::customscan::mpp::remote_worker::start_remote_mpp_leader(
                                create_datafusion_session_context(),
                                remote_budget,
                                remote_urls,
                                full_source_views,
                                Some(runtime_context),
                                summary.mutable_source_indices,
                                summary.remote_heap_oids,
                                &runtime,
                                Arc::clone(&state.custom_state().spilled),
                                mpp_metrics,
                            ) {
                                Ok((exec_ctx, leader)) => {
                                    launch_us.leader_setup_us = leader.timing.leader_setup_us;
                                    launch_us.workers = leader.timing.workers;
                                    launch_us.remote = true;
                                    state.custom_state_mut().mpp =
                                        MppLifecycle::remote_active(leader);
                                    Some(Some((exec_ctx, plan.clone())))
                                }
                                Err(err) => {
                                    pgrx::warning!(
                                        "remote TCP MPP startup failed, falling back to local MPP: {err}"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    }
                } else {
                    None
                };

                // On a launch fallback (nothing to distribute, or too few attached workers) no
                // workers remain and the `DistributedExec` shape has no mesh to read from, so
                // replan serially.
                let (ctx, plan) = match remote_started {
                    Some(Some(remote_pair)) => remote_pair,
                    Some(None) => {
                        // Plan has `< 2` producer tasks: skip local DSM launch and replan serially.
                        let serial_ctx = create_serial_execution_context(mpp_metrics.is_enabled());
                        let fallback_bytes =
                            Self::rebake_logical_plan(state, LogicalPlanMode::Serial);
                        let logical_plan = deserialize_logical_plan_with_runtime(
                            &fallback_bytes,
                            &serial_ctx.task_ctx(),
                            None,
                            Some(runtime_context),
                            source_manifests.clone(),
                        )
                        .expect("Failed to deserialize serial fallback logical plan");
                        let logical_plan =
                            bind_runtime_limit_offset(logical_plan, runtime_limit_offset);
                        let plan = runtime
                            .block_on(build_physical_plan(&serial_ctx, logical_plan))
                            .expect("Failed to create execution plan from serial fallback");
                        let custom_state = state.custom_state_mut();
                        custom_state.mpp = MppLifecycle::Disabled;
                        custom_state.logical_plan = Some(bytes::Bytes::from(fallback_bytes));
                        custom_state.logical_plan_mode = LogicalPlanMode::Serial;
                        (serial_ctx, plan)
                    }
                    None => {
                        if let Some(budget) = mpp_budget {
                            // If `plan` was built under `RemotePlanConfig` and declined remote
                            // execution, rebuild for local DSM MPP only when scan states or
                            // partition counts diverged from local DSM planning.
                            let local_plan = if plan_ctx
                                .state()
                                .config()
                                .get_extension::<crate::scan::execution_plan::RemotePlanConfig>()
                                .is_some()
                                && !(can_reuse_for_local_dsm
                                    && remote_participants == Some(budget.participants()))
                            {
                                let local_plan_ctx =
                                    Self::build_mpp_plan_context(budget, mpp_metrics);
                                build_plan(&local_plan_ctx)
                            } else {
                                plan
                            };
                            match Self::launch_mpp(state, budget, &local_plan, &runtime) {
                                Some(mut leader) => {
                                    let exec_ctx = build_mpp_exec_context(
                                        create_datafusion_session_context(),
                                        &mut leader,
                                        &runtime,
                                        Arc::clone(&state.custom_state().spilled),
                                        mpp_metrics,
                                    );
                                    launch_us.prepare_us = leader.timing.prepare_us;
                                    launch_us.attach_us = leader.timing.attach_us;
                                    launch_us.leader_setup_us = leader.timing.leader_setup_us;
                                    launch_us.workers = leader.timing.workers;
                                    state.custom_state_mut().mpp = MppLifecycle::active(leader);
                                    (exec_ctx, local_plan)
                                }
                                None => {
                                    // Short-launch decline: rebuild the logical plan with serial provider
                                    // metadata and mark `mpp` `Disabled` so later rescans stay serial
                                    // instead of retrying worker launch. Merely changing SessionContext
                                    // would replan the existing MPP-shaped logical providers without
                                    // rewriting their source fields.
                                    let serial_ctx =
                                        create_serial_execution_context(mpp_metrics.is_enabled());
                                    let fallback_bytes =
                                        Self::rebake_logical_plan(state, LogicalPlanMode::Serial);
                                    let logical_plan = deserialize_logical_plan_with_runtime(
                                        &fallback_bytes,
                                        &serial_ctx.task_ctx(),
                                        None,
                                        Some(runtime_context),
                                        source_manifests.clone(),
                                    )
                                    .expect("Failed to deserialize serial fallback logical plan");
                                    let logical_plan = bind_runtime_limit_offset(
                                        logical_plan,
                                        runtime_limit_offset,
                                    );
                                    let plan = runtime
                                        .block_on(build_physical_plan(&serial_ctx, logical_plan))
                                        .expect(
                                            "Failed to create execution plan from serial fallback",
                                        );
                                    // Keep custom_state's logical_plan in sync: a later rescan reads it
                                    // (see maybe_solve_and_rebake / JoinScanState::reset), and it should
                                    // reflect the serial shape actually executed here, not the MPP-shaped
                                    // bytes this fallback declined to use.
                                    let custom_state = state.custom_state_mut();
                                    custom_state.mpp = MppLifecycle::Disabled;
                                    custom_state.logical_plan =
                                        Some(bytes::Bytes::from(fallback_bytes));
                                    custom_state.logical_plan_mode = LogicalPlanMode::Serial;
                                    (serial_ctx, plan)
                                }
                            }
                        } else {
                            (plan_ctx, plan)
                        }
                    }
                };

                for (plan_position, rel_state) in state.custom_state_mut().relations.iter_mut() {
                    if let Some(resolver) =
                        crate::scan::execution_plan::find_ctid_resolver_for_plan_position(
                            &plan,
                            *plan_position,
                        )
                    {
                        rel_state.ffhelper = Some(resolver.ffhelper);
                    }
                }

                let task_ctx = build_task_context(
                    &ctx,
                    &plan,
                    pg_sys::work_mem as usize * 1024,
                    pg_sys::hash_mem_multiplier,
                    crate::postgres::customscan::datafusion::spill::notify_atomic_bool(Arc::clone(
                        &state.custom_state().spilled,
                    )),
                );
                let t_exec = std::time::Instant::now();
                state.custom_state_mut().physical_task_ctx = Some(Arc::clone(&task_ctx));
                let stream = {
                    let _guard = runtime.enter();
                    plan.execute(0, task_ctx)
                        .expect("Failed to execute DataFusion plan")
                };
                launch_us.exec_us = t_exec.elapsed().as_micros() as u64;

                // Retain the executed plan so EXPLAIN ANALYZE can extract metrics. Record the
                // launch timing only when the query actually ran distributed (workers attached);
                // a serial fallback never reaches `Launched` and leaves `workers` at zero.
                if state.custom_state().mpp.is_active() {
                    state.custom_state_mut().launch_timing = Some(launch_us);
                    state.custom_state_mut().stream_built_at = Some(std::time::Instant::now());
                }
                state.custom_state_mut().physical_plan = Some(plan.clone());

                let schema = plan.schema();
                for (i, field) in schema.fields().iter().enumerate() {
                    if let Ok(ctid_col) = CtidColumn::try_from(field.name().as_str()) {
                        let plan_position = ctid_col.plan_position();
                        if let Some(rel_state) =
                            state.custom_state_mut().relations.get_mut(&plan_position)
                        {
                            rel_state.ctid_col_idx = Some(i);
                        }
                    }
                }

                #[cfg(debug_assertions)]
                {
                    crate::scan::execution_plan::visit_scan_nodes(&plan, &mut |scan| {
                        if let Some(pos) = scan.deferred_ctid_plan_position() {
                            debug_assert!(
                                state
                                    .custom_state()
                                    .relations
                                    .get(&pos)
                                    .and_then(|r| r.ffhelper.as_ref())
                                    .is_some(),
                                "JoinScan: relation at plan_position {pos} has deferred CTIDs but missing FFHelper on RelationState"
                            );
                        }
                    });
                }

                let plan_sources = state.custom_state().join_clause.plan.sources();
                let output_batch_col_indices: Vec<Option<usize>> = state
                    .custom_state()
                    .output_columns
                    .iter()
                    .enumerate()
                    .map(|(out_idx, col_info)| match col_info {
                        privdat::OutputColumnInfo::Score { .. } => {
                            let col_alias = format!("col_{}", out_idx + 1);
                            schema.index_of(&col_alias).ok()
                        }
                        privdat::OutputColumnInfo::Unnested {
                            source_rti,
                            field_name,
                            ..
                        } => {
                            let col_alias = format!("col_{}", out_idx + 1);
                            if let Ok(idx) = schema.index_of(&col_alias) {
                                Some(idx)
                            } else if let Some(source) =
                                plan_sources.iter().find(|s| s.contains_rti(source_rti.0))
                            {
                                let alias = RelationAlias::new(source.scan_info.alias.as_deref())
                                    .execution(source.plan_position);
                                let unnested_col_name = format!("{}_{}", alias, field_name);
                                schema
                                    .index_of(&unnested_col_name)
                                    .ok()
                                    .or_else(|| schema.index_of(field_name).ok())
                            } else {
                                schema.index_of(field_name).ok()
                            }
                        }
                        privdat::OutputColumnInfo::Expression
                        | privdat::OutputColumnInfo::WindowAgg { .. } => {
                            let col_alias = format!("col_{}", out_idx + 1);
                            schema.index_of(&col_alias).ok()
                        }
                        privdat::OutputColumnInfo::Var { .. }
                        | privdat::OutputColumnInfo::Pruned => None,
                    })
                    .collect();
                state.custom_state_mut().output_batch_col_indices = output_batch_col_indices;
                state.custom_state_mut().runtime = Some(runtime);
                state.custom_state_mut().datafusion_stream = Some(stream);
            }

            loop {
                if let Some(batch) = &state.custom_state().current_batch {
                    if state.custom_state().batch_index < batch.num_rows() {
                        let idx = state.custom_state().batch_index;
                        state.custom_state_mut().batch_index += 1;
                        if let Some(slot) = Self::build_result_tuple(state, idx) {
                            return slot;
                        }
                        continue;
                    }
                    state.custom_state_mut().current_batch = None;
                }

                let next_batch = {
                    let custom_state = state.custom_state_mut();
                    block_on_next(
                        custom_state.runtime.as_ref().unwrap(),
                        custom_state.datafusion_stream.as_mut().unwrap(),
                    )
                };

                match next_batch {
                    Some(Ok(mut batch)) => {
                        // First distributed batch out: fold the worker decode, first scan, and
                        // network hop into the launch timing.
                        if let Some(built) = state.custom_state().stream_built_at {
                            if let Some(t) = state.custom_state_mut().launch_timing.as_mut()
                                && t.first_frame_us == 0
                            {
                                t.first_frame_us = built.elapsed().as_micros() as u64;
                            }
                            state.custom_state_mut().stream_built_at = None;
                        }
                        Self::resolve_batch_ctids(&mut batch, &state.custom_state().relations);
                        state.custom_state_mut().current_batch = Some(batch);
                        state.custom_state_mut().batch_index = 0;
                    }
                    Some(Err(e)) => report_execution_error(
                        "Join Scan",
                        state.custom_state().physical_task_ctx.as_deref(),
                        &e,
                    ),
                    None => return std::ptr::null_mut(),
                }
            }
        }
    }

    fn shutdown_custom_scan(state: &mut CustomScanStateWrapper<Self>) {
        let cs = state.custom_state_mut();
        shutdown_mpp_scan(
            &mut cs.datafusion_stream,
            cs.runtime.as_ref(),
            cs.physical_plan.as_ref(),
            &mut cs.mpp,
            &cs.spilled,
        );
    }

    fn end_custom_scan(state: &mut CustomScanStateWrapper<Self>) {
        Self::finish_mpp_execution(state, MppTeardown::EndScan);

        // Clean up resources
        state.custom_state_mut().relations.clear();
        state.custom_state_mut().result_slot = None;
        // Explicitly drop source manifests to release the Tantivy segment pins at the
        // intended lifetime boundary (end of scan), mirroring basescan's pattern of
        // explicitly dropping search_reader in end_custom_scan.
        drop(std::mem::take(
            &mut state.custom_state_mut().source_manifests,
        ));
    }
}

/// Ensure all non-score `Var` nodes and `pdb.score(...)` subexpressions referenced by
/// `expr` are present in `tlist` so PostgreSQL's `set_customscan_references` can rewrite
/// them to `INDEX_VAR` references into the scan slot.
unsafe fn add_vars_and_scores_to_tlist(
    expr: *mut pg_sys::Node,
    tlist: &mut PgList<pg_sys::TargetEntry>,
) {
    if expr.is_null() {
        return;
    }

    expr.walk(|node| {
        if matches!(
            (*node).type_,
            pg_sys::NodeTag::T_PlaceHolderVar | pg_sys::NodeTag::T_FuncExpr
        ) {
            let stripped = crate::postgres::utils::strip_wrappers(node);
            if get_score_func_rti(stripped.cast()).is_some() {
                let already_present = tlist
                    .iter_ptr()
                    .any(|te| pg_sys::equal((*te).expr.cast(), node.cast()));
                if !already_present {
                    let resno = tlist.len() as pg_sys::AttrNumber + 1;
                    let new_score = pg_sys::copyObjectImpl(node.cast()).cast::<pg_sys::Expr>();
                    let te = pg_sys::makeTargetEntry(new_score, resno, std::ptr::null_mut(), true);
                    tlist.push(te);
                }
                return crate::postgres::node::WalkControl::SkipChildren;
            }
        }

        if let Some(var_ptr) = nodecast!(Var, node) {
            crate::postgres::utils::push_var_to_tlist_if_absent(var_ptr, tlist);
            return crate::postgres::node::WalkControl::SkipChildren;
        }

        crate::postgres::node::WalkControl::Continue
    });
}

/// Walk a target list and classify each entry into the corresponding
/// [`privdat::OutputColumnInfo`]: a `Var` resolves to a plan position via the
/// join clause, a `paradedb.score()` call becomes a `Score` sentinel, and any
/// expression that cannot be located emits `Pruned`.
unsafe fn compute_output_columns(
    join_clause: &JoinCSClause,
    original_tlist: *mut pg_sys::List,
    root: *mut pg_sys::PlannerInfo,
) -> Vec<privdat::OutputColumnInfo> {
    let mut output_columns = Vec::new();
    let original_entries = PgList::<pg_sys::TargetEntry>::from_pg(original_tlist);

    for te in original_entries.iter_ptr() {
        let te = &(*te);
        if join_clause.pg_projected_resnos.contains(&te.resno) {
            output_columns.push(privdat::OutputColumnInfo::Pruned);
            continue;
        }

        let check_expr = crate::postgres::utils::strip_wrappers(te.expr.cast());
        if (*check_expr).type_ == pg_sys::NodeTag::T_Var {
            let var = check_expr as *mut pg_sys::Var;
            let rti = (*var).varno as pg_sys::Index;
            let attno = (*var).varattno;
            if let Some(plan_position) = join_clause.plan_position(root.into(), rti, attno) {
                output_columns.push(privdat::OutputColumnInfo::Var {
                    plan_position,
                    rti,
                    original_attno: attno,
                });
            } else if let Some(unnest_info) = join_clause.plan.find_lateral_unnest(rti) {
                output_columns.push(privdat::OutputColumnInfo::Unnested {
                    function_rti: unnest_info.function_rti,
                    source_rti: unnest_info.source_rti,
                    field_name: unnest_info.field_name.clone(),
                });
            } else {
                // Var references a relation pruned by an internal Semi/Anti
                // join (e.g., the inner side of a flattened EXISTS).
                // PostgreSQL's reltarget may include these Vars even though
                // they are not accessible after the Semi/Anti. Emit NULL;
                // these positions are not read by downstream processing.
                output_columns.push(privdat::OutputColumnInfo::Pruned);
            }
        } else if let Some(rti) = get_score_func_rti(check_expr.cast()) {
            if let Some(source) = join_clause
                .plan
                .sources()
                .iter()
                .find(|s| s.contains_rti(rti))
            {
                output_columns.push(privdat::OutputColumnInfo::Score {
                    plan_position: source.plan_position,
                    rti,
                });
            } else {
                output_columns.push(privdat::OutputColumnInfo::Pruned);
            }
        } else if is_supported_window_agg_node(check_expr) {
            let agg_index = join_clause
                .window_aggs
                .find_index(window_func::WindowAggId::bare(te.resno))
                .expect(
                    "At this point, any window agg found should have successfully been extracted and be findable",
                );
            output_columns.push(privdat::OutputColumnInfo::WindowAgg { agg_index });
        } else {
            output_columns.push(privdat::OutputColumnInfo::Pruned);
        }
    }

    output_columns
}

/// Build `private_data.join_clause.output_projection` from the scan target
/// list.
///
/// Projects each output column with metadata enriched from
/// `distinct_columns_are_fast_fields` when DISTINCT is active so that DataFusion
/// can group by and evaluate expressions directly.
unsafe fn build_output_projection(
    private_data: &mut PrivateData,
    original_entries: &PgList<pg_sys::TargetEntry>,
    root: *mut pg_sys::PlannerInfo,
) {
    let parse = (*root).parse;

    // Build output_projection, enriching expression entries with metadata when
    // DISTINCT is active.
    //
    // TODO: This is the second call to distinct_columns_are_fast_fields
    // in the same planning phase (first in validate_and_build_clause). Both
    // calls walk the same parse tree. Consider caching the result in a
    // planning-phase-scoped structure to avoid redundant work.
    let distinct_entries = if private_data.join_clause.has_distinct {
        distinct_columns_are_fast_fields(root, &private_data.join_clause.plan)
    } else {
        None
    };

    // Map ResolvedExpr to output columns by walking the parse tree's
    // target list (which has original expressions and valid ressortgroupref).
    // For ALL entries (Column, Score, Expression), use the parse-tree
    // varnos so that distinct_col_map keys are consistent with
    // extract_orderby's pathkey varnos.
    let mut distinct_expr_map: Vec<(*mut pg_sys::Node, &planning::ResolvedExpr)> = Vec::new();
    if let Some(ref entries) = distinct_entries {
        let parse_tlist = PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList);
        let distinct_list = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).distinctClause);

        for (clause_ptr, entry) in distinct_list.iter_ptr().zip(entries.iter()) {
            if matches!(entry, planning::ResolvedExpr::WindowConstant) {
                // global window functions return the same value for every row, so they don't affect
                // DISTINCT output. skip them
                continue;
            }
            let tle_ref = (*clause_ptr).tleSortGroupRef;
            if let Some(parse_te) = parse_tlist
                .iter_ptr()
                .find(|te| (**te).ressortgroupref == tle_ref)
            {
                let parse_expr = crate::postgres::utils::strip_wrappers((*parse_te).expr.cast());
                distinct_expr_map.push((parse_expr, entry));
            }
        }
    }

    let scan_target_entries: Vec<*mut pg_sys::TargetEntry> = original_entries.iter_ptr().collect();
    let mut claimed_distinct: Vec<bool> = vec![false; distinct_expr_map.len()];
    let mut resolved_entries: Vec<Option<planning::ResolvedExpr>> =
        vec![None; scan_target_entries.len()];

    // Direct AST equality matching against resolved DISTINCT entries.
    // Handles plain columns, scores, expressions, and unnested columns.
    for (scan_idx, te) in scan_target_entries.iter().copied().enumerate() {
        let scan_expr = crate::postgres::utils::strip_wrappers((*te).expr.cast());
        for (dist_idx, (parse_expr, entry)) in distinct_expr_map.iter().enumerate() {
            if !claimed_distinct[dist_idx] && pg_sys::equal(scan_expr.cast(), (*parse_expr).cast())
            {
                claimed_distinct[dist_idx] = true;
                resolved_entries[scan_idx] = Some((*entry).clone());
                break;
            }
        }
    }

    // For non-DISTINCT entries (or entries not matched above), resolve any expressions
    // so DataFusion can evaluate them and exec_custom_scan can project their results.
    for (scan_idx, te) in scan_target_entries.iter().copied().enumerate() {
        let te = &(*te);
        if resolved_entries[scan_idx].is_some() {
            continue;
        }
        if private_data
            .join_clause
            .pg_projected_resnos
            .contains(&te.resno)
        {
            continue;
        }
        // Bare window aggregates are emitted by the direct window-output
        // path (ChildProjection::WindowAgg); re-resolving them here would
        // divert integer-typed ones onto the expression/UDF path, and
        // NUMERIC-wintype ones don't resolve at all (leaving them Pruned,
        // which projects NULL).
        if matches!(
            private_data.output_columns[scan_idx],
            privdat::OutputColumnInfo::WindowAgg { .. }
        ) {
            continue;
        }
        let scan_expr = crate::postgres::utils::strip_wrappers(te.expr.cast());
        if (*scan_expr).type_ != pg_sys::NodeTag::T_Var
            && get_score_func_rti(scan_expr.cast()).is_none()
            && let Ok(resolved) = planning::resolve_target_entry_expr(
                scan_expr,
                root,
                &private_data.join_clause.plan,
                false,
            )
        {
            resolved_entries[scan_idx] = Some(resolved);
        }
    }

    for (scan_idx, resolved) in resolved_entries.iter().enumerate() {
        if let Some(
            planning::ResolvedExpr::Expression { .. }
            | planning::ResolvedExpr::IndexedExpression { .. },
        ) = resolved
        {
            private_data.output_columns[scan_idx] = privdat::OutputColumnInfo::Expression;
        }
    }

    // `add_vars_to_tlist` / `add_vars_and_scores_to_tlist` may have appended extra `Var` and
    // `pdb.score()` entries after `scan_target_entries` for `custom_exprs` or `pg_projected_resnos`.
    // Only extend `output_projection` through the last appended `Score` (so its `col_{idx + 1}`
    // alias lines up with `output_columns[idx]`): projecting trailing `Var`s would add extra
    // `NULL AS col_N` columns to DataFusion's `ProjectionExec` and `DISTINCT` `GROUP BY` keys.
    let num_projected_columns = private_data
        .output_columns
        .iter()
        .rposition(|c| matches!(c, privdat::OutputColumnInfo::Score { .. }))
        .map_or(scan_target_entries.len(), |last_score_idx| {
            (last_score_idx + 1).max(scan_target_entries.len())
        });

    private_data.join_clause.output_projection = Some(
        private_data
            .output_columns
            .iter()
            .take(num_projected_columns)
            .enumerate()
            .map(|(idx, info)| {
                // If this column belongs to a relation pruned from output (e.g. the RHS
                // of an Anti Join), do not construct projection expressions referencing
                // the pruned source, as it does not exist in the physical scan plan.
                if matches!(info, privdat::OutputColumnInfo::Pruned) {
                    return info.into();
                }
                if idx >= scan_target_entries.len() {
                    return match info {
                        privdat::OutputColumnInfo::Score { rti, .. } => {
                            build::ChildProjection::Score { rti: *rti }
                        }
                        _ => (&privdat::OutputColumnInfo::Pruned).into(),
                    };
                }
                let resolved = &resolved_entries[idx];
                let te = &scan_target_entries[idx];
                match resolved {
                    Some(planning::ResolvedExpr::Expression {
                        expr_node,
                        input_vars,
                        result_type,
                        window_deps,
                    }) => {
                        // Embedded window functions cannot survive into the
                        // serialized expression (the executor cannot evaluate
                        // a WindowFunc outside a WindowAgg node): serialize a
                        // copy with each one replaced by a sentinel Var that
                        // resolves to the window step's output column.
                        let expr_for_serialization = if window_deps.is_empty() {
                            (*expr_node).cast::<pg_sys::Node>()
                        } else {
                            window_func::rewrite_window_funcs_to_sentinels(
                                (*expr_node).cast(),
                                (**te).resno,
                                &private_data.join_clause.window_aggs,
                            )
                        };
                        let expr_string = crate::postgres::deparse::node_to_string_owned(
                            expr_for_serialization.cast(),
                        );
                        let primary_rti = input_vars.first().map_or(0, |v| v.rti);
                        build::ChildProjection::Expression {
                            rti: primary_rti,
                            pg_expr_string: expr_string,
                            input_vars: input_vars.clone(),
                            result_type_oid: *result_type,
                        }
                    }
                    Some(planning::ResolvedExpr::Column { rti, attno }) => match info {
                        privdat::OutputColumnInfo::Unnested { .. } => info.into(),
                        _ => build::ChildProjection::Column {
                            rti: *rti,
                            attno: *attno,
                        },
                    },
                    Some(planning::ResolvedExpr::Score { rti }) => {
                        build::ChildProjection::Score { rti: *rti }
                    }
                    Some(planning::ResolvedExpr::IndexedExpression { rti, field_name }) => {
                        build::ChildProjection::IndexedExpression {
                            rti: *rti,
                            field_name: field_name.clone(),
                        }
                    }
                    Some(planning::ResolvedExpr::PgProjected)
                    | Some(planning::ResolvedExpr::WindowConstant)
                    | None => info.into(),
                }
            })
            .collect(),
    );
}

/// Build the DataFusion logical plan for the JoinScan in `mode`, serialize it, and store
/// the bytes and mode inside `private_data` so the executor can rehydrate it during scan startup.
fn bake_logical_plan(
    private_data: &mut PrivateData,
    custom_exprs: *mut pg_sys::List,
    mode: LogicalPlanMode,
) {
    let runtime = PgTokioRuntime::new().expect("Failed to create tokio runtime");
    let logical_plan = runtime
        .block_on(build_joinscan_logical_plan(
            &private_data.join_clause,
            &*private_data,
            custom_exprs,
            mode,
        ))
        .expect("Failed to build DataFusion logical plan");
    private_data.logical_plan = Some(
        serialize_logical_plan(&logical_plan).expect("Failed to serialize DataFusion logical plan"),
    );
    private_data.logical_plan_mode = mode;
}

/// Walk `node` and build an `InputVarInfo` for every base-relation Var
/// referenced, capturing type metadata from the live Var pointer so execution
/// doesn't need catalog lookups. Uses `pull_var_clause` (same as the DISTINCT
/// extraction path in `planning.rs`) to recurse through all wrappers.
pub(crate) unsafe fn collect_input_vars(node: *mut pg_sys::Node) -> Vec<build::InputVarInfo> {
    const PVC_RECURSE_ALL: i32 = (pg_sys::PVC_RECURSE_AGGREGATES
        | pg_sys::PVC_RECURSE_WINDOWFUNCS
        | pg_sys::PVC_RECURSE_PLACEHOLDERS) as i32;
    let var_list = pg_sys::pull_var_clause(node, PVC_RECURSE_ALL);
    let vars = PgList::<pg_sys::Var>::from_pg(var_list);
    let mut result = Vec::with_capacity(vars.len());
    let mut seen = crate::api::HashSet::default();
    for var_ptr in vars.iter_ptr() {
        let rti = (*var_ptr).varno as pg_sys::Index;
        let attno = (*var_ptr).varattno;
        // Skip non-base-relation Vars and whole-row references.
        if rti == 0 || rti >= pg_sys::INNER_VAR as pg_sys::Index || attno <= 0 {
            continue;
        }
        if !seen.insert((rti, attno)) {
            continue;
        }
        result.push(build::InputVarInfo {
            rti,
            attno,
            type_oid: (*var_ptr).vartype,
            typmod: (*var_ptr).vartypmod,
            collation: (*var_ptr).varcollid,
        });
    }
    result
}

/// Append every entry in `best_path.custom_private` (skipping index 0, which
/// holds the serialized `PrivateData`) onto `list`. Used twice in
/// `plan_custom_path`: once to splice the trailing restrictlist clauses onto
/// `node.custom_exprs`, and once to preserve them when re-serializing
/// `PrivateData` back into `node.custom_private`.
unsafe fn splice_path_private_into_list(
    list: *mut pg_sys::List,
    best_path: *mut pg_sys::CustomPath,
) -> *mut pg_sys::List {
    let mut combined = PgList::<pg_sys::Node>::from_pg(list);
    let path_private_full = PgList::<pg_sys::Node>::from_pg((*best_path).custom_private);
    // Skip index 0 (PrivateData)
    for i in 1..path_private_full.len() {
        if let Some(node_ptr) = path_private_full.get_ptr(i) {
            combined.push(node_ptr);
        }
    }
    combined.into_pg()
}

impl JoinScan {
    /// Body of `<Self as CustomScan>::create_custom_path` in `?`-style.
    /// The Ok variant returns the assembled `CustomPath` plus the alias list
    /// (for the "successful" mark) and the trailing multi-table clauses to
    /// splice onto `custom_private`. The Err variants distinguish silent
    /// gates (`Quiet`) from validation failures that should emit a planner
    /// warning (`Warn { reason, aliases }`) and from those that fail the query
    /// (`Error`).
    unsafe fn try_build_join_custom_path(
        builder: &CustomPathBuilder<Self>,
    ) -> Result<BuiltJoinPath, JoinPathDecline> {
        let args = builder.args();
        let root = args.root;
        let input_rel = args.input_rel;
        let output_rel = args.output_rel;

        if root.is_null() || (*root).parse.is_null() || input_rel.is_null() || output_rel.is_null()
        {
            return Err(JoinPathDecline::Quiet);
        }
        let parse = (*root).parse;
        let input_rel = &*input_rel;

        // Decline if the query has aggs, grouping, row locking (e.g. FOR UPDATE,
        // which grouping_planner wraps in LockRows prior to UPPERREL_FINAL), non-SELECT commands,
        // or set operations. Window functions are NOT declined here: the scan
        // absorbs global window aggregates (#5637), and unsupported window
        // shapes decline with a reason in `validate_and_build_clause`.
        if (*parse).hasAggs
            || !(*parse).groupClause.is_null()
            || !(*parse).rowMarks.is_null()
            || (*parse).commandType != pg_sys::CmdType::CMD_SELECT
            || !(*parse).setOperations.is_null()
        {
            return Err(JoinPathDecline::Quiet);
        }

        // `input_rel` is the last upper rel below FINAL, so its own paths are
        // still live; the join rel's `cheapest_total_path` may not be.
        let Some(lower_path) = planning::find_live_lower_path(root, input_rel) else {
            return Err(JoinPathDecline::Quiet);
        };
        let lower_rel = &*(*lower_path).parent;

        let sources = datafusion_build::collect_join_agg_sources(root, lower_rel);
        if sources.is_empty() {
            return Err(JoinPathDecline::Quiet);
        }

        // Silent gates: check for lateral unnest or at least 2 sources.
        let has_lateral_unnest = sources.len() == 1
            && (1..(*root).simple_rel_array_size).any(|rti| {
                crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                    root,
                    FunctionRti(rti as pg_sys::Index),
                )
                .is_some_and(|u| u.source_rti.0 == sources[0].heap_rti)
            });

        // Tantivy cannot aggregate a `uuid` stored as bytes, so this scan computes the window
        // on one table too.
        let uuid_window_field = (sources.len() == 1)
            .then(|| uuid_bytes_window_field(parse, sources[0].heaprel.oid()))
            .flatten();

        if sources.len() < 2 && !has_lateral_unnest && uuid_window_field.is_none() {
            return Err(JoinPathDecline::Quiet);
        }

        // Check if any table has a ParadeDB index. If none do, quiet decline.
        if !datafusion_build::has_any_paradedb_index(&sources) {
            return Err(JoinPathDecline::Quiet);
        }

        let aliases: Vec<String> = sources
            .iter()
            .map(|s| RelationAlias::new(s.alias.as_deref()).warning_context(s.heaprel.oid()))
            .collect();

        let decline = |reason| {
            // No other scan computes the window, and PostgreSQL cannot.
            if let Some(field) = &uuid_window_field
                && let Some(schema) = sources[0].schema()
            {
                let message = QueryError::uuid_has_no_text(&schema, field).to_string();
                return JoinPathDecline::Error { message, reason };
            }
            JoinPathDecline::Warn {
                reason,
                aliases: aliases.clone(),
            }
        };

        // All tables in the join must have ParadeDB indexes.
        if !datafusion_build::all_have_paradedb_index(&sources) {
            return Err(decline(JoinDeclineReason::new(
                "JoinScan not used: at least one relation lacks a ParadeDB index",
            )));
        }

        // Inspect lower join path predicates
        let path_info = match datafusion_build::check_join_path_predicates(
            root, lower_path, &sources,
        ) {
            datafusion_build::JoinPathPredicateCheck::Complete(info) => info,
            datafusion_build::JoinPathPredicateCheck::Unsupported(reason) => {
                return Err(decline(JoinDeclineReason::new(format!(
                    "JoinScan not used: {}",
                    reason.detail()
                ))));
            }
            datafusion_build::JoinPathPredicateCheck::IncompletePath(_) => {
                return Err(decline(JoinDeclineReason::new(
                    "JoinScan not used: the selected lower join path cannot be inspected completely",
                )));
            }
        };

        // Extract join tree from parse
        let (plan, multi_table_clauses) = datafusion_build::extract_join_tree_from_parse(
            root, &sources, path_info,
        )
        .map_err(|e| {
            decline(JoinDeclineReason::new(
                e.text(|reason| format!("JoinScan not used: {reason}")),
            ))
        })?;

        // Need at least one search predicate in the plan (unless enable_custom_scan_without_operator is set).
        // Quietly decline before validating clauses or join shapes to avoid false-alarm planner warnings.
        // The planner can simplify the operator out of the quals, so the query as written counts too.
        if !crate::gucs::enable_custom_scan_without_operator()
            && uuid_window_field.is_none()
            && !plan.has_search_predicate()
            && !sources
                .iter()
                .any(|source| search_operator_relations::applies_to(root, source.heap_rti))
        {
            return Err(JoinPathDecline::Quiet);
        }

        let unsupported = plan.unsupported_join_types();
        if !unsupported.is_empty() {
            return Err(decline(
                JoinDeclineReason::new("JoinScan not used: unsupported join type").with_details(
                    unsupported
                        .iter()
                        .map(|t| t.to_string().to_uppercase())
                        .collect(),
                ),
            ));
        }

        let has_distinct = !(*parse).distinctClause.is_null();

        let (mut join_clause, limit_offset) =
            Self::validate_and_build_clause(root, plan, has_distinct).map_err(decline)?;
        join_clause.plan.prune_redundant_transitive_equi_keys();

        let path = Self::finalize_clause_into_path(
            root,
            output_rel,
            join_clause,
            &limit_offset,
        )
        .ok_or_else(|| {
            decline(JoinDeclineReason::new(
                "JoinScan not used: ORDER BY column is not available in the joined output schema",
            ))
        })?;

        Ok(BuiltJoinPath {
            path,
            aliases,
            multi_table_clauses,
        })
    }

    /// Resolves any deferred CTIDs (which are stored as packed DocAddresses) in `batch` into real
    /// PostgreSQL CTIDs.
    ///
    /// For each active `ctid_{plan_position}` column in the batch:
    /// - If all values are already resolved CTIDs (or NULLs), does nothing.
    /// - Otherwise, groups unresolved DocAddresses by segment ordinal, performs batch lookups via
    ///   the relation's `FFHelper`, and replaces the column with fully resolved CTIDs.
    fn resolve_batch_ctids(
        batch: &mut RecordBatch,
        relations: &crate::api::HashMap<usize, scan_state::RelationState>,
    ) {
        if batch.num_rows() == 0 {
            return;
        }

        let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
        let mut modified = false;

        for (plan_position, rel_state) in relations {
            let Some(col_idx) = rel_state.ctid_col_idx else {
                continue;
            };
            let Some(ctid_array) = columns[col_idx].as_any().downcast_ref::<UInt64Array>() else {
                continue;
            };

            let tagged_rows: Vec<(usize, tantivy::DocAddress)> = (0..ctid_array.len())
                .filter_map(|row_idx| {
                    if !ctid_array.is_null(row_idx)
                        && let Some(doc_addr) =
                            DeferredCtid(ctid_array.value(row_idx)).doc_address()
                    {
                        Some((row_idx, doc_addr))
                    } else {
                        None
                    }
                })
                .collect();

            if tagged_rows.is_empty() {
                continue;
            }

            let ffhelper = rel_state.ffhelper.as_ref().unwrap_or_else(|| {
                panic!(
                    "FFHelper must be present on RelationState for plan_position {plan_position} \
                     to resolve deferred CTIDs"
                )
            });

            let mut new_values = ctid_array.values().to_vec();

            crate::index::fast_fields_helper::for_each_segment(
                ffhelper.num_segments(),
                tagged_rows.into_iter(),
                |seg_ord, rows| {
                    let doc_ids: Vec<tantivy::DocId> =
                        rows.iter().map(|(_, doc_id)| *doc_id).collect();
                    let mut fetched_ctids = vec![None; doc_ids.len()];
                    ffhelper.ctid(seg_ord).as_u64s(&doc_ids, &mut fetched_ctids);

                    for ((row_idx, _), maybe_ctid) in rows.into_iter().zip(fetched_ctids) {
                        let ctid = maybe_ctid.unwrap_or_else(|| {
                            panic!(
                                "CTID fast field missing for visible doc in segment {seg_ord}, plan_position {plan_position}"
                            )
                        });
                        new_values[row_idx] = ctid;
                    }
                    Ok(())
                },
            )
            .expect("for_each_segment failed during CTID resolution");

            let new_array =
                UInt64Array::new(ScalarBuffer::from(new_values), ctid_array.nulls().cloned());
            columns[col_idx] = Arc::new(new_array) as ArrayRef;
            modified = true;
        }

        if modified {
            *batch = RecordBatch::try_new(batch.schema(), columns)
                .expect("Failed to rebuild RecordBatch after resolving deferred CTIDs");
        }
    }

    /// Build a result tuple from the current joined row.
    ///
    /// # Arguments
    /// * `state` - The custom scan state
    /// * `row_idx` - The index of the row in the current batch (for score lookup)
    unsafe fn build_result_tuple(
        state: &mut CustomScanStateWrapper<Self>,
        row_idx: usize,
    ) -> Option<*mut pg_sys::TupleTableSlot> {
        let projecting = !state
            .custom_state()
            .join_clause
            .pg_projected_resnos
            .is_empty();
        let target_slot = if projecting {
            state.scanslot()
        } else {
            state.custom_state().result_slot?
        };

        let output_columns = state.custom_state().output_columns.clone();
        let mut fetched_sources = crate::api::HashSet::default();
        // Sources whose ctid is NULL in this row: the row is null-extended by
        // an outer join on that side, so there is no heap tuple to fetch and
        // every column from that source must come out NULL.
        //
        // This can't resolve inside the DataFusion plan. Under late
        // materialization only ctid columns cross the plan boundary, so the
        // ctid's null bit is the one carrier of the null-extension; any
        // plan-side rewrite would still hand this loop a per-row marker to
        // check. The check is a null-bitmap read, not a heap access.
        let mut null_extended_sources = crate::api::HashSet::default();

        // Fetch tuples for all RTIs referenced in the output columns
        for col_info in &output_columns {
            let plan_position = match col_info {
                privdat::OutputColumnInfo::Var { plan_position, .. } => *plan_position,
                privdat::OutputColumnInfo::Score { .. }
                | privdat::OutputColumnInfo::Pruned
                | privdat::OutputColumnInfo::Unnested { .. }
                | privdat::OutputColumnInfo::WindowAgg { .. }
                | privdat::OutputColumnInfo::Expression => {
                    continue;
                }
            };
            if !fetched_sources.contains(&plan_position)
                && !null_extended_sources.contains(&plan_position)
            {
                let ctid = {
                    let batch = state.custom_state().current_batch.as_ref()?;
                    let rel_state = state.custom_state().relations.get(&plan_position)?;
                    let ctid_col = batch.column(rel_state.ctid_col_idx?);
                    let ctid_array = ctid_col
                        .as_any()
                        .downcast_ref::<arrow_array::UInt64Array>()
                        .expect("ctid should be u64");
                    if ctid_array.is_null(row_idx) {
                        null_extended_sources.insert(plan_position);
                        continue;
                    }
                    ctid_array.value(row_idx)
                };
                let rel_state = state.custom_state_mut().relations.get_mut(&plan_position)?;
                // The ctid arrives in one of two shapes. On a page that is not all-visible the
                // visibility check resolves it to the chain member, and a member is heap-only,
                // which the index fetch rejects at chain start. On an all-visible page it stays
                // the root the index holds, and a pruned root is a redirect the direct fetch
                // cannot follow.
                debug_assert!(
                    DeferredCtid(ctid).is_ctid(),
                    "JoinScan: unresolved deferred ctid ({ctid}) reached build_result_tuple for source {plan_position}"
                );
                let fetched = rel_state
                    .visibility_checker
                    .fetch_tuple_direct(ctid, rel_state.fetch_slot)
                    || rel_state
                        .visibility_checker
                        .exec_if_visible(ctid, rel_state.fetch_slot, |_| ())
                        .is_some();
                // A miss means the two fetches do not cover some ctid shape, not that the
                // row is gone. Skipping it drops the row, and on an outer join that takes
                // the preserved side's columns with it, so the loss is silent and far from
                // its cause. Fail loudly where tests and DST can see it, and fix the fetch.
                //
                // Null-extending instead would be worse: the source did match, so blanking
                // its columns claims a no-match row that never existed.
                debug_assert!(
                    fetched,
                    "JoinScan: no heap tuple for source {plan_position} at ctid ({}, {})",
                    ctid >> 16,
                    ctid & 0xffff
                );
                if !fetched {
                    return None;
                }
                pg_sys::slot_getallattrs(rel_state.fetch_slot);
                fetched_sources.insert(plan_position);
            }
        }
        // Get the target tuple descriptor from the target slot
        let target_tupdesc = (*target_slot).tts_tupleDescriptor;
        let natts = (*target_tupdesc).natts as usize;
        // Clear the target slot
        pg_sys::ExecClearTuple(target_slot);

        // Fill the target slot based on the output column mapping
        let datums = (*target_slot).tts_values;
        let nulls = (*target_slot).tts_isnull;

        let batch = state.custom_state().current_batch.as_ref()?;

        for (i, col_info) in output_columns.iter().enumerate() {
            if i >= natts {
                break;
            }
            match col_info {
                privdat::OutputColumnInfo::Score { plan_position, .. } => {
                    if null_extended_sources.contains(plan_position) {
                        *nulls.add(i) = true;
                        continue;
                    }
                    let score_col_idx = state
                        .custom_state()
                        .output_batch_col_indices
                        .get(i)
                        .copied()
                        .flatten();
                    let score = if let Some(idx) = score_col_idx
                        && let score_col = batch.column(idx)
                        && let Some(score_array) = score_col
                            .as_any()
                            .downcast_ref::<arrow_array::Float32Array>()
                    {
                        if score_array.is_null(row_idx) {
                            *nulls.add(i) = true;
                            continue;
                        }
                        score_array.value(row_idx)
                    } else {
                        0.0
                    };
                    use pgrx::IntoDatum;
                    if let Some(datum) = score.into_datum() {
                        *datums.add(i) = datum;
                        *nulls.add(i) = false;
                    } else {
                        *nulls.add(i) = true;
                    }
                }
                privdat::OutputColumnInfo::Pruned => {
                    *nulls.add(i) = true;
                }
                privdat::OutputColumnInfo::Var {
                    plan_position,
                    original_attno,
                    ..
                } => {
                    if null_extended_sources.contains(plan_position) {
                        *nulls.add(i) = true;
                        continue;
                    }
                    let rel_state = state.custom_state().relations.get(plan_position)?;
                    let source_slot = rel_state.fetch_slot;
                    if *original_attno == 0
                        || *original_attno > (*(*source_slot).tts_tupleDescriptor).natts as i16
                    {
                        *nulls.add(i) = true;
                        continue;
                    }
                    let mut is_null = false;
                    *datums.add(i) = if *original_attno < 0 {
                        pg_sys::slot_getsysattr(source_slot, *original_attno as i32, &mut is_null)
                    } else {
                        pg_sys::slot_getattr(source_slot, *original_attno as i32, &mut is_null)
                    };
                    *nulls.add(i) = is_null;
                }
                privdat::OutputColumnInfo::WindowAgg { agg_index } => {
                    // use the canonical index for cases of duplicate definitions
                    let agg_index = state
                        .custom_state()
                        .join_clause
                        .window_aggs
                        .canonical_index(*agg_index);
                    let window_agg = state
                        .custom_state()
                        .join_clause
                        .window_aggs
                        .get(agg_index)
                        .expect("A window agg output column should always have a valid index");
                    let Some(col_idx) = state
                        .custom_state()
                        .output_batch_col_indices
                        .get(i)
                        .copied()
                        .flatten()
                    else {
                        *nulls.add(i) = true;
                        continue;
                    };
                    let agg_col = batch.column(col_idx);
                    let try_maybe_datum = match &window_agg.agg_def {
                        WindowAggDef::Sql(sql) => {
                            let numeric = match numeric_window_field(
                                sql.agg_type(),
                                sql.arg_field_type(),
                            ) {
                                Ok(f) => f,
                                Err(e) => pgrx::error!(
                                    "Tried to process a window aggregate with a pushdown-incompatible field: {e}"
                                ),
                            };
                            datafusion_agg_to_datum(
                                matches!(sql.agg_type(), SupportedWindowAggType::Avg),
                                numeric,
                                window_agg.result_type.0,
                                agg_col.as_ref(),
                                row_idx,
                            )
                        }
                        WindowAggDef::PdbAgg(_) => {
                            debug_assert_single_document(agg_col.as_ref());
                            let mut window_agg_datums =
                                state.custom_state().window_agg_datums.borrow_mut();
                            match window_agg_datums.get(&agg_index) {
                                Some(d) => Ok(*d),
                                None => {
                                    // Reused for every row of the scan: allocate in the window agg
                                    // context so we can clear it between scans. Do the conversion
                                    // in a scratch context so the intermediates get dropped
                                    // immediately.
                                    let ctx = state
                                        .custom_state()
                                        .window_agg_ctx
                                        .expect("should have been initialized in begin_scan");
                                    let tmp_ctx = pg_sys::AllocSetContextCreateExtended(
                                        ctx,
                                        c"ParadeDB Join Scan pdb.agg scratch".as_ptr(),
                                        pg_sys::ALLOCSET_DEFAULT_MINSIZE as usize,
                                        pg_sys::ALLOCSET_DEFAULT_INITSIZE as usize,
                                        pg_sys::ALLOCSET_DEFAULT_MAXSIZE as usize,
                                    );
                                    let datum = PgMemoryContexts::For(tmp_ctx).switch_to(|_| {
                                        let datum =
                                            json_document_to_datum(agg_col.as_ref(), row_idx)?;
                                        Ok(datum.map(|d| {
                                            PgMemoryContexts::For(ctx)
                                                .switch_to(|_| pg_sys::datumCopy(d, false, -1))
                                        }))
                                    });
                                    pg_sys::MemoryContextDelete(tmp_ctx);
                                    if let Ok(d) = datum {
                                        window_agg_datums.insert(agg_index, d);
                                    }
                                    datum
                                }
                            }
                        }
                    };
                    let maybe_datum = match try_maybe_datum {
                        Ok(d) => d,
                        Err(e) => pgrx::error!("Failed to convert window agg result to datum: {e}"),
                    };
                    // arrow_array_to_datum returns Ok(None) for nulls, so we need to handle both
                    // cases
                    if let Some(datum) = maybe_datum {
                        *datums.add(i) = datum;
                        *nulls.add(i) = false;
                    } else {
                        *nulls.add(i) = true;
                    }
                }
                privdat::OutputColumnInfo::Unnested { .. }
                | privdat::OutputColumnInfo::Expression => {
                    let col_idx = state
                        .custom_state()
                        .output_batch_col_indices
                        .get(i)
                        .copied()
                        .flatten();
                    let Some(col_idx) = col_idx else {
                        *nulls.add(i) = true;
                        continue;
                    };
                    let col = batch.column(col_idx);
                    let expected_type = {
                        #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
                        {
                            (*target_tupdesc).attrs.as_slice(natts)[i].atttypid
                        }
                        #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
                        {
                            (*pg_sys::TupleDescAttr(target_tupdesc, i as i32)).atttypid
                        }
                    };
                    if col.is_null(row_idx) || col.data_type() == &arrow_schema::DataType::Null {
                        *nulls.add(i) = true;
                    } else {
                        match crate::postgres::types_arrow::arrow_array_to_datum(
                            col.as_ref(),
                            row_idx,
                            pgrx::PgOid::from(expected_type),
                            None,
                        ) {
                            Ok(Some(datum)) => {
                                *datums.add(i) = datum;
                                *nulls.add(i) = false;
                            }
                            Ok(None) => {
                                *nulls.add(i) = true;
                            }
                            Err(e) => {
                                panic!("BUG: JoinScan projection failed: {}", e);
                            }
                        }
                    }
                }
            }
        }
        // Use ExecStoreVirtualTuple to properly mark the slot as containing a virtual tuple
        pg_sys::ExecStoreVirtualTuple(target_slot);

        if projecting {
            let proj_info = state.csstate.ss.ps.ps_ProjInfo;
            assert!(!proj_info.is_null(), "should never be null");
            let econtext = (*proj_info).pi_exprContext;
            // Reset only the projection's per-tuple memory. `pi_exprContext` is the context
            // ExecInitCustomScan created; begin_custom_scan replaces `ps_ExprContext` with a
            // fresh one (where runtime params are solved and must never be reset per row),
            // so the two are distinct.
            pg_sys::MemoryContextReset((*econtext).ecxt_per_tuple_memory);
            (*econtext).ecxt_scantuple = target_slot;
            return Some(pg_sys::ExecProject(proj_info));
        }
        Some(target_slot)
    }
}

fn bind_sort_fetch(plan: LogicalPlan, k: usize) -> datafusion::common::Result<LogicalPlan> {
    use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
    plan.transform_down(|node| match node {
        LogicalPlan::Sort(mut sort) => {
            sort.fetch = Some(k);
            Ok(Transformed::new(
                LogicalPlan::Sort(sort),
                true,
                TreeNodeRecursion::Jump,
            ))
        }
        other => Ok(Transformed::no(other)),
    })
    .map(|t| t.data)
}

fn bind_runtime_limit_offset(
    logical_plan: LogicalPlan,
    runtime_limit_offset: Option<(usize, usize)>,
) -> LogicalPlan {
    match runtime_limit_offset {
        Some((skip, fetch)) => {
            use datafusion::logical_expr::LogicalPlanBuilder;
            let k = skip.saturating_add(fetch);
            let logical_plan =
                bind_topk_agg_fetch(logical_plan, k).expect("failed to bind limit to __topk_agg");
            let logical_plan =
                bind_sort_fetch(logical_plan, k).expect("failed to bind limit to Sort");
            LogicalPlanBuilder::from(logical_plan)
                .limit(skip, Some(fetch))
                .expect("failed to add Limit to logical plan")
                .build()
                .expect("failed to build logical plan with Limit")
        }
        None => logical_plan,
    }
}
