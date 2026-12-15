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
//! score. This rule delegates the aggregate input to `try_rewrite_under_sort` (choosing either
//! `RankJoinExec` or a `lazy_sort`-probe `HashJoinExec` per `RankJoinRule`'s heuristics, or
//! `lazy_sort` on a single-table scan) so the stream arrives in descending score order with
//! windows sized for `K` keys, and puts a [`DistinctKeyLimitExec`] under the aggregate so the
//! stream ends once `K` keys have arrived.
//!
//! ```text
//! SortExec(fetch=K, sort=[agg DESC, ...])     SortExec(fetch=K, sort=[agg DESC, ...])
//!   AggregateExec(group=[key], max(score))      AggregateExec(group=[key], max(score))
//!     ... joins ...                    ==>        DistinctKeyLimitExec(key, K)
//!       PgSearchScanPlan(distinct_by=key)           ... RankJoinExec / HashJoinExec ...
//!                                                     PgSearchScanPlan(lazy_sort: score DESC, ...)
//! ```
//!
//! Rows arrive in descending score, so each key first appears with its best score and the
//! first `K` keys to appear are the answer. The aggregate would otherwise read every window.
//!
//! An aggregate planned as a final stage over a partial stage becomes one `Single` aggregate.
//! Each partition's stream ends after `K` keys, so one aggregate over every partition's rows
//! holds at most `K` keys per partition and needs no hash repartition between two stages.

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
use crate::scan::rank_join_rule::{map_ordering_through_passthrough, try_rewrite_under_sort};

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
                let Some(sort) = node.downcast_ref::<SortExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(k) = sort.fetch() else {
                    return Ok(Transformed::no(node));
                };
                let Some(input) = rewrite_first_aggregate(node.children()[0], sort.expr(), k)?
                else {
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

/// Rewrites the first aggregate below a single-child chain, if it groups a distinct vector scan
/// by one key and takes the `MAX` of its score.
fn rewrite_first_aggregate(
    node: &Arc<dyn ExecutionPlan>,
    sort_exprs: &LexOrdering,
    k: usize,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    if let Some(agg) = node.downcast_ref::<AggregateExec>() {
        match agg.mode() {
            AggregateMode::Partial | AggregateMode::Single | AggregateMode::SinglePartitioned => {
                return rewrite_aggregate(agg, sort_exprs, k);
            }
            AggregateMode::Final | AggregateMode::FinalPartitioned => {
                if let Some(single) = fold_split_aggregate(node)? {
                    return rewrite_aggregate(&single, sort_exprs, k);
                }
            }
            _ => {}
        }
    }
    let [child] = node.children()[..] else {
        return Ok(None);
    };
    let Some(child_sort_exprs) = map_ordering_through_passthrough(node, sort_exprs)? else {
        return Ok(None);
    };
    let Some(child) = rewrite_first_aggregate(child, &child_sort_exprs, k)? else {
        return Ok(None);
    };
    replace_children_if_necessary(Arc::clone(node), vec![child]).map(Some)
}

/// Combines a final aggregate and the partial aggregate under it into one `Single` aggregate
/// over the partial's input. `None` when DataFusion would not combine the pair.
///
/// `Single` requires one input partition, so every partition's rows meet in this aggregate.
fn fold_split_aggregate(final_agg: &Arc<dyn ExecutionPlan>) -> Result<Option<AggregateExec>> {
    let combined = AggregateExec::try_combine_partial_final(Arc::clone(final_agg))?;
    if !combined.transformed {
        return Ok(None);
    }
    let Some(combined) = combined.data.downcast_ref::<AggregateExec>() else {
        return Ok(None);
    };
    AggregateExec::try_new(
        AggregateMode::Single,
        combined.group_expr().clone(),
        combined.aggr_expr().to_vec(),
        combined.filter_expr().to_vec(),
        Arc::clone(combined.input()),
        combined.input_schema(),
    )
    .map(Some)
}

fn rewrite_aggregate(
    agg: &AggregateExec,
    sort_exprs: &LexOrdering,
    k: usize,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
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

    let key_tie_break = match &sort_exprs[..] {
        [_, secondary]
            if secondary
                .expr
                .downcast_ref::<Column>()
                .is_some_and(|col| col.index() == 0) =>
        {
            Some(secondary.options)
        }
        _ => None,
    };
    let mut order_exprs = vec![PhysicalSortExpr::new(
        Arc::clone(score),
        SortOptions {
            descending: true,
            nulls_first: false,
        },
    )];
    if let Some(options) = key_tie_break {
        order_exprs.push(PhysicalSortExpr::new(Arc::clone(key), options));
    }
    let ordering = LexOrdering::new(order_exprs).expect("non-empty sort expressions");
    let spine = try_rewrite_under_sort(
        input,
        &ordering,
        k.max(1),
        crate::gucs::rank_join_min_rows(),
    )?
    .ok_or_else(|| {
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

    /// Serializes the key expression and the limit for a worker; the input travels as the node's
    /// child.
    pub fn encode_for_dispatch(
        &self,
        codec: &dyn datafusion_proto::physical_plan::PhysicalExtensionCodec,
        proto_converter: &dyn datafusion_proto::physical_plan::PhysicalProtoConverterExtension,
    ) -> Result<Vec<u8>> {
        let key = proto_converter.physical_expr_to_proto(&self.key, codec)?;
        serde_json::to_vec(&(prost::Message::encode_to_vec(&key), self.limit)).map_err(|e| {
            DataFusionError::Internal(format!("DistinctKeyLimitExec dispatch: serialize: {e}"))
        })
    }

    /// Rebuilds the node over its decoded `input` from [`Self::encode_for_dispatch`]'s bytes.
    pub fn decode_for_dispatch(
        buf: &[u8],
        input: Arc<dyn ExecutionPlan>,
        ctx: &TaskContext,
        codec: &dyn datafusion_proto::physical_plan::PhysicalExtensionCodec,
        proto_converter: &dyn datafusion_proto::physical_plan::PhysicalProtoConverterExtension,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let (key_bytes, limit): (Vec<u8>, usize) = serde_json::from_slice(buf).map_err(|e| {
            DataFusionError::Internal(format!("DistinctKeyLimitExec dispatch: deserialize: {e}"))
        })?;
        let node = <datafusion_proto::protobuf::PhysicalExprNode as prost::Message>::decode(
            key_bytes.as_slice(),
        )
        .map_err(|e| {
            DataFusionError::Internal(format!("DistinctKeyLimitExec dispatch: key decode: {e}"))
        })?;
        let decode_ctx =
            datafusion_proto::physical_plan::PhysicalPlanDecodeContext::new(ctx, codec);
        let key =
            proto_converter.proto_to_physical_expr(&node, input.schema().as_ref(), &decode_ctx)?;
        Ok(Arc::new(Self::new(input, key, limit)))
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

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use arrow_schema::{DataType, Field, Schema};
    use datafusion::functions_aggregate::min_max::max_udaf;
    use datafusion::physical_expr::aggregate::AggregateExprBuilder;
    use datafusion::physical_optimizer::ensure_requirements::EnsureRequirements;
    use datafusion::physical_plan::aggregates::PhysicalGroupBy;
    use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
    use datafusion::physical_plan::displayable;
    use datafusion::physical_plan::repartition::RepartitionExec;
    use pgrx::prelude::*;
    use tantivy::vector::Nulls;

    use crate::api::{FieldName, OrderByInfo, QueryVector, SortDirection, VectorDistinctKey};
    use crate::query::SearchQueryInput;
    use crate::scan::lazy_sort::{LazyParallelMode, LazySortConfig, TopKSelectivity};
    use crate::vector::metric::VectorMetric;

    const PARTITIONS: usize = 4;
    const K: usize = 10;

    /// A vector scan of `PARTITIONS` partitions emitting `(post_id, score)`, asked for one row
    /// per `post_id` when `distinct`.
    fn vector_scan(distinct: bool) -> Arc<dyn ExecutionPlan> {
        let schema = Arc::new(Schema::new(vec![
            Field::new("post_id", DataType::Int64, true),
            Field::new(
                VectorScoreColumn::new("c").to_string(),
                DataType::Float32,
                true,
            ),
        ]));
        let scan = PgSearchScanPlan::new(
            None,
            schema,
            Arc::new(SearchQueryInput::All),
            Vec::new(),
            None,
            42,
            None,
            PARTITIONS,
            None,
            None,
        )
        .with_lazy_sort(LazySortConfig {
            orderby_info: Some(vec![OrderByInfo {
                feature: OrderByFeature::VectorDistance {
                    name: FieldName::from("embedding"),
                    rti: 0,
                    query_vector: QueryVector::Resolved(vec![1.0, 0.0, 0.0]),
                    metric: VectorMetric::L2,
                    distinct_by: distinct.then(|| VectorDistinctKey {
                        field: FieldName::from("post_id"),
                        nulls: Nulls::Group,
                    }),
                },
                direction: SortDirection::AscNullsLast,
            }]),
            ordering: None,
            initial_window: 0.0,
            unpushed_join_selectivity: TopKSelectivity::ALL,
            parallel_mode: LazyParallelMode::WorkerPool,
            telemetry: None,
        });
        Arc::new(scan)
    }

    /// `SortExec(fetch=K)` over a final aggregate in `final_mode` over a partial aggregate
    /// over `scan`, grouping by `post_id` and taking the `MAX` of the score. Returns the plan
    /// and its final aggregate.
    fn split_aggregate_top_k(
        scan: Arc<dyn ExecutionPlan>,
        final_mode: AggregateMode,
    ) -> (Arc<dyn ExecutionPlan>, Arc<dyn ExecutionPlan>) {
        let schema = scan.schema();
        let group_by = PhysicalGroupBy::new_single(vec![(
            Arc::new(Column::new("post_id", 0)) as Arc<dyn PhysicalExpr>,
            "post_id".to_string(),
        )]);
        let max = AggregateExprBuilder::new(
            max_udaf(),
            vec![Arc::new(Column::new(schema.field(1).name(), 1))],
        )
        .schema(Arc::clone(&schema))
        .alias("agg_0")
        .build()
        .map(Arc::new)
        .unwrap();
        let partial = Arc::new(
            AggregateExec::try_new(
                AggregateMode::Partial,
                group_by.clone(),
                vec![Arc::clone(&max)],
                vec![None],
                scan,
                Arc::clone(&schema),
            )
            .unwrap(),
        );
        let final_agg: Arc<dyn ExecutionPlan> = Arc::new(
            AggregateExec::try_new(
                final_mode,
                group_by.as_final(),
                vec![max],
                vec![None],
                partial,
                schema,
            )
            .unwrap(),
        );
        let ordering = LexOrdering::new([PhysicalSortExpr::new(
            Arc::new(Column::new("agg_0", 1)),
            SortOptions {
                descending: true,
                nulls_first: false,
            },
        )])
        .unwrap();
        let sort = SortExec::new(ordering, Arc::clone(&final_agg)).with_fetch(Some(K));
        (Arc::new(sort), final_agg)
    }

    /// The names of the nodes on the single-child chain from `plan` down to its leaf.
    fn chain(plan: &Arc<dyn ExecutionPlan>) -> Vec<&str> {
        let mut names = vec![plan.name()];
        let mut node = plan;
        while let [child] = node.children()[..] {
            names.push(child.name());
            node = child;
        }
        names
    }

    fn with_requirements(plan: Arc<dyn ExecutionPlan>) -> Arc<dyn ExecutionPlan> {
        let mut config = ConfigOptions::new();
        config.execution.target_partitions = PARTITIONS;
        EnsureRequirements::new().optimize(plan, &config).unwrap()
    }

    #[pg_test]
    fn vector_distinct_split_aggregate_folds_onto_one_partition() {
        for final_mode in [AggregateMode::Final, AggregateMode::FinalPartitioned] {
            let (plan, final_agg) = split_aggregate_top_k(vector_scan(true), final_mode);
            let rewritten = VectorDistinctRule
                .optimize(Arc::clone(&plan), &ConfigOptions::new())
                .unwrap();
            assert_eq!(
                chain(&rewritten),
                [
                    "SortExec(TopK)",
                    "AggregateExec",
                    "DistinctKeyLimitExec",
                    "PgSearchScan"
                ],
                "{}",
                displayable(rewritten.as_ref()).indent(true)
            );
            let folded = rewritten.children()[0];
            let aggregate = folded.downcast_ref::<AggregateExec>().unwrap();
            assert_eq!(*aggregate.mode(), AggregateMode::Single);
            assert_eq!(folded.schema(), final_agg.schema());
            let limit = folded.children()[0];
            assert_eq!(
                displayable(limit.as_ref()).one_line().to_string().trim(),
                format!("DistinctKeyLimitExec: key=post_id@0, keys={K}")
            );

            // The aggregate reads every partition through a coalesce, with no hash repartition.
            let distributed = with_requirements(rewritten);
            assert_eq!(
                chain(&distributed),
                [
                    "SortExec(TopK)",
                    "AggregateExec",
                    "CoalescePartitionsExec",
                    "DistinctKeyLimitExec",
                    "PgSearchScan"
                ],
                "{}",
                displayable(distributed.as_ref()).indent(true)
            );
            assert!(distributed.children()[0].children()[0].is::<CoalescePartitionsExec>());
        }

        // Left split, the partitioned final aggregate reads a hash repartition.
        let (plan, _) = split_aggregate_top_k(vector_scan(false), AggregateMode::FinalPartitioned);
        let unfolded = with_requirements(plan);
        assert!(
            unfolded
                .exists(|node| Ok(node.is::<RepartitionExec>()))
                .unwrap()
        );
    }

    #[pg_test]
    fn vector_distinct_rule_leaves_other_plans_unchanged() {
        let (plan, _) = split_aggregate_top_k(vector_scan(false), AggregateMode::FinalPartitioned);
        let rewritten = VectorDistinctRule
            .optimize(Arc::clone(&plan), &ConfigOptions::new())
            .unwrap();
        assert!(Arc::ptr_eq(&plan, &rewritten));
    }

    #[test]
    fn keeps_rows_until_the_last_key_arrives() {
        fn values(keys: &[Option<i64>]) -> arrow_array::ArrayRef {
            Arc::new(arrow_array::Int64Array::from(keys.to_vec()))
        }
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
