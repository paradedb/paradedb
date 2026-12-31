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
#![allow(unsafe_op_in_unsafe_fn)]

use crate::api::operator::anyelement_search_opoids;
use crate::api::window_aggregate::window_agg_oid;
use crate::gucs;
use crate::index::directory::remote::PlanningReads;
use crate::index::reader::io_stats::PlanningIo;
use crate::postgres::access::{record_planner_query, with_planner_permissions};
use crate::postgres::cost::planning_index_pages;
use crate::postgres::customscan::aggregatescan::targetlist::TargetList;
use crate::postgres::customscan::basescan::projections::window_agg;
use crate::postgres::customscan::builders::custom_path::{
    CustomPathBuilder, Flags, RestrictInfoType,
};
use crate::postgres::customscan::orderby::validate_topk_compatibility;
use crate::postgres::customscan::qual_inspect::{PlannerContext, QualExtractState, extract_quals};
use crate::postgres::customscan::{CreateUpperPathsHookArgs, CustomScan, RelPathlistHookArgs};
use crate::postgres::node::{MutateControl, NodeExt, WalkControl};
#[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
use crate::postgres::planner_warnings::explain_state;
use crate::postgres::planner_warnings::{clear_planner_warnings, emit_planner_warnings};
use crate::postgres::rel_get_paradedb_index;
use crate::postgres::search_operator_relations;
use crate::postgres::utils::pg_search_extension_installed;
use once_cell::sync::Lazy;
use pgrx::{PgList, PgMemoryContexts, pg_guard, pg_sys};
use planner::postgres::customscan::explainer::Explainer;
use planner::postgres::customscan::range_table;
use planner::postgres::customscan::{QueryWalk, walk_query_levels};
use std::collections::{HashMap, hash_map::Entry};

unsafe fn add_path(rel: *mut pg_sys::RelOptInfo, mut path: pg_sys::CustomPath) {
    let forced = path.flags & Flags::Force as u32 != 0;
    let offer_parallel = path.flags & Flags::OfferParallel as u32 != 0;
    // Clear flags that are private to us before handing the path to PostgreSQL.
    path.flags &= !(Flags::Force as u32 | Flags::OfferParallel as u32);

    // Force means our custom path is not interchangeable with native PostgreSQL paths.
    // Clear both complete and partial candidates up front so neither a regular path nor a
    // Gather-built parallel path can outcompete us.
    if forced {
        (*rel).pathlist = std::ptr::null_mut();
        (*rel).partial_pathlist = std::ptr::null_mut();
    }

    let custom_path = PgMemoryContexts::CurrentMemoryContext
        .copy_ptr_into(&mut path, std::mem::size_of_val(&path));

    // Complete (serial) path: add it for consideration and we're done.
    if !(*custom_path).path.parallel_aware {
        pg_sys::add_path(rel, custom_path.cast());
        return;
    }

    // Parallel-aware: offer the partial path so PostgreSQL can build a Gather over it.
    pg_sys::add_partial_path(rel, custom_path.cast());

    // CostedBoth (offer_parallel) stops here -- the real serial sibling stays in the pathlist for a
    // fair compare. Binding parallel (ParallelOnly) instead clears the complete paths and adds a
    // junk-cost serial stub so the Gather must win.
    if !offer_parallel {
        (*rel).pathlist = std::ptr::null_mut();
        let copy = PgMemoryContexts::CurrentMemoryContext
            .copy_ptr_into(&mut path, std::mem::size_of_val(&path));
        (*copy).path.parallel_aware = false;
        (*copy).path.total_cost = 1000000000.0;
        (*copy).path.startup_cost = 1000000000.0;
        pg_sys::add_path(rel, copy.cast());
    }
}

pub fn register_rel_pathlist<CS>(_: CS)
where
    CS: CustomScan<Args = RelPathlistHookArgs> + 'static,
{
    unsafe {
        static mut PREV_HOOKS: Lazy<HashMap<std::any::TypeId, pg_sys::set_rel_pathlist_hook_type>> =
            Lazy::new(Default::default);

        #[pg_guard]
        extern "C-unwind" fn __priv_callback<CS>(
            root: *mut pg_sys::PlannerInfo,
            rel: *mut pg_sys::RelOptInfo,
            rti: pg_sys::Index,
            rte: *mut pg_sys::RangeTblEntry,
        ) where
            CS: CustomScan<Args = RelPathlistHookArgs> + 'static,
        {
            unsafe {
                #[allow(static_mut_refs)]
                if let Some(Some(prev_hook)) = PREV_HOOKS.get(&std::any::TypeId::of::<CS>()) {
                    (*prev_hook)(root, rel, rti, rte);
                }

                paradedb_rel_pathlist_callback::<CS>(root, rel, rti, rte);
            }
        }

        #[allow(static_mut_refs)]
        match PREV_HOOKS.entry(std::any::TypeId::of::<CS>()) {
            Entry::Occupied(_) => panic!("{} is already registered", std::any::type_name::<CS>()),
            Entry::Vacant(entry) => entry.insert(pg_sys::set_rel_pathlist_hook),
        };

        pg_sys::set_rel_pathlist_hook = Some(__priv_callback::<CS>);

        pg_sys::RegisterCustomScanMethods(CS::custom_scan_methods())
    }
}

/// Although this hook function can be used to examine, modify, or remove paths generated by the
/// core system, a custom scan provider will typically confine itself to generating CustomPath
/// objects and adding them to rel using add_path. The custom scan provider is responsible for
/// initializing the CustomPath object, which is declared like this:
#[pg_guard]
pub extern "C-unwind" fn paradedb_rel_pathlist_callback<CS>(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    rti: pg_sys::Index,
    rte: *mut pg_sys::RangeTblEntry,
) where
    CS: CustomScan<Args = RelPathlistHookArgs> + 'static,
{
    unsafe {
        // Skip dummy relations (proven empty, e.g. via constraint exclusion).
        // Adding a custom path replaces/precedes the dummy Append path in rel->pathlist,
        // breaking is_dummy_rel and crashing Postgres indxpath assertions (Assert(outer_rel->rows > 0)).
        if pg_sys::is_dummy_rel(rel) {
            return;
        }

        if !pg_search_extension_installed() {
            return;
        }

        if !gucs::enable_custom_scan() {
            return;
        }

        let paths = CS::create_custom_path(CustomPathBuilder::new(
            root,
            rel,
            RelPathlistHookArgs {
                root,
                rel,
                rti,
                rte,
            },
        ));

        for path in paths {
            add_path(rel, path);
        }
    }
}

pub fn register_upper_path<CS>(_: CS)
where
    CS: CustomScan<Args = CreateUpperPathsHookArgs> + 'static,
{
    unsafe {
        static mut PREV_HOOKS: Lazy<
            HashMap<std::any::TypeId, pg_sys::create_upper_paths_hook_type>,
        > = Lazy::new(Default::default);

        #[pg_guard]
        extern "C-unwind" fn __priv_callback<CS>(
            root: *mut pg_sys::PlannerInfo,
            stage: pg_sys::UpperRelationKind::Type,
            input_rel: *mut pg_sys::RelOptInfo,
            output_rel: *mut pg_sys::RelOptInfo,
            extra: *mut ::std::os::raw::c_void,
        ) where
            CS: CustomScan<Args = CreateUpperPathsHookArgs> + 'static,
        {
            unsafe {
                #[allow(static_mut_refs)]
                if let Some(Some(prev_hook)) = PREV_HOOKS.get(&std::any::TypeId::of::<CS>()) {
                    (*prev_hook)(root, stage, input_rel, output_rel, extra);
                }

                paradedb_upper_paths_callback::<CS>(root, stage, input_rel, output_rel, extra);
            }
        }

        #[allow(static_mut_refs)]
        match PREV_HOOKS.entry(std::any::TypeId::of::<CS>()) {
            Entry::Occupied(_) => panic!("{} is already registered", std::any::type_name::<CS>()),
            Entry::Vacant(entry) => entry.insert(pg_sys::create_upper_paths_hook),
        };

        pg_sys::create_upper_paths_hook = Some(__priv_callback::<CS>);

        pg_sys::RegisterCustomScanMethods(CS::custom_scan_methods())
    }
}

#[pg_guard]
pub extern "C-unwind" fn paradedb_upper_paths_callback<CS>(
    root: *mut pg_sys::PlannerInfo,
    stage: pg_sys::UpperRelationKind::Type,
    input_rel: *mut pg_sys::RelOptInfo,
    output_rel: *mut pg_sys::RelOptInfo,
    extra: *mut ::std::os::raw::c_void,
) where
    CS: CustomScan<Args = CreateUpperPathsHookArgs> + 'static,
{
    if !pg_search_extension_installed() {
        return;
    }

    unsafe {
        let paths = CS::create_custom_path(CustomPathBuilder::new(
            root,
            output_rel,
            CreateUpperPathsHookArgs {
                root,
                stage,
                input_rel,
                output_rel,
                extra,
            },
        ));

        for path in paths {
            add_path(output_rel, path);
        }
    }
}

/// Static variable to store the previous planner hook (e.g., from Citus or other extensions)
/// This MUST be outside both register_planner_hook() and paradedb_planner_hook()
/// so they both reference the same variable for proper hook chaining.
static mut PREV_PLANNER_HOOK: pg_sys::planner_hook_type = None;

#[cfg(feature = "pg19")]
static mut PREV_SIMPLE_REL: pg_sys::build_simple_rel_hook_type = None;

#[cfg(feature = "pg19")]
#[pg_guard]
unsafe extern "C-unwind" fn simple_rel(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    rte: *mut pg_sys::RangeTblEntry,
) {
    record_planner_query(root);
    if let Some(previous) = PREV_SIMPLE_REL {
        previous(root, rel, rte);
    }
}

#[cfg(not(feature = "pg19"))]
static mut PREV_RELATION_INFO: pg_sys::get_relation_info_hook_type = None;

#[cfg(not(feature = "pg19"))]
#[pg_guard]
unsafe extern "C-unwind" fn relation_info(
    root: *mut pg_sys::PlannerInfo,
    oid: pg_sys::Oid,
    inhparent: bool,
    rel: *mut pg_sys::RelOptInfo,
) {
    record_planner_query(root);
    if let Some(previous) = PREV_RELATION_INFO {
        previous(root, oid, inhparent, rel);
    }
}

/// Register a global planner hook to intercept and modify queries before planning.
/// This is called once during extension initialization and affects all queries.
///
/// # Window Function Replacement Strategy
///
/// ## Current Approach: Early Replacement via `planner_hook`
///
/// We replace `WindowFunc` nodes with `paradedb.window_agg(json)` placeholder calls
/// **before** PostgreSQL's standard planning begins. This happens at the very start
/// of the planning process, before any path generation or optimization.
///
/// ### Why Replace Early?
///
/// 1. **Prevents WindowAgg Node Creation**: By replacing window functions before
///    `grouping_planner()` runs, we prevent PostgreSQL from creating `WindowAgg`
///    plan nodes that would try to execute our placeholder functions.
///
/// 2. **Enables Top K Integration**: Our custom scan can detect the placeholder
///    functions in the target list and handle them during `Top K` execution,
///    combining window aggregates with Top K result collection in a single pass.
///
/// 3. **Simpler Integration**: The replacement happens once, early, and the rest
///    of the planning process sees our placeholder functions as regular function
///    calls that get projected through the plan tree.
pub unsafe fn register_planner_hook() {
    #[cfg(feature = "pg19")]
    {
        PREV_SIMPLE_REL = pg_sys::build_simple_rel_hook;
        pg_sys::build_simple_rel_hook = Some(simple_rel);
    }
    #[cfg(not(feature = "pg19"))]
    {
        PREV_RELATION_INFO = pg_sys::get_relation_info_hook;
        pg_sys::get_relation_info_hook = Some(relation_info);
    }
    PREV_PLANNER_HOOK = pg_sys::planner_hook;
    pg_sys::planner_hook = Some(paradedb_planner_hook);
    #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
    {
        PREV_EXPLAIN_PER_PLAN = pg_sys::explain_per_plan_hook;
        pg_sys::explain_per_plan_hook = Some(explain_per_plan);
    }
    #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
    {
        PREV_EXECUTOR_END = pg_sys::ExecutorEnd_hook;
        pg_sys::ExecutorEnd_hook = Some(explain_executor_end);
    }
}

#[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
static mut PREV_EXECUTOR_END: pg_sys::ExecutorEnd_hook_type = None;

// Before PG18, ExplainPrintPlan sets pstmt and the Query group remains open
// until after ExecutorEnd. Ignore any other executions nested in the statement.
#[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
#[pg_guard]
unsafe extern "C-unwind" fn explain_executor_end(query: *mut pg_sys::QueryDesc) {
    let es = explain_state();
    if !es.is_null()
        && (*es).pstmt == (*query).plannedstmt
        && let Some(mut explainer) = Explainer::new(es)
    {
        explainer.add_statement_io();
    }
    if let Some(prev) = PREV_EXECUTOR_END {
        pg_sys::ffi::pg_guard_ffi_boundary(|| prev(query));
    } else {
        pg_sys::standard_ExecutorEnd(query);
    }
}

#[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
static mut PREV_EXPLAIN_PER_PLAN: pg_sys::explain_per_plan_hook_type = None;

#[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
#[pg_guard]
unsafe extern "C-unwind" fn explain_per_plan(
    plan: *mut pg_sys::PlannedStmt,
    into: *mut pg_sys::IntoClause,
    es: *mut pg_sys::ExplainState,
    query: *const ::core::ffi::c_char,
    params: pg_sys::ParamListInfo,
    env: *mut pg_sys::QueryEnvironment,
) {
    if let Some(prev) = PREV_EXPLAIN_PER_PLAN {
        prev(plan, into, es, query, params, env);
    }
    if let Some(mut explainer) = Explainer::new(es) {
        explainer.add_statement_io();
    }
}

unsafe fn can_handle_where_clause(parse: *mut pg_sys::Query) -> bool {
    let jointree = (*parse).jointree;
    if gucs::enable_filter_pushdown() || jointree.is_null() || (*jointree).quals.is_null() {
        return true;
    }

    let rtable = PgList::<pg_sys::RangeTblEntry>::from_pg((*parse).rtable);
    for (idx, rte) in rtable.iter_ptr().enumerate() {
        if (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION {
            continue;
        }

        let relid = (*rte).relid;
        let relkind = pg_sys::get_rel_relkind(relid) as u8;
        if relkind != pg_sys::RELKIND_RELATION && relkind != pg_sys::RELKIND_MATVIEW {
            continue;
        }

        let Some((_, paradedb_index)) = rel_get_paradedb_index(relid) else {
            continue;
        };

        let rti = (idx + 1) as pg_sys::Index;
        let mut state = QualExtractState::default();
        let context = PlannerContext::from_query(parse);

        // Window eligibility only needs to know whether each predicate can run in the scan.
        let unsupported = (*jointree).quals.walk(|node| match (*node).type_ {
            pg_sys::NodeTag::T_BoolExpr | pg_sys::NodeTag::T_List => WalkControl::Continue,
            _ => match extract_quals(
                &context,
                rti,
                node,
                RestrictInfoType::BaseRelation,
                &paradedb_index,
                false,
                &mut state,
                true,
            ) {
                Some(_) => WalkControl::SkipChildren,
                None => WalkControl::Break,
            },
        });
        return !unsupported && !state.uses_heap_expr;
    }

    false
}

/// Check if we should replace window functions in this query.
///
/// Returns `true` if:
/// - Query has window functions AND is a Top K query (ORDER BY + LIMIT)
/// - Query uses `pdb.agg()` OR any ParadeDB search operator (`@@@`, `|||`, `&&&`, `===`, `###`, proximity)
/// - WHERE clause can be handled (or no WHERE clause)
///
/// Errors if `pdb.agg()` is used AT THE CURRENT LEVEL but requirements aren't met.
/// Note: pdb.agg() in subqueries/CTEs will be checked separately when those are processed.
fn should_replace_window_functions(parse: *mut pg_sys::Query) -> bool {
    // Check if custom scan is enabled globally
    if !gucs::enable_custom_scan() {
        return false;
    }

    // Early return: not a SELECT query
    if parse.is_null() || unsafe { (*parse).commandType } != pg_sys::CmdType::CMD_SELECT {
        return false;
    }

    // Early return: no window functions
    if !query_has_window_func_nodes(parse) {
        return false;
    }

    // GROUP BY / aggregate queries with window functions (such as
    // `pdb.combine_agg(pdb.agg(...)) OVER ()`) are handled by AggregateScan at
    // UPPERREL_FINAL rather than BaseScan's early window-function replacement.
    if unsafe {
        !(*parse).groupClause.is_null() || !(*parse).groupingSets.is_null() || (*parse).hasAggs
    } {
        return false;
    }

    // Check if pdb.agg() is used at the CURRENT level (not in subqueries/CTEs)
    let has_paradedb_agg_current_level = unsafe { query_has_paradedb_agg(parse, false) };

    // Check if we should handle this query (has pdb.agg or search operator)
    let has_search_operator = unsafe { query_has_search_operator(parse) };
    if !has_paradedb_agg_current_level && !has_search_operator {
        return false;
    }

    // PostgreSQL computes the select list of an inheritance parent above the scan of
    // each table, so no ParadeDB scan can compute a window function for it.
    if unsafe { query_reads_inheritance_parent(parse) } {
        if has_paradedb_agg_current_level {
            pgrx::error!(
                "Cannot execute window aggregate: pdb.agg() does not support the parent of an inheritance tree. Use FROM ONLY to read the parent table alone, or run ANALYZE on the table if it has no child tables left"
            );
        }
        return false;
    }

    // Check if WHERE clause can be handled
    if !unsafe { can_handle_where_clause(parse) } {
        if has_paradedb_agg_current_level {
            // pdb.agg() requires that we handle the query, but we can't handle the WHERE clause
            if crate::gucs::enable_filter_pushdown() {
                pgrx::error!(
                    "Cannot execute window aggregate: WHERE clause contains predicates that cannot be pushed down"
                );
            } else {
                pgrx::error!(
                    "Cannot execute window aggregate: WHERE clause contains predicates that cannot be pushed down, and paradedb.enable_filter_pushdown is disabled"
                );
            }
        }
        // For non-pdb.agg queries, just don't replace - let PostgreSQL handle them
        return false;
    }

    // Check Top K compatibility (ORDER BY + LIMIT on indexed columns).
    if validate_topk_compatibility(parse) {
        return true;
    }

    if has_paradedb_agg_current_level
        && unsafe { (*parse).limitOption == pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES }
    {
        pgrx::error!("FETCH FIRST ... WITH TIES is not supported with pdb.agg() window functions");
    }

    // Even without full Top K compatibility (e.g., LIMIT without ORDER BY),
    // we can still replace window functions when pdb.agg() is present and the
    // query has a LIMIT clause. The unordered TopK or NormalScan execution
    // paths will compute the aggregates via a standalone Tantivy query.
    if has_paradedb_agg_current_level && !unsafe { (*parse).limitCount.is_null() } {
        return true;
    }

    if has_paradedb_agg_current_level {
        pgrx::error!(
            "pdb.agg() window functions require a LIMIT clause. \
             Ensure your query includes a LIMIT to use pdb.agg() as a window function."
        );
    }

    false
}

/// True if the query, or a subquery or view in its range table, reads the parent of an
/// inheritance tree without `ONLY`.
unsafe fn query_reads_inheritance_parent(parse: *mut pg_sys::Query) -> bool {
    for rte in PgList::<pg_sys::RangeTblEntry>::from_pg((*parse).rtable).iter_ptr() {
        if range_table::is_inheritance_parent(rte)
            || ((*rte).rtekind == pg_sys::RTEKind::RTE_SUBQUERY
                && !(*rte).subquery.is_null()
                && query_reads_inheritance_parent((*rte).subquery))
        {
            return true;
        }
    }
    false
}

/// Planner hook that replaces WindowFunc nodes before PostgreSQL processes them.
///
/// This hook runs at the very start of query planning, before `grouping_planner()`
/// and before any path generation. It performs a one-time replacement of window
/// functions with placeholder function calls that our custom scans can detect
/// and handle during execution.
unsafe fn paradedb_planner_hook_impl(
    parse: *mut pg_sys::Query,
    plan: impl FnOnce() -> *mut pg_sys::PlannedStmt,
) -> *mut pg_sys::PlannedStmt {
    let _planning = PlanningIo::enter();
    let _reads = PlanningReads::enter();
    clear_planner_warnings();
    let extension = pg_sys::get_extension_oid(c"pg_search".as_ptr(), true);
    if extension == pg_sys::InvalidOid {
        return plan();
    }

    crate::api::v1::warn_query(parse, extension);
    let _pages = planning_index_pages();
    let result = with_planner_permissions(parse, || {
        replace_window_functions(parse);
        search_operator_relations::record_during(parse, plan)
    });
    if !result.is_null() {
        crate::postgres::customscan::aggregatescan::clean_explain_filters(result);
    }
    emit_planner_warnings();
    result
}

// One entry point per signature: `#[pg_guard]` forwards every parameter, including one that a
// `cfg` removes.
#[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18"))]
#[pg_guard]
unsafe extern "C-unwind" fn paradedb_planner_hook(
    parse: *mut pg_sys::Query,
    query_string: *const ::core::ffi::c_char,
    cursor_options: ::core::ffi::c_int,
    bound_params: pg_sys::ParamListInfo,
) -> *mut pg_sys::PlannedStmt {
    paradedb_planner_hook_impl(parse, || {
        if let Some(prev_hook) = PREV_PLANNER_HOOK {
            pg_sys::ffi::pg_guard_ffi_boundary(|| {
                prev_hook(parse, query_string, cursor_options, bound_params)
            })
        } else {
            pg_sys::standard_planner(parse, query_string, cursor_options, bound_params)
        }
    })
}

#[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
#[pg_guard]
unsafe extern "C-unwind" fn paradedb_planner_hook(
    parse: *mut pg_sys::Query,
    query_string: *const ::core::ffi::c_char,
    cursor_options: ::core::ffi::c_int,
    bound_params: pg_sys::ParamListInfo,
    es: *mut pg_sys::ExplainState,
) -> *mut pg_sys::PlannedStmt {
    paradedb_planner_hook_impl(parse, || {
        if let Some(prev_hook) = PREV_PLANNER_HOOK {
            pg_sys::ffi::pg_guard_ffi_boundary(|| {
                prev_hook(parse, query_string, cursor_options, bound_params, es)
            })
        } else {
            pg_sys::standard_planner(parse, query_string, cursor_options, bound_params, es)
        }
    })
}

fn query_has_window_func_nodes(parse: *mut pg_sys::Query) -> bool {
    unsafe {
        walk_query_levels(parse, |query| {
            if (*query).targetList.contains_window_func() {
                QueryWalk::Break
            } else {
                QueryWalk::Descend
            }
        })
    }
}

pub(crate) unsafe fn query_has_search_operator(parse: *mut pg_sys::Query) -> bool {
    let target_ops = anyelement_search_opoids();
    let contains_search_op = |node: *mut pg_sys::Node| {
        node.contains_operators(&target_ops) || node.contains_paradedb_operator()
    };
    walk_query_levels(parse, |query| {
        let jointree = (*query).jointree;
        let target_list = PgList::<pg_sys::TargetEntry>::from_pg((*query).targetList);
        if (!jointree.is_null() && contains_search_op((*jointree).quals))
            || contains_search_op((*query).havingQual)
            || target_list
                .iter_ptr()
                .any(|te| contains_search_op((*te).expr.cast()))
        {
            QueryWalk::Break
        } else {
            QueryWalk::Descend
        }
    })
}

pub use planner::postgres::customscan::query_has_paradedb_agg;

unsafe fn replace_window_functions(root: *mut pg_sys::Query) {
    walk_query_levels(root, |query| {
        if !should_replace_window_functions(query) {
            return if query == root {
                QueryWalk::CtesOnly
            } else {
                QueryWalk::SkipChildren
            };
        }
        let windows = window_agg::extract_and_convert_window_functions(query);
        if !windows.is_empty() {
            replace_windowfuncs_in_query(query, &windows);
        }
        QueryWalk::Descend
    });
}

/// Replace WindowFunc nodes in the Query's target list with placeholder functions
///
/// Takes a map of target_entry_index -> TargetList and replaces each WindowFunc
/// with a paradedb.window_agg(json) call containing the serialized TargetList.
///
/// This function handles WindowFunc nodes that may be wrapped in other function calls
/// (e.g., jsonb_pretty(pdb.agg(...) OVER ())) by walking the expression tree.
unsafe fn replace_windowfuncs_in_query(
    parse: *mut pg_sys::Query,
    window_tls: &HashMap<usize, TargetList>,
) {
    if (*parse).targetList.is_null() {
        return;
    }

    let window_agg_procid = window_agg_oid();

    // If window_agg function doesn't exist yet (e.g., during extension creation), skip replacement
    if window_agg_procid == pg_sys::InvalidOid {
        return;
    }

    let original_tlist = PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList);
    let mut new_targetlist = PgList::<pg_sys::TargetEntry>::new();

    // Process each target entry
    for (idx, te) in original_tlist.iter_ptr().enumerate() {
        // Check if this target entry has a window function to replace
        if let Some(window_tl) = window_tls.get(&idx) {
            // Create a copy of the target entry
            let new_te = pg_sys::flatCopyTargetEntry(te);

            // Replace WindowFunc in the expression tree
            let new_expr = replace_in_node((*te).expr as *mut pg_sys::Node, window_tl);

            (*new_te).expr = new_expr.cast();
            new_targetlist.push(new_te);
        } else {
            // No window function in this entry - just copy it
            let copied_te = pg_sys::flatCopyTargetEntry(te);
            new_targetlist.push(copied_te);
        }
    }

    (*parse).targetList = new_targetlist.into_pg();
}

fn replace_in_node(node: *mut pg_sys::Node, window_tl: &TargetList) -> *mut pg_sys::Node {
    unsafe {
        node.mutate(|node| match (*node).type_ {
            // A copy of the wrapping call keeps fields such as `funcvariadic`, which
            // `makeFuncExpr` resets.
            pg_sys::NodeTag::T_FuncExpr | pg_sys::NodeTag::T_List => MutateControl::Continue,
            pg_sys::NodeTag::T_WindowFunc => {
                let json = serde_json::to_string(window_tl)
                    .expect("Failed to serialize WindowSpecification");
                let placeholder = crate::api::window_aggregate::make_window_agg_placeholder(
                    &json,
                    None,
                    window_tl.singleton_result_type_oid(),
                    pg_sys::InvalidOid,
                );
                MutateControl::Replace(placeholder.map_or(node, |func| func.cast()))
            }
            _ => MutateControl::Replace(node),
        })
    }
}

/// Register a `set_rel_pathlist_hook` callback that checks for SubPlan-based
/// join opportunities after the base-scan hooks have run.
///
/// When PostgreSQL keeps a subquery as a SubPlan (e.g. `col IN (SELECT ...) OR
/// col IS NULL`), standard join planning never sees it as a multi-relation join.
/// This additional rel-pathlist hook gives JoinScan a chance to handle those patterns
/// by converting the SubPlan into a LeftMark join executed via DataFusion.
pub fn register_subplan_join_pathlist() {
    unsafe {
        static mut PREV_HOOK: pg_sys::set_rel_pathlist_hook_type = None;

        #[pg_guard]
        extern "C-unwind" fn callback(
            root: *mut pg_sys::PlannerInfo,
            rel: *mut pg_sys::RelOptInfo,
            rti: pg_sys::Index,
            rte: *mut pg_sys::RangeTblEntry,
        ) {
            unsafe {
                #[allow(static_mut_refs)]
                if let Some(prev) = PREV_HOOK {
                    prev(root, rel, rti, rte);
                }

                // Skip relations proven empty; see comment in paradedb_rel_pathlist_callback.
                if pg_sys::is_dummy_rel(rel) {
                    return;
                }

                if !pg_search_extension_installed() {
                    return;
                }

                if !gucs::enable_custom_scan() {
                    return;
                }

                let paths = crate::postgres::customscan::joinscan::try_create_subplan_join_paths(
                    root, rel, rti,
                );
                for path in paths {
                    add_path(rel, path);
                }
            }
        }

        #[allow(static_mut_refs)]
        {
            PREV_HOOK = pg_sys::set_rel_pathlist_hook;
        }
        pg_sys::set_rel_pathlist_hook = Some(callback);
    }
}
