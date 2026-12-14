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

//! Why the ParadeDB index does not serve a vector distance `ORDER BY`, and the planner warning
//! that says so. The scans decide when to warn and add the table; every vector text is written here.

use std::ffi::CStr;

use crate::api::{FieldName, SortDirection};
use crate::nodecast;
use crate::postgres::customscan::node::CustomScanNodeExt;
use crate::postgres::customscan::orderby::{
    SortExpressionType, extract_vector_distance, resolve_vector_expr,
};
use crate::postgres::customscan::pullup::{ResTarget, SourceContext};
use crate::postgres::customscan::score_funcoids;
use crate::postgres::node::{NodeExt, WalkControl};
use crate::postgres::planner_warnings::{WarningText, feature_request};
use crate::postgres::var::{VarContext, strip_identity_wrappers};
use crate::schema::SearchFieldType;
use crate::vector::metric::VectorMetric;
use pgrx::{PgList, pg_sys};

/// A vector distance ORDER BY on an indexed vector column that the ParadeDB index does not serve.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorSortDecline {
    /// The indexed vector column.
    pub column: FieldName,
    /// The distance operator the ORDER BY uses.
    pub operator: VectorMetric,
    pub reason: VectorSortReason,
}

/// Why the index does not serve the ORDER BY.
#[derive(Clone, Debug, PartialEq)]
pub enum VectorSortReason {
    // The distance key
    NotFirstKey,
    Descending,
    NullsFirst,
    TooManyKeys {
        max: usize,
    },
    // Tiebreakers
    ScoreTiebreak,
    /// `None` when the scan cannot name the column.
    TiebreakerNotSortable {
        tiebreaker: Option<String>,
    },
    // The rest of the query
    ScoreSelected,
    // The distance expression
    /// The distance sits inside another expression, as in `1 - (vec <=> q) DESC`.
    WrappedDistance,
    /// The distance is computed on a cast or a function of the column.
    ColumnExpression,
    // The query vector
    QueryVectorFromRow,
    QueryVectorVolatile,
    QueryVectorSubquery,
    // The index
    /// The operator's metric differs from the metric `index` stores the column with.
    MetricMismatch {
        index: VectorMetric,
    },
}

impl VectorSortReason {
    /// The reason a distance at `position` in ORDER BY, sorted `direction`, is not served, or
    /// `None` when it is. Checked in this order: position, direction, `pdb.score()` selected.
    pub unsafe fn for_distance_key(
        root: *mut pg_sys::PlannerInfo,
        rti: pg_sys::Index,
        position: usize,
        direction: SortDirection,
    ) -> Option<Self> {
        if position != 0 {
            return Some(Self::NotFirstKey);
        }
        match direction {
            SortDirection::AscNullsLast => {}
            SortDirection::AscNullsFirst => return Some(Self::NullsFirst),
            SortDirection::DescNullsFirst | SortDirection::DescNullsLast => {
                return Some(Self::Descending);
            }
        }
        if score_selected(root, rti) {
            return Some(Self::ScoreSelected);
        }
        None
    }
}

impl VectorSortDecline {
    /// The decline for an ORDER BY expression with a distance operator over `source`'s
    /// indexed vector column, or `None` when it has none or is served as written.
    pub unsafe fn for_expression(
        node: *mut pg_sys::Node,
        context: VarContext,
        source: &SourceContext,
        allow_init_plan: bool,
    ) -> Option<Self> {
        let node = strip_identity_wrappers(node);

        if let Some((var, sort)) = extract_vector_distance(node, context, source, allow_init_plan) {
            let SortExpressionType::VectorMetricMismatch {
                field_metric,
                op_metric,
            } = sort
            else {
                return None;
            };
            if (*var).varno as pg_sys::Index != source.heap_rti {
                return None;
            }
            return Some(Self {
                column: source.get_attname((*var).varattno)?,
                operator: op_metric,
                reason: VectorSortReason::MetricMismatch {
                    index: field_metric,
                },
            });
        }

        let (opexpr, operator, column) = find_distance_operator(node, context, source)?;
        if opexpr.cast::<pg_sys::Node>() != node {
            return Some(Self {
                column,
                operator,
                reason: VectorSortReason::WrappedDistance,
            });
        }

        let args = PgList::<pg_sys::Node>::from_pg((*opexpr).args);
        let (Some(left), Some(right)) = (args.get_ptr(0), args.get_ptr(1)) else {
            return None;
        };
        let query_vector = if resolve_vector_expr(left, context, source).is_some() {
            right
        } else if resolve_vector_expr(right, context, source).is_some() {
            left
        } else {
            return Some(Self {
                column,
                operator,
                reason: VectorSortReason::ColumnExpression,
            });
        };

        let reason = if pg_sys::contain_volatile_functions(query_vector) {
            VectorSortReason::QueryVectorVolatile
        } else if query_vector.contains_type(pg_sys::NodeTag::T_Var)
            || query_vector.contains_type(pg_sys::NodeTag::T_SubPlan)
            || matches!(context, VarContext::Planner(root) if !root.is_null() && query_vector.contains_correlated_param(root))
        {
            VectorSortReason::QueryVectorFromRow
        } else if query_vector.contains_exec_param()
            || query_vector.contains_type(pg_sys::NodeTag::T_SubLink)
        {
            VectorSortReason::QueryVectorSubquery
        } else {
            return None;
        };
        Some(Self {
            column,
            operator,
            reason,
        })
    }

    /// The planner warning for this decline. The message names the cause and the action and
    /// points at the HINT, so a client that shows only the message still says what to do. The
    /// HINT gives the rewrite and, for a shape not supported yet, a feature request.
    pub fn warning(&self) -> WarningText {
        let column = &self.column;
        let operator = self.operator;
        let distance = format!("{column} {} <query vector>", operator.operator());
        let rrf = "reciprocal rank fusion (https://www.paradedb.com/docs/reference/hybrid/rrf)";
        let request = feature_request("this feature");
        let (cause, action, hint): (String, &str, String) = match &self.reason {
            VectorSortReason::NotFirstKey => (
                format!("{distance} is not its first key"),
                "Put the distance first as shown in the HINT.",
                format!(
                    "Use ORDER BY {distance}, followed by sortable index columns as tiebreakers."
                ),
            ),
            VectorSortReason::Descending => (
                "the distance is sorted DESC".into(),
                "Farthest-first search is not supported yet; use the nearest-first form shown in \
                 the HINT.",
                format!(
                    "Remove DESC: ORDER BY {distance} returns the nearest rows first. {request}"
                ),
            ),
            VectorSortReason::NullsFirst => (
                "the distance is sorted NULLS FIRST".into(),
                "Use NULLS LAST as shown in the HINT.",
                format!(
                    "Use ORDER BY {distance}; NULLS LAST is the default. The index never returns \
                     rows with a NULL {column}, so select them separately with WHERE {column} IS \
                     NULL."
                ),
            ),
            VectorSortReason::TooManyKeys { max } => (
                format!("it has more than {max} keys"),
                "Remove tiebreakers as shown in the HINT.",
                format!(
                    "Keep ORDER BY {distance} and at most {} tiebreakers.",
                    max.saturating_sub(1)
                ),
            ),
            VectorSortReason::ScoreTiebreak => (
                "pdb.score() breaks distance ties, and a vector search computes no BM25 score"
                    .into(),
                "Break ties with an index column as shown in the HINT.",
                format!(
                    "Break ties with a sortable index column, as in ORDER BY {distance}, \
                     <column>. To rank by BM25 and distance together, use {rrf}."
                ),
            ),
            VectorSortReason::TiebreakerNotSortable { tiebreaker } => {
                let (cause, subject, example) = match tiebreaker {
                    Some(name) => (
                        format!("the tiebreaker \"{name}\" is not a sortable index column"),
                        name.as_str(),
                        name.as_str(),
                    ),
                    None => (
                        "a tiebreaker is not a sortable index column".into(),
                        "the tiebreaker",
                        "<column>",
                    ),
                };
                (
                    cause,
                    "Make the tiebreaker sortable as shown in the HINT.",
                    format!(
                        "Index {subject} as a sortable column; a text column needs the literal or \
                         literal normalized tokenizer, such as {example}::pdb.literal. Or break \
                         ties with a column that is already sortable."
                    ),
                )
            }
            VectorSortReason::ScoreSelected => (
                "the query also selects pdb.score() from this table, and a vector search computes \
                 no BM25 score"
                    .into(),
                "Remove pdb.score() or combine the searches as shown in the HINT.",
                format!(
                    "Remove pdb.score() from the SELECT list. To rank by BM25 and distance \
                     together, use {rrf}. Scoring the rows of a vector search is not supported \
                     yet. {request}"
                ),
            ),
            VectorSortReason::WrappedDistance => {
                let similarity = match operator {
                    VectorMetric::Cosine => format!("1 - ({distance})"),
                    VectorMetric::InnerProduct => format!("({distance}) * -1"),
                    VectorMetric::L2 => format!("-({distance})"),
                };
                (
                    format!("the distance {distance} is inside an expression"),
                    "Order by the distance itself as shown in the HINT.",
                    format!(
                        "If the expression is a similarity such as {similarity}, ORDER BY \
                         {distance} returns the rows in the same order as ORDER BY {similarity} \
                         DESC; compute the similarity in the SELECT list."
                    ),
                )
            }
            VectorSortReason::ColumnExpression => (
                format!(
                    "the distance is computed on an expression of \"{column}\", such as a cast"
                ),
                "Compute the distance on the column itself as shown in the HINT.",
                format!(
                    "Use ORDER BY {distance}. The index already scores quantized vectors, so a \
                     halfvec cast or a truncated prefix is not needed for speed."
                ),
            ),
            VectorSortReason::QueryVectorFromRow => (
                "the query vector depends on the current row".into(),
                "Pass one query vector for the whole query as shown in the HINT.",
                format!(
                    "Pass the query vector as a literal or a bind parameter. In a single-table \
                     query, a scalar subquery that does not reference the outer query also works. \
                     A search per outer row, as in a LATERAL join, is not supported yet. {request}"
                ),
            ),
            VectorSortReason::QueryVectorVolatile => (
                "the query vector calls a volatile function".into(),
                "Compute the query vector first as shown in the HINT.",
                "Compute the query vector before the query and pass it as a bind parameter.".into(),
            ),
            VectorSortReason::QueryVectorSubquery => (
                "the query vector of a join is a subquery".into(),
                "Pass the query vector as a parameter as shown in the HINT.",
                format!(
                    "In a join, pass the query vector as a literal or a bind parameter. A subquery \
                     query vector in a join is not supported yet. {request}"
                ),
            ),
            VectorSortReason::MetricMismatch { index } => (
                format!(
                    "it uses {} ({}) and the index stores \"{column}\" with {} ({})",
                    operator.operator(),
                    operator.description(),
                    index.opclass_name(),
                    index.description(),
                ),
                "Match the operator to the index as shown in the HINT.",
                format!(
                    "Use ORDER BY {column} {} <query vector>, or rebuild the index with {column} \
                     {} in its column list.",
                    index.operator(),
                    operator.opclass_name(),
                ),
            ),
        };
        WarningText {
            message: format!(
                "ORDER BY on \"{column}\" does not use the ParadeDB index because {cause}, so \
                 PostgreSQL sorts every matching row. {action}"
            ),
            hint: Some(hint),
        }
    }
}

/// Whether the target list computes `pdb.score()` of the relation at `rti`, or of a table it is a
/// partition of. ORDER BY keys are left to the pathkeys, which decline a score key on their own.
unsafe fn score_selected(root: *mut pg_sys::PlannerInfo, rti: pg_sys::Index) -> bool {
    if root.is_null() || (*root).parse.is_null() {
        return false;
    }
    let sort_refs = PgList::<pg_sys::SortGroupClause>::from_pg((*(*root).parse).sortClause)
        .iter_ptr()
        .map(|clause| (*clause).tleSortGroupRef)
        .collect::<Vec<_>>();
    let append_rels = PgList::<pg_sys::AppendRelInfo>::from_pg((*root).append_rel_list);
    let mut relations = vec![rti];
    while let Some(parent) = append_rels
        .iter_ptr()
        .find(|appinfo| (**appinfo).child_relid == *relations.last().unwrap())
        .map(|appinfo| (*appinfo).parent_relid)
    {
        relations.push(parent);
    }
    PgList::<pg_sys::TargetEntry>::from_pg((*root).processed_tlist)
        .iter_ptr()
        .filter(|entry| !sort_refs.contains(&(**entry).ressortgroupref))
        .any(|entry| {
            relations.iter().any(|relation| {
                (*entry)
                    .expr
                    .cast::<pg_sys::Node>()
                    .contains_score_for_relation(score_funcoids(), *relation)
            })
        })
}

/// The first distance operator (`<->`, `<=>`, `<#>`) in `node` with an operand that holds
/// `source`'s indexed vector column, with the operator's metric and the column. Operators are
/// matched by name, so the distance of a cast such as `halfvec` is found too.
unsafe fn find_distance_operator(
    node: *mut pg_sys::Node,
    context: VarContext,
    source: &SourceContext,
) -> Option<(*mut pg_sys::OpExpr, VectorMetric, FieldName)> {
    let mut found = None;
    node.walk(|child| {
        let Some(opexpr) = nodecast!(OpExpr, child) else {
            return WalkControl::Continue;
        };
        let Some(metric) = operator_metric((*opexpr).opno) else {
            return WalkControl::Continue;
        };
        let args = PgList::<pg_sys::Node>::from_pg((*opexpr).args);
        match args
            .iter_ptr()
            .find_map(|arg| vector_column_in(arg, context, source))
        {
            Some(column) => {
                found = Some((opexpr, metric, column));
                WalkControl::Break
            }
            None => WalkControl::Continue,
        }
    });
    found
}

/// The metric named by a distance operator's symbol.
unsafe fn operator_metric(opno: pg_sys::Oid) -> Option<VectorMetric> {
    let name = pg_sys::get_opname(opno);
    if name.is_null() {
        return None;
    }
    let metric = CStr::from_ptr(name)
        .to_str()
        .ok()
        .and_then(VectorMetric::from_operator_name);
    pg_sys::pfree(name.cast());
    metric
}

/// The name of `source`'s indexed vector column when `node` holds a Var of it at this query level.
unsafe fn vector_column_in(
    node: *mut pg_sys::Node,
    context: VarContext,
    source: &SourceContext,
) -> Option<FieldName> {
    let mut column = None;
    node.walk(|child| {
        let Some(var) = nodecast!(Var, child) else {
            return WalkControl::Continue;
        };
        if (*var).varlevelsup != 0 || (*var).varno as pg_sys::Index != source.heap_rti {
            return WalkControl::Continue;
        }
        let (relid, attno) = context.var_relation(var);
        if relid != source.heaprel.oid() {
            return WalkControl::Continue;
        }
        let is_vector = source
            .resolve_heap_field(ResTarget::Attno(attno))
            .is_some_and(|hf| matches!(hf.field.field_type(), SearchFieldType::Vector(..)));
        if !is_vector {
            return WalkControl::Continue;
        }
        column = source.get_attname(attno);
        WalkControl::Break
    });
    column
}

#[cfg(test)]
mod tests {
    use super::{VectorSortDecline, VectorSortReason};
    use crate::api::FieldName;
    use crate::postgres::planner_warnings::feature_request;
    use crate::vector::metric::VectorMetric;

    /// One of each reason; the match fails to compile when a reason is added without a case here.
    fn every_reason() -> Vec<VectorSortReason> {
        let reasons = vec![
            VectorSortReason::NotFirstKey,
            VectorSortReason::Descending,
            VectorSortReason::NullsFirst,
            VectorSortReason::TooManyKeys { max: 5 },
            VectorSortReason::ScoreTiebreak,
            VectorSortReason::TiebreakerNotSortable {
                tiebreaker: Some("body".into()),
            },
            VectorSortReason::TiebreakerNotSortable { tiebreaker: None },
            VectorSortReason::ScoreSelected,
            VectorSortReason::WrappedDistance,
            VectorSortReason::ColumnExpression,
            VectorSortReason::QueryVectorFromRow,
            VectorSortReason::QueryVectorVolatile,
            VectorSortReason::QueryVectorSubquery,
            VectorSortReason::MetricMismatch {
                index: VectorMetric::L2,
            },
        ];
        for reason in &reasons {
            match reason {
                VectorSortReason::NotFirstKey
                | VectorSortReason::Descending
                | VectorSortReason::NullsFirst
                | VectorSortReason::TooManyKeys { .. }
                | VectorSortReason::ScoreTiebreak
                | VectorSortReason::TiebreakerNotSortable { .. }
                | VectorSortReason::ScoreSelected
                | VectorSortReason::WrappedDistance
                | VectorSortReason::ColumnExpression
                | VectorSortReason::QueryVectorFromRow
                | VectorSortReason::QueryVectorVolatile
                | VectorSortReason::QueryVectorSubquery
                | VectorSortReason::MetricMismatch { .. } => {}
            }
        }
        reasons
    }

    /// The shapes that are missing features rather than rewrites: their HINT asks for them.
    fn not_supported_yet(reason: &VectorSortReason) -> bool {
        matches!(
            reason,
            VectorSortReason::Descending
                | VectorSortReason::ScoreSelected
                | VectorSortReason::QueryVectorFromRow
                | VectorSortReason::QueryVectorSubquery
        )
    }

    #[test]
    fn every_vector_sort_warning_follows_the_style_rules() {
        let request = feature_request("this feature");
        for operator in [
            VectorMetric::L2,
            VectorMetric::Cosine,
            VectorMetric::InnerProduct,
        ] {
            for reason in every_reason() {
                let text = VectorSortDecline {
                    column: FieldName::from("embedding"),
                    operator,
                    reason: reason.clone(),
                }
                .warning();

                // Message: the column, the cause, the cost, then an action that points at the HINT.
                let message = &text.message;
                let (cause, action) = message
                    .strip_prefix(
                        "ORDER BY on \"embedding\" does not use the ParadeDB index because ",
                    )
                    .and_then(|rest| rest.split_once(", so PostgreSQL sorts every matching row. "))
                    .unwrap_or_else(|| panic!("{reason:?}: {message}"));
                assert!(
                    cause.starts_with(|c: char| c.is_lowercase()),
                    "{reason:?}: {message}"
                );
                assert!(
                    action.starts_with(|c: char| c.is_uppercase()),
                    "{reason:?}: {message}"
                );
                assert!(
                    action.ends_with("shown in the HINT."),
                    "{reason:?}: {message}"
                );
                assert!(!message.contains("vector index"), "{reason:?}: {message}");

                // HINT: full sentences, ending with the feature request exactly where the shape
                // is not supported yet.
                let hint = text.hint.expect("every vector warning has a HINT");
                assert!(
                    hint.starts_with(|c: char| c.is_uppercase()),
                    "{reason:?}: {hint}"
                );
                assert_eq!(
                    hint.ends_with(&request),
                    not_supported_yet(&reason),
                    "{reason:?}: {hint}"
                );
                assert!(
                    hint.ends_with('.') || hint.ends_with(&request),
                    "{reason:?}: {hint}"
                );
                assert!(!hint.contains("planner_warnings"), "{reason:?}: {hint}");

                for part in [message.as_str(), hint.as_str()] {
                    assert!(!part.contains("  "), "{reason:?}: {part}");
                    assert!(part.is_ascii(), "{reason:?}: {part}");
                }
            }
        }
    }

    #[test]
    fn vector_sort_warning_names_the_metrics() {
        let text = VectorSortDecline {
            column: FieldName::from("vec"),
            operator: VectorMetric::L2,
            reason: VectorSortReason::MetricMismatch {
                index: VectorMetric::Cosine,
            },
        }
        .warning();
        assert_eq!(
            text.message,
            "ORDER BY on \"vec\" does not use the ParadeDB index because it uses <-> (L2 \
             distance) and the index stores \"vec\" with vector_cosine_ops (cosine distance), so \
             PostgreSQL sorts every matching row. Match the operator to the index as shown in \
             the HINT."
        );
        assert_eq!(
            text.hint.as_deref(),
            Some(
                "Use ORDER BY vec <=> <query vector>, or rebuild the index with vec vector_l2_ops \
                 in its column list."
            )
        );
    }
}
