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

//! Shared utilities for analyzing sort expressions in `ORDER BY` clauses.
//!
//! This module is shared between custom scans (BaseScan, AggregateScan) and the planner hook
//! to ensure that Top K compatibility validation logic is consistent across the codebase.
//!
//! This sharing is required to workaround <https://github.com/paradedb/paradedb/issues/3455>,
//! ensuring that we only replace window functions with ParadeDB placeholders
//! when we are certain that the query can be executed as a Top K query.

use crate::api::{FieldName, QueryVector};
use crate::index::reader::index::MAX_TOPK_FEATURES;
use crate::nodecast;
use crate::postgres::customscan::aggregatescan::join_targetlist::unwrap_to_var;
use crate::postgres::customscan::builders::custom_path::OrderByStyle;
use crate::postgres::customscan::collation_semantics::{CollationOperation, collation_supports};
use crate::postgres::customscan::node::CustomScanNodeExt;
use crate::postgres::customscan::score_funcoids;
use crate::postgres::index::is_partitioned_index;
use crate::postgres::node::{NodeExt, WalkControl};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::rel_get_paradedb_index;
use crate::postgres::var::{
    VarContext, fieldname_from_var, find_one_fieldname, find_one_var, strip_identity_wrappers,
};
use crate::schema::{SearchField, SearchFieldType, SearchIndexSchema};
use crate::vector::PgVector;
use crate::vector::metric::VectorMetric;
use pgrx::{FromDatum, PgList, pg_sys};

use super::pullup::{Access, ResTarget, SourceContext};

/// The type of sort expression found in an ORDER BY clause.
#[derive(Debug, Clone, PartialEq)]
pub enum SortExpressionType {
    /// Sorting by search score: `ORDER BY pdb.score(...)`
    Score,
    /// Sorting by a lowercased field: `ORDER BY lower(col)`
    Lower,
    /// Sorting by a raw field: `ORDER BY col`
    Raw,
    /// Sorting by an expression that matched an indexed expression in `pg_index.indexprs`.
    IndexedExpression,
    /// Sorting by vector distance: `ORDER BY col <-> '[...]'`.
    /// Carries the query-vector operand — already concrete for a `Const`, or
    /// one of the deferred forms resolved at execution time (see
    /// [`QueryVector`]) — plus the metric implied by the operator
    /// (`<->` → L2, `<=>` → Cosine, `<#>` → InnerProduct).
    /// Query vectors are passed through to tantivy raw — the storage
    /// layer owns unit-norm policy for the doc side, and the cosine
    /// scoring kernel handles non-unit queries via `inv_norm_q`.
    VectorDistance {
        query_vector: QueryVector,
        metric: VectorMetric,
    },
    /// Sorting by a vector distance operator whose implied metric
    /// disagrees with the index attribute's opclass — e.g. `<=>`
    /// (cosine) on a column built with `vector_l2_ops`. We refuse to
    /// silently rank by the index's metric instead of the operator
    /// the user asked for; the planner falls back to a non-index
    /// sort. Only carried for diagnostics in the planner warning.
    VectorMetricMismatch {
        field_metric: VectorMetric,
        op_metric: VectorMetric,
    },
    /// Sorting by vector distance on an index partitioned by a scalar key. Each range partition
    /// holds its own clusters, while vector search routes and budgets probes as if the segments
    /// partitioned the vector space, so the index cannot rank by this distance.
    VectorScalarPartition,
}

/// Reason why pathkeys cannot be used for Top K execution
#[derive(Debug, Clone)]
pub enum UnusableReason {
    /// ORDER BY has too many columns (more than MAX_TOPK_FEATURES)
    TooManyColumns { count: usize, max: usize },
    /// Only a prefix of the ORDER BY columns can be pushed down
    PrefixOnly { matched: usize },
    /// Columns are not indexed with fast=true or not sortable
    NotSortable,
    /// ORDER BY uses a vector distance operator whose implied metric
    /// disagrees with the index attribute's opclass (e.g. `<=>` on a
    /// column built with `vector_l2_ops`).
    VectorMetricMismatch {
        field_metric: VectorMetric,
        op_metric: VectorMetric,
    },
    /// ORDER BY leads with a vector distance on an index partitioned by a scalar key.
    VectorScalarPartition,
    /// We cannot pushdown collations that are not byte-ordered (C-like)
    UnsafeCollation,
    /// ORDER BY uses an unsupported expression shape containing pdb.score()
    UnsupportedScoreExpression,
}

#[derive(Debug, Clone)]
pub enum PathKeyInfo {
    /// There are no PathKeys at all.
    None,
    /// There were PathKeys, but we cannot execute them.
    Unusable(UnusableReason),
    /// There were PathKeys, but we can only execute a non-empty prefix of them.
    UsablePrefix(Vec<OrderByStyle>),
    /// There are some PathKeys, and we can execute all of them.
    UsableAll(Vec<OrderByStyle>),
}

impl PathKeyInfo {
    pub fn is_usable(&self) -> bool {
        match self {
            PathKeyInfo::UsablePrefix(_) | PathKeyInfo::UsableAll(_) => true,
            PathKeyInfo::None | PathKeyInfo::Unusable(_) => false,
        }
    }

    pub fn pathkeys(&self) -> Option<&Vec<OrderByStyle>> {
        match self {
            PathKeyInfo::UsablePrefix(pathkeys) | PathKeyInfo::UsableAll(pathkeys) => {
                Some(pathkeys)
            }
            PathKeyInfo::None | PathKeyInfo::Unusable(_) => None,
        }
    }
}

pub use common::postgres::customscan::orderby::{sortable_at_position, text_lower_funcoid};

unsafe fn extract_score_var(node: *mut pg_sys::Node) -> Option<*mut pg_sys::Var> {
    if let Some(funcexpr) = nodecast!(FuncExpr, node)
        && score_funcoids().contains(&(*funcexpr).funcid)
    {
        let args = PgList::<pg_sys::Node>::from_pg((*funcexpr).args);
        if args.len() == 1 {
            return nodecast!(Var, args.get_ptr(0).unwrap());
        }
    }
    None
}

unsafe fn extract_lower_var(node: *mut pg_sys::Node) -> Option<*mut pg_sys::Var> {
    let funcexpr = nodecast!(FuncExpr, node)?;
    if (*funcexpr).funcid == text_lower_funcoid() {
        let args = PgList::<pg_sys::Node>::from_pg((*funcexpr).args);
        if args.len() == 1 {
            if let Some(var) = nodecast!(Var, args.get_ptr(0).unwrap()) {
                return Some(var);
            } else if let Some(relabel) = nodecast!(RelabelType, args.get_ptr(0).unwrap()) {
                return nodecast!(Var, (*relabel).arg);
            }
        }
    }
    None
}

/// Indexed sort expressions need a `Var` to identify their relation.
fn extract_any_var_from_expr(node: *mut pg_sys::Node) -> Option<*mut pg_sys::Var> {
    let mut found = None;
    node.walk(|node| match unsafe { (*node).type_ } {
        pg_sys::NodeTag::T_Var => {
            found = Some(node.cast());
            WalkControl::Break
        }
        pg_sys::NodeTag::T_FuncExpr
        | pg_sys::NodeTag::T_OpExpr
        | pg_sys::NodeTag::T_RelabelType
        | pg_sys::NodeTag::T_CoerceViaIO
        | pg_sys::NodeTag::T_CoerceToDomain => WalkControl::Continue,
        _ => WalkControl::SkipChildren,
    });
    found
}

/// Analyzes an ORDER BY expression to determine its type and extract the underlying variable.
///
/// This function unifies the logic for identifying sort keys across the planner hook (validation)
/// and the custom scan planner (execution).
///
/// When `index_expressions`, `schema`, and `heap_rti` are provided, the function will also
/// attempt to match the expression against indexed expressions via `find_matching_fast_field`
/// as a fallback when the hardcoded patterns (Score, lower, Raw) don't match.
///
/// Returns:
/// - `Some((type, var, field_name))` if the expression is a supported sort key.
/// - `None` if the expression is not supported or the variable/field could not be resolved.
pub unsafe fn analyze_sort_expression(
    node: *mut pg_sys::Node,
    context: VarContext,
    source: Option<&SourceContext>,
) -> Option<(SortExpressionType, *mut pg_sys::Var, Option<FieldName>)> {
    // Strip order-preserving wrappers (e.g. `id + 0`, RelabelType, CoerceToDomain)
    // so that the expression reaches the pattern-matching below in canonical form.
    let node = strip_identity_wrappers(node);

    if let Some(var) = extract_score_var(node) {
        return Some((SortExpressionType::Score, var, None));
    }

    // If this ORDER BY expression exactly matches an indexed expression, prefer the
    // schema field name from the index itself. This canonicalizes aliased indexed
    // expressions like `lower(description)::pdb.literal('alias=literal_description')`
    // so subsequent sortability checks use `literal_description` rather than the heap
    // column name `description`.
    if let Some(source_context) = source
        && let Some(resolved) =
            source_context.resolve_fast_field(ResTarget::Expr(node), Access::Scalar)
    {
        let field_name = FieldName::from(resolved.field.name());
        if let Some(var) = extract_any_var_from_expr(node) {
            return Some((SortExpressionType::IndexedExpression, var, Some(field_name)));
        }
    }

    if let Some(source_context) = source
        && let Some((var, vector_sort)) = extract_vector_distance(node, context, source_context)
    {
        let field_name = source_context.get_attname((*var).varattno);
        return Some((vector_sort, var, field_name));
    }

    if let Some(var) = extract_lower_var(node) {
        let (relid, attno) = context.var_relation(var);
        let field_name = fieldname_from_var(relid, attno);
        return Some((SortExpressionType::Lower, var, field_name));
    }

    // An I/O cast reorders the values (`n::text` sorts `10` before `2`), so it is
    // never a raw sort on the inner column. `RelabelType` was already stripped above.
    if nodecast!(CoerceViaIO, node).is_some() {
        return None;
    }

    if let Some(var) = find_one_var(context, node) {
        let field_name = find_one_fieldname(context, node)?;
        return Some((SortExpressionType::Raw, var, Some(field_name)));
    }

    None
}

/// Resolve an indexed vector column through binary-compatible type relabels.
unsafe fn resolve_vector_expr(
    node: *mut pg_sys::Node,
    context: VarContext,
    source: &SourceContext,
) -> Option<(*mut pg_sys::Var, VectorMetric)> {
    let var = unwrap_to_var(node)?;
    let (relid, attno) = context.var_relation(var);
    if relid != source.heaprel.oid() {
        return None;
    }
    let hf = source.resolve_heap_field(ResTarget::Attno(attno))?;
    if let SearchFieldType::Vector(_, _, metric) = hf.field.field_type() {
        return Some((var, metric));
    }
    None
}

/// Whether the index is partitioned by a key other than its vector field while
/// `paradedb.vector_allow_scalar_partition` is off. A vector index built before such a
/// `partition_by` was refused, or built with the setting on, still carries it.
fn partitioned_by_scalar(index: &PgSearchRelation) -> bool {
    let options = index.options();
    let partition_by = options.partition_by();
    !crate::gucs::vector_allow_scalar_partition()
        && !partition_by.is_empty()
        && !partition_by.iter().all(|field| {
            matches!(
                options.get_field_type(field),
                Some(SearchFieldType::Vector(..))
            )
        })
}

/// Refuses a vector search on an index partitioned by a scalar key: it would return rows outside
/// the exact top K with nothing to signal it.
pub fn reject_scalar_partitioned_vector_search(index: &PgSearchRelation) -> ! {
    let name = index.name();
    let fields = index
        .options()
        .partition_by()
        .iter()
        .map(|field| field.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    pgrx::pg_sys::panic::ErrorReport::new(
        pgrx::PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
        format!(
            "vector search is not supported on index \"{name}\" with partition_by = '{fields}'"
        ),
        pgrx::function_name!(),
    )
    .set_hint(format!(
        "If every query filters to one partition, run SET paradedb.vector_allow_scalar_partition = on; otherwise run ALTER INDEX {name} RESET (partition_by); REINDEX INDEX {name};"
    ))
    .report(pgrx::PgLogLevel::ERROR);
    unreachable!("an ERROR report does not return")
}

/// Detect `col <-> '[...]'` vector distance expression.
/// Returns (column Var, sort expression descriptor) on match.
///
/// The operator's implied metric (`<->` → L2, `<=>` → Cosine,
/// `<#>` → InnerProduct) must equal the indexed field's metric;
/// a mismatch (e.g. `<=>` against an L2-metric field) bails so
/// Postgres can pick a non-index plan instead of silently returning
/// results ranked by the wrong distance.
pub unsafe fn extract_vector_distance(
    node: *mut pg_sys::Node,
    context: VarContext,
    source: &SourceContext,
) -> Option<(*mut pg_sys::Var, SortExpressionType)> {
    let opexpr = nodecast!(OpExpr, node)?;
    let op_metric = VectorMetric::from_opoid((*opexpr).opno)?;

    let args = PgList::<pg_sys::Node>::from_pg((*opexpr).args);
    if args.len() != 2 {
        return None;
    }

    let left = args.get_ptr(0)?;
    let right = args.get_ptr(1)?;

    // Binary-compatible vector casts preserve both the indexed values and metric.
    let (var_node, field_metric, value_node) =
        if let Some((var, metric)) = resolve_vector_expr(left, context, source) {
            (var, metric, right)
        } else if let Some((var, metric)) = resolve_vector_expr(right, context, source) {
            (var, metric, left)
        } else {
            return None;
        };

    if field_metric != op_metric {
        return Some((
            var_node,
            SortExpressionType::VectorMetricMismatch {
                field_metric,
                op_metric,
            },
        ));
    }

    if source.indexrel().is_some_and(partitioned_by_scalar) {
        return Some((var_node, SortExpressionType::VectorScalarPartition));
    }

    if let Some(const_node) = nodecast!(Const, value_node) {
        if (*const_node).constisnull {
            return None;
        }
        let datum = (*const_node).constvalue;
        let query_vector = unsafe { PgVector::from_datum(datum, false) }
            .expect("vector ORDER BY constant should not be NULL")
            .0;
        return Some((
            var_node,
            SortExpressionType::VectorDistance {
                query_vector: QueryVector::Resolved(query_vector),
                metric: op_metric,
            },
        ));
    }

    if let Some(param) = nodecast!(Param, value_node) {
        // Only PARAM_EXTERN values (prepared-statement bindings) live in
        // EState.es_param_list_info. PARAM_EXEC (subplan params) require
        // a different resolution path that we don't yet support — leave
        // those queries to fall back to a regular sort.
        if (*param).paramkind != pg_sys::ParamKind::PARAM_EXTERN {
            return None;
        }
        return Some((
            var_node,
            SortExpressionType::VectorDistance {
                query_vector: QueryVector::Param((*param).paramid),
                metric: op_metric,
            },
        ));
    }

    if pg_sys::contain_volatile_functions(value_node) || pg_sys::contain_var_clause(value_node) {
        return None;
    }
    let serialized = {
        let c_str = pg_sys::nodeToString(value_node.cast());
        if c_str.is_null() {
            return None;
        }
        let owned = std::ffi::CStr::from_ptr(c_str)
            .to_string_lossy()
            .into_owned();
        pg_sys::pfree(c_str.cast());
        owned
    };
    Some((
        var_node,
        SortExpressionType::VectorDistance {
            query_vector: QueryVector::Expr(serialized),
            metric: op_metric,
        },
    ))
}

/// Extract FuncExpr from PlaceHolderVar node
fn extract_funcexpr_from_placeholder(
    phv: *mut pg_sys::PlaceHolderVar,
) -> Option<*mut pg_sys::FuncExpr> {
    if phv.is_null() || unsafe { (*phv).phexpr.is_null() } {
        return None;
    }
    let phv = unsafe { &*phv };

    // The phexpr should contain our FuncExpr
    if let Some(funcexpr) = unsafe { nodecast!(FuncExpr, phv.phexpr) } {
        return Some(funcexpr);
    }

    None
}

/// Check if a varno is valid for the current relation (rti).
///
/// Returns true if:
/// 1. varno matches rti (exact match)
/// 2. varno is the parent of rti (partitioned/inheritance case)
unsafe fn is_varno_valid_for_relation(
    root: *mut pg_sys::PlannerInfo,
    varno: pg_sys::Index,
    current_rti: pg_sys::Index,
) -> bool {
    // 1. Exact match
    if varno == current_rti {
        return true;
    }

    // 2. Check if varno is parent of current_rti
    if !(*root).append_rel_list.is_null() {
        let append_rels = PgList::<pg_sys::AppendRelInfo>::from_pg((*root).append_rel_list);
        for appinfo in append_rels.iter_ptr() {
            if (*appinfo).parent_relid == varno && (*appinfo).child_relid == current_rti {
                return true;
            }
        }
    }

    false
}

/// Find TargetEntry by ressortgroupref
unsafe fn find_target_entry_by_ref(
    target_list: &PgList<pg_sys::TargetEntry>,
    ref_id: pg_sys::Index,
) -> Option<*mut pg_sys::TargetEntry> {
    target_list
        .iter_ptr()
        .find(|&te| (*te).ressortgroupref == ref_id)
}

/// Extract pathkeys from ORDER BY clauses using comprehensive expression handling
/// This function handles score functions, lower functions, relabel types, and regular variables
///
/// Returns PathKeyInfo indicating whether any PathKeys existed at all, and if so, whether they
/// might be usable via fast fields.
///
/// This function must be kept in sync with `validate_topk_compatibility` below.
pub unsafe fn extract_pathkey_styles_with_sortability_check<F1, F2>(
    root: *mut pg_sys::PlannerInfo,
    context: &SourceContext,
    regular_sortability_check: F1,
    lower_sortability_check: F2,
) -> PathKeyInfo
where
    F1: Fn(&SearchField) -> bool,
    F2: Fn(&SearchField) -> bool,
{
    let pathkeys = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys);
    if pathkeys.is_empty() {
        return PathKeyInfo::None;
    }

    let mut pathkey_styles = Vec::new();
    for pathkey_ptr in pathkeys.iter_ptr() {
        let pathkey = pathkey_ptr;
        let equivclass = (*pathkey).pk_eclass;
        let members = PgList::<pg_sys::EquivalenceMember>::from_pg((*equivclass).ec_members);

        let mut found_valid_member = false;

        // If the collation for this pathkey isn't "safe" (C-like), then we can't pushdown as Tantivy uses byte ordering
        let collation = (*equivclass).ec_collation;
        if !collation_supports(collation, CollationOperation::Ordering) {
            if pathkey_styles.is_empty() {
                return PathKeyInfo::Unusable(UnusableReason::UnsafeCollation);
            } else {
                return PathKeyInfo::UsablePrefix(pathkey_styles);
            }
        }

        for member in members.iter_ptr() {
            let expr = (*member).em_expr;

            // Handle PlaceHolderVar: unwrap to check if it contains a sortable expression.
            // We support any valid sort expression (Score, Lower, Raw, IndexedExpression)
            // that might be wrapped.
            let mut expr_to_analyze = expr;
            if let Some(phv) = nodecast!(PlaceHolderVar, expr)
                && let Some(funcexpr) = extract_funcexpr_from_placeholder(phv)
            {
                expr_to_analyze = funcexpr.cast();
            }

            if let Some((sort_type, var, field_name_opt)) = analyze_sort_expression(
                expr_to_analyze.cast(),
                VarContext::from_planner(root),
                Some(context),
            ) {
                // Verify the var belongs to the correct relation (either the relation itself or its parent)
                if !is_varno_valid_for_relation(
                    root,
                    (*var).varno as pg_sys::Index,
                    context.heap_rti,
                ) {
                    continue;
                }

                match sort_type {
                    SortExpressionType::Score => {
                        pathkey_styles.push(OrderByStyle::Score {
                            pathkey,
                            rti: context.heap_rti,
                        });
                        found_valid_member = true;
                        break;
                    }
                    SortExpressionType::Lower => {
                        if let Some(field_name) = field_name_opt
                            && let Some(hf) =
                                context.resolve_heap_field(ResTarget::Field(&field_name))
                            && lower_sortability_check(&hf.field)
                            && sortable_at_position(&hf.field.field_type(), pathkey_styles.len())
                        {
                            pathkey_styles.push(OrderByStyle::Field {
                                pathkey,
                                name: field_name,
                                rti: context.heap_rti,
                            });
                            found_valid_member = true;
                            break;
                        }
                    }
                    SortExpressionType::Raw => {
                        if let Some(field_name) = field_name_opt
                            && let Some(hf) =
                                context.resolve_heap_field(ResTarget::Field(&field_name))
                            && regular_sortability_check(&hf.field)
                            && sortable_at_position(&hf.field.field_type(), pathkey_styles.len())
                        {
                            pathkey_styles.push(OrderByStyle::Field {
                                pathkey,
                                name: field_name,
                                rti: context.heap_rti,
                            });
                            found_valid_member = true;
                            break;
                        }
                    }
                    SortExpressionType::IndexedExpression => {
                        if let Some(field_name) = field_name_opt
                            && let Some(resolved) = context
                                .resolve_fast_field(ResTarget::Field(&field_name), Access::Any)
                            && let Some(field_type) = resolved.field.field_type()
                            && sortable_at_position(field_type, pathkey_styles.len())
                        {
                            pathkey_styles.push(OrderByStyle::Field {
                                pathkey,
                                name: field_name,
                                rti: context.heap_rti,
                            });
                            found_valid_member = true;
                            break;
                        }
                    }
                    SortExpressionType::VectorDistance {
                        ref query_vector,
                        metric,
                    } => {
                        if let Some(field_name) = field_name_opt {
                            pathkey_styles.push(OrderByStyle::VectorDistance {
                                pathkey,
                                name: field_name,
                                rti: context.heap_rti,
                                query_vector: query_vector.clone(),
                                metric,
                            });
                            found_valid_member = true;
                            break;
                        }
                    }
                    SortExpressionType::VectorMetricMismatch {
                        field_metric,
                        op_metric,
                    } => {
                        // Don't keep iterating other equivalence-class
                        // members — the user clearly intended this
                        // metric and we want the warning to surface
                        // that specific reason.
                        return PathKeyInfo::Unusable(UnusableReason::VectorMetricMismatch {
                            field_metric,
                            op_metric,
                        });
                    }
                    SortExpressionType::VectorScalarPartition => {
                        // Only a leading vector distance runs a vector search on the index.
                        if pathkey_styles.is_empty() {
                            return PathKeyInfo::Unusable(UnusableReason::VectorScalarPartition);
                        }
                    }
                }
            }
        }

        // If we couldn't find any valid member for this pathkey, then we can't handle this series
        // of pathkeys.
        if !found_valid_member {
            if pathkey_styles.is_empty() {
                let has_score = members.iter_ptr().any(|m| (*m).em_expr.contains_score());
                if has_score {
                    return PathKeyInfo::Unusable(UnusableReason::UnsupportedScoreExpression);
                }
                return PathKeyInfo::Unusable(UnusableReason::NotSortable);
            } else {
                return PathKeyInfo::UsablePrefix(pathkey_styles);
            }
        }
    }

    PathKeyInfo::UsableAll(pathkey_styles)
}

/// Check if the query is a valid Top K query compatible with ParadeDB execution.
///
/// Ensures that:
/// 1. The query has both ORDER BY and LIMIT clauses.
/// 2. There are not too many sort columns.
/// 3. All sort columns belong to the same relation.
/// 4. That relation has a ParadeDB index.
/// 5. All sort columns are sortable in the index (fast fields).
///
/// This function must be kept in sync with [`extract_pathkey_styles_with_sortability_check`]
/// above to ensure that queries accepted here can be executed by the custom scan.
pub fn validate_topk_compatibility(parse: *mut pg_sys::Query) -> bool {
    if parse.is_null()
        || unsafe { (*parse).sortClause.is_null() }
        || unsafe { (*parse).limitCount.is_null() }
        || unsafe { (*parse).limitOption == pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES }
    {
        return false;
    }

    let sort_list = unsafe { PgList::<pg_sys::SortGroupClause>::from_pg((*parse).sortClause) };
    if sort_list.len() > MAX_TOPK_FEATURES {
        return false;
    }

    let target_list = unsafe { PgList::<pg_sys::TargetEntry>::from_pg((*parse).targetList) };

    // We need to identify the single relation that this Top K query targets
    let mut target_relation_context: Option<SourceContext> = None;

    for (position, sort_clause) in sort_list.iter_ptr().enumerate() {
        let tle_ref = unsafe { (*sort_clause).tleSortGroupRef };
        let te = unsafe { find_target_entry_by_ref(&target_list, tle_ref) };
        let Some(te) = te else {
            return false;
        };

        let expr = unsafe { (*te).expr } as *mut pg_sys::Node;

        // If the collation for this pathkey isn't "safe" (C-like), then we can't pushdown as Tantivy uses byte ordering
        let expr_collation = unsafe { pg_sys::exprCollation(expr as *const pg_sys::Node) };
        if !unsafe { collation_supports(expr_collation, CollationOperation::Ordering) } {
            return false;
        }

        // Use analyze_sort_expression to identify the sort key type and underlying variable
        let sort_info = unsafe {
            analyze_sort_expression(
                expr,
                VarContext::from_query(parse),
                target_relation_context.as_ref(),
            )
        };
        let Some((sort_type, var, field_name_opt)) = sort_info else {
            return false;
        };

        // Identify relation
        let varno = unsafe { (*var).varno } as pg_sys::Index;
        if varno == 0 {
            return false;
        }

        if let Some(source) = &target_relation_context {
            if varno != source.heap_rti {
                // Sorting by different relations
                return false;
            }
        } else {
            // Initialize target relation info
            let (relid, _) = unsafe { VarContext::from_query(parse).var_relation(var) };
            if relid == pg_sys::InvalidOid {
                return false;
            }

            // Check if has BM25
            let (_, paradedb_index) = match rel_get_paradedb_index(relid) {
                Some(res) => res,
                None => return false,
            };

            // A partitioned table is read by one scan per partition, so no single scan
            // sees its whole Top K, and its index has no storage to read a schema from.
            if is_partitioned_index(paradedb_index.oid()) {
                return false;
            }

            if SearchIndexSchema::open(&paradedb_index).is_err() {
                return false;
            }

            target_relation_context = Some(SourceContext::new(
                varno,
                PgSearchRelation::open(relid),
                Some(paradedb_index),
                None,
            ));
        }

        // Validate sortability
        let context = target_relation_context.as_ref().unwrap();

        match sort_type {
            SortExpressionType::Score => {
                // Score is always sortable
                continue;
            }
            SortExpressionType::Lower => {
                let Some(field_name) = field_name_opt else {
                    return false;
                };
                let Some(hf) = context.resolve_heap_field(ResTarget::Field(&field_name.root()))
                else {
                    return false;
                };
                if !hf.field.is_lower_sortable()
                    || !sortable_at_position(&hf.field.field_type(), position)
                {
                    return false;
                }
            }
            SortExpressionType::Raw => {
                let Some(field_name) = field_name_opt else {
                    return false;
                };
                let Some(hf) = context.resolve_heap_field(ResTarget::Field(&field_name.root()))
                else {
                    return false;
                };
                if !hf.field.is_raw_sortable()
                    || !sortable_at_position(&hf.field.field_type(), position)
                {
                    return false;
                }
            }
            SortExpressionType::IndexedExpression => {
                let Some(field_name) = field_name_opt else {
                    return false;
                };
                let Some(hf) = context.resolve_heap_field(ResTarget::Field(&field_name.root()))
                else {
                    return false;
                };
                if !hf.field.is_fast() || !sortable_at_position(&hf.field.field_type(), position) {
                    return false;
                }
            }
            SortExpressionType::VectorDistance { .. } => {
                // Vector distance is always valid if the field exists in the index
                continue;
            }
            SortExpressionType::VectorMetricMismatch { .. } => {
                // Operator/opclass disagreement; not pushable.
                return false;
            }
            SortExpressionType::VectorScalarPartition => {
                return false;
            }
        }
    }

    target_relation_context.is_some()
}
