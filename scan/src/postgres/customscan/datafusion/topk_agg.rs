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

//! Top-K aggregates for DataFusion. `topk_as_agg` keeps the K best payload rows
//! under an ORDER BY; with the aggregate's DISTINCT flag set it does the same
//! over distinct rows, so a `SELECT DISTINCT … ORDER BY … LIMIT k` runs as one
//! aggregate function that can sit beside other aggregates in a single
//! aggregate node.
//!
//! Both modes share one accumulator whose state is a sorted RecordBatch of at
//! most K rows. The accumulator never evaluates a sort key itself: DataFusion
//! evaluates the ORDER BY expressions over the aggregate's input and hands them
//! to `update_batch` after the arguments, and the accumulator keeps those
//! ordering columns next to the payload, in its state as well as in memory, so
//! a merge can sort without re-evaluating anything. A sort key therefore need
//! not be an argument, only an expression over the aggregate's input.
//!
//! Each input batch is prefiltered against the state's worst row with Arrow
//! comparison kernels; the survivors are then sorted together with the state
//! and the first K rows become the new state. In distinct mode the sort key is
//! the ordering columns followed by the whole distinct key (every non-ctid
//! payload column), so equal rows land adjacent and collapse to one
//! representative: the row with the smallest ctid tuple, standing in for the
//! `min(ctid)` of a DISTINCT group-by. Every ORDER BY key is a function of the
//! distinct key (Postgres requires it in the select list), so state order is
//! ORDER BY order in both modes and the worst row is always last. Without an
//! ORDER BY or DISTINCT the state is simply the first K rows to arrive.
//!
//! When any ORDER BY key in a non-DISTINCT call carries State 1 deferred term
//! ordinals, [`TopKAgg::accumulator`] puts `FusedTopK` into its segmented mode.
//! Within a single Tantivy segment, State 1 `UInt64` ordinals preserve exact
//! lexicographic string order and equality, so rows are bucketed per
//! `Option<SegmentOrdinal>` (with `None` for rows where every deferred sort key
//! is NULL) and each bucket keeps at most K rows. When non-deferred sort keys
//! precede the first deferred sort key, a cross-segment `prefix_cutoff` prunes
//! dominated incoming rows and dominated buckets in `state()`, leaving
//! `TantivyDecodeExec` to decode only the surviving rows before the `Final`
//! aggregate merges them in single-bucket mode. Payload-only deferred columns
//! do not need bucketing and stay in single-bucket mode directly.

use arrow_array::cast::AsArray;
use arrow_array::types::UInt64Type;
use arrow_array::{Array, ArrayRef, RecordBatch, RecordBatchOptions, StructArray};
use arrow_schema::{DataType, Field, FieldRef, Fields, Schema, SchemaRef, SortOptions};
use datafusion::common::internal_err;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::utils::SingleRowListArrayBuilder;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::AggregateFunction;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::utils::AggregateOrderSensitivity;
use datafusion::logical_expr::{
    Accumulator, AggregateUDF, AggregateUDFImpl, LogicalPlan, Signature, SortExpr, Volatility,
};
use datafusion::physical_expr::aggregate::AggregateFunctionExpr;
use datafusion::physical_expr::expressions::Literal;
use datafusion::prelude::{Expr, lit};
use datafusion::scalar::ScalarValue;
use std::sync::{Arc, LazyLock};

use crate::postgres::customscan::limit_offset::LimitOffset;
use crate::scan::deferred_encode::is_deferred_field;
use crate::scan::segmented_topk::{SegmentedTopK, TopKBucket, TopKConfig};

use super::literal_arg;

pub const TOPK_AS_AGG_NAME: &str = "topk_as_agg";
pub const TOPK_AGG_ROWS_COL_NAME: &str = "__topk";
pub const TOPK_DISTINCT_EMPTY_PAYLOAD_COL_NAME: &str = "__distinct";

static TOPK_AS_AGG: LazyLock<Arc<AggregateUDF>> =
    LazyLock::new(|| Arc::new(AggregateUDF::from(TopKAgg::new())));

pub fn topk_as_agg_udaf() -> Arc<AggregateUDF> {
    Arc::clone(&TOPK_AS_AGG)
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct TopKAgg {
    signature: Signature,
}

impl TopKAgg {
    fn new() -> Self {
        Self {
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
}

impl AggregateUDFImpl for TopKAgg {
    fn name(&self) -> &str {
        TOPK_AS_AGG_NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    /// Types only, so every payload field is assumed nullable. The planner
    /// types the call through `return_field`, which keeps nullability.
    fn return_type(&self, arg_types: &[DataType]) -> Result<DataType> {
        let fields: Vec<FieldRef> = arg_types
            .iter()
            .map(|t| Arc::new(Field::new("", t.clone(), true)))
            .collect();
        Ok(list_of_rows(payload_fields(&fields)?))
    }

    fn return_field(&self, arg_fields: &[FieldRef]) -> Result<FieldRef> {
        let rows = list_of_rows(payload_fields(arg_fields)?);
        Ok(Arc::new(Field::new(self.name(), rows, true)))
    }

    /// The state is the result's `List<Struct>` widened by the ordering columns:
    /// a Final merges on them, so a partial's K rows must carry them. The
    /// ordering fields come from DataFusion, which derives them from the ORDER BY
    /// expressions; `row_schema` derives the accumulator's schema the same way,
    /// since a partial's output is checked against this declaration exactly.
    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        let payload = payload_fields(args.input_fields)?;
        let fields: Vec<_> = payload
            .iter()
            .chain(args.ordering_fields)
            .cloned()
            .collect();
        Ok(vec![Arc::new(Field::new(
            format!("{}[rows]", args.name),
            list_of_rows(&fields),
            true,
        ))])
    }

    /// `Beneficial`, not `Insensitive`: both keep the planner from putting a
    /// SortExec under the aggregate (`get_aggregate_expr_req` imposes no input
    /// ordering for either), but `AggregateFunctionExpr::order_bys()` returns
    /// nothing for an insensitive aggregate, and that accessor is what the proto
    /// serializer reads. An insensitive Top-K therefore reaches MPP workers
    /// without its ORDER BY and fails there. `Beneficial` keeps the ordering on
    /// every path, including `create_accumulator`.
    fn order_sensitivity(&self) -> AggregateOrderSensitivity {
        AggregateOrderSensitivity::Beneficial
    }

    /// Required for a `Beneficial` aggregate. Whether the input happens to be
    /// ordered changes nothing here; the accumulator sorts regardless.
    fn with_beneficial_ordering(
        self: Arc<Self>,
        _beneficial_ordering: bool,
    ) -> Result<Option<Arc<dyn AggregateUDFImpl>>> {
        Ok(Some(self))
    }

    fn accumulator(&self, acc_args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        let name = self.name();
        let payload = payload_fields(acc_args.expr_fields)?;
        let n = payload.len();

        let k = match literal_arg(&acc_args, n, name, "k")? {
            ScalarValue::UInt64(Some(k)) => *k as usize,
            ScalarValue::Utf8(Some(text)) => {
                return internal_err!("{name} k ({text}) was not bound before execution");
            }
            other => {
                return internal_err!("{name} k must be a UInt64 literal, got {other}");
            }
        };

        // The accumulator's batches must carry the declared row type exactly: the
        // payload from the return field (the argument fields' names differ) plus
        // the ordering fields, named by position as the state declares them.
        let schema = row_schema(&acc_args)?;

        // The ORDER BY keys, in order, each with its own direction and null
        // placement. DataFusion evaluates them and places them after the payload,
        // so they sit at positions n.. and no argument has to be matched.
        let mut sort: Vec<(usize, Option<SortOptions>)> = acc_args
            .order_bys
            .iter()
            .enumerate()
            .map(|(i, s)| (n + i, Some(s.options)))
            .collect();

        let (sort, ctid_positions) = if acc_args.is_distinct {
            let ctids = positions_arg(&acc_args, n + 1, name, "ctid positions", n)?;
            if let Some(p) = ctids
                .iter()
                .find(|&&p| schema.field(p).data_type() != &DataType::UInt64)
            {
                return Err(DataFusionError::Internal(format!(
                    "{name} ctid position {p} is not a UInt64 column"
                )));
            }
            // The rest of the distinct key: every payload column that is not a
            // ctid, appended after the ORDER BY keys with default options, so the
            // full sort key is the distinct key and equal rows sort adjacent.
            sort.extend((0..n).filter(|p| !ctids.contains(p)).map(|p| (p, None)));
            (sort, ctids)
        } else {
            (sort, Vec::new())
        };

        // Check whether any sort key is a deferred UInt64 term-ordinal column.
        // DataFusion's `ordering_fields` strips field metadata, so inspect ORDER BY
        // expressions against `acc_args.schema` directly.
        let mut first_deferred_sort: Option<usize> = None;
        let mut deferred_sort_cols: Vec<usize> = Vec::new();
        for (sort_idx, &(col_pos, _)) in sort.iter().enumerate() {
            let is_deferred = if col_pos >= n {
                let field = acc_args.order_bys[col_pos - n]
                    .expr
                    .return_field(acc_args.schema)?;
                is_deferred_field(field.as_ref())
            } else {
                is_deferred_field(acc_args.expr_fields[col_pos].as_ref())
            };
            if is_deferred {
                if acc_args.is_distinct {
                    return internal_err!(
                        "{name} DISTINCT does not support deferred term-ordinal sort or key columns"
                    );
                }
                first_deferred_sort.get_or_insert(sort_idx);
                deferred_sort_cols.push(col_pos);
            }
        }

        let acc = FusedTopK::new(schema, sort, ctid_positions, k, acc_args.is_distinct, n)?;
        Ok(Box::new(match first_deferred_sort {
            Some(prefix_len) => acc.into_segmented(deferred_sort_cols, prefix_len),
            None => acc,
        }))
    }
}

const NUM_TRAILING_ARG_LITERALS: usize = 2;

/// Number of payload arguments in a `topk_as_agg` call with `num_args` total arguments.
pub(crate) fn topk_payload_len(num_args: usize) -> Option<usize> {
    num_args.checked_sub(NUM_TRAILING_ARG_LITERALS)
}

/// Whether the `k` literal argument of a `topk_as_agg` call represents a bounded Top-K
/// (either a finite `UInt64` below `usize::MAX`, or an unbound `$n` parameter placeholder).
pub(crate) fn topk_k_is_bounded(scalar: &ScalarValue) -> bool {
    match scalar {
        ScalarValue::UInt64(Some(k)) => *k < (usize::MAX as u64),
        ScalarValue::Utf8(Some(_)) => true,
        _ => false,
    }
}

/// Every argument but the `trailing` literals.
fn payload_fields(arg_fields: &[FieldRef]) -> Result<&[FieldRef]> {
    match arg_fields.len().checked_sub(NUM_TRAILING_ARG_LITERALS) {
        Some(n) => Ok(&arg_fields[..n]),
        _ => Err(DataFusionError::Internal(format!(
            "a Top-K aggregate takes at least zero payload columns and {NUM_TRAILING_ARG_LITERALS} trailing literal(s)"
        ))),
    }
}

/// A `List<UInt64>` literal argument naming payload positions.
fn positions_arg(
    args: &AccumulatorArgs,
    index: usize,
    name: &str,
    what: &str,
    payload_len: usize,
) -> Result<Vec<usize>> {
    let ScalarValue::List(list) = literal_arg(args, index, name, what)? else {
        return Err(DataFusionError::Internal(format!(
            "{name} {what} must be a List<UInt64> literal"
        )));
    };
    let values = list.value(0);
    let values = values.as_primitive_opt::<UInt64Type>().ok_or_else(|| {
        DataFusionError::Internal(format!("{name} {what} must be a List<UInt64> literal"))
    })?;
    if values.null_count() > 0 {
        return Err(DataFusionError::Internal(format!(
            "{name} {what} must not contain NULL"
        )));
    }
    let positions: Vec<usize> = values.values().iter().map(|&v| v as usize).collect();
    if let Some(p) = positions.iter().find(|&&p| p >= payload_len) {
        return Err(DataFusionError::Internal(format!(
            "{name} {what} position {p} is outside the payload"
        )));
    }
    Ok(positions)
}

fn positions_lit(positions: &[usize]) -> Expr {
    let values: Vec<ScalarValue> = positions
        .iter()
        .map(|&p| ScalarValue::UInt64(Some(p as u64)))
        .collect();
    lit(ScalarValue::List(ScalarValue::new_list_nullable(
        &values,
        &DataType::UInt64,
    )))
}

/// `List<Struct<c0, c1, …>>` over the payload's types and nullability, with the
/// item field spelled the way `SingleRowListArrayBuilder::build_list_scalar`
/// spells it in `evaluate`.
///
/// The struct fields are named by position. Argument names are the bare column
/// names, which collide across relations and differ between the logical and
/// physical planners for expressions; positions are unique and identical at
/// both layers, so callers read the rows back with `get_field(…, "c{i}")`.
fn list_of_rows(payload: &[FieldRef]) -> DataType {
    let fields: Vec<FieldRef> = payload
        .iter()
        .enumerate()
        .map(|(i, f)| Arc::new(f.as_ref().clone().with_name(format!("c{i}"))))
        .collect();
    let row = DataType::Struct(Fields::from(fields));
    DataType::List(Arc::new(Field::new_list_field(row, true)))
}

/// The accumulator's row schema: the payload struct inside the `List<Struct>`
/// return field, followed by the ordering columns of the ORDER BY. It is the
/// state's row type, of which the result is the payload prefix.
fn row_schema(acc_args: &AccumulatorArgs) -> Result<SchemaRef> {
    use datafusion::physical_expr::aggregate::utils::ordering_fields;

    if let DataType::List(item) = acc_args.return_field.data_type()
        && let DataType::Struct(fields) = item.data_type()
    {
        let ordering_types: Vec<_> = acc_args
            .order_bys
            .iter()
            .map(|s| s.expr.data_type(acc_args.schema))
            .collect::<Result<_>>()?;
        let mut fields = fields.clone().to_vec();
        // Named by position after the payload, as `list_of_rows` names the state's
        // fields: the state batch's struct type must match the declared one exactly.
        let n = fields.len();
        fields.extend(
            ordering_fields(acc_args.order_bys, &ordering_types)
                .into_iter()
                .enumerate()
                .map(|(i, f)| Arc::new(f.as_ref().clone().with_name(format!("c{}", n + i)))),
        );
        return Ok(Arc::new(Schema::new(fields)));
    }
    Err(DataFusionError::Internal(format!(
        "a Top-K aggregate's return type must be a list of structs, got {}",
        acc_args.return_field.data_type()
    )))
}

enum TopKState {
    Single(TopKBucket),
    Segmented(SegmentedTopK),
}

/// The K best rows under an ORDER BY, kept as a RecordBatch sorted by `sort`
/// (or one bucket per Tantivy segment when an ORDER BY key carries deferred term ordinals).
/// A row is the payload followed by the ordering columns (see `row_schema`).
struct FusedTopK {
    cfg: TopKConfig,
    state: TopKState,
}

impl std::fmt::Debug for FusedTopK {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("FusedTopK");
        s.field("k", &self.cfg.k)
            .field("sort", &self.cfg.sort)
            .field("distinct", &self.cfg.distinct)
            .field("ctid_positions", &self.cfg.ctid_positions);
        match &self.state {
            TopKState::Single(bucket) => s.field("entries", &bucket.num_rows()),
            TopKState::Segmented(seg) => s
                .field("prefix_len", &seg.prefix_len())
                .field("buckets", &seg.num_buckets()),
        };
        s.finish_non_exhaustive()
    }
}

impl FusedTopK {
    fn new(
        schema: SchemaRef,
        sort: Vec<(usize, Option<SortOptions>)>,
        ctid_positions: Vec<usize>,
        k: usize,
        distinct: bool,
        num_payload_fields: usize,
    ) -> Result<Self> {
        let cfg = TopKConfig::new(
            schema,
            sort,
            ctid_positions,
            k,
            distinct,
            num_payload_fields,
        )?;
        let state = TopKState::Single(TopKBucket::empty(&cfg));
        Ok(Self { cfg, state })
    }

    fn into_segmented(mut self, deferred_sort_cols: Vec<usize>, prefix_len: usize) -> Self {
        self.state = TopKState::Segmented(SegmentedTopK::new(deferred_sort_cols, prefix_len));
        self
    }

    fn absorb_batches(&mut self, batches: impl Iterator<Item = Result<RecordBatch>>) -> Result<()> {
        if self.cfg.k == 0 {
            return Ok(());
        }
        match &mut self.state {
            TopKState::Single(bucket) => {
                let mut updated = false;
                for batch in batches {
                    let batch = batch?;
                    if batch.num_rows() > 0 {
                        updated |= bucket.absorb(&self.cfg, &batch)?;
                    }
                }
                if updated {
                    bucket.compact(&self.cfg)?;
                }
            }
            TopKState::Segmented(seg) => {
                for batch in batches {
                    let batch = batch?;
                    if batch.num_rows() > 0 {
                        seg.absorb(&self.cfg, batch)?;
                    }
                }
            }
        }
        Ok(())
    }
}

impl Accumulator for FusedTopK {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        // DataFusion's column layout here is payload ++ trailing literals ++ ORDER BYs, so skip
        // the literals.
        let n = self.cfg.num_payload_fields;
        let columns = values[..n]
            .iter()
            .chain(values[n + NUM_TRAILING_ARG_LITERALS..].iter())
            .cloned()
            .collect();

        // we must specify a row count to cover for the case where there are no payload columns
        let num_rows = values.first().map_or(0, |a| a.len());
        let options = RecordBatchOptions::new().with_row_count(Some(num_rows));
        let batch =
            RecordBatch::try_new_with_options(Arc::clone(&self.cfg.schema), columns, &options)?;
        self.absorb_batches(std::iter::once(Ok(batch)))
    }

    /// Other partials' K rows, with their ordering columns, so they go through
    /// the same admission as input rows without anything being re-evaluated.
    /// That shared admission is also what deduplicates across workers in
    /// distinct mode. A state list is a whole row of `schema`, so nothing is
    /// sliced off here.
    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let schema = Arc::clone(&self.cfg.schema);
        let batches = states[0]
            .as_list::<i32>()
            .iter()
            .flatten()
            .filter(|rows| !rows.is_empty())
            .map(|rows| {
                let options = RecordBatchOptions::new().with_row_count(Some(rows.len()));
                RecordBatch::try_new_with_options(
                    Arc::clone(&schema),
                    rows.as_struct().columns().to_vec(),
                    &options,
                )
                .map_err(DataFusionError::from)
            });
        self.absorb_batches(batches)
    }

    /// The result is the payload alone, so the ordering columns are projected
    /// away; `state` keeps them.
    fn evaluate(&mut self) -> Result<ScalarValue> {
        let TopKState::Single(bucket) = &mut self.state else {
            return internal_err!(
                "FusedTopK cannot evaluate undecoded deferred sort columns directly; a TantivyDecodeExec and Final aggregate must sit above it"
            );
        };
        let (batch, _) = bucket.drain(&self.cfg);
        let payload_indices: Vec<_> = (0..self.cfg.num_payload_fields).collect();
        let batch = batch.project(&payload_indices)?;
        Ok(SingleRowListArrayBuilder::new(Arc::new(StructArray::from(batch))).build_list_scalar())
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let batch = match &mut self.state {
            TopKState::Single(bucket) => bucket.drain(&self.cfg).0,
            TopKState::Segmented(seg) => seg.drain_to_batch(&self.cfg)?,
        };
        Ok(vec![
            SingleRowListArrayBuilder::new(Arc::new(StructArray::from(batch))).build_list_scalar(),
        ])
    }

    fn size(&self) -> usize {
        let state_size = match &self.state {
            TopKState::Single(bucket) => bucket.memory_usage(),
            TopKState::Segmented(seg) => seg.memory_usage(),
        };
        size_of_val(self)
            + state_size
            + self.cfg.sort.capacity() * size_of::<(usize, Option<SortOptions>)>()
            + self.cfg.ctid_positions.capacity() * size_of::<usize>()
    }
}

/// `topk_as_agg(payload…, k, ctid_positions) ORDER BY sort_exprs`, with the aggregate's
/// DISTINCT flag set by `distinct`.
///
/// `k` is `LIMIT + OFFSET`. When either is a parameter, `k` is the unbound `$n` text
/// (`LimitOffset::fetch_display`) until `bind_topk_agg_fetch` replaces it at execution;
/// the accumulator refuses to run with it unbound.
///
/// `sort_exprs` need not be in the `payload`: DataFusion evaluates them over the
/// DataFusion input the aggregate is applied to and the accumulator keeps the results
/// as ordering columns, so a sort key only has to be an expression over that input.
/// The emitted rows are exactly the `payload`.
///
/// In distinct mode the distinct key is every payload column but the `ctid_positions`, and
/// each group is represented by its row with the smallest ctid tuple, in place of a group-by's
/// `min(ctid)`.
pub fn topk_as_agg(
    payload: &[Expr],
    sort_exprs: Vec<SortExpr>,
    limit_offset: &LimitOffset,
    ctid_positions: &[usize],
    distinct: bool,
) -> Expr {
    // pass either the int literal, or if not present, the parameterized string placeholder
    let k_arg = limit_offset
        .static_fetch()
        .map(|k| lit(k as u64))
        .unwrap_or_else(|| lit(limit_offset.fetch_display()));

    topk_as_agg_with_k_arg(payload, sort_exprs, k_arg, ctid_positions, distinct)
}

/// Like [`topk_as_agg`], but with a statically resolved `k` (`usize::MAX` when unbounded).
pub fn topk_as_agg_static(
    payload: &[Expr],
    sort_exprs: Vec<SortExpr>,
    k: usize,
    ctid_positions: &[usize],
    distinct: bool,
) -> Expr {
    topk_as_agg_with_k_arg(payload, sort_exprs, lit(k as u64), ctid_positions, distinct)
}

fn topk_as_agg_with_k_arg(
    payload: &[Expr],
    sort_exprs: Vec<SortExpr>,
    k_arg: Expr,
    ctid_positions: &[usize],
    distinct: bool,
) -> Expr {
    ctid_positions
        .iter()
        .for_each(|p| assert!(*p < payload.len(), "ctid_positions must be valid"));

    let mut args = payload.to_vec();
    args.push(k_arg);
    args.push(positions_lit(ctid_positions));

    Expr::AggregateFunction(AggregateFunction::new_udf(
        topk_as_agg_udaf(),
        args,
        distinct,
        None,
        sort_exprs,
        None,
    ))
}

/// The rows a Top-K aggregate keeps when any `k` of its input rows will do: it has no
/// ORDER BY and is not DISTINCT. `None` otherwise, and while `k` is unbound.
pub fn rows_in_any_order(aggregate: &AggregateFunctionExpr) -> Option<u64> {
    if aggregate.fun().name() != TOPK_AS_AGG_NAME
        || aggregate.is_distinct()
        || !aggregate.order_bys().is_empty()
    {
        return None;
    }
    let args = aggregate.expressions();
    let k = args.get(args.len().checked_sub(NUM_TRAILING_ARG_LITERALS)?)?;
    match k.downcast_ref::<Literal>()?.value() {
        ScalarValue::UInt64(Some(k)) => Some(*k),
        _ => None,
    }
}

/// Replace a text K in the topk-as-agg udaf (representing a parameterized K not known at planning time) with an integer
/// K known at execution time
pub fn bind_topk_agg_fetch(plan: LogicalPlan, k: usize) -> Result<LogicalPlan, DataFusionError> {
    plan.transform_up(|node| {
        if !matches!(node, LogicalPlan::Aggregate(_)) {
            return Ok(Transformed::no(node));
        }
        node.map_expressions(|expr| {
            expr.transform_up(|e| match e {
                Expr::AggregateFunction(mut f) if f.func.name() == TOPK_AS_AGG_NAME => {
                    let k_idx = f.params.args.len() - NUM_TRAILING_ARG_LITERALS;
                    if !matches!(
                        &f.params.args[k_idx],
                        Expr::Literal(ScalarValue::Utf8(Some(_)), _),
                    ) {
                        return Ok(Transformed::no(Expr::AggregateFunction(f)));
                    }
                    f.params.args[k_idx] = lit(k as u64);
                    Ok(Transformed::yes(Expr::AggregateFunction(f)))
                }
                other => Ok(Transformed::no(other)),
            })
        })
    })
    .map(|t| t.data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::types::Int64Type;
    use arrow_array::{Int64Array, StringArray, UInt64Array};
    use datafusion::dataframe::DataFrame;
    use datafusion::datasource::MemTable;
    use datafusion::physical_plan::displayable;
    use datafusion::prelude::{SessionConfig, SessionContext, col};

    const DESC_NULLS_FIRST: SortOptions = SortOptions {
        descending: true,
        nulls_first: true,
    };
    const ASC_NULLS_LAST: SortOptions = SortOptions {
        descending: false,
        nulls_first: false,
    };

    /// A `(score, id)` row: score nullable, id not.
    type Row = (Option<i64>, i64);

    /// The `(score, id)` payload: score nullable, id not.
    fn payload_fields_of_test_rows() -> Vec<Field> {
        vec![
            Field::new("score", DataType::Int64, true),
            Field::new("id", DataType::Int64, false),
        ]
    }

    /// The accumulator's row under `ORDER BY score DESC NULLS FIRST, id ASC`: the payload,
    /// then the ordering columns DataFusion evaluates from the ORDER BY, which here are
    /// copies of `score` and `id` (nullable, as `ordering_fields` declares them).
    fn schema() -> SchemaRef {
        let mut fields = payload_fields_of_test_rows();
        fields.push(Field::new("score", DataType::Int64, true));
        fields.push(Field::new("id", DataType::Int64, true));
        Arc::new(Schema::new(fields))
    }

    /// The accumulator's row without an ORDER BY: the payload alone.
    fn payload_schema() -> SchemaRef {
        Arc::new(Schema::new(payload_fields_of_test_rows()))
    }

    fn score_and_id(rows: &[Row]) -> (ArrayRef, ArrayRef) {
        let score = Int64Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>());
        let id = Int64Array::from(rows.iter().map(|r| r.1).collect::<Vec<_>>());
        (Arc::new(score), Arc::new(id))
    }

    /// Stand-ins for the two trailing literal arguments (`k` and the ctid positions),
    /// which DataFusion evaluates to constant columns and `update_batch` skips.
    fn literal_columns(num_rows: usize) -> [ArrayRef; NUM_TRAILING_ARG_LITERALS] {
        let literal: ArrayRef = Arc::new(UInt64Array::from(vec![0u64; num_rows]));
        [Arc::clone(&literal), literal]
    }

    /// What DataFusion hands `update_batch` for `rows` under
    /// `ORDER BY score DESC NULLS FIRST, id ASC`: payload, literals, then the
    /// evaluated ORDER BY keys.
    fn values(rows: &[Row]) -> Vec<ArrayRef> {
        let (score, id) = score_and_id(rows);
        let mut values = vec![Arc::clone(&score), Arc::clone(&id)];
        values.extend(literal_columns(rows.len()));
        values.extend([score, id]);
        values
    }

    /// The same without an ORDER BY: payload and literals only.
    fn values_without_order_by(rows: &[Row]) -> Vec<ArrayRef> {
        let (score, id) = score_and_id(rows);
        let mut values = vec![score, id];
        values.extend(literal_columns(rows.len()));
        values
    }

    /// Arrival mode, `ORDER BY score DESC NULLS FIRST, id ASC`: the sort keys are the
    /// ordering columns after the two payload columns.
    fn accumulator(k: usize) -> FusedTopK {
        FusedTopK::new(
            schema(),
            vec![(2, Some(DESC_NULLS_FIRST)), (3, Some(ASC_NULLS_LAST))],
            vec![],
            k,
            false,
            2,
        )
        .unwrap()
    }

    /// Arrival mode without an ORDER BY.
    fn accumulator_without_order_by(k: usize) -> FusedTopK {
        FusedTopK::new(payload_schema(), vec![], vec![], k, false, 2).unwrap()
    }

    /// Reads a single `List<Struct<score, id, …>>` scalar back as `(score, id)` rows.
    fn rows_of(value: &ScalarValue) -> Vec<Row> {
        let ScalarValue::List(list) = value else {
            panic!("expected a list scalar, got {value}");
        };
        assert_eq!(list.len(), 1);
        let rows = list.value(0);
        let rows = rows.as_struct();
        let score = rows.column(0).as_primitive::<Int64Type>();
        let id = rows.column(1).as_primitive::<Int64Type>();
        (0..rows.len())
            .map(|i| (score.is_valid(i).then(|| score.value(i)), id.value(i)))
            .collect()
    }

    #[test]
    fn keeps_top_k_across_batches() {
        let mut acc = accumulator(3);
        for rows in [
            &[(Some(5), 1), (None, 2), (Some(1), 3)][..],
            &[(Some(9), 4), (Some(5), 5)],
            &[(None, 6), (Some(0), 7)],
        ] {
            acc.update_batch(&values(rows)).unwrap();
        }
        // NULLS FIRST puts both nulls ahead of every score; id orders the two nulls.
        assert_eq!(
            rows_of(&acc.evaluate().unwrap()),
            vec![(None, 2), (None, 6), (Some(9), 4)]
        );
    }

    /// No ORDER BY: there are no sort columns, so rows are appended in arrival
    /// order, and once full nothing later can displace an earlier arrival.
    #[test]
    fn no_order_by_keeps_first_arrivals() {
        let mut acc = accumulator_without_order_by(2);
        acc.update_batch(&values_without_order_by(&[
            (Some(5), 1),
            (None, 2),
            (Some(9), 3),
        ]))
        .unwrap();
        acc.update_batch(&values_without_order_by(&[(Some(7), 4)]))
            .unwrap();
        assert_eq!(
            rows_of(&acc.evaluate().unwrap()),
            vec![(Some(5), 1), (None, 2)]
        );
    }

    #[test]
    fn arrival_mode_keeps_identical_rows() {
        let mut acc = accumulator(3);
        acc.update_batch(&values(&[(Some(5), 1), (Some(5), 1), (Some(2), 2)]))
            .unwrap();
        acc.update_batch(&values(&[(Some(5), 1)])).unwrap();
        // Three identical rows are three rows, and they beat (2, 2).
        assert_eq!(
            rows_of(&acc.evaluate().unwrap()),
            vec![(Some(5), 1), (Some(5), 1), (Some(5), 1)]
        );
    }

    /// A `k` of zero admits nothing: `absorb` returns before looking at the
    /// batch, with sort keys and without, and the result is an empty list rather
    /// than an error.
    #[test]
    fn zero_k_keeps_nothing() {
        let mut acc = accumulator(0);
        acc.update_batch(&values(&[(Some(5), 1), (None, 2)]))
            .unwrap();
        acc.update_batch(&values(&[(Some(9), 3)])).unwrap();
        assert_eq!(rows_of(&acc.evaluate().unwrap()), Vec::<Row>::new());

        let mut acc = accumulator_without_order_by(0);
        acc.update_batch(&values_without_order_by(&[(Some(5), 1), (None, 2)]))
            .unwrap();
        acc.update_batch(&values_without_order_by(&[(Some(9), 3)]))
            .unwrap();
        assert_eq!(rows_of(&acc.evaluate().unwrap()), Vec::<Row>::new());
    }

    #[test]
    fn merge_combines_partial_states() {
        let mut first = accumulator(2);
        first
            .update_batch(&values(&[(Some(5), 1), (Some(3), 2), (Some(1), 3)]))
            .unwrap();
        let mut second = accumulator(2);
        second
            .update_batch(&values(&[(Some(4), 4), (Some(9), 5)]))
            .unwrap();
        // A partial that saw no input: its state is an empty list, not a null one.
        let mut idle = accumulator(2);

        let row_type = DataType::Struct(schema().fields().clone());
        let states = ScalarValue::iter_to_array([
            first.state().unwrap().remove(0),
            second.state().unwrap().remove(0),
            idle.state().unwrap().remove(0),
            ScalarValue::new_null_list(row_type, true, 1),
        ])
        .unwrap();

        // Final mode: never fed through update_batch, only merged.
        let mut merged = accumulator(2);
        merged.merge_batch(&[states]).unwrap();
        assert_eq!(
            rows_of(&merged.evaluate().unwrap()),
            vec![(Some(9), 5), (Some(5), 1)]
        );
    }

    /// `(score, id, ctid)` with the distinct key on `(score, id)`.
    fn distinct_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("score", DataType::Int64, true),
            Field::new("id", DataType::Int64, false),
            Field::new("ctid", DataType::UInt64, true),
        ]))
    }

    fn distinct_batch(rows: &[(Option<i64>, i64, Option<u64>)]) -> RecordBatch {
        RecordBatch::try_new(
            distinct_schema(),
            vec![
                Arc::new(Int64Array::from(
                    rows.iter().map(|r| r.0).collect::<Vec<_>>(),
                )) as ArrayRef,
                Arc::new(Int64Array::from(
                    rows.iter().map(|r| r.1).collect::<Vec<_>>(),
                )),
                Arc::new(UInt64Array::from(
                    rows.iter().map(|r| r.2).collect::<Vec<_>>(),
                )),
            ],
        )
        .unwrap()
    }

    /// The distinct accumulator's row: the `(score, id, ctid)` payload, then the
    /// ordering columns for `ORDER BY score DESC NULLS FIRST, id ASC`.
    fn distinct_accumulator_schema() -> SchemaRef {
        let mut fields = distinct_schema().fields().to_vec();
        fields.push(Arc::new(Field::new("score", DataType::Int64, true)));
        fields.push(Arc::new(Field::new("id", DataType::Int64, true)));
        Arc::new(Schema::new(fields))
    }

    /// What DataFusion hands `update_batch` for distinct rows: payload, literals,
    /// then the evaluated ORDER BY keys.
    fn distinct_values(rows: &[(Option<i64>, i64, Option<u64>)]) -> Vec<ArrayRef> {
        let batch = distinct_batch(rows);
        let mut values = batch.columns().to_vec();
        values.extend(literal_columns(rows.len()));
        values.extend([Arc::clone(batch.column(0)), Arc::clone(batch.column(1))]);
        values
    }

    /// Distinct mode, `ORDER BY score DESC NULLS FIRST, id ASC`, key `(score, id)`,
    /// ctid at 2. The sort is what `accumulator()` builds: the ordering columns
    /// (positions 3 and 4), then the non-ctid payload columns as the rest of the key.
    fn distinct_accumulator(k: usize) -> FusedTopK {
        FusedTopK::new(
            distinct_accumulator_schema(),
            vec![
                (3, Some(DESC_NULLS_FIRST)),
                (4, Some(ASC_NULLS_LAST)),
                (0, None),
                (1, None),
            ],
            vec![2],
            k,
            true,
            3,
        )
        .unwrap()
    }

    fn distinct_rows_of(value: &ScalarValue) -> Vec<(Option<i64>, i64, Option<u64>)> {
        let ScalarValue::List(list) = value else {
            panic!("expected a list scalar, got {value}");
        };
        let rows = list.value(0);
        let rows = rows.as_struct();
        let score = rows.column(0).as_primitive::<Int64Type>();
        let id = rows.column(1).as_primitive::<Int64Type>();
        let ctid = rows.column(2).as_primitive::<UInt64Type>();
        (0..rows.len())
            .map(|i| {
                (
                    score.is_valid(i).then(|| score.value(i)),
                    id.value(i),
                    ctid.is_valid(i).then(|| ctid.value(i)),
                )
            })
            .collect()
    }

    #[test]
    fn distinct_mode_collapses_groups_and_keeps_min_ctid() {
        let mut acc = distinct_accumulator(2);
        acc.update_batch(&distinct_values(&[
            (Some(5), 1, Some(9)),
            (Some(5), 1, Some(4)),
            (Some(3), 2, Some(7)),
        ]))
        .unwrap();
        // (9, 3) enters and evicts (3, 2); a later (3, 2) must not come back; the
        // (5, 1) duplicates only lower its ctid, a NULL ctid changes nothing.
        acc.update_batch(&distinct_values(&[
            (Some(9), 3, Some(2)),
            (Some(5), 1, Some(6)),
            (Some(3), 2, Some(1)),
            (Some(5), 1, None),
            (Some(1), 4, Some(8)),
        ]))
        .unwrap();
        assert_eq!(
            distinct_rows_of(&acc.evaluate().unwrap()),
            vec![(Some(9), 3, Some(2)), (Some(5), 1, Some(4))]
        );
    }

    #[test]
    fn distinct_merge_deduplicates_across_partials() {
        let mut first = distinct_accumulator(2);
        first
            .update_batch(&distinct_values(&[
                (Some(5), 1, Some(9)),
                (Some(3), 2, Some(7)),
            ]))
            .unwrap();
        let mut second = distinct_accumulator(2);
        second
            .update_batch(&distinct_values(&[
                (Some(5), 1, Some(4)),
                (Some(9), 3, Some(2)),
            ]))
            .unwrap();
        let states = ScalarValue::iter_to_array([
            first.state().unwrap().remove(0),
            second.state().unwrap().remove(0),
        ])
        .unwrap();

        let mut merged = distinct_accumulator(2);
        merged.merge_batch(&[states]).unwrap();
        // (5, 1) appears in both partials and merges to the smaller ctid.
        assert_eq!(
            distinct_rows_of(&merged.evaluate().unwrap()),
            vec![(Some(9), 3, Some(2)), (Some(5), 1, Some(4))]
        );
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// A `(g, score, id)` table in two partitions, so the planner has a reason to
    /// split Partial from Final.
    fn scores_table() -> MemTable {
        let table_schema = Arc::new(Schema::new(vec![
            Field::new("g", DataType::Utf8, false),
            Field::new("score", DataType::Int64, true),
            Field::new("id", DataType::Int64, false),
        ]));
        let part = |rows: &[(&str, Option<i64>, i64)]| {
            RecordBatch::try_new(
                Arc::clone(&table_schema),
                vec![
                    Arc::new(StringArray::from(
                        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
                    )) as ArrayRef,
                    Arc::new(Int64Array::from(
                        rows.iter().map(|r| r.1).collect::<Vec<_>>(),
                    )),
                    Arc::new(Int64Array::from(
                        rows.iter().map(|r| r.2).collect::<Vec<_>>(),
                    )),
                ],
            )
            .unwrap()
        };
        MemTable::try_new(
            Arc::clone(&table_schema),
            vec![
                vec![part(&[
                    ("x", Some(5), 1),
                    ("x", Some(3), 2),
                    ("y", None, 3),
                ])],
                vec![part(&[
                    ("x", Some(9), 4),
                    ("y", Some(7), 5),
                    ("y", Some(8), 6),
                ])],
            ],
        )
        .unwrap()
    }

    /// Runs the UDAF through DataFusion's own planner and AggregateExec: the ORDER BY
    /// must not become a SortExec under the aggregate, the Partial/Final split must
    /// round-trip the state, and the declared return type must match what
    /// `evaluate` emits.
    #[test]
    fn plans_without_a_sort_and_splits_partial_final() {
        runtime().block_on(async {
            let ctx =
                SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
            let topk = topk_as_agg(
                &[col("score"), col("id")],
                vec![col("score").sort(false, true), col("id").sort(true, false)],
                &LimitOffset::from_k(2),
                &[],
                false,
            );
            let df = ctx
                .read_table(Arc::new(scores_table()))
                .unwrap()
                .aggregate(vec![col("g")], vec![topk.alias("topk")])
                .unwrap();

            let plan = df.clone().create_physical_plan().await.unwrap();
            let text = displayable(plan.as_ref()).indent(true).to_string();
            assert!(text.contains("mode=Partial"), "{text}");
            assert!(text.contains("mode=FinalPartitioned"), "{text}");
            assert!(!text.contains("SortExec"), "{text}");

            let batches = df.collect().await.unwrap();
            let batch =
                arrow_select::concat::concat_batches(&batches[0].schema(), &batches).unwrap();
            let groups = batch.column(0).as_string::<i32>();
            let lists = batch.column(1).as_list::<i32>();
            let mut rows: Vec<(String, Vec<Row>)> = (0..batch.num_rows())
                .map(|i| {
                    let list = ScalarValue::List(Arc::new(lists.slice(i, 1)));
                    (groups.value(i).to_string(), rows_of(&list))
                })
                .collect();
            rows.sort();
            assert_eq!(
                rows,
                vec![
                    ("x".into(), vec![(Some(9), 4), (Some(5), 1)]),
                    ("y".into(), vec![(None, 3), (Some(8), 6)]),
                ]
            );
        });
    }

    /// An ORDER BY the payload cannot express: `score` is not an argument, and the
    /// first key is an expression over it. The accumulator sorts on the ordering
    /// columns DataFusion evaluates and appends, never on the payload, and the
    /// Partial/Final split carries them in the state.
    #[test]
    fn orders_by_evaluated_keys_outside_the_payload() {
        use datafusion::prelude::lit;

        runtime().block_on(async {
            let ctx =
                SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
            // ORDER BY score + 1 DESC NULLS LAST, id ASC
            let topk = topk_as_agg(
                &[col("id")],
                vec![
                    (col("score") + lit(1)).sort(false, false),
                    col("id").sort(true, false),
                ],
                &LimitOffset::from_k(2),
                &[],
                false,
            );
            let df = ctx
                .read_table(Arc::new(scores_table()))
                .unwrap()
                .aggregate(vec![], vec![topk.alias("topk")])
                .unwrap();

            let plan = df.clone().create_physical_plan().await.unwrap();
            let text = displayable(plan.as_ref()).indent(true).to_string();
            assert!(text.contains("mode=Partial"), "{text}");
            assert!(text.contains("mode=Final"), "{text}");
            assert!(!text.contains("SortExec"), "{text}");

            let batches = df.collect().await.unwrap();
            let batch =
                arrow_select::concat::concat_batches(&batches[0].schema(), &batches).unwrap();
            assert_eq!(batch.num_rows(), 1);
            let rows = batch.column(0).as_list::<i32>().value(0);
            let rows = rows.as_struct();
            // The payload is `id` alone: the ordering columns never reach the result.
            assert_eq!(rows.num_columns(), 1);
            let ids: Vec<i64> = rows.column(0).as_primitive::<Int64Type>().values().to_vec();
            // Scores 9 and 8 win; the NULL score sorts last under NULLS LAST.
            assert_eq!(ids, vec![4, 6]);
        });
    }

    /// The distinct UDAF through the planner: the position literals survive
    /// planning, and the Partial/Final merge deduplicates a group split across
    /// partitions down to its minimum ctid.
    #[test]
    fn distinct_plan_merges_duplicates_across_partitions() {
        runtime().block_on(async {
            let table = MemTable::try_new(
                distinct_schema(),
                vec![
                    vec![distinct_batch(&[
                        (Some(5), 1, Some(9)),
                        (Some(3), 2, Some(7)),
                        (Some(9), 3, Some(2)),
                    ])],
                    vec![distinct_batch(&[
                        (Some(5), 1, Some(4)),
                        (Some(3), 2, Some(1)),
                        (Some(1), 4, Some(8)),
                        (Some(5), 1, Some(6)),
                    ])],
                ],
            )
            .unwrap();

            let ctx =
                SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
            let topk = topk_as_agg(
                &[col("score"), col("id"), col("ctid")],
                vec![col("score").sort(false, true), col("id").sort(true, false)],
                &LimitOffset::from_k(2),
                &[2],
                true,
            );
            let df = ctx
                .read_table(Arc::new(table))
                .unwrap()
                .aggregate(vec![], vec![topk.alias("topk")])
                .unwrap();

            let plan = df.clone().create_physical_plan().await.unwrap();
            let text = displayable(plan.as_ref()).indent(true).to_string();
            assert!(text.contains("mode=Partial"), "{text}");
            assert!(text.contains("mode=Final"), "{text}");
            assert!(!text.contains("SortExec"), "{text}");

            let batches = df.collect().await.unwrap();
            let batch =
                arrow_select::concat::concat_batches(&batches[0].schema(), &batches).unwrap();
            assert_eq!(batch.num_rows(), 1);
            let list = ScalarValue::List(Arc::new(batch.column(0).as_list::<i32>().slice(0, 1)));
            assert_eq!(
                distinct_rows_of(&list),
                vec![(Some(9), 3, Some(2)), (Some(5), 1, Some(4))]
            );
        });
    }

    /// The fetch of a generic plan: `LIMIT $1 OFFSET 1`.
    fn unbound_fetch() -> LimitOffset {
        use crate::postgres::customscan::parameterized_value::ParameterizedValue;
        LimitOffset {
            limit: ParameterizedValue::Param { param_id: 1 },
            offset: Some(ParameterizedValue::Static(1)),
        }
    }

    /// `topk_as_agg(score, id)` under `ORDER BY score DESC NULLS FIRST, id ASC` over
    /// every row of `scores_table`, with the given fetch.
    fn topk_plan(ctx: &SessionContext, fetch: &LimitOffset) -> LogicalPlan {
        let topk = topk_as_agg(
            &[col("score"), col("id")],
            vec![col("score").sort(false, true), col("id").sort(true, false)],
            fetch,
            &[],
            false,
        );
        ctx.read_table(Arc::new(scores_table()))
            .unwrap()
            .aggregate(vec![], vec![topk.alias("topk")])
            .unwrap()
            .into_unoptimized_plan()
    }

    async fn collect_rows(ctx: &SessionContext, plan: LogicalPlan) -> Result<Vec<Row>> {
        let batches = DataFrame::new(ctx.state(), plan).collect().await?;
        let batch = arrow_select::concat::concat_batches(&batches[0].schema(), &batches)?;
        assert_eq!(batch.num_rows(), 1);
        Ok(rows_of(&ScalarValue::try_from_array(batch.column(0), 0)?))
    }

    /// An unbound fetch plans, since nothing reads `k` before the accumulator is
    /// created, but fails once it runs, naming the fetch that was never bound.
    #[test]
    fn unbound_k_fails_at_execution() {
        runtime().block_on(async {
            let ctx = SessionContext::new();
            let plan = topk_plan(&ctx, &unbound_fetch());

            DataFrame::new(ctx.state(), plan.clone())
                .create_physical_plan()
                .await
                .expect("an unbound k must not fail physical planning");

            let error = collect_rows(&ctx, plan).await.unwrap_err().to_string();
            assert!(error.contains("was not bound before execution"), "{error}");
            assert!(error.contains("$1 + 1"), "{error}");
        });
    }

    /// Binding replaces the unbound text with the resolved `LIMIT + OFFSET`, leaves
    /// the aggregate's schema alone, and the plan then runs as a static one would.
    #[test]
    fn bind_replaces_unbound_k() {
        runtime().block_on(async {
            let ctx =
                SessionContext::new_with_config(SessionConfig::new().with_target_partitions(2));
            let plan = topk_plan(&ctx, &unbound_fetch());
            let schema = Arc::clone(plan.schema());

            let bound = bind_topk_agg_fetch(plan, 3).unwrap();
            assert_eq!(bound.schema(), &schema);
            assert_eq!(bound, topk_plan(&ctx, &LimitOffset::from_k(3)));

            assert_eq!(
                collect_rows(&ctx, bound).await.unwrap(),
                vec![(None, 3), (Some(9), 4), (Some(8), 6)]
            );
        });
    }

    /// A static `k` is already bound: binding leaves the plan as it was.
    #[test]
    fn bind_leaves_static_k() {
        let ctx = SessionContext::new();
        let plan = topk_plan(&ctx, &LimitOffset::from_k(2));
        assert_eq!(bind_topk_agg_fetch(plan.clone(), 5).unwrap(), plan);
    }
}
