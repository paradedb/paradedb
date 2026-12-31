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
    rustdoc::private_intra_doc_links,
    unsafe_op_in_unsafe_fn
)]

//! Join tree extraction from the Postgres parse tree for AggregateScan.
//!
//! At the `UPPERREL_GROUP_AGG` stage the planner hook receives an `input_rel`
//! that is a `RELOPT_JOINREL`, but the join structure (equi-keys, join type) is
//! not directly available as it was in the `join_pathlist` hook. Instead we walk
//! the parse tree (`root->parse->jointree`) which carries the original `FromExpr` /
//! `JoinExpr` nodes, and reconstruct a [`RelNode`] tree that downstream code can
//! lower into a DataFusion plan.
//!
//! The parse tree fixes the join semantics. An all-inner join tree of three or
//! more relations is rebuilt as a left-deep chain that joins the sets the
//! planner estimates smallest first. DataFusion keeps that order.

use super::join_targetlist::ExtractedDataFusionTarget;
use super::pdb_agg::{PdbAggFieldRef, PdbAggRequest};
use super::privdat::{ColumnRef as FilterColumnRef, CompareOp, FilterExpr};
use crate::api::FieldName;
use crate::api::operator::{SearchPredicate, expr_contains_search_predicate};
use crate::index::fast_fields_helper::WhichFastField;
use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::SearchIndexManifest;
use crate::postgres::columnar_remedy::UnreadableField;
use crate::postgres::customscan::aggregatescan::CustomScanBuildError;
use crate::postgres::customscan::builders::custom_path::RestrictInfoType;
use crate::postgres::customscan::datafusion::translator::PredicateTranslator;
use crate::postgres::customscan::joinscan::build::{
    FilterNode, FunctionRti, JoinKeyPair, JoinLevelExpr, JoinNode, JoinSource, JoinSourceCandidate,
    JoinType, PlannerRootId, RelNode, RelationAlias, lookup_base_rel_info,
    prune_redundant_const_equi_keys, strip_node_wrappers, try_extract_equi_key,
};
use crate::postgres::customscan::joinscan::planning::{
    ClassifiedBaseRestrictInfo, classify_base_restrictinfo, transparent_path_subpath,
    wrap_with_semi_anti,
};
use crate::postgres::customscan::joinscan::predicate::{
    extract_single_table_predicate, unreadable_expr,
};
use crate::postgres::customscan::node::CustomScanNodeExt;
use crate::postgres::customscan::pullup::{Access, ResTarget, ResolvedFastField, SourceContext};
use crate::postgres::customscan::qual_inspect::{
    PlannerContext, QualExtractState, collect_implicit_and_conjuncts, extract_quals,
    has_leaky_heap_filter, optimize_quals_with_heap_expr,
};
use crate::postgres::customscan::range_table::bms_iter;
use crate::postgres::deparse::node_to_string_owned;
use crate::postgres::node::NodeExt;
use crate::postgres::planner_warnings::report_warning_text;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::missing_partial_index_predicate;
use crate::query::SearchQueryInput;
use bigdecimal::BigDecimal;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use pgrx::{PgList, PgLogLevel, pg_sys};

/// Result type for `extract_join_tree_from_parse`: the plan tree and raw PG Expr clause pointers.
type JoinTreeResult = (RelNode, Vec<*mut pg_sys::Expr>);

/// Result type for `build_search_filter`: the filter expression and raw PG Expr clause pointers.
type SearchFilterResult = (JoinLevelExpr, Vec<*mut pg_sys::Expr>);

use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Arc;

/// Resolve an index field name against the join sources.
///
/// A bare name must match exactly one indexed table. `alias.field` picks the
/// table when the same field name exists in several; the bare lookup runs first
/// because an index field name can itself contain a dot (a JSON sub-field).
pub fn resolve_source_field(
    sources: &[SourceContext],
    field: &str,
) -> Result<PdbAggFieldRef, CustomScanBuildError> {
    let (mut candidates, mut reasons) = source_field_candidates(sources, None, field);
    let mut field_name = field.to_string();
    if candidates.is_empty()
        && let Some((prefix, rest)) = field.split_once('.')
    {
        let (qualified, qualified_reasons) = source_field_candidates(sources, Some(prefix), rest);
        candidates = qualified;
        reasons.extend(qualified_reasons);
        field_name = rest.to_string();
    }
    if candidates.is_empty() {
        return Err(match not_columnar_field(sources, field) {
            Some(field) => CustomScanBuildError::NotColumnar(field),
            None => reasons.into_iter().next().unwrap_or_else(|| {
                let reason = format!(
                    "Aggregation references invalid field '{field}'. The field must be a fast \
                     field of an indexed table in the query."
                );
                // The scan can't read some types, such as ranges, even if they are in the index.
                let is_unsupported = sources.iter().any(|source| {
                    let target = || ResTarget::Field(&field_name);
                    source.resolve_heap_field(target()).is_some() && !source.can_index(target())
                });
                if is_unsupported {
                    reason.into()
                } else {
                    CustomScanBuildError::Fixable(reason)
                }
            }),
        });
    }
    if candidates.len() > 1 {
        return Err(CustomScanBuildError::Fixable(format!(
            "Aggregation field '{field}' exists in more than one table. Qualify it with the \
             table alias, as in 'alias.{field}'."
        )));
    }
    let (source, resolved) = candidates.pop().unwrap();
    Ok(PdbAggFieldRef {
        rti: source.heap_rti,
        plan_position: 0,
        attno: resolved
            .attno
            .expect("source fields should always have an attno"),
        field_name,
        field_type: *resolved
            .field
            .field_type()
            .expect("source fields should always have a field type"),
        is_array: resolved.field.is_array(),
    })
}

/// A cached plan may see a different set of JSON column types. Recheck the
/// original names (including ambiguous bare names) against the scan's pinned views.
pub fn validate_json_bindings<'a>(
    plan: &RelNode,
    manifests: &[SearchIndexManifest],
    requests: impl Iterator<Item = &'a PdbAggRequest>,
) {
    let mut fields = requests.flat_map(PdbAggRequest::json_fields).peekable();
    let Some((_, first)) = fields.peek() else {
        return;
    };
    let sources = plan.sources();
    // Lifted subplans have their own namespace and may reuse an outer RTI.
    let root = sources[first.plan_position].root_id();
    let sources: Vec<_> = sources
        .into_iter()
        .filter(|source| source.root_id() == root)
        .map(|source| {
            let context = source.to_source_context();
            context
                .json_manifest
                .set(manifests[source.plan_position].clone())
                .unwrap();
            context
        })
        .collect();
    for (name, planned) in fields {
        match resolve_source_field(&sources, name) {
            Ok(current)
                if plan.plan_position(root, current.rti, current.attno)
                    == Some(planned.plan_position)
                    && current.field_name == planned.field_name => {}
            Ok(_) => pgrx::error!(
                "Cannot execute pdb.agg: field '{name}' now resolves to another source"
            ),
            Err(error) => {
                let text = error.text(|reason| format!("Cannot execute pdb.agg: {reason}"));
                report_warning_text(&text, PgLogLevel::ERROR);
            }
        }
    }
}

/// The field that [`resolve_source_field`] turns down as `field`, when columnar storage is all
/// that it lacks. `None` when several tables have one, because the query needs an alias first.
fn not_columnar_field(sources: &[SourceContext], field: &str) -> Option<UnreadableField> {
    let find = |alias: Option<&str>, name: &str| -> Vec<UnreadableField> {
        sources
            .iter()
            .filter(|source| {
                let shown = RelationAlias::new(source.alias.as_deref());
                alias.is_none_or(|alias| shown.display(source.heap_rti as usize) == alias)
            })
            .filter_map(|source| {
                source.lacks_columnar(format!("field \"{name}\""), ResTarget::Field(name))
            })
            .collect()
    };
    let mut found = find(None, field);
    if found.is_empty()
        && let Some((alias, name)) = field.split_once('.')
    {
        found = find(Some(alias), name);
    }
    found.pop().filter(|_| found.is_empty())
}

/// The sources that carry `field`, and the reasons the others turned it down.
fn source_field_candidates<'a>(
    sources: &'a [SourceContext],
    alias: Option<&str>,
    field: &str,
) -> (
    Vec<(&'a SourceContext, ResolvedFastField)>,
    Vec<CustomScanBuildError>,
) {
    let mut matches = Vec::new();
    let mut reasons = Vec::new();
    for source in sources {
        if let Some(alias) = alias
            && RelationAlias::new(source.alias.as_deref()).display(source.heap_rti as usize)
                != alias
        {
            continue;
        }
        let resolved = source.resolve_fast_field(ResTarget::Field(field), Access::Any);
        match validate_source_field_candidate(source, resolved, field) {
            Ok(Some(r)) => matches.push((source, r)),
            Ok(None) => {}
            Err(reason) => reasons.push(reason),
        }
    }
    (matches, reasons)
}

/// Resolve an index field name, dotted for a JSON sub-field, to the heap column it
/// is read from and the type a columnar scan hands out. `Ok(None)` when the index
/// has no such fast field, `Err` when it has one the scan cannot read, so the
/// caller can say why rather than that the field does not exist. Resolution goes
/// through the index schema because a field name can be an alias of a column.
/// The gates match ..... a tokenizer cast reads back as its
/// column, a computed expression is turned down, and a JSON column is only
/// reachable through a sub-field.
fn validate_source_field_candidate(
    context: &SourceContext,
    resolved: Option<ResolvedFastField>,
    candidate_name: &str,
) -> Result<Option<ResolvedFastField>, CustomScanBuildError> {
    let is_subfield = FieldName::from(candidate_name).root() != candidate_name;
    let Some(resolved) = resolved else {
        // determine if this was a root json column
        if !is_subfield
            && let Some(hf) = context.resolve_heap_field(ResTarget::Field(candidate_name))
            && hf.data.is_json
        {
            return Err(CustomScanBuildError::Fixable(format!(
                "Field '{candidate_name}' is a JSON column; name a sub-field, as in '{candidate_name}.key'"
            )));
        }
        return Ok(None);
    };
    if resolved.attno.is_none() {
        return Err(format!(
            "Field '{candidate_name}' is an expression index, which cannot be read back as a column"
        )
        .into());
    };

    if is_subfield {
        let Some(index) = context.indexrel.as_ref() else {
            return Ok(None);
        };
        let manifest = context.json_manifest.get_or_init(|| {
            SearchIndexManifest::capture(index, MvccSatisfies::Snapshot).unwrap_or_else(|e| {
                pgrx::error!("could not open index to inspect field '{candidate_name}': {e}")
            })
        });
        if let Some(ty) = manifest
            .non_text_json_type(candidate_name)
            .unwrap_or_else(|e| pgrx::error!("{e}"))
        {
            return Err(format!(
                "Field '{candidate_name}' is a JSON sub-field holding {ty} values; only a text sub-field \
                 can be read as a column"
            ).into());
        }
    }
    Ok(Some(resolved))
}

/// Get the base relations of `input_rel`. A grouped relation has no `relids`, so this returns all
/// base relations of the query for it.
pub unsafe fn input_relids(
    root: *mut pg_sys::PlannerInfo,
    input_rel: &pg_sys::RelOptInfo,
) -> *mut pg_sys::Bitmapset {
    if pg_sys::bms_num_members(input_rel.relids) > 0 {
        input_rel.relids
    } else {
        (*root).all_baserels
    }
}

/// Extract all tables participating in the join from [`input_relids`] and look up
/// their RTE / ParadeDB index information.
///
/// Delegates per-relation metadata lookup to the shared [`lookup_base_rel_info`]
/// in `joinscan/build.rs`.
pub unsafe fn collect_join_agg_sources(
    root: *mut pg_sys::PlannerInfo,
    input_rel: &pg_sys::RelOptInfo,
) -> Vec<SourceContext> {
    let mut sources = Vec::new();
    let rtis: Vec<pg_sys::Index> = bms_iter(input_relids(root, input_rel)).collect();

    for rti in rtis {
        let Some((relid, alias, paradedb_index)) = lookup_base_rel_info(root, rti) else {
            continue;
        };

        sources.push(SourceContext::new(
            rti,
            PgSearchRelation::open(relid),
            paradedb_index,
            alias.clone(),
        ));
    }

    sources
}

/// Build a [`RelNode`] tree using two complementary sources of information:
///
/// 1. **Parse tree** (`root->parse->jointree`): provides the join **structure** -
///    which tables participate, whether they use explicit `JOIN` syntax or
///    comma-separated `FROM`, and the join type (INNER, LEFT, etc.). This is
///    walked via [`build_relnode_from_fromexpr`] to produce the `RelNode` skeleton.
///
/// 2. **Selected path** (`path_info`): provides the equi-join **keys** (e.g.,
///    `a.id = b.id`). By the time we reach `UPPERREL_GROUP_AGG`, the planner has
///    distributed quals into `RestrictInfo` lists on the selected path. That
///    walk happens in [`check_join_path_predicates`], which hands its result
///    here so the classification eligibility was decided on is the one the plan
///    is built from.
///
/// The parse tree gives the skeleton, the path gives the keys, and
/// [`RelNode::inject_equi_keys`] attaches the keys to the correct join levels.
/// When the skeleton is all inner joins, [`order_chain_by_planner_estimates`]
/// renests it in the order the planner's row estimates favour.
pub unsafe fn extract_join_tree_from_parse(
    root: *mut pg_sys::PlannerInfo,
    sources: &[SourceContext],
    path_info: PathRestrictInfo,
) -> Result<JoinTreeResult, CustomScanBuildError> {
    let parse = (*root).parse;
    if parse.is_null() {
        return Err("parse tree is null".into());
    }

    let jointree = (*parse).jointree;
    if jointree.is_null() {
        return Err("jointree is null".into());
    }

    let plan = build_relnode_from_fromexpr(root, jointree, sources)?;
    let path_keys: Vec<JoinKeyPair> = path_info
        .equi_keys
        .iter()
        .chain(&path_info.wrapped_equi_keys)
        .cloned()
        .collect();
    let mut plan = order_chain_by_planner_estimates(root, plan, &path_keys);

    // Wrapper-only keys supplement the query tree, which already supplies every
    // syntactic equality. They are injected as a set once any join level is
    // keyless, so an already-keyed level can pick up extras - safe because each
    // key routes to the level whose sides straddle its two RTIs and dedups
    // there, and because these come from the chosen path's own joinrestrictinfo
    // rather than being derived here. The gate keeps plan shape from deciding
    // the key set; it does not target levels.
    if !path_info.equi_keys.is_empty() {
        plan.inject_equi_keys(path_info.equi_keys);
    }
    if plan.has_unconstrained_join() && !path_info.wrapped_equi_keys.is_empty() {
        plan.inject_equi_keys(path_info.wrapped_equi_keys);
    }

    plan.prune_redundant_const_equi_keys(root);
    plan.prune_redundant_transitive_equi_keys();

    // Fix plan_positions (they default to 0 from JoinSourceCandidate)
    for (position, source) in plan.sources_mut().into_iter().enumerate() {
        source.plan_position = position;
    }

    // We try two paths to discover cross-table predicates, in priority order:
    //
    // 1. Path-based: predicates classified by `walk_path_restrictinfo`.
    // 2. Fallback: parse-tree `(*jointree).quals` - PG sometimes leaves
    // cross-table predicates here that `joinrestrictinfo` didn't surface.
    //
    // The earlier coverage check guarantees an opaque path cannot reach the
    // FromExpr.quals fallback below.
    let mut search_clauses: Vec<*mut pg_sys::Node> = path_info
        .search_clauses
        .iter()
        .map(|search_clause| search_clause.clause)
        .collect();

    if search_clauses.is_empty() && !(*jointree).quals.is_null() {
        collect_cross_table_search_quals((*jointree).quals, &mut search_clauses);
    }

    // Also include single-table restriction clauses from lateral unnest RTEs
    // (e.g. `t = 'bestseller'`).
    let rel_array = (*root).simple_rel_array;
    for u in plan.lateral_unnests() {
        let rti = u.function_rti.0;
        if !rel_array.is_null() && (rti as isize) < (*root).simple_rel_array_size as isize {
            let rel = *rel_array.offset(rti as isize);
            if !rel.is_null() && !(*rel).baserestrictinfo.is_null() {
                let baserestrict = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
                for ri in baserestrict.iter_ptr() {
                    if !ri.is_null() && !(*ri).clause.is_null() {
                        let clause_ptr = (*ri).clause as *mut pg_sys::Node;
                        if !search_clauses.contains(&clause_ptr) {
                            search_clauses.push(clause_ptr);
                        }
                    }
                }
            }
        }
    }

    let mut multi_table_clauses: Vec<*mut pg_sys::Expr> = Vec::new();
    apply_search_filter_or_decline(
        root,
        sources,
        &search_clauses,
        "join predicates",
        "predicate cannot be pushed into the scan",
        &mut plan,
        &mut multi_table_clauses,
    )?;

    Ok((plan, multi_table_clauses))
}

/// Try translating `clauses` into a cross-table search filter and, on
/// success, wrap `plan` in a `FilterNode` and collect the resulting
/// predicate metadata. If `build_search_filter` returns `None` we decline
/// the agg-on-join path: silently dropping a cross-table predicate
/// computes wrong rows.
unsafe fn apply_search_filter_or_decline(
    root: *mut pg_sys::PlannerInfo,
    sources: &[SourceContext],
    clauses: &[*mut pg_sys::Node],
    source_label: &str,
    err_msg: &str,
    plan: &mut RelNode,
    multi_table_clauses: &mut Vec<*mut pg_sys::Expr>,
) -> Result<(), CustomScanBuildError> {
    if clauses.is_empty() {
        return Ok(());
    }

    // Custom prepared plans substitute Const nodes before this hook. Generic
    // plans retain PARAM_EXTERN nodes, but the DataFusion aggregate-on-join
    // executor has no runtime binding contract for these expressions. Preserve
    // supported PARAM_EXEC paths by rejecting only PARAM_EXTERN here.
    if clauses.iter().any(|&clause| clause.contains_extern_param()) {
        return Err(
            "generic prepared-plan parameters are not supported for aggregate joins".into(),
        );
    }

    let Some((filter_expr, mt_clauses)) = build_search_filter(root, clauses, sources, plan) else {
        pgrx::debug1!(
            "agg-on-join: declining; {} {} predicate(s) untranslatable",
            clauses.len(),
            source_label
        );
        // The user can index such a column, so give this reason before the general one.
        for &clause in clauses {
            let error = unreadable_expr(clause, sources, NON_COLUMNAR_PREDICATE);
            if matches!(error, CustomScanBuildError::Fixable(_)) {
                return Err(error);
            }
        }
        return Err(err_msg.into());
    };
    *multi_table_clauses = mt_clauses;
    let prev = std::mem::take(plan);
    *plan = RelNode::Filter(Box::new(FilterNode {
        input: prev,
        predicate: filter_expr,
    }));
    Ok(())
}

/// Translates a parse-tree `FromExpr` into a `RelNode` tree.
///
/// Builds a `RelNode` for the first FROM item, then folds subsequent items into
/// `RelNode::Unnest` nodes (when referencing lateral unnest functions) or implicit
/// inner joins. Finally, extracts equi-join keys from WHERE quals and attaches them
/// to the corresponding join nodes.
unsafe fn build_relnode_from_fromexpr(
    root: *mut pg_sys::PlannerInfo,
    from: *mut pg_sys::FromExpr,
    sources: &[SourceContext],
) -> Result<RelNode, CustomScanBuildError> {
    let from_list = PgList::<pg_sys::Node>::from_pg((*from).fromlist);

    if from_list.is_empty() {
        return Err("empty FROM list".into());
    }

    // Build RelNode for first item
    let first_node = from_list
        .get_ptr(0)
        .ok_or_else(|| "failed to get first FROM item".to_string())?;
    let mut result = build_relnode_from_node(root, first_node, sources)?;

    // Additional items are implicit cross/inner joins
    for i in 1..from_list.len() {
        let node = from_list
            .get_ptr(i)
            .ok_or_else(|| format!("failed to get FROM item at index {}", i))?;
        if (*node).type_ == pg_sys::NodeTag::T_RangeTblRef {
            let rti = (*(node as *mut pg_sys::RangeTblRef)).rtindex as pg_sys::Index;
            if let Some(mut unnest_info) =
                crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                    root,
                    FunctionRti(rti),
                )
                && result.contains_rti(unnest_info.source_rti.0)
            {
                unnest_info.is_left_join = false;
                result = RelNode::Unnest(Box::new(
                    crate::postgres::customscan::joinscan::build::UnnestNode {
                        input: result,
                        unnest_info,
                        absorbed_clauses: Vec::new(),
                    },
                ));
                continue;
            }
        }

        let right = build_relnode_from_node(root, node, sources)?;

        // Implicit join - equi-keys will come from WHERE clause quals
        result = RelNode::Join(Box::new(JoinNode {
            join_type: JoinType::Inner,
            left: result,
            right,
            equi_keys: Vec::new(),
            filter: None,
            absorbed_search_clauses: Vec::new(),
            subplan_id: None,
        }));
    }

    // Extract equi-join keys from WHERE quals and attach to join nodes
    if !(*from).quals.is_null() {
        extract_equi_keys_from_quals(root, (*from).quals, sources, &mut result)?;
    }

    Ok(result)
}

/// Dispatch on a parse-tree node to build the appropriate `RelNode`.
unsafe fn build_relnode_from_node(
    root: *mut pg_sys::PlannerInfo,
    node: *mut pg_sys::Node,
    sources: &[SourceContext],
) -> Result<RelNode, CustomScanBuildError> {
    if node.is_null() {
        return Err("null node in FROM clause".into());
    }

    let tag = (*node).type_;

    if tag == pg_sys::NodeTag::T_RangeTblRef {
        let rtref = node as *mut pg_sys::RangeTblRef;
        let rti = (*rtref).rtindex as pg_sys::Index;
        build_scan_node(root, rti, sources)
    } else if tag == pg_sys::NodeTag::T_JoinExpr {
        let join_expr = node as *mut pg_sys::JoinExpr;
        build_join_node(root, join_expr, sources)
    } else if tag == pg_sys::NodeTag::T_FromExpr {
        // Sublink pull-up (`IN (SELECT ...)` / `NOT IN (...)` / `EXISTS`)
        // can produce a JoinExpr whose larg or rarg is a FromExpr - recurse
        // into it the same way the top-level jointree is handled.
        let from = node as *mut pg_sys::FromExpr;
        build_relnode_from_fromexpr(root, from, sources)
    } else {
        Err(format!("unexpected node type {:?} in join tree", tag).into())
    }
}

/// Build a `RelNode::Scan` for a single base relation.
unsafe fn build_scan_node(
    root: *mut pg_sys::PlannerInfo,
    rti: pg_sys::Index,
    sources: &[SourceContext],
) -> Result<RelNode, CustomScanBuildError> {
    let source = match sources.iter().find(|s| s.heap_rti == rti) {
        Some(s) => s,
        None => {
            let rel_name = crate::postgres::customscan::range_table::get_rte(
                (*root).simple_rel_array_size as usize,
                (*root).simple_rte_array,
                rti,
            )
            .and_then(|rte| {
                if !(*rte).eref.is_null() && !(*(*rte).eref).aliasname.is_null() {
                    std::ffi::CStr::from_ptr((*(*rte).eref).aliasname)
                        .to_str()
                        .ok()
                        .map(|s| s.to_string())
                } else {
                    None
                }
            });
            return Err(match rel_name {
                Some(name) => format!("relation '{name}' not found in join sources"),
                None => "relation not found in join sources".to_string(),
            }
            .into());
        }
    };

    let paradedb_index = source.indexrel().ok_or_else(|| {
        format!(
            "table at RTI {} ({}) has no ParadeDB index",
            rti,
            source.alias.as_deref().unwrap_or("unknown")
        )
    })?;

    // Build a JoinSourceCandidate progressively. `with_index` attaches index metadata
    // and `partition_by` so RangePartitioningRule can co-partition equi-joins.
    let mut candidate = JoinSourceCandidate::new(PlannerRootId::from(root), rti)
        .with_heaprelid(source.heaprel.oid())
        .with_index(paradedb_index);

    if let Some(ref alias) = source.alias {
        candidate = candidate.with_alias(alias.clone());
    }

    // The agg-on-join path runs aggregation entirely inside DataFusion with
    // no row-level Postgres filter step, so any baserestrictinfo entry that
    // can't be lowered into the search query or lifted into a Semi/Anti
    // join must force a decline - silently dropping it would yield wrong
    // row counts. OR-nested SubPlans are declined upfront because LeftMark
    // + post-filter lowering isn't wired in this path yet.
    let rel_array = (*root).simple_rel_array;
    let mut classified = ClassifiedBaseRestrictInfo::empty();
    if !rel_array.is_null() && (rti as isize) < (*root).simple_rel_array_size as isize {
        let rel = *rel_array.offset(rti as isize);
        if !rel.is_null() {
            let baserestrictinfo = PgList::<pg_sys::RestrictInfo>::from_pg((*rel).baserestrictinfo);
            if missing_partial_index_predicate(paradedb_index.rd_indpred, rti, &baserestrictinfo) {
                return Err(CustomScanBuildError::PartialIndex(paradedb_index.clone()));
            }
            classified = classify_base_restrictinfo(root, (*rel).baserestrictinfo);

            // SECURITY: nothing runs above this scan, so a leaky filter would run before RLS.
            if has_leaky_heap_filter(root, rel, rti, paradedb_index, &classified.search_ri) {
                pgrx::debug1!(
                    "agg-on-join: declining RTI {} ({}); a WHERE predicate must be \
                     evaluated after row-level security policies",
                    rti,
                    source.alias.as_deref().unwrap_or("unknown"),
                );
                return Err(
                    "a WHERE predicate must be evaluated after row-level security policies".into(),
                );
            }
        }
    }

    if !classified.or_subplans.is_empty() {
        pgrx::debug1!(
            "agg-on-join: declining RTI {} ({}); OR-nested SubPlan(s) in \
             baserestrictinfo (e.g. `col IS NULL OR col IN (...)`) - LeftMark + \
             post-filter lowering not wired in this path yet",
            rti,
            source.alias.as_deref().unwrap_or("unknown"),
        );
        return Err("OR-nested subquery cannot be pushed into the scan".into());
    }

    if !classified.search_ri.is_empty() {
        let context = PlannerContext::from_planner(root);
        let mut state = QualExtractState::default();
        let mut qual = extract_quals(
            &context,
            rti,
            classified.search_ri.as_ptr().cast(),
            RestrictInfoType::BaseRelation,
            paradedb_index,
            false,
            &mut state,
            true,
        )
        .ok_or_else(|| {
            pgrx::debug1!(
                "agg-on-join: declining RTI {} ({}); baserestrictinfo entry not \
                 pushable into the search query",
                rti,
                source.alias.as_deref().unwrap_or("unknown"),
            );
            "a WHERE predicate cannot be pushed into the scan".to_string()
        })?;
        optimize_quals_with_heap_expr(&mut qual);
        let query = SearchQueryInput::from(&qual);
        candidate = candidate.with_query(Arc::new(query));
        if state.uses_our_operator {
            candidate = candidate.with_search_predicate();
        }
    }

    candidate.estimate_rows();

    let join_source = JoinSource::try_from(candidate).map_err(|e| e.to_string())?;
    let current_node = RelNode::Scan(Box::new(join_source));

    // The `all_keys` accumulator is discarded here - `populate_required_fields`
    // recovers the same set via `RelNode::join_key_projections()`. On Err
    // from `wrap_with_semi_anti` we decline pushdown so PG handles the
    // SubPlan via `nodeSubplan.c` rather than silently dropping it.
    let mut all_keys: Vec<JoinKeyPair> = Vec::new();
    let current_node =
        wrap_with_semi_anti(current_node, classified.top_level_subplans, &mut all_keys).map_err(
            |reason| {
                pgrx::debug1!(
                    "agg-on-join: SubPlan lift declined for RTI {} ({}): {reason}",
                    rti,
                    source.alias.as_deref().unwrap_or("unknown"),
                );
                reason
            },
        )?;

    Ok(current_node)
}

/// Build a `RelNode::Join` from a `JoinExpr` parse node.
unsafe fn build_join_node(
    root: *mut pg_sys::PlannerInfo,
    join_expr: *mut pg_sys::JoinExpr,
    sources: &[SourceContext],
) -> Result<RelNode, CustomScanBuildError> {
    let join = &*join_expr;

    // The planner removes an outer join whose nullable side is unique on the
    // join key and read by nothing, but the parse tree still carries it. That
    // side contributes no rows, so the join is its other side.
    match join.jointype {
        pg_sys::JoinType::JOIN_LEFT if is_removed_rel(root, join.rarg) => {
            return build_relnode_from_node(root, join.larg, sources);
        }
        pg_sys::JoinType::JOIN_RIGHT if is_removed_rel(root, join.larg) => {
            return build_relnode_from_node(root, join.rarg, sources);
        }
        _ => {}
    }

    let try_unnest = |node_arg: *mut pg_sys::Node,
                      other_arg: *mut pg_sys::Node|
     -> Result<Option<RelNode>, CustomScanBuildError> {
        if !node_arg.is_null() && (*node_arg).type_ == pg_sys::NodeTag::T_RangeTblRef {
            let rti = (*(node_arg as *mut pg_sys::RangeTblRef)).rtindex as pg_sys::Index;
            if let Some(mut unnest_info) =
                crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                    root,
                    FunctionRti(rti),
                )
            {
                let other = build_relnode_from_node(root, other_arg, sources)?;
                if other.contains_rti(unnest_info.source_rti.0) {
                    unnest_info.is_left_join = join.jointype == pg_sys::JoinType::JOIN_LEFT;
                    return Ok(Some(RelNode::Unnest(Box::new(
                        crate::postgres::customscan::joinscan::build::UnnestNode {
                            input: other,
                            unnest_info,
                            absorbed_clauses: Vec::new(),
                        },
                    ))));
                }
            }
        }
        Ok(None)
    };

    if let Some(unnest_node) = try_unnest(join.rarg, join.larg)? {
        return Ok(unnest_node);
    }
    if let Some(unnest_node) = try_unnest(join.larg, join.rarg)? {
        return Ok(unnest_node);
    }

    let outer = build_relnode_from_node(root, join.larg, sources)?;
    let inner = build_relnode_from_node(root, join.rarg, sources)?;

    let join_type = JoinType::try_from(join.jointype).map_err(|e| e.to_string())?;
    let left = outer;
    let right = inner;

    // Semi / Anti / RightSemi / RightAnti are unconditionally safe for
    // aggregate pushdown: they never project the non-preserved side, so
    // aggregate inputs always come from a preserved side.
    //
    // Inner / Left / Right / Full are accepted as-is from the previous
    // allow-list. They are not unconditionally safe - an aggregate that
    // reads from the non-preserved side of a Left/Right/Full join can
    // see NULL-extended rows and inflate counts. Tightening this needs a
    // projection-shape gate; until then, those join types ride on the
    // pre-existing behavior.
    match join_type {
        JoinType::Inner
        | JoinType::Left
        | JoinType::Right
        | JoinType::Full
        | JoinType::Semi
        | JoinType::Anti { .. }
        | JoinType::RightSemi
        | JoinType::RightAnti => {}
        _ => {
            return Err(format!("aggregate-on-join does not support {} JOIN", join_type).into());
        }
    }

    // Extract equi-join keys from ON clause (join.quals)
    let mut equi_keys = if !join.quals.is_null() {
        extract_equi_keys_from_expr(join.quals, sources, PlannerRootId::from(root))?
    } else {
        Vec::new()
    };

    prune_redundant_const_equi_keys(root, &mut equi_keys);

    // Extract non-equi join conditions from ON clause (join.quals).
    //
    // Non-equi conditions belong on `JoinNode.filter` for all join types (both
    // inner and outer joins, and regardless of whether equi_keys exist). Placing
    // an inner join's ON conditions directly on the join prevents them from
    // leaking into post-join filter nodes where an enclosing outer join (e.g.
    // FULL JOIN) would incorrectly treat them as top-level null-rejecting filters.
    let filter = if !join.quals.is_null() {
        extract_non_equi_filter_from_quals(root, join.quals, join_type, &left, &right, sources)?
    } else {
        None
    };

    Ok(RelNode::Join(Box::new(JoinNode {
        join_type,
        left,
        right,
        equi_keys,
        filter,
        subplan_id: None,
        absorbed_search_clauses: Vec::new(),
    })))
}

/// True for a base relation the planner removed from the query.
unsafe fn is_removed_rel(root: *mut pg_sys::PlannerInfo, node: *mut pg_sys::Node) -> bool {
    if node.is_null() || (*node).type_ != pg_sys::NodeTag::T_RangeTblRef {
        return false;
    }
    let rti = (*(node as *mut pg_sys::RangeTblRef)).rtindex as isize;
    let rel_array = (*root).simple_rel_array;
    if rel_array.is_null() || rti >= (*root).simple_rel_array_size as isize {
        return false;
    }
    let rel = *rel_array.offset(rti);
    // Postgres 15 keeps the entry and marks it dead; later versions clear it.
    #[cfg(feature = "pg15")]
    let dead = !rel.is_null() && (*rel).reloptkind == pg_sys::RelOptKind::RELOPT_DEADREL;
    #[cfg(not(feature = "pg15"))]
    let dead = false;
    rel.is_null() || dead
}

/// Extract non-equi join conditions from an ON clause expression tree into a
/// `JoinLevelExpr::PgExpression`.
unsafe fn extract_non_equi_filter_from_quals(
    root: *mut pg_sys::PlannerInfo,
    quals: *mut pg_sys::Node,
    join_type: JoinType,
    left: &RelNode,
    right: &RelNode,
    sources: &[SourceContext],
) -> Result<Option<JoinLevelExpr>, CustomScanBuildError> {
    if quals.is_null() {
        return Ok(None);
    }

    let mut conjuncts = Vec::new();
    collect_implicit_and_conjuncts(quals, &mut conjuncts);

    let left_rtis: Vec<pg_sys::Index> = left
        .sources()
        .iter()
        .map(|s| s.scan_info.heap_rti)
        .collect();
    let right_rtis: Vec<pg_sys::Index> = right
        .sources()
        .iter()
        .map(|s| s.scan_info.heap_rti)
        .collect();
    let root_id = PlannerRootId::from(root);

    let mut non_equi_nodes = Vec::new();

    for node in conjuncts {
        if (*node).type_ == pg_sys::NodeTag::T_OpExpr
            && try_extract_one_equi_key(node as *mut pg_sys::OpExpr, sources, root_id).is_some()
        {
            continue;
        }

        // Check if this conjunct references only a side that PostgreSQL pushes down.
        // For Inner joins, quals referencing only left or only right are pushed into base rels.
        // For Left, Semi, and Anti joins, quals referencing only the inner/nullable side (right)
        // are pushed into right's base rels only when the right side is a base relation
        // (not an outer join, where outer-join-delayed quals cannot be pushed down).
        // For Right, RightSemi, and RightAnti joins, quals referencing only the inner/nullable
        // side (left) are pushed into left's base rels only when the left side is a base relation.
        let rtis = node.collect_rtis();
        let pushed_down = if rtis.is_empty() {
            false
        } else {
            match join_type {
                JoinType::Inner => {
                    (matches!(left, RelNode::Scan(_)) && rtis.iter().all(|r| left_rtis.contains(r)))
                        || (matches!(right, RelNode::Scan(_))
                            && rtis.iter().all(|r| right_rtis.contains(r)))
                }
                JoinType::Left | JoinType::Semi | JoinType::Anti { .. } => {
                    matches!(right, RelNode::Scan(_)) && rtis.iter().all(|r| right_rtis.contains(r))
                }
                JoinType::Right | JoinType::RightSemi | JoinType::RightAnti => {
                    matches!(left, RelNode::Scan(_)) && rtis.iter().all(|r| left_rtis.contains(r))
                }
                _ => false,
            }
        };

        if pushed_down {
            continue;
        }

        if expr_contains_search_predicate(node) {
            return Err("search operators in join ON clause are not supported".into());
        }

        non_equi_nodes.push(node);
    }

    if non_equi_nodes.is_empty() {
        return Ok(None);
    }

    let mut all_sources = left.sources();
    all_sources.extend(right.sources());

    for &node in &non_equi_nodes {
        if !all_vars_are_fast_fields_for_agg(root, node, sources)
            || !PredicateTranslator::can_translate(Some(root), &all_sources, node, None)
        {
            if node.has_unsupported_collation() {
                return Err(
                    "join conditions on a nondeterministic collation are not supported".into(),
                );
            }
            let reason = "join conditions must reference columnar indexed fields";
            return Err(unreadable_expr(node, sources, reason));
        }
    }

    let combined_node: *mut pg_sys::Node = if non_equi_nodes.len() == 1 {
        non_equi_nodes[0]
    } else {
        let mut list = PgList::<pg_sys::Expr>::new();
        for n in &non_equi_nodes {
            list.push((*n).cast());
        }
        pg_sys::make_andclause(list.into_pg()).cast()
    };

    let pg_node_string = node_to_string_owned(combined_node.cast());
    let input_vars = crate::postgres::customscan::joinscan::collect_input_vars(combined_node);
    Ok(Some(JoinLevelExpr::PgExpression {
        pg_node_string,
        input_vars,
        root_id,
    }))
}

/// Extract equi-join keys from an expression tree (ON clause or WHERE clause).
///
/// Looks for `OpExpr` nodes where the operator is `=` and the arguments are `Var`
/// nodes referencing different tables that have ParadeDB indexes.
fn extract_equi_keys_from_expr(
    node: *mut pg_sys::Node,
    sources: &[SourceContext],
    root_id: PlannerRootId,
) -> Result<Vec<JoinKeyPair>, String> {
    let mut keys = Vec::new();

    if node.is_null() {
        return Ok(keys);
    }

    let tag = unsafe { (*node).type_ };

    if tag == pg_sys::NodeTag::T_OpExpr {
        if let Some(key) =
            unsafe { try_extract_one_equi_key(node as *mut pg_sys::OpExpr, sources, root_id) }
        {
            keys.push(key);
        }
    } else if tag == pg_sys::NodeTag::T_BoolExpr {
        let bool_expr = unsafe { &*(node as *mut pg_sys::BoolExpr) };
        // Only recurse into AND expressions - OR'd equi-keys aren't usable
        if bool_expr.boolop == pg_sys::BoolExprType::AND_EXPR {
            let args = unsafe { PgList::<pg_sys::Node>::from_pg(bool_expr.args) };
            for arg in args.iter_ptr() {
                keys.extend(extract_equi_keys_from_expr(arg, sources, root_id)?);
            }
        }
    } else if tag == pg_sys::NodeTag::T_List {
        // Postgres may wrap ON clause quals in a List node.
        // On PG18 this is the common path even for single-condition ON clauses.
        let list = unsafe { PgList::<pg_sys::Node>::from_pg(node as *mut pg_sys::List) };
        for item in list.iter_ptr() {
            keys.extend(extract_equi_keys_from_expr(item, sources, root_id)?);
        }
    }

    Ok(keys)
}

/// Try to extract a single equi-join key from an `OpExpr`.
///
/// Delegates to the shared [`try_extract_equi_key`] in `joinscan/build.rs`,
/// scoping the valid RTIs to the tables participating in this aggregate join.
unsafe fn try_extract_one_equi_key(
    op: *mut pg_sys::OpExpr,
    sources: &[SourceContext],
    root_id: PlannerRootId,
) -> Option<JoinKeyPair> {
    let valid_rtis: Vec<pg_sys::Index> = sources.iter().map(|s| s.heap_rti).collect();
    try_extract_equi_key(op, &valid_rtis, root_id)
}

/// Walk the WHERE clause quals and attach equi-join keys to the appropriate
/// join nodes.
///
/// For implicit joins (comma-separated FROM), the equi-keys live in the WHERE
/// clause rather than in an ON clause. Each key is distributed to the correct
/// join level using [`RelNode::inject_equi_keys`] so that 3+ table joins work.
///
/// **Why "silently drop" non-equi predicates is safe here:** `jointree.quals`
/// is the *original* WHERE clause - the planner distributes quals across
/// `baserestrictinfo` / `joinrestrictinfo` but doesn't physically remove them
/// from `jointree`. Two other walkers cover the residuals:
/// - **Single-table** non-equi predicates also live in `baserestrictinfo`
///   and are handled by [`build_scan_node`]'s strict translator (declines if
///   not pushable).
/// - **Cross-table** non-equi predicates are picked up by Path 2 of
///   [`extract_join_tree_from_parse`] via [`collect_cross_table_search_quals`]
///   (matches anything with `rtis.len() > 1`) and processed through
///   [`apply_search_filter_or_decline`], which fails closed on untranslatable
///   clauses.
///
/// So adding `return Err on unhandled` *here* would false-positive on
/// legitimate queries (e.g. `WHERE a.id = b.id AND a.col > 5`).
fn extract_equi_keys_from_quals(
    root: *mut pg_sys::PlannerInfo,
    quals: *mut pg_sys::Node,
    sources: &[SourceContext],
    plan: &mut RelNode,
) -> Result<(), String> {
    let mut keys = extract_equi_keys_from_expr(quals, sources, PlannerRootId::from(root))?;
    if keys.is_empty() {
        return Ok(());
    }

    unsafe { prune_redundant_const_equi_keys(root, &mut keys) }

    plan.inject_equi_keys(keys);

    Ok(())
}

/// A tree of scans under inner joins that carry no subplan or search clause
/// and whose filters name their relations. The chain rebuild can take that
/// shape apart and put it back together.
fn is_plain_inner_tree(plan: &RelNode) -> bool {
    !plan
        .exists(|node| {
            Ok(match node {
                RelNode::Scan(_) => false,
                RelNode::Join(j) => {
                    j.join_type != JoinType::Inner
                        || j.subplan_id.is_some()
                        || !j.absorbed_search_clauses.is_empty()
                        || j.filter
                            .as_ref()
                            .is_some_and(|f| join_filter_rtis(f).is_none())
                }
                RelNode::Filter(_) | RelNode::Unnest(_) => true,
            })
        })
        .expect("inspecting the join tree cannot fail")
}

/// Whether `leaf` joins onto the relations of `chain` with an equi-key or a
/// filter. Without either it would join as a cross join. A filter counts only
/// when `leaf` is the last of its relations to join, since
/// [`attach_join_filter`] cannot place it below the join that sees all of them.
fn joins_onto(
    chain: &[pg_sys::Index],
    leaf: pg_sys::Index,
    keys: &[JoinKeyPair],
    filters: &[JoinFilter],
) -> bool {
    keys.iter().any(|k| {
        (k.outer_rti == leaf && chain.contains(&k.inner_rti))
            || (k.inner_rti == leaf && chain.contains(&k.outer_rti))
    }) || filters.iter().any(|(_, rtis)| {
        rtis.contains(&leaf)
            && rtis.len() > 1
            && rtis.iter().all(|r| *r == leaf || chain.contains(r))
    })
}

/// The estimated row count of the join over `rtis`, when the planner costed
/// that join. It did not when `join_collapse_limit` or `from_collapse_limit`
/// pinned the written nesting, or under GEQO. The estimate folds in the
/// selectivity of every restriction on the relations, the search predicates
/// included, and of the join clauses between them.
unsafe fn join_rel_rows(root: *mut pg_sys::PlannerInfo, rtis: &[pg_sys::Index]) -> Option<f64> {
    let mut relids: *mut pg_sys::Bitmapset = std::ptr::null_mut();
    for rti in rtis {
        relids = pg_sys::bms_add_member(relids, *rti as i32);
    }
    let rel = pg_sys::find_join_rel(root, relids);
    pg_sys::bms_free(relids);
    (!rel.is_null()).then(|| (*rel).rows)
}

/// The order a left-deep chain should join `parse_order` in: the pair of
/// relations the planner estimates smallest joined first, then at each step
/// the relation that keeps the joined set smallest. The chosen path's nesting
/// is no guide here, since it also encodes the join strategy the planner
/// picked for its own executor: an index nested loop under a `LIMIT` starts
/// from the relation that supplies the order, and a hash join probes with the
/// largest input. The chain runs as hash joins over full scans whatever the
/// order, so only the sizes of the joined sets matter. Ties keep the written
/// order, and so does the pair. `None` when a step has no candidate that
/// joins onto the chain, or one the planner never costed.
fn estimated_join_order(
    root: *mut pg_sys::PlannerInfo,
    parse_order: &[pg_sys::Index],
    keys: &[JoinKeyPair],
    filters: &[JoinFilter],
) -> Option<Vec<pg_sys::Index>> {
    let parse_index = |rti: pg_sys::Index| parse_order.iter().position(|r| *r == rti);
    let smallest = |candidates: Vec<(f64, Option<usize>, pg_sys::Index)>| {
        candidates
            .into_iter()
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
            .map(|(_, _, rti)| rti)
    };

    let mut pairs = Vec::new();
    for (i, &a) in parse_order.iter().enumerate() {
        for &b in &parse_order[i + 1..] {
            if joins_onto(&[a], b, keys, filters) {
                pairs.push((unsafe { join_rel_rows(root, &[a, b])? }, i, a, b));
            }
        }
    }
    let (_, _, a, b) = pairs
        .into_iter()
        .min_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)))?;
    let mut chain = vec![a, b];
    let mut remaining: Vec<pg_sys::Index> = parse_order
        .iter()
        .copied()
        .filter(|r| !chain.contains(r))
        .collect();

    while !remaining.is_empty() {
        let mut candidates = Vec::new();
        for &rti in &remaining {
            if !joins_onto(&chain, rti, keys, filters) {
                continue;
            }
            let mut joined = chain.clone();
            joined.push(rti);
            candidates.push((
                unsafe { join_rel_rows(root, &joined)? },
                parse_index(rti),
                rti,
            ));
        }
        let next = smallest(candidates)?;
        chain.push(next);
        remaining.retain(|r| *r != next);
    }
    Some(chain)
}

/// The relations a join filter reads. Only a bare `PgExpression` qualifies,
/// the one filter shape the DataFusion lowering takes, and it has to name a
/// relation so the filter can find a join to land on.
fn join_filter_rtis(expr: &JoinLevelExpr) -> Option<Vec<pg_sys::Index>> {
    let JoinLevelExpr::PgExpression { input_vars, .. } = expr else {
        return None;
    };
    let mut rtis: Vec<pg_sys::Index> = input_vars.iter().map(|v| v.rti).collect();
    rtis.sort_unstable();
    rtis.dedup();
    (!rtis.is_empty()).then_some(rtis)
}

/// A join filter with the relations it reads.
type JoinFilter = (JoinLevelExpr, Vec<pg_sys::Index>);

/// Every join filter of a plain inner-join tree.
fn join_filters(plan: &RelNode) -> Vec<JoinFilter> {
    let mut filters = Vec::new();
    plan.apply(|node| {
        if let RelNode::Join(j) = node
            && let Some(filter) = &j.filter
        {
            filters.push((filter.clone(), join_filter_rtis(filter).unwrap_or_default()));
        }
        Ok(TreeNodeRecursion::Continue)
    })
    .expect("collecting join filters cannot fail");
    filters
}

/// Both filters as one `PgExpression`, the only join filter shape the
/// DataFusion lowering takes.
fn and_pg_expressions(a: JoinLevelExpr, b: JoinLevelExpr) -> JoinLevelExpr {
    let (
        JoinLevelExpr::PgExpression {
            pg_node_string: a_string,
            mut input_vars,
            root_id: a_root_id,
        },
        JoinLevelExpr::PgExpression {
            pg_node_string: b_string,
            input_vars: b_vars,
            root_id: b_root_id,
        },
    ) = (a, b)
    else {
        unreachable!("join_filter_rtis admits only PgExpression filters");
    };
    assert_eq!(
        a_root_id, b_root_id,
        "ANDed expressions should always come from the same root"
    );
    let pg_node_string = unsafe {
        let mut list = PgList::<pg_sys::Expr>::new();
        for string in [a_string, b_string] {
            let c_string = CString::new(string).expect("a node string has no NUL byte");
            list.push(pg_sys::stringToNode(c_string.as_ptr().cast_mut()).cast());
        }
        node_to_string_owned(pg_sys::make_andclause(list.into_pg()).cast())
    };
    for var in b_vars {
        if !input_vars
            .iter()
            .any(|v| v.rti == var.rti && v.attno == var.attno)
        {
            input_vars.push(var);
        }
    }
    JoinLevelExpr::PgExpression {
        pg_node_string,
        input_vars,
        root_id: a_root_id,
    }
}

/// Place a join filter at the lowest join that sees every relation it reads.
/// A filter over one relation that sits directly under a join is left out,
/// since the planner keeps that clause in the relation's `baserestrictinfo`,
/// which the scan node enforces or declines on.
fn attach_join_filter(plan: RelNode, filter: JoinLevelExpr, rtis: &[pg_sys::Index]) -> RelNode {
    let within = |side: &RelNode| rtis.iter().all(|r| side.contains_rti(*r));
    let covers = |j: &JoinNode| {
        rtis.iter()
            .all(|r| j.left.contains_rti(*r) || j.right.contains_rti(*r))
    };
    let mut filter = Some(filter);
    plan.transform_down(|node| match node {
        RelNode::Join(mut j) if covers(&j) && !within(&j.left) && !within(&j.right) => {
            let filter = filter.take().expect("a join filter lands on one join");
            j.filter = Some(match j.filter.take() {
                None => filter,
                Some(existing) => and_pg_expressions(existing, filter),
            });
            Ok(Transformed::new(
                RelNode::Join(j),
                true,
                TreeNodeRecursion::Stop,
            ))
        }
        node => Ok(Transformed::no(node)),
    })
    .expect("attaching a join filter cannot fail")
    .data
}

/// Rebuild an all-inner join tree of three or more relations as a left-deep
/// chain in the order of [`estimated_join_order`], so the relations the
/// planner found most selective join first. The parse tree keeps every join
/// key and ON filter. Only the leaf order moves, which is all DataFusion keeps
/// of the tree: its `EliminateCrossJoin` flattens every inner-join subtree
/// into its leaves and rebuilds a left-deep chain from that order. Two
/// relations stay as written, since DataFusion picks the build side from row
/// estimates on its own. Outer, semi, anti, and lateral nodes keep the
/// parse-tree order, as does an order the estimates cannot settle.
/// `path_keys` are the equi-keys the planner path carries beyond the query
/// text. The caller injects them after the rebuild, so here they only tell
/// which relations join onto the chain.
fn order_chain_by_planner_estimates(
    root: *mut pg_sys::PlannerInfo,
    plan: RelNode,
    path_keys: &[JoinKeyPair],
) -> RelNode {
    if !is_plain_inner_tree(&plan) {
        return plan;
    }
    let parse_order: Vec<pg_sys::Index> = plan
        .sources()
        .iter()
        .map(|s| s.scan_info.heap_rti)
        .collect();
    if parse_order.len() < 3 {
        return plan;
    }
    let keys = plan.join_keys();
    let filters = join_filters(&plan);
    let all_keys: Vec<JoinKeyPair> = keys.iter().chain(path_keys).cloned().collect();
    let Some(order) = estimated_join_order(root, &parse_order, &all_keys, &filters) else {
        return plan;
    };
    if order == parse_order {
        return plan;
    }

    let mut scans: HashMap<pg_sys::Index, Box<JoinSource>> = plan
        .sources()
        .into_iter()
        .map(|s| (s.scan_info.heap_rti, Box::new(s.clone())))
        .collect();
    let mut leaves = order.iter().map(|rti| {
        RelNode::Scan(
            scans
                .remove(rti)
                .expect("the estimated order and the parse tree cover the same relations"),
        )
    });
    let first = leaves
        .next()
        .expect("a join path has at least two relations");
    let mut rebuilt = leaves.fold(first, |left, right| {
        RelNode::Join(Box::new(JoinNode {
            join_type: JoinType::Inner,
            left,
            right,
            equi_keys: Vec::new(),
            filter: None,
            subplan_id: None,
            absorbed_search_clauses: Vec::new(),
        }))
    });
    rebuilt.inject_equi_keys(keys);
    filters.into_iter().fold(rebuilt, |tree, (filter, rtis)| {
        attach_join_filter(tree, filter, &rtis)
    })
}

/// Result of a single walk over the cheapest path's `joinrestrictinfo`.
pub struct PathRestrictInfo {
    /// Equi-join keys from directly inspected JoinPaths (`a.id = b.id`).
    equi_keys: Vec<JoinKeyPair>,
    /// Supplemental equality keys found only after traversing a transparent
    /// path wrapper.
    wrapped_equi_keys: Vec<JoinKeyPair>,
    /// Cross-table residuals (transformed via `build_search_filter` after
    /// plan_positions are assigned), together with their planner identity.
    search_clauses: Vec<PathSearchClause>,
    /// First reason the selected path cannot be reconstructed safely. `None`
    /// means every inspected predicate has been accounted for.
    decline_reason: Option<CustomScanBuildError>,
    /// Whether every join-level path node was either inspected directly or
    /// traversed through a known transparent wrapper.
    coverage: PathPredicateCoverage,
}

#[derive(Clone, Copy, Debug)]
enum PathPredicateCoverage {
    Complete,
    Incomplete(pg_sys::NodeTag),
}

#[derive(Clone, Copy, Debug)]
enum EquiKeySource {
    Ignore,
    Direct,
    BehindWrapper,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RestrictInfoOrigin {
    JoinRestrictInfo,
    ParamPathInfo,
}

#[derive(Clone, Copy, Debug)]
struct PathSearchClause {
    clause: *mut pg_sys::Node,
    /// Which planner list this clause was reached through. Only PG15 reads it,
    /// in `overlap`; PG16+ discriminates by `rinfo_serial`. Recorded on every
    /// version anyway so the constructor takes one plain parameter rather than
    /// a cfg-split `origin`/`_origin` pair.
    #[cfg_attr(not(feature = "pg15"), allow(dead_code))]
    origin: RestrictInfoOrigin,
    // PG15 has no planner-assigned RestrictInfo identity to compare.
    #[cfg(not(feature = "pg15"))]
    rinfo_serial: i32,
}

enum PathSearchClauseOverlap {
    Duplicate,
    #[cfg(feature = "pg15")]
    Ambiguous,
}

impl PathSearchClause {
    /// Whether `other` is the same predicate this clause already stands for.
    ///
    /// One predicate can reach the walk twice: through a parent join's
    /// `joinrestrictinfo` and through a child's `ppi_clauses`. Identical
    /// pointers settle that on every version.
    ///
    /// PG16+ then compares `rinfo_serial`, which survives copying, so copies
    /// and genuinely repeated conjuncts are told apart exactly. PG15 has no
    /// such identity and uses `origin` as a proxy - different lists mean one
    /// predicate seen twice, the same list means the query really did ask for
    /// it twice, as a repeated volatile conjunct wants two independent draws.
    /// That proxy assumes the planner never delivers two copies of one clause
    /// through the same list.
    unsafe fn overlap(&self, other: &Self) -> Option<PathSearchClauseOverlap> {
        if std::ptr::eq(self.clause, other.clause) {
            return Some(PathSearchClauseOverlap::Duplicate);
        }

        #[cfg(feature = "pg15")]
        {
            if self.origin == other.origin
                || !pg_sys::equal(self.clause.cast(), other.clause.cast())
            {
                return None;
            }

            if pg_sys::contain_volatile_functions(other.clause) {
                Some(PathSearchClauseOverlap::Ambiguous)
            } else {
                Some(PathSearchClauseOverlap::Duplicate)
            }
        }

        #[cfg(not(feature = "pg15"))]
        {
            (self.rinfo_serial == other.rinfo_serial).then_some(PathSearchClauseOverlap::Duplicate)
        }
    }
}

impl PathRestrictInfo {
    fn decline(&mut self, reason: CustomScanBuildError) {
        self.decline_reason.get_or_insert(reason);
    }

    fn mark_incomplete(&mut self, tag: pg_sys::NodeTag) {
        if matches!(self.coverage, PathPredicateCoverage::Complete) {
            self.coverage = PathPredicateCoverage::Incomplete(tag);
        }
    }
}

/// Result of validating the selected lower path's join-predicate inventory.
pub enum JoinPathPredicateCheck {
    /// Carries the walk that proved coverage. `extract_join_tree_from_parse`
    /// consumes it rather than re-walking, so the classification the decision
    /// was made on is the one the plan is built from.
    Complete(PathRestrictInfo),
    Unsupported(CustomScanBuildError),
    IncompletePath(pg_sys::NodeTag),
}

const NON_COLUMNAR_PREDICATE: &str = "join predicates must reference columnar indexed fields";

/// Walk `input_rel.cheapest_total_path` once, traversing transparent wrappers
/// and classifying every `joinrestrictinfo` and `ppi_clauses` entry as an
/// equi-join key, a supported cross-table predicate, or a specific decline.
///
/// Collects explicit `JOIN ... ON` clause nodes from the parse tree (`root->parse->jointree`)
/// so that inner-join ON conditions (which PostgreSQL marks `is_pushed_down = true`) can be
/// distinguished from WHERE-clause conditions and kept off `info.search_clauses`.
///
/// For LEFT/RIGHT JOINs, ON-clause predicates (`is_pushed_down=false`)
/// affect matching and NULL-extension semantics - they cannot be
/// correctly applied as post-join filters, so the DataFusion path declines.
fn analyze_join_path_restrictinfo(
    root: *mut pg_sys::PlannerInfo,
    path: *mut pg_sys::Path,
    sources: &[SourceContext],
) -> PathRestrictInfo {
    let mut info = PathRestrictInfo {
        equi_keys: Vec::new(),
        wrapped_equi_keys: Vec::new(),
        search_clauses: Vec::new(),
        decline_reason: None,
        coverage: PathPredicateCoverage::Complete,
    };
    let mut on_clauses = Vec::new();
    if !root.is_null()
        && unsafe { !(*root).parse.is_null() && !(*(*root).parse).jointree.is_null() }
    {
        collect_on_clause_nodes(unsafe { (*(*root).parse).jointree.cast() }, &mut on_clauses);
    }
    if !path.is_null() {
        let cx = PathWalkContext {
            root,
            sources,
            on_clauses: &on_clauses,
        };
        walk_path_restrictinfo(&cx, path, false, &mut info);
    }
    info
}

struct PathWalkContext<'a> {
    root: *mut pg_sys::PlannerInfo,
    sources: &'a [SourceContext],
    on_clauses: &'a [*mut pg_sys::Node],
}

unsafe fn classify_path_restrictinfo(
    cx: &PathWalkContext<'_>,
    restrictinfo: *mut pg_sys::List,
    equi_key_source: EquiKeySource,
    origin: RestrictInfoOrigin,
    info: &mut PathRestrictInfo,
) {
    let restrict_list = PgList::<pg_sys::RestrictInfo>::from_pg(restrictinfo);
    let root_id = PlannerRootId::from(cx.root);

    for ri in restrict_list.iter_ptr() {
        let clause = (*ri).clause as *mut pg_sys::Node;
        if clause.is_null() {
            continue;
        }

        // No ParamListInfo binding for DataFusion join predicates; see
        // apply_search_filter_or_decline.
        if clause.contains_extern_param() {
            info.decline(
                "generic prepared-plan parameters in join predicates are not supported".into(),
            );
            continue;
        }

        // 1. Equi-join key?
        if (*clause).type_ == pg_sys::NodeTag::T_OpExpr
            && let Some(key) =
                try_extract_one_equi_key(clause as *mut pg_sys::OpExpr, cx.sources, root_id)
        {
            let destination = match equi_key_source {
                EquiKeySource::Ignore => None,
                EquiKeySource::Direct => Some(&mut info.equi_keys),
                EquiKeySource::BehindWrapper => Some(&mut info.wrapped_equi_keys),
            };
            if let Some(destination) = destination {
                let dup = destination.iter().any(|k| {
                    (k.outer_rti == key.outer_rti
                        && k.outer_attno == key.outer_attno
                        && k.inner_rti == key.inner_rti
                        && k.inner_attno == key.inner_attno)
                        || (k.outer_rti == key.inner_rti
                            && k.outer_attno == key.inner_attno
                            && k.inner_rti == key.outer_rti
                            && k.inner_attno == key.outer_attno)
                });
                if !dup {
                    destination.push(key);
                }
            }
            continue;
        }

        // 2. Cross-table predicate?
        // Covers both @@@ predicates and non-@@@ cross-table predicates
        // (like `b.id > 5`) that reference fast fields and can be translated.
        //
        // For ON-clause predicates (is_pushed_down=false for outer joins, or
        // matching an explicit join.quals conjunct from the parse tree for inner
        // joins), they are handled in JoinNode.filter during join execution.
        // They must NOT be added to `info.search_clauses`, which are post-join
        // filters applied above the entire join tree.
        //
        // Single-table @@@ predicates (rtis.len() == 1) are already handled
        // via baserestrictinfo in build_scan_node - they don't appear here
        // under normal planning. If one does, reject the path rather than risk
        // double-applying it.
        let is_on_clause = !(*ri).is_pushed_down
            || cx
                .on_clauses
                .iter()
                .any(|&on_node| nodes_equal_modulo_commutation(clause, on_node));
        if is_on_clause && !expr_contains_search_predicate(clause) {
            // ON-clause predicate (for inner or outer join) - handled in JoinNode.filter during
            // join execution. Decline only if columns are not columnar fields.
            if !all_vars_are_fast_fields_for_agg(cx.root, clause, cx.sources) {
                info.decline(unreadable_expr(clause, cx.sources, NON_COLUMNAR_PREDICATE));
            }
            continue;
        }

        let rtis = clause.collect_rtis();
        if !rtis.is_empty() {
            let has_search = expr_contains_search_predicate(clause);
            let acceptable = if has_search {
                true // build_search_filter will validate the full tree
            } else {
                all_vars_are_fast_fields_for_agg(cx.root, clause, cx.sources)
            };
            if acceptable {
                let candidate = PathSearchClause {
                    clause,
                    origin,
                    #[cfg(not(feature = "pg15"))]
                    rinfo_serial: (*ri).rinfo_serial,
                };
                let overlap = info
                    .search_clauses
                    .iter()
                    .find_map(|existing| existing.overlap(&candidate));

                match overlap {
                    Some(PathSearchClauseOverlap::Duplicate) => continue,
                    #[cfg(feature = "pg15")]
                    Some(PathSearchClauseOverlap::Ambiguous) => {
                        info.decline(
                            "a volatile join predicate cannot be reconstructed safely on PostgreSQL 15"
                                .into(),
                        );
                        continue;
                    }
                    None => {}
                }

                info.search_clauses.push(candidate);
                continue;
            } else {
                info.decline(unreadable_expr(clause, cx.sources, NON_COLUMNAR_PREDICATE));
                continue;
            }
        }

        // 3. Unhandled
        info.decline(
            "the selected lower join path contains a predicate that cannot be classified".into(),
        );
    }
}

fn walk_path_restrictinfo(
    cx: &PathWalkContext<'_>,
    path: *mut pg_sys::Path,
    behind_transparent_wrapper: bool,
    info: &mut PathRestrictInfo,
) {
    if path.is_null() {
        return;
    }

    // Parameterized nested-loop clauses can be removed from the parent
    // JoinPath.joinrestrictinfo once the inner path enforces them. Inventory
    // ppi_clauses at every path node before following wrappers or children.
    let param_info = unsafe { (*path).param_info };
    if !param_info.is_null() {
        // PostgreSQL marks WHERE and INNER JOIN clauses is_pushed_down=true, so
        // the conservative `false` still accepts inner-join residuals; it
        // rejects only outer-join ON clauses, which would change NULL-extension
        // semantics as a post-join filter.
        //
        // Equality keys come from the retained query tree, so ppi equalities are
        // coverage-only - recording them would add transitively redundant keys
        // to a multi-table join. Residual ppi clauses are still retained.
        unsafe {
            classify_path_restrictinfo(
                cx,
                (*param_info).ppi_clauses,
                EquiKeySource::Ignore,
                RestrictInfoOrigin::ParamPathInfo,
                info,
            );
        }
    }

    if let Some(subpath) = transparent_path_subpath(path) {
        if subpath.is_null() || subpath == path {
            info.mark_incomplete(unsafe { (*path).type_ });
            return;
        }
        walk_path_restrictinfo(cx, subpath, true, info);
        return;
    }

    if let Some(subpath) = unsafe { semijoin_unique_subpath(cx.root, path) } {
        walk_path_restrictinfo(cx, subpath, behind_transparent_wrapper, info);
        return;
    }

    let tag = unsafe { (*path).type_ };
    let is_join_path = matches!(
        tag,
        pg_sys::NodeTag::T_NestPath | pg_sys::NodeTag::T_MergePath | pg_sys::NodeTag::T_HashPath
    );
    if !is_join_path {
        // Base-relation paths are leaves for this inventory; their predicates
        // are covered separately by baserestrictinfo. A non-transparent path
        // over a join relation is opaque and cannot be reconstructed safely.
        let parent = unsafe { (*path).parent };
        if !parent.is_null() && unsafe { pg_sys::bms_num_members((*parent).relids) } > 1 {
            info.mark_incomplete(tag);
        }
        return;
    }

    let join_path = unsafe { &*(path as *mut pg_sys::JoinPath) };
    let source_type = if behind_transparent_wrapper {
        EquiKeySource::BehindWrapper
    } else {
        EquiKeySource::Direct
    };

    unsafe {
        classify_path_restrictinfo(
            cx,
            join_path.joinrestrictinfo,
            source_type,
            RestrictInfoOrigin::JoinRestrictInfo,
            info,
        );
    }

    walk_path_restrictinfo(
        cx,
        join_path.outerjoinpath,
        behind_transparent_wrapper,
        info,
    );
    walk_path_restrictinfo(
        cx,
        join_path.innerjoinpath,
        behind_transparent_wrapper,
        info,
    );
}

/// Skip semijoin RHS deduplication when inventorying join predicates.
/// Deduplication adds no predicate; the parse tree supplies the semijoin type.
/// Ordinary DISTINCT and aggregation must remain opaque.
#[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18"))]
unsafe fn semijoin_unique_subpath(
    _root: *mut pg_sys::PlannerInfo,
    path: *mut pg_sys::Path,
) -> Option<*mut pg_sys::Path> {
    // Before PostgreSQL 19 `UniquePath` exists only for this; DISTINCT uses
    // `UpperUniquePath`.
    ((*path).type_ == pg_sys::NodeTag::T_UniquePath)
        .then(|| (*(path as *mut pg_sys::UniquePath)).subpath)
}

#[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
unsafe fn semijoin_unique_subpath(
    root: *mut pg_sys::PlannerInfo,
    path: *mut pg_sys::Path,
) -> Option<*mut pg_sys::Path> {
    let subpath = match (*path).type_ {
        pg_sys::NodeTag::T_UniquePath => (*(path as *mut pg_sys::UniquePath)).subpath,
        pg_sys::NodeTag::T_AggPath => (*(path as *mut pg_sys::AggPath)).subpath,
        _ => return None,
    };
    let parent = (*path).parent;
    if parent.is_null() || pg_sys::bms_num_members((*parent).relids) < 2 {
        return None;
    }
    let join_rel = pg_sys::find_join_rel(root, (*parent).relids);
    if join_rel.is_null() || (*join_rel).unique_rel.is_null() {
        return None;
    }
    let unique_rel = (*join_rel).unique_rel;
    // `create_partial_unique_paths` gives the worker relation the final unique
    // relation's target. DISTINCT and eager aggregation have their own targets.
    (parent == unique_rel || (*parent).reltarget == (*unique_rel).reltarget).then_some(subpath)
}

/// Validate that the selected lower path has complete, supported
/// join-predicate coverage.
///
/// `path` must still be owned by a live pathlist. Upper-rel `add_path` calls
/// pfree the paths they dominate, so a lower rel's `cheapest_total_path` is
/// not a safe handle once later planner stages have run.
pub fn check_join_path_predicates(
    root: *mut pg_sys::PlannerInfo,
    path: *mut pg_sys::Path,
    sources: &[SourceContext],
) -> JoinPathPredicateCheck {
    let info = analyze_join_path_restrictinfo(root, path, sources);
    match info.coverage {
        PathPredicateCoverage::Incomplete(tag) => JoinPathPredicateCheck::IncompletePath(tag),
        PathPredicateCoverage::Complete if let Some(reason) = info.decline_reason => {
            JoinPathPredicateCheck::Unsupported(reason)
        }
        PathPredicateCoverage::Complete => JoinPathPredicateCheck::Complete(info),
    }
}

/// Build-phase context for translating PG expression trees to [`FilterExpr`].
/// The variant determines how leaf nodes are resolved: HAVING matches
/// `T_Aggref`/`T_Var` against the targetlist; FILTER matches `T_Var` against
/// source tables via `plan_position`.
pub enum FilterExprBuildContext<'a> {
    Having {
        /// Planner-only; HAVING aggregates are matched by whole-`Aggref` equality.
        extracted_target: &'a ExtractedDataFusionTarget,
        plan: &'a crate::postgres::customscan::joinscan::build::RelNode,
        outer_root_id: crate::postgres::customscan::joinscan::build::PlannerRootId,
    },
    Filter {
        root: *mut pg_sys::PlannerInfo,
        sources: &'a [SourceContext],
        plan: &'a crate::postgres::customscan::joinscan::build::RelNode,
        outer_root_id: crate::postgres::customscan::joinscan::build::PlannerRootId,
    },
}

impl FilterExprBuildContext<'_> {
    fn resolve_var(&self, rti: pg_sys::Index, attno: pg_sys::AttrNumber) -> Option<usize> {
        let (plan, root_id) = match self {
            Self::Having {
                plan,
                outer_root_id,
                ..
            }
            | Self::Filter {
                plan,
                outer_root_id,
                ..
            } => (*plan, *outer_root_id),
        };
        plan.plan_position(root_id, rti, attno)
    }
}

impl FilterExpr {
    /// Preserve NUMERIC constants exactly instead of rounding through f64.
    /// Unsupported precision/scale and special values fall back to Postgres.
    fn numeric_literal(text: &str) -> Option<Self> {
        let decimal = text.parse::<BigDecimal>().ok()?.normalized();
        let (_, scale) = decimal.as_bigint_and_exponent();
        if !(-38..=38).contains(&scale) {
            return None;
        }
        let scale = scale.max(0);
        let (coefficient, _) = decimal.with_scale(scale).as_bigint_and_exponent();
        let value = coefficient.to_string();
        if value.trim_start_matches('-').len() > 38 {
            return None;
        }
        Some(Self::LitDecimal {
            value,
            scale: scale as i8,
        })
    }

    /// Translate a Postgres expression node tree into a serializable [`FilterExpr`].
    /// HAVING resolves `T_Aggref` -> `AggRef` and `T_Var` -> `GroupRef`;
    /// FILTER resolves `T_Var` -> `ColumnRef`. Interior nodes are context-agnostic.
    pub fn from_pg_node(node: *mut pg_sys::Node, ctx: &FilterExprBuildContext<'_>) -> Option<Self> {
        if node.is_null() {
            return None;
        }

        if unsafe { SearchPredicate::from_node(node) }.is_some() {
            // Search predicates are row-level, so they only make sense in FILTER.
            let FilterExprBuildContext::Filter { root, plan, .. } = ctx else {
                return None;
            };
            return unsafe { Self::search_tag(*root, plan, node) };
        }

        let tag = unsafe { (*node).type_ };

        match tag {
            pg_sys::NodeTag::T_List => {
                // Postgres sometimes wraps quals in an implicit-AND List.
                // Translate each element and combine with AND (collapsing
                // single-element lists to avoid a redundant And wrapper).
                let list = unsafe { PgList::<pg_sys::Node>::from_pg(node as *mut pg_sys::List) };
                let mut children = Vec::new();
                for item in list.iter_ptr() {
                    children.push(Self::from_pg_node(item, ctx)?);
                }
                if children.len() == 1 {
                    return children.into_iter().next();
                }
                Some(Self::And(children))
            }
            pg_sys::NodeTag::T_Aggref => {
                // Only meaningful in the HAVING context. Match this Aggref to
                // an aggregate already extracted into the targetlist, so the
                // translated expression can reference `agg_{idx}` columns at
                // exec time.
                //
                // `havingQual` holds its own copy of the Aggref, so match by
                // `equal`, which covers FILTER, DISTINCT, and aggregate ORDER BY.
                let FilterExprBuildContext::Having {
                    extracted_target, ..
                } = ctx
                else {
                    return None;
                };
                unsafe { extracted_target.aggregate_index(node) }.map(Self::AggRef)
            }
            pg_sys::NodeTag::T_Var => {
                // A plain column reference. HAVING can only reference group
                // columns (any other Var would be a planner bug); FILTER can
                // reference any column on the source tables, which we resolve
                // by field name via the fast-field metadata.
                let var = node as *mut pg_sys::Var;
                let rti = unsafe { (*var).varno } as pg_sys::Index;
                let attno = unsafe { (*var).varattno };
                let pp = ctx.resolve_var(rti, attno)?;

                match ctx {
                    FilterExprBuildContext::Filter { sources, .. } => {
                        // A NUMERIC fast field is read in its storage encoding
                        // (scaled integers or decimal bytes), which a native
                        // comparison would misread: decline (#6792).
                        if unsafe { (*var).vartype } == pg_sys::NUMERICOID {
                            return None;
                        }
                        let source = sources.iter().find(|s| s.heap_rti == rti)?;
                        let field_name = source
                            .resolve_fast_field(ResTarget::Attno(attno), Access::Scalar)
                            .map(|r| r.field.name())
                            .or_else(|| source.get_attname(attno).map(|n| n.into_inner()))?;
                        Some(Self::ColumnRef(FilterColumnRef {
                            plan_position: pp,
                            rti: source.heap_rti,
                            attno,
                            field_name,
                        }))
                    }
                    FilterExprBuildContext::Having {
                        extracted_target, ..
                    } => extracted_target
                        .targetlist()
                        .group_columns
                        .iter()
                        .position(|gc| gc.plan_position == pp && gc.attno == attno)
                        .map(Self::GroupRef),
                }
            }
            pg_sys::NodeTag::T_Const => {
                let c = unsafe { &*(node as *mut pg_sys::Const) };
                if c.constisnull {
                    // NULL literals in HAVING/FILTER are unusual; don't try
                    // to synthesize a typed NULL - bail and fall back to PG.
                    return None;
                }
                let typoid = c.consttype;
                let datum = c.constvalue;
                match typoid {
                    pg_sys::INT2OID => {
                        let i: Option<i16> = unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Some(Self::LitInt(i? as i64))
                    }
                    pg_sys::INT4OID => {
                        let i: Option<i32> = unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Some(Self::LitInt(i? as i64))
                    }
                    pg_sys::INT8OID => {
                        let i: Option<i64> = unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Some(Self::LitInt(i?))
                    }
                    pg_sys::FLOAT4OID => {
                        let f: Option<f32> = unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Some(Self::LitFloat(f? as f64))
                    }
                    pg_sys::FLOAT8OID => {
                        let f: Option<f64> = unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Some(Self::LitFloat(f?))
                    }
                    pg_sys::NUMERICOID => {
                        let n: Option<pgrx::AnyNumeric> =
                            unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Self::numeric_literal(&n?.to_string())
                    }
                    pg_sys::BOOLOID => {
                        let b: Option<bool> = unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Some(Self::LitBool(b?))
                    }
                    pg_sys::TEXTOID | pg_sys::VARCHAROID => {
                        let s: Option<String> =
                            unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Some(Self::LitString(s?))
                    }
                    pg_sys::UUIDOID => {
                        let uuid: Option<pgrx::Uuid> =
                            unsafe { pgrx::FromDatum::from_datum(datum, false) };
                        Some(Self::LitUuid(*uuid?.as_bytes()))
                    }
                    _ => None,
                }
            }
            pg_sys::NodeTag::T_OpExpr => {
                let op = unsafe { &*(node as *mut pg_sys::OpExpr) };
                let args = unsafe { PgList::<pg_sys::Node>::from_pg(op.args) };
                if args.len() != 2 {
                    return None;
                }
                let left = Self::from_pg_node(args.get_ptr(0)?, ctx)?;
                let right = Self::from_pg_node(args.get_ptr(1)?, ctx)?;

                let opname_ptr = unsafe { pg_sys::get_opname(op.opno) };
                if opname_ptr.is_null() {
                    return None;
                }
                let opname = unsafe { std::ffi::CStr::from_ptr(opname_ptr) }
                    .to_str()
                    .ok()?;
                let having_op = match opname {
                    "=" => CompareOp::Eq,
                    "<>" | "!=" => CompareOp::NotEq,
                    "<" => CompareOp::Lt,
                    "<=" => CompareOp::LtEq,
                    ">" => CompareOp::Gt,
                    ">=" => CompareOp::GtEq,
                    _ => return None,
                };

                Some(Self::BinOp {
                    left: Box::new(left),
                    op: having_op,
                    right: Box::new(right),
                })
            }
            pg_sys::NodeTag::T_NullTest => {
                let nt = unsafe { &*(node as *mut pg_sys::NullTest) };
                let arg = Self::from_pg_node(nt.arg as *mut pg_sys::Node, ctx)?;
                if nt.nulltesttype == pg_sys::NullTestType::IS_NULL {
                    Some(Self::IsNull(Box::new(arg)))
                } else {
                    Some(Self::IsNotNull(Box::new(arg)))
                }
            }
            pg_sys::NodeTag::T_BoolExpr => {
                let bexpr = unsafe { &*(node as *mut pg_sys::BoolExpr) };
                let args = unsafe { PgList::<pg_sys::Node>::from_pg(bexpr.args) };
                let mut children = Vec::new();
                for arg in args.iter_ptr() {
                    children.push(Self::from_pg_node(arg, ctx)?);
                }
                match bexpr.boolop {
                    pg_sys::BoolExprType::AND_EXPR => Some(Self::And(children)),
                    pg_sys::BoolExprType::OR_EXPR => Some(Self::Or(children)),
                    pg_sys::BoolExprType::NOT_EXPR => {
                        if children.len() == 1 {
                            Some(Self::Not(Box::new(children.into_iter().next()?)))
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            }
            pg_sys::NodeTag::T_RelabelType => {
                let relabel = unsafe { &*(node as *mut pg_sys::RelabelType) };
                Self::from_pg_node(relabel.arg as *mut pg_sys::Node, ctx)
            }
            _ => None,
        }
    }

    unsafe fn search_tag(
        root: *mut pg_sys::PlannerInfo,
        plan: &RelNode,
        node: *mut pg_sys::Node,
    ) -> Option<Self> {
        // Must reference exactly one relation (the lhs Var, ctid and row args all share it).
        let rtis = node.collect_rtis();
        if rtis.len() != 1 {
            return None;
        }
        let rti = *rtis.iter().next()?;

        let source = plan
            .output_sources()
            .into_iter()
            .find(|s| s.contains_rti(rti))?;
        let pred = unsafe { extract_single_table_predicate(root, rti, &source.scan_info, node) }?;
        // Tagged queries compile via `SearchIndexReader::compile_match_weight`,
        // which does not thread an `ExprContext` for per-row heap filter evaluation.
        if pred.query.has_heap_filters() {
            return None;
        }

        Some(Self::SearchTag {
            plan_position: source.plan_position,
            predicate: Box::new(pred),
        })
    }
}

/// Validate that at least one table in the join has a ParadeDB index.
pub fn has_any_paradedb_index(sources: &[SourceContext]) -> bool {
    sources.iter().any(|s| s.indexrel().is_some())
}

/// Validate that all tables in the join have a ParadeDB index.
/// Required because DataFusion needs to scan all tables via `PgSearchTableProvider`.
pub fn all_have_paradedb_index(sources: &[SourceContext]) -> bool {
    sources.iter().all(|s| s.indexrel().is_some())
}

/// Resolve `attno` as a fast field on `(heaprel, indexrel)` and add it to
/// `source`'s scan info. Returns `Err` with a contextual error message if
/// the column isn't a fast field.
///
/// `describe` is invoked lazily to build the column-identifier portion of
/// the error message - typically `"GROUP BY column 'foo' (attno=3)"` - so
/// each caller can carry whatever context the user will recognise.
unsafe fn require_fast_field(
    source: &mut JoinSource,
    context: &SourceContext,
    attno: pg_sys::AttrNumber,
    describe: impl FnOnce() -> String,
) -> Result<(), CustomScanBuildError> {
    match context.resolve_fast_field(ResTarget::Attno(attno), Access::Scalar) {
        Some(resolved) => {
            source.scan_info.add_field(attno, resolved.field);
            Ok(())
        }
        None => {
            let reason = format!("{} is not columnar", describe());
            Err(context.unreadable(ResTarget::Attno(attno), reason))
        }
    }
}

/// Resolve a column known by its index field name and add it to `source`'s
/// scan info. A dotted name is a JSON sub-field: it shares the parent column's
/// attno but is stored under its own name, so the name lookup runs first. The
/// attno lookup then covers plain columns, and the name lookup runs once more
/// as a backup before declaring failure. `describe` names the column for the
/// error, the same contract as [`require_fast_field`].
unsafe fn require_named_fast_field(
    source: &mut JoinSource,
    context: &SourceContext,
    attno: pg_sys::AttrNumber,
    field_name: &str,
    describe: impl FnOnce() -> String,
) -> Result<(), CustomScanBuildError> {
    if field_name.contains('.')
        && let Some(resolved) =
            context.resolve_fast_field(ResTarget::Field(field_name), Access::Any)
    {
        source.scan_info.add_field_by_name(attno, resolved.field);
        return Ok(());
    }
    if let Some(resolved) = context.resolve_fast_field(
        ResTarget::Attno(attno as pg_sys::AttrNumber),
        Access::Scalar,
    ) {
        source.scan_info.add_field(attno, resolved.field);
        return Ok(());
    }
    if let Some(resolved) = context.resolve_fast_field(ResTarget::Field(field_name), Access::Any) {
        source.scan_info.add_field_by_name(attno, resolved.field);
        return Ok(());
    }
    let reason = format!("{} is not columnar", describe());
    Err(context.unreadable(ResTarget::Field(field_name), reason))
}

/// Populate the `fields` on each `JoinSource` in the `RelNode` tree based on
/// columns referenced in the target list (GROUP BY + aggregate arguments), the
/// fields `pdb.agg()` specs read, and join keys. Without this,
/// `PgSearchTableProvider` exposes an empty schema.
pub unsafe fn populate_required_fields(
    plan: &mut RelNode,
    targetlist: &super::join_targetlist::JoinAggregateTargetList,
    multi_table_clauses: &[*mut pg_sys::Expr],
) -> Result<(), CustomScanBuildError> {
    // `(plan_position, attno)` rather than `(rti, attno)`: rti is only
    // unique within a single PlannerInfo, and SubPlan-derived sources
    // run under their own sub-PlannerInfo. They can share an rti with
    // the outer scan, so an `(rti, attno)` lookup matches the wrong
    // source. plan_position is unique per `RelNode::Scan` in the tree.
    let join_key_projections = plan.join_key_projections();

    // Collect Var references from multi-table predicate clauses so their
    // columns are registered in the PgSearchTableProvider schema.
    let multi_table_vars: Vec<crate::postgres::node::VarRef> = multi_table_clauses
        .iter()
        .flat_map(|&clause| clause.collect_var_refs(false))
        .collect();
    let multi_table_var_positions: Vec<(usize, pg_sys::AttrNumber)> = multi_table_vars
        .iter()
        .filter_map(|var_ref| {
            plan.output_sources()
                .into_iter()
                .find(|s| s.contains_rti(var_ref.rti))
                .map(|source| (source.plan_position, var_ref.attno))
        })
        .collect();

    let join_filter_vars = plan.filter_input_vars();

    let mut sources = plan.sources_mut();

    for source in sources.iter_mut() {
        let context = source.to_source_context();

        // Always add Ctid so the provider schema is never empty (needed for COUNT(*))
        source.scan_info.add_field(
            pg_sys::SelfItemPointerAttributeNumber as pg_sys::AttrNumber,
            WhichFastField::Ctid,
        );

        // GROUP BY columns. The JSON sub-field fallback is a special case:
        // `metadata->>'category'` resolves to the parent JSON column's attno
        // but Tantivy stores the sub-field with a dotted name, so we look it
        // up by name as a backup before declaring failure.
        for gc in &targetlist.group_columns {
            // Match by plan_position - the targetlist already carries it
            // resolved at extraction, so this is a single equality check
            // and immune to rti-aliasing across sub-PlannerInfos.
            if source.plan_position != gc.plan_position {
                continue;
            }
            require_named_fast_field(source, &context, gc.attno, &gc.field_name, || {
                format!("GROUP BY column '{}' (attno={})", gc.field_name, gc.attno)
            })?;
        }

        // Aggregate arguments - match by plan_position. A vector distance reads the source's
        // vector score, which the scan computes rather than a fast field it stores.
        for agg in &targetlist.aggregates {
            for r in &agg.field_refs {
                if source.plan_position != r.plan_position {
                    continue;
                }
                if let super::join_targetlist::AggKind::VectorDistance(_) = agg.agg_kind {
                    source
                        .scan_info
                        .add_field(0, WhichFastField::vector_score());
                } else {
                    let attno = r.attno;
                    let field_name = &r.field_name;
                    require_fast_field(source, &context, attno, || {
                        format!("aggregate argument '{}' (attno={attno})", field_name)
                    })?;
                }
            }
        }

        // Aggregate ORDER BY clauses (e.g. STRING_AGG(col, ',' ORDER BY col2)
        // needs col2 as a fast field).
        for agg in &targetlist.aggregates {
            for ob in &agg.order_by {
                if source.plan_position == ob.plan_position {
                    require_fast_field(source, &context, ob.attno, || {
                        format!("aggregate ORDER BY column '{}'", ob.field_name)
                    })?;
                }
            }
        }

        // Aggregate FILTER clauses - match by plan_position and register by
        // stored attno so aliased fast fields are resolved through the index
        // mapping rather than looked up by heap column name.
        for agg in &targetlist.aggregates {
            let Some(ref filter) = agg.filter else {
                continue;
            };
            for FilterColumnRef {
                plan_position,
                attno,
                field_name,
                ..
            } in filter.collect_column_refs()
            {
                if source.plan_position != plan_position {
                    continue;
                }
                require_fast_field(source, &context, attno, || {
                    format!("FILTER column '{field_name}' (attno={attno})")
                })?;
            }
        }

        // Join keys - MUST be resolvable; otherwise PgSearchTableProvider
        // would have no data columns and produce empty RecordBatches.
        for &(plan_position, attno) in &join_key_projections {
            if source.plan_position == plan_position {
                require_fast_field(source, &context, attno, || {
                    format!("join key (plan_position={plan_position}, attno={attno})")
                })?;
            }
        }

        // Multi-table predicate columns - cross-table expressions like
        // `b.id > 5` that DataFusion evaluates at join time.
        for &(plan_position, attno) in &multi_table_var_positions {
            if source.plan_position == plan_position {
                require_fast_field(source, &context, attno, || {
                    format!("multi-table predicate column (attno={attno})")
                })?;
            }
        }

        // Join filter columns (from JoinNode.filter)
        for &(rti, attno) in &join_filter_vars {
            if source.contains_rti(rti) {
                require_fast_field(source, &context, attno, || {
                    format!("join filter column (attno={attno})")
                })?;
            }
        }

        // `pdb.agg()` names index fields, which can be aliases of a column, so
        // they register by name. Last, so a column the join needs under its own
        // name is registered by attno first and an alias of it adds a second
        // entry instead of taking its place.
        for field in targetlist.pdb_agg_field_refs() {
            if source.plan_position != field.plan_position {
                continue;
            }
            let resolved = context
                .resolve_fast_field(ResTarget::Field(&field.field_name), Access::Any)
                .ok_or_else(|| format!("pdb.agg field '{}' is not columnar", field.field_name))?;
            source
                .scan_info
                .add_field_by_name(field.attno, resolved.field);
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Cross-table @@@ predicate extraction for AggregateScan
// ---------------------------------------------------------------------------

/// Check if all Var references in an expression are fast fields, using
/// `JoinAggSource` metadata (aggregate scan variant of the JoinScan
/// `all_vars_are_fast_fields_recursive`).
unsafe fn all_vars_are_fast_fields_for_agg(
    root: *mut pg_sys::PlannerInfo,
    node: *mut pg_sys::Node,
    sources: &[SourceContext],
) -> bool {
    let vars = node.collect_var_refs(false);

    for var_ref in vars {
        let mut source_found = false;
        for source in sources {
            if source.heap_rti == var_ref.rti {
                if source
                    .resolve_fast_field(
                        ResTarget::Attno(var_ref.attno as pg_sys::AttrNumber),
                        Access::Scalar,
                    )
                    .is_none()
                {
                    return false;
                }
                source_found = true;
                break;
            }
        }
        if !source_found
            && let Some(unnest_info) =
                crate::postgres::customscan::joinscan::build::try_extract_lateral_unnest(
                    root,
                    FunctionRti(var_ref.rti),
                )
            && sources
                .iter()
                .any(|s| s.heap_rti == unnest_info.source_rti.0)
        {
            source_found = true;
        }
        if !source_found {
            return false;
        }
    }

    true
}

/// Transform collected cross-table clause pointers into a `JoinLevelExpr`
/// tree by delegating to JoinScan's `transform_to_search_expr` via a
/// temporary `JoinCSClause`. After plan_positions have been assigned,
/// `plan.sources()` returns `&[&JoinSource]` - the same type JoinScan uses -
/// so the shared function works directly.
///
/// Returns `(filter_expr, search_predicates, multi_table_predicates, multi_table_clauses)`.
unsafe fn build_search_filter(
    root: *mut pg_sys::PlannerInfo,
    clauses: &[*mut pg_sys::Node],
    _sources: &[SourceContext],
    plan: &RelNode,
) -> Option<SearchFilterResult> {
    use crate::postgres::customscan::joinscan::predicate::transform_to_search_expr;

    // Predicate clauses are outer-query expressions.  Use only output-visible
    // sources so lifted SubPlan RTIs cannot shadow an outer relation with the
    // same RTI value.
    let sources = plan.output_sources();

    // Reject clauses that reference the non-preserved side of a Semi/Anti
    // join - those columns are projected away before any post-join filter
    // applies, so the filter would refer to columns missing from the
    // output schema. Triggered when sublink pull-up creates a Semi/Anti
    // join with a residual cross-table predicate against the inner side.
    let output_rtis: crate::api::HashSet<pg_sys::Index> = plan.output_rtis().into_iter().collect();
    for &clause in clauses {
        let clause_rtis = clause.collect_rtis();
        if let Some(rti) = clause_rtis.iter().find(|r| !output_rtis.contains(r)) {
            pgrx::debug1!(
                "agg-on-join: declining; cross-table predicate references RTI {} \
                 (non-preserved Semi/Anti side)",
                rti
            );
            return None;
        }
    }

    let mut multi_table_clauses: Vec<*mut pg_sys::Expr> = Vec::new();
    let mut expr_trees: Vec<JoinLevelExpr> = Vec::new();

    for &clause in clauses {
        // If any clause can't be fully transformed, bail out.
        // Returning None causes the caller to decline the DataFusion path;
        // silently omitting any one clause would compute incorrect rows.
        let expr =
            transform_to_search_expr(root, clause, &sources, Some(plan), &mut multi_table_clauses)?;
        expr_trees.push(expr);
    }

    if expr_trees.is_empty() {
        return None;
    }

    let final_expr = if expr_trees.len() == 1 {
        expr_trees.pop().unwrap()
    } else {
        JoinLevelExpr::And(expr_trees)
    };

    Some((final_expr, multi_table_clauses))
}

/// Walk a parse-tree expression (typically `FromExpr.quals`) and collect
/// cross-table clause pointers. Flattens top-level AND conjuncts and
/// selects those that reference >1 relation (either @@@ or non-@@@ with fast fields).
fn collect_cross_table_search_quals(node: *mut pg_sys::Node, clauses: &mut Vec<*mut pg_sys::Node>) {
    let mut conjuncts = Vec::new();
    collect_implicit_and_conjuncts(node, &mut conjuncts);

    for conjunct in conjuncts {
        // Keep cross-table conjuncts (both @@@ and non-@@@). Single-table
        // conjuncts are already owned by the corresponding baserestrictinfo.
        let rtis = conjunct.collect_rtis();
        if rtis.len() > 1 {
            clauses.push(conjunct);
        }
    }
}

/// Walk the parse tree's jointree and collect all conjuncts from explicit `JOIN ... ON` clauses.
///
/// In PostgreSQL, inner-join ON clauses have `is_pushed_down = true` on their `RestrictInfo`s,
/// making them indistinguishable from WHERE-clause conjuncts by `is_pushed_down` alone.
/// Collecting explicit ON-clause conjuncts from the parse tree allows `classify_path_restrictinfo`
/// to recognize them as join-level filters rather than query-level WHERE residuals.
pub(crate) fn collect_on_clause_nodes(node: *mut pg_sys::Node, acc: &mut Vec<*mut pg_sys::Node>) {
    if node.is_null() {
        return;
    }
    match unsafe { (*node).type_ } {
        pg_sys::NodeTag::T_FromExpr => {
            let from = unsafe { &*(node as *mut pg_sys::FromExpr) };
            let list = unsafe { PgList::<pg_sys::Node>::from_pg(from.fromlist) };
            for item in list.iter_ptr() {
                collect_on_clause_nodes(item, acc);
            }
        }
        pg_sys::NodeTag::T_JoinExpr => {
            let join = unsafe { &*(node as *mut pg_sys::JoinExpr) };
            if !join.quals.is_null() {
                collect_implicit_and_conjuncts(join.quals, acc);
            }
            collect_on_clause_nodes(join.larg, acc);
            collect_on_clause_nodes(join.rarg, acc);
        }
        _ => {}
    }
}

/// Check if two PostgreSQL expression nodes are equal, accounting for operator commutation.
///
/// In PostgreSQL, join-level equality operators in `RestrictInfo` may have their operands
/// commuted (e.g. `upper(e.pattern) = upper(i.name)` commuted to `upper(i.name) = upper(e.pattern)`)
/// so that the outer relation's variable is on the left (see `order_qual_clauses` / `commute_restrictinfo`).
/// Direct structural equality via `pg_sys::equal` fails to match such commuted clauses against parse-tree
/// ON-clause nodes, causing join conditions to leak into post-join filter classification.
pub(crate) fn nodes_equal_modulo_commutation(a: *mut pg_sys::Node, b: *mut pg_sys::Node) -> bool {
    if unsafe { pg_sys::equal(a.cast(), b.cast()) } {
        return true;
    }
    if a.is_null() || b.is_null() {
        return false;
    }
    if unsafe { (*a).type_ == pg_sys::NodeTag::T_OpExpr && (*b).type_ == pg_sys::NodeTag::T_OpExpr }
    {
        let op_a = unsafe { &*(a as *mut pg_sys::OpExpr) };
        let op_b = unsafe { &*(b as *mut pg_sys::OpExpr) };
        let args_a = unsafe { pgrx::PgList::<pg_sys::Node>::from_pg(op_a.args) };
        let args_b = unsafe { pgrx::PgList::<pg_sys::Node>::from_pg(op_b.args) };
        if args_a.len() == 2 && args_b.len() == 2 {
            let a0 = args_a.get_ptr(0).unwrap();
            let a1 = args_a.get_ptr(1).unwrap();
            let b0 = args_b.get_ptr(0).unwrap();
            let b1 = args_b.get_ptr(1).unwrap();

            let operands_equal = |x0: *mut pg_sys::Node,
                                  x1: *mut pg_sys::Node,
                                  y0: *mut pg_sys::Node,
                                  y1: *mut pg_sys::Node| unsafe {
                (pg_sys::equal(x0.cast(), y0.cast()) && pg_sys::equal(x1.cast(), y1.cast()))
                    || (pg_sys::equal(
                        strip_node_wrappers(x0).cast(),
                        strip_node_wrappers(y0).cast(),
                    ) && pg_sys::equal(
                        strip_node_wrappers(x1).cast(),
                        strip_node_wrappers(y1).cast(),
                    ))
            };

            // Direct comparison: same operator and same argument order.
            if op_a.opno == op_b.opno && operands_equal(a0, a1, b0, b1) {
                return true;
            }

            // Commuted comparison: op_a is the commutator of op_b and operands are swapped.
            let comm_b = unsafe { pg_sys::get_commutator(op_b.opno) };
            if comm_b != pg_sys::Oid::INVALID
                && op_a.opno == comm_b
                && operands_equal(a0, a1, b1, b0)
            {
                return true;
            }
        }
    }
    false
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::FilterExpr;
    use pgrx::pg_test;

    #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
    #[pg_test]
    fn semijoin_unique_path_relation_identity() {
        use pgrx::{PgList, pg_sys};

        unsafe {
            let root = pgrx::makeNode!(pg_sys::PlannerInfo).get();
            let join_rel = pgrx::makeNode!(pg_sys::RelOptInfo).get();
            (*join_rel).relids = pg_sys::bms_add_member(pg_sys::bms_make_singleton(1), 2);
            let mut join_rels = PgList::new();
            join_rels.push(join_rel);
            (*root).join_rel_list = join_rels.into_pg();

            let unique_rel = pgrx::makeNode!(pg_sys::RelOptInfo).get();
            (*unique_rel).relids = (*join_rel).relids;
            (*unique_rel).reltarget = pgrx::makeNode!(pg_sys::PathTarget).get();
            (*join_rel).unique_rel = unique_rel;

            let partial_rel = pgrx::makeNode!(pg_sys::RelOptInfo).get();
            (*partial_rel).relids = (*join_rel).relids;
            (*partial_rel).reltarget = (*unique_rel).reltarget;
            let other_rel = pgrx::makeNode!(pg_sys::RelOptInfo).get();
            (*other_rel).relids = (*join_rel).relids;
            (*other_rel).reltarget = pgrx::makeNode!(pg_sys::PathTarget).get();

            let subpath = pgrx::makeNode!(pg_sys::Path).get();
            let agg = pgrx::makeNode!(pg_sys::AggPath).get();
            (*agg).subpath = subpath;
            let unique = pgrx::makeNode!(pg_sys::UniquePath).get();
            (*unique).subpath = subpath;
            for path in [agg.cast::<pg_sys::Path>(), unique.cast::<pg_sys::Path>()] {
                for parent in [unique_rel, partial_rel] {
                    (*path).parent = parent;
                    assert_eq!(super::semijoin_unique_subpath(root, path), Some(subpath));
                }
                (*path).parent = other_rel;
                assert!(super::semijoin_unique_subpath(root, path).is_none());
                (*join_rel).unique_rel = std::ptr::null_mut();
                (*path).parent = partial_rel;
                assert!(super::semijoin_unique_subpath(root, path).is_none());
                (*join_rel).unique_rel = unique_rel;
            }
        }
    }

    #[pg_test]
    fn numeric_literals_preserve_precision_and_scale() {
        for (text, value, scale) in [
            ("18014398509481986", "18014398509481986", 0),
            ("-18014398509481986.50", "-180143985094819865", 1),
            ("18446744073709551614", "18446744073709551614", 0),
            ("1000.00", "1000", 0),
            ("0.00", "0", 0),
            ("1e-38", "1", 38),
            (
                "99999999999999999999999999999999999999",
                "99999999999999999999999999999999999999",
                0,
            ),
        ] {
            let literal = FilterExpr::numeric_literal(text).unwrap();
            assert_eq!(
                literal,
                FilterExpr::LitDecimal {
                    value: value.into(),
                    scale,
                }
            );
            let json = serde_json::to_string(&literal).unwrap();
            assert_eq!(serde_json::from_str::<FilterExpr>(&json).unwrap(), literal);
        }
    }

    #[pg_test]
    fn unsupported_numeric_literals_fall_back() {
        for text in ["NaN", "Infinity", "-Infinity", "1e38", "1e-39"] {
            assert_eq!(FilterExpr::numeric_literal(text), None, "{text}");
        }
    }
}
