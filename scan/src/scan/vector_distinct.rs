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

//! Distinct vector top-K under an aggregate.
//!
//! The planner asks a vector scan for one row per key (`distinct_by`) when the query is
//! `GROUP BY key ORDER BY MIN(distance) LIMIT K`, and plans the aggregate as `MAX` of the vector
//! score. This rule streams that scan in score order with windows sized for `K` keys, and puts a
//! [`DistinctKeyLimitExec`] under the aggregate so the stream ends once `K` keys have arrived.
//!
//! ```text
//! SortExec(fetch=K, sort=[agg DESC])          SortExec(fetch=K, sort=[agg DESC])
//!   AggregateExec(group=[key], max(score))      AggregateExec(group=[key], max(score))
//!     ... joins ...                    ==>        DistinctKeyLimitExec(key, K)
//!       PgSearchScanPlan(distinct_by=key)           ... joins ...
//!                                                     PgSearchScanPlan(lazy_sort: score DESC)
//! ```
//!
//! Rows arrive in descending score, so each key first appears with its best score and the
//! first `K` keys to appear are the answer. The aggregate would otherwise read every window.

use std::fmt;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_schema::SortOptions;
use datafusion::arrow::row::{RowConverter, SortField};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DataFusionError, Result};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::{LexOrdering, PhysicalExpr, PhysicalSortExpr};
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties, replace_children_if_necessary,
};
use futures::StreamExt;

use crate::api::{HashSet, OrderByFeature};
use crate::postgres::customscan::joinscan::VectorScoreColumn;
use crate::scan::execution_plan::PgSearchScanPlan;
use crate::scan::rank_join_rule::rewrite_vector_probe_spine;

// --- Rule ---

/// Streams a distinct vector scan under an aggregate in score order, and stops the stream after
/// the `K` keys the sort above the aggregate keeps.
#[derive(Debug, Default)]
pub struct VectorDistinctRule;

impl PhysicalOptimizerRule for VectorDistinctRule {
    fn name(&self) -> &str {
        "VectorDistinct"
    }

    fn schema_check(&self) -> bool {
        true
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let has_distinct_scan = plan.exists(|node| {
            Ok(node
                .downcast_ref::<PgSearchScanPlan>()
                .is_some_and(is_distinct))
        })?;
        if !has_distinct_scan {
            return Ok(plan);
        }
        Ok(plan
            .transform_down(|node| {
                let Some(k) = node.downcast_ref::<SortExec>().and_then(SortExec::fetch) else {
                    return Ok(Transformed::no(node));
                };
                let Some(input) = rewrite_first_aggregate(node.children()[0], k)? else {
                    return Ok(Transformed::no(node));
                };
                let node = replace_children_if_necessary(node, vec![input])?;
                Ok(Transformed::new(node, true, TreeNodeRecursion::Jump))
            })?
            .data)
    }
}

fn is_distinct(scan: &PgSearchScanPlan) -> bool {
    scan.vector_order_by().is_some_and(|order_by| {
        matches!(
            order_by.feature,
            OrderByFeature::VectorDistance {
                distinct_by: Some(_),
                ..
            }
        )
    })
}

/// Rewrites the first aggregate stage below a single-child chain, if it groups a distinct vector
/// scan by one key and takes the `MAX` of its score.
fn rewrite_first_aggregate(
    node: &Arc<dyn ExecutionPlan>,
    k: usize,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    if let Some(agg) = node.downcast_ref::<AggregateExec>()
        && matches!(
            agg.mode(),
            AggregateMode::Partial | AggregateMode::Single | AggregateMode::SinglePartitioned
        )
    {
        return rewrite_aggregate(agg, k);
    }
    let [child] = node.children()[..] else {
        return Ok(None);
    };
    let Some(child) = rewrite_first_aggregate(child, k)? else {
        return Ok(None);
    };
    replace_children_if_necessary(Arc::clone(node), vec![child]).map(Some)
}

fn rewrite_aggregate(agg: &AggregateExec, k: usize) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    let input = agg.input();
    let has_distinct_scan = input.exists(|node| {
        Ok(node
            .downcast_ref::<PgSearchScanPlan>()
            .is_some_and(is_distinct))
    })?;
    let ([(key, _)], [max]) = (agg.group_expr().expr(), agg.aggr_expr()) else {
        return Ok(None);
    };
    if !has_distinct_scan || max.fun().name() != "max" {
        return Ok(None);
    }
    let [score] = &max.expressions()[..] else {
        return Ok(None);
    };
    let input_schema = input.schema();
    let reads_vector_score = score.downcast_ref::<Column>().is_some_and(|column| {
        VectorScoreColumn::is_vector_score_column(input_schema.field(column.index()).name())
    });
    if !reads_vector_score {
        return Ok(None);
    }

    let ordering = LexOrdering::new([PhysicalSortExpr::new(
        Arc::clone(score),
        SortOptions {
            descending: true,
            nulls_first: false,
        },
    )])
    .expect("one sort expression");
    let spine = rewrite_vector_probe_spine(input, &ordering, k)?.ok_or_else(|| {
        DataFusionError::Internal(
            "distinct vector scan could not be streamed in score order under its aggregate".into(),
        )
    })?;
    let limited = Arc::new(DistinctKeyLimitExec::new(spine, Arc::clone(key), k));
    replace_children_if_necessary(Arc::new(agg.clone()), vec![limited]).map(Some)
}

// --- Stop node ---

/// Passes rows through until `limit` distinct values of `key` have been seen, then ends the
/// stream. The input must arrive ordered by what the consumer ranks keys by.
#[derive(Debug)]
pub struct DistinctKeyLimitExec {
    input: Arc<dyn ExecutionPlan>,
    key: Arc<dyn PhysicalExpr>,
    limit: usize,
    properties: Arc<PlanProperties>,
}

impl DistinctKeyLimitExec {
    pub fn new(input: Arc<dyn ExecutionPlan>, key: Arc<dyn PhysicalExpr>, limit: usize) -> Self {
        let properties = Arc::clone(input.properties());
        Self {
            input,
            key,
            limit,
            properties,
        }
    }
}

impl DisplayAs for DistinctKeyLimitExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "DistinctKeyLimitExec: key={}, keys={}",
            self.key, self.limit
        )
    }
}

impl ExecutionPlan for DistinctKeyLimitExec {
    fn name(&self) -> &str {
        "DistinctKeyLimitExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> Result<TreeNodeRecursion>,
    ) -> Result<TreeNodeRecursion> {
        f(&self.key)
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self::new(
            children.remove(0),
            Arc::clone(&self.key),
            self.limit,
        )))
    }

    fn maintains_input_order(&self) -> Vec<bool> {
        vec![true]
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let schema = self.input.schema();
        let mut input = self.input.execute(partition, context)?;
        let key = Arc::clone(&self.key);
        let key_type = key.data_type(&schema)?;
        let mut keys = KeyCounter::new(SortField::new(key_type), self.limit)?;
        let stream = async_stream::try_stream! {
            while !keys.is_full() {
                let Some(batch) = input.next().await else {
                    break;
                };
                let batch = batch?;
                let values = key.evaluate(&batch)?.into_array(batch.num_rows())?;
                let rows = keys.take(&values)?;
                yield batch.slice(0, rows);
            }
        };
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&schema),
            stream.filter(|batch: &Result<RecordBatch>| {
                futures::future::ready(batch.as_ref().map_or(true, |b| b.num_rows() > 0))
            }),
        )))
    }
}

/// The distinct keys seen so far, up to a limit.
struct KeyCounter {
    converter: RowConverter,
    seen: HashSet<Box<[u8]>>,
    limit: usize,
}

impl KeyCounter {
    fn new(field: SortField, limit: usize) -> Result<Self> {
        Ok(Self {
            converter: RowConverter::new(vec![field])?,
            seen: HashSet::default(),
            limit,
        })
    }

    fn is_full(&self) -> bool {
        self.seen.len() >= self.limit
    }

    /// Counts the keys of a batch in order, returning how many leading rows to keep: all of
    /// them, or up to and including the row that brings in the last key.
    fn take(&mut self, values: &arrow_array::ArrayRef) -> Result<usize> {
        let rows = self.converter.convert_columns(&[Arc::clone(values)])?;
        for (index, row) in rows.iter().enumerate() {
            if self.is_full() {
                return Ok(index);
            }
            if !self.seen.contains(row.as_ref()) {
                self.seen.insert(row.as_ref().into());
            }
        }
        Ok(rows.num_rows())
    }
}

#[cfg(test)]
mod tests {
    use super::KeyCounter;
    use arrow_array::{ArrayRef, Int64Array};
    use arrow_schema::DataType;
    use datafusion::arrow::row::SortField;
    use std::sync::Arc;

    fn values(keys: &[Option<i64>]) -> ArrayRef {
        Arc::new(Int64Array::from(keys.to_vec()))
    }

    #[test]
    fn keeps_rows_until_the_last_key_arrives() {
        let mut keys = KeyCounter::new(SortField::new(DataType::Int64), 3).unwrap();
        assert_eq!(keys.take(&values(&[Some(1), Some(1), Some(2)])).unwrap(), 3);
        assert!(!keys.is_full());
        // NULL is one key, as GROUP BY puts NULLs in one group.
        assert_eq!(
            keys.take(&values(&[Some(2), None, None, Some(4)])).unwrap(),
            2
        );
        assert!(keys.is_full());
        assert_eq!(keys.take(&values(&[Some(1)])).unwrap(), 0);
    }
}
