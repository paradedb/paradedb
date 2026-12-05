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

use std::collections::HashSet;
use std::fmt::{self, Debug};
use std::sync::Arc;

use crate::index::fast_fields_helper::{CanonicalColumn, FFHelper, FieldCardinality};
use crate::postgres::customscan::datafusion::carry_value::CARRY_VALUE_NAME;
use crate::postgres::customscan::datafusion::topk_agg::{
    TOPK_AS_AGG_NAME, topk_ctid_positions_from_scalar, topk_k_is_bounded, topk_payload_len,
};
use crate::scan::deferred_lookup::{DecodeTarget, PhysicalDeferredField, decoded_data_type};
use crate::scan::execution_plan::PgSearchScanPlan;
use crate::scan::table_provider::pg_search_provider_from_scan;
use crate::scan::tantivy_decode_exec::TantivyDecodeExec;
use crate::scan::tantivy_fetch_exec::TantivyFetchExec;

use async_trait::async_trait;
use datafusion::catalog::Session;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{Column, DFSchemaRef, DataFusionError, Result};
use datafusion::logical_expr::{
    Aggregate, Expr, Extension, LogicalPlan, UserDefinedLogicalNodeCore,
};
use datafusion::optimizer::{OptimizerConfig, OptimizerRule};
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_planner::{ExtensionPlanner, PhysicalPlanner};

/// Logical-plan counterpart of `NullOnlyArgHook`: identifies argument indices of custom
/// UDAFs that only inspect Arrow NULLity.
pub type LogicalNullOnlyArgHook =
    Arc<dyn Fn(&datafusion::logical_expr::expr::AggregateFunction) -> Vec<usize> + Send + Sync>;

/// `LateMaterializationRule` is a logical optimizer rule that delays the decoding of
/// string/bytes dictionaries (from Tantivy's fast fields) for as long as logically possible.
///
/// **Strategy:**
/// 1. We traverse the `LogicalPlan` bottom-up using `transform_up`.
/// 2. At the base, we intercept any `TableScan` originating from a `PgSearchTableProvider`
///    that has actively deferred columns and flip the provider's declared schema from
///    `Utf8View` (which the SQL planner needs) to the packed `UInt64` of a deferred column
///    (which reflects the true physical layout, see `deferred_encode`).
/// 3. As we bubble up through the plan, we evaluate each node via `should_anchor`.
///    If a node (like `Projection` or a `HashJoin` not joining on the deferred column)
///    merely passes the column through without evaluating it, we let the deferred schema
///    bubble through the node transparently (via `recompute_schema`).
///    If a node (like `Sort`, `Filter`, or `Aggregate`) natively evaluates the deferred column,
///    we *anchor* a `LateMaterializeNode` directly underneath it.
/// 4. If a deferred column successfully bubbles all the way to the root of the plan, we wrap
///    the final result in a `LateMaterializeNode` to ensure the client receives the standard
///    materialized strings.
#[derive(Clone, Default)]
pub struct LateMaterializationRule {
    null_only_hook: Option<LogicalNullOnlyArgHook>,
}

impl Debug for LateMaterializationRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LateMaterializationRule")
            .finish_non_exhaustive()
    }
}

impl LateMaterializationRule {
    pub fn new(null_only_hook: Option<LogicalNullOnlyArgHook>) -> Self {
        Self { null_only_hook }
    }
}

/// Traverses down from the given node to find the underlying `PgSearchTableProvider`
/// to extract the list of deferred fields that must be materialized.
fn get_deferred_fields(plan: &LogicalPlan) -> Vec<DeferredField> {
    let mut fields = Vec::new();
    let _ = plan.apply(|node| {
        if let LogicalPlan::TableScan(scan) = node
            && let Some(p) = pg_search_provider_from_scan(scan)
        {
            fields.extend(p.deferred_fields());
        }
        Ok(TreeNodeRecursion::Continue)
    });
    fields
}

/// The scan column a plan column comes from. Two tables can share a column name, and a
/// plain `UInt64` column (an `oid`, say) can share one with a deferred string column, so
/// the index tells their fields apart; a self-join's two scans share both.
#[derive(Debug, Clone, PartialEq)]
pub struct BaseColumn {
    pub indexrelid: u32,
    pub name: String,
}

impl BaseColumn {
    fn is(&self, field: &DeferredField) -> bool {
        field.canonical.indexrelid == self.indexrelid && field.name == self.name
    }
}

/// Traces a column backward through a logical plan down to the originating `TableScan`.
///
/// This is necessary because DataFusion does not natively preserve custom metadata (like our
/// `DeferredField` info) alongside a logical `Column` as it is transformed by the query plan.
/// When a query contains aliases (e.g., `SELECT description AS desc`), `Projection`s, or `Join`s
/// with fully qualified names (e.g., `p.description`), the output `Column`'s name and relation
/// often change, breaking naive string matching against the base table's column name.
///
/// Instead of relying on brittle string suffix matching (`ends_with`) or unsafe positional
/// indices, this function explicitly recursively traces the `Column`'s lineage back down the
/// plan tree to find its exact root column at the `TableScan` level, allowing robust exact matching.
pub fn trace_column(plan: &LogicalPlan, col: &Column) -> Option<BaseColumn> {
    match plan {
        LogicalPlan::TableScan(scan) => {
            if scan.projected_schema.has_column(col) {
                // If the column exists in this table scan's projected schema, we have found the base!
                let (_qualifier, field) = scan
                    .projected_schema
                    .qualified_field_from_column(col)
                    .ok()?;
                let provider = pg_search_provider_from_scan(scan)?;
                Some(BaseColumn {
                    indexrelid: provider.scan_info.indexrelid.to_u32(),
                    name: field.name().clone(),
                })
            } else {
                None
            }
        }
        LogicalPlan::Projection(proj) => {
            let idx = proj.schema.index_of_column(col).ok()?;
            let expr = &proj.expr[idx];
            let unaliased = match expr {
                Expr::Alias(alias) => alias.expr.as_ref(),
                e => e,
            };
            if let Expr::Column(c) = unaliased {
                trace_column(proj.input.as_ref(), c)
            } else {
                None
            }
        }
        LogicalPlan::Filter(filter) => trace_column(filter.input.as_ref(), col),
        LogicalPlan::Sort(sort) => trace_column(sort.input.as_ref(), col),
        LogicalPlan::Limit(limit) => trace_column(limit.input.as_ref(), col),
        LogicalPlan::Window(window) => {
            if let Ok(idx) = window.schema.index_of_column(col) {
                let input_schema = window.input.schema();
                if idx < input_schema.fields().len() {
                    let (q, f) = input_schema.qualified_field(idx);
                    trace_column(window.input.as_ref(), &Column::new(q.cloned(), f.name()))
                } else {
                    None
                }
            } else {
                None
            }
        }
        LogicalPlan::Aggregate(agg) => {
            let keys = group_keys(agg);
            if let Ok(idx) = agg.schema.index_of_column(col) {
                if idx < keys.len() {
                    if let Expr::Column(c) = unalias(keys[idx]) {
                        trace_column(agg.input.as_ref(), c)
                    } else {
                        None
                    }
                } else {
                    agg.aggr_expr
                        .get(idx - keys.len())
                        .and_then(carried_column)
                        .and_then(|c| trace_column(agg.input.as_ref(), c))
                }
            } else {
                None
            }
        }
        LogicalPlan::Join(join) => {
            if join.left.schema().has_column(col) {
                trace_column(join.left.as_ref(), col)
            } else if join.right.schema().has_column(col) {
                trace_column(join.right.as_ref(), col)
            } else {
                None
            }
        }
        LogicalPlan::SubqueryAlias(alias) => {
            if let Ok(idx) = alias.schema.index_of_column(col) {
                let (q, f) = alias.input.schema().qualified_field(idx);
                trace_column(alias.input.as_ref(), &Column::new(q.cloned(), f.name()))
            } else {
                None
            }
        }
        LogicalPlan::Extension(ext) => {
            if ext.node.inputs().len() == 1 {
                trace_column(ext.node.inputs()[0], col)
            } else {
                None
            }
        }
        LogicalPlan::Union(union_plan) => {
            if let Ok(idx) = union_plan.schema.index_of_column(col) {
                let (q, f) = union_plan.inputs[0].schema().qualified_field(idx);
                trace_column(
                    union_plan.inputs[0].as_ref(),
                    &Column::new(q.cloned(), f.name()),
                )
            } else {
                None
            }
        }
        _ => {
            let inputs = plan.inputs();
            if inputs.len() == 1 {
                if let Ok(idx) = plan.schema().index_of_column(col) {
                    let input_schema = inputs[0].schema();
                    if idx < input_schema.fields().len() {
                        let (q, f) = input_schema.qualified_field(idx);
                        trace_column(inputs[0], &Column::new(q.cloned(), f.name()))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        }
    }
}

/// The deferred field a plan column carries, if it is one. A deferred column is a
/// `UInt64` whose lineage ends at a deferred field of its scan. The match is by index and
/// name, and entries are consumed from `pool` one by one, so a self-join's two identical
/// entries each claim their own column.
fn take_deferred_field(
    plan: &LogicalPlan,
    qualifier: Option<&datafusion::common::TableReference>,
    field: &arrow_schema::Field,
    pool: &mut Vec<DeferredField>,
) -> Option<DeferredField> {
    if field.data_type() != &arrow_schema::DataType::UInt64 {
        return None;
    }
    let col = datafusion::common::Column::from((qualifier, field));
    let base_col = trace_column(plan, &col)?;
    let pos = pool.iter().position(|d| base_col.is(d))?;
    Some(pool.remove(pos))
}

fn materialized_field(
    field: &arrow_schema::Field,
    deferred: &DeferredField,
) -> arrow_schema::Field {
    arrow_schema::Field::new(
        field.name(),
        decoded_data_type(deferred.is_bytes, deferred.cardinality),
        field.is_nullable(),
    )
}

/// Helper function to check if the given plan outputs deferred columns. If it does, it
/// returns the actively tracked deferred fields mapped accurately to the plan's current
/// output schema (accounting for relation aliases), and that schema with each of them
/// materialized.
fn get_deferred_info(
    plan: &LogicalPlan,
) -> Option<(Vec<DeferredField>, datafusion::common::DFSchemaRef)> {
    let schema = plan.schema();
    if !schema
        .fields()
        .iter()
        .any(|f| f.data_type() == &arrow_schema::DataType::UInt64)
    {
        return None;
    }

    let mut all_deferred = get_deferred_fields(plan);
    if all_deferred.is_empty() {
        return None;
    }
    let mut active_deferred = Vec::new();
    let mut new_fields = Vec::new();

    for (qualifier, field) in schema.iter() {
        match take_deferred_field(plan, qualifier, field, &mut all_deferred) {
            Some(d) => {
                new_fields.push((qualifier.cloned(), Arc::new(materialized_field(field, &d))));
                active_deferred.push(d);
            }
            None => new_fields.push((qualifier.cloned(), field.clone())),
        }
    }
    if active_deferred.is_empty() {
        return None;
    }

    let new_schema = Arc::new(
        datafusion::common::DFSchema::new_with_metadata(new_fields, schema.metadata().clone())
            .unwrap(),
    );

    Some((active_deferred, new_schema))
}

/// Helper function to extract all column references used by the expressions inside a node.
fn get_column_refs(node: &LogicalPlan) -> HashSet<Column> {
    let mut cols = HashSet::new();
    let exprs = node.expressions();
    for expr in &exprs {
        expr.add_column_refs(&mut cols);
    }
    cols.into_iter().cloned().collect()
}

/// Determines whether a `LateMaterializeNode` must be anchored *below* the given logical plan node.
/// If `true`, the deferred columns will be materialized into standard strings before this node executes.
/// If `false`, the deferred schema will bubble straight through it.
fn should_anchor(node: &LogicalPlan, deferred_fields: &[DeferredField]) -> bool {
    let refs = get_column_refs(node);

    let references_deferred = refs.iter().any(|c| {
        if let Some(base_col) = trace_column(node, c) {
            deferred_fields.iter().any(|df| base_col.is(df))
        } else {
            false
        }
    });

    match node {
        LogicalPlan::Filter(_) => references_deferred,
        LogicalPlan::Projection(proj) => {
            // Only anchor if the projection does something other than pass through or alias the deferred column.
            // If it's just a Column or Alias(Column), the deferred column can safely pass through.
            let mut anchors_deferred = false;
            for expr in &proj.expr {
                let mut cols = HashSet::new();
                expr.add_column_refs(&mut cols);
                // Traced through the input, not through this node. A projection's own
                // schema holds what it produces, so an input column an expression consumes
                // and does not re-emit is absent from it and would trace to nothing.
                let uses_deferred = cols.iter().any(|c| {
                    if let Some(base_col) = trace_column(proj.input.as_ref(), c) {
                        deferred_fields.iter().any(|df| base_col.is(df))
                    } else {
                        false
                    }
                });

                if uses_deferred {
                    // Check if it's a simple pass-through or alias
                    let is_simple = match expr {
                        datafusion::logical_expr::Expr::Column(_) => true,
                        datafusion::logical_expr::Expr::Alias(alias) => {
                            matches!(
                                alias.expr.as_ref(),
                                datafusion::logical_expr::Expr::Column(_)
                            )
                        }
                        _ => false,
                    };

                    if !is_simple {
                        anchors_deferred = true;
                        break;
                    }
                }
            }
            anchors_deferred
        }
        LogicalPlan::Sort(_) => {
            // A Sort node requires the actual, materialized values to perform comparisons.
            // If the Sort orders by a deferred column, we must anchor the materialization
            // immediately below it.
            references_deferred
        }
        LogicalPlan::Aggregate(agg) => {
            // An aggregate that only carries a deferred column to its output, as the
            // value of a column its group keys decide, lets it pass through deferred:
            // the decode then runs above the aggregate, once per surviving group.
            let mut cols = HashSet::new();
            for expr in &agg.group_expr {
                expr.add_column_refs(&mut cols);
            }
            for expr in agg.aggr_expr.iter().filter(|e| carried_column(e).is_none()) {
                expr.add_column_refs(&mut cols);
            }
            cols.iter().any(|c| {
                trace_column(agg.input.as_ref(), c)
                    .is_some_and(|base| deferred_fields.iter().any(|df| base.is(df)))
            })
        }
        LogicalPlan::Window(_) => true,
        LogicalPlan::Join(join) => {
            let mut join_refs = HashSet::new();
            for (l, r) in &join.on {
                l.add_column_refs(&mut join_refs);
                r.add_column_refs(&mut join_refs);
            }
            if let Some(filter) = &join.filter {
                filter.add_column_refs(&mut join_refs);
            }
            let join_cols: HashSet<Column> = join_refs.into_iter().cloned().collect();
            join_cols.iter().any(|c| {
                if let Some(base_col) = trace_column(node, c) {
                    deferred_fields.iter().any(|df| base_col.is(df))
                } else {
                    false
                }
            })
        }
        LogicalPlan::TableScan(_)
        | LogicalPlan::EmptyRelation(_)
        | LogicalPlan::Extension(_)
        | LogicalPlan::Limit(_)
        | LogicalPlan::SubqueryAlias(_) => false,
        _ => true,
    }
}

/// True if `node` can drop rows (filter, join, distinct, limit, or top-N sort),
/// so materializing a scan's output above it may touch fewer rows than below.
pub fn is_reduction_node(node: &LogicalPlan) -> bool {
    match node {
        LogicalPlan::Filter(_)
        | LogicalPlan::Join(_)
        | LogicalPlan::Limit(_)
        | LogicalPlan::Distinct(_) => true,
        LogicalPlan::Sort(sort) => sort.fetch.is_some(),
        _ => false,
    }
}

/// Walks the ancestor chain from nearest to farthest and reports whether a
/// reduction node appears before the first ancestor that `is_stop` (a barrier
/// for deferred visibility, an anchor for a deferred field), or before the root
/// when nothing stops it. That intervening reduction is what makes deferring the
/// scan's output past it worthwhile.
pub fn has_reduction_before_stop(
    ancestors: &[&LogicalPlan],
    is_stop: impl Fn(&LogicalPlan) -> bool,
) -> bool {
    let mut has_reduction = false;
    for ancestor in ancestors.iter().rev() {
        if is_stop(ancestor) {
            break;
        }
        if is_reduction_node(ancestor) {
            has_reduction = true;
        }
    }
    has_reduction
}

fn expr_references_df(plan: &LogicalPlan, expr: &Expr, df: &DeferredField) -> bool {
    let mut cols = HashSet::new();
    expr.add_column_refs(&mut cols);
    cols.iter()
        .any(|c| trace_column(plan, c).is_some_and(|base| base.is(df)))
}

fn is_plain_df_col(plan: &LogicalPlan, expr: &Expr, df: &DeferredField) -> bool {
    match unalias(expr) {
        Expr::Column(c) => trace_column(plan, c).is_some_and(|base| base.is(df)),
        _ => false,
    }
}

/// True if the first ancestor that anchors `df` is an aggregate that `DeferredAggregateRule`
/// can lift `df` past (plain group key, non-distinct `COUNT(col)` / `null_only_hook` arg,
/// or bounded `topk_as_agg` payload/comparison column). That reduces or eliminates the
/// decode on its own even without a filter or join below it.
fn reduced_at_anchor(
    ancestors: &[&LogicalPlan],
    is_stop: impl Fn(&LogicalPlan) -> bool,
    df: &DeferredField,
    null_only_hook: Option<&LogicalNullOnlyArgHook>,
) -> bool {
    let Some(LogicalPlan::Aggregate(agg)) = ancestors.iter().rev().find(|a| is_stop(a)) else {
        return false;
    };
    let input = agg.input.as_ref();
    let mut eligible_use = false;
    let mut needs_scalar = false;

    for expr in group_keys(agg) {
        if is_plain_df_col(input, expr, df) {
            eligible_use = true;
            needs_scalar = true;
        } else if expr_references_df(input, expr, df) {
            return false;
        }
    }

    for expr in &agg.aggr_expr {
        if !expr_references_df(input, expr, df) {
            continue;
        }
        let Expr::AggregateFunction(func) = unalias(expr) else {
            return false;
        };
        if func
            .params
            .filter
            .as_ref()
            .is_some_and(|f| expr_references_df(input, f, df))
        {
            return false;
        }
        match func.func.name() {
            CARRY_VALUE_NAME => return false,
            "count" => {
                if !func.params.distinct
                    && func.params.order_by.is_empty()
                    && func.params.args.len() == 1
                    && is_plain_df_col(input, &func.params.args[0], df)
                {
                    eligible_use = true;
                    needs_scalar = true;
                } else {
                    return false;
                }
            }
            TOPK_AS_AGG_NAME => {
                let args = &func.params.args;
                let Some(n) = topk_payload_len(args.len()) else {
                    return false;
                };
                let Expr::Literal(k_scalar, _) = &args[n] else {
                    return false;
                };
                if !topk_k_is_bounded(k_scalar) {
                    return false;
                }
                let ctids = if func.params.distinct {
                    let Expr::Literal(ctid_scalar, _) = &args[n + 1] else {
                        return false;
                    };
                    let Some(ctids) = topk_ctid_positions_from_scalar(ctid_scalar, n) else {
                        return false;
                    };
                    ctids
                } else {
                    Vec::new()
                };
                for (p, arg) in args[..n].iter().enumerate() {
                    if is_plain_df_col(input, arg, df) {
                        eligible_use = true;
                        if func.params.distinct && !ctids.contains(&p) {
                            needs_scalar = true;
                        }
                    } else if expr_references_df(input, arg, df) {
                        return false;
                    }
                }
                for sort in &func.params.order_by {
                    if is_plain_df_col(input, &sort.expr, df) {
                        eligible_use = true;
                        needs_scalar = true;
                    } else if expr_references_df(input, &sort.expr, df) {
                        return false;
                    }
                }
            }
            _ => {
                let allowed_args = null_only_hook.map(|hook| hook(func)).unwrap_or_default();
                if allowed_args.is_empty()
                    || func.params.distinct
                    || !func.params.order_by.is_empty()
                {
                    return false;
                }
                for (arg_idx, arg) in func.params.args.iter().enumerate() {
                    if allowed_args.contains(&arg_idx) && is_plain_df_col(input, arg, df) {
                        eligible_use = true;
                        needs_scalar = true;
                    } else if expr_references_df(input, arg, df) {
                        return false;
                    }
                }
            }
        }
    }

    eligible_use && !(needs_scalar && df.cardinality == FieldCardinality::List)
}

/// The group keys in output order. A grouping set is one expression that stands for
/// several keys, and the aggregate lays those out in the set's distinct order.
fn group_keys(agg: &Aggregate) -> Vec<&Expr> {
    agg.group_expr
        .iter()
        .flat_map(|expr| match expr {
            Expr::GroupingSet(set) => set.distinct_expr(),
            expr => vec![expr],
        })
        .collect()
}

/// The column that an aggregate output only carries to the output: the argument of a
/// `pdb_carry_value`, which the Aggregate Scan emits for a column its group keys decide.
/// Every row of a group holds the same value, so the packed deferred term of any of them
/// stands for it and the column can be decoded after the aggregate.
fn carried_column(expr: &Expr) -> Option<&Column> {
    let Expr::AggregateFunction(func) = unalias(expr) else {
        return None;
    };
    if func.func.name() != CARRY_VALUE_NAME || func.params.args.len() != 1 {
        return None;
    }
    match &func.params.args[0] {
        Expr::Column(c) => Some(c),
        _ => None,
    }
}

fn unalias(expr: &Expr) -> &Expr {
    match expr {
        Expr::Alias(alias) => alias.expr.as_ref(),
        expr => expr,
    }
}

/// Recursively traverses `plan` tracking the ancestor chain down to each `TableScan`.
/// For each deferred field of a `TableScan`, checks if there is either an intermediate
/// reduction node (`Filter`, `Join`, `Limit`, etc.) before its anchor, or an anchoring
/// aggregate that `DeferredAggregateRule` can lift the field past (`reduced_at_anchor`).
fn collect_beneficial_deferred_fields_inner<'a>(
    node: &'a LogicalPlan,
    ancestors: &mut Vec<&'a LogicalPlan>,
    beneficial: &mut HashSet<CanonicalColumn>,
    null_only_hook: Option<&LogicalNullOnlyArgHook>,
) {
    if let LogicalPlan::TableScan(scan) = node {
        if let Some(provider) = pg_search_provider_from_scan(scan) {
            for df in provider.deferred_fields() {
                if !scan
                    .projected_schema
                    .fields()
                    .iter()
                    .any(|f| f.name() == &df.name)
                {
                    continue;
                }
                let anchors =
                    |ancestor: &LogicalPlan| should_anchor(ancestor, std::slice::from_ref(&df));
                if has_reduction_before_stop(ancestors, anchors)
                    || reduced_at_anchor(ancestors, anchors, &df, null_only_hook)
                {
                    beneficial.insert(df.canonical);
                }
            }
        }
        return;
    }

    ancestors.push(node);
    for child in node.inputs() {
        collect_beneficial_deferred_fields_inner(child, ancestors, beneficial, null_only_hook);
    }
    ancestors.pop();
}

/// Collects the set of `CanonicalColumn`s for deferred fields that actually benefit from
/// late materialization (an intervening reduction node, or an anchoring aggregate that
/// `DeferredAggregateRule` can lift the column past).
fn collect_beneficial_deferred_fields(
    plan: &LogicalPlan,
    null_only_hook: Option<&LogicalNullOnlyArgHook>,
) -> HashSet<CanonicalColumn> {
    let mut beneficial = HashSet::new();
    let mut ancestors = Vec::new();
    collect_beneficial_deferred_fields_inner(plan, &mut ancestors, &mut beneficial, null_only_hook);
    beneficial
}

impl OptimizerRule for LateMaterializationRule {
    fn name(&self) -> &str {
        "LateMaterialization"
    }

    fn rewrite(
        &self,
        plan: LogicalPlan,
        _config: &dyn OptimizerConfig,
    ) -> Result<Transformed<LogicalPlan>> {
        let beneficial_fields =
            collect_beneficial_deferred_fields(&plan, self.null_only_hook.as_ref());
        if beneficial_fields.is_empty() {
            return Ok(Transformed::no(plan));
        }

        let transformed_plan = plan.transform_up(|node| {
            if let LogicalPlan::TableScan(scan) = &node {
                if let Some(provider) = pg_search_provider_from_scan(scan) {
                    let has_beneficial_deferred = provider
                        .deferred_fields()
                        .iter()
                        .any(|df| beneficial_fields.contains(&df.canonical));

                    if has_beneficial_deferred {
                        // Tell the provider to flip its schema output from Utf8View to the
                        // deferred columns.
                        provider.enable_late_materialization_schema();

                        // Now the provider natively outputs the deferred schema!
                        // We must reconstruct the TableScan's projected schema to reflect this new reality.
                        let mut new_scan = scan.clone();
                        let projected_indices: Result<Vec<usize>, _> = scan
                            .projected_schema
                            .fields()
                            .iter()
                            .map(|f| scan.source.schema().index_of(f.name()))
                            .collect();
                        let projected_indices = projected_indices?;

                        let projected_arrow_schema =
                            new_scan.source.schema().project(&projected_indices)?;
                        // The provider holds one schema for the relation, but a plan can
                        // read it through more than one scan. Each has to be rebuilt, not
                        // just whichever flips the provider first, or the ones left behind
                        // promise a string the scan does not emit. The comparison also
                        // stops the rule from rewriting the same node on every pass.
                        if projected_arrow_schema.fields() == scan.projected_schema.fields() {
                            return Ok(Transformed::no(node));
                        }
                        let mut new_qualified_fields = Vec::new();
                        for (i, field) in projected_arrow_schema.fields().iter().enumerate() {
                            let (qualifier, _) = scan.projected_schema.qualified_field(i);
                            new_qualified_fields.push((qualifier.cloned(), field.clone()));
                        }

                        new_scan.projection = Some(projected_indices);
                        new_scan.projected_schema =
                            Arc::new(datafusion::common::DFSchema::new_with_metadata(
                                new_qualified_fields,
                                scan.projected_schema.metadata().clone(),
                            )?);

                        return Ok(Transformed::yes(LogicalPlan::TableScan(new_scan)));
                    }
                }
                return Ok(Transformed::no(node));
            }

            let mut needs_anchor = false;
            let mut new_inputs = Vec::new();

            for input in node.inputs() {
                let input_plan = input.clone();
                if let Some((deferred_fields, output_schema)) = get_deferred_info(&input_plan) {
                    if should_anchor(&node, &deferred_fields) {
                        let extension_node = LogicalPlan::Extension(Extension {
                            node: Arc::new(LateMaterializeNode {
                                input: input_plan,
                                output_schema,
                                deferred_fields,
                            }),
                        });
                        new_inputs.push(extension_node);
                        needs_anchor = true;
                    } else {
                        new_inputs.push(input_plan);
                    }
                } else {
                    new_inputs.push(input_plan);
                }
            }

            if needs_anchor {
                let new_node = node.with_new_exprs(node.expressions(), new_inputs)?;
                Ok(Transformed::yes(new_node))
            } else {
                let has_deferred_child = new_inputs.iter().any(|i| get_deferred_info(i).is_some());
                if has_deferred_child {
                    // A deferred column bubbled into us. We MUST recompute our schema to reflect it.
                    // DataFusion's `transform_up` uses `map_children` which intentionally preserves the
                    // Join's old `schema` to avoid overhead during structural recursion.
                    // Using `Join::try_new` is the recommended way to forcefully re-evaluate `build_join_schema`
                    // using the mutated child schemas, guaranteeing that the `Join` node correctly
                    // reports the bubbled deferred types to the rest of the plan.
                    if let LogicalPlan::Join(join) = &node {
                        let new_join = datafusion::logical_expr::logical_plan::Join::try_new(
                            Arc::new(new_inputs[0].clone()),
                            Arc::new(new_inputs[1].clone()),
                            join.on.clone(),
                            join.filter.clone(),
                            join.join_type,
                            join.join_constraint,
                            join.null_equality,
                            join.null_aware,
                        )?;
                        return Ok(Transformed::yes(LogicalPlan::Join(new_join)));
                    }

                    let new_node = node.with_new_exprs(node.expressions(), new_inputs)?;
                    let recomputed_node = new_node.recompute_schema()?;
                    Ok(Transformed::yes(recomputed_node))
                } else {
                    Ok(Transformed::no(node))
                }
            }
        })?;

        let final_plan = transformed_plan.data;
        if let Some((deferred_fields, output_schema)) = get_deferred_info(&final_plan) {
            let root_mat = LogicalPlan::Extension(Extension {
                node: Arc::new(LateMaterializeNode {
                    input: final_plan,
                    output_schema,
                    deferred_fields,
                }),
            });
            Ok(Transformed::yes(root_mat))
        } else {
            Ok(Transformed::yes(final_plan))
        }
    }
}

#[derive(Hash, PartialEq, Eq)]
pub struct LateMaterializeNode {
    pub input: LogicalPlan,
    pub output_schema: DFSchemaRef,
    pub deferred_fields: Vec<DeferredField>,
}

impl Debug for LateMaterializeNode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("LateMaterializeNode")
            .field("deferred_fields", &self.deferred_fields)
            .finish()
    }
}

impl std::cmp::PartialOrd for LateMaterializeNode {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        let input_cmp = self.input.partial_cmp(&other.input);
        if input_cmp != Some(std::cmp::Ordering::Equal) {
            return input_cmp;
        }

        // Note: Comparing `Arc` pointers is non-deterministic across runs, but DataFusion's
        // `partial_cmp` trait bound for plans only requires it for opportunistic deduplication/caching,
        // not stable semantic ordering. Deep schema comparison is too expensive here.
        let schema_cmp =
            Arc::as_ptr(&self.output_schema).partial_cmp(&Arc::as_ptr(&other.output_schema));
        if schema_cmp != Some(std::cmp::Ordering::Equal) {
            return schema_cmp;
        }

        self.deferred_fields.partial_cmp(&other.deferred_fields)
    }
}

impl UserDefinedLogicalNodeCore for LateMaterializeNode {
    fn name(&self) -> &str {
        "LateMaterialize"
    }

    fn inputs(&self) -> Vec<&LogicalPlan> {
        vec![&self.input]
    }

    fn schema(&self) -> &DFSchemaRef {
        &self.output_schema
    }

    fn expressions(&self) -> Vec<Expr> {
        vec![]
    }

    fn necessary_children_exprs(&self, output_columns: &[usize]) -> Option<Vec<Vec<usize>>> {
        Some(vec![output_columns.to_vec()])
    }

    fn fmt_for_explain(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "LateMaterialize: decode=[{}]",
            self.deferred_fields
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    fn with_exprs_and_inputs(
        &self,
        _exprs: Vec<Expr>,
        mut inputs: Vec<LogicalPlan>,
    ) -> Result<Self> {
        let input = inputs.swap_remove(0);
        let child_schema = input.schema();

        let mut qualified_fields = Vec::new();
        // Update deferred_fields to match the new child schema, in case columns were dropped or renamed
        let mut new_deferred_fields = Vec::new();
        let mut deferred_pool = self.deferred_fields.clone();

        for (i, field) in child_schema.fields().iter().enumerate() {
            let (qualifier, _) = child_schema.qualified_field(i);

            // When DataFusion's `OptimizeProjections` rule rebuilds nodes, it trims the schema.
            // We must manually map the incoming deferred columns back to their materialized
            // types to construct a truthful output schema, avoiding invariant panics.
            match take_deferred_field(&input, qualifier, field, &mut deferred_pool) {
                Some(d) => {
                    qualified_fields
                        .push((qualifier.cloned(), Arc::new(materialized_field(field, &d))));
                    new_deferred_fields.push(d);
                }
                None => qualified_fields.push((qualifier.cloned(), Arc::clone(field))),
            }
        }

        let new_output_schema = Arc::new(datafusion::common::DFSchema::new_with_metadata(
            qualified_fields,
            child_schema.metadata().clone(),
        )?);

        Ok(Self {
            input,
            output_schema: new_output_schema,
            deferred_fields: new_deferred_fields,
        })
    }
}

pub struct LateMaterializePlanner;

fn extract_ff_helper(
    plan: &Arc<dyn ExecutionPlan>,
    helpers: &mut crate::api::HashMap<u32, Arc<FFHelper>>,
) {
    if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>()
        && scan.has_deferred_fields()
        && let Some(ff) = scan.ffhelper()
    {
        helpers.insert(scan.indexrelid, ff);
    }

    for child in plan.children() {
        extract_ff_helper(child, helpers);
    }
}

#[async_trait]
impl ExtensionPlanner for LateMaterializePlanner {
    async fn plan_extension(
        &self,
        _planner: &dyn PhysicalPlanner,
        node: &dyn datafusion::logical_expr::UserDefinedLogicalNode,
        _logical_inputs: &[&LogicalPlan],
        physical_inputs: &[Arc<dyn ExecutionPlan>],
        _session: &dyn Session,
        _planning_context: &datafusion::logical_expr::physical_planning_context::PhysicalPlanningContext,
    ) -> Result<Option<Arc<dyn ExecutionPlan>>> {
        if let Some(mat_node) = node.as_any().downcast_ref::<LateMaterializeNode>() {
            let input_exec = Arc::clone(&physical_inputs[0]);

            let mut ff_helpers = crate::api::HashMap::default();
            extract_ff_helper(&input_exec, &mut ff_helpers);

            if ff_helpers.is_empty() {
                return Err(DataFusionError::Plan(
                    "Could not find PgSearchScanPlan beneath LateMaterializeNode".into(),
                ));
            }

            let child_logical_schema = mat_node.input.schema();
            let mut physical_deferred_fields = Vec::with_capacity(mat_node.deferred_fields.len());
            let mut fetch_fields = Vec::new();

            for deferred in &mat_node.deferred_fields {
                // Scan the child schema for the deferred column whose base column name
                // matches this deferred field. We iterate by physical index so that duplicate
                // column names (e.g. both sides of a self-join both called "ord") each resolve
                // to their own distinct physical slot, not the first match by name.
                let mut found_col_idx: Option<usize> = None;
                for (i, field) in child_logical_schema.fields().iter().enumerate() {
                    if field.data_type() != &arrow_schema::DataType::UInt64 {
                        continue;
                    }
                    // Only consider columns that haven't been claimed yet.
                    if physical_deferred_fields
                        .iter()
                        .any(|p: &PhysicalDeferredField| p.col_idx == i)
                    {
                        continue;
                    }
                    let (q, _) = child_logical_schema.qualified_field(i);
                    let col =
                        datafusion::common::Column::from((q.cloned().as_ref(), field.as_ref()));
                    if let Some(base_col) = trace_column(&mat_node.input, &col)
                        && base_col.is(deferred)
                    {
                        found_col_idx = Some(i);
                        break;
                    }
                }

                let col_idx = found_col_idx.ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "LateMaterializePlanner: could not locate the physical deferred column \
                         for deferred field '{}' in child schema. \
                         Child schema fields: [{}]",
                        deferred.name,
                        child_logical_schema
                            .fields()
                            .iter()
                            .enumerate()
                            .map(|(i, f)| format!("{}:{}", i, f.name()))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                })?;

                physical_deferred_fields.push(PhysicalDeferredField {
                    col_idx,
                    target: DecodeTarget::Column,
                    display_name: deferred.name.clone(),
                    is_bytes: deferred.is_bytes,
                    cardinality: deferred.cardinality,
                    canonical: deferred.canonical.clone(),
                    heap_rti: deferred.heap_rti,
                    rebuild: deferred.rebuild.clone(),
                });
                if !deferred.fetch_at_scan && deferred.cardinality == FieldCardinality::Scalar {
                    fetch_fields.push(physical_deferred_fields.last().unwrap().clone());
                }
            }

            // The planner places the fetch directly under the decode; a cost model may
            // separate them. A scan that already resolved its ordinals needs no fetch node.
            let decode_input: Arc<dyn ExecutionPlan> = if fetch_fields.is_empty() {
                input_exec
            } else {
                Arc::new(TantivyFetchExec::new(
                    input_exec,
                    fetch_fields,
                    ff_helpers.clone(),
                )?)
            };
            let exec = TantivyDecodeExec::new(decode_input, physical_deferred_fields, ff_helpers)?;

            Ok(Some(Arc::new(exec)))
        } else {
            Ok(None)
        }
    }
}

/// Tracks a deferred column's metadata through DataFusion's logical query plan.
///
/// DataFusion's logical schema engine natively tracks data types (like a deferred `UInt64`)
/// as they bubble up through projections and joins. However, the schema engine does
/// *not* preserve custom metadata attached to fields.
///
/// We use `DeferredField` to manually carry the Tantivy `ff_index` and `is_bytes` metadata
/// alongside the logical column's base `name`. As columns are renamed
/// or fully qualified (e.g. from `name` to `p.name` or `col_1`), `LateMaterializationRule`
/// uses logical plan tracing to recursively discover the original table scan column,
/// allowing exact matching against this base `name`.
///
/// When the logical plan is converted to a physical plan, this is resolved into a
/// `PhysicalDeferredField`.
#[derive(
    Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct DeferredField {
    pub name: String,
    pub is_bytes: bool,
    /// Whether the column holds a list per row. A list has no term ordinal state, since one
    /// row holds many terms: its doc address goes all the way to the decode point, which reads
    /// the whole list in one step, so no fetch takes it and `fetch_at_scan` is always false
    /// for it. No serde default: a list read back as a scalar would be fetched as one and keep
    /// only its first value.
    pub cardinality: FieldCardinality,
    pub canonical: CanonicalColumn,
    /// The range table index of the scan's base relation, which is what tells two scans of
    /// one index apart on a self-join. `canonical` names the column within the index, so it
    /// is the same pair on both sides. No serde default: a missing one would read as 0, which
    /// is a range table index two scans could share.
    pub heap_rti: u32,
    /// Worker-side `FFHelper` rebuild info for lookups whose fragment has no scan of this
    /// index beneath them (a lookup above a network shuffle). `None` keeps the pre-existing
    /// behavior of collecting the helper from the plan subtree.
    #[serde(default)]
    pub rebuild: Option<DeferredLookupRebuild>,
    /// When true, the scan resolves the column's term ordinals itself, in doc order, and
    /// emits State 1; only the dictionary decode is deferred. When false, the scan emits
    /// doc addresses and a `TantivyFetchExec` resolves them at the decode point.
    pub fetch_at_scan: bool,
}

/// Everything a worker needs to rebuild the fast-field reader for a deferred column when the
/// scan that would normally supply it lives in a different plan fragment: the registered field
/// name/type at `canonical.ff_index`, and which segment view to open.
#[derive(Clone, Debug, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeferredLookupRebuild {
    pub field_name: String,
    pub field_type: crate::schema::SearchFieldType,
    pub source_idx: Option<usize>,
}

// `SearchFieldType` has no ordering; (name, np index) is enough for the opportunistic
// plan-ordering these impls serve.
impl PartialOrd for DeferredLookupRebuild {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DeferredLookupRebuild {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (&self.field_name, &self.source_idx).cmp(&(&other.field_name, &other.source_idx))
    }
}
