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

//! The distinct vector pushdown: `GROUP BY key ORDER BY MIN(vec <op> query) LIMIT K` asks the
//! vector scan of the key's table for the K keys with the nearest rows, one row per key. The
//! aggregate stays above the scan as the final best-per-key step.

use super::GroupingShape;
use super::datafusion_build::populate_required_fields;
use super::join_targetlist::{
    AggKind, ExtractedDataFusionTarget, GroupingTransform, SourceVectorOrdering,
    extract_aggregate_targetlist,
};
use super::privdat::{DataFusionTopK, TopKSortTarget};
use crate::api::{FieldName, OrderByFeature, SortDirection, VectorDistinctKey};
use crate::postgres::customscan::CreateUpperPathsHookArgs;
use crate::postgres::customscan::joinscan::build::RelNode;
use crate::postgres::customscan::pullup::SourceContext;
use crate::query::SearchQueryInput;
use crate::query::pdb_query::pdb;
use crate::scan::info::ScanMode;
use pgrx::pg_sys;
use std::sync::Arc;
use tantivy::vector::Nulls;

/// Extracts the query for the pushdown, returning its target list and the distinct key, when the
/// query has the shape the pushdown takes. `None` leaves the query to ordinary aggregation.
///
/// The shape: one group column, a fast field of the table that owns the vector; a
/// `MIN(vec <op> query)` as the only aggregate, with no `FILTER`; no `HAVING`; ordered by the
/// aggregate ascending, optionally then the key; a constant `LIMIT` and `OFFSET`. Under a join the
/// key must be the vector table's equality join key, and nothing filters its rows after its scan.
///
/// # Safety
///
/// `args` must hold the planner's live state for the query that `sources` and `plan` were built
/// from, and each of `multi_table_clauses` must point to a live expression of that query.
pub(super) unsafe fn plan_pushdown(
    args: &CreateUpperPathsHookArgs,
    sources: &[SourceContext],
    plan: &RelNode,
    shape: GroupingShape,
    multi_table_clauses: &[*mut pg_sys::Expr],
) -> Option<(ExtractedDataFusionTarget, FieldName)> {
    // SAFETY: the planner's parse tree outlives planning, and is checked for null.
    let parse = unsafe { args.root().parse.as_ref() }?;
    if parse.sortClause.is_null() || parse.limitCount.is_null() || !parse.havingQual.is_null() {
        return None;
    }
    // SAFETY: the caller's contract is the extraction's.
    let extracted =
        unsafe { extract_aggregate_targetlist(args, sources, plan, shape, None, true) }.ok()?;
    // SAFETY: the same planner state the target list was extracted from.
    let topk = unsafe { super::detect_join_aggregate_topk(args, &extracted, shape) }.ok()??;
    let key = distinct_key(plan, &extracted, &topk, !multi_table_clauses.is_empty())?;
    // The fields the query reads must all come from the index, as for any aggregate scan.
    let mut with_fields = plan.clone();
    // SAFETY: `multi_table_clauses` are live expressions of this query, per the caller.
    unsafe {
        populate_required_fields(
            &mut with_fields,
            extracted.targetlist(),
            multi_table_clauses,
        )
    }
    .ok()?;
    Some((extracted, key))
}

/// The group column, when the extracted query has the pushdown's shape.
fn distinct_key(
    plan: &RelNode,
    extracted: &ExtractedDataFusionTarget,
    topk: &DataFusionTopK,
    has_multi_table_clauses: bool,
) -> Option<FieldName> {
    let SourceVectorOrdering { plan_position, .. } = extracted.vector_order_by()?;
    let targetlist = extracted.targetlist();
    let ([aggregate], true) = (
        &targetlist.aggregates[..],
        targetlist.window_aggregates.is_empty(),
    ) else {
        return None;
    };
    if !matches!(aggregate.agg_kind, AggKind::VectorDistance(_)) {
        return None;
    }
    let [key] = &targetlist.group_columns[..] else {
        return None;
    };
    if key.row_value
        || key.transform != GroupingTransform::Identity
        || key.plan_position != *plan_position
    {
        return None;
    }
    let limit_is_constant = topk
        .limit
        .as_ref()
        .is_some_and(|limit| limit.static_value().is_some());
    let offset_is_constant = topk
        .offset
        .as_ref()
        .is_none_or(|offset| offset.static_value().is_some());
    let orders_by_distance = matches!(
        topk.sorts.as_slice(),
        [(TopKSortTarget::Aggregate(0), SortDirection::AscNullsLast)]
            | [
                (TopKSortTarget::Aggregate(0), SortDirection::AscNullsLast),
                (TopKSortTarget::GroupColumn(0), _)
            ]
    );
    if !limit_is_constant || !offset_is_constant || !orders_by_distance {
        return None;
    }

    if !matches!(plan, RelNode::Scan(_)) {
        let source_rti = plan
            .source_at_plan_position(*plan_position)?
            .scan_info
            .heap_rti;
        let is_join_key = plan.join_keys().iter().any(|pair| {
            (pair.outer_rti == source_rti && pair.outer_attno == key.attno)
                || (pair.inner_rti == source_rti && pair.inner_attno == key.attno)
        });
        if !plan.supports_vector_order_by(source_rti)
            || !is_join_key
            || has_multi_table_clauses
            || filters_after_scan(plan, source_rti)
        {
            return None;
        }
    }
    Some(FieldName::from(key.field_name.as_str()))
}

/// Sets `key` as the distinct key of the vector ordering that the extracted `MIN(vec <op> query)`
/// asks of its source.
pub(super) fn attach_distinct_key(
    plan: &mut RelNode,
    extracted: &ExtractedDataFusionTarget,
    key: FieldName,
) {
    let SourceVectorOrdering {
        plan_position,
        order_by,
    } = extracted
        .vector_order_by()
        .expect("a pushed query has a vector distance aggregate");
    let source = plan
        .sources_mut()
        .into_iter()
        .find(|source| source.plan_position == *plan_position)
        .expect("the vector distance aggregate's source is in the plan");
    let mut order_by = order_by.clone();
    if let OrderByFeature::VectorDistance { distinct_by, .. } = &mut order_by.feature {
        let nulls = if let ScanMode::Standard { query } = &mut source.scan_info.mode
            && let Some(query_without_exists) = query.without_required_exists(&key)
        {
            *query = Arc::new(query_without_exists);
            Nulls::Exclude
        } else {
            Nulls::Group
        };
        *distinct_by = Some(VectorDistinctKey { field: key, nulls });
    }
    source.scan_info.vector_order_by = Some(order_by);
}

trait VectorDistinctQueryExt {
    /// Returns the filter with required `Exists(field)` clauses removed, or `None` if no such
    /// clause exists. The caller must enforce field existence separately.
    fn without_required_exists(&self, field: &FieldName) -> Option<SearchQueryInput>;
}

impl VectorDistinctQueryExt for SearchQueryInput {
    fn without_required_exists(&self, field: &FieldName) -> Option<Self> {
        match self {
            Self::FieldedQuery {
                field: query_field,
                query: pdb::Query::Exists,
            } if query_field == field => Some(Self::All),
            Self::WithIndex { oid, query } => Some(Self::WithIndex {
                oid: *oid,
                query: Box::new(query.without_required_exists(field)?),
            }),
            Self::HeapFilter {
                indexed_query,
                always_filters,
                recheck_filters,
                uses_tid_bitmap,
                bitmap_consumer_id,
                bitmap_cell,
            } => Some(Self::HeapFilter {
                indexed_query: Box::new(indexed_query.without_required_exists(field)?),
                always_filters: always_filters.clone(),
                recheck_filters: recheck_filters.clone(),
                uses_tid_bitmap: *uses_tid_bitmap,
                bitmap_consumer_id: *bitmap_consumer_id,
                bitmap_cell: bitmap_cell.clone(),
            }),
            Self::Boolean {
                must,
                should,
                must_not,
                minimum_should_match,
            } => {
                let mut clauses = must.iter().enumerate();
                let (first_changed, replacement) = clauses.find_map(|(index, clause)| {
                    clause
                        .without_required_exists(field)
                        .map(|query| (index, query))
                })?;
                let mut rewritten = must[..first_changed].to_vec();
                rewritten.push(replacement);
                rewritten.extend(clauses.map(|(_, clause)| {
                    clause
                        .without_required_exists(field)
                        .unwrap_or_else(|| clause.clone())
                }));

                if should.is_empty() && must_not.is_empty() && minimum_should_match.is_none() {
                    rewritten.retain(|clause| !matches!(clause, Self::All));
                    match rewritten.len() {
                        0 => return Some(Self::All),
                        1 => return rewritten.pop(),
                        _ => {}
                    }
                }
                Some(Self::Boolean {
                    must: rewritten,
                    should: should.clone(),
                    must_not: must_not.clone(),
                    minimum_should_match: *minimum_should_match,
                })
            }
            _ => None,
        }
    }
}

/// Whether a filter node or a join condition beyond the equi-keys sits above the scan of `rti`.
fn filters_after_scan(plan: &RelNode, rti: pg_sys::Index) -> bool {
    match plan {
        RelNode::Scan(_) => false,
        RelNode::Filter(filter) => {
            filter.input.contains_rti(rti) || filters_after_scan(&filter.input, rti)
        }
        RelNode::Join(join) => {
            (join.filter.is_some() && plan.contains_rti(rti))
                || filters_after_scan(&join.left, rti)
                || filters_after_scan(&join.right, rti)
        }
        RelNode::Unnest(unnest) => unnest.input.contains_rti(rti),
    }
}
