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

//! Ends the input of an aggregate whose counts are all capped.
//!
//! A count with `track_total_hits` needs one row more than its limit to know
//! whether more rows match. [`CappedCountsExec`] sits under the aggregate of a
//! query without `GROUP BY`, whatever is below it, and ends its input once
//! every count has the rows it needs.

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use arrow_array::cast::AsArray;
use arrow_array::{Array, BooleanArray, RecordBatch};
use arrow_schema::SchemaRef;
use datafusion::common::config::{ConfigExtension, ConfigOptions};
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DataFusionError, Result, extensions_options};
use datafusion::execution::{
    RecordBatchStream, SendableRecordBatchStream, SessionStateBuilder, TaskContext,
};
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::filter_pushdown::{
    ChildFilterDescription, ChildPushdownResult, FilterDescription, FilterPushdownPhase,
    FilterPushdownPropagation,
};
use datafusion::physical_plan::{
    ChildrenPropertiesMode, DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties,
    ReplaceChildrenOptions, apply_expression_roots,
};
use datafusion::prelude::SessionContext;
use datafusion_proto::physical_plan::{
    PhysicalExtensionCodec, PhysicalPlanDecodeContext, PhysicalProtoConverterExtension,
};
use datafusion_proto::protobuf::PhysicalExprNode;
use futures::{Stream, StreamExt};
use parking_lot::Mutex;
use prost::Message;

use super::pdb_agg_udaf::capped_count;
use crate::api::aggregate::{CountTotals, SharedTotals};
use crate::postgres::customscan::datafusion::carry_value::CARRY_VALUE_NAME;
use crate::postgres::customscan::datafusion::topk_agg::rows_in_any_order;
use crate::postgres::customscan::mpp::dsm_stream::{DsmLease, DsmLeased};

/// One capped count: a row feeds it when `counted` is not NULL and `filter`
/// holds, and `rows` of those settle it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CappedCount<E> {
    pub counted: Option<E>,
    pub filter: Option<E>,
    pub rows: u64,
}

impl<E> CappedCount<E> {
    fn exprs(&self) -> impl Iterator<Item = &E> {
        self.counted.iter().chain(&self.filter)
    }

    fn try_map<F>(&self, f: impl Fn(&E) -> Result<F>) -> Result<CappedCount<F>> {
        Ok(CappedCount {
            counted: self.counted.as_ref().map(&f).transpose()?,
            filter: self.filter.as_ref().map(&f).transpose()?,
            rows: self.rows,
        })
    }
}

type PhysicalCount = CappedCount<Arc<dyn PhysicalExpr>>;

/// Passes its input on until every capped count has the rows it needs. See
/// the module docs.
#[derive(Debug)]
pub struct CappedCountsExec {
    input: Arc<dyn ExecutionPlan>,
    counts: Vec<PhysicalCount>,
    /// What the partitions of this plan have counted between them.
    totals: CountTotals,
    /// Where a distributed query keeps the totals instead, so that its tasks
    /// stop together. Set once the query has launched its workers.
    shared: OnceLock<LeasedTotals>,
    /// Partitions already executed. The totals belong to one execution, so a
    /// second run of this plan would start with them already reached.
    executed: Arc<Mutex<Vec<usize>>>,
}

impl CappedCountsExec {
    fn new(
        input: Arc<dyn ExecutionPlan>,
        counts: Vec<PhysicalCount>,
        shared: Option<LeasedTotals>,
    ) -> Self {
        let rows_needed: Vec<u64> = counts.iter().map(|count| count.rows).collect();
        Self {
            input,
            counts,
            totals: CountTotals::local(rows_needed),
            shared: shared.map(OnceLock::from).unwrap_or_default(),
            executed: Arc::default(),
        }
    }

    /// Has this plan count into `shared` from its next execution on.
    fn share_totals(&self, shared: LeasedTotals) {
        // A plan is given the totals of its one query at most once.
        let _ = self.shared.set(shared);
    }

    fn totals(&self) -> StreamTotals {
        debug_assert!(
            self.shared
                .get()
                .is_none_or(|shared| shared.holds(self.counts.len())),
            "shared totals reserved for fewer than {} capped counts",
            self.counts.len()
        );
        match self.shared.get() {
            // A region sized for another plan's counts is not this plan's.
            Some(shared) if shared.holds(self.counts.len()) => StreamTotals::Leased {
                shared: shared.clone(),
                rows_needed: self.counts.iter().map(|count| count.rows).collect(),
            },
            _ => StreamTotals::Local(self.totals.clone()),
        }
    }

    /// The counts as bytes, for a distributed query to send this step to its workers.
    pub fn encode_for_dispatch(
        &self,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
    ) -> Result<Vec<u8>> {
        let encode = |expr: &Arc<dyn PhysicalExpr>| -> Result<Vec<u8>> {
            Ok(proto_converter
                .physical_expr_to_proto(expr, codec)?
                .encode_to_vec())
        };
        let counts = self
            .counts
            .iter()
            .map(|count| count.try_map(encode))
            .collect::<Result<Vec<CappedCount<Vec<u8>>>>>()?;
        serde_json::to_vec(&counts)
            .map_err(|e| DataFusionError::Internal(format!("CappedCountsExec dispatch: {e}")))
    }

    /// The step over `input`, from the bytes of [`Self::encode_for_dispatch`]. `shared` is
    /// the decoding participant's handle on the totals of the query.
    pub fn decode_for_dispatch(
        buf: &[u8],
        input: Arc<dyn ExecutionPlan>,
        ctx: &TaskContext,
        codec: &dyn PhysicalExtensionCodec,
        proto_converter: &dyn PhysicalProtoConverterExtension,
        shared: Option<LeasedTotals>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let internal = |e: &dyn fmt::Display| {
            DataFusionError::Internal(format!("CappedCountsExec dispatch: {e}"))
        };
        let counts: Vec<CappedCount<Vec<u8>>> =
            serde_json::from_slice(buf).map_err(|e| internal(&e))?;
        let schema = input.schema();
        let decode_ctx = PhysicalPlanDecodeContext::new(ctx, codec);
        let decode = |bytes: &Vec<u8>| {
            let node = PhysicalExprNode::decode(bytes.as_slice()).map_err(|e| internal(&e))?;
            proto_converter.proto_to_physical_expr(&node, schema.as_ref(), &decode_ctx)
        };
        let counts = counts
            .iter()
            .map(|count| count.try_map(decode))
            .collect::<Result<_>>()?;
        Ok(Arc::new(Self::new(input, counts, shared)))
    }
}

impl DisplayAs for CappedCountsExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "CappedCountsExec: rows=[")?;
        for (i, count) in self.counts.iter().enumerate() {
            write!(f, "{}{}", if i == 0 { "" } else { ", " }, count.rows)?;
        }
        write!(f, "]")
    }
}

impl ExecutionPlan for CappedCountsExec {
    fn name(&self) -> &str {
        "CappedCountsExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        self.input.properties()
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    fn apply_expressions(
        &self,
        f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> Result<TreeNodeRecursion>,
    ) -> Result<TreeNodeRecursion> {
        let exprs: Vec<Arc<dyn PhysicalExpr>> = self
            .counts
            .iter()
            .flat_map(CappedCount::exprs)
            .cloned()
            .collect();
        apply_expression_roots(&exprs, f)
    }

    fn with_new_children(
        self: Arc<Self>,
        mut children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            input: children.swap_remove(0),
            counts: self.counts.clone(),
            totals: self.totals.clone(),
            shared: self.shared.clone(),
            executed: Arc::clone(&self.executed),
        }))
    }

    fn maintains_input_order(&self) -> Vec<bool> {
        vec![true]
    }

    /// A distributed stage runs this plan once per task. The tasks count
    /// into the query's shared totals when it has them. Without, each counts
    /// alone: a task's count is a lower bound of the query's, so a count it
    /// settles is settled for the query too.
    fn reset_state(self: Arc<Self>) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self::new(
            Arc::clone(&self.input),
            self.counts.clone(),
            self.shared.get().cloned(),
        )))
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        {
            let mut executed = self.executed.lock();
            if executed.contains(&partition) {
                return Err(DataFusionError::Internal(format!(
                    "CappedCountsExec partition {partition} was executed twice; \
                     its plan has to be rebuilt for each execution"
                )));
            }
            executed.push(partition);
        }
        Ok(Box::pin(CappedCountsStream {
            input: self.input.execute(partition, context)?,
            counts: self.counts.clone(),
            totals: self.totals(),
        }))
    }

    fn gather_filters_for_pushdown(
        &self,
        _phase: FilterPushdownPhase,
        parent_filters: Vec<Arc<dyn PhysicalExpr>>,
        _config: &ConfigOptions,
    ) -> Result<FilterDescription> {
        let child = ChildFilterDescription::from_child(&parent_filters, &self.input)?;
        Ok(FilterDescription::new().with_child(child))
    }

    fn handle_child_pushdown_result(
        &self,
        _phase: FilterPushdownPhase,
        child_pushdown_result: ChildPushdownResult,
        _config: &ConfigOptions,
    ) -> Result<FilterPushdownPropagation<Arc<dyn ExecutionPlan>>> {
        Ok(FilterPushdownPropagation::if_any(child_pushdown_result))
    }
}

/// The totals of a distributed query, in its DSM. Streams run off the main
/// thread, so they reach the region only under the lease that keeps it mapped.
#[derive(Clone)]
pub struct LeasedTotals(DsmLeased<SharedTotals>);

impl LeasedTotals {
    /// `shared`, reached only while `lease` keeps the DSM that holds it mapped.
    pub fn new(shared: SharedTotals, lease: &DsmLease) -> Self {
        Self(lease.bind(shared))
    }

    fn holds(&self, counts: usize) -> bool {
        self.0
            .try_access()
            .is_some_and(|shared| shared.holds(counts))
    }
}

impl fmt::Debug for LeasedTotals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LeasedTotals")
    }
}

enum StreamTotals {
    Local(CountTotals),
    Leased {
        shared: LeasedTotals,
        rows_needed: Arc<[u64]>,
    },
}

impl StreamTotals {
    /// Runs `f` on the totals. `None` once the DSM that held them is detached:
    /// the query is shutting down, and its result is no longer read.
    fn with<R>(&self, f: impl FnOnce(&CountTotals) -> R) -> Option<R> {
        match self {
            StreamTotals::Local(totals) => Some(f(totals)),
            StreamTotals::Leased {
                shared,
                rows_needed,
            } => {
                let shared = shared.0.try_access()?;
                Some(f(&CountTotals::shared(*shared, Arc::clone(rows_needed))))
            }
        }
    }
}

struct CappedCountsStream {
    input: SendableRecordBatchStream,
    counts: Vec<PhysicalCount>,
    totals: StreamTotals,
}

impl CappedCountsStream {
    fn count(&self, batch: &RecordBatch) -> Result<()> {
        let fed = self
            .counts
            .iter()
            .map(|count| rows_feeding(count, batch))
            .collect::<Result<Vec<u64>>>()?;
        self.totals.with(|totals| {
            for (index, fed) in fed.into_iter().enumerate() {
                totals.add(index, fed);
            }
        });
        Ok(())
    }
}

fn rows_feeding(count: &PhysicalCount, batch: &RecordBatch) -> Result<u64> {
    let num_rows = batch.num_rows();
    let mut feeds: Option<BooleanArray> = None;
    if let Some(counted) = &count.counted {
        let values = counted.evaluate(batch)?.into_array(num_rows)?;
        if values.null_count() > 0 {
            feeds = Some(datafusion::arrow::compute::is_not_null(&values)?);
        }
    }
    if let Some(filter) = &count.filter {
        let holds = filter.evaluate(batch)?.into_array(num_rows)?;
        let holds = holds.as_boolean().clone();
        // A NULL feeds nothing: `and` keeps it and `true_count` leaves it out.
        feeds = Some(match feeds {
            Some(feeds) => datafusion::arrow::compute::and(&feeds, &holds)?,
            None => holds,
        });
    }
    Ok(feeds.map_or(num_rows, |feeds| feeds.true_count()) as u64)
}

impl Stream for CappedCountsStream {
    type Item = Result<RecordBatch>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.totals.with(CountTotals::all_reached) == Some(true) {
            return Poll::Ready(None);
        }
        let batch = match futures::ready!(self.input.poll_next_unpin(cx)) {
            Some(Ok(batch)) => batch,
            other => return Poll::Ready(other),
        };
        Poll::Ready(Some(
            CappedCountsStream::count(&self, &batch).map(|()| batch),
        ))
    }
}

impl RecordBatchStream for CappedCountsStream {
    fn schema(&self) -> SchemaRef {
        self.input.schema()
    }
}

extensions_options! {
    /// Carries the rows that settle each capped count of an aggregate scan to
    /// [`CappedCountsRule`], which has only the session's options to read.
    pub struct CappedCountRows {
        /// The row counts, comma separated, in the order of the aggregates.
        pub rows: String, default = String::new()
    }
}

impl ConfigExtension for CappedCountRows {
    const PREFIX: &'static str = "pdb_capped_counts";
}

/// `ctx` as it is, or with `rows` for the planner when the query's
/// aggregates are all capped counts.
pub fn with_capped_counts(ctx: &SessionContext, rows: Option<&[u64]>) -> SessionContext {
    let Some(rows) = rows else {
        return ctx.clone();
    };
    let state = ctx.state();
    let mut config = state.config().clone();
    config.options_mut().extensions.insert(CappedCountRows {
        rows: rows
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(","),
    });
    SessionContext::new_with_state(
        SessionStateBuilder::new_from_existing(state)
            .with_config(config)
            .build(),
    )
}

/// Puts a [`CappedCountsExec`] under the aggregate of a query without
/// `GROUP BY` whose counts are all capped.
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
        config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        // Empty for a plan whose aggregates say themselves what they need.
        let rows: Vec<u64> = config
            .extensions
            .get::<CappedCountRows>()
            .filter(|capped| !capped.rows.is_empty())
            .map(|capped| {
                capped
                    .rows
                    .split(',')
                    .map(|rows| {
                        rows.parse().map_err(|e| {
                            DataFusionError::Internal(format!("CappedCountRows `{rows}`: {e}"))
                        })
                    })
                    .collect::<Result<_>>()
            })
            .transpose()?
            .unwrap_or_default();
        Ok(plan
            .transform_down(|node| {
                let Some(aggregate) = node.downcast_ref::<AggregateExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(counts) = capped_counts(aggregate, &rows) else {
                    return Ok(Transformed::no(node));
                };
                let capped = CappedCountsExec::new(Arc::clone(aggregate.input()), counts, None);
                let node = Arc::clone(&node).replace_children(
                    vec![Arc::new(capped)],
                    ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
                )?;
                Ok(Transformed::new(node, true, TreeNodeRecursion::Stop))
            })?
            .data)
    }
}

/// How many totals the capped counts of `plan` keep, for a distributed query
/// to reserve room its tasks share.
pub fn shared_totals_len(plan: &Arc<dyn ExecutionPlan>) -> usize {
    let mut len = 0;
    visit_capped_counts(plan, &mut |capped| len = len.max(capped.counts.len()));
    len
}

/// Has every [`CappedCountsExec`] of `plan` count into `shared`. Workers are
/// unaffected: each gives its own handle to the plans it decodes.
pub fn stamp_shared_totals(plan: &Arc<dyn ExecutionPlan>, shared: &LeasedTotals) {
    visit_capped_counts(plan, &mut |capped| capped.share_totals(shared.clone()));
}

fn visit_capped_counts(plan: &Arc<dyn ExecutionPlan>, visit: &mut impl FnMut(&CappedCountsExec)) {
    if let Some(capped) = plan.downcast_ref::<CappedCountsExec>() {
        visit(capped);
    }
    for child in plan.children() {
        visit_capped_counts(child, visit);
    }
}

/// The capped counts of `aggregate`, when it reads the query's rows, has no
/// group, and every aggregate in it is settled by a number of rows.
fn capped_counts(aggregate: &AggregateExec, rows: &[u64]) -> Option<Vec<PhysicalCount>> {
    if !matches!(
        aggregate.mode(),
        AggregateMode::Single | AggregateMode::Partial
    ) || !aggregate.group_expr().expr().is_empty()
        || aggregate.input().is::<CappedCountsExec>()
    {
        return None;
    }
    // A window aggregate of a join scan carries its own limit, beside a Top-K
    // that needs its `k` rows. A count of the aggregate scan is a plain
    // `count`, and takes the next of `rows`.
    let mut rows = rows.iter();
    let mut some_count = false;
    let mut counts = Vec::with_capacity(aggregate.aggr_expr().len());
    for (call, filter) in aggregate.aggr_expr().iter().zip(aggregate.filter_expr()) {
        if call.fun().name() == CARRY_VALUE_NAME {
            continue;
        }
        let (counted, rows) = if let Some(rows) = rows_in_any_order(call) {
            (None, rows)
        } else if let Some((counted, rows)) = capped_count(call) {
            some_count = true;
            (Some(counted), rows)
        } else if let Some(&rows) = rows.next() {
            some_count = true;
            (call.expressions().into_iter().next(), rows)
        } else {
            return None;
        };
        counts.push(CappedCount {
            counted,
            filter: filter.clone(),
            rows,
        });
    }
    (some_count && rows.next().is_none()).then_some(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::Int64Array;
    use arrow_schema::{DataType, Field, Schema};
    use datafusion::physical_expr::expressions::Column;
    use datafusion::physical_plan::stream::RecordBatchStreamAdapter;

    fn batch(values: &[Option<i64>]) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, true)]));
        RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(values.to_vec()))]).unwrap()
    }

    /// A stream counting the non-NULL values of `v` that needs `rows` of them.
    fn stream(batches: Vec<RecordBatch>, rows: u64) -> CappedCountsStream {
        let schema = batches[0].schema();
        CappedCountsStream {
            input: Box::pin(RecordBatchStreamAdapter::new(
                schema,
                futures::stream::iter(batches.into_iter().map(Ok)),
            )),
            counts: vec![CappedCount {
                counted: Some(Arc::new(Column::new("v", 0))),
                filter: None,
                rows,
            }],
            totals: StreamTotals::Local(CountTotals::local(vec![rows])),
        }
    }

    fn batches_read(mut stream: CappedCountsStream) -> usize {
        futures::executor::block_on(async {
            let mut read = 0;
            while let Some(batch) = stream.next().await {
                batch.unwrap();
                read += 1;
            }
            read
        })
    }

    #[test]
    fn the_input_ends_once_the_count_has_its_rows() {
        let values = [Some(1), Some(2)];
        let stream = stream(vec![batch(&values), batch(&values), batch(&values)], 3);
        assert_eq!(batches_read(stream), 2);
    }

    #[test]
    fn a_row_without_the_counted_value_does_not_count() {
        let values = [Some(1), None];
        let stream = stream(vec![batch(&values), batch(&values), batch(&values)], 3);
        assert_eq!(batches_read(stream), 3);
    }

    #[test]
    fn a_row_whose_filter_is_null_does_not_count() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("v", DataType::Int64, true),
            Field::new("f", DataType::Boolean, true),
        ]));
        let values = Int64Array::from(vec![Some(1), None, Some(3), Some(4)]);
        let holds = BooleanArray::from(vec![Some(true), Some(true), None, Some(false)]);
        let batch = RecordBatch::try_new(schema, vec![Arc::new(values), Arc::new(holds)]).unwrap();
        let count = CappedCount {
            counted: Some(Arc::new(Column::new("v", 0)) as _),
            filter: Some(Arc::new(Column::new("f", 1)) as _),
            rows: 1,
        };
        assert_eq!(rows_feeding(&count, &batch).unwrap(), 1);
        let filter_only = CappedCount {
            counted: None,
            ..count
        };
        assert_eq!(rows_feeding(&filter_only, &batch).unwrap(), 2);
    }

    #[test]
    fn a_count_that_never_fills_reads_everything() {
        let values = [Some(1)];
        let stream = stream(vec![batch(&values), batch(&values)], 100);
        assert_eq!(batches_read(stream), 2);
    }
}
