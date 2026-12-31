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

use crate::api::{FieldName, QueryVector, SortDirection};
use crate::index::reader::index::MAX_TOPK_FEATURES;
use crate::nodecast;
use crate::postgres::columnar_remedy::UnreadableField;
use crate::postgres::customscan::aggregatescan::join_targetlist::unwrap_to_var;
use crate::postgres::customscan::builders::custom_path::OrderByStyle;
use crate::postgres::customscan::collation_semantics::{CollationOperation, collation_supports};
use crate::postgres::customscan::node::CustomScanNodeExt;
use crate::postgres::customscan::score_funcoids;
use crate::postgres::customscan::vector_sort::{VectorSortDecline, VectorSortReason};
use crate::postgres::deparse::{PlannerContext, deparse_expr, node_to_string_owned};
use crate::postgres::index::is_partitioned_index;
use crate::postgres::node::{NodeExt, WalkControl};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::rel_get_paradedb_index;
use crate::postgres::search_operator_relations::translate_ancestor_expression;
use crate::postgres::var::{
    VarContext, fieldname_from_var, find_one_fieldname, find_one_var, strip_identity_wrappers,
};
use crate::schema::{FieldSource, SearchField, SearchFieldType, SearchIndexSchema};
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
}

/// Reason why pathkeys cannot be used for Top K execution
#[derive(Debug, Clone)]
pub enum UnusableReason {
    /// ORDER BY has too many columns (more than MAX_TOPK_FEATURES)
    TooManyColumns { count: usize, max: usize },
    /// Only a prefix of the ORDER BY columns can be pushed down. `fixable` is the next one, when
    /// it is not indexed or not columnar.
    PrefixOnly {
        matched: usize,
        fixable: Option<UnreadableField>,
    },
    /// The first ORDER BY column is not columnar or not sortable. It's `fixable` when it is not
    /// indexed or not columnar.
    NotSortable { fixable: Option<UnreadableField> },
    /// A vector distance ORDER BY that the vector index does not serve.
    Vector(VectorSortDecline),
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
    /// There were PathKeys, but we can only execute a non-empty prefix of them. The field is the
    /// next one, when it is not indexed or not columnar.
    UsablePrefix(Vec<OrderByStyle>, Option<UnreadableField>),
    /// There are some PathKeys, and we can execute all of them.
    UsableAll(Vec<OrderByStyle>),
}

impl PathKeyInfo {
    pub fn is_usable(&self) -> bool {
        match self {
            PathKeyInfo::UsablePrefix(..) | PathKeyInfo::UsableAll(_) => true,
            PathKeyInfo::None | PathKeyInfo::Unusable(_) => false,
        }
    }

    pub fn pathkeys(&self) -> Option<&Vec<OrderByStyle>> {
        match self {
            PathKeyInfo::UsablePrefix(pathkeys, _) | PathKeyInfo::UsableAll(pathkeys) => {
                Some(pathkeys)
            }
            PathKeyInfo::None | PathKeyInfo::Unusable(_) => None,
        }
    }

    /// Finds the ORDER BY expression that Top K cannot sort by, for the planner warning.
    pub unsafe fn with_unsorted_expression(
        mut self,
        root: *mut pg_sys::PlannerInfo,
        context: &SourceContext,
    ) -> Self {
        let (position, fixable) = match &mut self {
            PathKeyInfo::Unusable(UnusableReason::PrefixOnly { matched, fixable }) => {
                (*matched, fixable)
            }
            PathKeyInfo::Unusable(UnusableReason::NotSortable { fixable }) => (0, fixable),
            _ => return self,
        };
        let pathkeys = PgList::<pg_sys::PathKey>::from_pg((*root).query_pathkeys);
        // Indexing the expression does not help a query with too many keys.
        if fixable.is_none()
            && pathkeys.len() <= MAX_TOPK_FEATURES
            && let Some(pathkey) = pathkeys.get_ptr(position)
        {
            *fixable = unsorted_pathkey(root, context, (*pathkey).pk_eclass);
        }
        self
    }

    /// The ORDER BY field that Top K cannot sort by, when it is not indexed or not columnar.
    pub fn fixable(&self) -> Option<&UnreadableField> {
        match self {
            PathKeyInfo::UsablePrefix(_, fixable)
            | PathKeyInfo::Unusable(
                UnusableReason::PrefixOnly { fixable, .. }
                | UnusableReason::NotSortable { fixable },
            ) => fixable.as_ref(),
            _ => None,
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

/// True if `node` is a column whose own field can sort. Without this check, the sort reads
/// an aliased tokenizer cast of the column, which also matches `node`.
unsafe fn is_sortable_column(
    node: *mut pg_sys::Node,
    context: VarContext,
    source: &SourceContext,
) -> bool {
    let Some(var) = nodecast!(Var, node) else {
        return false;
    };
    let (relid, attno) = context.var_relation(var);
    relid == source.heaprel.oid()
        && source
            .resolve_heap_field(ResTarget::Attno(attno))
            .is_some_and(|column| {
                matches!(column.data.source, FieldSource::Heap { .. })
                    && column.field.is_raw_sortable()
            })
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
        && !is_sortable_column(node, context, source_context)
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

    // An I/O cast reorders the values (`n::text` sorts `10` before `2`), and so does a
    // `RelabelType` left by `strip_identity_wrappers` (`n::oid` sorts `-1` last), so
    // neither is a raw sort on the inner column.
    if nodecast!(CoerceViaIO, node).is_some() || nodecast!(RelabelType, node).is_some() {
        return None;
    }

    if let Some(var) = find_one_var(context, node) {
        let field_name = find_one_fieldname(context, node)?;
        return Some((SortExpressionType::Raw, var, Some(field_name)));
    }

    None
}

/// Resolve an indexed vector column through binary-compatible type relabels.
pub(crate) unsafe fn resolve_vector_expr(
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

    if value_node.contains_type(pg_sys::NodeTag::T_SubPlan)
        || value_node.contains_type(pg_sys::NodeTag::T_SubLink)
        || pg_sys::contain_volatile_functions(value_node)
        || pg_sys::contain_var_clause(value_node)
    {
        return None;
    }

    let query_vector = if let Some(param) = nodecast!(Param, value_node)
        && (*param).paramkind == pg_sys::ParamKind::PARAM_EXTERN
    {
        QueryVector::Param((*param).paramid)
    } else if value_node.contains_exec_param() {
        let VarContext::Planner(root) = context else {
            return None;
        };
        if value_node.contains_correlated_param(root) {
            return None;
        }
        QueryVector::InitPlan(node_to_string_owned(value_node))
    } else {
        QueryVector::Expr(node_to_string_owned(value_node))
    };
    Some((
        var_node,
        SortExpressionType::VectorDistance {
            query_vector,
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

/// A pathkey member's expression, unwrapped from a PlaceHolderVar around a sortable function.
unsafe fn member_sort_expr(member: *mut pg_sys::EquivalenceMember) -> *mut pg_sys::Node {
    let expr = (*member).em_expr;
    if let Some(phv) = nodecast!(PlaceHolderVar, expr)
        && let Some(funcexpr) = extract_funcexpr_from_placeholder(phv)
    {
        return funcexpr.cast();
    }
    expr.cast()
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
        // Why a vector distance member of this pathkey is not served, when one is not.
        let mut vector_decline: Option<VectorSortDecline> = None;
        let mut fixable = None;

        // If the collation for this pathkey isn't "safe" (C-like), then we can't pushdown as Tantivy uses byte ordering
        let collation = (*equivclass).ec_collation;
        if !collation_supports(collation, CollationOperation::Ordering) {
            // The warning for a vector distance covers its tiebreakers.
            if let Some(OrderByStyle::VectorDistance { .. }) = pathkey_styles.first() {
                return PathKeyInfo::UsablePrefix(pathkey_styles, None);
            }
            return PathKeyInfo::Unusable(UnusableReason::UnsafeCollation);
        }

        for member in members.iter_ptr() {
            let expr_to_analyze = member_sort_expr(member);

            let Some(var) = extract_any_var_from_expr(expr_to_analyze.cast()) else {
                continue;
            };
            let varno = (*var).varno as pg_sys::Index;
            let Some(translated) = translate_ancestor_expression(
                root,
                expr_to_analyze.cast(),
                varno,
                context.heap_rti,
            ) else {
                continue;
            };

            if let Some((sort_type, _, field_name_opt)) = analyze_sort_expression(
                translated.cast(),
                VarContext::from_planner(root),
                Some(context),
            ) {
                match sort_type {
                    SortExpressionType::Score => {
                        if let Some(OrderByStyle::VectorDistance { name, metric, .. }) =
                            pathkey_styles.first()
                        {
                            vector_decline.get_or_insert_with(|| VectorSortDecline {
                                column: name.clone(),
                                operator: *metric,
                                reason: VectorSortReason::ScoreTiebreak,
                            });
                            continue;
                        }
                        pathkey_styles.push(OrderByStyle::Score {
                            pathkey,
                            rti: context.heap_rti,
                        });
                        found_valid_member = true;
                        break;
                    }
                    SortExpressionType::Lower => {
                        if let Some(field_name) = field_name_opt
                            && let Some(hf) = context.resolve_column_field(&field_name)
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
                        let Some(field_name) = field_name_opt else {
                            continue;
                        };
                        if let Some(hf) = context.resolve_column_field(&field_name)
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
                        fixable = fixable
                            .or_else(|| fixable_sort_field(root, context, &field_name, translated));
                    }
                    SortExpressionType::IndexedExpression => {
                        if let Some(field_name) = field_name_opt
                            && let Some(hf) =
                                context.resolve_heap_field(ResTarget::Field(&field_name))
                            && hf.field.is_raw_sortable()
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
                    SortExpressionType::VectorDistance {
                        ref query_vector,
                        metric,
                    } => {
                        if let Some(field_name) = field_name_opt {
                            let style = OrderByStyle::VectorDistance {
                                pathkey,
                                name: field_name.clone(),
                                rti: context.heap_rti,
                                query_vector: query_vector.clone(),
                                metric,
                            };
                            if let Some(reason) = VectorSortReason::for_distance_key(
                                root,
                                context.heap_rti,
                                pathkey_styles.len(),
                                style.direction(),
                            ) {
                                vector_decline.get_or_insert(VectorSortDecline {
                                    column: field_name,
                                    operator: metric,
                                    reason,
                                });
                                continue;
                            }
                            pathkey_styles.push(style);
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
                        if let Some(field_name) = field_name_opt {
                            return PathKeyInfo::Unusable(UnusableReason::Vector(
                                VectorSortDecline {
                                    column: field_name,
                                    operator: op_metric,
                                    reason: VectorSortReason::MetricMismatch {
                                        index: field_metric,
                                    },
                                },
                            ));
                        }
                    }
                }
            }
        }

        // If we couldn't find any valid member for this pathkey, then we can't handle this series
        // of pathkeys.
        if !found_valid_member {
            // A distance this function did not recognize as a vector sort, such as a wrapped
            // distance or a query vector that depends on the row. Past the first key, the
            // position is the reason.
            let vector_decline = vector_decline.or_else(|| {
                let decline = members.iter_ptr().find_map(|member| {
                    VectorSortDecline::for_expression(
                        member_sort_expr(member),
                        VarContext::from_planner(root),
                        context,
                    )
                })?;
                Some(if pathkey_styles.is_empty() {
                    decline
                } else {
                    VectorSortDecline {
                        reason: VectorSortReason::NotFirstKey,
                        ..decline
                    }
                })
            });
            if let Some(decline) = vector_decline {
                return PathKeyInfo::Unusable(UnusableReason::Vector(decline));
            }
            if pathkey_styles.is_empty() {
                let has_score = members.iter_ptr().any(|m| (*m).em_expr.contains_score());
                if has_score {
                    return PathKeyInfo::Unusable(UnusableReason::UnsupportedScoreExpression);
                }
                return PathKeyInfo::Unusable(UnusableReason::NotSortable { fixable });
            } else {
                return PathKeyInfo::UsablePrefix(pathkey_styles, fixable);
            }
        }
    }

    PathKeyInfo::UsableAll(pathkey_styles)
}

/// The ORDER BY field `name`, when it is not indexed or not columnar. `expr` is its expression.
unsafe fn fixable_sort_field(
    root: *mut pg_sys::PlannerInfo,
    context: &SourceContext,
    name: &FieldName,
    expr: *mut pg_sys::Node,
) -> Option<UnreadableField> {
    let index = context.indexrel()?;
    let shown = format!("\"{name}\"");
    let field = match context.resolve_column_field(name) {
        Some(hf) if hf.field.is_text() && !hf.field.is_fast() => {
            context.not_columnar(format!("ORDER BY column {shown}"), name)
        }
        Some(_) => return None,
        None => {
            let column = nodecast!(Var, strip_identity_wrappers(expr))?;
            if (*column).varattno <= 0 {
                return None;
            }
            UnreadableField::not_indexed(shown, index, name, (*column).vartype)
        }
    };
    Some(shared_by_partitions(root, context.heap_rti, index, field))
}

/// The expression of an ORDER BY key, as an expression over the table in `context`.
unsafe fn unsorted_pathkey(
    root: *mut pg_sys::PlannerInfo,
    context: &SourceContext,
    class: *mut pg_sys::EquivalenceClass,
) -> Option<UnreadableField> {
    let index = context.indexrel()?;
    let members = PgList::<pg_sys::EquivalenceMember>::from_pg((*class).ec_members);
    members.iter_ptr().find_map(|member| {
        let expr = strip_identity_wrappers(member_sort_expr(member));
        let var = *expr.collect_nodes::<pg_sys::Var>().first()?;
        let varno = (*var).varno as pg_sys::Index;
        let expr = translate_ancestor_expression(root, expr, varno, context.heap_rti)?;
        let sortable = extract_any_var_from_expr(expr).is_some();
        let field = unsorted_expression(root, context, expr, sortable)?;
        Some(shared_by_partitions(root, context.heap_rti, index, field))
    })
}

/// The ORDER BY expression `expr`, which no index field sorts. `sortable` is whether the scan can
/// sort by it once it's indexed. `None` for a plain column, a vector distance, a subquery, a
/// parameter, or an expression that doesn't read only the columns of this table.
pub unsafe fn unsorted_expression(
    root: *mut pg_sys::PlannerInfo,
    context: &SourceContext,
    expr: *mut pg_sys::Node,
    sortable: bool,
) -> Option<UnreadableField> {
    let vars = expr.collect_nodes::<pg_sys::Var>();
    let one_table = vars
        .iter()
        .all(|var| (**var).varno as pg_sys::Index == context.heap_rti && (**var).varattno > 0);
    let unsupported = expr.any(|node| match (*node).type_ {
        pg_sys::NodeTag::T_SubPlan
        | pg_sys::NodeTag::T_AlternativeSubPlan
        | pg_sys::NodeTag::T_Param
        | pg_sys::NodeTag::T_Aggref
        | pg_sys::NodeTag::T_WindowFunc => true,
        // The remedy for a vector distance is to index the vector column.
        pg_sys::NodeTag::T_OpExpr => {
            VectorMetric::from_opoid((*node.cast::<pg_sys::OpExpr>()).opno).is_some()
        }
        _ => false,
    });
    if vars.is_empty() || !one_table || unsupported || nodecast!(Var, expr).is_some() {
        return None;
    }
    // The deparsed text has no COLLATE and no PlaceHolderVar, so an index on it does not match.
    let deparses_fully = !expr.any(|node| match (*node).type_ {
        pg_sys::NodeTag::T_PlaceHolderVar => true,
        pg_sys::NodeTag::T_RelabelType => {
            let cast = &*node.cast::<pg_sys::RelabelType>();
            cast.resultcollid != pg_sys::exprCollation(cast.arg.cast())
        }
        _ => false,
    });
    let indexable = sortable
        && deparses_fully
        && !pg_sys::contain_mutable_functions(expr)
        && !pg_sys::expression_returns_set(expr);
    Some(UnreadableField::unsorted_expression(
        deparse_expr(
            Some(&PlannerContext::from_planner(root)),
            &context.heaprel,
            expr,
        ),
        context.indexrel()?,
        pg_sys::exprType(expr),
        indexable,
    ))
}

/// The partitions of a table share one text when their indexes have one parent index.
unsafe fn shared_by_partitions(
    root: *mut pg_sys::PlannerInfo,
    rti: pg_sys::Index,
    index: &PgSearchRelation,
    field: UnreadableField,
) -> UnreadableField {
    // The planner gives the table of a partition, so finding it reads no catalog.
    let children = (*root).append_rel_array;
    if (*index.rd_rel).relispartition
        && !children.is_null()
        && let Some(child) = (*children.add(rti as usize)).as_ref()
        && child.parent_reloid != pg_sys::InvalidOid
    {
        return field.shared_through(child.parent_reloid);
    }
    field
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

        let Some(var) = extract_any_var_from_expr(expr) else {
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
        // A table Var has a heap attribute number. For a view or subquery,
        // varattno is a position in its target list.
        let reads_heap = unsafe { PgList::<pg_sys::RangeTblEntry>::from_pg((*parse).rtable) }
            .get_ptr(varno as usize - 1)
            .is_some_and(|rte| unsafe { (*rte).rtekind } == pg_sys::RTEKind::RTE_RELATION);
        let Some((sort_type, _, field_name_opt)) = (unsafe {
            analyze_sort_expression(
                expr,
                VarContext::from_query(parse),
                reads_heap.then_some(context),
            )
        }) else {
            return false;
        };

        match sort_type {
            SortExpressionType::Score => {
                // Score is always sortable
                continue;
            }
            SortExpressionType::Lower => {
                let Some(field_name) = field_name_opt else {
                    return false;
                };
                let Some(hf) = context.resolve_column_field(&field_name.root()) else {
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
                let Some(hf) = context.resolve_column_field(&field_name.root()) else {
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
                if !hf.field.is_raw_sortable()
                    || !sortable_at_position(&hf.field.field_type(), position)
                {
                    return false;
                }
            }
            SortExpressionType::VectorDistance { .. } => {
                let direction = unsafe {
                    SortDirection::from_sort_op((*sort_clause).sortop, (*sort_clause).nulls_first)
                };
                // In step with `VectorSortReason::for_distance_key`.
                let score_selected = unsafe {
                    (*parse)
                        .targetList
                        .cast::<pg_sys::Node>()
                        .contains_score_for_relation(score_funcoids(), varno)
                };
                if position != 0 || direction != Some(SortDirection::AscNullsLast) || score_selected
                {
                    return false;
                }
            }
            SortExpressionType::VectorMetricMismatch { .. } => {
                // Operator/opclass disagreement; not pushable.
                return false;
            }
        }
    }

    target_relation_context.is_some()
}
