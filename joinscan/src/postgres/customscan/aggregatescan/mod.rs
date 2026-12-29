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
    clippy::not_unsafe_ptr_arg_deref,
    rustdoc::private_intra_doc_links,
    unsafe_op_in_unsafe_fn
)]

pub mod datafusion_build;
pub mod datafusion_exec;
pub mod datafusion_project;
pub mod join_targetlist;
pub mod pdb_agg;
pub mod privdat;
pub mod scan_state;
mod vector_distinct;

use crate::api::MvccVisibilityExt;
use crate::gucs::WorkMem;
use crate::postgres::customscan::orderby::validate_topk_compatibility;
use crate::postgres::node::NodeExt;
use crate::postgres::search_operator_relations;
use crate::scan::info::ScanMode;
pub use planner::postgres::customscan::aggregatescan::{
    AggIndexInfo, AggregateType, CustomScanBuildError, GroupByClause, GroupingColumn,
    GroupingPushdownDeclineReason, aggregate_type, build, exec, explain, filterquery, groupby,
    json_rewrite, limit_offset, orderby, searchquery, targetlist,
};
use planner::postgres::customscan::vector_cost::VectorParallelInputs;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::postgres::catalog::is_ltree_oid;

use crate::postgres::customscan::datafusion::explain::{
    explain_physical_plan, get_plan_with_merged_metrics,
};
use crate::postgres::customscan::datafusion::memory::report_execution_error;
use datafusion::physical_plan::ExecutionPlan;

use datafusion_distributed::DistributedTaskContext;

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

use crate::PARAMETERIZED_SELECTIVITY;
use crate::api::{
    AggVisibility, MvccVisibility, OrderByFeature, OrderByInfo, QueryVector, SortDirection,
};
use crate::gucs;
use crate::postgres::customscan::joinscan::build::{JoinLevelExpr, RelNode};
use crate::postgres::customscan::joinscan::vector_explain;

use crate::aggregate::{AggregateRequest, NULL_SENTINEL_MAX, NULL_SENTINEL_MIN, execute_aggregate};
use crate::customscan::aggregatescan::build::AggregateCSClause;
use crate::index::mvcc::{MvccSatisfies, SegmentView};
use crate::index::reader::index::SearchIndexManifest;
use crate::postgres::ParallelScanArgs;
use crate::postgres::PgSearchRelation;
use crate::postgres::customscan::aggregatescan::datafusion_build::{
    all_have_paradedb_index, collect_join_agg_sources, extract_join_tree_from_parse,
    has_any_paradedb_index,
};
use crate::postgres::customscan::aggregatescan::datafusion_exec::{
    build_join_aggregate_plan, create_aggregate_session_context,
};
use crate::postgres::customscan::aggregatescan::datafusion_project::project_aggregate_row_to_slot;
use crate::postgres::customscan::aggregatescan::exec::{
    AggregateResult, AggregationResults, AggregationResultsRow,
};
use crate::postgres::customscan::aggregatescan::explain::AggregateParallelism;
use crate::postgres::customscan::aggregatescan::join_targetlist::{
    AggKind, ExtractedDataFusionTarget, GroupingTransform, PdbAggRoute,
    extract_aggregate_targetlist, pdb_agg_route,
};
use crate::postgres::customscan::aggregatescan::pdb_agg::assemble_pdb_agg_rows;
use crate::postgres::customscan::aggregatescan::privdat::PrivateData;
use crate::postgres::customscan::aggregatescan::scan_state::{AggregateScanState, ExecutionState};
use crate::postgres::customscan::bitmap_intersection::{self, BitmapPlanner};
use crate::postgres::customscan::builders::custom_path::CustomPathBuilder;
use crate::postgres::customscan::builders::custom_scan::CustomScanBuilder;
use crate::postgres::customscan::builders::custom_state::{
    CustomScanStateBuilder, CustomScanStateWrapper,
};
use crate::postgres::customscan::collation_semantics::{
    CollationOperation, CollationSafety, assess_collation, collation_supports,
};
use crate::postgres::customscan::exec::{
    begin_custom_scan, end_custom_scan, exec_custom_scan, explain_custom_scan, rescan_custom_scan,
    shutdown_custom_scan,
};
use crate::postgres::customscan::explainer::{ExplainSegmentPruning, Explainer};
use crate::postgres::customscan::expr_eval::PreparedPgExpr;
use crate::postgres::customscan::joinscan::scan_state::{
    build_physical_plan, build_task_context, clone_task_context_with_config,
    create_serial_execution_context,
};
use crate::postgres::customscan::solve_expr::SolvePostgresExpressions;
use crate::postgres::customscan::{
    CreateUpperPathsHookArgs, CustomScan, query_has_paradedb_agg, range_table,
};
use crate::postgres::datetime::PostgresDateTime;
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::pgstat::count_index_scan;
use crate::postgres::planner_warnings::{WarningContext, WarningText, report_warning_text};
use crate::postgres::serializable::predicate_lock_read_oid;
use crate::postgres::types::{TantivyValue, is_datetime_type};
use crate::postgres::utils::{ExprContextGuard, add_vars_to_tlist};
use crate::postgres::{lookup_paradedb_index, rel_get_paradedb_index};
use crate::query::SearchQueryInput;
use arrow_array::cast::AsArray;
use arrow_array::{BooleanArray, RecordBatch};
use pgrx::spi::quote_identifier;
use pgrx::{IntoDatum, JsonB, PgList, PgLogLevel, PgMemoryContexts, PgTupleDesc, pg_sys};
use std::ffi::CStr;

use super::joinscan::build::FunctionRti;
use super::joinscan::planning::rewrite_and_validate_join_keys;
use super::pullup::SourceContext;

#[derive(Default)]
pub struct AggregateScan;

pub fn aggregation_results_iter(
    state: &mut CustomScanStateWrapper<AggregateScan>,
) -> std::vec::IntoIter<AggregationResultsRow> {
    state
        .custom_state_mut()
        .aggregate_clause
        .set_is_execution_time();

    let planstate = state.planstate();
    let expr_context = state.csstate.ss.ps.ps_ExprContext;
    let runtime_context = state.custom_state().runtime_context;

    state
        .custom_state_mut()
        .prepare_query_for_execution(planstate, runtime_context);

    let aggregate_clause = state.custom_state().aggregate_clause.clone();
    let query = aggregate_clause.query().clone();

    let bucket_limit: u32 = gucs::max_term_agg_buckets() as u32;
    let visibility = aggregate_clause.visibility_at_execution(state.csstate.ss.ps.state);
    let grouping_fields: Vec<String> = aggregate_clause
        .grouping_columns()
        .into_iter()
        .map(|column| column.field_name)
        .collect();
    let truncation_recoverable = grouping_fields.len() == 1
        && aggregate_clause
            .static_fetch()
            .is_some_and(|fetch| fetch as u64 <= bucket_limit as u64);

    let mut bitmap_exec = state.custom_state_mut().bitmap_exec.take();
    let mut segment_pruning = std::mem::take(&mut state.custom_state_mut().segment_pruning);
    let mut visibility_stats = std::mem::take(&mut state.custom_state_mut().visibility_stats);
    let mut parallelism = AggregateParallelism::default();
    let collect_visibility_stats =
        unsafe { !planstate.is_null() && !(*planstate).instrument.is_null() };
    let result: AggregationResults = execute_aggregate(
        state.custom_state().indexrel(),
        query,
        AggregateRequest::Sql(aggregate_clause),
        visibility,
        WorkMem::Tantivy.bytes().try_into().unwrap(),
        bucket_limit,
        expr_context,
        planstate,
        bitmap_exec.as_mut(),
        collect_visibility_stats.then_some(&mut segment_pruning),
        collect_visibility_stats.then_some(&mut visibility_stats),
        collect_visibility_stats.then_some(&mut parallelism),
    )
    .unwrap_or_else(|e| pgrx::error!("Failed to execute filter aggregation: {}", e))
    .into();
    state.custom_state_mut().bitmap_exec = bitmap_exec;
    state.custom_state_mut().segment_pruning = segment_pruning;
    state.custom_state_mut().visibility_stats = visibility_stats;
    state.custom_state_mut().parallelism = collect_visibility_stats.then_some(parallelism);

    if !truncation_recoverable && result.any_terms_truncated(bucket_limit as u64) {
        let on_fields = if grouping_fields.is_empty() {
            String::new()
        } else {
            let names = grouping_fields
                .iter()
                .map(|field| format!("\"{field}\""))
                .collect::<Vec<_>>()
                .join(", ");
            format!(" on {names}")
        };
        pgrx::error!(
            "GROUP BY{on_fields} produced more than paradedb.max_term_agg_buckets ({bucket_limit}) \
             groups; returning the result would silently drop groups. Raise \
             paradedb.max_term_agg_buckets to cover the group cardinality, or add a LIMIT to bound \
             the result."
        );
    }

    if result.is_empty() {
        if state.custom_state().aggregate_clause.has_groupby() {
            vec![].into_iter()
        } else {
            vec![AggregationResultsRow::default()].into_iter()
        }
    } else {
        result.into_iter()
    }
}

/// Validates query-level `pdb.combine_agg()` and window `pdb.agg()` usage at the
/// current query level, returning `true` when the query contains a
/// `pdb.combine_agg(...) OVER ()` window function.
///
/// Per-`WindowFunc` validation (`OVER ()` clause, `FILTER`, and the inner
/// `pdb.agg()` argument) happens during targetlist extraction in
/// `join_targetlist::extract_raw_window_entry`.
unsafe fn validate_and_detect_combine_agg(parse: *mut pg_sys::Query) -> bool {
    if parse.is_null() || (!(*parse).hasAggs && !(*parse).hasWindowFuncs) {
        return false;
    }
    let paradedb_agg_oids = crate::api::agg_funcoids();
    let combine_oid = crate::api::combine_agg_funcoid().to_u32();
    let has_group_by = !(*parse).groupClause.is_null() || !(*parse).groupingSets.is_null();
    let mut found_combine_agg = false;

    let mut check_node = |root_node: *mut pg_sys::Node| {
        if root_node.is_null() {
            return;
        }
        let _ = root_node.any(|node| {
            if let Some(aggref) = crate::nodecast!(Aggref, node)
                && combine_oid != pg_sys::InvalidOid.to_u32()
                && (*aggref).aggfnoid.to_u32() == combine_oid
            {
                pgrx::error!(
                    "`pdb.combine_agg()` must be used as a window function: `pdb.combine_agg(pdb.agg(...)) OVER ()`"
                );
            }

            if let Some(wf) = crate::nodecast!(WindowFunc, node) {
                let winfnoid = (*wf).winfnoid.to_u32();
                if paradedb_agg_oids.contains(&winfnoid) {
                    if has_group_by {
                        pgrx::error!(
                            "`pdb.agg()` cannot be used directly as a window function in a `GROUP BY` or aggregate query. \
                             Use `pdb.combine_agg(pdb.agg(...)) OVER ()` instead."
                        );
                    } else if (*parse).hasAggs {
                        pgrx::error!(
                            "`pdb.agg() OVER ()` cannot be combined with aggregate functions without a `GROUP BY` clause. \
                             Remove `OVER ()` to use `pdb.agg()` as an aggregate function, or add a `GROUP BY` clause with `pdb.combine_agg(pdb.agg(...)) OVER ()`."
                        );
                    }
                }
                if combine_oid != pg_sys::InvalidOid.to_u32() && winfnoid == combine_oid {
                    if !has_group_by {
                        pgrx::error!(
                            "`pdb.combine_agg(pdb.agg(...)) OVER ()` requires a `GROUP BY` clause. \
                             For queries without `GROUP BY`, use `pdb.agg(...) OVER ()` directly."
                        );
                    }
                    if !(*parse).havingQual.is_null() {
                        pgrx::error!(
                            "`HAVING` is not supported in queries using `pdb.combine_agg(pdb.agg(...)) OVER ()`"
                        );
                    }
                    if !(*parse).distinctClause.is_null()
                        || !(*parse).rowMarks.is_null()
                        || (*parse).commandType != pg_sys::CmdType::CMD_SELECT
                        || !(*parse).setOperations.is_null()
                    {
                        pgrx::error!(
                            "Cannot execute pdb.combine_agg: `SELECT DISTINCT`, `FOR UPDATE`, or set operations are not supported"
                        );
                    }
                    found_combine_agg = true;
                }
            }
            false
        });
    };

    if !(*parse).targetList.is_null() {
        for te in PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList).iter_ptr() {
            check_node((*te).expr.cast());
        }
    }
    check_node((*parse).havingQual);
    found_combine_agg
}

unsafe fn is_uuid_bytes_var(
    var: *mut pg_sys::Var,
    args: &CreateUpperPathsHookArgs,
    input_rel: &pg_sys::RelOptInfo,
    sources: &std::cell::OnceCell<Vec<SourceContext>>,
) -> bool {
    if !matches!(
        pg_sys::getBaseType((*var).vartype),
        pg_sys::UUIDOID | pg_sys::UUIDARRAYOID
    ) {
        return false;
    }
    sources
        .get_or_init(|| collect_join_agg_sources(args.root, input_rel))
        .iter()
        .find(|source| source.heap_rti == (*var).varno as pg_sys::Index)
        .and_then(SourceContext::schema)
        .and_then(|schema| schema.search_field_with_data_by_attno((*var).varattno))
        .is_some_and(|(field, _)| field.is_uuid_bytes())
}

unsafe fn reads_uuid_bytes(
    args: &CreateUpperPathsHookArgs,
    input_rel: &pg_sys::RelOptInfo,
) -> bool {
    let sources = std::cell::OnceCell::new();
    args.has_aggregate_or_group_var(|var| is_uuid_bytes_var(var, args, input_rel, &sources))
}

/// Like [`reads_uuid_bytes`], but it also finds the column under a cast or a function call.
unsafe fn mentions_uuid_bytes(
    args: &CreateUpperPathsHookArgs,
    input_rel: &pg_sys::RelOptInfo,
) -> bool {
    let parse = args.root().parse;
    if parse.is_null() {
        return false;
    }
    let sources = std::cell::OnceCell::new();
    let is_match = |node: *mut pg_sys::Node| {
        crate::nodecast!(Var, node)
            .is_some_and(|var| is_uuid_bytes_var(var, args, input_rel, &sources))
    };
    (!(*parse).targetList.is_null() && (*parse).targetList.any(is_match))
        || (!(*parse).havingQual.is_null() && (*parse).havingQual.any(is_match))
}

/// Validates that AggregateScan can preserve PostgreSQL's GROUP BY semantics,
/// returning the decline reason when it cannot.
///
/// PostgreSQL uses each grouping expression's collation to determine equality,
/// while ParadeDB's aggregation backends group text by its underlying value.
/// Deterministic collations break provider-level ties with a byte comparison,
/// so they preserve byte-based grouping equality even when their ordering is
/// not byte-compatible. Nondeterministic collations do not.
unsafe fn validate_grouping_pushdown(
    args: &CreateUpperPathsHookArgs,
) -> Result<(), GroupingPushdownDeclineReason> {
    let parse = args.root().parse;
    if !parse.is_null() && !(*parse).groupingSets.is_null() {
        return Err(GroupingPushdownDeclineReason::GroupingSets);
    }

    // On PG16 and later, the sort keys of ordered and DISTINCT aggregates follow
    // the GROUP BY keys in `group_pathkeys`. This checks them too: the DataFusion
    // backend compares them by their bytes, like the GROUP BY keys.
    let num_group_by_keys = args.group_by_pathkeys().len();
    let pathkeys = PgList::<pg_sys::PathKey>::from_pg(args.root().group_pathkeys);
    for (i, pathkey) in pathkeys.iter_ptr().enumerate() {
        let equivalence_class = (*pathkey).pk_eclass;
        if equivalence_class.is_null() {
            return Err(GroupingPushdownDeclineReason::MissingPathKeys);
        }

        let collation = (*equivalence_class).ec_collation;
        if assess_collation(collation, CollationOperation::Equality)
            == CollationSafety::NondeterministicEquality
        {
            return Err(if i < num_group_by_keys {
                GroupingPushdownDeclineReason::NondeterministicCollation
            } else {
                GroupingPushdownDeclineReason::NondeterministicAggregateKey
            });
        }
    }

    // PostgreSQL leaves a key out of `group_pathkeys` when the WHERE clause pins
    // it to a constant (`WHERE orders.color = 'blue' GROUP BY orders.color`) or
    // a unique key decides it, so the loop above does not see it. The
    // DataFusion backend can still group on such a key: PG15 groups on a pinned
    // key, and a key that the primary key decides costs less to group on.
    if !parse.is_null() {
        let group_clauses = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).groupClause);
        for gc in group_clauses.iter_ptr() {
            let expr = pg_sys::get_sortgroupclause_expr(gc, (*parse).targetList);
            if expr.is_null() {
                return Err(GroupingPushdownDeclineReason::MissingPathKeys);
            }
            let collation = pg_sys::exprCollation(expr);
            if assess_collation(collation, CollationOperation::Equality)
                == CollationSafety::NondeterministicEquality
            {
                return Err(GroupingPushdownDeclineReason::NondeterministicCollation);
            }
        }
    }

    Ok(())
}

/// Returns whether ordering a single grouping key can be delegated to ParadeDB.
///
/// This is stricter than grouping equality: deterministic ICU collations are
/// safe for grouping, but PostgreSQL must still perform their ordering.
unsafe fn grouping_key_order_is_pushdown_safe(args: &CreateUpperPathsHookArgs) -> bool {
    let pathkeys = args.group_by_pathkeys();
    if pathkeys.is_empty() {
        return false;
    }

    pathkeys.into_iter().all(|pathkey| {
        let equivalence_class = (*pathkey).pk_eclass;
        !equivalence_class.is_null()
            && collation_supports(
                (*equivalence_class).ec_collation,
                CollationOperation::Ordering,
            )
    })
}

/// Why the DataFusion aggregate path declined to produce a custom path.
///
/// Mirrors `JoinScan`'s `JoinPathDecline` shape: `Quiet` is for early gates
/// that filter out non-candidate inputs, `Warn` is for validation failures
/// past the "candidate" boundary that owe the planner a NOTICE.
enum AggregatePathDecline {
    Quiet,
    Warn(AggregateDeclineReason),
}

/// Specific reason a `Warn` decline was raised.
enum AggregateDeclineReason {
    NotAllParadeDb,
    JoinPredicate(datafusion_build::PathPredicateDeclineReason),
    DistinctOn,
    NondeterministicCollation,
    JoinTree(CustomScanBuildError),
    TargetList(CustomScanBuildError),
    /// Errors carrying a free-form message (fast-field population). The underlying
    /// helper already produces a contextual string.
    Other(String),
}

#[derive(Clone, Copy)]
enum RequiredPdbFunc {
    Agg,
    CombineAgg,
}

impl RequiredPdbFunc {
    fn as_str(self) -> &'static str {
        match self {
            Self::Agg => "pdb.agg",
            Self::CombineAgg => "pdb.combine_agg",
        }
    }
}

impl AggregateDeclineReason {
    fn text(&self, wrap: impl Fn(&str) -> String) -> WarningText {
        let detail: std::borrow::Cow<'static, str> = match self {
            Self::JoinTree(error) | Self::TargetList(error) => return error.text(wrap),
            Self::NotAllParadeDb => "all tables in the join must have ParadeDB indexes".into(),
            Self::JoinPredicate(reason) => reason.detail().into(),
            Self::DistinctOn => "DISTINCT ON is not supported".into(),
            Self::NondeterministicCollation => {
                "DISTINCT on a nondeterministic collation is not supported".into()
            }
            Self::Other(msg) => msg.clone().into(),
        };
        wrap(&detail).into()
    }

    fn emit(&self, context: WarningContext) {
        let text = self.text(|detail| format!("Aggregate Scan (DataFusion) not used: {detail}"));
        AggregateScan::add_planner_warning(text, context);
    }

    fn emit_error(&self, func: RequiredPdbFunc) {
        let text = self.text(|detail| format!("Cannot execute {}: {detail}", func.as_str()));
        report_warning_text(&text, PgLogLevel::ERROR);
    }
}

/// Get the aliases of the tables that a declined `DataFusion` aggregate path reads. They are one
/// context, so a Join Scan plan for the same aliases in a CTE does not clear the warning.
unsafe fn decline_context(args: &CreateUpperPathsHookArgs) -> WarningContext {
    let relids = match args.scan_join_rel() {
        Some(input_rel) => datafusion_build::input_relids(args.root, input_rel),
        None => args.root().all_baserels,
    };
    let rte = |rti| {
        range_table::get_rte(
            args.root().simple_rel_array_size as usize,
            args.root().simple_rte_array,
            rti,
        )
    };
    range_table::bms_iter(relids)
        .filter_map(rte)
        .filter(|&rte| (*rte).rtekind != pg_sys::RTEKind::RTE_JOIN)
        .map(|rte| rte_alias_or_unknown(rte))
        .collect()
}

/// Get the reason why the `DataFusion` aggregate path cannot read `rte`.
unsafe fn unsupported_source(rte: *mut pg_sys::RangeTblEntry) -> String {
    // The subquery of a view has the OID of the view.
    let relkind = pg_sys::get_rel_relkind((*rte).relid) as u8;
    let mut source = quote_identifier(rte_alias_or_unknown(rte));
    if (*rte).rtekind == pg_sys::RTEKind::RTE_RELATION || relkind == pg_sys::RELKIND_VIEW {
        let table = quote_identifier(PgSearchRelation::open((*rte).relid).name());
        if table != source {
            source = format!("{table} AS {source}");
        }
    }
    let kind = match ((*rte).rtekind, relkind) {
        (pg_sys::RTEKind::RTE_RELATION, pg_sys::RELKIND_PARTITIONED_TABLE) => "a partitioned table",
        (pg_sys::RTEKind::RTE_RELATION, pg_sys::RELKIND_FOREIGN_TABLE) => "a foreign table",
        (pg_sys::RTEKind::RTE_RELATION, _) if (*rte).inh => "a table with inheritance children",
        (pg_sys::RTEKind::RTE_SUBQUERY, pg_sys::RELKIND_VIEW) => "a view",
        (pg_sys::RTEKind::RTE_SUBQUERY, _) => "a subquery",
        (pg_sys::RTEKind::RTE_FUNCTION, _) => "a function call",
        (pg_sys::RTEKind::RTE_VALUES, _) => "a VALUES list",
        (pg_sys::RTEKind::RTE_CTE, _) => "a CTE",
        _ => "not a plain table",
    };
    format!("{source} is {kind}, which is not supported")
}

/// A grouping operation, unifying GROUP BY and SELECT DISTINCT
/// (`SELECT DISTINCT a, b` ≡ `GROUP BY a, b` with no aggregates).
///
/// Resolves the stage difference once in [`Self::from_args`], so the rest of the
/// aggregate path reads the shape and never checks `args.stage`.
#[derive(Clone, Copy)]
pub struct GroupingShape {
    is_distinct: bool,
    reltarget: *mut pg_sys::PathTarget,
    rows: f64,
}

impl GroupingShape {
    unsafe fn from_args(args: &CreateUpperPathsHookArgs) -> Self {
        debug_assert!(
            args.stage == pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG
                || args.stage == pg_sys::UpperRelationKind::UPPERREL_DISTINCT
                || args.stage == pg_sys::UpperRelationKind::UPPERREL_FINAL,
            "GroupingShape models GROUP BY, DISTINCT, and UPPERREL_FINAL stages",
        );
        let is_distinct = args.stage == pg_sys::UpperRelationKind::UPPERREL_DISTINCT;
        let is_final = args.stage == pg_sys::UpperRelationKind::UPPERREL_FINAL;
        // GROUP BY records the output columns in `output_rel.reltarget`. At
        // `UPPERREL_DISTINCT` that is empty, so the columns come from
        // `input_rel.reltarget`, the projection feeding the distinct. At
        // `UPPERREL_FINAL`, the final target list is in `root.upper_targets[UPPERREL_FINAL]`.
        let reltarget = if is_distinct {
            args.input_rel().reltarget
        } else if is_final {
            let final_target =
                (*args.root).upper_targets[pg_sys::UpperRelationKind::UPPERREL_FINAL as usize];
            if !final_target.is_null() {
                final_target
            } else {
                args.output_rel().reltarget
            }
        } else {
            args.output_rel().reltarget
        };
        // Neither upper rel has its own `rows` filled in yet; both read ~0 here.
        //
        // DISTINCT borrows the estimate from the Unique paths Postgres already
        // costed onto the same relation, because a DISTINCT that claims one row
        // misprices every node above it. GROUP BY keeps the bare clamp: its
        // estimate would come from table statistics, and one expected-output file
        // is shared across PG 15 through 18, so a stats-derived number is not
        // stable enough to assert. The clamp is what keeps `numGroups` positive
        // for a DISTINCT planned above a pushed-down GROUP BY, which `ExecInitAgg`
        // asserts on.
        let rows = if is_distinct || is_final {
            PgList::<pg_sys::Path>::from_pg(args.output_rel().pathlist)
                .get_ptr(0)
                .map(|path| (*path).rows)
                .unwrap_or(args.output_rel().rows)
        } else {
            args.output_rel().rows
        };
        Self {
            is_distinct,
            reltarget,
            rows: rows.max(1.0),
        }
    }

    /// True for `SELECT DISTINCT`, false for `GROUP BY`.
    pub(crate) fn is_distinct(&self) -> bool {
        self.is_distinct
    }

    /// The clause named in decline messages.
    pub(crate) fn clause_name(&self) -> &'static str {
        if self.is_distinct {
            "DISTINCT"
        } else {
            "GROUP BY"
        }
    }

    /// The `PathTarget` defining the grouping/DISTINCT output columns.
    pub(crate) fn reltarget(&self) -> *mut pg_sys::PathTarget {
        self.reltarget
    }

    /// Positive grouped-output row estimate.
    pub(crate) fn rows(&self) -> f64 {
        self.rows
    }

    /// The grouping/DISTINCT output column expressions.
    pub(crate) unsafe fn target_exprs(&self) -> PgList<pg_sys::Expr> {
        if self.reltarget.is_null() {
            return PgList::new();
        }
        PgList::<pg_sys::Expr>::from_pg((*self.reltarget).exprs)
    }

    /// Whether any output column carries a collation that makes byte grouping
    /// disagree with Postgres.
    ///
    /// Deterministic collations settle equality with a byte comparison, so the
    /// aggregation backends group them the way Postgres does. A nondeterministic
    /// collation can call two different byte strings equal, and no node above the
    /// scan can merge groups the scan already emitted apart.
    unsafe fn has_nondeterministic_collation(&self) -> bool {
        self.target_exprs().iter_ptr().any(|expr| {
            !collation_supports(
                pg_sys::exprCollation(expr as *mut pg_sys::Node),
                CollationOperation::Equality,
            )
        })
    }
}

impl CustomScan for AggregateScan {
    const NAME: &'static CStr = c"ParadeDB Aggregate Scan";
    type Args = CreateUpperPathsHookArgs;
    type State = AggregateScanState;
    type PrivateData = PrivateData;

    fn exec_methods() -> pg_sys::CustomExecMethods {
        pg_sys::CustomExecMethods {
            CustomName: Self::NAME.as_ptr(),
            BeginCustomScan: Some(begin_custom_scan::<Self>),
            ExecCustomScan: Some(exec_custom_scan::<Self>),
            EndCustomScan: Some(end_custom_scan::<Self>),
            ReScanCustomScan: Some(rescan_custom_scan::<Self>),
            MarkPosCustomScan: None,
            RestrPosCustomScan: None,
            // No PG parallel callbacks: MPP launches its own workers via `mpp::launch`, and the
            // aggregate node has no non-MPP parallel mode, so it never runs under a Gather.
            EstimateDSMCustomScan: None,
            InitializeDSMCustomScan: None,
            ReInitializeDSMCustomScan: None,
            InitializeWorkerCustomScan: None,
            ShutdownCustomScan: Some(shutdown_custom_scan::<Self>),
            ExplainCustomScan: Some(explain_custom_scan::<Self>),
        }
    }

    fn create_custom_path(builder: CustomPathBuilder<Self>) -> Vec<pg_sys::CustomPath> {
        let stage = builder.args().stage;
        let has_combine_agg = unsafe {
            let parse = builder.args().root().parse;
            validate_and_detect_combine_agg(parse)
        };
        if has_combine_agg {
            // Queries with `pdb.combine_agg(pdb.agg(...)) OVER ()` plan at
            // `UPPERREL_FINAL` (recovering the base/join relation via
            // `scan_join_rel()`) so a single `AggregateScan` subsumes PostgreSQL's
            // `Agg`, `WindowAgg`, `Sort`, and `Limit` nodes.
            if stage != pg_sys::UpperRelationKind::UPPERREL_FINAL {
                return Vec::new();
            }
        } else if stage != pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG
            && stage != pg_sys::UpperRelationKind::UPPERREL_DISTINCT
        {
            return Vec::new();
        }

        let (has_paradedb_agg_recursive, has_paradedb_agg) = unsafe {
            let parse = builder.args().root().parse;
            if parse.is_null() {
                (false, false)
            } else {
                (
                    query_has_paradedb_agg(parse, true) || has_combine_agg,
                    query_has_paradedb_agg(parse, false) || has_combine_agg,
                )
            }
        };

        if !has_paradedb_agg_recursive && !gucs::enable_aggregate_custom_scan() {
            return Vec::new();
        }

        let required_pdb_func = if has_combine_agg {
            Some(RequiredPdbFunc::CombineAgg)
        } else if has_paradedb_agg {
            Some(RequiredPdbFunc::Agg)
        } else {
            None
        };

        if let Err(reason) = unsafe { validate_grouping_pushdown(builder.args()) } {
            if let Some(func) = required_pdb_func {
                pgrx::error!("Cannot execute {}: {}", func.as_str(), reason.detail());
            } else if gucs::enable_aggregate_custom_scan()
                && gucs::planner_warnings() != gucs::PlannerWarnings::Off
            {
                Self::add_planner_warning(
                    format!(
                        "Aggregate Scan not used: {}. \
                         To disable this warning: SET paradedb.planner_warnings = 'off'",
                        reason.detail()
                    ),
                    unsafe { decline_context(builder.args()) },
                );
            }
            return Vec::new();
        }

        let Some(input_rel) = (unsafe { builder.args().scan_join_rel() }) else {
            if has_combine_agg {
                pgrx::error!(
                    "Cannot execute pdb.combine_agg: query cannot be pushed down to ParadeDB Aggregate Scan"
                );
            }
            return Vec::new();
        };
        let shape = unsafe { GroupingShape::from_args(builder.args()) };

        if has_combine_agg {
            let paths = match input_rel.reloptkind {
                pg_sys::RelOptKind::RELOPT_BASEREL | pg_sys::RelOptKind::RELOPT_JOINREL => {
                    Self::build_datafusion_aggregate_path(
                        builder,
                        Some(RequiredPdbFunc::CombineAgg),
                        shape,
                        None,
                    )
                }
                _ => Vec::new(),
            };
            if paths.is_empty() {
                pgrx::error!(
                    "Cannot execute pdb.combine_agg: table must have a ParadeDB index and query must be supported by ParadeDB Aggregate Scan"
                );
            }
            return paths;
        }

        match input_rel.reloptkind {
            pg_sys::RelOptKind::RELOPT_BASEREL => {
                // DISTINCT runs the GROUP BY routing forced to DataFusion:
                // Tantivy's TermsAggregation is faster for low-cardinality
                // GROUP BY but has a hard bucket cap that would silently
                // truncate a high-cardinality DISTINCT.
                // A `pdb.agg()` spec the DataFusion backend cannot lower stays on
                // Tantivy, which runs every Tantivy aggregation and reports a
                // bucket-cap overflow at execution time instead.
                let pdb_route = has_paradedb_agg
                    .then(|| unsafe { pdb_agg_route(builder.args().root, input_rel, shape) })
                    .flatten();
                let uuid_bytes = pdb_route
                    .as_ref()
                    .is_some_and(PdbAggRoute::references_uuid_bytes)
                    || unsafe { reads_uuid_bytes(builder.args(), input_rel) };
                // Tantivy can aggregate arrays unless the query also needs UUID bytes.
                let pdb_route = pdb_route.filter(|route| uuid_bytes || !route.references_array());
                // Tantivy aggregations cannot read UUID bytes. Only take queries the Tantivy
                // backend would have taken.
                let tantivy_candidate = has_paradedb_agg
                    || gucs::enable_custom_scan_without_operator()
                    || unsafe {
                        search_operator_relations::applies_to(builder.args().root, input_rel.relid)
                    };
                let use_datafusion = (uuid_bytes && tantivy_candidate)
                    || shape.is_distinct()
                    || unsafe {
                        // If the estimated number of groups exceeds Tantivy's bucket
                        // limit, fall back to DataFusion which has no such limit;
                        // Tantivy would otherwise silently truncate the GROUP BY at the
                        // cap. A single-column GROUP BY that is key-ordered and bounded
                        // by a LIMIT within the cap is exempt — Tantivy answers it
                        // correctly and faster via its bounded top-N pushdown. The
                        // ORDER BY on the grouping key is required: only a key-ordered
                        // prefix has exact counts past the cap; an unordered or
                        // count-ordered LIMIT would silently return approximate counts.
                        let max_buckets = gucs::max_term_agg_buckets() as f64;
                        let exceeds_cap = builder.args().estimate_group_count() > max_buckets;
                        let bounded_on_tantivy = builder.args().is_single_grouping_column()
                            && builder.args().orders_by_grouping_key()
                            && grouping_key_order_is_pushdown_safe(builder.args())
                            && builder
                                .args()
                                .limit_plus_offset()
                                .is_some_and(|fetch| fetch as f64 <= max_buckets);
                        (exceeds_cap && !bounded_on_tantivy)
                            // ORDER BY aggregate + LIMIT: route to DataFusion which has
                            // no bucket cap and provides native TopK via SortExec(fetch=K).
                            || build::has_aggregate_orderby_with_limit(builder.args())
                            // NUMERIC aggregates, NUMERIC group keys, and NUMERIC fields
                            // inside a `pdb.agg()` spec only work on the DataFusion
                            // backend: Tantivy aggregations compute in f64 and cannot
                            // read the decimal-bytes storage.
                            || builder.args().has_numeric_aggregate()
                            // Tantivy sums int8 in f64, which rounds past 2^53. Only
                            // take queries the Tantivy backend would have taken.
                            || (builder.args().has_int8_sum_aggregate()
                                && (gucs::enable_custom_scan_without_operator()
                                    || search_operator_relations::applies_to(
                                        builder.args().root,
                                        input_rel.relid,
                                    )))
                            || pdb_route.as_ref().is_some_and(PdbAggRoute::references_numeric)
                            // Route DATE grouping to DataFusion for exact integer day conversion
                            // and explicit handling of PostgreSQL infinities. Tantivy histograms
                            // use f64 arithmetic, which can round timestamps near midnight into
                            // the wrong day.
                            //
                            // This only selects the backend to consider: the extractor still
                            // rejects DATE(timestamptz) and non-bare timestamp expressions.
                            || (!has_paradedb_agg && builder.args().has_date_group())
                            || groupby::has_ungrouped_column(builder.args())
                    };
                let use_datafusion = use_datafusion && (!has_paradedb_agg || pdb_route.is_some());
                if use_datafusion {
                    if !gucs::enable_aggregate_custom_scan() && !has_paradedb_agg_recursive {
                        return Vec::new();
                    }
                    return Self::build_datafusion_aggregate_path(
                        builder,
                        required_pdb_func,
                        shape,
                        pdb_route,
                    );
                }
                // The Tantivy backend declines this query, but its field check would warn first.
                if !tantivy_candidate && unsafe { mentions_uuid_bytes(builder.args(), input_rel) } {
                    return Vec::new();
                }
                Self::build_tantivy_aggregate_path(builder, has_paradedb_agg, shape)
            }
            pg_sys::RelOptKind::RELOPT_JOINREL => {
                if !gucs::enable_aggregate_custom_scan() && !has_paradedb_agg_recursive {
                    return Vec::new();
                }
                Self::build_datafusion_aggregate_path(builder, required_pdb_func, shape, None)
            }
            _ => Vec::new(),
        }
    }

    fn visit_plan_queries(
        private_data: &Self::PrivateData,
        visit: &mut impl FnMut(pg_sys::Oid, &crate::query::SearchQueryInput),
    ) {
        match private_data {
            PrivateData::Tantivy {
                indexrelid,
                aggregate_clause,
                ..
            } => {
                let index_rel = PgSearchRelation::open(*indexrelid);
                let heaprelid = index_rel
                    .heap_relation()
                    .map(|relation| relation.oid())
                    .unwrap_or(*indexrelid);
                aggregate_clause.visit_queries(&mut |query| visit(heaprelid, query));
            }
            PrivateData::DataFusion { plan, .. } => {
                for source in plan.sources() {
                    for query in source.scan_info.mode.queries() {
                        visit(source.scan_info.heaprelid, query);
                    }
                }
            }
        }
    }

    fn plan_custom_path(mut builder: CustomScanBuilder<Self>) -> pg_sys::CustomScan {
        unsafe { bitmap_intersection::keep_bitmap_child_plan(&mut builder) };

        // Copied out so the arms below can consume `builder`.
        enum PlanShape {
            Tantivy {
                heap_rti: pg_sys::Index,
            },
            DataFusion {
                clause_count: usize,
                parallel_mode_ok: bool,
            },
        }
        let shape = match builder.custom_private() {
            PrivateData::Tantivy { heap_rti, .. } => PlanShape::Tantivy {
                heap_rti: *heap_rti,
            },
            PrivateData::DataFusion {
                multi_table_clause_count,
                parallel_mode_ok,
                ..
            } => PlanShape::DataFusion {
                clause_count: *multi_table_clause_count,
                parallel_mode_ok: *parallel_mode_ok,
            },
        };

        match shape {
            PlanShape::Tantivy { heap_rti } => {
                // Keep `scanrelid = heap_rti` so EXPLAIN shows `on <table>` and
                // `execution_rti` tracks `rtoffset`, while setting `custom_scan_tlist`
                // so `set_customscan_references` and `ExecInitCustomScan` build
                // `ss_ScanTupleSlot` from the raw `[group_exprs..., aggrefs...]` tuple
                // and project `plan.targetlist` via PostgreSQL's native `ExecProject`.
                builder.set_scanrelid(heap_rti);
                let best_path = builder.args().best_path;
                unsafe {
                    let mut cscan = builder.build();
                    let scan_tlist = copy_raw_scan_tlist(best_path, 2);
                    cscan.custom_scan_tlist = scan_tlist.into_pg();
                    cscan
                }
            }
            PlanShape::DataFusion {
                clause_count,
                parallel_mode_ok,
            } => {
                // For join aggregates, scanrelid=0 (no single base relation)
                builder.set_scanrelid(0);

                let best_path = builder.args().best_path;
                let root = builder.args().root;

                let mut init_plan_vector_expr = None;
                if let PrivateData::DataFusion {
                    plan,
                    vector_parallel_inputs,
                    ..
                } = builder.custom_private_mut()
                {
                    if parallel_mode_ok
                        && plan.is_standalone_vector_distinct()
                        && let RelNode::Scan(source) = plan
                        && let ScanMode::Standard { query } = &source.scan_info.mode
                    {
                        *vector_parallel_inputs =
                            VectorParallelInputs::for_scan(&source.scan_info, query).map(Box::new);
                    }
                    init_plan_vector_expr = plan.sources().into_iter().find_map(|source| {
                        match &source.scan_info.vector_order_by {
                            Some(OrderByInfo {
                                feature:
                                    OrderByFeature::VectorDistance {
                                        query_vector: QueryVector::InitPlan(expr),
                                        ..
                                    },
                                ..
                            }) => Some(unsafe {
                                PreparedPgExpr::from_serialized(expr, &[]).as_ptr().cast()
                            }),
                            _ => None,
                        }
                    });
                }

                unsafe {
                    if parallel_mode_ok && !(*root).glob.is_null() {
                        (*(*root).glob).parallelModeNeeded = true;
                    }
                    let mut cscan = builder.build();

                    // The plan target list keeps its Aggrefs: setrefs rewrites them
                    // against the raw tuple described by custom_scan_tlist.
                    let mut scan_tlist = copy_raw_scan_tlist(best_path, 2 + clause_count);
                    let path_private_full =
                        PgList::<pg_sys::Node>::from_pg((*best_path).custom_private);

                    // Move raw PG Expr pointers from custom_private to custom_exprs
                    // so setrefs transforms their Var nodes to INDEX_VAR references.
                    // Before moving to custom_exprs, ensure all Vars referenced
                    // in the predicate clauses are present in custom_scan_tlist.
                    // setrefs needs them there to create INDEX_VAR references.
                    let mut custom_exprs_list = PgList::<pg_sys::Node>::from_pg(cscan.custom_exprs);
                    for node_ptr in path_private_full.iter_ptr().skip(2) {
                        add_vars_to_tlist(node_ptr, &mut scan_tlist);
                        custom_exprs_list.push(node_ptr);
                    }
                    // Register any InitPlan query vector expression after the predicate clauses so
                    // PostgreSQL's finalize_plan tracks its PARAM_EXEC dependencies for rescans.
                    if let Some(expr_ptr) = init_plan_vector_expr {
                        custom_exprs_list.push(expr_ptr);
                    }
                    cscan.custom_exprs = custom_exprs_list.into_pg();
                    cscan.custom_scan_tlist = scan_tlist.into_pg();

                    // A raw WindowFunc in the target list has no WindowAgg plan node
                    // to resolve against, and setrefs needs both lists to stay equal().
                    // Rewrite WindowFunc nodes in both target lists to placeholder
                    // FuncExprs carrying their deduplicated WindowFunc identity so
                    // setrefs.c matches them by equal() and replaces them with
                    // INDEX_VAR references.
                    if pg_sys::contain_window_function(cscan.scan.plan.targetlist.cast()) {
                        let mut rewriter =
                            crate::postgres::customscan::joinscan::window_func::PlaceholderRewriter::new(
                                root,
                            );
                        for tlist in [
                            &mut cscan.scan.plan.targetlist,
                            &mut cscan.custom_scan_tlist,
                        ] {
                            let orig = PgList::<pg_sys::TargetEntry>::from_pg(*tlist);
                            let mut rewritten = PgList::<pg_sys::TargetEntry>::new();
                            for te in orig.iter_ptr() {
                                let new_te = pg_sys::flatCopyTargetEntry(te);
                                let expr_copy = pg_sys::copyObjectImpl((*te).expr.cast())
                                    .cast::<pg_sys::Node>();
                                (*new_te).expr = rewriter.rewrite_expr(expr_copy).cast();
                                rewritten.push(new_te);
                            }
                            *tlist = rewritten.into_pg();
                        }
                    }
                    cscan
                }
            }
        }
    }

    fn create_custom_scan_state(
        mut builder: CustomScanStateBuilder<Self, Self::PrivateData>,
    ) -> *mut CustomScanStateWrapper<Self> {
        match builder.custom_private().clone() {
            PrivateData::Tantivy {
                indexrelid,
                aggregate_clause,
                ..
            } => {
                builder.custom_state().indexrelid = indexrelid;
                builder.custom_state().execution_rti =
                    unsafe { (*builder.args().cscan).scan.scanrelid as pg_sys::Index };
                builder.custom_state().aggregate_clause = *aggregate_clause.clone();
                builder.custom_state().base_aggregate_clause = Some(*aggregate_clause);
                builder.build()
            }
            PrivateData::DataFusion {
                plan,
                targetlist,
                topk,
                multi_table_clause_count,
                having_filter,
                parallel_mode_ok,
                vector_parallel_inputs,
                vector_pre_elision_query,
            } => {
                let (custom_exprs, custom_scan_tlist) = unsafe {
                    let cscan = builder.args().cscan;
                    let custom_exprs = PgList::<pg_sys::Node>::from_pg((*cscan).custom_exprs)
                        .iter_ptr()
                        .take(multi_table_clause_count)
                        .collect();
                    (custom_exprs, (*cscan).custom_scan_tlist)
                };
                let mut df_state = scan_state::DataFusionAggState {
                    plan,
                    targetlist: *targetlist,
                    topk,
                    custom_exprs,
                    custom_scan_tlist,
                    having_filter,
                    vector_pre_elision_query,
                    base: None,
                    runtime_context: None,
                    runtime: None,
                    physical_plan: None,
                    physical_task_ctx: None,
                    stream: None,
                    current_batch: None,
                    batch_row_idx: 0,
                    group_df_indices: Vec::new(),
                    num_group_exprs: 0,
                    pdb_plan: None,
                    pdb_root_having: None,
                    pdb_agg_json: None,
                    mpp: MppLifecycle::from_plan(parallel_mode_ok),
                    vector_parallel_inputs,
                    launch_timing: None,
                    spilled: Arc::new(AtomicBool::new(false)),
                };
                if df_state.has_postgres_expressions() || df_state.has_parameters() {
                    df_state.base = Some(scan_state::DataFusionAggBase {
                        plan: df_state.plan.clone(),
                        targetlist: df_state.targetlist.clone(),
                        having_filter: df_state.having_filter.clone(),
                    });
                }
                builder.custom_state().datafusion_state = Some(df_state);
                builder.build()
            }
        }
    }

    fn explain_custom_scan(
        state: &CustomScanStateWrapper<Self>,
        _ancestors: *mut pg_sys::List,
        explainer: &mut Explainer,
    ) {
        if let Some(bitmap_exec) = state.custom_state().bitmap_exec.as_ref() {
            explainer.add_text("Bitmap Intersection", bitmap_exec.index_names().join(", "));
            if explainer.is_analyze()
                && let Some((exact, lossy, recheck, rejected)) = bitmap_exec.cursor_stats()
            {
                explainer.add_unsigned_integer("Bitmap Exact Pages", exact, None);
                explainer.add_unsigned_integer("Bitmap Lossy Pages", lossy, None);
                explainer.add_unsigned_integer("Bitmap Recheck Pages", recheck, None);
                explainer.add_unsigned_integer("Bitmap Rejected Docs", rejected, None);
            }
        }

        if state.custom_state().is_datafusion_backend() {
            explainer.add_text("Backend", "DataFusion");
            if let Some(ref df_state) = state.custom_state().datafusion_state {
                // Show indexes from the join tree sources
                let indexes: Vec<String> = df_state
                    .plan
                    .sources()
                    .iter()
                    .map(|s| {
                        let alias = s.scan_info.alias.as_deref().unwrap_or("unknown");
                        format!(
                            "{} ({})",
                            PgSearchRelation::open(s.scan_info.indexrelid).name(),
                            alias
                        )
                    })
                    .collect();
                if !indexes.is_empty() {
                    explainer.add_text("Indexes", indexes.join(", "));
                }

                // Show GROUP BY columns
                if df_state.targetlist.grouping_keys().next().is_some() {
                    // TODO: When grouping on expressions with the same underlying input columns,
                    // it's possible to get dupes here. We should consider rendering the expression
                    // instead, but for now we dedupe.
                    let mut groups: Vec<String> = df_state
                        .targetlist
                        .grouping_keys()
                        .map(|gc| match gc.transform {
                            GroupingTransform::Identity => gc.field_name.clone(),
                            GroupingTransform::TimestampToDate => {
                                format!("date({})", gc.field_name)
                            }
                        })
                        .collect();
                    groups.sort();
                    groups.dedup();
                    explainer.add_text("Group By", groups.join(", "));
                }

                // Show multi-table predicates (non-@@@ cross-table filters)
                let mt_predicates = df_state.plan.multi_table_predicates();
                if !mt_predicates.is_empty() {
                    let preds: Vec<String> = mt_predicates
                        .into_iter()
                        .map(|p| explainer.deparse_serialized(&p.pg_node_string))
                        .collect();
                    explainer.add_text("Multi-Table Filter", preds.join(" AND "));
                }

                // Show join filters (non-equi join conditions)
                fn collect_join_filter_strings(
                    node: &RelNode,
                    explainer: &Explainer,
                    acc: &mut Vec<String>,
                ) {
                    match node {
                        RelNode::Scan(_) => {}
                        RelNode::Filter(filter) => {
                            collect_join_filter_strings(&filter.input, explainer, acc);
                        }
                        RelNode::Unnest(unnest) => {
                            collect_join_filter_strings(&unnest.input, explainer, acc);
                        }
                        RelNode::Join(join) => {
                            if let Some(JoinLevelExpr::PgExpression { pg_node_string, .. }) =
                                &join.filter
                            {
                                acc.push(explainer.deparse_serialized(pg_node_string));
                            }
                            collect_join_filter_strings(&join.left, explainer, acc);
                            collect_join_filter_strings(&join.right, explainer, acc);
                        }
                    }
                }
                let mut join_filters = Vec::new();
                collect_join_filter_strings(&df_state.plan, explainer, &mut join_filters);
                if !join_filters.is_empty() {
                    explainer.add_text("Join Filter", join_filters.join(" AND "));
                }

                // Show aggregates
                let format_agg = |a: &join_targetlist::JoinAggregateEntry| -> String {
                    if a.field_refs.is_empty() {
                        // CountStar displays as "COUNT(*)" — no extra wrapping needed.
                        // Other no-arg aggregates (none currently) also use Display directly.
                        a.agg_kind.to_string()
                    } else {
                        let fields: Vec<&str> =
                            a.field_refs.iter().map(|r| r.field_name.as_str()).collect();
                        format!("{}({})", a.agg_kind, fields.join(", "))
                    }
                };
                let mut aggs: Vec<String> = df_state
                    .targetlist
                    .aggregates
                    .iter()
                    .map(format_agg)
                    .collect();
                for w in &df_state.targetlist.window_aggregates {
                    let desc = match &w.kind {
                        join_targetlist::WindowAggKind::CombinePdbAgg(req) => {
                            format!("pdb.combine_agg(pdb.agg({})) OVER ()", req.agg_json)
                        }
                        join_targetlist::WindowAggKind::SqlAgg { op, input, .. } => match input {
                            None => format!("{op} OVER ()"),
                            Some(join_targetlist::WindowAggInput::GroupColumn(idx)) => {
                                format!(
                                    "{op}({}) OVER ()",
                                    df_state.targetlist.group_columns[*idx].field_name
                                )
                            }
                            Some(join_targetlist::WindowAggInput::Aggregate(idx)) => {
                                format!(
                                    "{op}({}) OVER ()",
                                    format_agg(&df_state.targetlist.aggregates[*idx])
                                )
                            }
                        },
                    };
                    aggs.push(desc);
                }
                if !aggs.is_empty() {
                    explainer.add_text("Aggregates", aggs.join(", "));
                }

                let mut synonym_indexes = Vec::new();
                df_state
                    .plan
                    .visit_queries(&mut |query| synonym_indexes.extend(query.synonym_indexes()));
                explainer.add_synonym_indexes(synonym_indexes);

                // Rebuild and render the DataFusion physical plan so
                // reviewers can see the join/aggregate/network shape PG
                // is about to execute. Matches the joinscan EXPLAIN
                // behaviour. For plain EXPLAIN we build with the leader's
                // session context (distributed planner included) but
                // skip installing the channel resolver: `create_physical_plan`
                // only needs the distributed planner for boundary node
                // construction, not live worker channels. Build failures
                // here shouldn't crash EXPLAIN; surface them as a note.
                Self::render_df_physical_plan(df_state, explainer);
                if explainer.is_verbose()
                    && !debug_parallel_query_is_regress()
                    && let Some(t) = df_state.launch_timing
                {
                    explainer.add_text("MPP Launch", t.explain_text());
                }
            }
            return;
        }

        explainer.add_text("Index", state.custom_state().indexrel().name());
        explainer.add_query(&state.custom_state().aggregate_clause.query());
        state
            .custom_state()
            .aggregate_clause
            .add_to_explainer(explainer);

        if explainer.is_analyze() {
            state.custom_state().segment_pruning.explain(explainer);
            let stats = &state.custom_state().visibility_stats;
            let [skipped, checked, total, requiring_checks] = stats.totals();
            explainer.add_group("Visibility", |explainer| {
                explainer.add_unsigned_integer("Segments Skipped", skipped, None);
                explainer.add_unsigned_integer("Segments Checked", checked, None);
                explainer.add_unsigned_integer("Blocks Total", total, None);
                explainer.add_unsigned_integer("Blocks Requiring Checks", requiring_checks, None);
            });
        }

        if explainer.is_analyze()
            && let Some(parallelism) = &state.custom_state().parallelism
        {
            explainer.add_group("Parallelism", |explainer| {
                parallelism.explain(explainer);
            });
        }

        if gucs::explain_recursive_estimates() && explainer.is_verbose() {
            explainer.add_text(
                "Recursive Query Estimates",
                "(not yet implemented for aggregate scans)",
            );
        }
    }

    fn begin_custom_scan(
        state: &mut CustomScanStateWrapper<Self>,
        estate: *mut pg_sys::EState,
        eflags: i32,
    ) {
        if let Some(df_state) = state.custom_state_mut().datafusion_state.as_mut() {
            // DataFusion logical/physical planning and any MPP manifest pinning / worker launch
            // happen lazily on first `exec_custom_scan`, once `ExecutePlan` has initialized
            // `estate->es_use_parallel_mode`. Only allocate the dedicated `runtime_context`
            // (separate from `ps_ExprContext`, which is reset per emitted row) when the query
            // has runtime expressions or parameters to solve.
            if eflags & (pg_sys::EXEC_FLAG_EXPLAIN_ONLY as i32) == 0 {
                df_state.runtime_context = unsafe { df_state.init_expr_context(estate) };
            }
            return;
        }

        unsafe {
            let rte = pg_sys::exec_rt_fetch(state.custom_state().execution_rti, estate);
            assert!(!rte.is_null());
            let lockmode = (*rte).rellockmode as pg_sys::LOCKMODE;
            // TODO: Opening of the index could be deduped between custom scans: see
            // `BaseScanState::open_relations`.
            state.custom_state_mut().open_relations(lockmode);

            // Initialize the harvested child bitmap scan, if any; registering it in
            // custom_ps lets EXPLAIN render it.
            let cscan = state.csstate.ss.ps.plan.cast::<pg_sys::CustomScan>();
            if let Some(bitmap_exec) = bitmap_intersection::BitmapExec::init(cscan, estate, eflags)
            {
                let mut custom_ps = PgList::<pg_sys::PlanState>::from_pg(state.csstate.custom_ps);
                custom_ps.push(bitmap_exec.planstate());
                state.csstate.custom_ps = custom_ps.into_pg();
                state.custom_state_mut().bitmap_exec = Some(bitmap_exec);
            }

            let custom_state = state.custom_state_mut();
            custom_state.runtime_context = custom_state.init_expr_context(estate);
        }
    }

    fn rescan_custom_scan(state: &mut CustomScanStateWrapper<Self>) {
        state.custom_state_mut().bitmap_cell = None;
        if let Some(bitmap_exec) = state.custom_state_mut().bitmap_exec.as_mut() {
            unsafe { bitmap_exec.rescan() };
        }
        state.custom_state_mut().state = ExecutionState::NotStarted;
        // Reset DataFusion state so rescan rebuilds the plan and stream. The stream
        // goes before the runtime (tokio). `spilled` stays: the warning covers the
        // whole `ExecutorRun`, and a rescan is part of it.
        if let Some(ref mut df_state) = state.custom_state_mut().datafusion_state {
            Self::finish_mpp_execution(df_state, MppTeardown::Rescan);
            df_state.launch_timing = None;
            df_state.pdb_agg_json = None;
            df_state.batch_row_idx = 0;
        }
    }

    fn exec_custom_scan(state: &mut CustomScanStateWrapper<Self>) -> *mut pg_sys::TupleTableSlot {
        if state.custom_state().is_datafusion_backend() {
            Self::exec_datafusion_aggregate(state)
        } else {
            Self::exec_tantivy_aggregate(state)
        }
    }

    fn shutdown_custom_scan(state: &mut CustomScanStateWrapper<Self>) {
        if let Some(df_state) = state.custom_state_mut().datafusion_state.as_mut() {
            shutdown_mpp_scan(
                &mut df_state.stream,
                df_state.runtime.as_ref(),
                df_state.physical_plan.as_ref(),
                &mut df_state.mpp,
                &df_state.spilled,
            );
        }
    }

    fn end_custom_scan(state: &mut CustomScanStateWrapper<Self>) {
        // Explicitly drop DataFusion and Tantivy execution state BEFORE tearing down the
        // bitmap machinery, source manifests, and index relation. Scorers and background
        // tasks can hold bitmap cursors and buffer/relation pins, so everything that can
        // hold a scorer or stream must drop and quiesce first.
        state.custom_state_mut().state = scan_state::ExecutionState::Completed;
        if let Some(mut df_state) = state.custom_state_mut().datafusion_state.take() {
            Self::finish_mpp_execution(&mut df_state, MppTeardown::EndScan);
            drop(df_state);
        }

        state.custom_state_mut().bitmap_cell = None;
        if let Some(bitmap_exec) = state.custom_state_mut().bitmap_exec.take() {
            unsafe { bitmap_exec.shutdown() };
        }

        drop(std::mem::take(
            &mut state.custom_state_mut().source_manifests,
        ));
        state.custom_state_mut().indexrel = None;
    }
}

/// Return the alias name of a Postgres `RangeTblEntry`, or `"unknown"` if the
/// entry has no alias attached. Used by planner-warning messages where we want
/// a stable user-visible label for the rejected relation.
unsafe fn rte_alias_or_unknown(rte: *mut pg_sys::RangeTblEntry) -> String {
    if !(*rte).eref.is_null() && !(*(*rte).eref).aliasname.is_null() {
        std::ffi::CStr::from_ptr((*(*rte).eref).aliasname)
            .to_string_lossy()
            .into_owned()
    } else {
        "unknown".to_string()
    }
}

impl AggregateScan {
    fn finish_mpp_execution(df_state: &mut scan_state::DataFusionAggState, teardown: MppTeardown) {
        teardown_mpp_scan(
            &mut df_state.stream,
            &mut df_state.current_batch,
            &mut df_state.physical_plan,
            &mut df_state.physical_task_ctx,
            &mut df_state.runtime,
            &mut df_state.mpp,
            &df_state.spilled,
            teardown,
        );
    }

    /// Capture per-source `SearchIndexManifest`s for every PgSearchScan
    /// reachable from the aggregate's `RelNode` plan tree. Mirrors
    /// `JoinScan::ensure_source_manifests`. Required at DSM-init time so
    /// `ParallelScanState::size_of` can size the shared region; the buffer
    /// pins must also outlive the scan itself, hence storing on
    /// `AggregateScanState` rather than as a local.
    fn ensure_source_manifests(state: &mut CustomScanStateWrapper<Self>) {
        if !state.custom_state().source_manifests.is_empty() {
            return;
        }
        let Some(df_state) = state.custom_state().datafusion_state.as_ref() else {
            return;
        };
        let manifests: Vec<SearchIndexManifest> = df_state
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

    /// Plan-first MPP launch (#5667). Called with the leader's already-built physical plan:
    /// sizes the worker pool from the plan's widest stage, builds the DSM, and spawns the
    /// needed background workers. `None` means run serially: the plan had nothing to distribute
    /// (no workers were forked at all) or the launch fell back.
    fn launch_mpp(
        state: &mut CustomScanStateWrapper<Self>,
        budget: MppBudget,
        physical: &Arc<dyn ExecutionPlan>,
        runtime: &PgTokioRuntime,
    ) -> Option<crate::postgres::customscan::mpp::glue::MppLeaderState> {
        // Manifests were pinned at exec; `ensure` is idempotent.
        Self::ensure_source_manifests(state);

        // One segment pool per scan occurrence: `build_pdb_aggregate_plan` stamps each cloned
        // join's scans `sources * group + plan_position`, so the pools are the manifest list
        // repeated once per group, and every pool replays its source's captured view (#5993).
        // The optimizer may drop a source's scan, so the highest stamped index only bounds the
        // group count from below; round up to whole repetitions.
        let manifests = &state.custom_state().source_manifests;
        if manifests.is_empty() {
            pgrx::error!("mpp: aggregate launch with no source manifests");
        }
        let mut max_source_idx: Option<usize> = None;
        crate::scan::execution_plan::visit_scan_nodes(physical, &mut |scan| {
            if let Some(idx) = scan.source_idx() {
                max_source_idx = Some(max_source_idx.map_or(idx, |m| m.max(idx)));
            }
        });
        let groups = max_source_idx.map_or(1, |m| m / manifests.len() + 1);
        let all_sources: Vec<SegmentView> = (0..groups * manifests.len())
            .map(|i| manifests[i % manifests.len()].segment_view_for_parallel_workers())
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

    /// Build the aggregate's DataFusion physical plan under `ctx`. `mpp_manifests` marks that
    /// parallel execution is being attempted and stamps each provider's per-source dispatch
    /// metadata (`is_parallel`, `mpp_source_idx`); the worker-bound stage encodes carry that
    /// metadata, so it must be present on the plan the dispatch payload is derived from. It also
    /// carries the views the providers replay, which are the same manifests `launch_mpp` puts in
    /// the DSM. The serial fallback plans without it. An associated fn (not a closure) so the
    /// `df_state` borrow it takes ends at each call site, freeing `state` for the MPP launch in
    /// between.
    fn build_agg_physical_plan(
        df_state: &mut scan_state::DataFusionAggState,
        runtime: &PgTokioRuntime,
        ctx: &datafusion::prelude::SessionContext,
        mpp_manifests: Option<&[SearchIndexManifest]>,
        runtime_expr_context: Option<*mut pg_sys::ExprContext>,
        runtime_planstate: Option<*mut pg_sys::PlanState>,
    ) -> Arc<dyn ExecutionPlan> {
        let custom_scan_tlist = df_state.custom_scan_tlist;
        let built = runtime.block_on(async {
            let built = build_join_aggregate_plan(
                &df_state.plan,
                &df_state.targetlist,
                df_state.topk.as_ref(),
                &df_state.custom_exprs,
                custom_scan_tlist,
                df_state.having_filter.as_ref(),
                ctx,
                runtime_expr_context,
                runtime_planstate,
                mpp_manifests,
            )
            .await?;
            df_state.group_df_indices = built.group_df_indices;
            df_state.num_group_exprs = built.num_group_exprs;
            df_state.pdb_plan = built.pdb_plan;
            df_state.pdb_root_having = built.pdb_root_having;
            build_physical_plan(ctx, built.logical).await
        });
        match built {
            Ok(p) => p,
            Err(e) => pgrx::error!("Failed to build DataFusion aggregate plan: {}", e),
        }
    }

    /// Build the leader's distributed planning `SessionContext` for this `AggregateScan` query,
    /// seeded with `create_aggregate_session_context()`.
    fn build_mpp_plan_context(
        budget: MppBudget,
        metrics: MppMetricsCollection,
    ) -> datafusion::prelude::SessionContext {
        build_mpp_plan_context(create_aggregate_session_context(), budget, metrics)
    }

    /// Rebuild or retrieve the DataFusion physical plan for EXPLAIN rendering.
    ///
    /// In EXPLAIN ANALYZE, the plan is already built (cached on the execution state)
    /// and contains execution metrics. We merge in MPP worker metrics if applicable.
    ///
    /// In plain EXPLAIN, execution hasn't happened, so we must rebuild the physical plan.
    /// When `mpp_budget()` yields a participant ceiling we first rebuild against it
    /// (`resolver = None`) so the distributed planner can emit a `DistributedExec` for display.
    /// If task discovery says launch will not run (#5784 / `max_producer_task_count < 2`),
    /// rebuild serially so the printed shape matches execution.
    fn render_df_physical_plan(
        df_state: &scan_state::DataFusionAggState,
        explainer: &mut Explainer,
    ) {
        let plan: Arc<dyn ExecutionPlan> = if explainer.is_analyze() {
            let Some(plan) = df_state.physical_plan.clone() else {
                return;
            };
            get_plan_with_merged_metrics(
                &plan,
                df_state.physical_task_ctx.as_ref(),
                df_state.mpp.is_active(),
                df_state.runtime.is_some(),
                explainer,
            )
        } else {
            // Rebuild the physical shape without executor state. Providers with runtime
            // expressions open an unfiltered metadata reader and keep those expressions
            // on the display plan; they must not evaluate functions or prepared parameters.
            // Other heap filters still need a context to initialize their expression states.
            let expr_context = ExprContextGuard::new();

            let custom_scan_tlist = df_state.custom_scan_tlist;
            let Ok(runtime) = PgTokioRuntime::new() else {
                explainer.add_text("DataFusion Plan", "(tokio runtime unavailable)");
                return;
            };
            let build_with = |ctx: &datafusion::prelude::SessionContext| {
                runtime.block_on(async {
                    let built = build_join_aggregate_plan(
                        &df_state.plan,
                        &df_state.targetlist,
                        df_state.topk.as_ref(),
                        &df_state.custom_exprs,
                        custom_scan_tlist,
                        df_state.having_filter.as_ref(),
                        ctx,
                        Some(expr_context.as_ptr()),
                        None,
                        None,
                    )
                    .await?;
                    build_physical_plan(ctx, built.logical).await
                })
            };
            let budget = mpp_budget(df_state.mpp.is_eligible(), &df_state.plan)
                .filter(|budget| df_state.vector_allows_mpp(budget));
            let plan_result = if let Some(budget) = budget {
                // EXPLAIN-time: skip the DSM gRPC channel resolver install (no execution).
                // Plan against the cap first; fall back to serial when launch would not run (#5784).
                match build_with(&Self::build_mpp_plan_context(
                    budget,
                    MppMetricsCollection::Disabled,
                )) {
                    Ok(mpp_plan) if mpp_plan_has_data_parallelism(&mpp_plan) => Ok(mpp_plan),
                    Ok(_) => build_with(&create_aggregate_session_context()),
                    Err(e) => Err(e),
                }
            } else {
                build_with(&create_aggregate_session_context())
            };
            match plan_result {
                Ok(p) => p,
                Err(e) => {
                    explainer.add_text(
                        "DataFusion Plan",
                        format!("(rebuild failed during EXPLAIN: {e})"),
                    );
                    return;
                }
            }
        };

        if explainer.is_analyze() {
            vector_explain::explain_vector_tables(&plan, explainer);
        }
        explain_physical_plan(&plan, explainer);
    }

    /// Existing single-table Tantivy aggregate path.
    fn build_tantivy_aggregate_path(
        builder: CustomPathBuilder<Self>,
        has_paradedb_agg: bool,
        shape: GroupingShape,
    ) -> Vec<pg_sys::CustomPath> {
        let parent_relids = builder.args().input_rel().relids;
        let Some(heap_rti) = (unsafe { range_table::bms_exactly_one_member(parent_relids) }) else {
            return Vec::new();
        };
        let heap_rte = unsafe {
            range_table::get_rte(
                builder.args().root().simple_rel_array_size as usize,
                builder.args().root().simple_rte_array,
                heap_rti,
            )
        };
        let Some(heap_rte) = heap_rte else {
            return Vec::new();
        };

        // If it's not a plain relation (e.g. it's a partitioned table), we can't do Tantivy agg directly.
        // Parent partitioned tables are not yet supported for aggregate pushdown.
        let Some(heap_relid) = range_table::get_plain_relation_relid(heap_rte) else {
            if has_paradedb_agg {
                pgrx::error!(
                    "Cannot execute pdb.agg: unsupported relation type (e.g., partitioned table or view)"
                );
            }
            return Vec::new();
        };

        let (_table, index) = if has_paradedb_agg {
            lookup_paradedb_index(heap_relid).unwrap_or_report(|| {
                "Cannot execute pdb.agg: table must have a ParadeDB index".to_string()
            })
        } else {
            let Some(found) = rel_get_paradedb_index(heap_relid) else {
                return Vec::new();
            };
            found
        };

        // Such a `pdb.agg()` query comes here only when the DataFusion backend
        // cannot run its spec, and this backend has no row to read the column from.
        let ungrouped_pdb_agg =
            has_paradedb_agg && unsafe { groupby::has_ungrouped_column(builder.args()) };

        let index_oid = index.oid();
        let source_context = SourceContext::new(
            heap_rti,
            PgSearchRelation::open(heap_relid),
            Some(index),
            None,
        );
        match AggregateCSClause::build_with_scan_tlist(builder, &source_context) {
            Ok((builder, mut aggregate_clause, raw_scan_tlist)) => {
                Self::mark_contexts_successful(unsafe { rte_alias_or_unknown(heap_rte) });

                let builder = unsafe {
                    Self::attach_bitmap_intersection(
                        builder.set_rows(shape.rows()),
                        heap_rti,
                        index_oid,
                        &mut aggregate_clause,
                    )
                };

                let mut custom_path = builder.build(PrivateData::Tantivy {
                    heap_rti,
                    indexrelid: index_oid,
                    aggregate_clause: Box::new(aggregate_clause),
                });
                // Sidecar layout, checked by plan_custom_path:
                // [PrivateData JSON, raw TargetEntry List].
                unsafe {
                    let mut private_list =
                        PgList::<pg_sys::Node>::from_pg(custom_path.custom_private);
                    private_list.push(raw_scan_tlist.into_pg().cast());
                    custom_path.custom_private = private_list.into_pg();
                }

                vec![custom_path]
            }
            Err(CustomScanBuildError::NotInteresting) => Vec::new(),
            Err(error) => {
                if ungrouped_pdb_agg {
                    pgrx::error!(
                        "Cannot execute pdb.agg: the DataFusion backend cannot run this spec, \
                         and the Tantivy backend cannot return a column that PostgreSQL does \
                         not group on, such as a GROUP BY key that the WHERE clause sets to \
                         one value"
                    );
                } else if has_paradedb_agg {
                    let text = error.text(|reason| format!("Cannot execute pdb.agg: {reason}"));
                    report_warning_text(&text, PgLogLevel::ERROR);
                } else if gucs::enable_aggregate_custom_scan()
                    && gucs::planner_warnings() != gucs::PlannerWarnings::Off
                {
                    let text = error.text(|reason| match error {
                        // The remedy for these reasons is in the HINT, so the message does not
                        // suggest turning off the warning.
                        CustomScanBuildError::NotColumnar(_)
                        | CustomScanBuildError::PartialIndex(_) => {
                            format!("Aggregate Scan not used: {reason}")
                        }
                        _ => format!(
                            "Aggregate Scan not used: {reason}. \
                             To disable this warning: SET paradedb.planner_warnings = 'off'"
                        ),
                    });
                    Self::add_planner_warning(text, _table.name().to_string());
                }
                Vec::new()
            }
        }
    }

    /// Attach a harvested bitmap-intersection child, rewriting the covered
    /// HeapFilters and surfacing the bitmap build cost on the path.
    unsafe fn attach_bitmap_intersection(
        mut builder: CustomPathBuilder<Self>,
        heap_rti: pg_sys::Index,
        bm25_oid: pg_sys::Oid,
        aggregate_clause: &mut AggregateCSClause,
    ) -> CustomPathBuilder<Self> {
        let root = builder.args().root;
        let base_rel = {
            let root = unsafe { &*root };
            if !root.simple_rel_array.is_null() && (heap_rti as i32) < root.simple_rel_array_size {
                unsafe { *root.simple_rel_array.add(heap_rti as usize) }
            } else {
                std::ptr::null_mut()
            }
        };

        let bm25_row_estimate = unsafe { base_rel.as_ref() }
            .filter(|base_rel| base_rel.tuples > 0.0)
            .map(|base_rel| base_rel.tuples * PARAMETERIZED_SELECTIVITY);
        if let Some(harvested) = unsafe {
            BitmapPlanner::from_search_query(
                root,
                base_rel,
                bm25_oid,
                &aggregate_clause.query(),
                bm25_row_estimate,
            )
            .and_then(|planner| planner.harvest())
        } {
            unsafe { harvested.rewrite_query(aggregate_clause.query_mut()) };
            let mut children = PgList::<pg_sys::Path>::new();
            children.push(harvested.path);
            let startup_cost = builder.startup_cost() + harvested.build_cost;
            let total_cost = builder.total_cost() + harvested.build_cost;
            builder = builder
                .set_custom_paths(children)
                .set_startup_cost(startup_cost)
                .set_total_cost(total_cost);
        }
        builder
    }

    /// New DataFusion-backed aggregate path for JOINs.
    fn build_datafusion_aggregate_path(
        builder: CustomPathBuilder<Self>,
        required_pdb_func: Option<RequiredPdbFunc>,
        shape: GroupingShape,
        pdb_route: Option<PdbAggRoute>,
    ) -> Vec<pg_sys::CustomPath> {
        let context = unsafe { decline_context(builder.args()) };
        let is_join_distinct = shape.is_distinct()
            && unsafe {
                builder
                    .args()
                    .scan_join_rel()
                    .is_some_and(|r| r.reloptkind == pg_sys::RelOptKind::RELOPT_JOINREL)
            }
            && gucs::enable_join_custom_scan();
        match Self::try_build_datafusion_aggregate_path(
            builder,
            required_pdb_func.is_some(),
            shape,
            pdb_route,
        ) {
            Ok(path) => vec![path],
            Err(AggregatePathDecline::Quiet) => Vec::new(),
            Err(AggregatePathDecline::Warn(reason)) => {
                if let Some(func) = required_pdb_func {
                    reason.emit_error(func);
                } else if gucs::planner_warnings() != gucs::PlannerWarnings::Off {
                    // Suppress AggregateScan decline warnings for DISTINCT over a join
                    // when JoinScan is enabled: JoinScan evaluates DISTINCT joins at
                    // UPPERREL_FINAL (with support for expressions and late materialization).
                    // Emitting an AggregateScan warning here produces false-alarm warnings
                    // on queries that JoinScan subsequently accepts and plans.
                    if !is_join_distinct {
                        reason.emit(context);
                    }
                }
                Vec::new()
            }
        }
    }

    /// Body of [`Self::build_datafusion_aggregate_path`] in `?`-style.
    /// Mirrors the JoinScan `try_build_join_custom_path` shape: `Quiet` for
    /// silent gates that don't qualify as a join we'd accelerate, and
    /// `Warn(reason)` for validation failures past the "candidate" boundary
    /// that owe the planner a NOTICE.
    fn try_build_datafusion_aggregate_path(
        builder: CustomPathBuilder<Self>,
        has_paradedb_agg: bool,
        shape: GroupingShape,
        pdb_route: Option<PdbAggRoute>,
    ) -> Result<pg_sys::CustomPath, AggregatePathDecline> {
        let root = builder.args().root;
        let Some(input_rel) = (unsafe { builder.args().scan_join_rel() }) else {
            return Err(AggregatePathDecline::Quiet);
        };

        // Silent gates: no sources, or no ParadeDB index at all → not a candidate.
        let sources = unsafe { collect_join_agg_sources(root, input_rel) };
        if sources.is_empty() {
            return Err(AggregatePathDecline::Quiet);
        }
        if !has_any_paradedb_index(&sources) {
            return Err(AggregatePathDecline::Quiet);
        }

        // Below this line every Err carries a planner warning.
        let warn = |reason| AggregatePathDecline::Warn(reason);

        // Check if any RTI was dropped by collect_join_agg_sources (e.g., subqueries)
        let expected_rtis = unsafe { pgrx::pg_sys::bms_num_members(input_rel.relids) } as usize;
        if sources.len() != expected_rtis {
            let rtis: Vec<pgrx::pg_sys::Index> = unsafe {
                crate::postgres::customscan::range_table::bms_iter(input_rel.relids).collect()
            };
            for rti in rtis {
                if !sources.iter().any(|s| s.heap_rti == rti) {
                    let rte = unsafe {
                        crate::postgres::customscan::range_table::get_rte(
                            (*root).simple_rel_array_size as usize,
                            (*root).simple_rte_array,
                            rti,
                        )
                    };
                    if let Some(rte_ptr) = rte {
                        let rtekind = unsafe { (*rte_ptr).rtekind };
                        // RTE_JOIN represents the join itself, not a base table we'd scan
                        if rtekind == pgrx::pg_sys::RTEKind::RTE_JOIN {
                            continue;
                        }

                        // Check if this is a supported lateral unnest
                        if let Some(unnest_info) = (unsafe {
                            crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest_from_rte(
                                root,
                                FunctionRti(rti),
                                rte_ptr,
                            )
                        }) && sources
                            .iter()
                            .any(|s| s.heap_rti == unnest_info.source_rti.0)
                        {
                            continue;
                        }

                        // Silent decline for subqueries with limits, as they are
                        // handled efficiently by the BaseScan TopK pushdown natively.
                        // We check recursively because the limit might be nested inside CTEs
                        // or UNION arms within the subquery.
                        if rtekind == pgrx::pg_sys::RTEKind::RTE_SUBQUERY {
                            let subquery = unsafe { (*rte_ptr).subquery };
                            if !subquery.is_null() && query_will_use_topk(subquery) {
                                return Err(AggregatePathDecline::Quiet);
                            }
                        }

                        return Err(warn(AggregateDeclineReason::Other(unsafe {
                            unsupported_source(rte_ptr)
                        })));
                    } else {
                        return Err(warn(AggregateDeclineReason::Other(format!(
                            "RTI {} not found in simple_rte_array",
                            rti
                        ))));
                    }
                }
            }
        }

        if shape.is_distinct() {
            // DISTINCT ON can't be modelled as an aggregate. A GROUP BY under a
            // DISTINCT ON still pushes down, with PG applying the DISTINCT ON
            // above the grouped output, so this is gated on the shape.
            let has_distinct_on = {
                let parse = builder.args().root().parse;
                !parse.is_null() && unsafe { (*parse).hasDistinctOn }
            };
            if has_distinct_on {
                return Err(warn(AggregateDeclineReason::DistinctOn));
            }

            if unsafe { shape.has_nondeterministic_collation() } {
                return Err(warn(AggregateDeclineReason::NondeterministicCollation));
            }
        }

        // All tables must have ParadeDB indexes (DataFusion scans all via PgSearchTableProvider).
        if !all_have_paradedb_index(&sources) {
            return Err(warn(AggregateDeclineReason::NotAllParadeDb));
        }

        let path_info = match datafusion_build::check_join_path_predicates(
            root,
            input_rel.cheapest_total_path,
            &sources,
        ) {
            datafusion_build::JoinPathPredicateCheck::Complete(info) => info,
            datafusion_build::JoinPathPredicateCheck::Unsupported(reason) => {
                return Err(warn(AggregateDeclineReason::JoinPredicate(reason)));
            }
            datafusion_build::JoinPathPredicateCheck::IncompletePath(tag) => {
                pgrx::debug1!(
                    "AggregateScan declined because the selected lower join path contains an opaque node: {tag:?}"
                );
                return Err(warn(AggregateDeclineReason::Other(
                    "the selected lower join path cannot be inspected completely".into(),
                )));
            }
        };

        // Extract the join tree from the parse tree
        let (mut plan, multi_table_clauses) =
            unsafe { extract_join_tree_from_parse(root, &sources, path_info) }
                .map_err(|e| warn(AggregateDeclineReason::JoinTree(e)))?;

        let is_join = input_rel.reloptkind == pg_sys::RelOptKind::RELOPT_JOINREL;
        // The planner can simplify the operator out of the quals, so the query as written counts too.
        if is_join
            && !has_paradedb_agg
            && !gucs::enable_custom_scan_without_operator()
            && !plan.has_search_predicate()
            && !sources.iter().any(|source| unsafe {
                search_operator_relations::applies_to(root, source.heap_rti)
            })
        {
            return Err(AggregatePathDecline::Quiet);
        }

        rewrite_and_validate_join_keys(&mut plan, root)
            .map_err(|e| warn(AggregateDeclineReason::Other(e)))?;

        // Extract aggregate target list (GROUP BY + aggregates). The distinct vector pushdown takes
        // one query shape; every other query is extracted without it.
        let pushed = if pdb_route.is_none() {
            unsafe {
                vector_distinct::plan_pushdown(
                    builder.args(),
                    &sources,
                    &plan,
                    shape,
                    &multi_table_clauses,
                )
            }
        } else {
            None
        };
        let (extracted_target, distinct_key) = match pushed {
            Some((extracted_target, key)) => (extracted_target, Some(key)),
            None => {
                let extracted_target = unsafe {
                    extract_aggregate_targetlist(
                        builder.args(),
                        &sources,
                        &plan,
                        shape,
                        pdb_route,
                        false,
                    )
                }
                .map_err(|e| warn(AggregateDeclineReason::TargetList(e)))?;
                (extracted_target, None)
            }
        };
        let targetlist = extracted_target.targetlist();

        let mut predicates = plan.search_predicates();
        for p in extracted_target.filter_predicates() {
            if !predicates.contains(&p) {
                predicates.push(p);
            }
        }
        crate::postgres::customscan::joinscan::build::assign_tagged_queries(
            plan.sources_mut(),
            &predicates,
        );

        // Populate the fast fields on each source so PgSearchTableProvider exposes them.
        // This fails if join key fields aren't indexed as fast fields.
        unsafe {
            datafusion_build::populate_required_fields(&mut plan, targetlist, &multi_table_clauses)
        }
        .map_err(|e| warn(AggregateDeclineReason::Other(e)))?;

        // `pdb.agg()` decides the visibility check for the whole query, so every
        // source scans under the one resolved mode. This is the mode of the settings
        // known here: `resolve_visibility` sets the one each execution has.
        let visibility = AggVisibility::shared_when_planned(
            targetlist.pdb_agg_requests().map(|r| &r.visibility),
        );
        for source in plan.sources_mut() {
            source.scan_info.mvcc_visibility = visibility;
        }

        // Detect ORDER BY + LIMIT for TopK pushdown into DataFusion, whose
        // SortExec(fetch=K) keeps a bounded TopK heap. At UPPERREL_FINAL there
        // is no Sort/Limit node above us, so ORDER BY and LIMIT/OFFSET must be
        // pushed down completely into DataFusion.
        let topk = unsafe { detect_join_aggregate_topk(builder.args(), &extracted_target, shape) }
            .map_err(|e| warn(AggregateDeclineReason::Other(e)))?;

        // Extract HAVING clause if present.
        //
        // HAVING produces `AggRef`/`GroupRef`, never `ColumnRef`, so the
        // FILTER `T_Var` arm is unreachable from here. But the HAVING
        // matchers need the plan tree anyway to recover a source's rti
        // from `plan_position` when matching parse-tree Vars to extracted
        // targetlist refs: the plan is the system of record for rti, the
        // targetlist refs themselves don't carry it.
        let outer_root_id =
            crate::postgres::customscan::joinscan::build::PlannerRootId::from(builder.args().root);
        let having_filter = {
            let parse = unsafe { builder.args().root().parse.as_ref() };
            if let Some(parse) = parse
                && !parse.havingQual.is_null()
            {
                let having = privdat::FilterExpr::from_pg_node(
                    parse.havingQual,
                    &datafusion_build::FilterExprBuildContext::Having {
                        extracted_target: &extracted_target,
                        plan: &plan,
                        outer_root_id,
                    },
                )
                .ok_or_else(|| {
                    warn(AggregateDeclineReason::Other(
                        "HAVING clause cannot be translated for aggregate-on-join".into(),
                    ))
                })?;
                // HAVING literals compare as f64, but numeric SUM/AVG results
                // are decimal-bytes blobs; the comparison would be garbage.
                if having.any_agg_ref(&|idx| {
                    targetlist
                        .aggregates
                        .get(idx)
                        .is_some_and(|a| a.numeric.is_some())
                }) {
                    return Err(warn(AggregateDeclineReason::Other(
                        "HAVING on a NUMERIC aggregate is not supported".into(),
                    )));
                }
                Some(having)
            } else {
                None
            }
        };

        let vector_pre_elision_query = distinct_key.and_then(|key| {
            vector_distinct::attach_distinct_key(&mut plan, &extracted_target, key)
        });

        // MPP launches its own background workers from `exec_custom_scan` through the builder, so the
        // path stays serial to PG. Marking it parallel-aware would make PG plan a Gather over it and
        // spawn a redundant second worker set whose serial aggregates duplicate the result.
        // TODO: Model PostgreSQL's `parallel_setup_cost` and `parallel_tuple_cost` GUCs when
        // costing MPP-eligible DataFusion AggregateScan paths.

        // Set the pathtarget to the grouping output columns so the Sort/Limit
        // nodes above can resolve their Var references. Required for DISTINCT
        // (output_rel.reltarget.exprs is empty); for GROUP BY it equals the
        // builder's default.
        let has_pushed_order = topk.as_ref().is_some_and(|t| !t.sorts.is_empty());
        let builder = builder
            .set_pathtarget(shape.reltarget())
            .set_rows(shape.rows());

        let mut hazard_exprs = Vec::new();
        unsafe { plan.collect_parallel_hazard_exprs(&mut hazard_exprs) };
        hazard_exprs.extend(
            multi_table_clauses
                .iter()
                .map(|&e| e.cast::<pg_sys::Node>()),
        );
        let parallel_mode_ok = unsafe {
            sources_and_exprs_allow_parallel(
                root,
                plan.sources().into_iter().map(|s| s.scan_info.heaprelid),
                hazard_exprs,
            )
        };

        // Build the custom path with DataFusion private data
        let multi_table_clause_count = multi_table_clauses.len();
        let (targetlist, raw_scan_tlist) = unsafe { extracted_target.into_parts() };
        let mut custom_path = builder.build(PrivateData::DataFusion {
            plan,
            targetlist: Box::new(targetlist),
            topk,
            multi_table_clause_count,
            having_filter,
            parallel_mode_ok,
            vector_parallel_inputs: None,
            vector_pre_elision_query,
        });
        // The scan returns its rows in ORDER BY order, so Postgres can put its
        // Limit straight on top instead of sorting the K rows again.
        if has_pushed_order {
            custom_path.path.pathkeys = unsafe { (*root).sort_pathkeys };
        }

        // Sidecar layout, checked by plan_custom_path:
        // [PrivateData JSON, raw TargetEntry List, predicate Exprs].
        unsafe {
            let mut private_list = PgList::<pg_sys::Node>::from_pg(custom_path.custom_private);
            private_list.push(raw_scan_tlist.into_pg().cast());
            for clause in multi_table_clauses {
                private_list.push(clause.cast());
            }
            custom_path.custom_private = private_list.into_pg();
        }

        Ok(custom_path)
    }

    /// Execute the Tantivy aggregate path: drive `aggregation_results_iter`
    /// one row at a time, fill `ss_ScanTupleSlot` (the raw `[groups..., aggregates...]`
    /// slot from `custom_scan_tlist`) in per-tuple memory, and project via
    /// PostgreSQL's `ExecProject` when `ps_ProjInfo` is present.
    fn exec_tantivy_aggregate(
        state: &mut CustomScanStateWrapper<Self>,
    ) -> *mut pg_sys::TupleTableSlot {
        let Some(row) = Self::advance_tantivy_state(state) else {
            return std::ptr::null_mut();
        };

        let scan_slot = state.scanslot();
        assert!(
            !scan_slot.is_null(),
            "aggregate scan slot must be initialized"
        );
        let projection_info = state.projection_info();
        let expr_context = state.csstate.ss.ps.ps_ExprContext;
        assert!(
            !expr_context.is_null(),
            "aggregate expression context must be initialized"
        );
        assert!(
            projection_info.is_null()
                || unsafe { (*projection_info).pi_exprContext == expr_context },
            "aggregate projection must use the CustomScan expression context"
        );

        unsafe {
            // Clear before resetting per-tuple memory so the slot doesn't point at freed memory.
            pg_sys::ExecClearTuple(scan_slot);
            // CustomScan callbacks bypass ExecScan, which normally resets this context
            // once per emitted row.
            let mut per_tuple_context =
                PgMemoryContexts::For((*expr_context).ecxt_per_tuple_memory);
            per_tuple_context.reset();

            let tupdesc = PgTupleDesc::from_pg_unchecked((*scan_slot).tts_tupleDescriptor);
            let custom_state = state.custom_state();
            let index_info = custom_state
                .precomputed_index_info()
                .expect("should be initialized by now");
            // By-reference Datums (strings, jsonb, numeric) must land in per-tuple memory,
            // not the per-query context.
            per_tuple_context.switch_to(|_| {
                fill_slot_from_row(
                    scan_slot,
                    &tupdesc,
                    &row,
                    &custom_state.aggregate_clause,
                    index_info,
                );
            });

            if projection_info.is_null() {
                return scan_slot;
            }
            (*expr_context).ecxt_scantuple = scan_slot;
            pg_sys::ExecProject(projection_info)
        }
    }

    /// Drive the Tantivy execution state machine: lazily kick off the
    /// aggregate iterator on the first call, return the next row on
    /// subsequent calls, and transition to `Completed` when the iterator
    /// is exhausted.
    fn advance_tantivy_state(
        state: &mut CustomScanStateWrapper<Self>,
    ) -> Option<AggregationResultsRow> {
        let row = match &mut state.custom_state_mut().state {
            ExecutionState::Completed => return None,
            ExecutionState::NotStarted => {
                // Execute the aggregate, and change the state to Emitting.
                count_index_scan(state.custom_state().indexrel());
                let mut row_iter = aggregation_results_iter(state);
                let first = row_iter.next();
                state.custom_state_mut().state = ExecutionState::Emitting(row_iter);
                first
            }
            ExecutionState::Emitting(row_iter) => row_iter.next(),
        };
        if row.is_none() {
            state.custom_state_mut().state = ExecutionState::Completed;
        }
        row
    }

    /// Execute the DataFusion aggregate path: build plan, consume Arrow batches,
    /// project each row to a Postgres TupleTableSlot.
    fn exec_datafusion_aggregate(
        state: &mut CustomScanStateWrapper<Self>,
    ) -> *mut pg_sys::TupleTableSlot {
        // This is the raw `[groups..., aggregates..., resjunk...]` slot
        // created by ExecInitCustomScan from custom_scan_tlist.
        let scan_slot = state.scanslot();
        assert!(
            !scan_slot.is_null(),
            "aggregate scan slot must be initialized"
        );

        // Capture before the mutable borrow on `datafusion_state`. `ps_ExprContext` is
        // threaded down to each `PgSearchTableProvider` for per-row heap filter evaluation;
        // runtime expressions and parameters are pre-solved below into `runtime_context`.
        let ps_expr_context = state.csstate.ss.ps.ps_ExprContext;
        let runtime_expr_context = (!ps_expr_context.is_null()).then_some(ps_expr_context);
        let ps = state.planstate();
        let runtime_planstate = (!ps.is_null()).then_some(ps);

        let first_call = state
            .custom_state()
            .datafusion_state
            .as_ref()
            .is_some_and(|d| d.runtime.is_none());

        // First call: build and execute the DataFusion plan
        if first_call {
            // Solve all runtime Postgres expressions and parameters on the main thread before
            // entering `PgTokioRuntime::block_on` (#7593): `block_on` holds `HeldInterrupts`
            // (breaking parallel InitPlan DSM allocation) and installs a Tokio runtime context
            // (panicking if an InitPlan itself calls `block_on`).
            let estate = state.csstate.ss.ps.state;
            let df_state = state
                .custom_state_mut()
                .datafusion_state
                .as_mut()
                .expect("DataFusion state must be initialized");
            let runtime_context = df_state.runtime_context;
            df_state.init_search_query_input();
            let mut vector_ordered = false;
            for source in df_state.plan.sources_mut() {
                if let Some(order_by) = &mut source.scan_info.vector_order_by {
                    // SAFETY: `estate` and `ps` are this scan's live executor state, and the
                    // query vector's `Param` or expression was planned against them.
                    if unsafe { order_by.resolve_query_vector(estate, ps) } {
                        vector_ordered = true;
                    } else {
                        // A NULL InitPlan query vector makes every distance NULL (a tie). Drop
                        // the vector ordering and restore any elided NULL filters.
                        source.scan_info.vector_order_by = None;
                        source
                            .scan_info
                            .fields
                            .retain(|f| !f.field.is_vector_score());
                        if let Some(query) = &df_state.vector_pre_elision_query {
                            source.scan_info.mode = ScanMode::Standard {
                                query: Arc::clone(query),
                            };
                        }
                    }
                }
            }
            if df_state.has_postgres_expressions() || df_state.has_parameters() {
                let runtime_context = runtime_context
                    .expect(
                        "a query with runtime expressions needs the context from init_expr_context",
                    )
                    .as_ptr();
                df_state.init_postgres_expressions(ps);
                df_state.solve_postgres_expressions(runtime_context);
            }

            let runtime = PgTokioRuntime::new()
                .unwrap_or_else(|e| pgrx::error!("Failed to create tokio runtime: {}", e));

            // Evaluate MPP eligibility once here on first tuple pull (`ExecutePlan` has now set
            // `estate->es_use_parallel_mode`, which is still `false` during `ExecutorStart` and
            // remains `false` for partial portal fetches, cursors, and PL/pgSQL `FOR` loops).
            let mpp_budget = {
                let df_state = state
                    .custom_state()
                    .datafusion_state
                    .as_ref()
                    .expect("DataFusion state must be initialized");
                unsafe { exec_mpp_budget(estate, df_state.mpp.is_eligible(), &df_state.plan) }
                    .filter(|budget| df_state.vector_allows_mpp(budget))
            };

            // On an MPP attempt, layer the distributed planner over the aggregate
            // profile so `create_physical_plan` produces a `DistributedExec`, with
            // the scan's participant ceiling as `target_partitions`. The channel resolver
            // is an execute-time concern; the exec session below carries it once the workers
            // are committed.
            let is_mpp = mpp_budget.is_some();
            let mpp_metrics = MppMetricsCollection::from_instrument(state.csstate.ss.ps.instrument);
            // EXPLAIN ANALYZE of a vector-ordered source reports its scan's vector search counters.
            let collect_vector_metrics = vector_ordered && mpp_metrics.is_enabled();
            let remote_candidate = mpp_budget.and_then(|base_budget| {
                let sources = state
                    .custom_state()
                    .datafusion_state
                    .as_ref()
                    .expect("DataFusion state must be initialized")
                    .plan
                    .sources();
                let has_unsupported = vector_ordered
                    || sources.iter().any(|s| {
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
            let plan_ctx = if let Some((remote_budget, ref remote_urls)) = remote_candidate {
                crate::postgres::customscan::mpp::remote_worker::build_remote_mpp_plan_context(
                    create_aggregate_session_context(),
                    remote_budget,
                    remote_urls,
                    mpp_metrics,
                )
            } else if let Some(budget) = mpp_budget {
                Self::build_mpp_plan_context(budget, mpp_metrics)
            } else {
                create_serial_execution_context(collect_vector_metrics)
            };

            // Lock before pinning the manifests.
            let snapshot = unsafe { pg_sys::GetActiveSnapshot() };
            for source in state
                .custom_state()
                .datafusion_state
                .as_ref()
                .expect("DataFusion state must be initialized")
                .plan
                .sources()
            {
                predicate_lock_read_oid(source.scan_info.heaprelid, snapshot);
                if source.scan_info.indexrelid != pg_sys::InvalidOid {
                    count_index_scan(&PgSearchRelation::open(source.scan_info.indexrelid));
                }
            }
            // Capture before the `df_state` borrow below. The providers build their readers
            // from these manifests, and `launch_mpp` ships their views to the workers.
            let mpp_manifests: Vec<SearchIndexManifest> = if is_mpp {
                Self::ensure_source_manifests(state);
                state.custom_state().source_manifests.to_vec()
            } else {
                Vec::new()
            };

            let t_plan = std::time::Instant::now();
            let physical_plan = {
                let df_state = state
                    .custom_state_mut()
                    .datafusion_state
                    .as_mut()
                    .expect("DataFusion state must be initialized");
                Self::resolve_visibility(df_state, estate);
                Self::resolve_threshold_visibility(df_state);
                Self::build_agg_physical_plan(
                    df_state,
                    &runtime,
                    &plan_ctx,
                    is_mpp.then_some(mpp_manifests.as_slice()),
                    runtime_expr_context,
                    runtime_planstate,
                )
            };
            let plan_us = t_plan.elapsed().as_micros() as u64;

            let remote_participants = remote_candidate.as_ref().map(|(b, _)| b.participants());
            let mut can_reuse_for_local_dsm = false;
            let remote_started = if let Some((remote_budget, remote_urls)) = remote_candidate {
                if !mpp_plan_has_data_parallelism(&physical_plan) {
                    Some(None)
                } else {
                    let summary = crate::scan::execution_plan::prepare_remote_plan(&physical_plan);
                    can_reuse_for_local_dsm = summary.can_reuse_for_local_dsm;
                    if !summary.has_unsupported_remote_features
                        && summary.has_remote_eligible_stage_task
                    {
                        let full_source_views: Vec<crate::index::mvcc::SegmentView> = mpp_manifests
                            .iter()
                            .map(|m| m.segment_view_for_parallel_workers())
                            .collect();
                        let spilled = Arc::clone(
                            &state
                                .custom_state()
                                .datafusion_state
                                .as_ref()
                                .expect("DataFusion state must be initialized")
                                .spilled,
                        );
                        match crate::postgres::customscan::mpp::remote_worker::start_remote_mpp_leader(
                            create_aggregate_session_context(),
                            remote_budget,
                            remote_urls,
                            full_source_views,
                            runtime_expr_context,
                            summary.mutable_source_indices,
                            summary.remote_heap_oids,
                            &runtime,
                            spilled,
                            mpp_metrics,
                        ) {
                            Ok((exec_ctx, leader)) => Some(Some((exec_ctx, leader))),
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

            let (ctx, physical_plan) = match remote_started {
                Some(Some((exec_ctx, leader))) => {
                    let df_state = state
                        .custom_state_mut()
                        .datafusion_state
                        .as_mut()
                        .expect("DataFusion state must be initialized");
                    let mut timing = leader.timing;
                    timing.plan_us = plan_us;
                    df_state.launch_timing = Some(timing);
                    df_state.mpp = MppLifecycle::remote_active(leader);
                    (exec_ctx, physical_plan)
                }
                Some(None) => {
                    let df_state = state
                        .custom_state_mut()
                        .datafusion_state
                        .as_mut()
                        .expect("DataFusion state must be initialized");
                    df_state.mpp = MppLifecycle::Disabled;
                    let serial_ctx = create_serial_execution_context(collect_vector_metrics);
                    let plan = Self::build_agg_physical_plan(
                        df_state,
                        &runtime,
                        &serial_ctx,
                        None,
                        runtime_expr_context,
                        runtime_planstate,
                    );
                    (serial_ctx, plan)
                }
                None => {
                    // If `physical_plan` was built under `RemotePlanConfig` and declined remote
                    // execution, rebuild for local DSM MPP only when scan states or partition
                    // counts diverged from local DSM planning.
                    let local_physical_plan = if let Some(budget) = mpp_budget
                        && plan_ctx
                            .state()
                            .config()
                            .get_extension::<crate::scan::execution_plan::RemotePlanConfig>()
                            .is_some()
                        && !(can_reuse_for_local_dsm
                            && remote_participants == Some(budget.participants()))
                    {
                        let local_plan_ctx = Self::build_mpp_plan_context(budget, mpp_metrics);
                        let df_state = state
                            .custom_state_mut()
                            .datafusion_state
                            .as_mut()
                            .expect("DataFusion state must be initialized");
                        Self::build_agg_physical_plan(
                            df_state,
                            &runtime,
                            &local_plan_ctx,
                            Some(mpp_manifests.as_slice()),
                            runtime_expr_context,
                            runtime_planstate,
                        )
                    } else {
                        physical_plan
                    };
                    // On a launch fallback (nothing to distribute, or too few attached workers) no
                    // workers remain and the `DistributedExec` shape has no mesh to read from, so
                    // replan serially below.
                    let leader = if let Some(budget) = mpp_budget {
                        Self::launch_mpp(state, budget, &local_physical_plan, &runtime)
                    } else {
                        None
                    };

                    let df_state = state
                        .custom_state_mut()
                        .datafusion_state
                        .as_mut()
                        .expect("DataFusion state must be initialized");
                    if is_mpp {
                        match leader {
                            Some(mut leader) => {
                                let exec_ctx = build_mpp_exec_context(
                                    create_aggregate_session_context(),
                                    &mut leader,
                                    &runtime,
                                    Arc::clone(&df_state.spilled),
                                    mpp_metrics,
                                );
                                let mut timing = leader.timing;
                                timing.plan_us = plan_us;
                                df_state.launch_timing = Some(timing);
                                df_state.mpp = MppLifecycle::active(leader);
                                (exec_ctx, local_physical_plan)
                            }
                            None => {
                                df_state.mpp = MppLifecycle::Disabled;
                                let serial_ctx =
                                    create_serial_execution_context(collect_vector_metrics);
                                let plan = Self::build_agg_physical_plan(
                                    df_state,
                                    &runtime,
                                    &serial_ctx,
                                    None,
                                    runtime_expr_context,
                                    runtime_planstate,
                                );
                                (serial_ctx, plan)
                            }
                        }
                    } else {
                        (plan_ctx, local_physical_plan)
                    }
                }
            };

            let df_state = state
                .custom_state_mut()
                .datafusion_state
                .as_mut()
                .expect("DataFusion state must be initialized");

            let task_ctx = build_task_context(
                &ctx,
                &physical_plan,
                unsafe { pg_sys::work_mem as usize * 1024 },
                unsafe { pg_sys::hash_mem_multiplier },
                crate::postgres::customscan::datafusion::spill::notify_atomic_bool(Arc::clone(
                    &df_state.spilled,
                )),
            );
            // Install `DistributedTaskContext` explicitly so the top boundary sees the leader's
            // `(task_index=0, task_count=1)` identity. Skipping this would let the fork's
            // `from_ctx` default kick in, which silently hides any planner shape that emits a
            // different `consumer_tc` at the top boundary. Matches the worker dispatcher's setup.
            let task_ctx = {
                let cfg = task_ctx.session_config().clone().with_extension(Arc::new(
                    DistributedTaskContext {
                        task_index: 0,
                        task_count: 1,
                    },
                ));
                Arc::new(clone_task_context_with_config(&task_ctx, cfg))
            };
            df_state.physical_task_ctx = Some(Arc::clone(&task_ctx));
            let stream = {
                let _guard = runtime.enter();
                match physical_plan.execute(0, task_ctx) {
                    Ok(s) => s,
                    Err(e) => pgrx::error!("Failed to execute DataFusion aggregate plan: {}", e),
                }
            };

            df_state.runtime = Some(runtime);
            df_state.physical_plan = Some(physical_plan);
            df_state.stream = Some(stream);

            if df_state.pdb_plan.is_some() {
                Self::assemble_pdb_agg_output(df_state);
            }
        }

        let projection_info = state.projection_info();
        let expr_context = state.csstate.ss.ps.ps_ExprContext;
        assert!(
            !expr_context.is_null(),
            "aggregate expression context must be initialized"
        );
        assert!(
            projection_info.is_null()
                || unsafe { (*projection_info).pi_exprContext == expr_context },
            "aggregate projection must use the CustomScan expression context"
        );
        let df_state = state
            .custom_state_mut()
            .datafusion_state
            .as_mut()
            .expect("DataFusion state must be initialized");

        // Consume batches row-by-row
        loop {
            // Try current batch
            if let Some(ref batch) = df_state.current_batch {
                if df_state.batch_row_idx < batch.num_rows() {
                    unsafe {
                        // Clear before the reset below frees what the slot points at.
                        pg_sys::ExecClearTuple(scan_slot);
                        // CustomScan callbacks bypass ExecScan, which normally
                        // resets this context once per emitted row.
                        let mut per_tuple_context =
                            PgMemoryContexts::For((*expr_context).ecxt_per_tuple_memory);
                        per_tuple_context.reset();
                        let row_idx = df_state.batch_row_idx;
                        let targetlist = &df_state.targetlist;
                        let group_df_indices = &df_state.group_df_indices;
                        let num_group_exprs = df_state.num_group_exprs;
                        // Each row is projected once, so its documents move out.
                        let pdb_agg_json = df_state
                            .pdb_agg_json
                            .as_mut()
                            .map(|rows| std::mem::take(&mut rows[row_idx]))
                            .unwrap_or_default();
                        // By-reference Datums must land in per-tuple memory, not
                        // the per-query context.
                        per_tuple_context.switch_to(|_| {
                            project_aggregate_row_to_slot(
                                scan_slot,
                                batch,
                                row_idx,
                                targetlist,
                                group_df_indices,
                                num_group_exprs,
                                pdb_agg_json,
                            );
                        });
                        df_state.batch_row_idx += 1;
                        if projection_info.is_null() {
                            return scan_slot;
                        }
                        (*expr_context).ecxt_scantuple = scan_slot;
                        return pg_sys::ExecProject(projection_info);
                    }
                }
                // Current batch exhausted
                df_state.current_batch = None;
            }

            // Fetch next batch from stream. A `pdb.agg()` query drained it up front,
            // so its rows all came from `current_batch`.
            let Some(stream) = df_state.stream.as_mut() else {
                return std::ptr::null_mut();
            };
            let next = block_on_next(df_state.runtime.as_ref().unwrap(), stream);

            match next {
                Some(Ok(batch)) => {
                    df_state.current_batch = Some(batch);
                    df_state.batch_row_idx = 0;
                }
                Some(Err(e)) => report_execution_error(
                    "Aggregate Scan",
                    df_state.physical_task_ctx.as_deref(),
                    &e,
                ),
                None => {
                    // Stream exhausted — no more results
                    return std::ptr::null_mut();
                }
            }
        }
    }
}

impl AggregateScan {
    /// Sets on the sources the visibility of this execution. Planning only knew
    /// the settings that are not query parameters.
    fn resolve_visibility(
        df_state: &mut scan_state::DataFusionAggState,
        estate: *mut pg_sys::EState,
    ) {
        let requests = df_state.targetlist.pdb_agg_requests();
        let visibility = AggVisibility::shared_at_execution(
            requests.map(|r| (&r.agg_json, &r.visibility)),
            estate,
        );
        for source in df_state.plan.sources_mut() {
            source.scan_info.mvcc_visibility = visibility;
        }
    }

    /// Settle a `threshold` visibility for the whole query before the providers
    /// are built, so every source scans under the same decision. Resolved per
    /// execution, like the Tantivy backend, because the row estimate can move
    /// between executions of a prepared plan.
    fn resolve_threshold_visibility(df_state: &mut scan_state::DataFusionAggState) {
        let mode = df_state
            .plan
            .sources()
            .first()
            .map(|source| source.scan_info.mvcc_visibility)
            .unwrap_or_default();
        if mode != MvccVisibility::Threshold {
            return;
        }
        let sources: Vec<(PgSearchRelation, Arc<SearchQueryInput>)> = df_state
            .plan
            .sources()
            .iter()
            .map(|source| {
                (
                    PgSearchRelation::open(source.scan_info.indexrelid),
                    source.scan_info.mode.query(),
                )
            })
            .collect();
        let check = mode
            .resolve_filtering_for_sources(sources.iter().map(|(rel, q)| (rel, q.clone(), None)));
        let resolved = if check {
            MvccVisibility::Transaction
        } else {
            MvccVisibility::Raw
        };
        for source in df_state.plan.sources_mut() {
            source.scan_info.mvcc_visibility = resolved;
        }
    }

    /// A `pdb.agg()` result nests bucket levels under each SQL group, so the whole
    /// grouped stream has to land before the first output row can be built. Leaves
    /// the SQL-level rows in `current_batch` with their documents alongside.
    fn assemble_pdb_agg_output(df_state: &mut scan_state::DataFusionAggState) {
        let mut batches = Vec::new();
        {
            let runtime = df_state
                .runtime
                .as_ref()
                .expect("runtime set with the stream");
            let stream = df_state.stream.as_mut().expect("stream set on first call");
            while let Some(next) = block_on_next(runtime, stream) {
                match next {
                    Ok(batch) => batches.push(batch),
                    Err(e) => report_execution_error(
                        "Aggregate Scan",
                        df_state.physical_task_ctx.as_deref(),
                        &e,
                    ),
                }
            }
        }
        df_state.stream = None;

        let pdb_plan = df_state.pdb_plan.as_ref().expect("checked by the caller");
        let schema = df_state
            .physical_plan
            .as_ref()
            .expect("physical plan set with the stream")
            .schema();
        // A scalar aggregate answers with one row even over no input, and its
        // counts read 0 there, not NULL, so `HAVING` sees what Postgres would.
        // Only a scalar query synthesizes, so its aggregate columns start at 0.
        let synthesize_empty_root = (df_state.targetlist.group_columns.is_empty()
            && !df_state.targetlist.has_group_by)
            .then(|| {
                df_state
                    .targetlist
                    .aggregates
                    .iter()
                    .filter(|agg| !matches!(agg.agg_kind, AggKind::PdbAgg(_)))
                    .enumerate()
                    .filter_map(|(col, agg)| {
                        matches!(
                            agg.agg_kind,
                            AggKind::CountStar | AggKind::Count | AggKind::CountDistinct
                        )
                        .then_some(col)
                    })
                    .collect::<Vec<_>>()
            });
        let mut assembled =
            assemble_pdb_agg_rows(schema, &batches, pdb_plan, synthesize_empty_root.as_deref())
                .unwrap_or_else(|e| pgrx::error!("Failed to assemble pdb.agg result: {}", e));
        if let Some(having) = df_state.pdb_root_having.as_ref() {
            let runtime = df_state
                .runtime
                .as_ref()
                .expect("runtime set with the stream");
            let keep = Self::evaluate_root_having(runtime, &assembled.root_batch, having);
            assembled.root_batch =
                arrow_select::filter::filter_record_batch(&assembled.root_batch, &keep)
                    .unwrap_or_else(|e| pgrx::error!("Failed to apply HAVING: {}", e));
            let mut rows = assembled.json.into_iter();
            assembled.json = keep
                .iter()
                .filter_map(|keep| {
                    let row = rows.next()?;
                    keep.unwrap_or(false).then_some(row)
                })
                .collect();
        }
        df_state.current_batch = Some(assembled.root_batch);
        df_state.pdb_agg_json = Some(assembled.json);
        df_state.batch_row_idx = 0;
    }

    /// The `HAVING` verdict per root row of a scalar `pdb.agg()` query. The plan
    /// cannot judge the row itself: grouping sets emit nothing for an empty input,
    /// and the row the executor makes in that case still has to pass `HAVING`, the
    /// way Postgres keeps a `HAVING COUNT(*) = 0` row.
    fn evaluate_root_having(
        runtime: &PgTokioRuntime,
        root_batch: &RecordBatch,
        having: &datafusion::logical_expr::Expr,
    ) -> BooleanArray {
        let verdicts = runtime.block_on(async {
            create_aggregate_session_context()
                .read_batch(root_batch.clone())?
                .select(vec![having.clone().alias("keep")])?
                .collect()
                .await
        });
        let verdicts = match verdicts {
            Ok(batches) => batches,
            Err(e) => pgrx::error!("Failed to evaluate HAVING on the pdb.agg result: {}", e),
        };
        // NULL is not true, so a NULL verdict drops the row like a false one.
        BooleanArray::from_iter(
            verdicts
                .iter()
                .flat_map(|batch| batch.column(0).as_boolean().iter())
                .map(|verdict| Some(verdict.unwrap_or(false))),
        )
    }
}

/// True when an aggregate entry is served by the bucket's `doc_count` rather
/// than by an entry in `row.aggregates`. Matches the filter in
/// `CollectFlat<AggregateType, MetricsWithGroupBy>` in `build.rs`, which omits
/// these aggregates from the Tantivy request — so they must NOT be advanced
/// past when walking the result iterator.
fn uses_doc_count_path(agg_type: &AggregateType, aggregate_clause: &AggregateCSClause) -> bool {
    aggregate_clause.can_use_doc_count(agg_type)
}

/// Convert one aggregate entry to a Postgres datum of its native `target_typoid`
/// (from `custom_scan_tlist`).
///
/// Handles three branches in order:
/// 1. Empty result row: use the agg type's `nullish` fallback (always F64).
///    A capped count is an exact zero instead.
/// 2. `can_use_doc_count` fast path: forward `row.doc_count()` directly,
///    bypassing the aggregate iterator. Requires no FILTER and a GROUP BY.
/// 3. Otherwise: call into [`exec::aggregate_result_to_datum`] with the
///    `next_aggregate` value the caller supplies from its iterator.
///
/// The caller is responsible for advancing its aggregate iterator exactly when
/// branch 3 fires (see [`uses_doc_count_path`]). Doc-count aggregates have no
/// slot in `row.aggregates`, so advancing past them would shift subsequent
/// aggregate results by one.
///
/// Returns `None` when the result should be NULL.
unsafe fn aggregate_value_to_datum(
    agg_type: &AggregateType,
    row: &AggregationResultsRow,
    target_typoid: pg_sys::Oid,
    aggregate_clause: &AggregateCSClause,
    next_aggregate: Option<AggregateResult>,
    index_info: &AggIndexInfo,
) -> Option<pg_sys::Datum> {
    if row.is_empty() {
        if let Some(limit) = agg_type.count_limit() {
            return JsonB(limit.result_of_no_rows()).into_datum();
        }
        return agg_type.nullish().value.and_then(|value| {
            TantivyValue(PdbOwnedValue::F64(value))
                .try_into_datum(target_typoid.into())
                .unwrap()
        });
    }
    if uses_doc_count_path(agg_type, aggregate_clause) {
        let count = match agg_type {
            AggregateType::Count {
                group_key: Some(idx),
                ..
            } if is_string_null_sentinel(&row.group_keys[*idx]) => {
                TantivyValue(PdbOwnedValue::U64(0))
            }
            _ => row.doc_count(),
        };
        return count
            .try_into_datum(pgrx::PgOid::from(target_typoid))
            .expect("should be able to convert doc_count to aggregate datum");
    }
    exec::aggregate_result_to_datum(next_aggregate, agg_type, target_typoid, index_info)
}

/// Fill the raw scan slot (`ss_ScanTupleSlot`, described by `custom_scan_tlist`)
/// from a single `AggregationResultsRow`.
///
/// The raw tuple layout is `[grouping_columns..., deduplicated aggregates...]`:
/// 1. Grouping columns (`0 .. num_groups`): decode each group key via
///    [`group_key_to_datum`] (or NULL on an empty row).
/// 2. Aggregates (`num_groups .. num_groups + num_aggs`): decode each aggregate
///    at its native `Aggref` return type via [`aggregate_value_to_datum`].
///
/// Finalizes by setting `tts_flags` and `tts_nvalid` so the slot is in the
/// "virtual tuple stored" state.
unsafe fn fill_slot_from_row(
    slot: *mut pg_sys::TupleTableSlot,
    tupdesc: &PgTupleDesc<'_>,
    row: &AggregationResultsRow,
    aggregate_clause: &AggregateCSClause,
    index_info: &AggIndexInfo,
) {
    let natts = (*(*slot).tts_tupleDescriptor).natts as usize;
    let datums = std::slice::from_raw_parts_mut((*slot).tts_values, natts);
    let isnull = std::slice::from_raw_parts_mut((*slot).tts_isnull, natts);

    let mut write = |slot_idx: usize, datum: Option<pg_sys::Datum>| {
        if let Some(datum) = datum {
            datums[slot_idx] = datum;
            isnull[slot_idx] = false;
        } else {
            datums[slot_idx] = pg_sys::Datum::null();
            isnull[slot_idx] = true;
        }
    };

    let grouping_columns = aggregate_clause.grouping_columns();
    let mut slot_idx = 0;

    for (gc_idx, gc) in grouping_columns.iter().enumerate() {
        let attr = tupdesc.get(slot_idx).expect("missing group attribute");
        let expected_typoid = attr.type_oid().value();
        let datum = if row.is_empty() {
            None
        } else {
            group_key_to_datum(
                row.group_keys[gc_idx].clone(),
                expected_typoid,
                gc.original_type_oid,
            )
        };
        write(slot_idx, datum);
        slot_idx += 1;
    }

    let mut aggregates = row.aggregates.iter();
    for agg_type in aggregate_clause.aggregates() {
        let attr = tupdesc.get(slot_idx).expect("missing aggregate attribute");
        let expected_typoid = attr.type_oid().value();
        // Doc-count aggregates don't occupy a slot in `row.aggregates`
        // (see `uses_doc_count_path` and the matching filter in
        // `CollectFlat<..., MetricsWithGroupBy>` in build.rs), so the
        // iterator must only be advanced for aggregates that do.
        let next_aggregate = if row.is_empty() || uses_doc_count_path(agg_type, aggregate_clause) {
            None
        } else {
            aggregates.next().and_then(|v| v.clone())
        };
        let datum = aggregate_value_to_datum(
            agg_type,
            row,
            expected_typoid,
            aggregate_clause,
            next_aggregate,
            index_info,
        );
        write(slot_idx, datum);
        slot_idx += 1;
    }

    assert_eq!(natts, slot_idx, "raw scan target list length mismatch");

    // Simple finalization - just set the flags and return the slot (no
    // ExecStoreVirtualTuple needed). Note: we don't set TTS_FLAG_SHOULDFREE
    // since we're reusing this slot across rows.
    (*slot).tts_flags &= !(pg_sys::TTS_FLAG_EMPTY as u16);
    (*slot).tts_nvalid = natts as i16;
}

/// Decodes internal binary fast-field representations for known-safe `GROUP BY` casts.
///
/// When a `GROUP BY` clause itself contains a safe I/O cast (e.g. `GROUP BY path::text`),
/// `custom_scan_tlist` holds that cast expression so `ss_ScanTupleSlot` expects the cast
/// type (`TEXTOID`). Target-list casts over a plain grouping key (`SELECT d::text ... GROUP BY d`)
/// do not pass through here: `ss_ScanTupleSlot` holds the base type and PostgreSQL's `ExecProject`
/// evaluates the cast.
///
/// For types that use an internal binary encoding in Tantivy (like `ltree` using `\0`
/// separators), casting directly to `TEXTOID` would expose the binary encoding.
/// This function intercepts known-safe conversions and decodes the internal
/// representation back into a standard `TantivyValue` string before it is cast.
///
/// This approach is only valid when the grouping and comparison semantics of the
/// binary-encoded fast field value are strictly equivalent to the semantics of
/// the projected value.
fn decode_safe_cast(
    mut key: TantivyValue,
    original_typoid: pg_sys::Oid,
    expected_typoid: pg_sys::Oid,
) -> TantivyValue {
    if original_typoid == expected_typoid {
        return key;
    }

    match (original_typoid, expected_typoid) {
        (orig, pg_sys::TEXTOID) if is_ltree_oid(orig) => {
            if let PdbOwnedValue::Str(ref s) = key.0 {
                key = TantivyValue(PdbOwnedValue::Str(
                    crate::postgres::catalog::facet_encoded_str_to_ltree_text(s),
                ));
            }
            key
        }
        // Add other safe `original_typoid` -> `expected_typoid` conversions here
        _ => key,
    }
}

/// True when a group key is the sentinel Tantivy's terms aggregation puts on the bucket of rows
/// whose column is NULL (handles both MIN and MAX sentinels).
/// U64 uses string sentinel for MIN (since 0 is valid); u64::MAX for MAX.
/// Bool uses string sentinels for both MIN and MAX.
/// DateTime columns don't have a missing sentinel (NULLs are excluded).
fn is_null_group_key(key: &TantivyValue) -> bool {
    match &key.0 {
        PdbOwnedValue::Str(_) => is_string_null_sentinel(key),
        PdbOwnedValue::I64(v) => *v == i64::MAX || *v == i64::MIN,
        PdbOwnedValue::U64(v) => *v == u64::MAX,
        PdbOwnedValue::F64(v) => *v == f64::MAX || *v == f64::MIN,
        _ => false,
    }
}

/// The NULL bucket of a key with a string sentinel. A real key of another type, such as a JSON
/// number equal to `i64::MIN`, must not read as NULL here.
fn is_string_null_sentinel(key: &TantivyValue) -> bool {
    matches!(&key.0, PdbOwnedValue::Str(s) if s == NULL_SENTINEL_MIN || s == NULL_SENTINEL_MAX)
}

/// Convert a Tantivy group key to a Postgres datum, handling NULL sentinels
/// (used for I64/U64/F64/Bool when the aggregator omits a row) and the
/// datetime decoding path (Tantivy returns ISO-8601 strings; we parse them
/// with chrono and re-pack as `tantivy::DateTime` before round-tripping
/// through `try_into_datum`).
///
/// Returns `None` for NULL sentinels; otherwise the converted datum.
unsafe fn group_key_to_datum(
    key: TantivyValue,
    expected_typoid: pg_sys::Oid,
    original_typoid: pg_sys::Oid,
) -> Option<pg_sys::Datum> {
    // Check if this is a NULL sentinel (handles both MIN and MAX sentinels).
    if is_null_group_key(&key) {
        return None;
    }

    let key = decode_safe_cast(key, original_typoid, expected_typoid);

    if !is_datetime_type(expected_typoid) {
        return key
            .try_into_datum(pgrx::PgOid::from(expected_typoid))
            .expect("should be able to convert to datum");
    }

    // For datetime types, Tantivy's terms aggregation returns the date as
    // an ISO 8601 string (e.g., "2025-12-26T00:00:00Z"). We need to parse
    // this string and convert it to the appropriate PostgreSQL date type.
    match &key.0 {
        PdbOwnedValue::Str(date_str) => {
            let pgdt = match PostgresDateTime::try_from(date_str.as_str()) {
                Ok(ts) => ts,
                Err(e) => pgrx::error!("Failed to parse datetime string '{}': {}", date_str, e),
            };
            TantivyValue(PdbOwnedValue::Date(pgdt))
                .try_into_datum(expected_typoid.into())
                .expect("should be able to convert into datum")
        }
        PdbOwnedValue::I64(pg_micros) => {
            // (i64-storage) indexes: bucket key is already PG-epoch micros.
            let pgdt = PostgresDateTime::try_from_raw(*pg_micros)
                .expect("We should never see an invalid timestamp coming back from tantivy");
            TantivyValue(PdbOwnedValue::Date(pgdt))
                .try_into_datum(expected_typoid.into())
                .expect("should be able to convert into datum")
        }
        _ => key
            .try_into_datum(pgrx::PgOid::from(expected_typoid))
            .expect("should be able to convert to datum"),
    }
}

/// Resolves a post-aggregation `ORDER BY` expression in `AggregateScan` to a
/// [`privdat::TopKSortTarget`] (either a `GROUP BY` column or a per-group
/// aggregate in `extracted_target`).
///
/// Unlike ungrouped `ORDER BY` extraction in `JoinScan` (see
/// `joinscan::planning::extract_orderby`, which walks `root.query_pathkeys` and
/// resolves base-table `Var`s, `pdb.score()`, and `IS [NOT] NULL` expressions),
/// post-`GROUP BY` sorting operates on the output schema of the `Aggregate`
/// stage where ungrouped base-table columns no longer exist and sort keys may
/// be `Aggref`s or transformed group keys such as `DATE(ts)`.
unsafe fn resolve_topk_sort_target(
    sort_expr: *mut pg_sys::Node,
    extracted_target: &ExtractedDataFusionTarget,
) -> Result<privdat::TopKSortTarget, String> {
    // DataFusion compares text by bytes, for an aggregate result such as
    // `STRING_AGG` as much as for a group column.
    let collation = pg_sys::exprCollation(sort_expr);
    if !collation_supports(collation, CollationOperation::Ordering) {
        return Err("ORDER BY uses a collation whose ordering cannot be pushed down".into());
    }

    let targetlist = extracted_target.targetlist();
    if let Some(agg_idx) = extracted_target.aggregate_index(sort_expr) {
        let agg = &targetlist.aggregates[agg_idx];
        if matches!(agg.agg_kind, join_targetlist::AggKind::Avg) && agg.numeric.is_some() {
            return Err("ORDER BY on a NUMERIC AVG aggregate is not supported for pushdown".into());
        }
        if matches!(agg.agg_kind, AggKind::PdbAgg(_)) {
            return Err("ORDER BY on pdb.agg() is not supported".into());
        }
        return Ok(privdat::TopKSortTarget::Aggregate(agg_idx));
    }

    if let Some(gc_idx) = extracted_target.group_index(sort_expr) {
        let gc = &targetlist.group_columns[gc_idx];
        match gc.transform {
            GroupingTransform::Identity => {
                if (*sort_expr).type_ != pg_sys::NodeTag::T_Var {
                    return Err(
                        "ORDER BY on an expression over a GROUP BY column is not supported for pushdown"
                            .into(),
                    );
                }
            }
            GroupingTransform::TimestampToDate => {
                if (*sort_expr).type_ != pg_sys::NodeTag::T_FuncExpr {
                    return Err(
                        "ORDER BY on an expression over DATE(timestamp) is not supported for pushdown"
                            .into(),
                    );
                }
                let func_expr = sort_expr.cast::<pg_sys::FuncExpr>();
                if (*func_expr).funcid.to_u32() != pg_sys::F_DATE_TIMESTAMP {
                    return Err(
                        "ORDER BY on an expression over DATE(timestamp) is not supported for pushdown"
                            .into(),
                    );
                }
            }
        }

        return Ok(privdat::TopKSortTarget::GroupColumn(gc_idx));
    }

    Err("ORDER BY expression must be a direct GROUP BY column or aggregate for pushdown".into())
}

/// Resolves every `ORDER BY` clause of `parse` to a TopK sort target, in
/// query order. All keys or none: a TopK over a prefix of the ordering can
/// drop rows that the full ordering ranks inside the first K, and the `Sort`
/// above the scan only sees what the scan returns.
///
/// `output_exprs`, when given, must contain every sort expression.
unsafe fn resolve_topk_sorts(
    parse: *mut pg_sys::Query,
    extracted_target: &ExtractedDataFusionTarget,
    output_exprs: Option<&PgList<pg_sys::Expr>>,
) -> Result<Vec<(privdat::TopKSortTarget, SortDirection)>, String> {
    let mut sorts = Vec::new();
    if (*parse).sortClause.is_null() {
        return Ok(sorts);
    }
    let sort_clauses = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).sortClause);
    for sort_clause_ptr in sort_clauses.iter_ptr() {
        let sort_expr = pg_sys::get_sortgroupclause_expr(sort_clause_ptr, (*parse).targetList);
        let direction =
            SortDirection::from_sort_op((*sort_clause_ptr).sortop, (*sort_clause_ptr).nulls_first)
                .ok_or_else(|| "ORDER BY sort operator is not supported".to_string())?;
        if let Some(output_exprs) = output_exprs
            && !output_exprs
                .iter_ptr()
                .any(|output_expr| pg_sys::equal(sort_expr.cast(), output_expr.cast()))
        {
            return Err("ORDER BY expression is not an output column".into());
        }
        let sort_target = resolve_topk_sort_target(sort_expr, extracted_target)?;
        sorts.push((sort_target, direction));
    }
    Ok(sorts)
}

/// Detects ORDER BY + LIMIT for join aggregate queries and returns a
/// `DataFusionTopK` describing the sort targets, limit, and offset.
///
/// At `UPPERREL_GROUP_AGG`, TopK pushdown is an optional optimization for
/// `ORDER BY ... LIMIT K` queries (when unsupported, returns `Ok(None)` and
/// PostgreSQL places its own `Sort` + `Limit` above the scan).
///
/// At `UPPERREL_FINAL` (used for `pdb.combine_agg(pdb.agg(...)) OVER ()` with
/// `GROUP BY`), there is no `Sort` or `Limit` node above `AggregateScan`, so
/// any `ORDER BY`, `LIMIT`, or `OFFSET` in the query must be handled by
/// DataFusion or rejected with an `Err`.
unsafe fn detect_join_aggregate_topk(
    args: &CreateUpperPathsHookArgs,
    extracted_target: &ExtractedDataFusionTarget,
    shape: GroupingShape,
) -> Result<Option<privdat::DataFusionTopK>, String> {
    let targetlist = extracted_target.targetlist();
    let parse = args.root().parse;
    if parse.is_null() {
        return Ok(None);
    }

    if args.stage == pg_sys::UpperRelationKind::UPPERREL_FINAL {
        if (*parse).limitOption == pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES {
            return Err(
                "`FETCH FIRST ... WITH TIES` is not supported with `pdb.combine_agg()`".into(),
            );
        }
        let sorts = resolve_topk_sorts(parse, extracted_target, None)?;
        use crate::postgres::customscan::limit_offset::{LimitClauseKind, LimitOffset};
        let limit = LimitOffset::parse_bound((*parse).limitCount, LimitClauseKind::Limit)
            .map_err(|e| e.into_message("`pdb.combine_agg()`"))?;
        let offset = LimitOffset::parse_bound((*parse).limitOffset, LimitClauseKind::Offset)
            .map_err(|e| e.into_message("`pdb.combine_agg()`"))?;
        if sorts.is_empty()
            && limit.is_none()
            && offset.as_ref().is_none_or(|o| o.static_value() == Some(&0))
        {
            return Ok(None);
        }
        return Ok(Some(privdat::DataFusionTopK {
            sorts,
            limit,
            offset,
        }));
    }

    if (*parse).sortClause.is_null() {
        return Ok(None);
    }

    // Must have a LIMIT for TopK to matter, and one the grouping stage may
    // apply. Under a DISTINCT or a window function the scan still engages, only
    // the sort+limit pushdown stays out. We require a STATIC value here
    // because DataFusion's TopK rule needs a concrete K at planning time.
    // Parameterized LIMIT is left as a regular sort+limit pipeline.
    let Some(k) = args.limit_plus_offset() else {
        return Ok(None);
    };

    // Grouping sets carry every bucket level in one stream; a sort + limit over
    // that stream would cut across levels.
    if targetlist.pdb_agg_requests().any(|r| r.has_terms()) {
        return Ok(None);
    }

    let Ok(sorts) = resolve_topk_sorts(parse, extracted_target, Some(&shape.target_exprs())) else {
        return Ok(None);
    };

    Ok(Some(privdat::DataFusionTopK {
        sorts,
        limit: Some(
            crate::postgres::customscan::parameterized_value::ParameterizedValue::Static(k as i64),
        ),
        offset: None,
    }))
}

/// Deep-copy the raw `TargetEntry` list stored at index 1 of `best_path.custom_private`.
///
/// Both Tantivy (`[PrivateData JSON, raw TargetEntry List]`) and DataFusion
/// (`[PrivateData JSON, raw TargetEntry List, predicate Exprs...]`) share this sidecar
/// prefix so `plan_custom_path` can install `CustomScan.custom_scan_tlist`.
unsafe fn copy_raw_scan_tlist(
    best_path: *mut pg_sys::CustomPath,
    expected_len: usize,
) -> PgList<pg_sys::TargetEntry> {
    let path_private_full = PgList::<pg_sys::Node>::from_pg((*best_path).custom_private);
    assert_eq!(
        path_private_full.len(),
        expected_len,
        "AggregateScan CustomPath private layout must be [JSON, raw TargetEntry List, ...]"
    );
    let raw_entries = path_private_full
        .get_ptr(1)
        .expect("raw TargetEntry List must be present");
    assert_eq!((*raw_entries).type_, pg_sys::NodeTag::T_List);
    let mut scan_tlist = PgList::<pg_sys::TargetEntry>::new();
    for target_entry in PgList::<pg_sys::TargetEntry>::from_pg(raw_entries.cast()).iter_ptr() {
        scan_tlist.push(pg_sys::copyObjectImpl(target_entry.cast()).cast::<pg_sys::TargetEntry>());
    }
    scan_tlist
}

/// Check if the query (or any subquery/CTE within it) will trigger TopK pushdown.
///
/// AggregateScan currently does not support extracting `RTE_SUBQUERY` nodes and will typically
/// emit a WARNING when it encounters one. However, if a subquery is a TopK query (has a `LIMIT`
/// and an `ORDER BY` on a ParadeDB index), we want to silently decline it instead. This is because
/// `BaseScan` will natively optimize the subquery, meaning we can safely step aside without
/// bothering the user with a planner warning.
fn query_will_use_topk(parse: *mut pgrx::pg_sys::Query) -> bool {
    if parse.is_null() {
        return false;
    }

    // If there is an explicit LIMIT, check if TopK pushdown will natively optimize it
    if unsafe { !(*parse).limitCount.is_null() }
        && crate::gucs::enable_custom_scan()
        && validate_topk_compatibility(parse)
    {
        return true;
    }
    let parse = unsafe { &*parse };

    // Check subqueries in RTEs
    if !parse.rtable.is_null() {
        let rtable =
            unsafe { pgrx::list::PgList::<pgrx::pg_sys::RangeTblEntry>::from_pg(parse.rtable) };
        for rte in rtable.iter_ptr() {
            let rte = unsafe { &*rte };
            if rte.rtekind == pgrx::pg_sys::RTEKind::RTE_SUBQUERY
                && !rte.subquery.is_null()
                && query_will_use_topk(rte.subquery)
            {
                return true;
            }
        }
    }

    // Check CTEs (Common Table Expressions)
    if !parse.cteList.is_null() {
        let ctelist =
            unsafe { pgrx::list::PgList::<pgrx::pg_sys::CommonTableExpr>::from_pg(parse.cteList) };
        for cte in ctelist.iter_ptr() {
            let cte = unsafe { &*cte };
            if !cte.ctequery.is_null() && query_will_use_topk(cte.ctequery.cast()) {
                return true;
            }
        }
    }

    // Check setOperations (UNION/INTERSECT/EXCEPT arms)
    // The query block for the set operations usually references the arms in rtable,
    // but just in case, we can also descend into the setOperations tree if we needed,
    // but since they are in rtable as RTE_SUBQUERY, iterating rtable is sufficient.

    false
}

/// Rewrite internal sequential-scan search helpers (`search_with_query_input_ctid*`)
/// and dynamic index/synonym OIDs out of `Aggref.aggfilter` in `AggregateScan`'s
/// `custom_scan_tlist` once planning (`set_plan_references`) has finished.
///
/// `custom_scan_tlist` is never executed; PostgreSQL only reads its `TargetEntry`
/// result types (via `ExecTypeFromTL`) and deparses it for `EXPLAIN (VERBOSE)`.
/// Simplifying `aggfilter` back to `lhs @@@ query` without embedded index OIDs
/// keeps `EXPLAIN (VERBOSE)` readable and deterministic across databases.
///
/// # Safety
/// `stmt` must be either null or a valid, freshly planned `PlannedStmt` owned by the
/// current planner memory context (before plan caching or execution).
pub unsafe fn clean_explain_filters(stmt: *mut pg_sys::PlannedStmt) {
    if stmt.is_null() {
        return;
    }
    clean_plan_explain_filters((*stmt).planTree);
    for subplan in PgList::<pg_sys::Plan>::from_pg((*stmt).subplans).iter_ptr() {
        clean_plan_explain_filters(subplan);
    }
}

unsafe fn clean_plan_explain_filters(plan: *mut pg_sys::Plan) {
    if plan.is_null() {
        return;
    }
    pg_sys::check_stack_depth();

    clean_plan_explain_filters((*plan).lefttree);
    clean_plan_explain_filters((*plan).righttree);

    match (*plan).type_ {
        pg_sys::NodeTag::T_Append => {
            for child in
                PgList::<pg_sys::Plan>::from_pg((*plan.cast::<pg_sys::Append>()).appendplans)
                    .iter_ptr()
            {
                clean_plan_explain_filters(child);
            }
        }
        pg_sys::NodeTag::T_MergeAppend => {
            for child in
                PgList::<pg_sys::Plan>::from_pg((*plan.cast::<pg_sys::MergeAppend>()).mergeplans)
                    .iter_ptr()
            {
                clean_plan_explain_filters(child);
            }
        }
        pg_sys::NodeTag::T_BitmapAnd => {
            for child in
                PgList::<pg_sys::Plan>::from_pg((*plan.cast::<pg_sys::BitmapAnd>()).bitmapplans)
                    .iter_ptr()
            {
                clean_plan_explain_filters(child);
            }
        }
        pg_sys::NodeTag::T_BitmapOr => {
            for child in
                PgList::<pg_sys::Plan>::from_pg((*plan.cast::<pg_sys::BitmapOr>()).bitmapplans)
                    .iter_ptr()
            {
                clean_plan_explain_filters(child);
            }
        }
        pg_sys::NodeTag::T_SubqueryScan => {
            clean_plan_explain_filters((*plan.cast::<pg_sys::SubqueryScan>()).subplan);
        }
        pg_sys::NodeTag::T_CustomScan => {
            let cscan = plan.cast::<pg_sys::CustomScan>();
            for child in PgList::<pg_sys::Plan>::from_pg((*cscan).custom_plans).iter_ptr() {
                clean_plan_explain_filters(child);
            }
            if !(*cscan).methods.is_null()
                && !(*(*cscan).methods).CustomName.is_null()
                && std::ffi::CStr::from_ptr((*(*cscan).methods).CustomName) == AggregateScan::NAME
            {
                clean_custom_scan_tlist_filters((*cscan).custom_scan_tlist);
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
struct ExplainFilterOids {
    query_input: pg_sys::Oid,
    with_index: pg_sys::Oid,
}

unsafe fn clean_custom_scan_tlist_filters(custom_scan_tlist: *mut pg_sys::List) {
    let mut oids: Option<ExplainFilterOids> = None;

    for te in PgList::<pg_sys::TargetEntry>::from_pg(custom_scan_tlist).iter_ptr() {
        let Some(aggref) = crate::nodecast!(Aggref, (*te).expr.cast::<pg_sys::Node>()) else {
            continue;
        };
        if (*aggref).aggfilter.is_null() {
            continue;
        }
        let oids = *oids.get_or_insert_with(|| ExplainFilterOids {
            query_input: crate::api::operator::searchqueryinput_typoid(),
            with_index: crate::api::operator::with_index_procoid(),
        });
        (*aggref).aggfilter = (*aggref)
            .aggfilter
            .cast::<pg_sys::Node>()
            .mutate(|node| {
                let Some(predicate) = crate::api::operator::SearchPredicate::from_node(node) else {
                    return crate::postgres::node::MutateControl::Continue;
                };
                let lhs = crate::api::operator::SearchPredicate::original_lhs(node)
                    .unwrap_or(predicate.lhs);
                let lhs = pg_sys::copyObjectImpl(lhs.cast()).cast::<pg_sys::Node>();
                let rhs = clean_search_query_rhs(predicate.rhs, oids);
                let opexpr = crate::api::operator::SearchPredicate {
                    lhs,
                    rhs,
                    location: predicate.location,
                }
                .into_opexpr();
                crate::postgres::node::MutateControl::Replace(opexpr.cast())
            })
            .cast();
    }
}

unsafe fn clean_search_query_rhs(
    rhs: *mut pg_sys::Node,
    oids: ExplainFilterOids,
) -> *mut pg_sys::Node {
    rhs.mutate(|node| {
        if let Some(const_node) = crate::nodecast!(Const, node)
            && (*const_node).consttype == oids.query_input
            && !(*const_node).constisnull
            && let Some(mut query) =
                <crate::query::SearchQueryInput as pgrx::FromDatum>::from_datum(
                    (*const_node).constvalue,
                    false,
                )
        {
            query.strip_explain_oids();
            let cleaned: *mut pg_sys::Const = query.into();
            return crate::postgres::node::MutateControl::Replace(cleaned.cast());
        }
        if let Some(func) = crate::nodecast!(FuncExpr, node)
            && (*func).funcid == oids.with_index
        {
            let args = PgList::<pg_sys::Node>::from_pg((*func).args);
            if let Some(index_arg) = args.get_ptr(0)
                && crate::nodecast!(Const, index_arg).is_some()
                && let Some(inner) = args.get_ptr(1)
            {
                let cleaned = clean_search_query_rhs(inner, oids);
                return crate::postgres::node::MutateControl::Replace(cleaned);
            }
        }
        crate::postgres::node::MutateControl::Continue
    })
}
