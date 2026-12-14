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

//! Why the vector index does not serve a vector distance `ORDER BY`, and the planner warning that
//! says so. The scans decide when to warn and add the table; every vector text is written here.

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
use crate::postgres::planner_warnings::WarningText;
use crate::postgres::var::{VarContext, strip_identity_wrappers};
use crate::schema::SearchFieldType;
use crate::vector::metric::VectorMetric;
use pgrx::{PgList, pg_sys};

/// A vector distance ORDER BY on an indexed vector column that the vector index does not serve.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorSortDecline {
    /// The indexed vector column.
    pub column: FieldName,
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
    WrappedDistance {
        metric: VectorMetric,
    },
    /// The distance is computed on a cast or a function of the column.
    ColumnExpression,
    // The query vector
    QueryVectorFromRow,
    QueryVectorVolatile,
    QueryVectorSubquery,
    // The index
    MetricMismatch {
        index: VectorMetric,
        operator: VectorMetric,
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
                reason: VectorSortReason::MetricMismatch {
                    index: field_metric,
                    operator: op_metric,
                },
            });
        }

        let (opexpr, metric, column) = find_distance_operator(node, context, source)?;
        if opexpr.cast::<pg_sys::Node>() != node {
            return Some(Self {
                column,
                reason: VectorSortReason::WrappedDistance { metric },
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
        Some(Self { column, reason })
    }

    /// The planner warning for this decline.
    pub fn warning(&self) -> WarningText {
        let column = &self.column;
        let (short, why, hint): (String, String, String) = match &self.reason {
            VectorSortReason::NotFirstKey => (
                "the distance is not the first ORDER BY key".into(),
                "The index orders rows by distance, so it cannot order them by another key first."
                    .into(),
                "Put the distance first. Sortable index columns can follow it as tiebreakers."
                    .into(),
            ),
            VectorSortReason::Descending => (
                "the distance is sorted descending".into(),
                "The index returns the nearest rows first.".into(),
                "Farthest-first ordering is not supported yet. Without DESC, the index returns \
                 the nearest rows."
                    .into(),
            ),
            VectorSortReason::NullsFirst => (
                "the distance is sorted NULLS FIRST".into(),
                format!("The index never returns rows whose \"{column}\" is NULL."),
                format!(
                    "Use NULLS LAST, the default for ascending order, and select the rows with a \
                     NULL vector separately, with WHERE {column} IS NULL."
                ),
            ),
            VectorSortReason::TooManyKeys { max } => (
                format!("ORDER BY has more than {max} keys"),
                format!(
                    "The index takes the distance and at most {} tiebreakers.",
                    max.saturating_sub(1)
                ),
                format!("Drop tiebreakers until ORDER BY has at most {max} keys."),
            ),
            VectorSortReason::ScoreTiebreak => (
                "pdb.score() breaks distance ties".into(),
                "A vector search computes no BM25 score.".into(),
                "Break ties with a sortable index column. To rank by text relevance and distance \
                 together, combine the two searches with reciprocal rank fusion: \
                 https://www.paradedb.com/docs/reference/hybrid/rrf"
                    .into(),
            ),
            VectorSortReason::TiebreakerNotSortable { tiebreaker } => (
                match tiebreaker {
                    Some(tiebreaker) => {
                        format!("the tiebreaker \"{tiebreaker}\" is not a sortable index column")
                    }
                    None => "a tiebreaker is not a sortable index column".into(),
                },
                "The index breaks distance ties only with columns it stores for sorting.".into(),
                "Add the column to the ParadeDB index; text tiebreakers need the literal \
                 tokenizer. Or break ties with a column that is already sortable."
                    .into(),
            ),
            VectorSortReason::ScoreSelected => (
                "pdb.score() is selected from the table ordered by distance".into(),
                "A vector search computes no BM25 score.".into(),
                "pdb.score() beside a vector ORDER BY is not supported yet. To show both \
                 rankings, combine a BM25 search and a vector search with reciprocal rank \
                 fusion: https://www.paradedb.com/docs/reference/hybrid/rrf"
                    .into(),
            ),
            VectorSortReason::WrappedDistance { metric } => {
                let op = metric.operator();
                let similarity = match metric {
                    VectorMetric::Cosine => format!("1 - ({column} <=> <query vector>)"),
                    VectorMetric::InnerProduct => format!("({column} <#> <query vector>) * -1"),
                    VectorMetric::L2 => format!("-({column} <-> <query vector>)"),
                };
                (
                    "the distance is inside an expression".into(),
                    "The index serves only the distance operator itself, sorted ascending.".into(),
                    format!(
                        "Sorting by a similarity expression is not supported yet. ORDER BY \
                         {column} {op} <query vector> ranks rows the same way as ORDER BY \
                         {similarity} DESC; compute the similarity in the SELECT list."
                    ),
                )
            }
            VectorSortReason::ColumnExpression => (
                format!("the distance is computed on an expression of \"{column}\""),
                format!(
                    "The index stores {column} itself, so it cannot rank by a cast or a function \
                     of it."
                ),
                format!(
                    "Compute the distance on {column} itself. The index already scores quantized \
                     vectors, so a halfvec cast or a truncated prefix is not needed for speed."
                ),
            ),
            VectorSortReason::QueryVectorFromRow => (
                "the query vector depends on the current row".into(),
                "The index searches for one query vector per scan.".into(),
                "A search per outer row, as in a LATERAL join, is not supported yet. Pass the \
                 query vector as a literal, a bind parameter or a scalar subquery that does not \
                 reference the outer query."
                    .into(),
            ),
            VectorSortReason::QueryVectorVolatile => (
                "the query vector calls a volatile function".into(),
                "A volatile query vector can change between rows, so the index cannot search for \
                 it once."
                    .into(),
                "Compute the query vector first and pass it as a bind parameter.".into(),
            ),
            VectorSortReason::QueryVectorSubquery => (
                "the query vector is a subquery".into(),
                "A join ordered by vector distance takes its query vector only as a literal or a \
                 bind parameter."
                    .into(),
                "A subquery query vector in a join is not supported yet. Read the vector first \
                 and pass it as a bind parameter."
                    .into(),
            ),
            VectorSortReason::MetricMismatch { index, operator } => (
                format!(
                    "ORDER BY uses {} ({}) but the index stores \"{column}\" with {} ({})",
                    operator.operator(),
                    operator.description(),
                    index.opclass_name(),
                    index.description(),
                ),
                "The index ranks rows by its own distance, which orders them differently.".into(),
                format!(
                    "Use {} to match the index, or rebuild the index with {} on {column}.",
                    index.operator(),
                    operator.opclass_name(),
                ),
            ),
        };
        WarningText {
            message: format!("vector index not used for ORDER BY on \"{column}\": {short}"),
            detail: Some(format!(
                "{why} PostgreSQL computes the distance of every matching row and sorts them."
            )),
            hint: Some(format!(
                "{hint} To disable this warning: SET paradedb.planner_warnings = 'off'"
            )),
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
    use crate::vector::metric::VectorMetric;

    const DISABLE: &str = "To disable this warning: SET paradedb.planner_warnings = 'off'";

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
            VectorSortReason::WrappedDistance {
                metric: VectorMetric::L2,
            },
            VectorSortReason::WrappedDistance {
                metric: VectorMetric::Cosine,
            },
            VectorSortReason::WrappedDistance {
                metric: VectorMetric::InnerProduct,
            },
            VectorSortReason::ColumnExpression,
            VectorSortReason::QueryVectorFromRow,
            VectorSortReason::QueryVectorVolatile,
            VectorSortReason::QueryVectorSubquery,
            VectorSortReason::MetricMismatch {
                index: VectorMetric::Cosine,
                operator: VectorMetric::L2,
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
                | VectorSortReason::WrappedDistance { .. }
                | VectorSortReason::ColumnExpression
                | VectorSortReason::QueryVectorFromRow
                | VectorSortReason::QueryVectorVolatile
                | VectorSortReason::QueryVectorSubquery
                | VectorSortReason::MetricMismatch { .. } => {}
            }
        }
        reasons
    }

    #[test]
    fn every_vector_sort_warning_follows_the_style_rules() {
        for reason in every_reason() {
            let text = VectorSortDecline {
                column: FieldName::from("embedding"),
                reason: reason.clone(),
            }
            .warning();

            let message = &text.message;
            assert!(
                message.starts_with("vector index not used for ORDER BY on \"embedding\": "),
                "{reason:?}: {message}"
            );
            assert!(
                message.starts_with(|c: char| c.is_lowercase()),
                "{reason:?}: {message}"
            );
            assert!(!message.ends_with('.'), "{reason:?}: {message}");

            let detail = text.detail.expect("every vector warning has a DETAIL");
            assert!(
                detail.starts_with(|c: char| c.is_uppercase()),
                "{reason:?}: {detail}"
            );
            assert!(detail.ends_with('.'), "{reason:?}: {detail}");

            let hint = text.hint.expect("every vector warning has a HINT");
            let advice = hint
                .strip_suffix(DISABLE)
                .unwrap_or_else(|| panic!("{reason:?}: {hint}"))
                .trim_end();
            assert!(
                advice.starts_with(|c: char| c.is_uppercase()) || advice.starts_with("pdb."),
                "{reason:?}: {hint}"
            );
            let ends_in_url = advice
                .rsplit(' ')
                .next()
                .is_some_and(|word| word.starts_with("https://"));
            assert!(advice.ends_with('.') || ends_in_url, "{reason:?}: {hint}");

            for part in [message.as_str(), detail.as_str(), hint.as_str()] {
                assert!(!part.contains("  "), "{reason:?}: {part}");
                assert!(part.is_ascii(), "{reason:?}: {part}");
            }
        }
    }

    #[test]
    fn vector_sort_warning_names_the_metrics() {
        let text = VectorSortDecline {
            column: FieldName::from("vec"),
            reason: VectorSortReason::MetricMismatch {
                index: VectorMetric::Cosine,
                operator: VectorMetric::L2,
            },
        }
        .warning();
        assert_eq!(
            text.message,
            "vector index not used for ORDER BY on \"vec\": ORDER BY uses <-> (L2 distance) but \
             the index stores \"vec\" with vector_cosine_ops (cosine distance)"
        );
        assert_eq!(
            text.hint.as_deref(),
            Some(
                "Use <=> to match the index, or rebuild the index with vector_l2_ops on vec. To \
                 disable this warning: SET paradedb.planner_warnings = 'off'"
            )
        );
    }
}
