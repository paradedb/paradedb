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
#![allow(rustdoc::private_intra_doc_links)]

//! `pdb.agg()` and `pdb.combine_agg(pdb.agg(...)) OVER ()` as DataFusion UDAFs.
//!
//! The aggregate scan lowers a per-group `pdb.agg()` spec onto the group keys of
//! its `Aggregate` node: every `terms` level is a grouping set. JoinScan computes
//! its window aggregates in the node that also holds its Top-K, which has to
//! stay free of group keys, so here (`pdb_agg`) the grouping moves inside the
//! accumulator. Each `terms` level interns its keys into bucket ids, and the
//! aggregates the aggregate scan would have planned for that level run per bucket.
//! The finished buckets are laid out as the rows the grouping-set plan produces,
//! and the aggregate scan's assembler folds them into the document.
//!
//! For `pdb.combine_agg(pdb.agg(...)) OVER ()` in a `GROUP BY` query, computing a
//! separate `PdbAggAccumulator` per SQL group and then merging `G` states would do
//! `O(groups * buckets)` work. Instead, execution splits across
//! two UDAFs:
//! - [`pdb_precombine_agg`] runs in Stage 1 (the grouped `Aggregate`). Its
//!   [`PdbPrecombineAccumulator`] holds a single partition-wide [`PdbAggAccumulator`],
//!   ignores the SQL `group_indices` passed to `GroupsAccumulator::update_batch`,
//!   and emits the serialized binary bucket state on group 0 and `NULL` on groups
//!   `1..N` (so only one state per partition is serialized and shuffled).
//! - [`pdb_combine_agg`] runs in Stage 2 (an ungrouped `Aggregate` alongside
//!   `topk_as_agg` and any SQL `OVER ()` window aggregates). Its
//!   [`PdbCombineAccumulator`] merges the non-null pre-combined states from Stage 1
//!   and finalizes the Tantivy JSON document.

use std::mem::size_of_val;
use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex};

use arrow_array::builder::BinaryBuilder;
use arrow_array::cast::AsArray;
use arrow_array::types::UInt32Type;
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, GenericListArray, RecordBatch, RecordBatchOptions,
    Scalar, StringViewArray, UInt32Array, UInt64Array, new_null_array,
};
use arrow_schema::{DataType, Field, FieldRef, Schema, SchemaRef};
use datafusion::arrow::compute::kernels::zip::zip;
use datafusion::arrow::compute::{cast, is_not_null, take};
use datafusion::arrow::ipc::reader::StreamReader;
use datafusion::arrow::ipc::writer::StreamWriter;
use datafusion::common::ScalarValue;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::AggregateFunctionParams;
use datafusion::logical_expr::function::{AccumulatorArgs, StateFieldsArgs};
use datafusion::logical_expr::{
    Accumulator, Aggregate, AggregateUDF, AggregateUDFImpl, EmitTo, Expr, GroupsAccumulator,
    Signature, UdafHumanDisplayBuilder, Volatility, lit,
};
use datafusion::physical_expr::aggregate::{AggregateExprBuilder, AggregateFunctionExpr};
use datafusion::physical_expr::{GroupsAccumulatorAdapter, PhysicalExpr};
use datafusion::physical_plan::aggregates::group_values::{GroupValues, new_group_values};
use datafusion::physical_plan::aggregates::order::GroupClustering;
use datafusion::physical_plan::expressions::{
    Column as PhysicalColumn, Literal as PhysicalLiteral,
};
use pgrx::{IntoDatum, pg_sys};

use super::{literal_arg, reject_distinct};
use crate::api::HashSet;
use crate::postgres::customscan::aggregatescan::datafusion_exec::{
    PdbMetricCall, make_plan_position_col, pdb_key_expr, pdb_metric_call, pdb_missing_scalar,
    pdb_value_type,
};
use crate::postgres::customscan::aggregatescan::pdb_agg::{
    PdbAggColumn, PdbAggFieldRef, PdbAggPlan, PdbAggRequest, PdbKeySpec, PdbMetricSpec, PdbStat,
    assemble_pdb_agg_rows,
};
use crate::postgres::customscan::joinscan::build::RelNode;
use crate::scan::deferred_encode::{deferred_data_type, is_deferred_field};
use crate::schema::uuid_bytes_to_term;

pub const PDB_AGG_NAME: &str = "pdb_agg";
pub const PDB_PRECOMBINE_AGG_NAME: &str = "pdb_precombine_agg";
pub const PDB_COMBINE_AGG_NAME: &str = "pdb_combine_agg";

static PDB_AGG: LazyLock<Arc<AggregateUDF>> =
    LazyLock::new(|| Arc::new(AggregateUDF::from(PdbAgg::new())));

static PDB_PRECOMBINE_AGG: LazyLock<Arc<AggregateUDF>> =
    LazyLock::new(|| Arc::new(AggregateUDF::from(PdbPrecombineAgg::new())));

static PDB_COMBINE_AGG: LazyLock<Arc<AggregateUDF>> =
    LazyLock::new(|| Arc::new(AggregateUDF::from(PdbCombineAgg::new())));

pub fn pdb_agg_udaf() -> Arc<AggregateUDF> {
    Arc::clone(&PDB_AGG)
}

pub fn pdb_precombine_agg_udaf() -> Arc<AggregateUDF> {
    Arc::clone(&PDB_PRECOMBINE_AGG)
}

pub fn pdb_combine_agg_udaf() -> Arc<AggregateUDF> {
    Arc::clone(&PDB_COMBINE_AGG)
}

/// The leading literal argument of a call: the request. The key columns and the
/// arguments of each metric follow.
const LITERAL_ARGS: usize = 1;

/// The document as it leaves the aggregate. It is one value fanned out to every
/// row the scan returns, so it travels as a dictionary: a key per row rather
/// than a copy of the document.
fn document_type() -> DataType {
    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
}

/// One row of a document column as a jsonb Datum.
pub fn json_document_to_datum(
    col: &dyn Array,
    row_idx: usize,
) -> anyhow::Result<Option<pg_sys::Datum>> {
    if col.is_null(row_idx) || col.data_type() == &DataType::Null {
        return Ok(None);
    }
    let text = cast(&col.slice(row_idx, 1), &DataType::Utf8)?;
    let document: serde_json::Value = serde_json::from_str(text.as_string::<i32>().value(0))?;
    Ok(pgrx::JsonB(document).into_datum())
}

/// The callers that convert a document column once and reuse the Datum for every
/// row rely on the window being `OVER ()`: the column is then a dictionary over a
/// single value. Catches a column that would hand later rows another row's document.
pub fn debug_assert_single_document(col: &dyn Array) {
    if cfg!(debug_assertions) {
        let documents = match col.data_type() {
            DataType::Dictionary(..) => col.as_any_dictionary().values().len(),
            DataType::Null => 0,
            _ => col.len(),
        };
        assert!(
            documents <= 1,
            "pdb.agg() document column holds {documents} values; the per-scan cache expects one"
        );
    }
}

/// [`request_plan`] leaves these out, so the plan's columns hold none.
const NO_ROOT_COLUMNS: &str = "a lone request has no SQL group keys or standard aggregates";

fn no_root_columns() -> DataFusionError {
    DataFusionError::Internal(format!("{PDB_AGG_NAME}: {NO_ROOT_COLUMNS}"))
}

/// The layout of a lone request: no SQL group keys and no standard aggregates.
/// The call and its accumulator both derive the argument order from it. The
/// entry index only identifies a `FILTER`, which this path does not take.
fn request_plan(request: &PdbAggRequest) -> Result<PdbAggPlan> {
    PdbAggPlan::build(&[(0, request, false)], 0, 0)
}

/// The request as a call argument. JSON rather than postcard: a request carries
/// its spec as `serde_json::Value` and as Tantivy's flattened `Aggregation`,
/// which need a self-describing format. Dictionary-encoded, so materializing
/// the literal per input row costs a key rather than a copy of the request.
fn request_literal(request: &PdbAggRequest) -> Result<Expr> {
    let bytes = serde_json::to_vec(request).map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(lit(ScalarValue::Dictionary(
        Box::new(DataType::Int32),
        Box::new(ScalarValue::Binary(Some(bytes))),
    )))
}

fn request_from_args(args: &AccumulatorArgs) -> Result<PdbAggRequest> {
    request_from_literal(literal_arg(args, 0, PDB_AGG_NAME, "request")?)
}

fn request_from_literal(literal: &ScalarValue) -> Result<PdbAggRequest> {
    let bytes = match literal {
        ScalarValue::Dictionary(_, inner) => match inner.as_ref() {
            ScalarValue::Binary(Some(bytes)) => bytes,
            other => {
                return Err(DataFusionError::Internal(format!(
                    "{PDB_AGG_NAME} request must be a non-null Binary literal, got {other}"
                )));
            }
        },
        other => {
            return Err(DataFusionError::Internal(format!(
                "{PDB_AGG_NAME} request must be a dictionary-encoded Binary literal, got {other}"
            )));
        }
    };
    serde_json::from_slice(bytes).map_err(|e| {
        DataFusionError::Internal(format!("{PDB_AGG_NAME} request does not decode: {e}"))
    })
}

/// `pdb_agg(request, keys..., metric arguments...)`: the document of `request`
/// over the rows of `plan`. The keys are the `terms` fields of the spec and the
/// metric arguments those of the aggregates the aggregate scan plans for it,
/// both in the order of the request's [`PdbAggPlan`].
///
/// An array key is the list column as the join puts it out (or the element
/// column, when the query already unnests it); the accumulator explodes it, and
/// applies the key's `missing` after that, since `coalesce` means nothing on a
/// list. The aggregate scan instead names the column of its own plan-level
/// unnest, which this plan does not have.
pub fn pdb_agg(request: &PdbAggRequest, plan: &RelNode) -> Result<Expr> {
    pdb_plan_call(pdb_agg_udaf(), request, plan)
}

/// `pdb_precombine_agg(request, keys..., metric arguments...)`: Stage 1
/// partition-level pre-combiner for `pdb.combine_agg(pdb.agg(...)) OVER ()` in a
/// `GROUP BY` query. Accumulates all rows in a partition into a single
/// `PdbAggAccumulator` (ignoring the SQL group indices) and emits the serialized
/// intermediate state on group 0 and NULL on groups `1..N`.
pub fn pdb_precombine_agg(request: &PdbAggRequest, plan: &RelNode) -> Result<Expr> {
    pdb_plan_call(pdb_precombine_agg_udaf(), request, plan)
}

fn pdb_plan_call(udaf: Arc<AggregateUDF>, request: &PdbAggRequest, plan: &RelNode) -> Result<Expr> {
    pdb_udaf_call(
        udaf,
        request,
        |key| {
            if key.field.is_array {
                make_plan_position_col(plan, key.field.plan_position, &key.field.field_name)
            } else {
                pdb_key_expr(key, plan)
            }
        },
        |field| make_plan_position_col(plan, field.plan_position, &field.field_name),
    )
}

/// `pdb_combine_agg(request, precombined_state)`: Stage 2 final combiner that
/// merges the non-null pre-combined states emitted by Stage 1 across all groups
/// and partitions and finalizes the Tantivy JSON document.
pub fn pdb_combine_agg(request: &PdbAggRequest, state_col: Expr) -> Result<Expr> {
    Ok(pdb_combine_agg_udaf().call(vec![request_literal(request)?, state_col]))
}

/// [`pdb_agg`] over whatever supplies the key expressions and the metric
/// columns.
#[cfg(any(test, feature = "pg_test"))]
fn pdb_agg_call(
    request: &PdbAggRequest,
    key: impl Fn(&PdbKeySpec) -> Expr,
    column: impl Fn(&PdbAggFieldRef) -> Expr,
) -> Result<Expr> {
    pdb_udaf_call(pdb_agg_udaf(), request, key, column)
}

fn pdb_udaf_call(
    udaf: Arc<AggregateUDF>,
    request: &PdbAggRequest,
    key: impl Fn(&PdbKeySpec) -> Expr,
    column: impl Fn(&PdbAggFieldRef) -> Expr,
) -> Result<Expr> {
    let pdb_plan = request_plan(request)?;
    let mut args = vec![request_literal(request)?];
    args.extend(pdb_plan.keys.iter().map(key));
    for metric in &pdb_plan.metrics {
        args.extend(pdb_metric_call(metric, &column).args);
    }
    Ok(udaf.call(args))
}

fn is_null_only_metric(metric: &PdbMetricSpec) -> bool {
    matches!(
        metric,
        PdbMetricSpec::Stat {
            stat: PdbStat::Count,
            missing: None,
            ..
        }
    )
}

fn metric_calls_with_arg_ranges(
    plan: &PdbAggPlan,
) -> impl Iterator<Item = (&PdbMetricSpec, PdbMetricCall, Range<usize>)> {
    let mut next_arg = LITERAL_ARGS + plan.keys.len();
    plan.metrics.iter().map(move |metric| {
        let call = pdb_metric_call(metric, |_| lit(ScalarValue::Null));
        let args = next_arg..next_arg + call.args.len();
        next_arg = args.end;
        (metric, call, args)
    })
}

/// Returns the argument positions in a `pdb_agg` / `pdb_precombine_agg` call that only
/// inspect Arrow NULLity (`PdbStat::Count` with `missing: None`). Those arguments run
/// identically on State 1 deferred `UInt64` term ordinals without decoding strings.
pub fn pdb_agg_null_only_arg_indices(
    name: &str,
    first_literal: Option<&ScalarValue>,
) -> Vec<usize> {
    if name != PDB_AGG_NAME && name != PDB_PRECOMBINE_AGG_NAME {
        return Vec::new();
    }
    let Some(request_lit) = first_literal else {
        return Vec::new();
    };
    let Ok(request) = request_from_literal(request_lit) else {
        return Vec::new();
    };
    let Ok(plan) = request_plan(&request) else {
        return Vec::new();
    };
    metric_calls_with_arg_ranges(&plan)
        .filter(|(metric, _, _)| is_null_only_metric(metric))
        .map(|(_, _, args)| args.start)
        .collect()
}

/// One metric of the request's plan as the aggregate it runs as.
struct Metric {
    expr: Arc<AggregateFunctionExpr>,
    /// Where its arguments sit among the call's.
    args: Range<usize>,
    state_fields: Vec<FieldRef>,
}

impl Metric {
    /// One accumulator over every bucket of a level. The standard aggregates
    /// have a vectorized form; pg_search's own run one accumulator per bucket.
    fn groups_accumulator(&self) -> Result<Box<dyn GroupsAccumulator>> {
        if self.expr.groups_accumulator_supported() {
            return self.expr.create_groups_accumulator();
        }
        let expr = Arc::clone(&self.expr);
        Ok(Box::new(GroupsAccumulatorAdapter::new(move || {
            expr.create_accumulator()
        })))
    }
}

/// Synthetic input schema and physical expressions for building a metric's
/// `AggregateFunctionExpr` solely from its [`PdbMetricCall`] (used by both
/// Stage 1 and Stage 2, where Stage 2 only receives the serialized state column).
fn metric_physical_args(call: &PdbMetricCall) -> Result<(SchemaRef, Vec<Arc<dyn PhysicalExpr>>)> {
    let mut exprs: Vec<Arc<dyn PhysicalExpr>> = Vec::with_capacity(call.args.len());
    let schema = match &call.arg0_type {
        None => Arc::new(Schema::empty()),
        Some(arg0_type) => {
            exprs.push(Arc::new(PhysicalColumn::new("__arg0", 0)));
            Arc::new(Schema::new(vec![Field::new(
                "__arg0",
                arg0_type.clone(),
                true,
            )]))
        }
    };
    for arg in &call.args[exprs.len()..] {
        match arg {
            Expr::Literal(scalar, _) => {
                exprs.push(Arc::new(PhysicalLiteral::new(scalar.clone())));
            }
            other => {
                return Err(DataFusionError::Internal(format!(
                    "{PDB_AGG_NAME} unexpected non-literal metric argument: {other}"
                )));
            }
        }
    }
    Ok((schema, exprs))
}

/// The buckets of one level of the plan: a `terms` level, or the root, which
/// is the one bucket of every row.
struct Level {
    /// Positions into the plan's keys, in the order they are interned.
    keys: Vec<usize>,
    /// `None` for the root, which has no key to intern.
    buckets: Option<Box<dyn GroupValues>>,
    num_buckets: usize,
    /// The metrics read from this level's rows, by position in the plan, each
    /// with its accumulator.
    metrics: Vec<(usize, Box<dyn GroupsAccumulator>)>,
    /// The bucket of each row of the batch at hand.
    bucket_of_row: Vec<usize>,
}

impl Level {
    /// Assign each of the `num_rows` rows of `keys` to its bucket.
    fn intern(&mut self, keys: &[ArrayRef], num_rows: usize) -> Result<()> {
        self.bucket_of_row.clear();
        match &mut self.buckets {
            Some(buckets) => {
                buckets.intern(keys, &mut self.bucket_of_row)?;
                self.num_buckets = buckets.len();
            }
            None => {
                self.bucket_of_row.resize(num_rows, 0);
                self.num_buckets = 1;
            }
        }
        Ok(())
    }

    fn emit_keys(&mut self) -> Result<Vec<ArrayRef>> {
        match &mut self.buckets {
            Some(buckets) => buckets.emit(EmitTo::All),
            None => Ok(Vec::new()),
        }
    }

    fn size(&self) -> usize {
        self.buckets.as_ref().map_or(0, |buckets| buckets.size())
            + self
                .metrics
                .iter()
                .map(|(_, accumulator)| accumulator.size())
                .sum::<usize>()
            + self.bucket_of_row.capacity() * size_of::<usize>()
    }
}

struct PdbAggAccumulator {
    plan: PdbAggPlan,
    /// The type each key is interned as: the element type for an array key.
    key_fields: Vec<FieldRef>,
    /// The `missing` key of an array key, written over its NULL elements after
    /// the explode. `None` for the other keys, whose `coalesce` is in the plan.
    key_missing: Vec<Option<ScalarValue>>,
    metrics: Vec<Metric>,
    /// The levels that hold anything: a root without metrics of its own, that of
    /// a spec whose root is a `terms`, is left out. Behind a lock only because
    /// an accumulator has to be `Sync`, which the bucket state is not.
    levels: Mutex<Vec<(usize, Level)>>,
}

impl std::fmt::Debug for PdbAggAccumulator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PdbAggAccumulator")
    }
}

impl PdbAggAccumulator {
    fn try_new(args: &AccumulatorArgs) -> Result<Self> {
        let request = request_from_args(args)?;
        let acc = Self::from_request_with_arg_fields(request, Some(args.expr_fields))?;
        let expected_args = acc
            .metrics
            .last()
            .map_or(LITERAL_ARGS + acc.key_fields.len(), |m| m.args.end);
        if args.expr_fields.len() != expected_args {
            return Err(wrong_arguments(args.expr_fields.len()));
        }
        Ok(acc)
    }

    fn from_request(request: PdbAggRequest) -> Result<Self> {
        Self::from_request_with_arg_fields(request, None)
    }

    fn from_request_with_arg_fields(
        request: PdbAggRequest,
        arg_fields: Option<&[FieldRef]>,
    ) -> Result<Self> {
        let plan = request_plan(&request)?;

        let key_fields: Vec<FieldRef> = plan
            .keys
            .iter()
            .enumerate()
            .map(|(k, key)| {
                Arc::new(Field::new(
                    format!("__pdb_k{k}"),
                    pdb_value_type(&key.field, key.missing.as_ref()),
                    true,
                ))
            })
            .collect();
        let key_missing = plan
            .keys
            .iter()
            .map(|key| match (&key.missing, key.field.is_array) {
                (Some(missing), true) => pdb_missing_scalar(missing, &key.field).map(Some),
                _ => Ok(None),
            })
            .collect::<Result<Vec<_>>>()?;

        let mut metrics = Vec::with_capacity(plan.metrics.len());
        for (j, (metric, mut call, metric_args)) in metric_calls_with_arg_ranges(&plan).enumerate()
        {
            // `value_count` without `missing` only checks Arrow NULLity, so accept a
            // State 1 deferred UInt64 term-ordinal column directly.
            if is_null_only_metric(metric)
                && arg_fields
                    .and_then(|fields| fields.get(metric_args.start))
                    .is_some_and(|field| is_deferred_field(field.as_ref()))
            {
                call.arg0_type = Some(deferred_data_type());
            }
            let (metric_schema, exprs) = metric_physical_args(&call)?;
            let expr = AggregateExprBuilder::new(call.udaf, exprs)
                .schema(metric_schema)
                .alias(format!("__pdb_m{j}"))
                .build()?;
            metrics.push(Metric {
                state_fields: expr.state_fields()?,
                expr: Arc::new(expr),
                args: metric_args,
            });
        }

        let mut levels = Vec::new();
        for (level, level_metrics) in plan.metrics_by_level().into_iter().enumerate() {
            let keys = plan.levels[level].clone();
            if keys.is_empty() && level_metrics.is_empty() {
                continue;
            }
            let buckets = if keys.is_empty() {
                None
            } else {
                let fields: Vec<FieldRef> =
                    keys.iter().map(|&k| Arc::clone(&key_fields[k])).collect();
                Some(new_group_values(
                    Arc::new(Schema::new(fields)),
                    &GroupClustering::None,
                )?)
            };
            let level_metrics = level_metrics
                .into_iter()
                .map(|j| Ok((j, metrics[j].groups_accumulator()?)))
                .collect::<Result<_>>()?;
            levels.push((
                level,
                Level {
                    keys,
                    buckets,
                    num_buckets: 0,
                    metrics: level_metrics,
                    bucket_of_row: Vec::new(),
                },
            ));
        }

        Ok(Self {
            plan,
            key_fields,
            key_missing,
            metrics,
            levels: Mutex::new(levels),
        })
    }

    fn levels(&mut self) -> &mut Vec<(usize, Level)> {
        self.levels
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The buckets of every level as the rows the aggregate scan's grouping-set
    /// plan produces, in the column order of the plan. A column a level does
    /// not have is NULL on its rows.
    fn bucket_rows(&mut self) -> Result<RecordBatch> {
        let nullable =
            |field: &FieldRef| -> FieldRef { Arc::new(field.as_ref().clone().with_nullable(true)) };
        let layout: Vec<PdbAggColumn> = self.plan.columns().collect();
        let fields: Vec<FieldRef> = layout
            .iter()
            .map(|column| match column {
                PdbAggColumn::GroupingId => Ok(Arc::new(Field::new(
                    Aggregate::INTERNAL_GROUPING_ID,
                    DataType::UInt64,
                    false,
                ))),
                PdbAggColumn::Key(key) => Ok(nullable(&self.key_fields[*key])),
                PdbAggColumn::Metric(metric) => Ok(nullable(&self.metrics[*metric].expr.field())),
                PdbAggColumn::GroupKey(_) | PdbAggColumn::StdAgg(_) => Err(no_root_columns()),
            })
            .collect::<Result<_>>()?;

        let grouping_ids: Vec<u64> = (0..self.plan.levels.len())
            .map(|level| self.plan.grouping_id_for_level(level))
            .collect();
        let num_keys = self.key_fields.len();
        let num_metrics = self.metrics.len();
        let mut columns: Vec<Vec<ArrayRef>> = vec![Vec::new(); fields.len()];
        let mut num_rows = 0;
        for (level, state) in self.levels() {
            let rows = state.num_buckets;
            if rows == 0 {
                continue;
            }
            num_rows += rows;
            let mut keys: Vec<Option<ArrayRef>> = vec![None; num_keys];
            let emitted = state.emit_keys()?;
            for (&key, values) in state.keys.iter().zip(emitted) {
                keys[key] = Some(values);
            }
            let mut metrics: Vec<Option<ArrayRef>> = vec![None; num_metrics];
            for (metric, accumulator) in &mut state.metrics {
                metrics[*metric] = Some(accumulator.evaluate(EmitTo::All)?);
            }
            for ((column, holds), field) in columns.iter_mut().zip(&layout).zip(&fields) {
                let values =
                    match holds {
                        PdbAggColumn::GroupingId => Some(Arc::new(UInt64Array::from(
                            vec![grouping_ids[*level]; rows],
                        )) as ArrayRef),
                        PdbAggColumn::Key(key) => keys[*key].take(),
                        PdbAggColumn::Metric(metric) => metrics[*metric].take(),
                        PdbAggColumn::GroupKey(_) | PdbAggColumn::StdAgg(_) => {
                            return Err(no_root_columns());
                        }
                    };
                column.push(match values {
                    Some(values) if values.data_type() == field.data_type() => values,
                    Some(values) => cast(&values, field.data_type())?,
                    None => new_null_array(field.data_type(), rows),
                });
            }
            // Emitted: the keys and accumulators are empty now, as after `state()`.
            state.num_buckets = 0;
        }

        let schema = Arc::new(Schema::new(fields));
        let columns = columns
            .iter()
            .zip(schema.fields())
            .map(|(column, field)| {
                if column.is_empty() {
                    return Ok(new_null_array(field.data_type(), 0));
                }
                let column: Vec<&dyn Array> = column.iter().map(|values| values.as_ref()).collect();
                Ok(arrow_select::concat::concat(&column)?)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(RecordBatch::try_new_with_options(
            schema,
            columns,
            &RecordBatchOptions::new().with_row_count(Some(num_rows)),
        )?)
    }

    /// The schema a level's buckets travel under between accumulators: its keys,
    /// then the state of each of its metrics.
    fn level_state_schema(&self, state: &Level) -> SchemaRef {
        let mut fields: Vec<FieldRef> = state
            .keys
            .iter()
            .map(|&key| Arc::new(self.key_fields[key].as_ref().clone().with_nullable(true)))
            .collect();
        for (metric, _) in &state.metrics {
            fields.extend(
                self.metrics[*metric]
                    .state_fields
                    .iter()
                    .map(|field| Arc::new(field.as_ref().clone().with_nullable(true))),
            );
        }
        Arc::new(Schema::new(fields))
    }
}

fn wrong_arguments(found: usize) -> DataFusionError {
    DataFusionError::Internal(format!(
        "{PDB_AGG_NAME} was called with {found} arguments, which is not what its request takes"
    ))
}

/// A level's buckets are framed by their length, a level without any by zero.
const LEVEL_LENGTH_BYTES: usize = size_of::<u64>();

/// One row per distinct element of each row of `list`, each with the row it came
/// from, so a `terms` bucket counts a row once. A NULL or empty list keeps its
/// row, with a NULL element, so the row lands where a row with a NULL scalar key
/// does.
fn explode(list: &GenericListArray<i32>) -> Result<(UInt32Array, ArrayRef)> {
    let offsets = list.value_offsets();
    // A sliced `list` has the values of the array it was sliced from.
    let first = offsets[0] as usize;
    let values = list
        .values()
        .slice(first, offsets[list.len()] as usize - first);

    // Equal elements get the same id.
    let mut ids = Vec::with_capacity(values.len());
    let element_field = Field::new("element", list.value_type(), true);
    new_group_values(
        Arc::new(Schema::new(vec![element_field])),
        &GroupClustering::None,
    )?
    .intern(&[Arc::clone(&values)], &mut ids)?;

    let mut row_of_element = Vec::with_capacity(values.len());
    let mut element: Vec<Option<u32>> = Vec::with_capacity(values.len());
    let mut ids_of_row = HashSet::default();
    for row in 0..list.len() {
        let (start, end) = (
            offsets[row] as usize - first,
            offsets[row + 1] as usize - first,
        );
        if list.is_null(row) || start == end {
            row_of_element.push(row as u32);
            element.push(None);
        } else {
            ids_of_row.clear();
            for (i, id) in (start..end).zip(&ids[start..end]) {
                if ids_of_row.insert(*id) {
                    row_of_element.push(row as u32);
                    element.push(Some(i as u32));
                }
            }
        }
    }
    // A NULL index takes a NULL.
    let elements = take(&values, &UInt32Array::from(element), None)?;
    Ok((UInt32Array::from(row_of_element), elements))
}

fn uuid_text_array(column: &ArrayRef) -> ArrayRef {
    Arc::new(
        column
            .as_fixed_size_binary()
            .iter()
            .map(|bytes| bytes.and_then(uuid_bytes_to_term))
            .collect::<StringViewArray>(),
    )
}

impl Accumulator for PdbAggAccumulator {
    /// A level keyed on an array sees one row per element, with the row's other
    /// keys and metric arguments repeated alongside: a row is in the bucket of
    /// each of its elements, and the accumulators assign each row to one bucket.
    /// The explode is per level, so the root and the levels keyed on scalars
    /// still see every row once.
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let num_rows = values.first().map_or(0, |values| values.len());
        if num_rows == 0 {
            return Ok(());
        }
        let metrics = &self.metrics;
        let key_fields = &self.key_fields;
        let key_missing = &self.key_missing;
        for (_, state) in self
            .levels
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            // The row each exploded row came from; `None` until a key is a list.
            let mut rows: Option<UInt32Array> = None;
            let mut keys: Vec<ArrayRef> = Vec::with_capacity(state.keys.len());
            for &key in &state.keys {
                let column = match &rows {
                    Some(rows) => take(&values[LITERAL_ARGS + key], rows, None)?,
                    None => Arc::clone(&values[LITERAL_ARGS + key]),
                };
                let column = match column.as_list_opt::<i32>() {
                    Some(list) => {
                        let (row_of_element, elements) = explode(list)?;
                        for earlier in &mut keys {
                            *earlier = take(earlier, &row_of_element, None)?;
                        }
                        rows = Some(match &rows {
                            Some(rows) => take(rows, &row_of_element, None)?
                                .as_primitive::<UInt32Type>()
                                .clone(),
                            None => row_of_element,
                        });
                        elements
                    }
                    None => column,
                };
                // The plan gives a scalar key its interned type, but an array
                // key reaches here as the column's own elements.
                let column = match (column.data_type(), key_fields[key].data_type()) {
                    (DataType::FixedSizeBinary(_), DataType::Utf8View) => uuid_text_array(&column),
                    _ => column,
                };
                let column = match &key_missing[key] {
                    Some(missing) => zip(
                        &is_not_null(&column)?,
                        &column,
                        &Scalar::new(missing.to_array()?),
                    )?,
                    None => column,
                };
                keys.push(column);
            }
            let exploded_rows = rows.as_ref().map_or(num_rows, |rows| rows.len());
            state.intern(&keys, exploded_rows)?;
            for (metric, accumulator) in &mut state.metrics {
                let args = &values[metrics[*metric].args.clone()];
                let exploded: Vec<ArrayRef>;
                let args = match &rows {
                    Some(rows) => {
                        exploded = args
                            .iter()
                            .map(|arg| take(arg, rows, None))
                            .collect::<Result<_, _>>()?;
                        exploded.as_slice()
                    }
                    None => args,
                };
                accumulator.update_batch(args, &state.bucket_of_row, None, state.num_buckets)?;
            }
        }
        Ok(())
    }

    /// Runs on empty input too: no level has a bucket then, and the assembler
    /// synthesizes the root the way it does for the aggregate scan. It does the
    /// same for a spec whose root is a `terms`, which keeps no root bucket.
    fn evaluate(&mut self) -> Result<ScalarValue> {
        let rows = self.bucket_rows()?;
        let assembled = assemble_pdb_agg_rows(rows.schema(), &[rows], &self.plan, Some(&[]))?;
        let document = assembled
            .json
            .into_iter()
            .next()
            .and_then(|documents| documents.into_iter().next())
            .ok_or_else(|| {
                DataFusionError::Internal(format!("{PDB_AGG_NAME} assembled no document"))
            })?;
        Ok(ScalarValue::Dictionary(
            Box::new(DataType::Int32),
            Box::new(ScalarValue::Utf8(Some(document.to_string()))),
        ))
    }

    fn size(&self) -> usize {
        let levels = self
            .levels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        size_of_val(self)
            + levels
                .iter()
                .map(|(_, state)| size_of_val(state) + state.size())
                .sum::<usize>()
    }

    /// Every level's buckets, keys beside the state of each metric, as one
    /// Arrow IPC stream per level. Levels differ in schema, so they do not share
    /// a stream.
    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        let schemas: Vec<SchemaRef> = {
            let levels = self
                .levels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            levels
                .iter()
                .map(|(_, state)| self.level_state_schema(state))
                .collect()
        };
        let mut bytes = Vec::new();
        for ((_, state), schema) in self.levels().iter_mut().zip(schemas) {
            let frame = bytes.len();
            bytes.extend_from_slice(&0u64.to_le_bytes());
            if state.num_buckets == 0 {
                continue;
            }
            let mut columns = state.emit_keys()?;
            for (_, accumulator) in &mut state.metrics {
                columns.extend(accumulator.state(EmitTo::All)?);
            }
            let columns = columns
                .into_iter()
                .zip(schema.fields())
                .map(|(values, field)| {
                    if values.data_type() == field.data_type() {
                        Ok(values)
                    } else {
                        Ok(cast(&values, field.data_type())?)
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            let batch = RecordBatch::try_new(Arc::clone(&schema), columns)?;
            let mut writer = StreamWriter::try_new(&mut bytes, &schema)?;
            writer.write(&batch)?;
            writer.finish()?;
            drop(writer);
            let length = (bytes.len() - frame - LEVEL_LENGTH_BYTES) as u64;
            bytes[frame..frame + LEVEL_LENGTH_BYTES].copy_from_slice(&length.to_le_bytes());
            state.num_buckets = 0;
        }
        Ok(vec![ScalarValue::Binary(Some(bytes))])
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        let metrics = &self.metrics;
        let levels = self
            .levels
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for mut bytes in states[0].as_binary::<i32>().iter().flatten() {
            for (_, state) in levels.iter_mut() {
                let (length, rest) = bytes
                    .split_at_checked(LEVEL_LENGTH_BYTES)
                    .ok_or_else(truncated_state)?;
                let length = u64::from_le_bytes(length.try_into().expect("split at its length"));
                let (level_bytes, rest) = rest
                    .split_at_checked(length as usize)
                    .ok_or_else(truncated_state)?;
                bytes = rest;
                if level_bytes.is_empty() {
                    continue;
                }
                for batch in StreamReader::try_new(level_bytes, None)? {
                    let batch = batch?;
                    let (keys, mut metric_states) = batch.columns().split_at(state.keys.len());
                    state.intern(keys, batch.num_rows())?;
                    for (metric, accumulator) in &mut state.metrics {
                        let (values, rest) =
                            metric_states.split_at(metrics[*metric].state_fields.len());
                        metric_states = rest;
                        accumulator.merge_batch(values, &state.bucket_of_row, state.num_buckets)?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn truncated_state() -> DataFusionError {
    DataFusionError::Internal(format!("{PDB_AGG_NAME} state is truncated"))
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct PdbAgg {
    signature: Signature,
}

impl PdbAgg {
    fn new() -> Self {
        Self {
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
}

fn pdb_udaf_human_display<U: AggregateUDFImpl>(
    udf: &U,
    params: &AggregateFunctionParams,
) -> Result<String> {
    match params.args.first() {
        Some(Expr::Literal(literal, _)) => {
            let request = request_from_literal(literal)?;
            // Without the FILTER, a spec computed both filtered and unfiltered
            // (two aggregates) would print as the same call twice.
            let filter = params
                .filter
                .as_ref()
                .map(|filter| format!(" FILTER (WHERE {filter})"))
                .unwrap_or_default();
            Ok(format!("{}({}){filter}", udf.name(), request.agg_json))
        }
        _ => UdafHumanDisplayBuilder::new(udf.name(), params).build(),
    }
}

fn pdb_udaf_state_fields(args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
    Ok(vec![
        Field::new(format!("{}[buckets]", args.name), DataType::Binary, true).into(),
    ])
}

impl AggregateUDFImpl for PdbAgg {
    fn name(&self) -> &str {
        PDB_AGG_NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(document_type())
    }

    /// EXPLAIN shows the spec, the way the other renderings of `pdb.agg()` do.
    /// The arguments are the serialized request, which prints as the first
    /// bytes of a binary literal, and columns the spec already names.
    fn human_display(&self, params: &AggregateFunctionParams) -> Result<String> {
        pdb_udaf_human_display(self, params)
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        reject_distinct(&args, PDB_AGG_NAME)?;
        Ok(Box::new(PdbAggAccumulator::try_new(&args)?))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        pdb_udaf_state_fields(args)
    }
}

/// Stage 1 partition-level pre-combiner for `pdb.combine_agg(pdb.agg(...)) OVER ()`.
///
/// Holds a single partition-wide [`PdbAggAccumulator`] rather than one per SQL
/// `GROUP BY` group. Every row in the partition is accumulated into `inner`
/// (ignoring `group_indices`). When groups are emitted (`state` or `evaluate`),
/// group 0 receives the serialized binary state and groups `1..N` receive `NULL`
/// (0 payload bytes).
struct PdbPrecombineAccumulator {
    inner: PdbAggAccumulator,
    total_groups: usize,
}

impl std::fmt::Debug for PdbPrecombineAccumulator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PdbPrecombineAccumulator")
    }
}

impl PdbPrecombineAccumulator {
    fn try_new(args: &AccumulatorArgs) -> Result<Self> {
        Ok(Self {
            inner: PdbAggAccumulator::try_new(args)?,
            total_groups: 0,
        })
    }

    fn emit_state_array(&mut self, emit_to: EmitTo) -> Result<ArrayRef> {
        let n = match emit_to {
            EmitTo::All => {
                let n = self.total_groups;
                self.total_groups = 0;
                n
            }
            EmitTo::First(n) => {
                self.total_groups = self.total_groups.saturating_sub(n);
                n
            }
        };
        if n == 0 {
            return Ok(Arc::new(BinaryArray::from_opt_vec(Vec::new())));
        }
        let mut scalars = self.inner.state()?;
        let bytes = match scalars.pop() {
            Some(ScalarValue::Binary(Some(bytes))) => bytes,
            _ => unreachable!("PdbAggAccumulator::state returns one Binary scalar"),
        };
        let mut builder = BinaryBuilder::with_capacity(n, bytes.len());
        builder.append_value(&bytes);
        for _ in 1..n {
            builder.append_null();
        }
        Ok(Arc::new(builder.finish()))
    }
}

impl Accumulator for PdbPrecombineAccumulator {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        self.inner.update_batch(values)
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        Ok(self
            .inner
            .state()?
            .into_iter()
            .next()
            .unwrap_or(ScalarValue::Binary(None)))
    }

    fn size(&self) -> usize {
        self.inner.size() + size_of::<usize>()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        self.inner.state()
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        self.inner.merge_batch(states)
    }
}

impl GroupsAccumulator for PdbPrecombineAccumulator {
    fn update_batch(
        &mut self,
        values: &[ArrayRef],
        _group_indices: &[usize],
        opt_filter: Option<&BooleanArray>,
        total_num_groups: usize,
    ) -> Result<()> {
        self.total_groups = self.total_groups.max(total_num_groups);
        match opt_filter {
            Some(filter) => {
                let filtered: Vec<ArrayRef> = values
                    .iter()
                    .map(|v| Ok(arrow_select::filter::filter(v.as_ref(), filter)?))
                    .collect::<Result<_>>()?;
                self.inner.update_batch(&filtered)
            }
            None => self.inner.update_batch(values),
        }
    }

    fn evaluate(&mut self, emit_to: EmitTo) -> Result<ArrayRef> {
        self.emit_state_array(emit_to)
    }

    fn state(&mut self, emit_to: EmitTo) -> Result<Vec<ArrayRef>> {
        Ok(vec![self.emit_state_array(emit_to)?])
    }

    fn merge_batch(
        &mut self,
        values: &[ArrayRef],
        _group_indices: &[usize],
        total_num_groups: usize,
    ) -> Result<()> {
        self.total_groups = self.total_groups.max(total_num_groups);
        self.inner.merge_batch(values)
    }

    fn convert_to_state(
        &self,
        _values: &[ArrayRef],
        _opt_filter: Option<&BooleanArray>,
    ) -> Result<Vec<ArrayRef>> {
        Err(DataFusionError::NotImplemented(
            "convert_to_state is not supported for PdbPrecombineAccumulator".to_string(),
        ))
    }

    fn size(&self) -> usize {
        self.inner.size() + size_of::<usize>()
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct PdbPrecombineAgg {
    signature: Signature,
}

impl PdbPrecombineAgg {
    fn new() -> Self {
        Self {
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
}

impl AggregateUDFImpl for PdbPrecombineAgg {
    fn name(&self) -> &str {
        PDB_PRECOMBINE_AGG_NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(DataType::Binary)
    }

    fn human_display(&self, params: &AggregateFunctionParams) -> Result<String> {
        pdb_udaf_human_display(self, params)
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        reject_distinct(&args, PDB_PRECOMBINE_AGG_NAME)?;
        Ok(Box::new(PdbPrecombineAccumulator::try_new(&args)?))
    }

    fn groups_accumulator_supported(&self, _args: AccumulatorArgs) -> bool {
        true
    }

    fn create_groups_accumulator(
        &self,
        args: AccumulatorArgs,
    ) -> Result<Box<dyn GroupsAccumulator>> {
        reject_distinct(&args, PDB_PRECOMBINE_AGG_NAME)?;
        Ok(Box::new(PdbPrecombineAccumulator::try_new(&args)?))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        pdb_udaf_state_fields(args)
    }
}

/// Stage 2 final combiner for `pdb.combine_agg(pdb.agg(...)) OVER ()`.
///
/// Merges the non-null pre-combined binary states from Stage 1 across all groups
/// and partitions and finalizes the Tantivy JSON document.
struct PdbCombineAccumulator {
    inner: PdbAggAccumulator,
}

impl std::fmt::Debug for PdbCombineAccumulator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PdbCombineAccumulator")
    }
}

impl Accumulator for PdbCombineAccumulator {
    fn update_batch(&mut self, values: &[ArrayRef]) -> Result<()> {
        let Some(state_col) = values.get(1) else {
            return Err(DataFusionError::Internal(format!(
                "{PDB_COMBINE_AGG_NAME} requires (request, state_col) arguments"
            )));
        };
        self.inner.merge_batch(std::slice::from_ref(state_col))
    }

    fn evaluate(&mut self) -> Result<ScalarValue> {
        self.inner.evaluate()
    }

    fn size(&self) -> usize {
        self.inner.size()
    }

    fn state(&mut self) -> Result<Vec<ScalarValue>> {
        self.inner.state()
    }

    fn merge_batch(&mut self, states: &[ArrayRef]) -> Result<()> {
        self.inner.merge_batch(states)
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct PdbCombineAgg {
    signature: Signature,
}

impl PdbCombineAgg {
    fn new() -> Self {
        Self {
            signature: Signature::variadic_any(Volatility::Immutable),
        }
    }
}

impl AggregateUDFImpl for PdbCombineAgg {
    fn name(&self) -> &str {
        PDB_COMBINE_AGG_NAME
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> Result<DataType> {
        Ok(document_type())
    }

    fn human_display(&self, params: &AggregateFunctionParams) -> Result<String> {
        pdb_udaf_human_display(self, params)
    }

    fn accumulator(&self, args: AccumulatorArgs) -> Result<Box<dyn Accumulator>> {
        reject_distinct(&args, PDB_COMBINE_AGG_NAME)?;
        let request =
            request_from_literal(literal_arg(&args, 0, PDB_COMBINE_AGG_NAME, "request")?)?;
        Ok(Box::new(PdbCombineAccumulator {
            inner: PdbAggAccumulator::from_request(request)?,
        }))
    }

    fn state_fields(&self, args: StateFieldsArgs) -> Result<Vec<FieldRef>> {
        pdb_udaf_state_fields(args)
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::api::AggVisibility;
    use crate::postgres::customscan::aggregatescan::pdb_agg::PdbAggField;
    use crate::schema::SearchFieldType;
    use arrow_array::{Float64Array, Int64Array, StringViewArray};
    use datafusion::datasource::MemTable;
    use datafusion::physical_plan::displayable;
    use datafusion::prelude::{SessionConfig, SessionContext, col};
    use pgrx::prelude::*;
    use serde_json::{Value, json};

    /// `(category, brand, price, qty)`, every column nullable.
    type Row = (Option<&'static str>, Option<&'static str>, Option<f64>, i64);

    fn schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("category", DataType::Utf8View, true),
            Field::new("brand", DataType::Utf8View, true),
            Field::new("price", DataType::Float64, true),
            Field::new("qty", DataType::Int64, true),
        ]))
    }

    fn batch(rows: &[Row]) -> RecordBatch {
        let category = StringViewArray::from(rows.iter().map(|r| r.0).collect::<Vec<_>>());
        let brand = StringViewArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>());
        let price = Float64Array::from(rows.iter().map(|r| r.2).collect::<Vec<_>>());
        let qty = Int64Array::from(rows.iter().map(|r| r.3).collect::<Vec<_>>());
        RecordBatch::try_new(
            schema(),
            vec![
                Arc::new(category) as ArrayRef,
                Arc::new(brand),
                Arc::new(price),
                Arc::new(qty),
            ],
        )
        .unwrap()
    }

    fn request(spec: Value) -> PdbAggRequest {
        let visibility = AggVisibility::Static(Default::default());
        PdbAggRequest::lower(spec, visibility, false, &|name| {
            let field_type = match name {
                "category" | "brand" => SearchFieldType::Text(pg_sys::TEXTOID),
                "price" => SearchFieldType::F64(pg_sys::FLOAT8OID),
                "qty" => SearchFieldType::I64(pg_sys::INT8OID),
                other => return Err(format!("no field '{other}'")),
            };
            Ok(PdbAggField::Resolved(PdbAggFieldRef {
                rti: 1,
                attno: 1,
                field_name: name.to_string(),
                field_type,
                plan_position: 0,
                is_array: false,
            }))
        })
        .expect("a spec this backend runs")
    }

    /// The document of `spec` over `partitions`, computed the way JoinScan
    /// plans it: one aggregate without group keys. More than one partition
    /// splits the aggregate into a partial and a final stage.
    fn document(spec: Value, partitions: Vec<Vec<RecordBatch>>) -> Value {
        let request = request(spec);
        let call = pdb_agg_call(
            &request,
            |key| col(key.field.field_name.as_str()),
            |field| col(field.field_name.as_str()),
        )
        .unwrap();

        let num_partitions = partitions.len();
        let ctx = SessionContext::new_with_config(
            SessionConfig::new().with_target_partitions(num_partitions),
        );
        let table = MemTable::try_new(schema(), partitions).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let batches = runtime.block_on(async {
            let df = ctx
                .read_table(Arc::new(table))
                .unwrap()
                .aggregate(vec![], vec![call.alias("document")])
                .unwrap();
            if num_partitions > 1 {
                let plan = df.clone().create_physical_plan().await.unwrap();
                let plan = displayable(plan.as_ref()).indent(false).to_string();
                assert!(
                    plan.contains("mode=Partial") && plan.contains("mode=Final"),
                    "expected a partial and a final stage:\n{plan}"
                );
            }
            df.collect().await.unwrap()
        });

        assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 1);
        let batch = batches.iter().find(|b| b.num_rows() == 1).unwrap();
        let document = cast(batch.column(0), &DataType::Utf8).unwrap();
        serde_json::from_str(document.as_string::<i32>().value(0)).unwrap()
    }

    fn rows() -> Vec<Vec<Row>> {
        vec![
            vec![
                (Some("shoes"), Some("acme"), Some(10.0), 1),
                (Some("shoes"), Some("zeta"), Some(30.0), 2),
                (Some("hats"), Some("acme"), None, 3),
            ],
            vec![
                (Some("shoes"), Some("acme"), Some(20.0), 4),
                (None, Some("acme"), Some(5.0), 5),
                (Some("hats"), None, Some(7.0), 6),
            ],
        ]
    }

    fn nested_spec() -> Value {
        json!({
            "terms": {"field": "category", "order": {"_key": "asc"}},
            "aggs": {
                "avg_price": {"avg": {"field": "price"}},
                "brands": {
                    "terms": {"field": "brand", "order": {"_key": "asc"}},
                    "aggs": {
                        "total_qty": {"sum": {"field": "qty"}},
                        "prices": {"cardinality": {"field": "price"}}
                    }
                }
            }
        })
    }

    #[pg_test]
    fn nested_terms_with_metrics() {
        let batches: Vec<RecordBatch> = rows().iter().map(|rows| batch(rows)).collect();
        let document = document(nested_spec(), vec![batches]);
        assert_eq!(
            document,
            json!({
                "buckets": [
                    {
                        "key": "hats",
                        "doc_count": 2,
                        "avg_price": {"value": 7.0},
                        "brands": {
                            "buckets": [
                                {
                                    "key": "acme",
                                    "doc_count": 1,
                                    "total_qty": {"value": 3.0},
                                    "prices": {"value": 0.0}
                                },
                                {
                                    "key": null,
                                    "doc_count": 1,
                                    "total_qty": {"value": 6.0},
                                    "prices": {"value": 1.0}
                                }
                            ],
                            "sum_other_doc_count": 0
                        }
                    },
                    {
                        "key": "shoes",
                        "doc_count": 3,
                        "avg_price": {"value": 20.0},
                        "brands": {
                            "buckets": [
                                {
                                    "key": "acme",
                                    "doc_count": 2,
                                    "total_qty": {"value": 5.0},
                                    "prices": {"value": 2.0}
                                },
                                {
                                    "key": "zeta",
                                    "doc_count": 1,
                                    "total_qty": {"value": 2.0},
                                    "prices": {"value": 1.0}
                                }
                            ],
                            "sum_other_doc_count": 0
                        }
                    },
                    {
                        "key": null,
                        "doc_count": 1,
                        "avg_price": {"value": 5.0},
                        "brands": {
                            "buckets": [
                                {
                                    "key": "acme",
                                    "doc_count": 1,
                                    "total_qty": {"value": 5.0},
                                    "prices": {"value": 1.0}
                                }
                            ],
                            "sum_other_doc_count": 0
                        }
                    }
                ],
                "sum_other_doc_count": 0
            })
        );
    }

    /// The partial stage hands its buckets over as state, and the final stage
    /// merges buckets that more than one partition saw.
    #[pg_test]
    fn partial_and_final_stages_agree_with_a_single_pass() {
        let single: Vec<RecordBatch> = rows().iter().map(|rows| batch(rows)).collect();
        let split: Vec<Vec<RecordBatch>> = rows().iter().map(|rows| vec![batch(rows)]).collect();
        for spec in [
            nested_spec(),
            json!({"avg": {"field": "price"}}),
            json!({"cardinality": {"field": "brand"}}),
        ] {
            assert_eq!(
                document(spec.clone(), split.clone()),
                document(spec, vec![single.clone()])
            );
        }
    }

    #[pg_test]
    fn metric_at_the_root() {
        let batches: Vec<RecordBatch> = rows().iter().map(|rows| batch(rows)).collect();
        assert_eq!(
            document(json!({"avg": {"field": "price"}}), vec![batches.clone()]),
            json!({"value": 14.4})
        );
        assert_eq!(
            document(json!({"value_count": {"field": "brand"}}), vec![batches]),
            json!({"value": 5.0})
        );
    }

    #[pg_test]
    fn empty_input_answers_with_the_empty_document() {
        let empty = vec![vec![batch(&[])]];
        assert_eq!(
            document(json!({"avg": {"field": "price"}}), empty.clone()),
            json!({"value": null})
        );
        assert_eq!(
            document(json!({"terms": {"field": "category"}}), empty),
            json!({"buckets": [], "sum_other_doc_count": 0, "doc_count_error_upper_bound": 0})
        );
    }
}
