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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

//! Planning-related functions for JoinScan.
//!
//! This module contains functions used during the planning phase to:
//! - Extract and analyze join conditions
//! - Gather information about join sides (tables, indexes, predicates)
//! - Collect required fields to ensure availability during execution
//! - Handle ORDER BY score pathkeys

use super::JoinDeclineReason;
use super::build::{
    self as build, FilterNode, FunctionRti, InputVarInfo, JoinCSClause, JoinKeyPair, JoinLevelExpr,
    JoinNode, JoinSource, JoinSourceCandidate, JoinType, PlannerRootId, RelNode, RelationAlias,
    UnnestNode,
};
use super::predicate::{
    all_vars_are_fast_fields_recursive, extract_single_table_predicate, is_pure_search_expr,
    resolve_join_conditions, unreadable_expr,
};
use super::privdat::{OutputColumnInfo, PrivateData};
use super::window_func::{WindowAggDef, WindowAggId, WindowAggList, extract_window_agg};
use crate::postgres::customscan::datafusion::translator::PredicateTranslator;
use crate::postgres::customscan::node::CustomScanNodeExt;
use crate::postgres::node::{NodeExt, WalkControl};

use crate::api::operator::expr_contains_search_predicate;
use crate::api::version::VersionInfo;
use crate::api::{
    FieldName, NullTestKind, OrderByFeature, OrderByInfo, ScoreOrderExpr, SortDirection,
};
use crate::index::fast_fields_helper::WhichFastField;
use crate::nodecast;
use crate::postgres::catalog::format_type_name;
use crate::postgres::columnar_remedy::{UnreadableField, is_sortable_type};
use crate::postgres::customscan::CustomScan;
use crate::postgres::customscan::aggregatescan::CustomScanBuildError;
use crate::postgres::customscan::basescan::projections::score::is_score_func;
use crate::postgres::customscan::collation_semantics::{
    CollationOperation, collation_supports, order_by_collation_text,
};
use crate::postgres::customscan::opexpr::lookup_operator;
use crate::postgres::customscan::orderby::unsorted_expression;
use crate::postgres::customscan::pullup::{Access, ResTarget, SourceContext};
use crate::postgres::customscan::qual_inspect::{
    PlannerContext, QualExtractState, extract_quals, has_leaky_heap_filter,
    optimize_quals_with_heap_expr,
};
use crate::postgres::customscan::range_table::{bms_iter, get_rte};
use crate::postgres::customscan::score_funcoids;
use crate::postgres::customscan::vector_sort::{VectorSortDecline, VectorSortReason};
use crate::postgres::planner_warnings::WarningText;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::rel_get_paradedb_index;
use crate::postgres::utils::{missing_partial_index_predicate, strip_wrappers};
use crate::postgres::var::strip_identity_wrappers;
use crate::query::SearchQueryInput;
use crate::schema::SearchFieldType;
use crate::vector::metric::VectorMetric;
use std::sync::Arc;

use datafusion::common::tree_node::{TreeNode, TreeNodeRecursion};
use pgrx::spi::quote_identifier;
use pgrx::{PgList, pg_sys};

const PVC_RECURSE_ALL: i32 = (pg_sys::PVC_RECURSE_AGGREGATES
    | pg_sys::PVC_RECURSE_WINDOWFUNCS
    | pg_sys::PVC_RECURSE_PLACEHOLDERS) as i32;

pub(super) struct JoinConditions {
    /// Equi-join keys with type info for composite key extraction.
    pub equi_keys: Vec<JoinKeyPair>,
    /// Every non-equijoin clause, `@@@` included. The producer keeps the two
    /// kinds in one list so a future consumer can't silently lose `@@@`
    /// clauses by forgetting they exist; each consumer decides explicitly
    /// what it accepts.
    pub other_conditions: Vec<*mut pg_sys::RestrictInfo>,
    /// Whether any join-level condition contains our @@@ operator.
    pub has_search_predicate: bool,
}

/// Get type length and pass-by-value info for a given type OID.
unsafe fn get_type_info(type_oid: pg_sys::Oid) -> (i16, bool) {
    let mut typlen: i16 = 0;
    let mut typbyval: bool = false;
    pg_sys::get_typlenbyval(type_oid, &mut typlen, &mut typbyval);
    (typlen, typbyval)
}

/// Collected information about a relation tree during join source collection.
pub(super) struct CollectedJoinRel {
    pub plan: RelNode,
    pub multi_table_clauses: Vec<*mut pg_sys::Expr>,
}

impl CollectedJoinRel {
    pub fn new(plan: RelNode) -> Self {
        Self {
            plan,
            multi_table_clauses: Vec::new(),
        }
    }
}

/// Main entry point for constructing a DataFusion relational query tree (`RelNode`) from
/// a PostgreSQL planner `RelOptInfo` structure.
///
/// This recursive function explores the initial query topology during `plan_custom_path` to verify
/// whether the join tree is viable for DataFusion `JoinScan` execution. It does this by:
/// 1. Locating BM25-backed relations and determining if a `@@@` full-text search predicate is present.
/// 2. Iterating through `baserestrictinfo` to natively support `T_SubPlan` subqueries (top-level
///    `IN` / `NOT IN` / `EXISTS` and OR-nested `OR EXISTS` / `OR IN` / `IS NULL OR IN`) by mapping
///    them into relational `Semi`, `Anti`, or `LeftMark` joins rather than scalar evaluations.
/// 3. Reconstructing physical join paths (`JoinPath`) by gathering the source base relations and
///    equi-join conditions.
///
/// Returns an intermediate `RelNode` tree capturing the execution plan structure and any
/// multi-table predicates collected from nested `JoinScan` paths.
pub(super) unsafe fn collect_join_sources(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
) -> Option<CollectedJoinRel> {
    if rel.is_null() {
        return None;
    }

    let relids = (*rel).relids;
    if relids.is_null() {
        return None;
    }

    let num_relids = pg_sys::bms_num_members(relids);

    if num_relids == 1 {
        let mut rti_iter = bms_iter(relids);
        let rti = rti_iter.next()?;
        return collect_join_sources_base_rel(root, rel, rti);
    }

    collect_join_sources_join_rel(root, rel)
}

/// Handles the extraction of search predicates and nested subqueries from a single base relation.
/// Constructs the initial `RelNode::Scan` and wraps it in `Semi`/`Anti`/`LeftMark` joins if
/// top-level or OR-nested `T_SubPlan` subqueries are present.
unsafe fn collect_join_sources_base_rel(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
    rti: pg_sys::Index,
) -> Option<CollectedJoinRel> {
    let (relid, alias, _bm25_opt) = build::lookup_base_rel_info(root, rti)?;

    let mut side_info = JoinSourceCandidate::new(root.into(), rti).with_heaprelid(relid);
    if let Some(alias) = alias {
        side_info = side_info.with_alias(alias);
    }

    // Subquery extraction is meaningful only when the base side has a ParadeDB index;
    // otherwise the Semi/Anti/LeftMark wrapping has nothing useful to wrap.
    let mut classified = ClassifiedBaseRestrictInfo::empty();

    if let Some((_, paradedb_index)) = rel_get_paradedb_index(relid) {
        side_info = side_info.with_index(&paradedb_index);

        let baserestrictinfo = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
        if missing_partial_index_predicate(paradedb_index.rd_indpred, rti, &baserestrictinfo) {
            return None;
        }

        classified = classify_base_restrictinfo(root, (*rel).baserestrictinfo);

        // SECURITY: lifted SubPlans (e.g. an RLS policy) become joins above this scan, so a
        // leaky filter in it would run first.
        if has_leaky_heap_filter(root, rel, rti, &paradedb_index, &classified.search_ri) {
            return None;
        }

        if !classified.search_ri.is_empty() {
            let context = PlannerContext::from_planner(root);
            let mut state = QualExtractState::default();
            // Extract search-capable predicates all at once. This is required
            // for score filters, which must wrap the rest of the search query.
            // Fail the JoinScan if any search predicate cannot be extracted.
            let mut qual = extract_quals(
                &context,
                rti,
                classified.search_ri.as_ptr().cast(),
                crate::postgres::customscan::builders::custom_path::RestrictInfoType::BaseRelation,
                &paradedb_index,
                false,
                &mut state,
                true,
            )?;
            optimize_quals_with_heap_expr(&mut qual);
            let query = Arc::new(SearchQueryInput::from(&qual));
            side_info = side_info.with_query(query);
            if state.uses_our_operator {
                side_info = side_info.with_search_predicate();
            }
        }
    }

    side_info.estimate_rows();
    let source = JoinSource::try_from(side_info).ok()?;

    let mut current_node = RelNode::Scan(Box::new(source));

    // Decline JoinScan pushdown if any top-level SubPlan can't be lifted.
    // `is_limit_pushdown_safe` catches this only when LIMIT is being
    // pushed; for queries without LIMIT a silent drop would execute the
    // plan without that predicate.
    let Ok(node) = wrap_with_semi_anti(current_node, classified.top_level_subplans) else {
        return None;
    };
    current_node = node;
    // Same for OR-nested SubPlans, which may be RLS policies.
    current_node = wrap_with_mark_filter(root, current_node, classified.or_subplans)?;

    Some(CollectedJoinRel::new(current_node))
}

/// A SubPlan extracted from a `baserestrictinfo` clause, retaining all
/// `plan_id`s belonging to an enclosing `AlternativeSubPlan` (e.g. PG19's
/// correlated `EXISTS` + hashed `exists_to_any` pair) so `is_limit_pushdown_safe`
/// recognizes every alternative as absorbed.
pub struct ExtractedSubPlan {
    pub subplan: *mut pg_sys::SubPlan,
    pub is_anti: bool,
    pub inner_root: *mut pg_sys::PlannerInfo,
    pub plan_ids: Vec<i32>,
}

/// Buckets that [`classify_base_restrictinfo`] sorts a relation's
/// `baserestrictinfo` clauses into.
pub struct ClassifiedBaseRestrictInfo {
    /// Clauses that are not subplans and should be batched into `extract_quals`
    /// for search predicate extraction.
    pub search_ri: PgList<pg_sys::RestrictInfo>,
    /// Top-level SubPlans (e.g. `col IN (SELECT ...)`) that should become
    /// Semi/Anti joins wrapping the base scan.
    pub top_level_subplans: Vec<ExtractedSubPlan>,
    /// SubPlans nested inside an OR (e.g. `col IS NULL OR col IN (SELECT ...)`,
    /// `pred OR EXISTS (...)`, or `pred OR col IN (SELECT ...)`) that should become
    /// LeftMark joins followed by a Filter.
    pub or_subplans: Vec<OrSubPlanExtraction>,
}

impl ClassifiedBaseRestrictInfo {
    pub fn empty() -> Self {
        Self {
            search_ri: PgList::<pg_sys::RestrictInfo>::new(),
            top_level_subplans: Vec::new(),
            or_subplans: Vec::new(),
        }
    }
}

/// Returns true if `rel`'s `baserestrictinfo` contains an `OR` expression
/// with a `SubPlan` (such as `j @@@ q_j OR EXISTS (...)` or `col IS NULL OR col IN (...)`).
/// Such single-table queries route through `JoinScan` / DataFusion `AggregateScan` at the
/// upper planning stage so `wrap_with_mark_filter` can lower the subquery into a `LeftMark` join.
pub(crate) unsafe fn has_or_subplan_in_baserestrictinfo(
    root: *mut pg_sys::PlannerInfo,
    rel: &pg_sys::RelOptInfo,
) -> bool {
    use crate::postgres::customscan::qual_inspect::is_subplan;

    let bri = PgList::<pg_sys::RestrictInfo>::from_pg(rel.baserestrictinfo);
    bri.iter_ptr().any(|ri| {
        let clause = (*ri).clause.cast::<pg_sys::Node>();
        if clause.is_null() || (*clause).type_ != pg_sys::NodeTag::T_BoolExpr {
            return false;
        }
        let bexpr = clause as *mut pg_sys::BoolExpr;
        (*bexpr).boolop == pg_sys::BoolExprType::OR_EXPR && is_subplan(clause, root)
    })
}

/// Walk a relation's `baserestrictinfo` and split each clause into one of three
/// buckets: search-extractable predicates, top-level SubPlans, or OR-nested
/// SubPlans. Subplans are pulled out so the remaining `search_ri` can be passed
/// to `extract_quals` as a fully-search-capable batch.
pub unsafe fn classify_base_restrictinfo(
    root: *mut pg_sys::PlannerInfo,
    baserestrictinfo: *mut pg_sys::List,
) -> ClassifiedBaseRestrictInfo {
    let mut classified = ClassifiedBaseRestrictInfo::empty();

    // Extract single-table predicates from baserestrictinfo.
    // These are predicates like `p.description @@@ 'wireless'` that PostgreSQL
    // has pushed down to the base relation level.
    //
    // Note: Cross-table predicates (e.g., involving multiple tables in a join)
    // are handled separately at the join level.
    let baserestrictinfo = PgList::<pg_sys::RestrictInfo>::from_pg(baserestrictinfo);
    if baserestrictinfo.is_empty() {
        return classified;
    }

    // Separate subplans (SEMI/ANTI joins) from search-capable predicates.
    // Subplans are collected and later handled by wrapping the current
    // scan's RelNode in additional Join nodes. This separation ensures
    // `extract_quals` only receives clauses it can fully convert to a
    // Tantivy query.
    for ri in baserestrictinfo.iter_ptr() {
        if let Some(extracted) = extract_subplan_from_clause(root, (*ri).clause.cast()) {
            // Top-level SubPlan (e.g. `col IN (SELECT ...)`) → Semi/Anti join.
            classified.top_level_subplans.push(extracted);
        } else {
            // Try to extract SubPlan(s) from inside an OR expression
            // (e.g. `col IS NULL OR col IN (...)`, `pred OR EXISTS (...)`, `pred OR col IN (...)`).
            // Always inspect `(*ri).clause` (not `(*ri).orclause`), because PostgreSQL's `orclause`
            // wraps nested `AND`/`OR` sub-expressions in `T_RestrictInfo` nodes that cannot be
            // passed to `exprType` or `ExecInitExpr`.
            if let Some(or_extraction) = extract_subplan_from_or_clause(root, (*ri).clause.cast()) {
                classified.or_subplans.push(or_extraction);
            } else {
                // Not a SubPlan — pass to extract_quals for search predicate extraction.
                classified.search_ri.push(ri);
            }
        }
    }

    classified
}

/// Lift an uncorrelated `SubPlan` into its inner `RelNode` and extracted
/// equi-join keys against `outer_node`.
///
/// Declines correlated SubPlans (`parParam` non-empty) because `HashJoinExec`
/// builds the inner side once with no per-outer-row state (PG's `nodeSubplan`
/// executes correlated SubPlans per outer row). Also validates that the inner
/// query parse tree is liftable, its final rel is non-null/non-dummy, and all
/// inner relations can be pushed without unattached multi-table clauses.
unsafe fn lift_uncorrelated_subplan(
    subplan: *mut pg_sys::SubPlan,
    inner_root: *mut pg_sys::PlannerInfo,
    outer_node: &RelNode,
) -> Result<(RelNode, Vec<JoinKeyPair>), String> {
    let plan_id = (*subplan).plan_id;

    // See also `NodeExt::contains_correlated_param` for the expression-tree-walk
    // variant of correlation detection used elsewhere in the codebase.
    let par_param_len = PgList::<i32>::from_pg((*subplan).parParam).len();
    if par_param_len > 0 {
        pgrx::debug1!(
            "agg-on-join: declining correlated SubPlan plan_id={} (parParam={})",
            plan_id,
            par_param_len
        );
        return Err("correlated subquery cannot be lifted into the scan".into());
    }

    if !inner_subquery_parse_is_liftable(inner_root) {
        pgrx::debug1!(
            "agg-on-join: SubPlan plan_id={plan_id} declined; \
             inner subquery has unsupported clauses (LIMIT/OFFSET/GROUP BY/etc.)"
        );
        return Err("subquery cannot be pushed into the scan".into());
    }

    let inner_rel = find_final_rel(inner_root);
    if inner_rel.is_null() || pg_sys::is_dummy_rel(inner_rel) {
        pgrx::debug1!(
            "agg-on-join: SubPlan plan_id={plan_id} declined; \
             find_final_rel returned NULL or dummy rel"
        );
        return Err("subquery cannot be pushed into the scan".into());
    }

    let Some(inner_collected) = collect_join_sources(inner_root, inner_rel) else {
        pgrx::debug1!(
            "agg-on-join: SubPlan plan_id={plan_id} declined; \
             inner relation cannot be pushed (no ParadeDB index, volatile, \
             or un-pushdownable predicates)"
        );
        return Err("subquery cannot be pushed into the scan".into());
    };
    if !inner_collected.multi_table_clauses.is_empty() {
        pgrx::debug1!(
            "agg-on-join: SubPlan plan_id={plan_id} declined; \
             inner join has unattached multi-table clauses"
        );
        return Err("subquery cannot be pushed into the scan".into());
    }
    let inner_node = inner_collected.plan;
    let equi_keys = extract_equi_keys_from_subplan(subplan, inner_root, outer_node, &inner_node);
    Ok((inner_node, equi_keys))
}

/// Wrap a base scan node with Semi/Anti joins, one per top-level extracted
/// SubPlan.
///
/// Returns `Err` with a site-specific message if any SubPlan cannot be lifted.
/// Callers must propagate the error so the customscan path declines pushdown
/// and Postgres handles those SubPlans correctly via `nodeSubplan.c`. Silently
/// dropping a SubPlan would leave the surrounding plan executing without that
/// predicate (wrong row counts in the agg-on-join path; wrong answers in the
/// JoinScan non-LIMIT path).
pub unsafe fn wrap_with_semi_anti(
    mut current_node: RelNode,
    top_level_subplans: Vec<ExtractedSubPlan>,
) -> Result<RelNode, String> {
    for ExtractedSubPlan {
        subplan,
        is_anti,
        inner_root,
        plan_ids,
    } in top_level_subplans
    {
        let plan_id = (*subplan).plan_id;
        let (inner_node, equi_keys) =
            lift_uncorrelated_subplan(subplan, inner_root, &current_node)?;

        // `is_in_shaped` distinguishes IN-family sublinks (carry a per-row
        // comparison like `x = y`) from EXISTS-family sublinks (no
        // comparison; just "is the inner empty?"). With `is_anti`, this
        // identifies all four sublink shapes:
        //   (true,  true)  NOT IN     -> Anti{null_aware:true}, single equi-key only
        //   (true,  false) NOT EXISTS -> Anti{null_aware:false} (no 3-valued logic)
        //   (false, true)  IN         -> Semi, equi-keys decoded from testexpr
        //   (false, false) EXISTS     -> Semi (cross-product when inner non-empty)
        let is_in_shaped = !(*subplan).testexpr.is_null();
        let join_type = match (is_anti, is_in_shaped) {
            (true, true) if equi_keys.len() != 1 => {
                pgrx::debug1!(
                    "agg-on-join: declining NOT IN lift (plan_id={}, equi_keys={})",
                    plan_id,
                    equi_keys.len()
                );
                return Err("multi-column NOT IN cannot be pushed into the scan".into());
            }
            (true, true) => JoinType::Anti { null_aware: true },
            (true, false) => JoinType::Anti { null_aware: false },
            (false, true) if equi_keys.is_empty() => {
                pgrx::debug1!(
                    "agg-on-join: declining IN lift (plan_id={}); testexpr undecodable",
                    plan_id
                );
                return Err("IN subquery cannot be pushed into the scan".into());
            }
            _ => JoinType::Semi,
        };

        let join_node = JoinNode {
            join_type,
            left: current_node,
            right: inner_node,
            equi_keys,
            filter: None,
            subplan_ids: plan_ids,
            mark_column: None,
            absorbed_search_clauses: Vec::new(),
        };

        current_node = RelNode::Join(Box::new(join_node));
    }

    Ok(current_node)
}

/// Wrap a base scan node with `LeftMark` join(s) + a `Filter` for each OR-extracted
/// SubPlan clause, covering both legacy `col IS NULL OR col [NOT] IN (SELECT ...)`
/// and general N-branch disjunctions (`j @@@ q_j OR EXISTS (...) [OR EXISTS (...)]`,
/// `j @@@ q_j OR j.fk IN (...)`).
///
/// Returns `None` if any SubPlan or local OR arm cannot be lowered, rather than
/// silently dropping its predicate.
pub unsafe fn wrap_with_mark_filter(
    root: *mut pg_sys::PlannerInfo,
    mut current_node: RelNode,
    or_subplans: Vec<OrSubPlanExtraction>,
) -> Option<RelNode> {
    if or_subplans.is_empty() {
        return Some(current_node);
    }

    let mut next_mark_idx = count_mark_joins(&current_node);

    for or_ext in or_subplans {
        match or_ext.0 {
            OrSubPlanExtractionKind::MarkOrNull {
                subplan,
                is_anti,
                inner_root,
                plan_ids,
                null_test_varno,
                null_test_attno,
            } => {
                let (inner_node, equi_keys) =
                    lift_uncorrelated_subplan(subplan, inner_root, &current_node).ok()?;
                if equi_keys.is_empty() {
                    return None;
                }

                // Build a LeftMark join: produces all left rows + boolean "mark" column.
                // Both `IN (...) OR IS NULL` and `NOT IN (...) OR IS NULL` use LeftMark;
                // the anti vs non-anti distinction is carried through `is_anti`
                // and applied at filter-evaluation time as a mark-check inversion.
                let join_node = JoinNode {
                    join_type: JoinType::LeftMark,
                    left: current_node,
                    right: inner_node,
                    equi_keys,
                    filter: None,
                    subplan_ids: plan_ids,
                    mark_column: None,
                    absorbed_search_clauses: Vec::new(),
                };

                let join_rel = RelNode::Join(Box::new(join_node));

                let filter_node = FilterNode {
                    input: join_rel,
                    predicate: JoinLevelExpr::MarkOrNull {
                        is_anti,
                        null_test_varno,
                        null_test_attno,
                    },
                };

                current_node = RelNode::Filter(Box::new(filter_node));
            }
            OrSubPlanExtractionKind::Disjunctive {
                subplans,
                local_arms,
            } => {
                let outer_source_snapshot = current_node.output_sources().first().copied()?.clone();
                let outer_rti = outer_source_snapshot.scan_info.heap_rti;
                let mut mark_exprs: Vec<JoinLevelExpr> = Vec::with_capacity(subplans.len());

                for arm in subplans {
                    let (inner_node, equi_keys, plan_ids) = match arm {
                        OrSubPlanArm::UncorrelatedIn {
                            subplan,
                            inner_root,
                            plan_ids,
                        } => {
                            let (inner_node, equi_keys) =
                                lift_uncorrelated_subplan(subplan, inner_root, &current_node)
                                    .ok()?;
                            if equi_keys.is_empty() {
                                return None;
                            }
                            (inner_node, equi_keys, plan_ids)
                        }
                        OrSubPlanArm::CorrelatedExists {
                            inner_root,
                            plan_ids,
                            corr_params,
                        } => {
                            // Verify every correlated outer Var belongs to our current output.
                            let output_rtis = current_node.output_rtis();
                            if !corr_params
                                .iter()
                                .all(|&(_, varno, _, _)| output_rtis.contains(&varno))
                            {
                                return None;
                            }
                            let (inner_node, equi_keys) = collect_correlated_exists_inner(
                                inner_root,
                                &current_node,
                                &corr_params,
                            )?;
                            if equi_keys.is_empty() {
                                return None;
                            }
                            (inner_node, equi_keys, plan_ids)
                        }
                    };

                    let mark_name = format!("__mark_{next_mark_idx}");
                    next_mark_idx += 1;

                    let join_node = JoinNode {
                        join_type: JoinType::LeftMark,
                        left: current_node,
                        right: inner_node,
                        equi_keys,
                        filter: None,
                        subplan_ids: plan_ids,
                        mark_column: Some(mark_name.clone()),
                        absorbed_search_clauses: Vec::new(),
                    };

                    current_node = RelNode::Join(Box::new(join_node));
                    mark_exprs.push(JoinLevelExpr::MarkColumn { name: mark_name });
                }

                // Assign distinct local plan_positions before creating `SingleTablePredicate`
                // references so any outer `assign_plan_positions()` pass remaps unambiguously.
                current_node.assign_plan_positions();
                let outer_plan_pos = current_node
                    .output_sources()
                    .into_iter()
                    .find(|s| s.contains_rti(outer_rti))?
                    .plan_position;

                let mut or_exprs: Vec<JoinLevelExpr> =
                    Vec::with_capacity(local_arms.len() + mark_exprs.len());
                let output_sources = current_node.output_sources();
                for arm in local_arms {
                    let lowered = lower_local_or_arm(
                        root,
                        &outer_source_snapshot,
                        outer_plan_pos,
                        &output_sources,
                        &current_node,
                        arm,
                    )?;
                    or_exprs.push(lowered);
                }
                or_exprs.extend(mark_exprs);

                let predicate = if or_exprs.len() == 1 {
                    or_exprs.pop().unwrap()
                } else {
                    JoinLevelExpr::Or(or_exprs)
                };
                current_node = RelNode::Filter(Box::new(FilterNode {
                    input: current_node,
                    predicate,
                }));
            }
        }
    }

    Some(current_node)
}

/// Returns `true` when an inner subquery's `PlannerInfo`/`Query` has no clauses
/// that alter set membership beyond its FROM/WHERE/JOIN tree (no aggregates,
/// GROUP BY, HAVING, window functions, SRFs, DISTINCT ON, LIMIT/OFFSET, set
/// operations, row locks, modifying CTEs, or pseudoconstant gating quals).
///
/// Plain `DISTINCT` and `ORDER BY` without `LIMIT`/`OFFSET`/`DISTINCT ON` do
/// not change `IN`/`EXISTS` set membership, so they remain liftable.
unsafe fn inner_subquery_parse_is_liftable(inner_root: *mut pg_sys::PlannerInfo) -> bool {
    if inner_root.is_null() || (*inner_root).parse.is_null() || (*inner_root).hasPseudoConstantQuals
    {
        return false;
    }
    let parse = &*(*inner_root).parse;
    !(parse.hasAggs
        || !parse.groupClause.is_null()
        || !parse.groupingSets.is_null()
        || !parse.havingQual.is_null()
        || parse.hasWindowFuncs
        || parse.hasTargetSRFs
        || parse.hasDistinctOn
        || !parse.limitCount.is_null()
        || !parse.limitOffset.is_null()
        || !parse.setOperations.is_null()
        || !parse.rowMarks.is_null()
        || parse.hasModifyingCTE)
}

/// Lower a local OR arm (referencing only `outer_source_snapshot`'s RTI, with no
/// nested `SubPlan`) into a `JoinLevelExpr`.
///
/// - Pure search expressions (`@@@`, including boolean combinations thereof)
///   become a `SingleTablePredicate` backed by a `ScanMode::Tagged` tag column.
/// - Non-search fast-field expressions become a `PgExpression` translated by
///   `PredicateTranslator`.
/// - Mixed `AND` / `OR` expressions combining search and non-search sub-arms
///   decompose recursively into `JoinLevelExpr::And` / `JoinLevelExpr::Or`.
///   Mixed `NOT` expressions are declined because `SingleTablePredicate` tags
///   are non-nullable booleans and negating above a tag would lose SQL 3-valued
///   NULL semantics.
unsafe fn lower_local_or_arm(
    root: *mut pg_sys::PlannerInfo,
    outer_source_snapshot: &JoinSource,
    outer_plan_pos: usize,
    output_sources: &[&JoinSource],
    current_node: &RelNode,
    arm: *mut pg_sys::Node,
) -> Option<JoinLevelExpr> {
    if arm.is_null() {
        return None;
    }
    let outer_rti = outer_source_snapshot.scan_info.heap_rti;
    let rtis = arm.collect_rtis();
    if !rtis.iter().all(|&r| r == outer_rti) {
        return None;
    }
    if arm.contains_type(pg_sys::NodeTag::T_SubPlan)
        || arm.contains_type(pg_sys::NodeTag::T_AlternativeSubPlan)
    {
        return None;
    }
    if is_pure_search_expr(arm) {
        let pred =
            extract_single_table_predicate(root, outer_rti, &outer_source_snapshot.scan_info, arm)?;
        return Some(JoinLevelExpr::SingleTablePredicate {
            plan_position: outer_plan_pos,
            predicate: Box::new(pred),
        });
    }
    if !expr_contains_search_predicate(arm) {
        if arm.contains_exec_param()
            || !all_vars_are_fast_fields_recursive(arm, output_sources, Some(current_node))
            || !PredicateTranslator::can_translate(
                Some(root),
                output_sources,
                arm,
                Some(current_node),
            )
        {
            return None;
        }
        let pg_node_string = crate::postgres::deparse::node_to_string_owned(arm.cast());
        let input_vars = crate::postgres::customscan::joinscan::collect_input_vars(arm);
        return Some(JoinLevelExpr::PgExpression {
            pg_node_string,
            input_vars,
            root_id: PlannerRootId::from(root),
        });
    }

    let stripped = build::strip_node_wrappers(arm);
    let boolexpr = nodecast!(BoolExpr, stripped)?;
    match (*boolexpr).boolop {
        pg_sys::BoolExprType::AND_EXPR | pg_sys::BoolExprType::OR_EXPR => {
            let args = PgList::<pg_sys::Node>::from_pg((*boolexpr).args);
            let mut children = Vec::with_capacity(args.len());
            for arg in args.iter_ptr() {
                children.push(lower_local_or_arm(
                    root,
                    outer_source_snapshot,
                    outer_plan_pos,
                    output_sources,
                    current_node,
                    arg,
                )?);
            }
            if children.is_empty() {
                None
            } else if children.len() == 1 {
                Some(children.pop().unwrap())
            } else if (*boolexpr).boolop == pg_sys::BoolExprType::AND_EXPR {
                Some(JoinLevelExpr::And(children))
            } else {
                Some(JoinLevelExpr::Or(children))
            }
        }
        _ => None,
    }
}

fn count_mark_joins(node: &RelNode) -> usize {
    match node {
        RelNode::Scan(_) => 0,
        RelNode::Filter(f) => count_mark_joins(&f.input),
        RelNode::Unnest(u) => count_mark_joins(&u.input),
        RelNode::Join(j) => {
            let own = usize::from(matches!(
                j.join_type,
                JoinType::LeftMark | JoinType::RightMark
            ));
            own + count_mark_joins(&j.left) + count_mark_joins(&j.right)
        }
    }
}

/// Read all integer entries from a PostgreSQL `IntList` (`List` with `T_IntList`).
unsafe fn read_int_list(list: *mut pg_sys::List) -> Vec<i32> {
    if list.is_null() {
        return Vec::new();
    }
    let len = (*list).length.max(0) as usize;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let cell = (*list).elements.add(i);
        out.push((*cell).int_value);
    }
    out
}

/// Decorrelate a single-relation `EXISTS (SELECT ... FROM inner WHERE inner.k = outer.k AND ...)`
/// subquery into an inner `RelNode` (with correlation equi-predicates stripped from
/// `baserestrictinfo`) plus the extracted equi-join keys.
unsafe fn collect_correlated_exists_inner(
    inner_root: *mut pg_sys::PlannerInfo,
    current_node: &RelNode,
    corr_params: &[(i32, pg_sys::Index, pg_sys::AttrNumber, pg_sys::Oid)],
) -> Option<(RelNode, Vec<JoinKeyPair>)> {
    if !inner_subquery_parse_is_liftable(inner_root) {
        return None;
    }

    let inner_rel = find_final_rel(inner_root);
    if inner_rel.is_null() || pg_sys::is_dummy_rel(inner_rel) || (*inner_rel).relids.is_null() {
        return None;
    }
    if pg_sys::bms_num_members((*inner_rel).relids) != 1 {
        return None;
    }
    let inner_rti = bms_iter((*inner_rel).relids).next()?;
    let (relid, alias, _bm25_opt) = build::lookup_base_rel_info(inner_root, inner_rti)?;
    let (_, paradedb_index) = rel_get_paradedb_index(relid)?;

    let param_map: crate::api::HashMap<i32, (pg_sys::Index, pg_sys::AttrNumber, pg_sys::Oid)> =
        corr_params
            .iter()
            .map(|&(pid, varno, attno, vartype)| (pid, (varno, attno, vartype)))
            .collect();
    let current_sources = current_node.output_sources();

    let baserestrictinfo = PgList::<pg_sys::RestrictInfo>::from_pg((*inner_rel).baserestrictinfo);
    let mut remaining_ri = PgList::<pg_sys::RestrictInfo>::new();
    let mut equi_keys = Vec::new();
    let mut matched_param_ids = crate::api::HashSet::default();

    for ri in baserestrictinfo.iter_ptr() {
        let clause = (*ri).clause.cast::<pg_sys::Node>();
        let references_corr_param = !clause.is_null()
            && clause.any(|n| {
                nodecast!(Param, n).is_some_and(|p| {
                    (*p).paramkind == pg_sys::ParamKind::PARAM_EXEC
                        && param_map.contains_key(&(*p).paramid)
                })
            });

        if !references_corr_param {
            remaining_ri.push(ri);
            continue;
        }

        // A correlated clause must be a clean equi-join `inner_var = corr_param`
        // (or `corr_param = inner_var`). Any other correlated predicate cannot
        // be lowered without per-outer-row evaluation, so decline.
        let opexpr = nodecast!(OpExpr, strip_wrappers(clause))?;
        let op_args = PgList::<pg_sys::Node>::from_pg((*opexpr).args);
        if op_args.len() != 2 {
            return None;
        }
        let raw_arg0 = op_args.get_ptr(0)?;
        let raw_arg1 = op_args.get_ptr(1)?;
        if clause.has_unsupported_collation()
            || !pg_sys::op_mergejoinable((*opexpr).opno, pg_sys::exprType(raw_arg0))
            || lookup_operator((*opexpr).opno) != Some("=")
        {
            return None;
        }
        let arg0 = strip_wrappers(raw_arg0);
        let arg1 = strip_wrappers(raw_arg1);
        let (inner_var, param) =
            if let (Some(v), Some(p)) = (nodecast!(Var, arg0), nodecast!(Param, arg1)) {
                (v, p)
            } else if let (Some(p), Some(v)) = (nodecast!(Param, arg0), nodecast!(Var, arg1)) {
                (v, p)
            } else {
                return None;
            };

        if (*inner_var).varno as pg_sys::Index != inner_rti
            || (*param).paramkind != pg_sys::ParamKind::PARAM_EXEC
        {
            return None;
        }
        let &(outer_varno, outer_attno, outer_vartype) = param_map.get(&(*param).paramid)?;
        let (outer_rti, outer_attno, outer_root_id) =
            find_source_for_var(&current_sources, outer_varno, outer_attno)?;
        let inner_attno = (*inner_var).varattno;

        matched_param_ids.insert((*param).paramid);
        let (typlen, typbyval) = get_type_info(outer_vartype);
        let same_type_oid = (outer_vartype == (*param).paramtype
            && (*inner_var).vartype == (*param).paramtype)
            .then_some(outer_vartype);
        equi_keys.push(JoinKeyPair {
            outer_rti,
            outer_attno,
            outer_root_id,
            inner_rti,
            inner_attno,
            inner_root_id: PlannerRootId::from(inner_root),
            same_type_oid,
            typlen,
            typbyval,
        });
    }

    // Every correlated parameter must have matched an equi-join key, and none
    // may remain unreferenced.
    if matched_param_ids.len() != param_map.len() || equi_keys.is_empty() {
        return None;
    }

    if missing_partial_index_predicate(paradedb_index.rd_indpred, inner_rti, &remaining_ri) {
        return None;
    }

    let classified = classify_base_restrictinfo(inner_root, remaining_ri.as_ptr().cast());
    if has_leaky_heap_filter(
        inner_root,
        inner_rel,
        inner_rti,
        &paradedb_index,
        &classified.search_ri,
    ) {
        return None;
    }

    let mut side_info = JoinSourceCandidate::new(inner_root.into(), inner_rti)
        .with_heaprelid(relid)
        .with_index(&paradedb_index);
    if let Some(alias) = alias {
        side_info = side_info.with_alias(alias);
    }

    if !classified.search_ri.is_empty() {
        let context = PlannerContext::from_planner(inner_root);
        let mut state = QualExtractState::default();
        let mut qual = extract_quals(
            &context,
            inner_rti,
            classified.search_ri.as_ptr().cast(),
            crate::postgres::customscan::builders::custom_path::RestrictInfoType::BaseRelation,
            &paradedb_index,
            false,
            &mut state,
            true,
        )?;
        optimize_quals_with_heap_expr(&mut qual);
        side_info = side_info.with_query(Arc::new(SearchQueryInput::from(&qual)));
        if state.uses_our_operator {
            side_info = side_info.with_search_predicate();
        }
    }

    side_info.estimate_rows();
    let source = JoinSource::try_from(side_info).ok()?;
    let mut inner_node = RelNode::Scan(Box::new(source));
    let Ok(wrapped) = wrap_with_semi_anti(inner_node, classified.top_level_subplans) else {
        return None;
    };
    inner_node = wrap_with_mark_filter(inner_root, wrapped, classified.or_subplans)?;

    Some((inner_node, equi_keys))
}

/// Recursively reconstructs the intermediate relational tree from standard PostgreSQL join paths.
/// Supports extracting inner equi-joins between base relations and returns the accumulated plan and join keys.
///
/// TODO: `cheapest_total_path` orders joins purely by cardinality / filter selectivity without
/// considering `ORDER BY` rank or score correlation. For `RankJoinExec` (`pg_search/src/scan/rank_join_rule.rs`),
/// join order should also account for rank / score correlation (e.g. placing the primary `SA`-sorted
/// relation at the base of a left-deep join chain so unscored relations remain single leaf `RA` probes,
/// and joining high-score-swing / low-fanout relations first).
unsafe fn collect_join_sources_join_rel(
    root: *mut pg_sys::PlannerInfo,
    rel: *mut pg_sys::RelOptInfo,
) -> Option<CollectedJoinRel> {
    // We only inspect the cheapest path chosen by PostgreSQL.
    let raw_path = (*rel).cheapest_total_path;
    if raw_path.is_null() {
        return None;
    }
    // Peel parallel/projection wrappers (Gather, GatherMerge, Sort, Material,
    // Projection) so we can recognize a JoinPath that PG wrapped for
    // parallel-mode bridging. This is the fix for issue #4910 -- without
    // peeling, the recursive 3-way reconstruction bails and the top-level
    // JoinScan registration fails `is_limit_pushdown_safe` because relations
    // behind the wrapper never enter the absorbed set.
    let path = unwrap_path_wrappers(raw_path);

    if (*path).type_ == pg_sys::NodeTag::T_CustomPath {
        let custom_path = path as *mut pg_sys::CustomPath;
        let methods = (*custom_path).methods;

        // Check if this is a JoinScan
        let name_ptr = (*methods).CustomName;
        if !name_ptr.is_null() {
            let name_cstr = std::ffi::CStr::from_ptr(name_ptr);
            if name_cstr.to_bytes() == b"ParadeDB Join Scan" {
                let private_list = PgList::<pg_sys::Node>::from_pg((*custom_path).custom_private);
                if !private_list.is_empty() {
                    let private_data = PrivateData::from((*custom_path).custom_private);
                    // Return the plan and predicates from the existing JoinScan
                    let plan = private_data.join_clause.plan.clone();
                    let mut multi_table_clauses = Vec::new();
                    for i in 1..private_list.len() {
                        if let Some(node_ptr) = private_list.get_ptr(i) {
                            multi_table_clauses.push(node_ptr.cast());
                        }
                    }
                    return Some(CollectedJoinRel {
                        plan,
                        multi_table_clauses,
                    });
                }
            }
        }
    } else if is_join_path(path) {
        // Reconstruct from standard join path
        let join_path = path as *mut pg_sys::JoinPath;
        let outer_path = (*join_path).outerjoinpath;
        let inner_path = (*join_path).innerjoinpath;
        if outer_path.is_null() || inner_path.is_null() {
            return None;
        }

        let outer_rel = (*outer_path).parent;
        let inner_rel = (*inner_path).parent;

        // Check if inner_rel or outer_rel is a lateral unnest on the other side
        let try_unnest = |unnest_rel: *mut pg_sys::RelOptInfo,
                          input_rel: *mut pg_sys::RelOptInfo|
         -> Option<CollectedJoinRel> {
            if unnest_rel.is_null() || pg_sys::bms_num_members((*unnest_rel).relids) != 1 {
                return None;
            }
            let rti = bms_iter((*unnest_rel).relids).next().unwrap();
            let mut unnest_info = build::try_extract_lateral_unnest(root, FunctionRti(rti))?;
            let input_collected = collect_join_sources(root, input_rel)?;
            if !input_collected.plan.contains_rti(unnest_info.source_rti.0) {
                return None;
            }
            unnest_info.is_left_join = (*join_path).jointype == pg_sys::JoinType::JOIN_LEFT;
            let mut absorbed_clauses: Vec<*mut pg_sys::RestrictInfo> = Vec::new();
            if !(*unnest_rel).baserestrictinfo.is_null() {
                let baserestrict =
                    PgList::<pg_sys::RestrictInfo>::from_pg((*unnest_rel).baserestrictinfo);
                for ri in baserestrict.iter_ptr() {
                    absorbed_clauses.push(ri);
                }
            }
            let plan = RelNode::Unnest(Box::new(UnnestNode {
                input: input_collected.plan,
                unnest_info,
                absorbed_clauses,
            }));
            Some(CollectedJoinRel {
                plan,
                multi_table_clauses: input_collected.multi_table_clauses,
            })
        };

        if let Some(res) = try_unnest(inner_rel, outer_rel) {
            return Some(res);
        }
        if let Some(res) = try_unnest(outer_rel, inner_rel) {
            return Some(res);
        }

        let outer_collected = collect_join_sources(root, outer_rel)?;
        let inner_collected = collect_join_sources(root, inner_rel)?;

        let left_sources_count = outer_collected.plan.sources().len();
        let inner_node = inner_collected
            .plan
            .offset_plan_positions(left_sources_count);

        let mut multi_table_clauses = outer_collected.multi_table_clauses;
        multi_table_clauses.extend(inner_collected.multi_table_clauses);

        let outer_node = outer_collected.plan;

        let mut all_sources = outer_node.sources();
        all_sources.extend(inner_node.sources());

        // Extract keys for this level:
        // When reconstructing join conditions from a standard JoinPath, `(*join_path).joinrestrictinfo`
        // can have clauses stripped if they were pushed down into a parameterized inner path or
        // if they are EquivalenceClass-implied equalities. We call core PostgreSQL's `build_join_rel`
        // (which takes the fast path on the existing joinrel) to obtain the complete `restrictlist`
        // for this (outer_rel, inner_rel) pairing, and merge with `joinrestrictinfo` as well.
        let mut sjinfo: *mut pg_sys::SpecialJoinInfo = std::ptr::null_mut();
        if !root.is_null() && !(*root).join_info_list.is_null() {
            let list = PgList::<pg_sys::SpecialJoinInfo>::from_pg((*root).join_info_list);
            for sj in list.iter_ptr() {
                let lhs = (*sj).min_lefthand;
                let rhs = (*sj).min_righthand;
                if (pg_sys::bms_is_subset(lhs, (*outer_rel).relids)
                    && pg_sys::bms_is_subset(rhs, (*inner_rel).relids))
                    || (pg_sys::bms_is_subset(lhs, (*inner_rel).relids)
                        && pg_sys::bms_is_subset(rhs, (*outer_rel).relids))
                {
                    sjinfo = sj;
                    break;
                }
            }
        }

        let mut restrictlist: *mut pg_sys::List = std::ptr::null_mut();
        #[cfg(feature = "pg15")]
        let _ = pg_sys::build_join_rel(
            root,
            (*rel).relids,
            outer_rel,
            inner_rel,
            sjinfo,
            &mut restrictlist,
        );
        #[cfg(not(feature = "pg15"))]
        let _ = pg_sys::build_join_rel(
            root,
            (*rel).relids,
            outer_rel,
            inner_rel,
            sjinfo,
            std::ptr::null_mut(),
            &mut restrictlist,
        );

        let mut join_conditions = if !restrictlist.is_null() {
            extract_join_conditions_from_list(root, restrictlist, &all_sources)
        } else {
            extract_join_conditions_from_list(root, (*join_path).joinrestrictinfo, &all_sources)
        };
        // Also inspect joinrestrictinfo and inner/outer param_info to recover any
        // join conditions that PostgreSQL placed in PPI clauses or joinrestrictinfo
        // rather than on restrictlist.
        // A condition is only valid for this join level if it connects outer_node and inner_node.
        let mut merge_extra = |extra: JoinConditions| {
            for k in extra.equi_keys {
                if !join_conditions
                    .equi_keys
                    .iter()
                    .any(|existing| existing.is_same_key(&k))
                    && k.resolve_against(&outer_node, &inner_node).is_some()
                {
                    join_conditions.equi_keys.push(k);
                }
            }
            for c in extra.other_conditions {
                let relids = (*c).clause_relids;
                let spans_both_sides = !relids.is_null()
                    && crate::postgres::customscan::range_table::bms_iter(relids)
                        .any(|rti| outer_node.contains_rti(rti))
                    && crate::postgres::customscan::range_table::bms_iter(relids)
                        .any(|rti| inner_node.contains_rti(rti));
                if spans_both_sides && !join_conditions.other_conditions.contains(&c) {
                    join_conditions.other_conditions.push(c);
                }
            }
            join_conditions.has_search_predicate |= extra.has_search_predicate;
        };

        if !restrictlist.is_null() && !(*join_path).joinrestrictinfo.is_null() {
            merge_extra(extract_join_conditions_from_list(
                root,
                (*join_path).joinrestrictinfo,
                &all_sources,
            ));
        }

        let inner_param = (*inner_path).param_info;
        if !inner_param.is_null() && !(*inner_param).ppi_clauses.is_null() {
            merge_extra(extract_join_conditions_from_list(
                root,
                (*inner_param).ppi_clauses,
                &all_sources,
            ));
        }
        let outer_param = (*outer_path).param_info;
        if !outer_param.is_null() && !(*outer_param).ppi_clauses.is_null() {
            merge_extra(extract_join_conditions_from_list(
                root,
                (*outer_param).ppi_clauses,
                &all_sources,
            ));
        }

        build::prune_redundant_const_equi_keys(root, &mut join_conditions.equi_keys);

        let jointype = (*join_path).jointype;

        let resolved = resolve_join_conditions(
            root,
            &all_sources,
            &join_conditions.equi_keys,
            &join_conditions.other_conditions,
            jointype,
        )
        .ok()?;

        let mut absorbed_search_clauses: Vec<*mut pg_sys::RestrictInfo> = Vec::new();
        for ri in &resolved.post_join_conditions {
            let clause = (**ri).clause;
            if clause.is_null() {
                continue;
            }
            if expr_contains_search_predicate(clause.cast())
                || (all_vars_are_fast_fields_recursive(clause.cast(), &all_sources, None)
                    && PredicateTranslator::can_translate(
                        Some(root),
                        &all_sources,
                        clause.cast(),
                        None,
                    ))
            {
                absorbed_search_clauses.push(*ri);
            } else {
                return None;
            }
        }

        let parsed_jointype = match build::JoinType::try_from(jointype) {
            Ok(v) => v,
            Err(e) => {
                crate::postgres::customscan::joinscan::JoinScan::add_planner_warning(
                    WarningText::from(e.to_string()).or_feature_request(),
                    (),
                );
                return None;
            }
        };

        let is_outer = matches!(
            parsed_jointype,
            build::JoinType::Left | build::JoinType::Right | build::JoinType::Full
        );

        // Absorbed search clauses lower to `RelNode::Filter` sitting immediately
        // above the absorbing `JoinNode`. With predicate tagging (#6010), both sides
        // of Inner and Outer (Left/Right/Full) joins preserve their match-tag columns,
        // allowing DataFusion to evaluate the filter with 3-valued boolean logic.
        // However, for outer joins (Left/Right/Full), only WHERE-clause predicates
        // (`is_pushed_down == true`) can be evaluated above the join: an outer join's
        // ON-clause predicate (`is_pushed_down == false`) dictates whether rows match
        // to produce join pairs, and evaluating it post-join would incorrectly drop
        // null-extended rows.
        // Pruned-side joins (Semi/Anti/Mark, both directions) would leave Vars/tags
        // unresolved against the pruned schema; UniqueOuter/UniqueInner aren't
        // lowerable to DataFusion at all.
        if !absorbed_search_clauses.is_empty() {
            if !matches!(
                parsed_jointype,
                build::JoinType::Inner
                    | build::JoinType::Left
                    | build::JoinType::Right
                    | build::JoinType::Full
            ) {
                return None;
            }
            if is_outer
                && absorbed_search_clauses
                    .iter()
                    .any(|&ri| !(*ri).is_pushed_down)
            {
                return None;
            }
        }

        join_conditions
            .equi_keys
            .retain(|k| k.resolve_against(&outer_node, &inner_node).is_some());

        let mut join_node = crate::postgres::customscan::joinscan::build::JoinNode {
            join_type: parsed_jointype,
            left: outer_node,
            right: inner_node,
            equi_keys: join_conditions.equi_keys.clone(),
            filter: resolved.filter,
            subplan_ids: Vec::new(),
            mark_column: None,
            absorbed_search_clauses,
        };

        // If PG planned this sub-join right-oriented, rewrite it to its left
        // twin (rationale on `JoinNode::canonicalize_orientation`). Per level,
        // not recursive: `outer_node`/`inner_node` are already canonical from
        // the collect_join_sources recursion above.
        join_node.canonicalize_orientation();

        let mut plan = RelNode::Join(Box::new(join_node));
        if let Err(reason) = rewrite_and_validate_join_keys(&mut plan, root) {
            crate::postgres::customscan::joinscan::JoinScan::add_planner_warning(
                reason.text(|reason| format!("join cannot be pushed down: {reason}")),
                (),
            );
            return None;
        }

        if !plan.unsupported_join_types().is_empty() {
            return None;
        }
        plan.prune_redundant_transitive_equi_keys();

        return Some(CollectedJoinRel {
            plan,
            multi_table_clauses,
        });
    }

    None
}

/// Check whether `expr` can be evaluated by PostgreSQL's projection step above the `JoinScan`
/// (`ResolvedExpr::PgProjected`).
///
/// Rejects set-returning expressions, subplans, embedded window functions, system/whole-row
/// `Var`s, and `Var`s or `pdb.score()` calls referencing relations absent from
/// `plan.output_rtis()`. Supported `Var`s and `pdb.score()` subexpressions are appended to
/// `custom_scan_tlist` by `add_vars_and_scores_to_tlist` during `plan_custom_path`.
pub unsafe fn can_pg_project(expr: *mut pg_sys::Node, plan: &RelNode) -> Result<(), String> {
    if pg_sys::expression_returns_set(expr) {
        pgrx::debug1!("JoinScan declined Postgres projection: expression returns a set");
        return Err("returns a set".to_string());
    }

    if expr.contains_type(pg_sys::NodeTag::T_SubPlan) {
        pgrx::debug1!("JoinScan declined Postgres projection: expression contains a SubPlan");
        return Err("contains a subplan".to_string());
    }

    let deps = collect_expr_deps(expr);

    if !deps.window_funcs.is_empty() {
        pgrx::debug1!(
            "JoinScan declined Postgres projection: expression depends on a window function"
        );
        return Err("depends on a window function".to_string());
    }

    let tables_str = plan
        .output_sources()
        .iter()
        .map(|s| source_table_name(&s.to_source_context()))
        .collect::<Vec<_>>()
        .join(", ");

    let output_rtis = plan.output_rtis();
    for score_rti in deps.score_rtis {
        if !output_rtis.contains(&score_rti) {
            pgrx::debug1!(
                "JoinScan declined Postgres projection: expression depends on score for relation \
                 (rti={}) not found in any source (tables: {})",
                score_rti,
                tables_str
            );
            return Err("score function references a relation outside the join".to_string());
        }
    }

    let mut seen = std::collections::HashSet::new();
    for var_ptr in deps.vars {
        let varno = (*var_ptr).varno as pg_sys::Index;
        let varattno = (*var_ptr).varattno;

        if varattno <= 0 {
            pgrx::debug1!(
                "JoinScan declined Postgres projection: expression depends on a system column \
                 or whole-row reference (rti={}, attno={}) (tables: {})",
                varno,
                varattno,
                tables_str
            );
            return Err("depends on a system column or whole-row reference".to_string());
        }

        if !seen.insert((varno, varattno)) {
            continue;
        }

        if !output_rtis.contains(&varno) {
            pgrx::debug1!(
                "JoinScan declined Postgres projection: expression depends on a relation \
                 (rti={}) not found in any source (tables: {})",
                varno,
                tables_str
            );
            return Err("references a relation outside the join".to_string());
        }
    }
    Ok(())
}

/// Determines whether the provided PostgreSQL path represents a standard physical join strategy
/// that we can intercept and execute via DataFusion.
unsafe fn is_join_path(path: *mut pg_sys::Path) -> bool {
    matches!(
        (*path).type_,
        pg_sys::NodeTag::T_NestPath | pg_sys::NodeTag::T_MergePath | pg_sys::NodeTag::T_HashPath
    )
}

/// Peel parallel/projection wrappers off a path until we hit a join path,
/// our JoinScan custom path, or something we don't recognize.
///
/// Parallel-mode `cheapest_total_path` for an intermediate join rel is often
/// wrapped in a `GatherPath` / `GatherMergePath` (parallel-to-serial bridging),
/// a `SortPath` (required by GatherMerge), a `MaterialPath` (cached for
/// inner-side replay), or a `ProjectionPath` (target-list adjustment). The
/// actual `JoinPath` lives below; the loop peels each wrapper in turn so
/// chains like `GatherMergePath -> SortPath -> HashPath` are also handled.
/// Without peeling, [`is_join_path`] returns false on the wrapper and 3-way
/// absorption fails -- issue #4910.
///
/// # Adding a new wrapper
///
/// Only add path types that exist for execution mechanics (parallelism,
/// sorting, caching, column projection) and wrap a `subpath` representing
/// the same join. Whether the resulting plan is actually safe to push into
/// JoinScan is decided downstream (`is_limit_pushdown_safe`, activation
/// checks, fast-field validation) -- this helper's only job is to surface
/// the underlying `JoinPath` so those gates can run.
fn unwrap_path_wrappers(mut path: *mut pg_sys::Path) -> *mut pg_sys::Path {
    loop {
        if path.is_null() {
            return path;
        }
        let Some(next) = transparent_path_subpath(path) else {
            return path;
        };
        if next.is_null() || next == path {
            return path;
        }
        path = next;
    }
}

/// Return the child of a PostgreSQL path wrapper that preserves the same row
/// set and join-predicate semantics.
///
/// This is shared by JoinScan reconstruction and AggregateScan predicate
/// coverage. Keep the list deliberately narrow: a caller may inspect the
/// returned subpath as the semantic source of join predicates, so wrappers
/// that filter, deduplicate, limit, or otherwise change rows do not belong
/// here.
pub(crate) fn transparent_path_subpath(path: *mut pg_sys::Path) -> Option<*mut pg_sys::Path> {
    if path.is_null() {
        return None;
    }

    unsafe {
        match (*path).type_ {
            // Parallel-to-serial bridge: same row set, same schema.
            pg_sys::NodeTag::T_GatherPath => Some((*(path as *mut pg_sys::GatherPath)).subpath),
            // Sorted parallel-to-serial bridge: same rows, preserves order.
            pg_sys::NodeTag::T_GatherMergePath => {
                Some((*(path as *mut pg_sys::GatherMergePath)).subpath)
            }
            // Required below GatherMerge when PG sorts each worker's partial
            // path before merging: same rows, only adds ordering.
            pg_sys::NodeTag::T_SortPath => Some((*(path as *mut pg_sys::SortPath)).subpath),
            // Cached materialisation for inner-side replay: same rows, same schema.
            pg_sys::NodeTag::T_MaterialPath => Some((*(path as *mut pg_sys::MaterialPath)).subpath),
            // Cached parameterised execution for inner-side replay: same rows, same schema.
            pg_sys::NodeTag::T_MemoizePath => Some((*(path as *mut pg_sys::MemoizePath)).subpath),
            // Incremental sort wrapper: same rows, only adds ordering.
            pg_sys::NodeTag::T_IncrementalSortPath => {
                Some((*(path as *mut pg_sys::IncrementalSortPath)).spath.subpath)
            }
            // Adjusts the target list above the underlying path; the join
            // structure (RTIs, equi-keys, jointype) remains unchanged.
            pg_sys::NodeTag::T_ProjectionPath => {
                Some((*(path as *mut pg_sys::ProjectionPath)).subpath)
            }
            _ => None,
        }
    }
}

/// Returns a live path over the scan/join rel, i.e. the rel whose relids cover
/// `all_baserels`, for a hook running at `UPPERREL_FINAL`.
///
/// Upper-rel `add_path` calls pfree the paths they dominate, and
/// `create_ordered_paths` adds presorted input paths to the ordered rel as-is,
/// so once the scan/join rel feeds ORDER BY directly its `cheapest_total_path`
/// may dangle. The upper rel's own pathlist is live, and so is every `subpath`
/// below it, so that is descended instead.
///
/// A DISTINCT or window stage sits between the join and ORDER BY as a
/// non-transparent node, so nothing above it takes a join path as-is and the
/// join rel's own pick is still live. It is kept rather than reached by
/// descent, because a custom scan path over that stage can be its only
/// survivor, which leaves no route down to the join.
pub(crate) unsafe fn find_live_lower_path(
    root: *mut pg_sys::PlannerInfo,
    input_rel: &pg_sys::RelOptInfo,
) -> Option<*mut pg_sys::Path> {
    let parse = (*root).parse;
    if !(*parse).distinctClause.is_null() || (*parse).hasWindowFuncs {
        let join_rel = find_final_rel(root);
        if join_rel.is_null() || (*join_rel).cheapest_total_path.is_null() {
            return None;
        }
        return Some((*join_rel).cheapest_total_path);
    }

    let all_baserels = (*root).all_baserels;
    // The scan/join rel names its own pick; upper rels skip `set_cheapest`.
    if !input_rel.cheapest_total_path.is_null() {
        return descend_to_scan_join_rel(all_baserels, input_rel.cheapest_total_path);
    }
    // Every candidate below is a path of the scan/join rel, so their costs sit
    // at one level, and the cheapest of them is the pick `set_cheapest` named
    // for that rel.
    let mut best: Option<*mut pg_sys::Path> = None;
    for path in PgList::<pg_sys::Path>::from_pg(input_rel.pathlist).iter_ptr() {
        let Some(lower) = descend_to_scan_join_rel(all_baserels, path) else {
            continue;
        };
        if best.is_none_or(|best| cheaper_path(lower, best)) {
            best = Some(lower);
        }
    }
    best
}

/// Same preference order as `set_cheapest`.
unsafe fn cheaper_path(a: *mut pg_sys::Path, b: *mut pg_sys::Path) -> bool {
    #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
    if (*a).disabled_nodes != (*b).disabled_nodes {
        return (*a).disabled_nodes < (*b).disabled_nodes;
    }
    match pg_sys::compare_path_costs(a, b, pg_sys::CostSelector::TOTAL_COST) {
        cmp if cmp < 0 => true,
        0 => {
            pg_sys::compare_pathkeys((*a).pathkeys, (*b).pathkeys)
                == pg_sys::PathKeysComparison::PATHKEYS_BETTER1
        }
        _ => false,
    }
}

/// Wrapper nodes above a scan/join rel, such as Sort, Gather or Projection,
/// nest a handful deep; a bound this loose only guards against a malformed
/// self-referencing wrapper.
const MAX_PATH_WRAPPER_DEPTH: usize = 64;

/// Follows transparent wrappers down to the path owned by the scan/join rel.
/// Nothing else can sit in between here: DISTINCT and window stages take the
/// branch in `find_live_lower_path`, and grouping, row locking and set
/// operations are declined before a JoinScan path is attempted.
unsafe fn descend_to_scan_join_rel(
    all_baserels: *mut pg_sys::Bitmapset,
    mut path: *mut pg_sys::Path,
) -> Option<*mut pg_sys::Path> {
    for _ in 0..MAX_PATH_WRAPPER_DEPTH {
        if path.is_null() {
            return None;
        }
        let parent = (*path).parent;
        if !parent.is_null() && pg_sys::bms_is_subset(all_baserels, (*parent).relids) {
            return Some(path);
        }
        let next = transparent_path_subpath(path)?;
        if next == path {
            return None;
        }
        path = next;
    }
    None
}

/// Helper to resolve the top-most join or base relation from a `PlannerInfo` (`root`).
///
/// In PostgreSQL, `join_rel_list` contains at most one `RelOptInfo` whose `relids`
/// covers `all_baserels` (relations in `join_rel_list` are strictly deduplicated by
/// their `relids` bitmap via `build_join_rel` / `find_join_rel`). The first matching
/// rel is therefore uniquely the top join relation for the query.
///
/// The join tree skeleton is constructed from `root->parse->jointree`, which
/// fixes the join semantics, while the chosen lower path's `joinrestrictinfo`
/// is walked to extract distributed equi-keys and verify complete predicate
/// coverage. An all-inner skeleton of three or more relations is then
/// reordered by the planner's row estimates.
///
/// If there are no joins (single-table query or subquery), this falls back to finding
/// the single `RELOPT_BASEREL` in `simple_rel_array`.
pub use planner::postgres::customscan::joinscan::planning::find_final_rel;

/// Attempts to extract a `T_SubPlan` node from a generalized expression clause, handling known
/// wrapper node types (`NOT`, `AlternativeSubPlan`). Returns an [`ExtractedSubPlan`] containing
/// the chosen `SubPlan`, negation flag, localized inner `PlannerInfo`, and every alternative's
/// `plan_id`.
unsafe fn extract_subplan_from_clause(
    root: *mut pg_sys::PlannerInfo,
    node: *mut pg_sys::Node,
) -> Option<ExtractedSubPlan> {
    if node.is_null() {
        return None;
    }

    let mut current_node = node;
    let mut is_anti = false;

    // Check for NOT (BoolExpr)
    if (*current_node).type_ == pg_sys::NodeTag::T_BoolExpr {
        let bool_expr = current_node as *mut pg_sys::BoolExpr;
        if (*bool_expr).boolop == pg_sys::BoolExprType::NOT_EXPR {
            let args = PgList::<pg_sys::Node>::from_pg((*bool_expr).args);
            if args.len() == 1 {
                current_node = args.get_ptr(0).unwrap();
                is_anti = true;
            }
        }
    }

    // Check for AlternativeSubPlan, recording every alternative's plan_id.
    let mut plan_ids = Vec::new();
    if (*current_node).type_ == pg_sys::NodeTag::T_AlternativeSubPlan {
        let alt = current_node as *mut pg_sys::AlternativeSubPlan;
        let subplans = PgList::<pg_sys::Node>::from_pg((*alt).subplans);
        for alt_node in subplans.iter_ptr() {
            if (*alt_node).type_ == pg_sys::NodeTag::T_SubPlan {
                let id = (*(alt_node as *mut pg_sys::SubPlan)).plan_id;
                if !plan_ids.contains(&id) {
                    plan_ids.push(id);
                }
            }
        }
        if !subplans.is_empty() {
            current_node = subplans.get_ptr(0).unwrap();
        }
    }

    // Check for SubPlan
    if (*current_node).type_ == pg_sys::NodeTag::T_SubPlan {
        let subplan = current_node as *mut pg_sys::SubPlan;

        let glob = (*root).glob;
        let subroots = (*glob).subroots;
        let plan_id = (*subplan).plan_id;
        if !plan_ids.contains(&plan_id) {
            plan_ids.push(plan_id);
        }

        let inner_root = pgrx::pg_sys::list_nth(subroots, plan_id - 1) as *mut pg_sys::PlannerInfo;

        return Some(ExtractedSubPlan {
            subplan,
            is_anti,
            inner_root,
            plan_ids,
        });
    }

    None
}

/// Result of extracting one or more SubPlans from within an OR expression.
///
/// The wrapper struct is `pub` so callers can hold a `Vec<OrSubPlanExtraction>`,
/// while its inner payloads stay private to `planning.rs`.
pub struct OrSubPlanExtraction(OrSubPlanExtractionKind);

enum OrSubPlanExtractionKind {
    /// Legacy 2-branch `col IS NULL OR col [NOT] IN (SELECT ...)`.
    MarkOrNull {
        subplan: *mut pg_sys::SubPlan,
        is_anti: bool,
        inner_root: *mut pg_sys::PlannerInfo,
        plan_ids: Vec<i32>,
        /// The outer variable's varno and varattno for the IS NULL branch.
        null_test_varno: pg_sys::Index,
        null_test_attno: pg_sys::AttrNumber,
    },
    /// General N-branch disjunction combining 1+ positive SubPlan arms
    /// (`EXISTS (SELECT ... WHERE inner.k = outer.k AND ...)` or uncorrelated
    /// `outer.k IN (SELECT inner.k FROM ...)`) with 0+ local arms on the outer
    /// relation (search predicates or fast-field predicates).
    Disjunctive {
        subplans: Vec<OrSubPlanArm>,
        local_arms: Vec<*mut pg_sys::Node>,
    },
}

enum OrSubPlanArm {
    UncorrelatedIn {
        subplan: *mut pg_sys::SubPlan,
        inner_root: *mut pg_sys::PlannerInfo,
        plan_ids: Vec<i32>,
    },
    CorrelatedExists {
        inner_root: *mut pg_sys::PlannerInfo,
        plan_ids: Vec<i32>,
        corr_params: Vec<(i32, pg_sys::Index, pg_sys::AttrNumber, pg_sys::Oid)>,
    },
}

/// Flatten nested `OR_EXPR` `BoolExpr`s into their constituent arms.
unsafe fn flatten_or_arms(node: *mut pg_sys::Node, out: &mut Vec<*mut pg_sys::Node>) {
    if node.is_null() {
        return;
    }
    if (*node).type_ == pg_sys::NodeTag::T_BoolExpr {
        let bexpr = node as *mut pg_sys::BoolExpr;
        if (*bexpr).boolop == pg_sys::BoolExprType::OR_EXPR {
            let args = PgList::<pg_sys::Node>::from_pg((*bexpr).args);
            for arg in args.iter_ptr() {
                flatten_or_arms(arg, out);
            }
            return;
        }
    }
    out.push(node);
}

/// Attempts to extract `T_SubPlan` node(s) from an OR expression.
///
/// Recognises:
/// - `col IS NULL OR col [NOT] IN (SELECT ...)` (`MarkOrNull`)
/// - General N-branch `OR` mixing 1+ positive `EXISTS (...)` / uncorrelated
///   `col IN (SELECT ...)` arms with local predicates on the outer relation
///   (`Disjunctive`).
unsafe fn extract_subplan_from_or_clause(
    root: *mut pg_sys::PlannerInfo,
    node: *mut pg_sys::Node,
) -> Option<OrSubPlanExtraction> {
    if node.is_null() {
        return None;
    }

    // Must be an OR BoolExpr
    if (*node).type_ != pg_sys::NodeTag::T_BoolExpr {
        return None;
    }
    let bool_expr = node as *mut pg_sys::BoolExpr;
    if (*bool_expr).boolop != pg_sys::BoolExprType::OR_EXPR {
        return None;
    }

    let mut flat_args = Vec::new();
    flatten_or_arms(node, &mut flat_args);
    if flat_args.len() < 2 {
        return None;
    }

    // Preserve the dedicated 2-branch `col IS NULL OR col [NOT] IN (SELECT ...)` path.
    if flat_args.len() == 2
        && let Some(ext) = try_extract_null_and_subplan(root, flat_args[0], flat_args[1])
            .or_else(|| try_extract_null_and_subplan(root, flat_args[1], flat_args[0]))
    {
        return Some(ext);
    }

    let mut subplans = Vec::new();
    let mut local_arms = Vec::new();

    for arm in flat_args {
        if let Some(ExtractedSubPlan {
            subplan,
            is_anti,
            inner_root,
            plan_ids,
        }) = extract_subplan_from_clause(root, arm)
        {
            // Only lower positive SubPlan arms in general disjunctions (`NOT IN`
            // has 3VL NULL traps and `NOT EXISTS` is outside this lowering).
            if is_anti {
                return None;
            }
            match (*subplan).subLinkType {
                pg_sys::SubLinkType::ANY_SUBLINK => {
                    if !read_int_list((*subplan).parParam).is_empty()
                        || (*subplan).testexpr.is_null()
                    {
                        return None;
                    }
                    subplans.push(OrSubPlanArm::UncorrelatedIn {
                        subplan,
                        inner_root,
                        plan_ids,
                    });
                }
                pg_sys::SubLinkType::EXISTS_SUBLINK => {
                    if !(*subplan).testexpr.is_null() {
                        return None;
                    }
                    let par_params = read_int_list((*subplan).parParam);
                    let args = PgList::<pg_sys::Node>::from_pg((*subplan).args);
                    if par_params.is_empty() || par_params.len() != args.len() {
                        return None;
                    }
                    let mut corr_params = Vec::with_capacity(par_params.len());
                    for (param_id, arg) in par_params.into_iter().zip(args.iter_ptr()) {
                        let var = nodecast!(Var, strip_wrappers(arg))?;
                        corr_params.push((
                            param_id,
                            (*var).varno as pg_sys::Index,
                            (*var).varattno,
                            (*var).vartype,
                        ));
                    }
                    subplans.push(OrSubPlanArm::CorrelatedExists {
                        inner_root,
                        plan_ids,
                        corr_params,
                    });
                }
                _ => return None,
            }
        } else {
            // If a non-top-level arm hides a nested SubPlan (e.g. `a AND EXISTS (...)`),
            // decline so we never lose or misplace the nested SubPlan.
            if arm.contains_type(pg_sys::NodeTag::T_SubPlan)
                || arm.contains_type(pg_sys::NodeTag::T_AlternativeSubPlan)
            {
                return None;
            }
            local_arms.push(arm);
        }
    }

    if subplans.is_empty() {
        return None;
    }

    Some(OrSubPlanExtraction(OrSubPlanExtractionKind::Disjunctive {
        subplans,
        local_arms,
    }))
}

/// Helper: given a candidate null_arg (expected IS NULL) and subplan_arg (expected SubPlan),
/// try to extract the pieces.
unsafe fn try_extract_null_and_subplan(
    root: *mut pg_sys::PlannerInfo,
    null_arg: *mut pg_sys::Node,
    subplan_arg: *mut pg_sys::Node,
) -> Option<OrSubPlanExtraction> {
    // --- Validate the IS NULL side ---
    if (*null_arg).type_ != pg_sys::NodeTag::T_NullTest {
        return None;
    }
    let null_test = null_arg as *mut pg_sys::NullTest;
    if (*null_test).nulltesttype != pg_sys::NullTestType::IS_NULL {
        return None;
    }
    // The argument to IS NULL must be a Var
    let null_test_arg = (*null_test).arg as *mut pg_sys::Node;
    if null_test_arg.is_null() || (*null_test_arg).type_ != pg_sys::NodeTag::T_Var {
        return None;
    }
    let null_var = null_test_arg as *mut pg_sys::Var;
    let null_varno = (*null_var).varno as pg_sys::Index;
    let null_attno = (*null_var).varattno;

    // --- Validate the SubPlan side ---
    let ExtractedSubPlan {
        subplan,
        is_anti,
        inner_root,
        plan_ids,
    } = extract_subplan_from_clause(root, subplan_arg)?;
    if !read_int_list((*subplan).parParam).is_empty() {
        return None;
    }

    // Verify the SubPlan's testexpr references the same outer column as the IS NULL.
    // The testexpr is typically: outer_var = PARAM (or PARAM = outer_var).
    let testexpr = (*subplan).testexpr;
    if testexpr.is_null() {
        return None;
    }
    if (*testexpr).type_ != pg_sys::NodeTag::T_OpExpr {
        return None;
    }
    let opexpr = testexpr as *mut pg_sys::OpExpr;
    let te_args = PgList::<pg_sys::Node>::from_pg((*opexpr).args);
    if te_args.len() != 2 {
        return None;
    }
    let te_arg0 = strip_wrappers(te_args.get_ptr(0)?);
    let te_arg1 = strip_wrappers(te_args.get_ptr(1)?);

    // Find the Var in testexpr (the outer column)
    let outer_var = if (*te_arg0).type_ == pg_sys::NodeTag::T_Var {
        te_arg0 as *mut pg_sys::Var
    } else if (*te_arg1).type_ == pg_sys::NodeTag::T_Var {
        te_arg1 as *mut pg_sys::Var
    } else {
        return None;
    };

    // The outer var in testexpr must match the IS NULL var
    if (*outer_var).varno as pg_sys::Index != null_varno || (*outer_var).varattno != null_attno {
        return None;
    }

    Some(OrSubPlanExtraction(OrSubPlanExtractionKind::MarkOrNull {
        subplan,
        is_anti,
        inner_root,
        plan_ids,
        null_test_varno: null_varno,
        null_test_attno: null_attno,
    }))
}

/// Whether two `NumericBytes` join keys come from indexes that encode negative values
/// differently. See `NUMERIC_BYTES_SORTABLE_NEGATIVES_VERSION`.
fn numeric_bytes_layouts_differ(
    outer_ff: &WhichFastField,
    outer_ir: &PgSearchRelation,
    inner_ff: &WhichFastField,
    inner_ir: &PgSearchRelation,
) -> bool {
    let is_numeric_bytes =
        |ff: &WhichFastField| matches!(ff.field_type(), Some(SearchFieldType::NumericBytes(..)));
    is_numeric_bytes(outer_ff)
        && is_numeric_bytes(inner_ff)
        && outer_ir
            .created_by_version()
            .stores_sortable_negative_numeric_bytes()
            != inner_ir
                .created_by_version()
                .stores_sortable_negative_numeric_bytes()
}

/// Numeric pushdown is only safe in the following cases:
/// - both sides are numeric64 representations using the same scale,
/// - OR both sides are numeric bytes that use the same layout
fn confirm_numeric_pushdown_safe(
    outer_ff: &WhichFastField,
    outer_ir: &PgSearchRelation,
    inner_ff: &WhichFastField,
    inner_ir: &PgSearchRelation,
) -> Result<(), CustomScanBuildError> {
    match (outer_ff.field_type(), inner_ff.field_type()) {
        (
            Some(SearchFieldType::Numeric64(_, outer_scale)),
            Some(SearchFieldType::Numeric64(_, inner_scale)),
        ) => {
            if outer_scale == inner_scale {
                Ok(())
            } else {
                Err("join key NUMERIC columns use incompatible scales".into())
            }
        }
        (Some(SearchFieldType::NumericBytes(..)), Some(SearchFieldType::NumericBytes(..))) => {
            if !numeric_bytes_layouts_differ(outer_ff, outer_ir, inner_ff, inner_ir) {
                Ok(())
            } else {
                Err(CustomScanBuildError::Fixable(
                    "join key NUMERIC columns are stored in different byte layouts; \
                             reindex the older index"
                        .into(),
                ))
            }
        }
        _ => Err("join keys use incompatible representations".into()),
    }
}

/// Validate that the plan's join keys meet the required criteria:
/// - are all fast fields,
/// - if numeric, have compatible representations
pub(crate) fn rewrite_and_validate_join_keys(
    plan: &mut RelNode,
    root: *mut pg_sys::PlannerInfo,
) -> Result<(), CustomScanBuildError> {
    if !plan.rewrite_pruned_join_keys(root) {
        return Err("a semi/anti join prunes columns required by an outer join key and no equivalent output-visible column was found".into());
    }

    let mut result = Ok(());
    let _ = plan.apply(|node| {
        let RelNode::Join(j) = node else {
            return Ok(TreeNodeRecursion::Continue);
        };

        for key in &j.equi_keys {
            let Some(((left_source, left_attno), (right_source, right_attno))) =
                key.resolve_against(&j.left, &j.right)
            else {
                result = Err("failed to resolve join keys against base relations".into());
                return Ok(TreeNodeRecursion::Stop);
            };

            let left = left_source.to_source_context();
            let right = right_source.to_source_context();

            let left_resolved =
                left.resolve_fast_field(ResTarget::Attno(left_attno), Access::Scalar);
            let right_resolved =
                right.resolve_fast_field(ResTarget::Attno(right_attno), Access::Scalar);

            let (Some(left_resolved), Some(right_resolved), Some(left_ir), Some(right_ir)) = (
                &left_resolved,
                &right_resolved,
                left.indexrel(),
                right.indexrel(),
            ) else {
                let (source, attno) = match left_resolved {
                    None => (&left, left_attno),
                    Some(_) => (&right, right_attno),
                };
                let reason = "join conditions must reference columnar indexed fields".to_string();
                result = Err(source.unreadable(ResTarget::Attno(attno), reason));
                return Ok(TreeNodeRecursion::Stop);
            };

            let (left_ff, right_ff) = (&left_resolved.field, &right_resolved.field);
            let either_numeric = left_ff.field_type().is_some_and(|ft| ft.is_numeric())
                || right_ff.field_type().is_some_and(|ft| ft.is_numeric());
            if either_numeric
                && let Err(reason) =
                    confirm_numeric_pushdown_safe(left_ff, left_ir, right_ff, right_ir)
            {
                result = Err(reason);
                return Ok(TreeNodeRecursion::Stop);
            }
        }

        Ok(TreeNodeRecursion::Continue)
    });

    result
}

/// Extracts equi-join keys from a subplan's `testexpr` for `Semi`/`Anti`/`LeftMark` joins.
/// Supports both single-column `OpExpr` (`outer = $param`) and composite
/// `BoolExpr(AND_EXPR)` (`outer1 = $p1 AND outer2 = $p2`).
unsafe fn extract_equi_keys_from_subplan(
    subplan: *mut pg_sys::SubPlan,
    inner_root: *mut pg_sys::PlannerInfo,
    current_node: &RelNode,
    inner_node: &RelNode,
) -> Vec<JoinKeyPair> {
    let testexpr = (*subplan).testexpr;
    if testexpr.is_null() {
        return Vec::new();
    }

    let mut op_nodes: Vec<*mut pg_sys::Node> = Vec::new();
    if (*testexpr).type_ == pg_sys::NodeTag::T_BoolExpr {
        let bexpr = testexpr as *mut pg_sys::BoolExpr;
        if (*bexpr).boolop != pg_sys::BoolExprType::AND_EXPR {
            return Vec::new();
        }
        let args = PgList::<pg_sys::Node>::from_pg((*bexpr).args);
        for arg in args.iter_ptr() {
            op_nodes.push(arg);
        }
    } else {
        op_nodes.push(testexpr);
    }

    let param_ids = read_int_list((*subplan).paramIds);
    let inner_output_vars = resolve_subplan_output_vars(inner_root);
    let current_sources = current_node.output_sources();
    let inner_sources = inner_node.output_sources();
    let mut equi_keys = Vec::with_capacity(op_nodes.len());

    for op_node in op_nodes {
        let Some(opexpr) = nodecast!(OpExpr, strip_wrappers(op_node)) else {
            return Vec::new();
        };
        let args = PgList::<pg_sys::Node>::from_pg((*opexpr).args);
        if args.len() != 2 {
            return Vec::new();
        }
        let (Some(arg0), Some(arg1)) = (args.get_ptr(0), args.get_ptr(1)) else {
            return Vec::new();
        };
        if op_node.has_unsupported_collation() || lookup_operator((*opexpr).opno) != Some("=") {
            return Vec::new();
        }

        let stripped_arg0 = strip_wrappers(arg0);
        let stripped_arg1 = strip_wrappers(arg1);
        let var_and_param = if let Some(param) = nodecast!(Param, stripped_arg1) {
            nodecast!(Var, stripped_arg0).map(|v| (v, param))
        } else if let Some(param) = nodecast!(Param, stripped_arg0) {
            nodecast!(Var, stripped_arg1).map(|v| (v, param))
        } else {
            None
        };
        let Some((var_node, param_node)) = var_and_param else {
            return Vec::new();
        };

        let varno = (*var_node).varno as pg_sys::Index;
        let attno = (*var_node).varattno;
        let Some((outer_rti, outer_attno, outer_root_id)) =
            find_source_for_var(&current_sources, varno, attno)
        else {
            return Vec::new();
        };

        let output_idx = if param_ids.is_empty() {
            0
        } else {
            let Some(pos) = param_ids.iter().position(|&id| id == (*param_node).paramid) else {
                return Vec::new();
            };
            pos
        };
        let Some(&(inner_varno, inner_var_attno)) = inner_output_vars.get(output_idx) else {
            return Vec::new();
        };
        let Some((inner_rti, inner_attno, inner_root_id)) =
            find_source_for_var(&inner_sources, inner_varno, inner_var_attno)
        else {
            return Vec::new();
        };

        let type_oid = (*var_node).vartype;
        let (typlen, typbyval) = get_type_info(type_oid);
        let same_type_oid = (type_oid == (*param_node).paramtype).then_some(type_oid);

        equi_keys.push(JoinKeyPair {
            outer_rti,
            outer_attno,
            outer_root_id,
            inner_rti,
            inner_attno,
            inner_root_id,
            same_type_oid,
            typlen,
            typbyval,
        });
    }

    equi_keys
}

/// Resolve every non-resjunk base-table Var exported by an IN/NOT IN subquery's targetlist,
/// in targetlist order (matching `SubPlan.paramIds`).
fn resolve_subplan_output_vars(
    inner_root: *mut pg_sys::PlannerInfo,
) -> Vec<(pg_sys::Index, pg_sys::AttrNumber)> {
    if inner_root.is_null() || unsafe { (*inner_root).parse.is_null() } {
        return Vec::new();
    }
    let inner_root = unsafe { &*inner_root };
    let parse = unsafe { &*inner_root.parse };

    let targetlist = unsafe { PgList::<pg_sys::TargetEntry>::from_pg(parse.targetList) };
    let mut vars = Vec::new();
    for te in targetlist.iter_ptr() {
        let te = unsafe { &*te };
        if te.resjunk {
            continue;
        }
        let expr = strip_wrappers(te.expr.cast());
        let Some(var) = (unsafe { nodecast!(Var, expr) }) else {
            return Vec::new();
        };
        let var = unsafe { &*var };
        vars.push((var.varno as pg_sys::Index, var.varattno));
    }
    vars
}

/// Collect all outer RTIs referenced outside the `RelNode::Filter` predicate itself
/// (target list, ORDER BY / GROUP BY / DISTINCT expressions in `parse.targetList`,
/// `processed_tlist`, `havingQual`, `multi_table_clauses`, and lateral unnests).
///
/// Any relation in this set cannot have its columns pruned by `LeftMark` lowering.
pub(crate) unsafe fn collect_external_referenced_rtis(
    root: *mut pg_sys::PlannerInfo,
    multi_table_clauses: &[*mut pg_sys::Expr],
    plan: &RelNode,
) -> crate::api::HashSet<pg_sys::Index> {
    let mut rtis = crate::api::HashSet::default();
    if !root.is_null() {
        if !(*root).processed_tlist.is_null() {
            rtis.extend(
                (*root)
                    .processed_tlist
                    .cast::<pg_sys::Node>()
                    .collect_rtis(),
            );
            collect_score_func_rtis((*root).processed_tlist.cast(), &mut rtis);
        }
        let parse = (*root).parse;
        if !parse.is_null() {
            if !(*parse).targetList.is_null() {
                rtis.extend((*parse).targetList.cast::<pg_sys::Node>().collect_rtis());
                collect_score_func_rtis((*parse).targetList.cast(), &mut rtis);
            }
            if !(*parse).havingQual.is_null() {
                rtis.extend((*parse).havingQual.cast::<pg_sys::Node>().collect_rtis());
                collect_score_func_rtis((*parse).havingQual.cast(), &mut rtis);
            }
        }
    }
    for &clause in multi_table_clauses {
        if !clause.is_null() {
            rtis.extend(clause.cast::<pg_sys::Node>().collect_rtis());
        }
    }
    for u in plan.lateral_unnests() {
        rtis.insert(u.source_rti.0);
        rtis.insert(u.function_rti.0);
    }
    rtis
}

unsafe fn collect_score_func_rtis(
    node: *mut pg_sys::Node,
    out: &mut crate::api::HashSet<pg_sys::Index>,
) {
    let funcoids = score_funcoids();
    node.walk(|n| {
        if let Some(funcexpr) = nodecast!(FuncExpr, n)
            && funcoids.contains(&(*funcexpr).funcid)
        {
            let args = PgList::<pg_sys::Node>::from_pg((*funcexpr).args);
            if args.len() == 1
                && let Some(var) = nodecast!(Var, strip_wrappers(args.get_ptr(0).unwrap()))
            {
                out.insert((*var).varno as pg_sys::Index);
            }
        }
        WalkControl::Continue
    });
}

/// Lower unprojected unique-key `LEFT JOIN` (and canonicalized `RIGHT JOIN`) nodes
/// whose nullable side only participates in positive single-table search arm(s) of
/// a top-level `OR` filter into `LeftMark` joins with the search arm pushed into
/// the right scan (`ScanMode::Standard`).
///
/// Supports N-table chains (e.g. `(j LEFT JOIN c) LEFT JOIN o` with
/// `WHERE j @@@ q_j OR c @@@ q_c OR o @@@ q_o`).
///
/// Safety invariants verified per candidate join `J` with nullable leaf `c`:
/// 1. `c` is a single base `RelNode::Scan` with a ParadeDB index.
/// 2. `c` is NOT in `external_referenced_rtis` (not projected, ordered, grouped,
///    aggregated, or referenced in `multi_table_clauses` / lateral unnests).
/// 3. `c`'s RTI is NOT referenced by any other join's `equi_keys` or `filter`
///    anywhere in `plan`, nor by any inner `RelNode::Filter`.
/// 4. `J` has non-empty `equi_keys`, and `c`'s ParadeDB index proves uniqueness
///    across a subset of `c`'s equi-key attributes via a valid, immediate,
///    non-partial unique index on raw-sortable, non-multi-valued fast fields
///    (guaranteeing at most one match per preserved row, so `LeftMark` cannot
///    alter row multiplicity).
/// 5. In the top-level `RelNode::Filter`, `c` appears ONLY as direct positive
///    `SingleTablePredicate` arm(s) of a single `JoinLevelExpr::Or` conjunct
///    that also has at least one arm not referencing `c`.
pub(crate) fn lower_left_joins_to_mark(
    plan: &mut RelNode,
    external_referenced_rtis: &crate::api::HashSet<pg_sys::Index>,
) {
    let RelNode::Filter(top_filter) = plan else {
        return;
    };

    let mut next_mark_idx = count_mark_joins(&top_filter.input);
    let mut swapped_any = false;

    // Split top-level predicate into conjuncts so we can inspect/rewrite each OR conjunct.
    let mut conjuncts: Vec<JoinLevelExpr> =
        match std::mem::replace(&mut top_filter.predicate, JoinLevelExpr::And(Vec::new())) {
            JoinLevelExpr::And(cs) => cs,
            single => vec![single],
        };

    // Walk preserved join spine beneath `top_filter.input` and lower every eligible
    // LEFT/RIGHT join leaf we encounter.
    lower_left_joins_recursive(
        &mut top_filter.input,
        &mut conjuncts,
        external_referenced_rtis,
        &mut next_mark_idx,
        &mut swapped_any,
        &mut crate::api::HashSet::default(),
    );

    top_filter.predicate = if conjuncts.len() == 1 {
        conjuncts.pop().unwrap()
    } else {
        JoinLevelExpr::And(conjuncts)
    };

    if swapped_any {
        plan.assign_plan_positions();
    }
}

fn lower_left_joins_recursive(
    node: &mut RelNode,
    conjuncts: &mut [JoinLevelExpr],
    external_referenced_rtis: &crate::api::HashSet<pg_sys::Index>,
    next_mark_idx: &mut usize,
    swapped_any: &mut bool,
    ancestor_referenced_rtis: &mut crate::api::HashSet<pg_sys::Index>,
) {
    let RelNode::Join(join) = node else {
        return;
    };

    // Collect RTIs referenced by THIS join's equi_keys and filter before recursing
    // into its children, so children know if an enclosing join depends on them
    // (e.g. `c.org_id = o.id` prevents lowering `c` while still allowing `o`).
    let mut child_ancestor_rtis = ancestor_referenced_rtis.clone();
    for k in &join.equi_keys {
        child_ancestor_rtis.insert(k.outer_rti);
        child_ancestor_rtis.insert(k.inner_rti);
    }
    if let Some(filter) = &join.filter {
        let mut vars = Vec::new();
        filter.collect_input_vars(&mut vars);
        for (rti, _, _) in vars {
            child_ancestor_rtis.insert(rti);
        }
    }

    // First try to lower THIS join if it is Left (right leaf) or Right (left leaf).
    let lowered_this = match join.join_type {
        JoinType::Left => try_lower_single_join_to_mark(
            join,
            false,
            conjuncts,
            external_referenced_rtis,
            ancestor_referenced_rtis,
            next_mark_idx,
        ),
        JoinType::Right => {
            let lowered = try_lower_single_join_to_mark(
                join,
                true,
                conjuncts,
                external_referenced_rtis,
                ancestor_referenced_rtis,
                next_mark_idx,
            );
            if lowered {
                *swapped_any = true;
            }
            lowered
        }
        _ => false,
    };

    // Recurse into preserved child(ren). Note: if this join was just lowered from
    // `Right` -> `LeftMark`, its preserved child is now `join.left`.
    if lowered_this {
        lower_left_joins_recursive(
            &mut join.left,
            conjuncts,
            external_referenced_rtis,
            next_mark_idx,
            swapped_any,
            &mut child_ancestor_rtis,
        );
        return;
    }

    match join.join_type {
        JoinType::Inner => {
            lower_left_joins_recursive(
                &mut join.left,
                conjuncts,
                external_referenced_rtis,
                next_mark_idx,
                swapped_any,
                &mut child_ancestor_rtis,
            );
            lower_left_joins_recursive(
                &mut join.right,
                conjuncts,
                external_referenced_rtis,
                next_mark_idx,
                swapped_any,
                &mut child_ancestor_rtis,
            );
        }
        JoinType::Left | JoinType::LeftMark | JoinType::Semi | JoinType::Anti { .. } => {
            lower_left_joins_recursive(
                &mut join.left,
                conjuncts,
                external_referenced_rtis,
                next_mark_idx,
                swapped_any,
                &mut child_ancestor_rtis,
            );
        }
        JoinType::Right | JoinType::RightMark | JoinType::RightSemi | JoinType::RightAnti => {
            lower_left_joins_recursive(
                &mut join.right,
                conjuncts,
                external_referenced_rtis,
                next_mark_idx,
                swapped_any,
                &mut child_ancestor_rtis,
            );
        }
        JoinType::Full | JoinType::UniqueOuter | JoinType::UniqueInner => {}
    }
}

fn try_lower_single_join_to_mark(
    join: &mut JoinNode,
    is_right_join: bool,
    conjuncts: &mut [JoinLevelExpr],
    external_referenced_rtis: &crate::api::HashSet<pg_sys::Index>,
    ancestor_referenced_rtis: &crate::api::HashSet<pg_sys::Index>,
    next_mark_idx: &mut usize,
) -> bool {
    if join.equi_keys.is_empty() {
        return false;
    }

    let (nullable_child, preserved_child) = if is_right_join {
        (&join.left, &join.right)
    } else {
        (&join.right, &join.left)
    };
    let RelNode::Scan(candidate_scan) = nullable_child else {
        return false;
    };
    let c_rti = candidate_scan.scan_info.heap_rti;
    let c_pos = candidate_scan.plan_position;
    let c_indexrelid = candidate_scan.scan_info.indexrelid;

    if c_indexrelid == pg_sys::InvalidOid
        || external_referenced_rtis.contains(&c_rti)
        || ancestor_referenced_rtis.contains(&c_rti)
        || preserved_child.contains_rti(c_rti)
    {
        return false;
    }

    // Collect `c`'s equi-key attnos and verify unique-key coverage on `c`.
    let mut c_key_attnos = Vec::with_capacity(join.equi_keys.len());
    for k in &join.equi_keys {
        if let Some(((_, left_att), (_, right_att))) = k.resolve_against(&join.left, &join.right) {
            c_key_attnos.push(if is_right_join { left_att } else { right_att });
        } else {
            return false;
        }
    }
    let index_rel = PgSearchRelation::open(c_indexrelid);
    if !index_rel.has_unique_index_for_attnos(&c_key_attnos) {
        return false;
    }

    // Find the unique OR conjunct where `c` appears ONLY as direct positive
    // `SingleTablePredicate` arm(s), with at least one other arm not referencing `c`,
    // and verify no other conjunct references `c`.
    let mut target_conjunct_idx: Option<usize> = None;
    for (idx, conjunct) in conjuncts.iter().enumerate() {
        if !expr_references_source(conjunct, c_pos, c_rti) {
            continue;
        }
        if target_conjunct_idx.is_some() {
            return false;
        }
        let JoinLevelExpr::Or(arms) = conjunct else {
            return false;
        };
        let mut c_arm_count = 0usize;
        let mut other_arm_count = 0usize;
        for arm in arms {
            match arm {
                JoinLevelExpr::SingleTablePredicate { plan_position, .. }
                    if *plan_position == c_pos =>
                {
                    c_arm_count += 1;
                }
                _ if expr_references_source(arm, c_pos, c_rti) => {
                    return false;
                }
                _ => {
                    other_arm_count += 1;
                }
            }
        }
        if c_arm_count == 0 || other_arm_count == 0 {
            return false;
        }
        target_conjunct_idx = Some(idx);
    }

    let Some(target_idx) = target_conjunct_idx else {
        return false;
    };

    // Extract `c`'s search query arms and replace them with a single `MarkColumn`.
    let mark_name = format!("__mark_{}", *next_mark_idx);
    *next_mark_idx += 1;

    let mut extracted_queries: Vec<SearchQueryInput> = Vec::new();
    let JoinLevelExpr::Or(arms) = &mut conjuncts[target_idx] else {
        unreachable!();
    };
    let mut new_arms = Vec::with_capacity(arms.len());
    let mut inserted_mark = false;
    for arm in std::mem::take(arms) {
        match arm {
            JoinLevelExpr::SingleTablePredicate {
                plan_position,
                predicate,
            } if plan_position == c_pos => {
                extracted_queries.push((*predicate.query).clone());
                if !inserted_mark {
                    new_arms.push(JoinLevelExpr::MarkColumn {
                        name: mark_name.clone(),
                    });
                    inserted_mark = true;
                }
            }
            other => new_arms.push(other),
        }
    }
    *arms = new_arms;

    let pushed_query = if extracted_queries.len() == 1 {
        extracted_queries.pop().unwrap()
    } else {
        SearchQueryInput::Boolean {
            must: Vec::new(),
            should: extracted_queries,
            must_not: Vec::new(),
            minimum_should_match: Some(1),
        }
    };

    if is_right_join {
        std::mem::swap(&mut join.left, &mut join.right);
        for key in &mut join.equi_keys {
            key.swap_sides();
        }
    }
    join.join_type = JoinType::LeftMark;
    join.mark_column = Some(mark_name);

    let RelNode::Scan(c_scan) = &mut join.right else {
        unreachable!();
    };
    let combined_query = match c_scan.scan_info.mode.query().as_ref() {
        SearchQueryInput::All => pushed_query,
        existing => SearchQueryInput::Boolean {
            must: vec![existing.clone(), pushed_query],
            should: Vec::new(),
            must_not: Vec::new(),
            minimum_should_match: None,
        },
    };
    c_scan.scan_info.mode = crate::scan::ScanMode::standard(Arc::new(combined_query));
    c_scan.scan_info.has_search_predicate = true;
    c_scan.reestimate_query_rows();

    true
}

fn expr_references_source(expr: &JoinLevelExpr, plan_position: usize, rti: pg_sys::Index) -> bool {
    match expr {
        JoinLevelExpr::SingleTablePredicate {
            plan_position: pos, ..
        } => *pos == plan_position,
        JoinLevelExpr::MarkOrNull {
            null_test_varno, ..
        } => *null_test_varno == rti,
        JoinLevelExpr::PgExpression { input_vars, .. } => input_vars.iter().any(|v| v.rti == rti),
        JoinLevelExpr::And(children) | JoinLevelExpr::Or(children) => children
            .iter()
            .any(|c| expr_references_source(c, plan_position, rti)),
        JoinLevelExpr::Not(inner) => expr_references_source(inner, plan_position, rti),
        JoinLevelExpr::MultiTablePredicate { .. } | JoinLevelExpr::MarkColumn { .. } => false,
    }
}

/// Parses a given list of `RestrictInfo` nodes to extract equi-join conditions and other join filters.
/// Iterates over the given restrict list and groups conditions according to whether they are
/// standard join keys or general functional predicates.
unsafe fn extract_join_conditions_from_list(
    root: *mut pg_sys::PlannerInfo,
    restrictlist: *mut pg_sys::List,
    sources: &[&JoinSource],
) -> JoinConditions {
    let mut result = JoinConditions {
        equi_keys: Vec::new(),
        other_conditions: Vec::new(),
        has_search_predicate: false,
    };

    let valid_rtis: Vec<pg_sys::Index> = sources.iter().map(|s| s.scan_info.heap_rti).collect();
    let list = PgList::<pg_sys::RestrictInfo>::from_pg(restrictlist);
    for ri in list.iter_ptr() {
        let clause = (*ri).clause;
        if clause.is_null() {
            continue;
        }

        let relids = if !(*ri).required_relids.is_null() {
            (*ri).required_relids
        } else {
            (*ri).clause_relids
        };

        if !relids.is_null() {
            let mut all_in_valid_rtis = true;
            for rti in bms_iter(relids) {
                if valid_rtis.contains(&rti) {
                    continue;
                }
                let rte = get_rte(
                    (*root).simple_rel_array_size as usize,
                    (*root).simple_rte_array,
                    rti,
                );
                if let Some(rte_ptr) = rte {
                    let rtekind = (*rte_ptr).rtekind;
                    if rtekind == pg_sys::RTEKind::RTE_JOIN {
                        continue;
                    }
                    if let Some(unnest_info) =
                        crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest_from_rte(
                            root, FunctionRti(rti), rte_ptr,
                        )
                        && sources.iter().any(|s| s.contains_rti(unnest_info.source_rti.0))
                    {
                        continue;
                    }
                }
                all_in_valid_rtis = false;
                break;
            }
            if !all_in_valid_rtis {
                continue;
            }
        }

        let has_search_op = expr_contains_search_predicate(clause.cast());
        if has_search_op {
            result.has_search_predicate = true;
        }

        let mut is_equi_join = false;
        let equi_pair = if (*clause).type_ == pg_sys::NodeTag::T_OpExpr {
            build::try_extract_equi_key(clause.cast(), &valid_rtis, PlannerRootId::from(root))
        } else {
            None
        };
        if let Some(jk) = equi_pair {
            result.equi_keys.push(jk);
            is_equi_join = true;
        }

        if !is_equi_join {
            result.other_conditions.push(ri);
        }
    }

    build::prune_redundant_const_equi_keys(root, &mut result.equi_keys);

    result
}

/// Attempts to map a PostgreSQL variable reference (RTI and attribute number) to its origin
/// among a list of collected base `JoinSource` candidates.
fn find_source_for_var(
    sources: &[&JoinSource],
    varno: pg_sys::Index,
    attno: pg_sys::AttrNumber,
) -> Option<(pg_sys::Index, pg_sys::AttrNumber, PlannerRootId)> {
    for source in sources {
        if let Some(mapped_attno) = source.map_var(varno, attno) {
            return Some((varno, mapped_attno, source.root_id()));
        }
    }
    None
}

/// Collect all required fields for execution.
///
/// This iterates over various parts of the query plan to ensure that all necessary
/// columns are available during execution:
/// 1. CTID: Always required for fetching results.
/// 2. Join Keys: Required for the join condition.
/// 3. Filters: Columns used in join-level filters (custom_exprs).
/// 4. Order By: Columns used for sorting.
pub(super) unsafe fn collect_required_fields(
    join_clause: &mut JoinCSClause,
    output_columns: &[OutputColumnInfo],
    custom_exprs: *mut pg_sys::List,
) {
    // Resolve each equi-join key against the join node that owns it so we
    // bind to the correct `JoinSource` by `plan_position`. A flat
    // `(rti, attno)` scan can pick the wrong source when a SubPlan's inner
    // relation shares an RTI value with an outer relation (inner queries
    // have their own RTI numbering space), forcing us to over-project.
    let join_key_projections = join_clause.plan.join_key_projections();
    let lateral_unnests: Vec<_> = join_clause
        .plan
        .lateral_unnests()
        .into_iter()
        .cloned()
        .collect();
    let mut plan_sources = join_clause.plan.sources_mut();
    let plan_source_contexts: Vec<_> = plan_sources.iter().map(|s| s.to_source_context()).collect();

    for source in &mut plan_sources {
        ensure_ctid(source);
    }

    for unnest in &lateral_unnests {
        for source in &mut plan_sources {
            if source.contains_rti(unnest.source_rti.0) {
                ensure_array_field(source, unnest.source_attno, &unnest.field_name);
            }
        }
    }

    if plan_sources.len() >= 2 {
        for (plan_position, attno) in &join_key_projections {
            if let Some(source) = plan_sources
                .iter_mut()
                .find(|s| s.plan_position == *plan_position)
            {
                ensure_field(source, *attno);
            }
        }
    }

    let expr_list = PgList::<pg_sys::Node>::from_pg(custom_exprs);
    for expr_node in expr_list.iter_ptr() {
        let vars = expr_node.collect_var_refs(true);
        for var in vars {
            if var.rti == pg_sys::INDEX_VAR as pg_sys::Index {
                let idx = (var.attno - 1) as usize;
                if let Some(OutputColumnInfo::Var {
                    rti,
                    original_attno,
                    ..
                }) = output_columns.get(idx)
                    && *original_attno > 0
                {
                    ensure_column_in_all_sources(&mut plan_sources, *rti, *original_attno);
                }
            } else {
                ensure_column_in_all_sources(&mut plan_sources, var.rti, var.attno);
            }
        }
    }

    for info in &join_clause.order_by {
        let feature = match &info.feature {
            OrderByFeature::NullTest { inner, .. } => inner.as_ref(),
            other => other,
        };
        match feature {
            OrderByFeature::ScoreSum { rtis, .. } => {
                for rti in rtis {
                    if let Some(source) = plan_sources
                        .iter_mut()
                        .find(|s| s.scan_info.heap_rti == *rti)
                    {
                        ensure_score_bubbling(source);
                    }
                }
            }
            OrderByFeature::Score { rti } => {
                if let Some(source) = plan_sources
                    .iter_mut()
                    .find(|s| s.scan_info.heap_rti == *rti)
                {
                    ensure_score_bubbling(source);
                }
            }
            OrderByFeature::VectorDistance { rti, .. } => {
                if let Some(source) = plan_sources
                    .iter_mut()
                    .find(|s| s.scan_info.heap_rti == *rti)
                {
                    source
                        .scan_info
                        .add_field(0, WhichFastField::vector_score());
                    source.scan_info.vector_order_by = Some(info.clone());
                }
            }
            OrderByFeature::Var { rti, attno, .. } => {
                ensure_column_in_all_sources(&mut plan_sources, *rti, *attno);
            }
            OrderByFeature::Field {
                name: name_wrapper,
                rti,
            } => {
                let name = name_wrapper.as_ref();
                if let Some((alias, col_name)) = name.split_once('.') {
                    let raw_col_name = col_name.trim_matches('"');
                    for (source, context) in
                        plan_sources.iter_mut().zip(plan_source_contexts.iter())
                    {
                        if context.alias.as_deref() == Some(alias) {
                            if let Some(attno) = context.get_attno_by_name(raw_col_name) {
                                ensure_field(source, attno);
                            }
                            break;
                        }
                    }
                } else {
                    // Unqualified field name (e.g. from indexed expression) — use RTI
                    // to find the correct source and ensure the column is projected.
                    for (source, context) in
                        plan_sources.iter_mut().zip(plan_source_contexts.iter())
                    {
                        if context.heap_rti == *rti {
                            // Try as a regular column first, then fall back to
                            // expression-indexed field.  The column `name` may
                            // exist in the table but only be indexed via an
                            // expression (e.g. upper(name)), in which case
                            // ensure_field (via resolve_fast_field) won't find it.
                            let added = context
                                .get_attno_by_name(name)
                                .and_then(|attno| {
                                    try_ensure_field(source, attno)?;
                                    // try_ensure_field only checks that SOME field
                                    // claims the attno; it doesn't check the field's
                                    // name. When a column is indexed twice — once
                                    // aliased (e.g. "company_name_words") and once
                                    // as an expression (e.g. "company_name" via a
                                    // typmod cast) — the aliased entry can claim the
                                    // attno first under a different name. Only treat
                                    // the field as "added" if the registered name
                                    // matches what the ORDER BY asked for; otherwise
                                    // fall through to ensure_expression_field which
                                    // registers the field under a synthetic attno
                                    // with the correct name (#4850).
                                    source
                                        .scan_info
                                        .fields
                                        .iter()
                                        .any(|f| f.attno == attno && f.field.name() == name)
                                        .then_some(())
                                })
                                .is_some();
                            if !added && let Err(e) = ensure_expression_field(source, name) {
                                pgrx::warning!(
                                    "JoinScan: failed to project expression field '{name}': {e}"
                                );
                            }
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Ensure columns required by target list expressions and DISTINCT projections are
    // included in the scan schema. Plain columns for non-DISTINCT queries are omitted so
    // that they remain deferred to PostgreSQL heap fetch via CTID.
    if let Some(projections) = &join_clause.output_projection {
        for proj in projections {
            match proj {
                super::build::ChildProjection::Expression { input_vars, .. } => {
                    for var_info in input_vars {
                        ensure_column_in_all_sources(
                            &mut plan_sources,
                            var_info.rti,
                            var_info.attno,
                        );
                    }
                }
                super::build::ChildProjection::IndexedExpression { rti, field_name } => {
                    for (source, context) in
                        plan_sources.iter_mut().zip(plan_source_contexts.iter())
                    {
                        if source.contains_rti(*rti) {
                            if source
                                .scan_info
                                .fields
                                .iter()
                                .any(|f| f.field.name() == field_name.as_str())
                            {
                                break;
                            }
                            let added = context
                                .get_attno_by_name(field_name)
                                .and_then(|attno| {
                                    try_ensure_field(source, attno)?;
                                    source
                                        .scan_info
                                        .fields
                                        .iter()
                                        .any(|f| {
                                            f.attno == attno
                                                && f.field.name() == field_name.as_str()
                                        })
                                        .then_some(())
                                })
                                .is_some();
                            if !added && let Err(e) = ensure_expression_field(source, field_name) {
                                pgrx::warning!(
                                    "JoinScan: failed to project expression field '{field_name}': {e}"
                                );
                            }
                            break;
                        }
                    }
                }
                super::build::ChildProjection::Column { rti, attno }
                    if join_clause.has_distinct =>
                {
                    // Ensure plain columns in DISTINCT projections are present in the scan schema
                    // even if omitted from `order_by` (e.g. when columns are equated in WHERE/JOIN
                    // and merged into a single EquivalenceClass, or when constant-filtered).
                    ensure_column_in_all_sources(&mut plan_sources, *rti, *attno);
                }
                _ => {}
            }
        }
    }

    // Window aggregate argument columns must be fetched as fast fields for
    // the window step — whether the aggregate is projected directly
    // (ChildProjection::WindowAgg) or embedded in an expression, where its
    // sentinel input never appears in the projection's `input_vars`.
    for window_agg in join_clause.window_aggs.iter() {
        match &window_agg.agg_def {
            WindowAggDef::Sql(sql) => {
                if let Some(ci) = sql.col_info() {
                    ensure_column_in_all_sources(&mut plan_sources, ci.rti, ci.attno);
                }
            }
            // `pdb.agg()` names index fields, which can be aliases of a column
            // or JSON sub-fields, so they register by name, as in the
            // aggregate scan.
            WindowAggDef::PdbAgg(request) => {
                for field in request.fields() {
                    let Some(source) = plan_sources
                        .iter_mut()
                        .find(|s| s.plan_position == field.plan_position)
                    else {
                        continue;
                    };
                    let context = source.to_source_context();
                    match context
                        .resolve_fast_field(ResTarget::Field(&field.field_name), Access::Any)
                    {
                        Some(resolved) => source
                            .scan_info
                            .add_field_by_name(field.attno, resolved.field),
                        None => pgrx::warning!(
                            "JoinScan: pdb.agg field '{}' is not columnar",
                            field.field_name
                        ),
                    }
                }
            }
        }
        if let Some(filter) = &window_agg.filter {
            for column_ref in filter.collect_column_refs() {
                ensure_column_in_all_sources(&mut plan_sources, column_ref.rti, column_ref.attno);
            }
        }
    }
}

/// Ensures that a specific attribute from a relation is included in the output fields for a given `JoinSource`.
unsafe fn ensure_column(source: &mut JoinSource, rti: pg_sys::Index, attno: pg_sys::AttrNumber) {
    if source.contains_rti(rti) && source.has_attno(attno) {
        ensure_field(source, attno);
    }
}

/// Broadcast [`ensure_column`] across every source in the plan. Each source
/// only acts on the call when its `contains_rti(rti)` is true, so this is the
/// idiomatic way to "make sure this `(rti, attno)` reference can be resolved
/// regardless of which source actually owns it" in `collect_required_fields`.
unsafe fn ensure_column_in_all_sources(
    sources: &mut [&mut JoinSource],
    rti: pg_sys::Index,
    attno: pg_sys::AttrNumber,
) {
    for source in sources {
        ensure_column(source, rti, attno);
    }
}

/// Automatically registers the internal `ctid` (tuple identifier) column to the required fields list.
/// Used during join evaluations and late materialization to retrieve heap tuples.
unsafe fn ensure_ctid(source: &mut JoinSource) {
    source.scan_info.add_field(
        pg_sys::SelfItemPointerAttributeNumber as pg_sys::AttrNumber,
        WhichFastField::Ctid,
    );
}

/// Appends a specific attribute number to the list of output fields for a `JoinSource` if not already present.
/// Emits a warning if a positive attno cannot be resolved as a fast field.
unsafe fn ensure_field(side: &mut JoinSource, attno: pg_sys::AttrNumber) {
    if attno <= 0 {
        return;
    }
    if try_ensure_field(side, attno).is_none() {
        pgrx::warning!(
            "JoinScan: could not resolve a columnar field for attno {} on relation {}",
            attno,
            side.scan_info.heaprelid
        );
    }
}

/// Like `ensure_field`, but returns `Some(())` on success or `None` on failure
/// without printing a warning. Used when probing whether an attribute has a fast field
/// before falling back to an indexed expression.
unsafe fn try_ensure_field(side: &mut JoinSource, attno: pg_sys::AttrNumber) -> Option<()> {
    if side.scan_info.fields.iter().any(|f| f.attno == attno) {
        return Some(());
    }
    let context = side.to_source_context();
    let resolved = context.resolve_fast_field(ResTarget::Attno(attno), Access::Scalar)?;
    side.scan_info.add_field(attno, resolved.field);
    Some(())
}

/// Ensures that an array fast field for a lateral unnest is projected from a `JoinSource`.
unsafe fn ensure_array_field(side: &mut JoinSource, attno: pg_sys::AttrNumber, field_name: &str) {
    if side.scan_info.fields.iter().any(|f| f.attno == attno) {
        return;
    }
    let context = side.to_source_context();
    if let Some(resolved) = context.resolve_fast_field(ResTarget::Field(field_name), Access::Any) {
        side.scan_info.add_field(attno, resolved.field);
    }
}

/// Ensures an expression-indexed fast field is projected from a `JoinSource`.
///
/// Unlike `ensure_field` (which resolves plain columns via attno), this function
/// looks up a search field by name in the ParadeDB index schema and adds the
/// corresponding `WhichFastField` directly.  Used for ORDER BY on indexed
/// expressions like `upper(name)`, where the Tantivy field has no matching
/// PostgreSQL column attno.
unsafe fn ensure_expression_field(source: &mut JoinSource, field_name: &str) -> Result<(), String> {
    let context = source.to_source_context();
    let resolved = context
        .resolve_fast_field(ResTarget::Field(field_name), Access::Any)
        .ok_or(format!("Failed to resolve field {field_name}"))?;

    // TODO: Why is this done, and can we make it guaranteed to not collide with system cols?
    let synthetic_attno = -(source.scan_info.fields.len() as pg_sys::AttrNumber + 1);
    source
        .scan_info
        .add_field_by_name(synthetic_attno, resolved.field);
    Ok(())
}

fn collect_source_rtis(sources: &[SourceContext]) -> Vec<pg_sys::Index> {
    sources.iter().map(|s| s.heap_rti).collect()
}

/// Returns true if no equivalence class member for this pathkey references any
/// relation in `output_rtis`. Such pathkeys are "outer-only" w.r.t. this join
/// subtree — the parent plan owns sorting on those keys.
unsafe fn pathkey_is_outer_only(
    equivclass: &pg_sys::EquivalenceClass,
    output_rtis: &[pg_sys::Index],
) -> bool {
    let members = PgList::<pg_sys::EquivalenceMember>::from_pg(equivclass.ec_members);
    for member in members.iter_ptr() {
        let check_expr = strip_wrappers((*member).em_expr.cast());

        if let Some(var) = nodecast!(Var, check_expr) {
            if output_rtis.contains(&((*var).varno as pg_sys::Index)) {
                return false;
            }
        } else {
            let var_list = pg_sys::pull_var_clause(check_expr, PVC_RECURSE_ALL);
            let vars = PgList::<pg_sys::Var>::from_pg(var_list);
            for var_ptr in vars.iter_ptr() {
                if output_rtis.contains(&((*var_ptr).varno as pg_sys::Index)) {
                    return false;
                }
            }
        }
    }
    true
}
/// Returns true if the expression is an `OVER ()` window function, or an expression containing such a
/// function and constants only, meaning it will not affect the sort order of the result.
///
/// NOTE: We don't check the OVER () clause because any window func with a non-bare OVER () is
/// rejected at an earlier point
fn expr_is_window_constant(expr: *mut pg_sys::Node) -> bool {
    if expr.is_null() {
        return false;
    }
    if !expr.contains_window_func() {
        return false;
    }

    unsafe {
        // window functions come back whole, un-recursed, so any vars in this list sit outside
        // of the window function
        let nodes = PgList::<pg_sys::Node>::from_pg(pg_sys::pull_var_clause(
            expr,
            (pg_sys::PVC_INCLUDE_WINDOWFUNCS
                | pg_sys::PVC_RECURSE_AGGREGATES
                | pg_sys::PVC_RECURSE_PLACEHOLDERS) as i32,
        ));
        nodes
            .iter_ptr()
            .all(|n| (*n).type_ != pg_sys::NodeTag::T_Var)
    }
}

/// Returns true if every member is an `OVER ()` window function, or an expression containing such a
/// function and constants only, meaning it will not affect the sort order of the result
fn pathkey_is_window_constant(equivclass: &pg_sys::EquivalenceClass) -> bool {
    let members = unsafe { PgList::<pg_sys::EquivalenceMember>::from_pg(equivclass.ec_members) };
    members.iter_ptr().all(|member| {
        let member = unsafe { &*member };
        let check_expr = strip_wrappers(member.em_expr.cast());
        expr_is_window_constant(check_expr)
    })
}

/// Check if all ORDER BY columns are fast fields.
///
/// For JoinScan to be proposed, all columns used in ORDER BY must be fast fields
/// in their respective ParadeDB indexes (or be paradedb.score() which is handled separately).
/// Validate whether all ORDER BY clauses can be handled by JoinScan.
///
/// Pathkeys that reference only relations outside this join subtree ("outer-only"),
/// are skipped — the parent plan is responsible for sorting on those keys.
///
/// Pathkeys that don't affect sorting (mainly the output of global window functions) are skipped
///
/// Returns `Ok(())` if:
/// - No ORDER BY clause exists
/// - All relevant ORDER BY columns are fast fields, score functions, or valid distinct expressions
/// - All relevant ORDER BY columns have a byte-ordered (C-like) collation
///
unsafe fn pathkey_is_asc(pathkey: *const pg_sys::PathKey) -> bool {
    #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
    {
        match (*pathkey).pk_strategy as u32 {
            pg_sys::BTLessStrategyNumber => true,
            pg_sys::BTGreaterStrategyNumber => false,
            _ => true,
        }
    }
    #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
    {
        match (*pathkey).pk_cmptype {
            pg_sys::CompareType::COMPARE_LT => true,
            pg_sys::CompareType::COMPARE_GT => false,
            _ => true,
        }
    }
}

/// The vector distance accepted as the first ORDER BY key: its relation, column and operator.
struct VectorOrder {
    rti: pg_sys::Index,
    column: FieldName,
    operator: VectorMetric,
}

impl VectorOrder {
    /// Declines the ORDER BY of this distance for `reason`.
    fn decline(&self, reason: VectorSortReason) -> JoinDeclineReason {
        JoinDeclineReason::VectorSort(VectorSortDecline {
            column: self.column.clone(),
            operator: self.operator,
            reason,
        })
    }

    /// Get the reason why a column of `rti` is not a valid tie-breaker, even if it is indexed.
    fn unsupported_tiebreaker(
        &self,
        rti: pg_sys::Index,
        is_null_test: bool,
    ) -> Option<JoinDeclineReason> {
        if is_null_test {
            return Some(JoinDeclineReason::new(
                "JoinScan not used: IS NULL / IS NOT NULL tie-breakers are not supported with vector distance ORDER BY",
            ));
        }
        (rti != self.rti).then(|| {
            JoinDeclineReason::new(
                "JoinScan not used: tie-breaker columns for vector distance ORDER BY must belong to the same table as the vector column",
            )
        })
    }
}

fn validate_vector_tiebreaker(
    vector_order: &VectorOrder,
    source: &SourceContext,
    field_name: &str,
    is_null_test: bool,
    pathkey_idx: usize,
) -> Result<(), JoinDeclineReason> {
    if let Some(decline) = vector_order.unsupported_tiebreaker(source.heap_rti, is_null_test) {
        return Err(decline);
    }
    let is_sortable = source
        .schema()
        .and_then(|s| s.search_field(field_name))
        .is_some_and(|sf| {
            sf.is_raw_sortable()
                && crate::postgres::customscan::orderby::sortable_at_position(
                    &sf.field_type(),
                    pathkey_idx,
                )
        });
    if !is_sortable {
        return Err(
            vector_order.decline(VectorSortReason::TiebreakerNotSortable {
                tiebreaker: Some(field_name.to_string()),
            }),
        );
    }
    Ok(())
}

/// Validates that all `ORDER BY` pathkeys can be evaluated by `JoinScan`.
pub(super) unsafe fn validate_order_by(
    root: *mut pg_sys::PlannerInfo,
    join_clause: &JoinCSClause,
) -> Result<(), JoinDeclineReason> {
    let pathkeys = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys);
    if pathkeys.is_empty() {
        return Ok(());
    }

    let plan = &join_clause.plan;
    let sources: Vec<_> = plan
        .sources()
        .into_iter()
        .map(|s| s.to_source_context())
        .collect();
    let has_limit = join_clause.limit_offset.is_some();
    let has_window_aggs = !join_clause.window_aggs.is_empty();
    let has_distinct = join_clause.has_distinct;
    let source_rtis = collect_source_rtis(&sources);
    // The vector distance first key, once one is accepted.
    let mut vector_order: Option<VectorOrder> = None;
    let mut relevant_pathkey_idx: usize = 0;

    'pathkey: for pathkey_ptr in pathkeys.iter_ptr() {
        let equivclass = &*(*pathkey_ptr).pk_eclass;

        // A volatile key has no Vars, so `pathkey_is_outer_only` would take it for an outer
        // relation's key and the sort would silently drop it.
        if equivclass.ec_has_volatile {
            return Err(JoinDeclineReason::new(
                "JoinScan not used: ORDER BY columns cannot contain volatile functions",
            ));
        }

        if pathkey_is_outer_only(equivclass, &source_rtis) || pathkey_is_window_constant(equivclass)
        {
            continue;
        }

        if let Some(vector_order) = &vector_order
            && relevant_pathkey_idx >= crate::index::reader::index::MAX_TOPK_FEATURES
        {
            return Err(vector_order.decline(VectorSortReason::TooManyKeys {
                max: crate::index::reader::index::MAX_TOPK_FEATURES,
            }));
        }

        let is_asc = pathkey_is_asc(pathkey_ptr);

        let members = PgList::<pg_sys::EquivalenceMember>::from_pg(equivclass.ec_members);
        // If a collation isn't "safe" (C-like), then we can't pushdown as Tantivy uses byte ordering
        let collation = equivclass.ec_collation;
        if !collation_supports(collation, CollationOperation::Ordering) {
            return Err(JoinDeclineReason::new(order_by_collation_text(
                "JoinScan not used: ORDER BY columns must have a byte-ordered (C-like) collation",
                join_clause.has_distinct,
            )));
        }

        let mut candidate_decline: Option<JoinDeclineReason> = None;

        for member in members.iter_ptr() {
            let raw_expr = (*member).em_expr;
            // Chain strip_wrappers (for PlaceHolderVar/RelabelType) then
            // strip_identity_wrappers (for identity OpExpr like `id + 0`).
            let mut expr = strip_identity_wrappers(strip_wrappers(raw_expr.cast()));

            // Unwrap NullTest to inspect the inner expression
            let is_null_test = if let Some(nt) = nodecast!(NullTest, expr) {
                expr = strip_identity_wrappers(strip_wrappers((*nt).arg.cast()));
                true
            } else {
                false
            };

            let is_score = extract_score_sum(expr.cast())
                .is_some_and(|(_, rtis)| rtis.iter().all(|rti| source_rtis.contains(rti)))
                || sources
                    .iter()
                    .any(|s| is_score_func_recursive(expr.cast(), s));
            if is_score {
                if let Some(vector_order) = &vector_order {
                    return Err(vector_order.decline(VectorSortReason::ScoreTiebreak));
                }
                relevant_pathkey_idx += 1;
                continue 'pathkey;
            }

            if let Some(var) = nodecast!(Var, expr) {
                let varno = (*var).varno as pg_sys::Index;
                let varattno = (*var).varattno;

                if let Some(unnest_info) =
                    crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                        root,
                        FunctionRti(varno),
                    )
                    && source_rtis.contains(&unnest_info.source_rti.0)
                {
                    if vector_order.is_some() {
                        candidate_decline = Some(JoinDeclineReason::new(
                            "JoinScan not used: lateral unnest columns cannot be used as tie-breakers with vector distance ORDER BY",
                        ));
                        continue;
                    }
                    relevant_pathkey_idx += 1;
                    continue 'pathkey;
                }

                if !source_rtis.contains(&varno) {
                    continue;
                }

                let mut is_fast = false;
                for source in &sources {
                    if source.heap_rti == varno {
                        if let Some(resolved) =
                            source.resolve_fast_field(ResTarget::Attno(varattno), Access::Scalar)
                        {
                            if let Some(vector_order) = &vector_order
                                && let Err(err) = validate_vector_tiebreaker(
                                    vector_order,
                                    source,
                                    &resolved.field.name(),
                                    is_null_test,
                                    relevant_pathkey_idx,
                                )
                            {
                                candidate_decline = Some(err);
                                break;
                            }
                            is_fast = true;
                            break;
                        }
                        candidate_decline = Some(match &vector_order {
                            // Indexing the column can't fix an unsupported tie-breaker, so
                            // check that first.
                            Some(vector_order) => vector_order
                                .unsupported_tiebreaker(varno, is_null_test)
                                .unwrap_or_else(|| {
                                    let name = source.get_attname(varattno);
                                    vector_order.decline(VectorSortReason::TiebreakerNotSortable {
                                        tiebreaker: name.map(|name| name.to_string()),
                                    })
                                }),
                            None => order_by_column_decline(source, &*var),
                        });
                        break;
                    }
                }
                if is_fast {
                    relevant_pathkey_idx += 1;
                    continue 'pathkey;
                }
            } else {
                for source in &sources {
                    if let Some((var, vec_sort)) =
                        crate::postgres::customscan::orderby::extract_vector_distance(
                            expr,
                            crate::postgres::var::VarContext::from_planner(root),
                            source,
                        )
                    {
                        let varno = (*var).varno as pg_sys::Index;
                        if source.heap_rti != varno {
                            continue;
                        }
                        // The vector warnings need a LIMIT at this query level, as in Base Scan.
                        let limit_decline = || {
                            JoinDeclineReason::fixable(
                                "JoinScan not used: vector distance ORDER BY requires a LIMIT clause",
                            )
                        };
                        let Some(column) = source.get_attname((*var).varattno) else {
                            continue;
                        };
                        match vec_sort {
                            crate::postgres::customscan::orderby::SortExpressionType::VectorMetricMismatch {
                                field_metric,
                                op_metric,
                            } => {
                                if !has_limit {
                                    return Err(limit_decline());
                                }
                                return Err(JoinDeclineReason::VectorSort(VectorSortDecline {
                                    column,
                                    operator: op_metric,
                                    reason: VectorSortReason::MetricMismatch {
                                        index: field_metric,
                                    },
                                }));
                            }
                            crate::postgres::customscan::orderby::SortExpressionType::VectorDistance { metric, .. } => {
                                if is_null_test {
                                    return Err(JoinDeclineReason::new(
                                        "JoinScan not used: IS NULL / IS NOT NULL on vector distance ORDER BY is not supported",
                                    ));
                                }
                                if !has_limit {
                                    return Err(limit_decline());
                                }
                                let direction = SortDirection::from(arrow_schema::SortOptions {
                                    descending: !is_asc,
                                    nulls_first: (*pathkey_ptr).pk_nulls_first,
                                });
                                if let Some(reason) = VectorSortReason::for_distance_key(
                                    root,
                                    varno,
                                    relevant_pathkey_idx,
                                    direction,
                                ) {
                                    return Err(JoinDeclineReason::VectorSort(VectorSortDecline {
                                        column,
                                        operator: metric,
                                        reason,
                                    }));
                                }
                                if has_distinct {
                                    return Err(JoinDeclineReason::new(
                                        "JoinScan not used: vector distance ORDER BY is not supported with DISTINCT",
                                    ));
                                }
                                if has_window_aggs || crate::gucs::joinscan_force_topk_as_agg() {
                                    return Err(JoinDeclineReason::new(
                                        "JoinScan not used: vector distance ORDER BY is not supported with window functions",
                                    ));
                                }
                                if !plan.supports_vector_order_by(varno) {
                                    return Err(JoinDeclineReason::new(
                                        "JoinScan not used: vector distance ORDER BY is only supported on the preserved side of INNER and SEMI equi-joins",
                                    ));
                                }
                                vector_order = Some(VectorOrder {
                                    rti: varno,
                                    column,
                                    operator: metric,
                                });
                                relevant_pathkey_idx += 1;
                                continue 'pathkey;
                            }
                            _ => {}
                        }
                    }
                }

                if let Some(vector_order) = &vector_order
                    && expr.contains_score()
                {
                    return Err(vector_order.decline(VectorSortReason::ScoreTiebreak));
                }

                let mut found = false;
                for source in &sources {
                    if let Some(resolved) =
                        source.resolve_fast_field(ResTarget::Expr(expr), Access::Scalar)
                    {
                        if let Some(vector_order) = &vector_order
                            && let Err(err) = validate_vector_tiebreaker(
                                vector_order,
                                source,
                                &resolved.field.name(),
                                is_null_test,
                                relevant_pathkey_idx,
                            )
                        {
                            candidate_decline = Some(err);
                            continue;
                        }
                        found = true;
                        break;
                    }
                }

                if !found
                    && vector_order.is_none()
                    && has_distinct
                    && expression_vars_all_fast(expr.cast(), &sources)
                {
                    found = true;
                }

                if found {
                    relevant_pathkey_idx += 1;
                    continue 'pathkey;
                }

                // A distance the arms above did not take, such as a wrapped distance or a
                // correlated query vector. Past the first key, the position is the reason.
                let vector_decline = if has_limit {
                    sources.iter().find_map(|source| {
                        VectorSortDecline::for_expression(
                            expr,
                            crate::postgres::var::VarContext::from_planner(root),
                            source,
                        )
                    })
                } else {
                    None
                };
                if let Some(decline) = vector_decline {
                    let decline = if relevant_pathkey_idx == 0 {
                        decline
                    } else {
                        VectorSortDecline {
                            reason: VectorSortReason::NotFirstKey,
                            ..decline
                        }
                    };
                    candidate_decline = Some(JoinDeclineReason::VectorSort(decline));
                } else if expr.contains_score() {
                    candidate_decline = Some(JoinDeclineReason::new(
                        "JoinScan not used: unsupported ORDER BY expression shape containing pdb.score(); only standalone pdb.score() or sums of pdb.score() across tables ('pdb.score(a) + pdb.score(b)') are supported",
                    ));
                } else if candidate_decline.is_none() {
                    let field = sources
                        .iter()
                        .find_map(|source| unsorted_expression(root, source, expr, true));
                    candidate_decline = Some(JoinDeclineReason::new(match field {
                        Some(field) => field.text(|reason| format!("JoinScan not used: {reason}")),
                        None => "JoinScan not used: unsupported ORDER BY expression shape; expressions must be columnar fields, indexed expressions, pdb.score() / sums of pdb.score(), or vector distance expressions (<->, <=>, <#>)".into(),
                    }));
                }
            }
        }

        return Err(candidate_decline.unwrap_or_else(|| {
            JoinDeclineReason::new(
                "JoinScan not used: ORDER BY columns must be columnar and have a byte-ordered (C-like) collation",
            )
        }));
    }

    Ok(())
}

/// Check if all Var dependencies of an expression are fast fields in any source.
/// Returns true if ALL Var deps are fast fields, false if any is missing or no vars found.
/// Also rejects aggregates and window functions which ExecEvalExpr cannot evaluate.
unsafe fn expression_vars_all_fast(expr: *mut pg_sys::Node, sources: &[SourceContext]) -> bool {
    if pg_sys::contain_agg_clause(expr) || pg_sys::contain_window_function(expr) {
        return false;
    }

    let var_list = pg_sys::pull_var_clause(expr, PVC_RECURSE_ALL);
    let vars = PgList::<pg_sys::Var>::from_pg(var_list);
    if vars.is_empty() {
        return false;
    }
    for var_ptr in vars.iter_ptr() {
        let var = &*var_ptr;
        if !resolve_fast_field_from_join_sources(sources, var.varno as pg_sys::Index, var.varattno)
            .is_some()
        {
            return false;
        }
    }
    true
}

/// Represents a parsed target list entry (column, score, indexed expression, or general expression).
#[derive(Clone, Debug)]
pub(crate) enum ResolvedExpr {
    /// Simple column reference (existing behavior)
    Column {
        rti: pg_sys::Index,
        attno: pg_sys::AttrNumber,
    },
    /// Score function (existing behavior)
    Score {
        rti: pg_sys::Index,
    },
    /// An indexed expression that matched via find_matching_fast_field.
    /// Handled by existing machinery — does NOT need the UDF path.
    IndexedExpression {
        rti: pg_sys::Index,
        field_name: String,
    },
    /// Arbitrary expression with its Var dependencies and resolved type info
    Expression {
        expr_node: *mut pg_sys::Expr,
        input_vars: Vec<InputVarInfo>,
        result_type: pg_sys::Oid,
        /// Window functions embedded in the expression, in walker visit order
        /// (each one's id ordinal is its position in this list). They are
        /// computed by the scan's window step and fed to expression
        /// evaluation as opaque inputs; their argument Vars deliberately do
        /// NOT appear in `input_vars`. The extracted specs carry a
        /// placeholder resno of 0 in their `WindowAggId` — the caller that
        /// records them stamps the owning target entry's resno.
        window_deps: WindowAggList,
    },
    PgProjected,
    /// A window function, or expression over one, that will return a constant value on all rows
    WindowConstant,
}

// ---------------------------------------------------------------------------
// Diagnostic helpers for DISTINCT expression decline messages
// ---------------------------------------------------------------------------

/// Get table name from a source's heap relation OID.
unsafe fn source_table_name(source: &SourceContext) -> String {
    let relname = pg_sys::get_rel_name(source.heaprel.oid());
    if !relname.is_null() {
        std::ffi::CStr::from_ptr(relname)
            .to_string_lossy()
            .into_owned()
    } else {
        format!("rti {}", source.heap_rti)
    }
}

/// Get the reason why JoinScan cannot sort by `var`, which is a column or a whole row of `source`.
unsafe fn order_by_column_decline(source: &SourceContext, var: &pg_sys::Var) -> JoinDeclineReason {
    let index = source
        .indexrel()
        .expect("a join source should always have an index");
    let alias = quote_identifier(source.alias.as_deref().unwrap_or(source.heaprel.name()));
    let name = source
        .get_attname(var.varattno)
        .map(FieldName::into_inner)
        .unwrap_or_default();
    let column = match var.varattno {
        0 => format!("{alias}.*"),
        _ => format!("{alias}.{}", quote_identifier(&name)),
    };
    let sortable =
        is_sortable_type(var.vartype) && !pg_sys::type_is_range(pg_sys::getBaseType(var.vartype));
    let field = match source.resolve_heap_field(ResTarget::Attno(var.varattno)) {
        _ if !sortable => None,
        Some(_) => source.lacks_columnar(
            format!("ORDER BY column {column}"),
            ResTarget::Attno(var.varattno),
        ),
        None => Some(UnreadableField::not_indexed(
            column.clone(),
            index,
            &name,
            var.vartype,
        )),
    }
    .unwrap_or_else(|| UnreadableField::unsortable(column, index, &name, var.vartype));
    JoinDeclineReason::new(field.text(|reason| format!("JoinScan not used: {reason}")))
}

/// Get a "table.column" name for a Var reference, for diagnostic messages.
unsafe fn column_name_for_var(
    sources: &[&JoinSource],
    varno: pg_sys::Index,
    varattno: pg_sys::AttrNumber,
) -> String {
    for source in sources {
        let source = source.to_source_context();
        if source.heap_rti == varno {
            // Match the `(tables: ...)` suffix, which names relations the way the query wrote them.
            let tbl =
                RelationAlias::new(source.alias.as_deref()).warning_context(source.heaprel.oid());
            // attno 0 is a whole-row reference.
            if varattno == 0 {
                return format!("{tbl}.*");
            }
            return source.get_attname_for_display(varattno, &tbl);
        }
    }
    format!("rti {}, attno {}", varno, varattno)
}

/// Whether every DISTINCT column settles equality the way the join dedup does.
///
/// JoinScan deduplicates on bytes in DataFusion. A nondeterministic collation can
/// call two different byte strings equal, so JoinScan requires all DISTINCT columns
/// to have deterministic collations.
pub(super) unsafe fn distinct_collations_are_deterministic(root: *mut pg_sys::PlannerInfo) -> bool {
    let parse = (*root).parse;
    if parse.is_null() || (*parse).distinctClause.is_null() {
        return true;
    }

    let distinct_list = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).distinctClause);
    let target_list = PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList);

    distinct_list.iter_ptr().all(|clause| {
        let tle_ref = (*clause).tleSortGroupRef;
        match target_list
            .iter_ptr()
            .find(|te| (**te).ressortgroupref == tle_ref)
        {
            // Read the collation before any stripping: `COLLATE` reaches the
            // planner as a `RelabelType` that `strip_wrappers` would discard.
            Some(te) => collation_supports(
                pg_sys::exprCollation((*te).expr as *mut pg_sys::Node),
                CollationOperation::Equality,
            ),
            None => true,
        }
    })
}

pub fn resolve_fast_field_from_join_sources(
    sources: &[SourceContext],
    varno: pg_sys::Index,
    varattno: pg_sys::AttrNumber,
) -> Option<WhichFastField> {
    sources.iter().find_map(|source| {
        if source.heap_rti != varno {
            return None;
        }
        source
            .resolve_fast_field(ResTarget::Attno(varattno), Access::Scalar)
            .map(|r| r.field)
    })
}

#[derive(Default)]
struct ExprDeps {
    vars: Vec<*mut pg_sys::Var>,
    score_rtis: Vec<pg_sys::Index>,
    window_funcs: Vec<*mut pg_sys::WindowFunc>,
}

unsafe fn collect_expr_deps(expr: *mut pg_sys::Node) -> ExprDeps {
    let mut deps = ExprDeps::default();
    expr.walk(|node| {
        let stripped = strip_wrappers(node);
        if let Some(rti) = get_score_func_rti(stripped.cast()) {
            deps.score_rtis.push(rti);
        } else if let Some(wf) = nodecast!(WindowFunc, stripped) {
            deps.window_funcs.push(wf);
        } else if let Some(var) = nodecast!(Var, stripped) {
            deps.vars.push(var);
        } else {
            return WalkControl::Continue;
        }
        // The scan computes scores and window results independently of their argument columns.
        WalkControl::SkipChildren
    });
    deps
}

/// Check if all DISTINCT columns are fast fields in their respective ParadeDB indexes.
///
/// DISTINCT requires all target columns to be available as fast fields so that
/// deduplication can happen within DataFusion without heap access.
/// Walks `parse->distinctClause` (a list of SortGroupClause), resolves each to
/// its TargetEntry, and checks the referenced Var against source fast fields.
///
/// Check if an expression in the target list can be evaluated and projected by JoinScan.
///
/// Plain Vars, score functions, and indexed expressions are mapped to their respective
/// ResolvedExpr variants. A general expression (or constant) declines on an aggregate or an
/// unabsorbable window function. It runs inside the scan when it is parallel-safe, every Var it
/// reads is a fast field (score and absorbed window function arguments excluded), its result type
/// is Arrow-convertible, and it contains no parameters or untranslatable score subtrees (evaluated
/// against any absorbed `window_deps` via [`PredicateTranslator::can_translate_with_windows`]);
/// otherwise, volatile or non-parallel-safe functions and parameters included, Postgres computes
/// it over the scan's rows when `enable_pg_project_fallback` is set.
pub(crate) unsafe fn resolve_target_entry_expr(
    expr: *mut pg_sys::Node,
    root: *mut pg_sys::PlannerInfo,
    plan: &RelNode,
    enable_pg_project_fallback: bool,
) -> Result<ResolvedExpr, JoinDeclineReason> {
    let plan_for_pg_project_fallback = enable_pg_project_fallback.then_some(plan);

    let sources: Vec<_> = plan
        .sources()
        .iter()
        .map(|s| s.to_source_context())
        .collect();
    let tables_str = sources
        .iter()
        .map(|s| source_table_name(s))
        .collect::<Vec<_>>()
        .join(", ");

    // Case 1: Plain column reference (Var node)
    if let Some(var) = nodecast!(Var, expr) {
        let var = unsafe { &*var };
        let varno = var.varno as pg_sys::Index;
        let is_fast = resolve_fast_field_from_join_sources(&sources, varno, var.varattno).is_some()
            || {
                crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                    root,
                    FunctionRti(varno),
                )
                .is_some_and(|u| sources.iter().any(|s| s.heap_rti == u.source_rti.0))
            };
        if !is_fast {
            // Without DISTINCT, Postgres reads the column from the table.
            let reason = "DISTINCT columns must be columnar indexed";
            return Err(unreadable_expr(expr, &sources, reason).into());
        }
        return Ok(ResolvedExpr::Column {
            rti: varno,
            attno: var.varattno,
        });
    }

    // Case 2: Score function
    if let Some(rti) = get_score_func_rti(expr.cast()) {
        if sources.iter().any(|s| s.heap_rti == rti) {
            return Ok(ResolvedExpr::Score { rti });
        }
        return Err(JoinDeclineReason::new(
            "JoinScan not used: score function references a relation outside the join",
        ));
    }

    // Case 3: Check if expression matches an indexed expression (existing behavior)
    let matched_source = sources.iter().find_map(|source| {
        let search_field = source
            .resolve_fast_field(ResTarget::Expr(expr), Access::Scalar)?
            .field;
        Some((source.heap_rti, search_field.name().to_string()))
    });
    if let Some((rti, field_name)) = matched_source {
        return Ok(ResolvedExpr::IndexedExpression { rti, field_name });
    }

    // Case 4: General expression (or constant).
    if pg_sys::contain_agg_clause(expr) {
        pgrx::debug1!(
            "JoinScan declined: target list expression contains an aggregate \
             function (tables: {})",
            tables_str
        );
        return Err(JoinDeclineReason::new(
            "JoinScan not used: target list expression contains an aggregate function",
        ));
    }
    if pg_sys::contain_volatile_functions(expr) {
        return pg_project_or_decline(
            expr,
            plan_for_pg_project_fallback,
            "target list expression contains a volatile function".to_string(),
        )
        .inspect_err(|_| {
            pgrx::debug1!(
                "JoinScan declined: target list expression contains a volatile \
             function (tables: {})",
                tables_str
            );
        });
    }
    if expr.contains_param() || expr.contains_type(pg_sys::NodeTag::T_SubPlan) {
        return pg_project_or_decline(
            expr,
            plan_for_pg_project_fallback,
            "target list expression contains a parameter or subplan".to_string(),
        )
        .inspect_err(|_| {
            pgrx::debug1!(
                "JoinScan declined: target list expression contains a parameter \
                 or subplan (tables: {})",
                tables_str
            );
        });
    }

    let deps = collect_expr_deps(expr);
    let has_score_deps = !deps.score_rtis.is_empty();

    // Each embedded window function must itself be absorbable (supported
    // aggregate, bare OVER (), fast-field argument, columnar FILTER columns).
    let mut window_deps = WindowAggList::default();
    if !deps.window_funcs.is_empty() {
        for (ordinal, wf) in deps.window_funcs.iter().enumerate() {
            // The owning target entry's resno is unknown here; 0 is a
            // placeholder the recording caller replaces (see `window_deps`).
            match extract_window_agg(*wf, root, plan, WindowAggId::nested(0, ordinal)) {
                Ok(wa) => window_deps.push(wa),
                Err(e) => {
                    return Err(JoinDeclineReason::from_error(e, |reason| {
                        format!(
                            "JoinScan declined: window function in target list \
                             expression cannot be absorbed: {reason} (tables: {tables_str})"
                        )
                    }));
                }
            }
        }
    }

    // Verify score RTIs reference relations in the join
    for score_rti in deps.score_rtis {
        if !sources.iter().any(|s| s.heap_rti == score_rti) {
            pgrx::debug1!(
                "JoinScan declined: expression depends on score for relation \
                 (rti={}) not found in any source (tables: {})",
                score_rti,
                tables_str
            );
            return Err(JoinDeclineReason::new(
                "JoinScan not used: score function references a relation outside the join",
            ));
        }
    }

    let mut input_vars = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut non_fast_col_info = None;
    for var_ptr in deps.vars {
        let varno = (*var_ptr).varno as pg_sys::Index;
        let varattno = (*var_ptr).varattno;

        if !seen.insert((varno, varattno)) {
            continue;
        }

        let source = sources.iter().find(|s| s.heap_rti == varno);
        match source {
            Some(source) => {
                if source
                    .resolve_fast_field(ResTarget::Attno(varattno), Access::Scalar)
                    .is_none()
                {
                    let col = column_name_for_var(&plan.sources(), varno, varattno);
                    non_fast_col_info = Some((col, varno, varattno, source.heaprel.oid()));
                    break;
                }
                input_vars.push(InputVarInfo {
                    rti: varno,
                    attno: varattno,
                    type_oid: (*var_ptr).vartype,
                    typmod: (*var_ptr).vartypmod,
                    collation: (*var_ptr).varcollid,
                });
            }
            None => {
                let is_lateral_unnest =
                    crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                        root,
                        FunctionRti(varno),
                    )
                    .is_some_and(|u| sources.iter().any(|s| s.heap_rti == u.source_rti.0));
                if !is_lateral_unnest {
                    pgrx::debug1!(
                        "JoinScan declined: expression depends on column \
                         (rti={}, attno={}) not found in any source (tables: {})",
                        varno,
                        varattno,
                        tables_str
                    );
                    return Err(JoinDeclineReason::new(
                        "JoinScan not used: target list references a relation outside the join",
                    ));
                }
            }
        }
    }
    if let Some((col, varno, varattno, heaprelid)) = non_fast_col_info {
        let reason = format!("target list expression depends on '{col}' which is not columnar");
        return pg_project_or_decline(
            expr,
            plan_for_pg_project_fallback,
            unreadable_expr(expr, &sources, &reason),
        )
        .inspect_err(|_| {
            pgrx::debug1!(
                "JoinScan declined: expression depends on '{}' \
                which is not columnar (rti={}, attno={}, heaprelid={}) \
                (tables: {})",
                col,
                varno,
                varattno,
                heaprelid,
                tables_str
            );
        });
    }

    let result_type = pg_sys::exprType(expr);

    if !crate::postgres::types_arrow::is_expr_type_arrow_convertible(result_type) {
        let type_name = format_type_name(result_type);
        return pg_project_or_decline(
            expr,
            plan_for_pg_project_fallback,
            format!(
                "target list expression returns type '{type_name}' which is not supported for Arrow conversion",
            ),
        ).inspect_err(|_| {
                pgrx::debug1!(
                    "JoinScan declined: target list expression returns type '{}' \
                (OID {}) which is not supported for Arrow conversion \
                (tables: {})",
                    type_name,
                    result_type,
                    tables_str
                );
        });
    }

    if has_score_deps
        && !PredicateTranslator::can_translate_with_windows(
            Some(root),
            &plan.sources(),
            expr,
            Some(plan),
            &window_deps,
        )
    {
        return pg_project_or_decline(
            expr,
            plan_for_pg_project_fallback,
            "target list score expression cannot be evaluated in DataFusion".to_string(),
        )
        .inspect_err(|_| {
            pgrx::debug1!(
                "JoinScan declined: target list score expression cannot be evaluated in DataFusion (tables: {})",
                tables_str
            );
        });
    }

    // Keep non-parallel-safe projections (such as PARALLEL RESTRICTED functions) on the leader via
    // Postgres projection when allowed, matching how Gather evaluates non-parallel-safe target
    // expressions on the leader instead of pushing them to workers. When Postgres projection is
    // unavailable (e.g. DISTINCT or embedded absorbed window functions), fall through to
    // `ResolvedExpr::Expression`, which `plan_custom_path` keeps serial via `worker_exprs`.
    if !pg_sys::is_parallel_safe(root, expr)
        && let Some(plan) = plan_for_pg_project_fallback
        && can_pg_project(expr, plan).is_ok()
    {
        return Ok(ResolvedExpr::PgProjected);
    }

    Ok(ResolvedExpr::Expression {
        expr_node: expr.cast(),
        input_vars,
        result_type,
        window_deps,
    })
}

unsafe fn pg_project_or_decline(
    expr: *mut pg_sys::Node,
    plan: Option<&RelNode>,
    why: impl Into<CustomScanBuildError>,
) -> Result<ResolvedExpr, JoinDeclineReason> {
    let why = why.into();
    let Some(plan) = plan else {
        return Err(why.into());
    };
    can_pg_project(expr, plan)
        .map(|()| ResolvedExpr::PgProjected)
        .map_err(|cause| {
            JoinDeclineReason::from_error(why, |why| {
                format!(
                    "JoinScan not used: {why}, and Postgres can't compute it after the scan because it {cause}"
                )
            })
        })
}

/// Returns the entries if all DISTINCT columns are fast fields, or the reason why one is not.
/// When there is no DISTINCT clause, returns `Ok(vec![])`.
pub(super) unsafe fn distinct_columns_are_fast_fields(
    root: *mut pg_sys::PlannerInfo,
    plan: &RelNode,
) -> Result<Vec<ResolvedExpr>, JoinDeclineReason> {
    let parse = (*root).parse;
    if (*parse).distinctClause.is_null() {
        return Ok(vec![]);
    }

    let distinct_list = PgList::<pg_sys::SortGroupClause>::from_pg((*parse).distinctClause);
    let target_list = PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList);

    let mut entries = Vec::new();

    for clause_ptr in distinct_list.iter_ptr() {
        let tle_ref = (*clause_ptr).tleSortGroupRef;
        let te = target_list
            .iter_ptr()
            .find(|te| (**te).ressortgroupref == tle_ref)
            .expect("a DISTINCT clause should always have a target entry");

        let expr = strip_wrappers((*te).expr as *mut pg_sys::Node);
        let resolved = if expr_is_window_constant(expr) {
            // global window functions don't effect ordering, so we can just note their presence and move
            // on
            ResolvedExpr::WindowConstant
        } else {
            resolve_target_entry_expr(expr, root, plan, false)?
        };
        assert!(
            !matches!(resolved, ResolvedExpr::PgProjected),
            "distinct columns can never be postgres projected"
        );
        entries.push(resolved);
    }

    Ok(entries)
}

/// Check if any pathkey (ORDER BY clause) uses paradedb.score() referencing a specific relation.
pub(super) unsafe fn pathkey_uses_scores_from_source(
    root: *mut pg_sys::PlannerInfo,
    source: &JoinSource,
) -> bool {
    let pathkeys = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys);
    if pathkeys.is_empty() {
        return false;
    }

    for pathkey_ptr in pathkeys.iter_ptr() {
        let pathkey = pathkey_ptr;
        let equivclass = (*pathkey).pk_eclass;
        let members = PgList::<pg_sys::EquivalenceMember>::from_pg((*equivclass).ec_members);

        for member in members.iter_ptr() {
            let expr = (*member).em_expr;
            if source.contains_score(expr.cast()) {
                return true;
            }
        }
    }

    false
}

/// Check if an expression is a monotonic combination (`+`, `*`, positive constants) of one or more
/// `pdb.score(var)` calls. Returns the parsed `ScoreOrderExpr` and referenced RTIs if it matches.
pub(super) fn extract_score_sum(
    expr: *mut pg_sys::Node,
) -> Option<(ScoreOrderExpr, Vec<pg_sys::Index>)> {
    let mut rtis = Vec::new();
    let score_expr = collect_score_expr(expr, &mut rtis)?;
    if rtis.is_empty() {
        return None;
    }
    Some((score_expr, rtis))
}

fn unwrap_numeric_casts(mut node: *mut pg_sys::Node) -> *mut pg_sys::Node {
    loop {
        node = strip_identity_wrappers(strip_wrappers(node));
        if node.is_null() {
            return node;
        }
        if let Some(funcexpr) = unsafe { nodecast!(FuncExpr, node) } {
            let funcexpr = unsafe { &*funcexpr };
            if funcexpr.funcformat != pg_sys::CoercionForm::COERCE_EXPLICIT_CALL
                && matches!(
                    funcexpr.funcresulttype,
                    pg_sys::FLOAT4OID | pg_sys::FLOAT8OID | pg_sys::NUMERICOID
                )
            {
                let args = unsafe { PgList::<pg_sys::Node>::from_pg(funcexpr.args) };
                if args.len() == 1
                    && let Some(arg) = args.get_ptr(0)
                {
                    node = arg;
                    continue;
                }
            }
        }
        if let Some(coerce) = unsafe { nodecast!(CoerceViaIO, node) } {
            let coerce = unsafe { &*coerce };
            if matches!(
                coerce.resulttype,
                pg_sys::FLOAT4OID | pg_sys::FLOAT8OID | pg_sys::NUMERICOID
            ) {
                node = coerce.arg.cast();
                continue;
            }
        }
        break;
    }
    node
}

fn extract_positive_numeric_const(konst: &pg_sys::Const) -> Option<f64> {
    use pgrx::{AnyNumeric, FromDatum};
    if konst.constisnull {
        return None;
    }
    let datum = konst.constvalue;
    let val = unsafe {
        match konst.consttype {
            pg_sys::INT2OID => i16::from_datum(datum, false).map(|v| v as f64),
            pg_sys::INT4OID => i32::from_datum(datum, false).map(|v| v as f64),
            pg_sys::INT8OID => i64::from_datum(datum, false).map(|v| v as f64),
            pg_sys::FLOAT4OID => f32::from_datum(datum, false).map(|v| v as f64),
            pg_sys::FLOAT8OID => f64::from_datum(datum, false),
            pg_sys::NUMERICOID => {
                AnyNumeric::from_datum(datum, false).and_then(|n| f64::try_from(n).ok())
            }
            _ => None,
        }
    }?;
    (val.is_finite() && val > 0.0).then_some(val)
}

fn collect_score_expr(
    node: *mut pg_sys::Node,
    rtis: &mut Vec<pg_sys::Index>,
) -> Option<ScoreOrderExpr> {
    if node.is_null() {
        return None;
    }
    let stripped = unwrap_numeric_casts(node);
    if let Some(funcexpr) = unsafe { nodecast!(FuncExpr, stripped) } {
        let funcexpr = unsafe { &*funcexpr };
        if score_funcoids().contains(&funcexpr.funcid) {
            let args = unsafe { PgList::<pg_sys::Node>::from_pg(funcexpr.args) };
            if args.len() == 1
                && let Some(arg) = args.get_ptr(0)
                && let Some(var) = unsafe { nodecast!(Var, strip_wrappers(arg)) }
            {
                let rti = unsafe { (*var).varno } as pg_sys::Index;
                if !rtis.contains(&rti) {
                    rtis.push(rti);
                }
                return Some(ScoreOrderExpr::Score { rti });
            }
        }
        return None;
    }
    if let Some(konst) = unsafe { nodecast!(Const, stripped) } {
        let c = extract_positive_numeric_const(unsafe { &*konst })?;
        return Some(ScoreOrderExpr::Constant(c));
    }
    if let Some(opexpr) = unsafe { nodecast!(OpExpr, stripped) } {
        let opexpr = unsafe { &*opexpr };
        let opno = opexpr.opno;
        let opname_ptr = unsafe { pg_sys::get_opname(opno) };
        let namespace_oid = unsafe { pg_sys::get_func_namespace(pg_sys::get_opcode(opno)) };
        let namespace_ptr = unsafe { pg_sys::get_namespace_name(namespace_oid) };
        if !opname_ptr.is_null() && !namespace_ptr.is_null() {
            let schema = unsafe { std::ffi::CStr::from_ptr(namespace_ptr) }.to_bytes();
            let opname = unsafe { std::ffi::CStr::from_ptr(opname_ptr) }.to_bytes();
            if schema == b"pg_catalog" && (opname == b"+" || opname == b"*") {
                let args = unsafe { PgList::<pg_sys::Node>::from_pg(opexpr.args) };
                if args.len() == 2
                    && let Some(left) = args.get_ptr(0)
                    && let Some(right) = args.get_ptr(1)
                {
                    let l = collect_score_expr(left, rtis)?;
                    let r = collect_score_expr(right, rtis)?;
                    return Some(if opname == b"+" {
                        ScoreOrderExpr::Add(Box::new(l), Box::new(r))
                    } else {
                        ScoreOrderExpr::Mul(Box::new(l), Box::new(r))
                    });
                }
            }
        }
    }
    None
}

/// Extracts the RTI of the variable passed to a `paradedb.score(var)` function call.
/// Handles implicit casts and placeholder wrappers.
pub(crate) fn get_score_func_rti(expr: *mut pg_sys::Expr) -> Option<pg_sys::Index> {
    if expr.is_null() {
        return None;
    }
    let stripped_expr = strip_wrappers(expr.cast());
    if let Some(func) = unsafe { nodecast!(FuncExpr, stripped_expr) } {
        let args = unsafe { PgList::<pg_sys::Node>::from_pg((*func).args) };
        if !args.is_empty()
            && let Some(arg) = args.get_ptr(0)
        {
            let stripped_arg = strip_wrappers(arg);
            if let Some(var) = unsafe { nodecast!(Var, stripped_arg) } {
                let varno = unsafe { (*var).varno } as pg_sys::Index;
                if unsafe { is_score_func(stripped_expr.cast(), varno) } {
                    return Some(varno);
                }
            }
        }
    }
    None
}

/// Sets `score_needed` on the ordering base relation.
/// Returns the RTI of the ordering base relation if found.
pub(super) fn ensure_score_bubbling(source: &mut JoinSource) -> Option<pg_sys::Index> {
    source.scan_info.score_needed = true;
    source.scan_info.add_field(0, WhichFastField::score());
    Some(source.scan_info.heap_rti)
}

/// Check if an expression is a `paradedb.score()` call referencing a relation in the given source.
fn is_score_func_recursive(expr: *mut pg_sys::Expr, source: &SourceContext) -> bool {
    if expr.is_null() {
        return false;
    }
    if let Some(func) = unsafe { nodecast!(FuncExpr, expr) } {
        let args = unsafe { PgList::<pg_sys::Node>::from_pg((*func).args) };
        if !args.is_empty()
            && let Some(arg) = args.get_ptr(0)
            && let Some(var) = unsafe { nodecast!(Var, arg) }
        {
            let varno = unsafe { (*var).varno } as pg_sys::Index;
            if source.heap_rti == varno {
                return unsafe { is_score_func(expr.cast(), varno) };
            }
        }
    }
    false
}

/// Single-expression classification for join sort keys (score / heap Var / indexed `Field`).
///
/// `pathkey_equivalence_member`: when true, a `Var` outside `output_rtis` means "try the next
/// equivalence member". When false (sortClause-only extraction), that situation fails the whole
/// extraction.
enum JoinSortExprKind {
    Resolved(OrderByInfo),
    /// Pathkeys only: this EC member is not usable.
    SkipMember,
    /// No encoding as Score, Var, or indexed Field.
    NoMatch,
}

impl JoinSortExprKind {
    unsafe fn classify(
        root: *mut pg_sys::PlannerInfo,
        check_expr: *mut pg_sys::Expr,
        direction: SortDirection,
        sources: &[SourceContext],
        output_rtis: &[pg_sys::Index],
        pathkey_equivalence_member: bool,
    ) -> Self {
        // Strip order-preserving wrappers (e.g. `id + 0`, RelabelType, CoerceToDomain)
        // so that the expression reaches the pattern-matching below in canonical form.
        let check_expr =
            strip_identity_wrappers(check_expr as *mut pg_sys::Node) as *mut pg_sys::Expr;

        if let Some(nt) = nodecast!(NullTest, check_expr) {
            let inner_expr = strip_wrappers((*nt).arg.cast()).cast::<pg_sys::Expr>();
            let nulltesttype = if (*nt).nulltesttype == pg_sys::NullTestType::IS_NULL {
                NullTestKind::IsNull
            } else {
                NullTestKind::IsNotNull
            };
            return match Self::classify(
                root,
                inner_expr,
                direction,
                sources,
                output_rtis,
                pathkey_equivalence_member,
            ) {
                Self::Resolved(inner_info) => Self::Resolved(OrderByInfo {
                    feature: OrderByFeature::NullTest {
                        inner: Box::new(inner_info.feature),
                        nulltesttype,
                    },
                    direction,
                }),
                other => other,
            };
        }

        if let Some((expr, rtis)) = extract_score_sum(check_expr.cast()) {
            if !rtis.iter().all(|rti| output_rtis.contains(rti)) {
                return if pathkey_equivalence_member {
                    Self::SkipMember
                } else {
                    Self::NoMatch
                };
            }
            if let ScoreOrderExpr::Score { rti } = expr {
                return Self::Resolved(OrderByInfo {
                    feature: OrderByFeature::Score { rti },
                    direction,
                });
            }
            return Self::Resolved(OrderByInfo {
                feature: OrderByFeature::ScoreSum { expr, rtis },
                direction,
            });
        }

        if let Some(var) = nodecast!(Var, check_expr) {
            let varno = (*var).varno as pg_sys::Index;
            let varattno = (*var).varattno;

            if !output_rtis.contains(&varno) {
                return if pathkey_equivalence_member {
                    Self::SkipMember
                } else {
                    Self::NoMatch
                };
            }

            if let Some(unnest_info) =
                crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                    root,
                    FunctionRti(varno),
                )
                && let Some(_source) = sources
                    .iter()
                    .find(|s| s.heap_rti == unnest_info.source_rti.0)
            {
                return Self::Resolved(OrderByInfo {
                    feature: OrderByFeature::Var {
                        rti: varno,
                        attno: varattno,
                        name: Some(unnest_info.field_name.clone()),
                    },
                    direction,
                });
            }

            for source in sources {
                if source.heap_rti == varno {
                    let name = source.get_attname(varattno).map(|f| f.to_string());
                    return Self::Resolved(OrderByInfo {
                        feature: OrderByFeature::Var {
                            rti: varno,
                            attno: varattno,
                            name,
                        },
                        direction,
                    });
                }
            }

            // At this point output_rtis.contains(&varno) is guaranteed — we already
            // returned SkipMember/NoMatch above when !output_rtis.contains(&varno).
            debug_assert!(output_rtis.contains(&varno));
            if !sources.iter().any(|s| s.heap_rti == varno) {
                return Self::Resolved(OrderByInfo {
                    feature: OrderByFeature::Var {
                        rti: varno,
                        attno: varattno,
                        name: None,
                    },
                    direction,
                });
            }

            return Self::NoMatch;
        }

        for source in sources {
            if !output_rtis.contains(&source.heap_rti) {
                continue;
            }
            if let Some((
                var,
                crate::postgres::customscan::orderby::SortExpressionType::VectorDistance {
                    query_vector,
                    metric,
                },
            )) = crate::postgres::customscan::orderby::extract_vector_distance(
                check_expr as *mut pg_sys::Node,
                crate::postgres::var::VarContext::from_planner(root),
                source,
            ) {
                let varno = (*var).varno as pg_sys::Index;
                if source.heap_rti == varno
                    && let Some(field_name) = source.get_attname((*var).varattno)
                {
                    return Self::Resolved(OrderByInfo {
                        feature: OrderByFeature::VectorDistance {
                            name: field_name,
                            rti: source.heap_rti,
                            query_vector,
                            metric,
                            distinct_by: None,
                        },
                        direction,
                    });
                }
            }
            if let Some(resolved) = source.resolve_fast_field(
                ResTarget::Expr(check_expr as *mut pg_sys::Node),
                Access::Scalar,
            ) {
                return Self::Resolved(OrderByInfo {
                    feature: OrderByFeature::Field {
                        name: resolved.field.name().into(),
                        rti: source.heap_rti,
                    },
                    direction,
                });
            }
        }

        Self::NoMatch
    }
}

/// Check if a given pathkey is part of `root->sort_pathkeys` (the explicit `ORDER BY` clause).
///
/// In PostgreSQL, pathkeys are canonicalized, so equality can be verified by pointer comparison
/// or by matching the EquivalenceClass and sort direction.
unsafe fn pathkey_is_in_sort_pathkeys(
    root: *mut pg_sys::PlannerInfo,
    pathkey: *mut pg_sys::PathKey,
) -> bool {
    let sort_pathkeys = (*root).sort_pathkeys;
    if sort_pathkeys.is_null() {
        return false;
    }
    let sort_pks = PgList::<pg_sys::PathKey>::from_pg(sort_pathkeys);
    sort_pks.iter_ptr().any(|spk| {
        spk == pathkey
            || ((*spk).pk_eclass == (*pathkey).pk_eclass
                && (*spk).pk_nulls_first == (*pathkey).pk_nulls_first)
    })
}

/// Whether DISTINCT computes this select-list expression into a column of its own, as
/// `resolve_target_entry_expr` resolves it to `ResolvedExpr::Expression`. A column, a score or
/// an indexed expression is not: the sort finds those through the `DistinctColMap`.
unsafe fn is_computed_select_expr(expr: *mut pg_sys::Expr, sources: &[SourceContext]) -> bool {
    nodecast!(Var, expr).is_none()
        && get_score_func_rti(expr).is_none()
        && sources.iter().all(|source| {
            source
                .resolve_fast_field(ResTarget::Expr(expr.cast()), Access::Scalar)
                .is_none()
        })
}

/// Position of `expr` in the final target list. A JoinScan at `UPPERREL_FINAL` outputs that
/// target list, so its DISTINCT computes the entry at this position as `col_{index + 1}`.
unsafe fn final_target_index(
    root: *mut pg_sys::PlannerInfo,
    expr: *mut pg_sys::Expr,
) -> Option<usize> {
    let target = (*root).upper_targets[pg_sys::UpperRelationKind::UPPERREL_FINAL as usize];
    if target.is_null() {
        return None;
    }
    PgList::<pg_sys::Expr>::from_pg((*target).exprs)
        .iter_ptr()
        .position(|entry| pg_sys::equal(strip_wrappers(entry.cast()).cast(), expr.cast()))
}

/// Extract `ORDER BY` information from the Postgres query planner to pass down to the
/// DataFusion execution plan.
///
/// This function translates PostgreSQL's `PathKey`s (which represent requested sort orders)
/// into a format (`OrderByInfo`) that `JoinScan` and DataFusion can consume to construct a
/// physical `Sort` node.
///
/// # Equivalence Classes
/// In PostgreSQL, the planner bundles logically equivalent expressions into "Equivalence Classes"
/// (`ec_members`). For example, if a query includes the equi-join condition `a.id = b.id`
/// and orders by `b.id`, the planner considers sorting by `a.id` equally valid. Both variables
/// will be present in the `ec_members` list for that `PathKey`.
///
/// # Schema Pruning (e.g., `SEMI JOIN` and `DISTINCT`)
/// When DataFusion executes operations like `SEMI JOIN`, `ANTI JOIN`, or `DISTINCT` (`Aggregate`),
/// columns that are not part of the output requirements are discarded to save memory and compute.
/// For example:
/// 1. If relation `b` is on the right side of a Semi-Join, `b.id` will *not* be available in the output.
/// 2. If `DISTINCT` groups by `a.id`, then an equivalent column `b.id` (from an equi-join `a.id = b.id`)
///    will *not* be preserved by the `Aggregate` node.
///
/// If DataFusion subsequently attempts to sort on a discarded column like `b.id`, it will panic with a
/// `SchemaError(FieldNotFound)`.
///
/// To prevent this, this function applies two filters when inspecting Equivalence Class members:
/// - **RTI Filtering:** It accepts `output_rtis` (the Range Table Identifiers that survive the join tree)
///   and ignores members from pruned relations.
/// - **DISTINCT Target List Filtering:** If `has_distinct` is true, it further restricts members to only
///   those explicitly present in the query's `SELECT` target list, as these are the only expressions
///   preserved by the `Aggregate` node. A member that is a computed expression sorts on the
///   column the `Aggregate` computes it into.
///
/// # Returns
/// - `Some(Vec<OrderByInfo>)`: The translated sort instructions containing valid, available columns.
/// - `None`: If the function encounters an `ORDER BY` pathkey where *none* of its Equivalence
///   Class members survived the schema pruning. This signals the planner to abandon `JoinScan` and
///   fall back to native PostgreSQL execution.
///
/// For post-`GROUP BY` `ORDER BY` resolution in `AggregateScan` (where sort keys
/// resolve against `GROUP BY` columns and per-group `Aggref`s rather than
/// base-table pathkeys), see `aggregatescan::resolve_topk_sort_target` and
/// `aggregatescan::detect_join_aggregate_topk`.
pub(super) unsafe fn extract_orderby(
    root: *mut pg_sys::PlannerInfo,
    sources: &[&JoinSource],
    output_rtis: &[pg_sys::Index],
    has_distinct: bool,
) -> Option<Vec<OrderByInfo>> {
    let mut result = Vec::new();
    let pathkeys = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys);
    let sources: Vec<_> = sources.iter().map(|s| s.to_source_context()).collect();

    if pathkeys.is_empty() || sources.is_empty() {
        return Some(result);
    }

    let distinct_target_list = if has_distinct {
        let parse = (*root).parse;
        Some(PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList))
    } else {
        None
    };

    for pathkey_ptr in pathkeys.iter_ptr() {
        let pathkey = pathkey_ptr;
        let equivclass = &*(*pathkey).pk_eclass;

        // `validate_order_by` declines volatile keys on these same pathkeys
        // first; one arriving here would pass `pathkey_is_outer_only` and drop out of the sort.
        debug_assert!(
            !equivclass.ec_has_volatile,
            "volatile ORDER BY key reached extract_orderby"
        );

        if pathkey_is_outer_only(equivclass, output_rtis) || pathkey_is_window_constant(equivclass)
        {
            continue;
        }
        let members = PgList::<pg_sys::EquivalenceMember>::from_pg(equivclass.ec_members);

        let nulls_first = (*pathkey).pk_nulls_first;
        let is_asc = pathkey_is_asc(pathkey);

        let direction = SortDirection::from(arrow_schema::SortOptions {
            descending: !is_asc,
            nulls_first,
        });

        let mut pathkey_resolved = false;

        // When the primary ORDER BY key belongs to a single relation, prefer an
        // EquivalenceClass member on that same relation so secondary tie-breakers
        // stay on the primary side and RankJoinExec can stream in SA order
        // (`sa_ordered_side`) instead of buffering tied score groups.
        let primary_vector_rti = match result.first() {
            Some(OrderByInfo {
                feature: OrderByFeature::VectorDistance { rti, .. },
                ..
            }) => Some(*rti),
            _ => None,
        };
        let preferred_rti = match result.first() {
            Some(OrderByInfo {
                feature: OrderByFeature::Score { rti } | OrderByFeature::Var { rti, .. },
                ..
            }) => Some(*rti),
            _ => None,
        };
        let primary_rti = primary_vector_rti.or(preferred_rti);
        let rti_passes: [&[pg_sys::Index]; 2] = match (primary_vector_rti, preferred_rti) {
            (Some(_), _) => [primary_rti.as_slice(), &[]],
            (None, Some(_)) => [primary_rti.as_slice(), output_rtis],
            (None, None) => [output_rtis, &[]],
        };

        'passes: for allowed_rtis in rti_passes {
            if allowed_rtis.is_empty() {
                continue;
            }
            for member in members.iter_ptr() {
                let expr = (*member).em_expr;

                let check_expr = strip_wrappers(expr.cast()).cast::<pg_sys::Expr>();

                // For DISTINCT queries, the sort expression must match what was actually selected
                // and grouped. Since DataFusion drops non-grouping columns after aggregation,
                // we cannot sort by EquivalenceClass members that were not in the target list.
                if let Some(ref target_list) = distinct_target_list {
                    let found_in_tlist = target_list.iter_ptr().any(|te| {
                        let te_expr = strip_wrappers((*te).expr.cast()).cast::<pg_sys::Expr>();
                        crate::postgres::customscan::opexpr::expr_equal_ignoring_context(
                            check_expr as *mut _,
                            te_expr as *mut _,
                        )
                    });
                    if !found_in_tlist {
                        continue;
                    }
                }

                // DISTINCT computes a selected expression into a column of its own, so an ORDER BY
                // on it sorts on that column. A pathkey that DISTINCT adds needs no sort key.
                if has_distinct && is_computed_select_expr(check_expr, &sources) {
                    if pathkey_is_in_sort_pathkeys(root, pathkey_ptr) {
                        let Some(index) = final_target_index(root, check_expr) else {
                            continue;
                        };
                        result.push(OrderByInfo {
                            feature: OrderByFeature::DistinctExpr { index },
                            direction,
                        });
                    }
                    pathkey_resolved = true;
                    break 'passes;
                }

                match JoinSortExprKind::classify(
                    root,
                    check_expr,
                    direction,
                    &sources,
                    allowed_rtis,
                    true,
                ) {
                    JoinSortExprKind::Resolved(info) => {
                        // For DISTINCT queries, NullTest pathkeys that do not come from
                        // the explicit ORDER BY clause come from the DISTINCT target list — they
                        // are handled by the GROUP BY, not the sort. Acknowledge the
                        // pathkey but don't add it to the ORDER BY list.
                        if has_distinct
                            && matches!(info.feature, OrderByFeature::NullTest { .. })
                            && !pathkey_is_in_sort_pathkeys(root, pathkey_ptr)
                        {
                            pathkey_resolved = true;
                        } else {
                            result.push(info);
                            pathkey_resolved = true;
                        }
                    }
                    JoinSortExprKind::SkipMember => continue,
                    JoinSortExprKind::NoMatch => {}
                }

                if pathkey_resolved {
                    break 'passes;
                }
            }
        }

        if !pathkey_resolved {
            return None;
        }
    }

    Some(result)
}
