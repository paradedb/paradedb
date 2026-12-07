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

//! Aggregates on term ordinals.
//!
//! A `GROUP BY` on a late-materialized string column decodes every input row before the
//! hash table sees it, and the hash table then stores, hashes and compares strings. Within
//! one segment, rows with the same string share one term ordinal, and an ordinal is twelve
//! bytes. So a partial aggregate on ordinals reduces the input to at most one row per
//! distinct term per segment before anything is decoded:
//!
//! ```text
//! AggregateExec(Single, gby=[category])          AggregateExec(Final, gby=[category])
//!   TantivyDecodeExec(decode=[category])    =>     TantivyDecodeExec(decode=[category])
//!     input                                          AggregateExec(Partial, gby=[category])
//!                                                      input
//! ```
//!
//! The partial group key is the deferred union itself. The row format encodes a dense
//! union, and two rows compare equal only when segment and ordinal match, which is what a
//! per-segment group needs. The decode then runs once per partial group, and the final
//! aggregate merges the segments' groups by string. A NULL string is a NULL ordinal in
//! every segment, so the final aggregate merges those groups like any other.
//!
//! A row that reaches the partial aggregate as a doc address (State 0) would group per
//! document and reduce nothing. The placement leaves every scalar column at a decode point
//! resolved, by a fetch below it or by the scan itself, so a scalar column that arrives
//! unresolved is a planning error and the rule fails rather than leaving the decode where
//! it is.
//!
//! Three aggregate roles can consume a deferred column without decoding below:
//!
//! 1. Plain group keys (State 1 scalar columns whose dictionaries are small relative to the
//!    scanned rows): `Partial` groups on term ordinals, `TantivyDecodeExec` decodes one row
//!    per partial group, and `Final` merges across segments by string. A grouping set fills
//!    omitted keys with an ordinal NULL while keeping `__grouping_id` untouched.
//! 2. Null-only aggregate arguments: non-distinct `COUNT(col)` and custom UDAF arguments
//!    identified by [`NullOnlyArgHook`] (such as `pdb_agg(value_count)` and
//!    `pdb_precombine_agg(value_count)`). State 1 term ordinals preserve Arrow NULLity
//!    exactly (including outer-join NULL-extension), so these columns need no decode above
//!    at all; when only null-only columns move, `Single` mode stays `Single` with no split.
//! 3. Bounded non-distinct `topk_as_agg` payload and ordering columns (finite `k`, with all
//!    deferred ordering columns of a given `topk_as_agg` coming from one scan `heap_rti`):
//!    `Partial` runs `FusedTopK` in segmented mode (or single-bucket mode when deferred
//!    columns are payload-only, which also permits State 0 list columns), `TantivyDecodeExec`
//!    decodes the targeted `List<Struct<...>>` state slots above `Partial`, and `Final` merges
//!    decoded rows using the original decoded aggregate expression and input schema.
//!
//! Any column also read by a value-reading aggregate (`min`, `max`, `DISTINCT` aggregates,
//! `cardinality`, `terms`), a `FILTER`, or a non-column expression stays decoded below.
//!
//! For group keys, the rewrite pays when the groups are far fewer than the rows. The
//! dictionaries bound the groups from above (one per distinct term per segment), so a key
//! whose dictionaries are nearly as large as its own table keeps its decode below: its
//! partial aggregate would reduce little and its decode would run about as often as the
//! scan's. Both sides of that comparison come from the scan, since the row count a join
//! reports is its smaller input rather than its output. Null-only counts (zero decodes) and
//! bounded `topk_as_agg` (bounded by `k`) are not gated on dictionary size.
//!
//! [`DeferredPlacementRule`] runs first and asks [`liftable_aggregate_columns`] the same
//! question, so a join that multiplies the rows under such an aggregate keeps the decode
//! deferred instead of pushing it into the scan.
//!
//! [`DeferredPlacementRule`]: crate::scan::deferred_placement_rule::DeferredPlacementRule

use std::sync::Arc;

use arrow_schema::SchemaRef;
use datafusion::common::config::ConfigOptions;
use datafusion::common::{Result, ScalarValue, internal_err};
<<<<<<< HEAD:pg_search/src/scan/deferred_aggregate_rule.rs
use datafusion::physical_expr::expressions::{Column, lit};
=======
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::aggregate::{AggregateExprBuilder, AggregateFunctionExpr};
use datafusion::physical_expr::expressions::{Column, Literal, lit};
>>>>>>> b771ec5 (perf: Defer decoding of strings used in counts. (#7796)):scan/src/scan/deferred_aggregate_rule.rs
use datafusion::physical_expr::utils::collect_columns;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode, PhysicalGroupBy};
use datafusion::physical_plan::{ChildrenPropertiesMode, ExecutionPlan, ReplaceChildrenOptions};

use crate::api::{HashMap, HashSet};
use crate::index::fast_fields_helper::{FFType, FieldCardinality};
<<<<<<< HEAD:pg_search/src/scan/deferred_aggregate_rule.rs
=======
use crate::postgres::customscan::datafusion::carry_value::CARRY_VALUE_NAME;
use crate::postgres::customscan::datafusion::topk_agg::{
    TOPK_AS_AGG_NAME, topk_k_is_bounded, topk_payload_len,
};
>>>>>>> b771ec5 (perf: Defer decoding of strings used in counts. (#7796)):scan/src/scan/deferred_aggregate_rule.rs
use crate::scan::deferred_encode::{deferred_data_type, is_deferred_field};
use crate::scan::deferred_lookup::{DecodeTarget, PhysicalDeferredField};
use crate::scan::deferred_placement_rule::same_columns;
use crate::scan::execution_plan::PgSearchScanPlan;
use crate::scan::tantivy_decode_exec::TantivyDecodeExec;
use crate::scan::tantivy_fetch_exec::TantivyFetchExec;

/// Hook identifying argument indices of custom UDAFs that only inspect Arrow NULLity
/// (and therefore work identically on State 1 deferred `UInt64` term ordinals).
/// Receives the UDAF name and its first literal argument (if any), so both logical
/// (`LateMaterializationRule`) and physical (`DeferredAggregateRule`) rules can call it.
pub type NullOnlyArgHook = Arc<dyn Fn(&str, Option<&ScalarValue>) -> Vec<usize> + Send + Sync>;

/// Per-function lifting classification for a single aggregate call, shared between
/// logical `LateMaterializationRule` and physical `DeferredAggregateRule`.
pub(crate) enum LiftableAggCall {
    /// Argument positions whose values are only checked for NULLity (State 1 term ordinals,
    /// scalar only). Every other argument is ineligible.
    NullOnlyArgs(Vec<usize>),
    /// Bounded `topk_as_agg`: arguments `0..payload_len` are payload columns (lists allowed),
    /// `order_bys` are comparison keys (State 1 term ordinals, scalar only, single scan).
    TopK { payload_len: usize },
    /// Aggregate cannot consume deferred columns.
    Ineligible,
}

/// Classifies a single aggregate function call for deferred-column lifting.
pub(crate) fn classify_liftable_agg_call<'a, A, S>(
    name: &str,
    is_distinct: bool,
    args: &'a [A],
    order_bys: &[S],
    as_literal: impl Fn(&'a A) -> Option<&'a ScalarValue>,
    null_only_hook: Option<&NullOnlyArgHook>,
) -> LiftableAggCall {
    if is_distinct {
        return LiftableAggCall::Ineligible;
    }
    if order_bys.is_empty() {
        let null_only = match name {
            "count" if args.len() == 1 => vec![0],
            _ => null_only_hook
                .map(|h| h(name, args.first().and_then(&as_literal)))
                .unwrap_or_default(),
        };
        if !null_only.is_empty() {
            return LiftableAggCall::NullOnlyArgs(null_only);
        }
    }
    if name == TOPK_AS_AGG_NAME
        && let Some(payload_len) = topk_payload_len(args.len())
        && args
            .get(payload_len)
            .and_then(&as_literal)
            .is_some_and(topk_k_is_bounded)
    {
        return LiftableAggCall::TopK { payload_len };
    }
    LiftableAggCall::Ineligible
}

#[derive(Clone, Default)]
pub struct DeferredAggregateRule {
    null_only_hook: Option<NullOnlyArgHook>,
}

impl std::fmt::Debug for DeferredAggregateRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferredAggregateRule")
            .finish_non_exhaustive()
    }
}

impl DeferredAggregateRule {
    pub fn new(null_only_hook: Option<NullOnlyArgHook>) -> Self {
        Self { null_only_hook }
    }
}

impl PhysicalOptimizerRule for DeferredAggregateRule {
    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        rewrite(plan, self.null_only_hook.as_ref())
    }

    fn name(&self) -> &str {
        "DeferredAggregateRule"
    }

    fn schema_check(&self) -> bool {
        true
    }
}

/// Rebuilds the plan bottom-up. The two-phase shape keeps an aggregate's output schema, so
/// the ancestors only need their children swapped.
fn rewrite(
    node: Arc<dyn ExecutionPlan>,
    null_only_hook: Option<&NullOnlyArgHook>,
) -> Result<Arc<dyn ExecutionPlan>> {
    let children = node.children();
    let mut new_children = Vec::with_capacity(children.len());
    let mut changed = false;
    for child in children {
        let new_child = rewrite(Arc::clone(child), null_only_hook)?;
        changed |= !Arc::ptr_eq(child, &new_child);
        new_children.push(new_child);
    }
    let node = if changed {
        node.replace_children(
            new_children,
            ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute),
        )?
    } else {
        node
    };
    if let Some(agg) = node.downcast_ref::<AggregateExec>()
        && let Some(two_phase) = two_phase(agg, null_only_hook)?
    {
        return Ok(two_phase);
    }
    Ok(node)
}

/// Indexes into `decode.deferred_fields()` of the columns that `agg` can consume while
/// still deferred:
/// - plain group keys whose dictionaries are small next to the scanned rows,
/// - non-distinct `COUNT(col)` and `null_only_hook` arguments (State 1 NULLity check only),
/// - bounded non-distinct `topk_as_agg` payload and ordering columns (with all deferred
///   ordering columns of a `topk_as_agg` coming from a single scan `heap_rti`).
///
<<<<<<< HEAD:pg_search/src/scan/deferred_aggregate_rule.rs
/// A key that reaches the decode as doc addresses is an error, not a column to skip: the
/// placement resolves every deferred column below its decode point, so a missing fetch
/// means an earlier rule broke that.
pub(crate) fn ordinal_group_keys(
    agg: &AggregateExec,
    decode: &TantivyDecodeExec,
=======
/// A scalar column that reaches the decode as doc addresses is an error, not a column to
/// skip: placement resolves every scalar deferred column below its decode point, so a
/// missing fetch means an earlier rule broke that.
pub fn liftable_aggregate_columns(
    agg: &AggregateExec,
    decode: &TantivyDecodeExec,
    null_only_hook: Option<&NullOnlyArgHook>,
>>>>>>> b771ec5 (perf: Defer decoding of strings used in counts. (#7796)):scan/src/scan/deferred_aggregate_rule.rs
) -> Result<Vec<usize>> {
    if !matches!(agg.mode(), AggregateMode::Single | AggregateMode::Partial)
        || agg.limit_options().is_some()
    {
        return Ok(Vec::new());
    }

    const GROUP: u8 = 1 << 0;
    const STATE1: u8 = 1 << 1;
    const TOPK_PAYLOAD: u8 = 1 << 2;
    const INELIGIBLE: u8 = 1 << 3;

    let by_col_idx: HashMap<usize, &PhysicalDeferredField> = decode
        .deferred_fields()
        .iter()
        .filter(|f| f.target == DecodeTarget::Column)
        .map(|f| (f.col_idx, f))
        .collect();

    let mut roles = vec![0u8; agg.input().schema().fields().len()];
    let mark_ineligible = |roles: &mut [u8], expr: &Arc<dyn PhysicalExpr>| {
        for col in collect_columns(expr) {
            roles[col.index()] |= INELIGIBLE;
        }
    };
    let mark_col_or_ineligible =
        |roles: &mut [u8], expr: &Arc<dyn PhysicalExpr>, flag: u8| match expr
            .downcast_ref::<Column>()
        {
            Some(col) => roles[col.index()] |= flag,
            None => mark_ineligible(roles, expr),
        };

    for (expr, _) in agg.group_expr().expr() {
        mark_col_or_ineligible(&mut roles, expr, GROUP);
    }
    for filter in agg.filter_expr().iter().flatten() {
        mark_ineligible(&mut roles, filter);
    }

    let mut topk_compare_groups: Vec<Vec<usize>> = Vec::new();
    for aggr in agg.aggr_expr() {
        let exprs = aggr.expressions();
        match classify_liftable_agg_call(
            aggr.fun().name(),
            aggr.is_distinct(),
            &exprs,
            aggr.order_bys(),
            |e| e.downcast_ref::<Literal>().map(Literal::value),
            null_only_hook,
        ) {
            LiftableAggCall::NullOnlyArgs(allowed_null_only) => {
                for (arg_idx, expr) in exprs.iter().enumerate() {
                    if allowed_null_only.contains(&arg_idx) {
                        mark_col_or_ineligible(&mut roles, expr, STATE1);
                    } else {
                        mark_ineligible(&mut roles, expr);
                    }
                }
            }
            LiftableAggCall::TopK { payload_len } => {
                for expr in &exprs[..payload_len] {
                    mark_col_or_ineligible(&mut roles, expr, TOPK_PAYLOAD);
                }
                for expr in &exprs[payload_len..] {
                    mark_ineligible(&mut roles, expr);
                }
                let mut compare_cols = Vec::new();
                for sort in aggr.order_bys() {
                    mark_col_or_ineligible(&mut roles, &sort.expr, STATE1);
                    if let Some(col) = sort.expr.downcast_ref::<Column>() {
                        compare_cols.push(col.index());
                    }
                }
                topk_compare_groups.push(compare_cols);
            }
            LiftableAggCall::Ineligible => {
                for expr in exprs.iter().chain(aggr.order_bys().iter().map(|s| &s.expr)) {
                    mark_ineligible(&mut roles, expr);
                }
            }
        }
    }

    // Lists have no State 1 term ordinals, so they can only stay deferred as
    // `topk_as_agg` payload columns (decoded from State 0 doc addresses above Partial).
    for field in decode.deferred_fields() {
        if field.cardinality == FieldCardinality::List
            && roles[field.col_idx] & (GROUP | STATE1) != 0
        {
            roles[field.col_idx] |= INELIGIBLE;
        }
    }

    // Segmented `FusedTopK` buckets rows by a single scan's segment ordinal, so all deferred
    // ORDER BY columns of a `topk_as_agg` must come from one scan (`heap_rti`).
    for compare_cols in topk_compare_groups {
        let rtis: HashSet<u32> = compare_cols
            .iter()
            .filter(|&&idx| roles[idx] & INELIGIBLE == 0)
            .filter_map(|idx| by_col_idx.get(idx))
            .map(|f| f.heap_rti)
            .collect();
        if rtis.len() > 1 {
            for idx in compare_cols {
                if by_col_idx.contains_key(&idx) {
                    roles[idx] |= INELIGIBLE;
                }
            }
        }
    }

    let mut lifted = Vec::new();
    for (i, field) in decode.deferred_fields().iter().enumerate() {
        let role = roles[field.col_idx];
        if field.target != DecodeTarget::Column
            || role & INELIGIBLE != 0
            || role & (GROUP | STATE1 | TOPK_PAYLOAD) == 0
        {
            continue;
        }
        if field.cardinality == FieldCardinality::Scalar {
            if !resolved_below(decode, field) {
                return internal_err!(
                    "DeferredAggregate: column '{}' reaches the aggregate as doc addresses, nothing below the decode resolves it",
                    field.display_name
                );
            }
            if role & GROUP != 0 && !reduces_enough(decode, field) {
                continue;
            }
        }
        lifted.push(i);
    }
    Ok(lifted)
}

/// The rows the scan of `field`'s relation expects to emit.
///
/// The dictionaries this is weighed against are a whole-index count, so its counterpart has
/// to be one too. The rows reaching the aggregate are not that count: with no distinct count
/// on either join key, DataFusion estimates an equi-join's output as its smaller input, so a
/// join between a search-filtered side and a whole table reads as a handful of rows and every
/// key of the large side reads as "no reduction", however small its dictionary is.
///
/// The same estimate hides a fan-out. A join above the scan can multiply the rows the
/// partial aggregate sees, and a key that reads as one row per term here would reduce well
/// after it, but nothing on the join says by how much.
// TODO(paradedb/paradedb#6341): take the floor at the aggregate's input once join
// statistics can size the fan-out.
fn scanned_rows(decode: &TantivyDecodeExec, field: &PhysicalDeferredField) -> Option<usize> {
    let mut scans = Vec::new();
    collect_scans(decode.children()[0], field.heap_rti, &mut scans);
    scans
        .iter()
        .map(|scan| scan.planner_estimated_rows() as usize)
        .max()
        .filter(|rows| *rows > 0)
}

/// Scanned rows per dictionary term below which the partial aggregate is not worth its own
/// hash pass. The rewrite trades one decode and one string hash per input row for one packed
/// hash per input row plus one decode and one string hash per group, and the terms bound the
/// groups. Near one row per term that is a loss: the groups' decode then walks about as much
/// of the dictionary as the scan's own decode would, with the packed pass on top. The floor
/// comes from the benchmark on a near-unique key, where the rewrite lost at one row per term
/// and paid off from a handful up. It is measured, not derived, so it is a constant and not a
/// setting nobody could size from the outside.
const MIN_ROWS_PER_TERM: usize = 4;

/// Whether the scanned rows outnumber the terms of `field`'s dictionaries by
/// [`MIN_ROWS_PER_TERM`]. A source without an estimate keeps the rewrite.
fn reduces_enough(decode: &TantivyDecodeExec, field: &PhysicalDeferredField) -> bool {
    let Some(rows) = scanned_rows(decode, field) else {
        return true;
    };
    rows >= dictionary_terms(decode, field).saturating_mul(MIN_ROWS_PER_TERM)
}

/// Whether `field` reaches `decode` as a term ordinal: a fetch below resolves it, with only
/// nodes that keep the columns in place between the two, or its own scan resolves it.
fn resolved_below(decode: &TantivyDecodeExec, field: &PhysicalDeferredField) -> bool {
    let input = decode.children()[0];
    let mut node = input;
    loop {
        if let Some(fetch) = node.downcast_ref::<TantivyFetchExec>() {
            if fetch
                .fetch_fields()
                .iter()
                .any(|f| f.canonical == field.canonical && f.col_idx == field.col_idx)
            {
                return true;
            }
            break;
        }
        let children = node.children();
        if children.len() != 1 || !same_columns(node, children[0]) {
            break;
        }
        node = children[0];
    }
    let mut scans = Vec::new();
    collect_scans(input, field.heap_rti, &mut scans);
    !scans.is_empty()
        && scans.iter().all(|scan| {
            scan.deferred_fields()
                .iter()
                .any(|d| d.canonical == field.canonical && d.fetch_at_scan)
        })
}

/// Every scan of the range table entry `field` came from. The index is not enough: a
/// self-join reads one index through two scans, and each one resolves its own columns.
fn collect_scans<'a>(
    node: &'a Arc<dyn ExecutionPlan>,
    heap_rti: u32,
    out: &mut Vec<&'a PgSearchScanPlan>,
) {
    if let Some(scan) = node.downcast_ref::<PgSearchScanPlan>() {
        if scan
            .deferred_fields()
            .iter()
            .any(|d| d.heap_rti == heap_rti)
        {
            out.push(scan);
        }
        return;
    }
    for child in node.children() {
        collect_scans(child, heap_rti, out);
    }
}

<<<<<<< HEAD:pg_search/src/scan/deferred_aggregate_rule.rs
/// Splits `agg` into a partial aggregate on ordinals, the decode of its groups, and the
/// final aggregate on strings. A `Partial` aggregate already has its final above, so it
/// only gets the decode lifted over it.
fn two_phase(agg: &AggregateExec) -> Result<Option<Arc<dyn ExecutionPlan>>> {
=======
/// True if the only reader of input column `idx` is a `pdb_carry_value`, which carries a
/// group-key-dependent column to the output: its packed term passes through, and the
/// decode runs above the aggregate (see `carry_value`).
fn only_carried(agg: &AggregateExec, idx: usize) -> bool {
    let reads =
        |expr: &Arc<dyn PhysicalExpr>| collect_columns(expr).iter().any(|c| c.index() == idx);
    !agg.group_expr().expr().iter().any(|(e, _)| reads(e))
        && !agg.filter_expr().iter().flatten().any(reads)
        && agg
            .aggr_expr()
            .iter()
            .all(|a| a.fun().name() == CARRY_VALUE_NAME || !a.expressions().iter().any(reads))
}

fn rebuild_aggr_for_schema(
    aggr: &Arc<AggregateFunctionExpr>,
    below_schema: &SchemaRef,
    moved_by_col_idx: &HashMap<usize, &PhysicalDeferredField>,
) -> Result<Arc<AggregateFunctionExpr>> {
    let touches_moved = aggr.expressions().iter().any(|e| {
        collect_columns(e)
            .iter()
            .any(|c| moved_by_col_idx.contains_key(&c.index()))
    }) || aggr.order_bys().iter().any(|s| {
        collect_columns(&s.expr)
            .iter()
            .any(|c| moved_by_col_idx.contains_key(&c.index()))
    });
    if !touches_moved {
        return Ok(Arc::clone(aggr));
    }

    let mut builder = AggregateExprBuilder::new(Arc::new(aggr.fun().clone()), aggr.expressions())
        .schema(Arc::clone(below_schema))
        .alias(aggr.name())
        .order_by(aggr.order_bys().to_vec());
    if let Some(display) = aggr.human_display() {
        builder = builder.human_display(display.to_string());
        if let Some(alias) = aggr.human_display_alias() {
            builder = builder.human_display_alias(alias.to_string());
        }
    }
    if aggr.is_distinct() {
        builder = builder.distinct();
    }
    if aggr.ignore_nulls() {
        builder = builder.ignore_nulls();
    }
    if aggr.is_reversed() {
        builder = builder.reversed();
    }
    Ok(Arc::new(builder.build()?))
}

/// Lifts eligible deferred columns above `agg`.
///
/// When any lifted column must be decoded above `Partial` (group keys or `topk_as_agg`
/// payload/ordering fields), `Partial` gets a `TantivyDecodeExec` above it and `Single`
/// splits into `Final -> TantivyDecodeExec -> Partial` (with `Final` running over the
/// original decoded `aggr_expr` and `input_schema`). When lifted columns are only consumed
/// by null-only aggregates (`COUNT` / `pdb_agg(value_count)`), no decode sits above and
/// `Single` stays `Single`.
fn two_phase(
    agg: &AggregateExec,
    null_only_hook: Option<&NullOnlyArgHook>,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
>>>>>>> b771ec5 (perf: Defer decoding of strings used in counts. (#7796)):scan/src/scan/deferred_aggregate_rule.rs
    let Some(decode) = agg.input().downcast_ref::<TantivyDecodeExec>() else {
        // A deferred column reaches an aggregate only through the decode the logical rule
        // anchors directly under it, so an ordinal arriving any other way means an earlier
        // rule moved that decode.
        if agg
            .input()
            .schema()
            .fields()
            .iter()
            .any(|f| is_deferred_field(f))
        {
            return internal_err!(
                "DeferredAggregate: {} reads a deferred column without a decode below it",
                agg.name()
            );
        }
        return Ok(None);
    };
    let lifted = liftable_aggregate_columns(agg, decode, null_only_hook)?;
    if lifted.is_empty() {
        return Ok(None);
    }
    let (moved, kept): (Vec<_>, Vec<_>) = decode
        .deferred_fields()
        .iter()
        .cloned()
        .enumerate()
        .partition(|(i, _)| lifted.contains(i));
    let kept: Vec<PhysicalDeferredField> = kept.into_iter().map(|(_, f)| f).collect();
    let moved: Vec<PhysicalDeferredField> = moved.into_iter().map(|(_, f)| f).collect();
    let moved_by_col_idx: HashMap<usize, &PhysicalDeferredField> =
        moved.iter().map(|f| (f.col_idx, f)).collect();

    let below: Arc<dyn ExecutionPlan> = if kept.is_empty() {
        Arc::clone(decode.children()[0])
    } else {
        Arc::new(decode.with_input_and_fields(Arc::clone(decode.children()[0]), kept)?)
    };
    let below_schema = below.schema();
    let group_by = agg.group_expr();
    let lifted_positions: HashSet<usize> = group_by
        .expr()
        .iter()
        .enumerate()
        .filter(|(_, (expr, _))| {
            expr.downcast_ref::<Column>()
                .is_some_and(|col| moved_by_col_idx.contains_key(&col.index()))
        })
        .map(|(i, _)| i)
        .collect();
    // A grouping set fills a key with a typed NULL for the sets that leave it out. The
    // partial groups on ordinals, so a lifted key's NULL has to be an ordinal NULL as well.
    let null_expr = group_by
        .null_expr()
        .iter()
        .enumerate()
        .map(|(i, (expr, name))| {
            let expr = if lifted_positions.contains(&i) {
                lit(ScalarValue::try_from(&deferred_data_type())?)
            } else {
                Arc::clone(expr)
            };
            Ok((expr, name.clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    let partial_group_by = PhysicalGroupBy::new(
        group_by.expr().to_vec(),
        null_expr,
        group_by.groups().to_vec(),
        group_by.has_grouping_set(),
    );
    let partial_aggr_expr: Vec<Arc<AggregateFunctionExpr>> = agg
        .aggr_expr()
        .iter()
        .map(|aggr| rebuild_aggr_for_schema(aggr, &below_schema, &moved_by_col_idx))
        .collect::<Result<_>>()?;

    // Collect every field in `Partial`'s output that still carries deferred `UInt64`s and
    // needs decoding above `Partial`: group keys first, then `topk_as_agg` state slots.
    let mut lifted_fields = Vec::new();
    let mut push_lifted = |expr: &Arc<dyn PhysicalExpr>, col_idx: usize, target: DecodeTarget| {
        if let Some(col) = expr.downcast_ref::<Column>()
            && let Some(field) = moved_by_col_idx.get(&col.index())
        {
            let mut field = (*field).clone();
            field.col_idx = col_idx;
            field.target = target;
            lifted_fields.push(field);
        }
    };
    for (i, (expr, _)) in partial_group_by.expr().iter().enumerate() {
        push_lifted(expr, i, DecodeTarget::Column);
    }
    let mut state_col_idx = partial_group_by.num_group_exprs();
    for aggr in &partial_aggr_expr {
        let n_state = aggr.state_fields()?.len();
        if aggr.fun().name() == TOPK_AS_AGG_NAME {
            debug_assert_eq!(n_state, 1);
            let exprs = aggr.expressions();
            let payload_len = topk_payload_len(exprs.len()).ok_or_else(|| {
                datafusion::common::DataFusionError::Internal(
                    "DeferredAggregate: malformed topk_as_agg expression".into(),
                )
            })?;
            for (p, expr) in exprs[..payload_len].iter().enumerate() {
                push_lifted(expr, state_col_idx, DecodeTarget::ListStructField(p));
            }
            for (o, sort) in aggr.order_bys().iter().enumerate() {
                push_lifted(
                    &sort.expr,
                    state_col_idx,
                    DecodeTarget::ListStructField(payload_len + o),
                );
            }
        }
        state_col_idx += n_state;
    }

    // Null-only lifts (`COUNT` / `pdb_agg(value_count)`) produce no deferred outputs at all:
    // keep the original aggregate mode (`Single` or `Partial`) with no decode above it.
    if lifted_fields.is_empty() {
        let rewritten = AggregateExec::try_new(
            *agg.mode(),
            partial_group_by,
            partial_aggr_expr,
            agg.filter_expr().to_vec(),
            below,
            below_schema,
        )?;
        if rewritten.schema() != agg.schema() {
            pgrx::debug1!(
                "DeferredAggregate: the null-only schema differs from the aggregate's, keeping the plan"
            );
            return Ok(None);
        }
        return Ok(Some(Arc::new(rewritten)));
    }

    let partial = Arc::new(AggregateExec::try_new(
        AggregateMode::Partial,
        partial_group_by,
        partial_aggr_expr,
        agg.filter_expr().to_vec(),
        below,
        below_schema,
    )?);
    debug_assert_eq!(state_col_idx, partial.schema().fields().len());

    let decoded: Arc<dyn ExecutionPlan> = Arc::new(TantivyDecodeExec::new(
        Arc::clone(&partial) as Arc<dyn ExecutionPlan>,
        lifted_fields,
        decode.ffhelpers().clone(),
    )?);
    if *agg.mode() == AggregateMode::Partial {
        if decoded.schema() != agg.schema() {
            pgrx::debug1!(
                "DeferredAggregate: the partial decoded schema differs from the aggregate's, keeping the plan"
            );
            return Ok(None);
        }
        return Ok(Some(decoded));
    }

    // The stream applies filters only while it reads raw rows; a final aggregate merges
    // states and gets none. `Final` uses the original decoded `aggr_expr` and `input_schema`
    // so `topk_as_agg` merges decoded strings with plain `FusedTopK`.
    let final_agg = AggregateExec::try_new(
        AggregateMode::Final,
        agg.group_expr().as_final(),
        agg.aggr_expr().to_vec(),
        vec![None; agg.aggr_expr().len()],
        decoded,
        agg.input_schema(),
    )?;
    if final_agg.schema() != agg.schema() {
        pgrx::debug1!(
            "DeferredAggregate: the two-phase schema differs from the aggregate's, keeping the plan"
        );
        return Ok(None);
    }
    Ok(Some(Arc::new(final_agg)))
}

/// The number of terms in `field`'s dictionaries across its index's segments, which is the
/// most partial groups the column can produce.
fn dictionary_terms(decode: &TantivyDecodeExec, field: &PhysicalDeferredField) -> usize {
    let Some(ffhelper) = decode.ffhelper(field.canonical.indexrelid) else {
        return 0;
    };
    (0..ffhelper.num_segments())
        .map(
            |segment_ord| match ffhelper.column(segment_ord as u32, field.canonical.ff_index) {
                FFType::Text(column) => column.num_terms(),
                FFType::Bytes(column) => column.num_terms(),
                _ => 0,
            },
        )
        .sum()
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::api::HashMap;
    use crate::index::fast_fields_helper::{CanonicalColumn, FFHelper};
    use crate::query::SearchQueryInput;
    use crate::scan::deferred_encode::{deferred_data_type, deferred_field};
    use crate::scan::late_materialization::DeferredField;
    use arrow_schema::{DataType, Field, Schema};
    use datafusion::functions_aggregate::count::count_udaf;
    use datafusion::functions_aggregate::min_max::min_udaf;
    use datafusion::physical_expr::aggregate::{AggregateExprBuilder, AggregateFunctionExpr};
    use datafusion::physical_expr::expressions::Literal;
    use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
    use datafusion::physical_plan::union::UnionExec;
    use pgrx::prelude::*;

    const INDEXRELID: u32 = 42;

    fn canonical() -> CanonicalColumn {
        CanonicalColumn {
            indexrelid: INDEXRELID,
            ff_index: 1,
        }
    }

    /// A scan of range table entry `heap_rti` with a deferred `category`, resolved to term
    /// ordinals by the scan itself when `fetch_at_scan`.
    fn scan(heap_rti: u32, fetch_at_scan: bool) -> Arc<dyn ExecutionPlan> {
        scan_of(heap_rti, fetch_at_scan, FieldCardinality::Scalar)
    }

    fn scan_of(
        heap_rti: u32,
        fetch_at_scan: bool,
        cardinality: FieldCardinality,
    ) -> Arc<dyn ExecutionPlan> {
        Arc::new(PgSearchScanPlan::new(
            None,
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, true),
                deferred_field("category"),
            ])),
            SearchQueryInput::All,
            vec![DeferredField {
                name: "category".into(),
                is_bytes: false,
                cardinality,
                canonical: canonical(),
                heap_rti,
                rebuild: None,
                fetch_at_scan,
            }],
            Some(Arc::new(FFHelper::empty())),
            INDEXRELID,
            None,
            1,
            None,
            None,
        ))
    }

    /// A decode of the `category` that came from range table entry `heap_rti`.
    fn decode_over(input: Arc<dyn ExecutionPlan>, heap_rti: u32) -> Arc<dyn ExecutionPlan> {
        decode_of(input, heap_rti, FieldCardinality::Scalar)
    }

    fn decode_of(
        input: Arc<dyn ExecutionPlan>,
        heap_rti: u32,
        cardinality: FieldCardinality,
    ) -> Arc<dyn ExecutionPlan> {
        let mut ffhelpers = HashMap::default();
        ffhelpers.insert(INDEXRELID, Arc::new(FFHelper::empty()));
        Arc::new(
            TantivyDecodeExec::new(
                input,
                vec![PhysicalDeferredField {
                    col_idx: 1,
                    target: DecodeTarget::Column,
                    display_name: "category".into(),
                    is_bytes: false,
                    cardinality,
                    canonical: canonical(),
                    heap_rti,
                    rebuild: None,
                }],
                ffhelpers,
            )
            .unwrap(),
        )
    }

    fn decode_over_scan() -> Arc<dyn ExecutionPlan> {
        decode_over(scan(1, true), 1)
    }

    fn count_star(input: &Arc<dyn ExecutionPlan>) -> Arc<AggregateFunctionExpr> {
        AggregateExprBuilder::new(count_udaf(), vec![lit(1i64)])
            .schema(input.schema())
            .alias("agg_0")
            .build()
            .map(Arc::new)
            .unwrap()
    }

    fn group_by_category(
        input: Arc<dyn ExecutionPlan>,
        aggr: Vec<Arc<AggregateFunctionExpr>>,
    ) -> Arc<dyn ExecutionPlan> {
        let filters = vec![None; aggr.len()];
        let schema = input.schema();
        Arc::new(
            AggregateExec::try_new(
                AggregateMode::Single,
                PhysicalGroupBy::new_single(vec![(
                    Arc::new(Column::new("category", 1)),
                    "category".into(),
                )]),
                aggr,
                filters,
                input,
                schema,
            )
            .unwrap(),
        )
    }

    #[pg_test]
    fn a_group_key_is_aggregated_on_ordinals_and_decoded_per_group() {
        let decode = decode_over_scan();
        let aggr = vec![count_star(&decode)];
        let single = group_by_category(decode, aggr);

        let rewritten = rewrite(Arc::clone(&single), None).unwrap();

        let final_agg = rewritten
            .downcast_ref::<AggregateExec>()
            .expect("a final aggregate on top");
        assert_eq!(*final_agg.mode(), AggregateMode::Final);
        assert_eq!(rewritten.schema(), single.schema());
        let decode = final_agg.input();
        assert!(
            decode.is::<TantivyDecodeExec>(),
            "the decode sits under the final"
        );
        assert_eq!(decode.schema().field(0).data_type(), &DataType::Utf8View);
        let partial = decode.children()[0]
            .downcast_ref::<AggregateExec>()
            .expect("a partial aggregate under the decode");
        assert_eq!(*partial.mode(), AggregateMode::Partial);
        assert_eq!(partial.schema().field(0).data_type(), &deferred_data_type());
        assert!(
            partial.input().is::<PgSearchScanPlan>(),
            "the scan feeds the partial aggregate its ordinals"
        );
    }

    /// A grouping set's NULL literal is typed. The partial groups on ordinals, so the literal
    /// it carries for the sets without the key must be an ordinal NULL, and the grouping id
    /// keeps its place after the keys.
    #[pg_test]
    fn a_grouping_set_key_is_grouped_on_ordinals_with_an_ordinal_null() {
        let decode = decode_over_scan();
        let aggr = vec![count_star(&decode)];
        let sets = PhysicalGroupBy::new(
            vec![(Arc::new(Column::new("category", 1)), "category".into())],
            vec![(lit(ScalarValue::Utf8View(None)), "category".into())],
            vec![vec![true], vec![false]],
            true,
        );
        let schema = decode.schema();
        let partial = Arc::new(
            AggregateExec::try_new(
                AggregateMode::Partial,
                sets,
                aggr,
                vec![None],
                decode,
                schema,
            )
            .unwrap(),
        ) as Arc<dyn ExecutionPlan>;

        let rewritten = rewrite(Arc::clone(&partial), None).unwrap();

        assert!(
            rewritten.is::<TantivyDecodeExec>(),
            "the decode is lifted over the partial"
        );
        assert_eq!(rewritten.schema(), partial.schema());
        let ordinal_partial = rewritten.children()[0]
            .downcast_ref::<AggregateExec>()
            .expect("a partial aggregate under the decode");
        let (null_literal, _) = &ordinal_partial.group_expr().null_expr()[0];
        let null_literal = null_literal
            .downcast_ref::<Literal>()
            .expect("the set's NULL stays a literal");
        assert_eq!(null_literal.value().data_type(), deferred_data_type());
        assert_eq!(
            ordinal_partial.schema().field(0).data_type(),
            &deferred_data_type()
        );
        assert_eq!(ordinal_partial.schema().field(1).name(), "__grouping_id");
    }

    /// Two scans of one index under a union: the key of the range table entry whose scan
    /// resolves it is lifted, and the key of the other one is a planning error. Keyed on the
    /// index, the second scan would hide the first.
    #[pg_test]
    fn keys_are_resolved_per_range_table_entry_not_per_index() {
        let union = UnionExec::try_new(vec![scan(1, true), scan(2, false)]).unwrap();

        let resolved = decode_over(Arc::clone(&union), 1);
        let single = group_by_category(Arc::clone(&resolved), vec![count_star(&resolved)]);
        let rewritten = rewrite(single, None).unwrap();
        assert!(
            rewritten
                .downcast_ref::<AggregateExec>()
                .is_some_and(|agg| *agg.mode() == AggregateMode::Final),
            "the resolved entry's key is grouped on ordinals"
        );

        let unresolved = decode_over(union, 2);
        let single = group_by_category(Arc::clone(&unresolved), vec![count_star(&unresolved)]);
        let err = rewrite(single, None).expect_err("an unresolved key is a planning error");
        assert!(err.to_string().contains("doc addresses"), "{err}");
    }

    /// An ordinal that reaches an aggregate through anything but its decode means an earlier
    /// rule moved that decode, so the rule fails instead of grouping on nothing.
    #[pg_test]
    fn an_ordinal_reaching_an_aggregate_without_its_decode_is_a_planning_error() {
        let input: Arc<dyn ExecutionPlan> = Arc::new(CoalescePartitionsExec::new(scan(1, true)));
        let single = group_by_category(Arc::clone(&input), vec![count_star(&input)]);
        let err = rewrite(single, None).expect_err("an undecoded ordinal is a planning error");
        assert!(err.to_string().contains("without a decode"), "{err}");
    }

    /// A list holds many terms per row and has no ordinal to group on, so nothing below its
    /// decode resolves one. The rule groups it on its value instead of failing the plan.
    #[pg_test]
    fn a_list_key_is_grouped_on_its_value() {
        let decode = decode_of(
            scan_of(1, false, FieldCardinality::List),
            1,
            FieldCardinality::List,
        );
        let single = group_by_category(Arc::clone(&decode), vec![count_star(&decode)]);

        let rewritten = rewrite(Arc::clone(&single), None).unwrap();

        assert!(Arc::ptr_eq(&rewritten, &single), "the plan is left alone");
    }

    #[pg_test]
    fn a_key_the_aggregate_also_reads_stays_decoded_below() {
        let decode = decode_over_scan();
        let min_category =
            AggregateExprBuilder::new(min_udaf(), vec![Arc::new(Column::new("category", 1))])
                .schema(decode.schema())
                .alias("agg_0")
                .build()
                .map(Arc::new)
                .unwrap();
        let single = group_by_category(decode, vec![min_category]);

        let rewritten = rewrite(Arc::clone(&single), None).unwrap();

        assert!(Arc::ptr_eq(&rewritten, &single), "the plan is left alone");
    }
}
