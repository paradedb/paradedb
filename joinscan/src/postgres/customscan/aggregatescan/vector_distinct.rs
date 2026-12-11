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

use super::join_targetlist::{
    AggKind, ExtractedDataFusionTarget, GroupingTransform, SourceVectorOrdering,
};
use super::privdat::{DataFusionTopK, TopKSortTarget};
use crate::api::{FieldName, OrderByFeature, SortDirection};
use crate::postgres::customscan::joinscan::build::RelNode;

/// Checks that a `MIN(vec <op> query)` aggregate has the shape the pushdown takes, and attaches
/// the group column to its source's vector ordering as the distinct key.
///
/// The shape: one group column, a fast field of the table that owns the vector; that aggregate
/// alone; no `HAVING`; ordered by the aggregate ascending, optionally then the key; a constant
/// `LIMIT`. Under a join the key is that table's join key and nothing filters the table's rows
/// after its scan.
pub(super) fn attach_distinct_key(
    plan: &mut RelNode,
    extracted: &ExtractedDataFusionTarget,
    topk: Option<&DataFusionTopK>,
    has_having: bool,
    has_multi_table_clauses: bool,
) -> Result<(), String> {
    let Some(SourceVectorOrdering {
        plan_position,
        order_by,
    }) = extracted.vector_order_by()
    else {
        return Ok(());
    };
    let decline = |reason: &str| Err(format!("distinct vector pushdown: {reason}"));
    let targetlist = extracted.targetlist();
    if targetlist.aggregates.len() != 1 || !targetlist.window_aggregates.is_empty() {
        return decline("the vector distance must be the only aggregate");
    }
    debug_assert!(matches!(
        targetlist.aggregates[0].agg_kind,
        AggKind::VectorDistance(_)
    ));
    let [key] = &targetlist.group_columns[..] else {
        return decline("the query must group by exactly one column");
    };
    if key.row_value
        || key.transform != GroupingTransform::Identity
        || key.plan_position != *plan_position
    {
        return decline("the group column must be a fast field of the table that owns the vector");
    }
    if has_having {
        return decline("HAVING is not supported");
    }
    let Some(topk) = topk else {
        return decline("the query must order by the distance and have a LIMIT");
    };
    let limit_is_constant = topk
        .limit
        .as_ref()
        .is_some_and(|l| l.static_value().is_some());
    let offset_is_constant = topk
        .offset
        .as_ref()
        .is_none_or(|o| o.static_value().is_some());
    if !limit_is_constant || !offset_is_constant {
        return decline("LIMIT and OFFSET must be constants");
    }
    let orders_by_distance = matches!(
        topk.sorts.as_slice(),
        [(TopKSortTarget::Aggregate(0), SortDirection::AscNullsLast)]
            | [
                (TopKSortTarget::Aggregate(0), SortDirection::AscNullsLast),
                (TopKSortTarget::GroupColumn(0), _)
            ]
    );
    if !orders_by_distance {
        return decline("the query must order by the distance ascending, optionally then the key");
    }

    let source_rti = plan
        .source_at_plan_position(*plan_position)
        .map(|source| source.scan_info.heap_rti)
        .ok_or("the vector source is not in the plan")?;
    if !matches!(plan, RelNode::Scan(_)) {
        if !plan.supports_vector_order_by(source_rti) {
            return decline("the join cannot carry a vector ordering to the vector's table");
        }
        let is_join_key = plan.join_keys().iter().any(|pair| {
            (pair.outer_rti == source_rti && pair.outer_attno == key.attno)
                || (pair.inner_rti == source_rti && pair.inner_attno == key.attno)
        });
        if !is_join_key {
            return decline("the group column must be the join key of the vector's table");
        }
        if has_multi_table_clauses || filters_after_scan(plan, source_rti) {
            return decline("a predicate on the vector's table is evaluated after its scan");
        }
    }

    let source = plan
        .sources_mut()
        .into_iter()
        .find(|source| source.plan_position == *plan_position)
        .ok_or("the vector source is not in the plan")?;
    let mut order_by = order_by.clone();
    if let OrderByFeature::VectorDistance { distinct_by, .. } = &mut order_by.feature {
        *distinct_by = Some(FieldName::from(key.field_name.as_str()));
    }
    source.scan_info.vector_order_by = Some(order_by);
    Ok(())
}

/// Whether a filter node or a join condition beyond the equi-keys sits above the scan of `rti`.
fn filters_after_scan(plan: &RelNode, rti: pgrx::pg_sys::Index) -> bool {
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
