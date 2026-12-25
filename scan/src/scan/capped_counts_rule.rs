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

//! Ends the input of an aggregate whose functions are all `pdb_capped_count`.
//!
//! A `{"count": {"up_to": N}}` needs one row more than its limit to know
//! whether more rows match. [`CappedCountsRule`] puts a [`CappedCountsExec`]
//! under an aggregate of such counts, so the stream ends once every count is
//! above its limit:
//!
//! ```text
//! AggregateExec(pdb_capped_count(N))        AggregateExec(pdb_capped_count(N))
//!   ... joins ...                    ==>      CappedCountsExec(up_to=[N])
//!                                               ... joins ...
//! ```
//!
//! The aggregate still does the counting, so its counts are right without the
//! node. Each partition's stream ends alone: what a partition has counted is
//! a lower bound of the query's count.

use std::fmt;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_array::cast::AsArray;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode, TreeNodeRecursion};
use datafusion::common::{DataFusionError, Result};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties, apply_expression_roots,
    replace_children_if_necessary,
};
use datafusion_proto::physical_plan::{
    PhysicalExtensionCodec, PhysicalPlanDecodeContext, PhysicalProtoConverterExtension,
};
use datafusion_proto::protobuf::PhysicalExprNode;
use futures::{Stream, StreamExt};
use prost::Message;

use crate::postgres::customscan::datafusion::capped_count;

/// Puts a [`CappedCountsExec`] under an aggregate of capped counts that has no `GROUP BY`.
#[derive(Debug)]
pub struct CappedCountsRule;

impl PhysicalOptimizerRule for CappedCountsRule {
    fn name(&self) -> &str {
        "CappedCounts"
    }

    fn schema_check(&self) -> bool {
        true
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        plan.transform_down(|node| {
            let capped = node
                .downcast_ref::<AggregateExec>()
                .and_then(CappedCountsExec::under);
            let Some(capped) = capped else {
                return Ok(Transformed::no(node));
            };
            replace_children_if_necessary(node, vec![Arc::new(capped)]).map(Transformed::yes)
        })
        .data()
    }
}

#[derive(Debug, Clone)]
struct CountUpTo {
    /// The count's FILTER: true for the rows it counts. Without one it counts every row.
    filter: Option<Arc<dyn PhysicalExpr>>,
    /// The largest count that is exact.
    up_to: u64,
}

/// Passes rows through until every count is above its limit, then ends the stream.
#[derive(Debug)]
pub struct CappedCountsExec {
    input: Arc<dyn ExecutionPlan>,
    counts: Vec<CountUpTo>,
    properties: Arc<PlanProperties>,
}

impl CappedCountsExec {
    fn new(input: Arc<dyn ExecutionPlan>, counts: Vec<CountUpTo>) -> Self {
        let properties = Arc::clone(input.properties());
        Self {
            input,
            counts,
            properties,
        }
    }

    /// The node for the input of `aggregate`, when it reads rows without a
    /// `GROUP BY` and counts them all with `pdb_capped_count`.
    fn under(aggregate: &AggregateExec) -> Option<Self> {
        match aggregate.mode() {
            AggregateMode::Partial | AggregateMode::Single | AggregateMode::SinglePartitioned => {}
            // These read the counts of the partial aggregates under them.
            AggregateMode::Final
            | AggregateMode::FinalPartitioned
            | AggregateMode::PartialReduce => return None,
        }
        if !aggregate.group_expr().expr().is_empty() || aggregate.aggr_expr().is_empty() {
            return None;
        }
        let counts = aggregate
            .aggr_expr()
            .iter()
            .zip(aggregate.filter_expr())
            .map(|(count, filter)| {
                Some(CountUpTo {
                    filter: filter.clone(),
                    up_to: capped_count::up_to(count)?,
                })
            })
            .collect::<Option<_>>()?;
        Some(Self::new(Arc::clone(aggregate.input()), counts))
    }

    /// Serializes each count's FILTER and limit for a worker; the input
    /// travels as the node's child.
    pub fn encode_for_dispatch(
        &self,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Vec<u8>> {
        let counts = self
            .counts
            .iter()
            .map(|count| {
                let filter = count
                    .filter
                    .as_ref()
                    .map(|filter| proto_converter.physical_expr_to_proto(filter, codec))
                    .transpose()?;
                Ok((filter.map(|filter| filter.encode_to_vec()), count.up_to))
            })
            .collect::<Result<Vec<(Option<Vec<u8>>, u64)>>>()?;
        serde_json::to_vec(&counts).map_err(dispatch_error)
    }

    /// Rebuilds the node over its decoded `input` from [`Self::encode_for_dispatch`]'s bytes.
    pub fn decode_for_dispatch(
        buf: &[u8],
        input: Arc<dyn ExecutionPlan>,
        ctx: &TaskContext,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let counts: Vec<(Option<Vec<u8>>, u64)> =
            serde_json::from_slice(buf).map_err(dispatch_error)?;
        let schema = input.schema();
        let decode_ctx = PhysicalPlanDecodeContext::new(ctx, codec);
        let counts = counts
            .into_iter()
            .map(|(filter, up_to)| {
                let filter = filter
                    .map(|filter| {
                        let node =
                            PhysicalExprNode::decode(filter.as_slice()).map_err(dispatch_error)?;
                        proto_converter.proto_to_physical_expr(&node, schema.as_ref(), &decode_ctx)
                    })
                    .transpose()?;
                Ok(CountUpTo { filter, up_to })
            })
            .collect::<Result<_>>()?;
        Ok(Arc::new(Self::new(input, counts)))
    }
}

fn dispatch_error(e: impl fmt::Display) -> DataFusionError {
    DataFusionError::Internal(format!("CappedCountsExec dispatch: {e}"))
}

impl DisplayAs for CappedCountsExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        let counts: Vec<String> = self
            .counts
            .iter()
            .map(|count| match &count.filter {
                Some(filter) => format!("{} FILTER (WHERE {filter})", count.up_to),
                None => count.up_to.to_string(),
            })
            .collect();
        write!(f, "CappedCountsExec: up_to=[{}]", counts.join(", "))
    }
}

impl ExecutionPlan for CappedCountsExec {
    fn name(&self) -> &str {
        "CappedCountsExec"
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
        let filters: Vec<_> = self
            .counts
            .iter()
            .filter_map(|count| count.filter.clone())
            .collect();
        apply_expression_roots(&filters, f)
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self::new(
            children.swap_remove(0),
            self.counts.clone(),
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
        let input = self.input.execute(partition, context)?;
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            self.input.schema(),
            until_settled(input, self.counts.clone()),
        )))
    }
}

/// The batches of `input` up to the one that brings every count above its
/// limit. Dropping `input` there is what stops the plan under it.
fn until_settled(
    mut input: SendableRecordBatchStream,
    counts: Vec<CountUpTo>,
) -> impl Stream<Item = Result<RecordBatch>> {
    let mut counts: Vec<(CountUpTo, u64)> = counts.into_iter().map(|count| (count, 0)).collect();
    async_stream::try_stream! {
        // Without a count there is no limit to reach, so every row is passed on.
        while counts.is_empty() || counts.iter().any(|(count, counted)| *counted <= count.up_to) {
            let Some(batch) = input.next().await else {
                break;
            };
            let batch = batch?;
            for (count, counted) in &mut counts {
                if *counted > count.up_to {
                    continue;
                }
                let rows = match &count.filter {
                    // A FILTER that is NULL for a row leaves the row out, as `true_count` does.
                    Some(filter) => filter
                        .evaluate(&batch)?
                        .into_array(batch.num_rows())?
                        .as_boolean()
                        .true_count(),
                    None => batch.num_rows(),
                };
                *counted += rows as u64;
            }
            yield batch;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use arrow_array::BooleanArray;
    use arrow_schema::{DataType, Field, Schema};
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_plan::displayable;
    use datafusion::physical_plan::empty::EmptyExec;
    use datafusion_proto::physical_plan::{
        DefaultPhysicalExtensionCodec, DefaultPhysicalProtoConverter,
    };

    use super::*;

    fn keep_schema() -> Arc<Schema> {
        Arc::new(Schema::new(vec![Field::new(
            "keep",
            DataType::Boolean,
            true,
        )]))
    }

    /// How many of ten batches a stream reads. Each batch holds a `true`, a
    /// `false`, a NULL and a `true` in the column `keep`.
    fn batches_read(counts: Vec<(Option<Arc<dyn PhysicalExpr>>, u64)>) -> usize {
        let schema = keep_schema();
        let keep = BooleanArray::from(vec![Some(true), Some(false), None, Some(true)]);
        let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(keep)]).unwrap();
        let read = Arc::new(AtomicUsize::new(0));
        let input = futures::stream::iter(std::iter::repeat_n(batch, 10)).map({
            let read = Arc::clone(&read);
            move |batch| {
                read.fetch_add(1, Ordering::Relaxed);
                Ok(batch)
            }
        });
        let counts = counts
            .into_iter()
            .map(|(filter, up_to)| CountUpTo { filter, up_to })
            .collect();
        let stream = until_settled(
            Box::pin(RecordBatchStreamAdapter::new(schema, input)),
            counts,
        );
        let passed = futures::executor::block_on(stream.collect::<Vec<_>>());
        assert_eq!(passed.len(), read.load(Ordering::Relaxed));
        passed.len()
    }

    #[test]
    fn ends_its_input_once_every_count_is_settled() {
        let keep: Option<Arc<dyn PhysicalExpr>> = Some(Arc::new(Column::new("keep", 0)));

        // Four rows a batch: more than four rows are there after two batches.
        assert_eq!(batches_read(vec![(None, 4)]), 2);
        // A FILTER counts the two `true` rows of a batch, and not the NULL.
        assert_eq!(batches_read(vec![(keep.clone(), 4)]), 3);
        // The stream goes on for the count that needs the most batches.
        assert_eq!(batches_read(vec![(None, 4), (keep, 4)]), 3);
        // A count that is not above its limit reads all of the input.
        assert_eq!(batches_read(vec![(None, 40)]), 10);
        // So does a stream without a count.
        assert_eq!(batches_read(vec![]), 10);
    }

    #[test]
    fn a_worker_gets_every_filter_and_limit() {
        let input: Arc<dyn ExecutionPlan> = Arc::new(EmptyExec::new(keep_schema()));
        let counts = vec![
            CountUpTo {
                filter: Some(Arc::new(Column::new("keep", 0))),
                up_to: 4,
            },
            CountUpTo {
                filter: None,
                up_to: 9,
            },
        ];
        let node = CappedCountsExec::new(Arc::clone(&input), counts);
        let (codec, converter) = (
            DefaultPhysicalExtensionCodec {},
            DefaultPhysicalProtoConverter {},
        );
        let bytes = node.encode_for_dispatch(&codec, &converter).unwrap();
        let decoded = CappedCountsExec::decode_for_dispatch(
            &bytes,
            input,
            &TaskContext::default(),
            &codec,
            &converter,
        )
        .unwrap();
        assert_eq!(
            displayable(decoded.as_ref()).one_line().to_string(),
            "CappedCountsExec: up_to=[4 FILTER (WHERE keep@0), 9]\n"
        );
    }
}
