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
use crate::api::{FieldName, OrderByFeature, QueryVector, SortDirection, VectorDistinctKey};
use crate::postgres::customscan::CreateUpperPathsHookArgs;
use crate::postgres::customscan::joinscan::build::RelNode;
use crate::postgres::customscan::pullup::SourceContext;
use crate::query::SearchQueryInput;
use crate::query::pdb_query::pdb;
use crate::scan::info::ScanMode;
use pgrx::pg_sys;
use pgrx::pg_sys::Node;
use std::{mem, sync::Arc};
use tantivy::vector::Nulls;

/// Extracts the query for the pushdown, returning its target list and the distinct key, when the
/// query has the shape the pushdown takes. `None` leaves the query to ordinary aggregation.
///
/// The shape: one group column, a fast field of the table that owns the vector; a
/// `MIN(vec <op> query)` as the only aggregate, with no `FILTER`; no `HAVING`; ordered by the
/// aggregate ascending, optionally then the key (when raw-sortable); a constant `LIMIT` and
/// `OFFSET`. Under a join the key must be the vector table's only equality join key, and nothing
/// filters its rows after its scan.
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

    let source = plan.source_at_plan_position(*plan_position)?;
    if topk.sorts.len() == 2 {
        let tie_break_sortable = source
            .to_source_context()
            .schema()
            .and_then(|s| s.search_field(&key.field_name))
            .is_some_and(|sf| {
                sf.is_raw_sortable()
                    && crate::postgres::customscan::orderby::sortable_at_position(
                        &sf.field_type(),
                        1,
                    )
            });
        if !tie_break_sortable {
            return None;
        }
    }

    if !matches!(plan, RelNode::Scan(_)) {
        let source_rti = source.scan_info.heap_rti;
        if !plan.supports_vector_order_by(source_rti)
            || !only_joins_on_key(plan, source_rti, key.attno)
            || has_multi_table_clauses
            || filters_after_scan(plan, source_rti)
        {
            return None;
        }
    }
    Some(FieldName::from(key.field_name.as_str()))
}

/// Whether `source_rti` participates in at least one equi-join key and every equi-join key
/// referencing `source_rti` is on `attno`. If `source_rti` also joins on another column
/// (composite equi-join or star join on two columns), deduplicating by `attno` inside the scan
/// could hide a farther row that satisfies the second join behind a closer row that does not.
fn only_joins_on_key(plan: &RelNode, source_rti: pg_sys::Index, attno: pg_sys::AttrNumber) -> bool {
    let mut saw_source_key = false;
    for pair in plan.join_keys() {
        if pair.outer_rti == source_rti {
            if pair.outer_attno != attno {
                return false;
            }
            saw_source_key = true;
        }
        if pair.inner_rti == source_rti {
            if pair.inner_attno != attno {
                return false;
            }
            saw_source_key = true;
        }
    }
    saw_source_key
}

/// Sets `key` as the distinct key of the vector ordering that the extracted `MIN(vec <op> query)`
/// asks of its source. When the query vector comes from an InitPlan (which can evaluate to NULL at
/// execution time) and filter elision modified the scan query, returns the pre-elision query so
/// execution can restore the unelided filters if the vector is NULL.
pub(super) fn attach_distinct_key(
    plan: &mut RelNode,
    extracted: &ExtractedDataFusionTarget,
    key: FieldName,
) -> Option<Arc<SearchQueryInput>> {
    let SourceVectorOrdering {
        plan_position,
        order_by,
        ann_null_tests,
    } = extracted
        .vector_order_by()
        .expect("a pushed query has a vector distance aggregate");
    let source = plan
        .sources_mut()
        .into_iter()
        .find(|source| source.plan_position == *plan_position)
        .expect("the vector distance aggregate's source is in the plan");
    let mut order_by = order_by.clone();
    let mut pre_elision_query = None;
    if let OrderByFeature::VectorDistance {
        query_vector,
        distinct_by,
        ..
    } = &mut order_by.feature
    {
        let mut exclude_null_keys = false;
        let is_init_plan = matches!(query_vector, QueryVector::InitPlan(_));
        if let ScanMode::Standard { query } = &mut source.scan_info.mode {
            let before = is_init_plan.then(|| Arc::clone(query));
            if Arc::make_mut(query).elide_vector_filters(
                &key,
                ann_null_tests,
                &mut exclude_null_keys,
            ) {
                pre_elision_query = before;
            }
        }
        let nulls = if exclude_null_keys {
            Nulls::Exclude
        } else {
            Nulls::Group
        };
        *distinct_by = Some(VectorDistinctKey { field: key, nulls });
    }
    source.scan_info.vector_order_by = Some(order_by);
    pre_elision_query
}

trait VectorDistinctQueryExt {
    /// Removes required predicates enforced by ANN and distinct key admission.
    /// Returns whether the query changed and records if distinct keys must exclude NULLs.
    fn elide_vector_filters(
        &mut self,
        key: &FieldName,
        ann_null_tests: &[*mut Node],
        exclude_null_keys: &mut bool,
    ) -> bool;
}

impl VectorDistinctQueryExt for SearchQueryInput {
    fn elide_vector_filters(
        &mut self,
        key: &FieldName,
        ann_null_tests: &[*mut Node],
        exclude_null_keys: &mut bool,
    ) -> bool {
        match self {
            Self::FieldedQuery {
                field: query_field,
                query: pdb::Query::Exists,
            } if query_field == key => {
                *self = Self::All;
                *exclude_null_keys = true;
                true
            }
            Self::WithIndex { query, .. } => {
                query.elide_vector_filters(key, ann_null_tests, exclude_null_keys)
            }
            Self::HeapFilter {
                indexed_query,
                always_filters,
                recheck_filters,
                uses_tid_bitmap,
                ..
            } => {
                let indexed_changed =
                    indexed_query.elide_vector_filters(key, ann_null_tests, exclude_null_keys);
                let count = always_filters.len();
                always_filters.retain(|filter| {
                    !ann_null_tests.contains(&unsafe { filter.get_expression_node() })
                });
                let heap_changed = always_filters.len() != count;
                if heap_changed
                    && always_filters.is_empty()
                    && recheck_filters.is_empty()
                    && !*uses_tid_bitmap
                {
                    *self = mem::replace(indexed_query.as_mut(), Self::All);
                }
                indexed_changed || heap_changed
            }
            Self::Boolean {
                must,
                should,
                must_not,
                minimum_should_match,
            } => {
                let mut changed = false;
                for clause in must.iter_mut() {
                    changed |= clause.elide_vector_filters(key, ann_null_tests, exclude_null_keys);
                }
                if changed
                    && should.is_empty()
                    && must_not.is_empty()
                    && minimum_should_match.is_none()
                {
                    must.retain(|clause| !matches!(clause, Self::All));
                    if must.len() <= 1 {
                        *self = must.pop().unwrap_or(Self::All);
                    }
                }
                changed
            }
            _ => false,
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
