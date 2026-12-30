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

//! DataFusion plan builder for aggregate-on-join (and single-table DataFusion
//! aggregate) queries.
//!
//! Builds a DataFusion logical plan from a [`RelNode`] join tree and a
//! [`JoinAggregateTargetList`], producing:
//! - Without window aggregates: `scan(s) → [join] → aggregate [→ filter (HAVING)] [→ sort → limit]`.
//! - With `OVER ()` window aggregates (`pdb.combine_agg(pdb.agg(...)) OVER ()` and/or
//!   standard SQL `OVER ()` window aggregates):
//!   1. Stage 1 grouped `Aggregate` computing the SQL group keys, per-group aggregates,
//!      and `pdb_precombine_agg` for each `pdb.combine_agg`.
//!   2. Stage 2 ungrouped `Aggregate` combining `topk_as_agg` (over the Stage 1 payload
//!      columns, bounded by `OFFSET + LIMIT`), `pdb_combine_agg`, and any SQL `OVER ()`
//!      window aggregates (`COUNT(*)`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`), followed by
//!      `unnest_columns` + projection + optional `OFFSET`/`LIMIT`.
//!
//! Key difference from JoinScan's plan builder: no CTID columns, no late
//! materialization, no SegmentedTopK — aggregates run entirely on fast fields
//! and the result is aggregate rows, not individual tuples.

use super::join_targetlist::{AggOrderByEntry, GroupingTransform};
use super::pdb_agg::{
    PdbAggColumn, PdbAggFieldRef, PdbAggPlan, PdbAggRequest, PdbKeySpec, PdbMetricSpec, PdbStat,
};
use crate::api::HashMap;
use crate::index::fast_fields_helper::WhichFastField;
use crate::index::reader::index::SearchIndexManifest;
use crate::postgres::customscan::aggregatescan::join_targetlist::{
    AggKind, JoinAggregateEntry, JoinAggregateTargetList, WindowAggInput, WindowAggKind,
};
use crate::postgres::customscan::aggregatescan::privdat::{
    ColumnRef, CompareOp, DataFusionTopK, FilterExpr, TopKSortTarget,
};
use crate::postgres::customscan::datafusion::capped_count::capped_count_udaf;
use crate::postgres::customscan::datafusion::cardinality_agg::tantivy_cardinality_udaf;
use crate::postgres::customscan::datafusion::carry_value::carry_value;
use crate::postgres::customscan::datafusion::numeric_agg::{
    numeric_bytes_avg_udaf, numeric_bytes_sum_udaf, numeric64_avg_udaf, numeric64_sum_udaf,
};
use crate::postgres::customscan::datafusion::pdb_agg_udaf::{pdb_combine_agg, pdb_precombine_agg};
use crate::postgres::customscan::datafusion::timestamp_to_date::timestamp_to_date_udf;
use crate::postgres::customscan::datafusion::topk_agg::{
    TOPK_AGG_ROWS_COL_NAME, topk_as_agg, topk_as_agg_static,
};
use crate::postgres::customscan::datafusion::translator::{
    ColumnMapper, PredicateTranslator, apply_join_level_filter, apply_relnode_unnest,
    build_join_df_with_filter, make_col, make_source_col, translate_pg_node_string,
    unnest_plan_column,
};
use crate::postgres::customscan::joinscan::build::{
    JoinSource, LateralUnnestInfo, RelNode, RelationAlias,
};
use crate::postgres::customscan::joinscan::scan_state::{
    create_datafusion_session_context, optimize_logical_plan, register_source_table,
};
use crate::postgres::customscan::joinscan::{CtidColumn, ScoreColumn, VectorScoreColumn};
use crate::postgres::customscan::limit_offset::{LimitClauseKind, LimitOffset};
use crate::postgres::customscan::pg_expr_udf::InputDecode;
use crate::scan::PgSearchTableProvider;
use crate::scan::table_provider::pg_search_provider_from_scan;
use crate::schema::{SearchFieldType, UUID_BYTE_WIDTH, uuid_bytes_to_term, uuid_term_to_bytes};
use arrow_schema::DataType;
use datafusion::catalog::default_table_source::DefaultTableSource;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{Column, DataFusionError, NullHandling, Result, ScalarValue};
use datafusion::functions::core::expr_fn::{coalesce, get_field};
use datafusion::functions::expr_fn::{encode, regexp_replace};
use datafusion::functions_aggregate::array_agg::array_agg_udaf;
use datafusion::functions_aggregate::count::count_udaf;
use datafusion::functions_aggregate::expr_fn::{
    array_agg, avg, bool_and, bool_or, count, first_value, max, min, stddev, stddev_pop, sum,
    var_pop, var_sample,
};
use datafusion::functions_aggregate::min_max::{max_udaf, min_udaf};
use datafusion::functions_aggregate::string_agg::string_agg_udaf;
use datafusion::functions_aggregate::sum::sum_udaf;
use datafusion::logical_expr::expr::{AggregateFunction, Sort};
use datafusion::logical_expr::{
    Aggregate, AggregateUDF, Cast, Expr, GroupingSet, LogicalPlan, LogicalPlanBuilder,
    LogicalPlanBuilderOptions, col, lit,
};
use datafusion::prelude::{DataFrame, SessionContext};
use futures::future::{FutureExt, LocalBoxFuture};
use pgrx::pg_sys;
use std::sync::Arc;
use tantivy::aggregation::Key;

/// Creates a DataFusion [`SessionContext`] for aggregate-on-join workloads.
pub fn create_aggregate_session_context() -> SessionContext {
    create_datafusion_session_context()
}

/// A built aggregate plan plus what execution needs to read its output.
pub struct JoinAggregatePlan {
    pub logical: datafusion::logical_expr::LogicalPlan,
    /// Per `targetlist.group_columns` entry, its DataFusion output column.
    pub group_df_indices: Vec<usize>,
    /// The number of DataFusion grouping columns. The aggregates follow them.
    pub num_group_exprs: usize,
    /// Set when the query carries `pdb.agg()` calls.
    pub pdb_plan: Option<PdbAggPlan>,
    /// `HAVING` of a scalar `pdb.agg()` query, applied to the assembled root row
    /// rather than inside the plan. Grouping sets emit no root row for an empty
    /// input, so the executor has to make one and judge it itself.
    pub pdb_root_having: Option<Expr>,
}

/// Build the complete DataFusion logical plan for an aggregate-on-join query:
/// scan(s) → join → aggregate [→ sort → limit].
#[allow(clippy::too_many_arguments)]
pub async fn build_join_aggregate_plan(
    plan: &RelNode,
    targetlist: &JoinAggregateTargetList,
    topk: Option<&DataFusionTopK>,
    custom_exprs: &[*mut pg_sys::Node],
    custom_scan_tlist: *mut pg_sys::List,
    having_filter: Option<&FilterExpr>,
    ctx: &SessionContext,
    expr_context: Option<*mut pg_sys::ExprContext>,
    planstate: Option<*mut pg_sys::PlanState>,
    mpp_manifests: Option<&[SearchIndexManifest]>,
) -> Result<JoinAggregatePlan> {
    // Step 1: Build the join DataFrame from the RelNode tree
    let df = build_relnode_df(
        ctx,
        plan,
        plan,
        custom_exprs,
        custom_scan_tlist,
        expr_context,
        planstate.is_none(),
        mpp_manifests,
    )
    .await?;

    // A row value column reads the row with the lowest ctids in its group. One
    // order for all of them makes them read the same row, which matters when an
    // expression above uses more than one. With an order, `first_value` also has
    // a groups accumulator, which keeps its state small enough to spill.
    let row_order: Vec<Sort> = df
        .schema()
        .fields()
        .iter()
        .filter(|field| CtidColumn::try_from(field.name().as_str()).is_ok())
        .map(|field| col(field.name()).sort(true, false))
        .collect();

    // Step 2: Build GROUP BY expressions
    // DataFusion deduplicates grouping expressions that resolve to the same
    // column name (e.g. metadata.brand). We must track which DataFusion output
    // column index corresponds to each of our original targetlist.group_columns.
    let mut group_exprs = Vec::new();
    let mut field_to_df_idx = crate::api::HashMap::default();
    let mut group_df_indices = Vec::with_capacity(targetlist.group_columns.len());
    // A row value column is an aggregate, so its index is known after them.
    let mut row_values = Vec::new();

    for (gc_idx, gc) in targetlist.group_columns.iter().enumerate() {
        if gc.row_value {
            // PostgreSQL's Agg node reads such a column from one row of the group.
            let column = make_plan_position_col(plan, gc.plan_position, &gc.field_name);
            // Every row of the group holds the same value of a dependent column, so
            // any row will do: no row order to carry, and a deferred string can pass
            // through undecoded (see `carry_value`).
            let expr = if gc.dependent {
                carry_value(column)
            } else {
                first_value(column, row_order.clone())
            };
            row_values.push((gc_idx, expr.alias(targetlist.row_value_name(gc_idx))));
            group_df_indices.push(usize::MAX);
            continue;
        }
        // Dedup key by (plan_position, field_name, transform): plan_position is the
        // unique source identity; field_name distinguishes columns within
        // a source, transform distinguishes different transformations of the same column.
        // Keying by rti would collapse rti-aliased sources from
        // sub-PlannerInfos into one DataFusion column.
        let entry = field_to_df_idx.entry((gc.plan_position, &gc.field_name, &gc.transform));
        let df_idx = match entry {
            std::collections::hash_map::Entry::Vacant(v) => {
                let df_idx = group_exprs.len();
                v.insert(df_idx);
                let column = make_plan_position_col(plan, gc.plan_position, &gc.field_name);

                let group_expr = match gc.transform {
                    GroupingTransform::Identity => column,
                    GroupingTransform::Arithmetic(ref expr) => {
                        arithmetic_expr(expr, column)?.alias(targetlist.group_name(gc_idx))
                    }
                    GroupingTransform::TimestampToDate => {
                        timestamp_to_date_udf().call(vec![column])
                    }
                };

                group_exprs.push(group_expr);
                df_idx
            }

            std::collections::hash_map::Entry::Occupied(o) => *o.get(),
        };
        group_df_indices.push(df_idx);
    }

    // With no key to group on, a GROUP BY query has one group when a row
    // matches and none when no row does. A constant key gives that.
    if targetlist.has_group_by && group_exprs.is_empty() {
        group_exprs.push(lit(true).alias(targetlist.one_group_key()));
    }

    // Step 3: Build aggregate expressions. `pdb.agg()` entries contribute no
    // expression of their own; their lowered plan is folded in below.
    let mut pdb_entries: Vec<(usize, &PdbAggRequest, bool)> = Vec::new();
    let mut pdb_filters: HashMap<usize, Expr> = HashMap::default();
    let has_vector_order = plan
        .sources()
        .iter()
        .any(|s| s.scan_info.vector_order_by.is_some());
    let agg_exprs: Vec<Expr> = targetlist
        .aggregates
        .iter()
        .enumerate()
        .map(|(i, agg)| -> Result<Option<Expr>> {
            // Per-aggregate FILTER clause, shared by both kinds of entry.
            let df_filter = agg
                .filter
                .as_ref()
                .map(|filter_expr| {
                    let filter_ctx = FilterExprExecContext {
                        targetlist: None,
                        plan: Some(plan),
                    };
                    filter_expr.to_datafusion(&filter_ctx).ok_or_else(|| {
                        DataFusionError::Internal(
                            "Failed to translate aggregate FILTER clause to DataFusion".to_string(),
                        )
                    })
                })
                .transpose()?;
            if let AggKind::PdbAgg(request) = &agg.agg_kind {
                if let Some(df_filter) = df_filter {
                    pdb_filters.insert(i, df_filter);
                }
                pdb_entries.push((i, request.as_ref(), agg.filter.is_some()));
                return Ok(None);
            }
            let agg_expr = match agg.agg_kind {
                AggKind::CountStar => Ok(count(lit(1))),
                AggKind::Count => agg_field_col(agg, plan).map(count),
                AggKind::CountDistinct => {
                    let col_exprs = agg_field_cols(agg, plan)?;
                    Ok(Expr::AggregateFunction(AggregateFunction::new_udf(
                        count_udaf(),
                        col_exprs,
                        true,   // distinct
                        None,   // filter
                        vec![], // order_by
                        None,   // null_treatment
                    )))
                }
                AggKind::Sum => agg_field_col(agg, plan).map(|col| match &agg.numeric {
                    // Postgres sums int8 into an exact numeric; DataFusion's
                    // Int64 sum wraps on overflow.
                    None if agg.func_oid == pg_sys::F_SUM_INT8 => sum(Expr::Cast(Cast::new(
                        Box::new(col),
                        DataType::Decimal128(38, 0),
                    ))),
                    None => sum(col),
                    Some(field_type) => numeric_sum(col, field_type),
                }),
                AggKind::Avg => agg_field_col(agg, plan).map(|col| match &agg.numeric {
                    None => avg(col),
                    Some(field_type) => numeric_avg(col, field_type),
                }),
                AggKind::Min => agg_field_col(agg, plan).map(min),
                AggKind::Max => agg_field_col(agg, plan).map(max),
                // The highest score is the nearest row; the projection maps it to the distance.
                // When an InitPlan query vector resolved to NULL, the scan dropped its vector
                // ordering and score column, so every group's distance is NULL.
                AggKind::VectorDistance(_) => {
                    if has_vector_order {
                        agg_field_col(agg, plan).map(max)
                    } else {
                        Ok(max(lit(ScalarValue::Float32(None))))
                    }
                }
                AggKind::StddevSamp => agg_field_col(agg, plan).map(stddev),
                AggKind::StddevPop => agg_field_col(agg, plan).map(stddev_pop),
                AggKind::VarSamp => agg_field_col(agg, plan).map(var_sample),
                AggKind::VarPop => agg_field_col(agg, plan).map(var_pop),
                AggKind::BoolAnd => agg_field_col(agg, plan).map(bool_and),
                AggKind::BoolOr => agg_field_col(agg, plan).map(bool_or),
                AggKind::ArrayAgg => {
                    let col_expr = agg_field_col(agg, plan)?;
                    if agg.order_by.is_empty() {
                        Ok(array_agg(col_expr))
                    } else {
                        Ok(Expr::AggregateFunction(AggregateFunction::new_udf(
                            array_agg_udaf(),
                            vec![col_expr],
                            false,
                            None,
                            agg_order_by_exprs(&agg.order_by, plan),
                            None,
                        )))
                    }
                }
                AggKind::StringAgg(ref sep) => {
                    let col_expr = agg_field_col(agg, plan)?;
                    let sep_lit = lit(sep.clone());
                    if agg.order_by.is_empty() {
                        Ok(datafusion::functions_aggregate::string_agg::string_agg(
                            col_expr, sep_lit,
                        ))
                    } else {
                        Ok(Expr::AggregateFunction(AggregateFunction::new_udf(
                            string_agg_udaf(),
                            vec![col_expr, sep_lit],
                            false,
                            None,
                            agg_order_by_exprs(&agg.order_by, plan),
                            None,
                        )))
                    }
                }
                AggKind::PdbAgg(_) => unreachable!("pdb.agg entries return above"),
            }?;
            // Apply DISTINCT flag for non-CountDistinct aggregates.
            // CountDistinct already sets distinct=true via new_udf above.
            let agg_expr = if agg.distinct
                && !matches!(agg.agg_kind, AggKind::CountDistinct | AggKind::CountStar)
            {
                with_distinct(agg_expr)
            } else {
                agg_expr
            };
            // Apply per-aggregate FILTER clause if present.
            let agg_expr = match df_filter {
                Some(df_filter) => with_filter(agg_expr, df_filter),
                None => agg_expr,
            };
            // Alias for stable reference
            Ok(Some(agg_expr.alias(targetlist.aggregate_name(i))))
        })
        .filter_map(Result::transpose)
        .collect::<Result<Vec<Expr>>>()?;
    let num_group_exprs = group_exprs.len();
    let mut agg_exprs = agg_exprs;
    for (gc_idx, expr) in row_values {
        group_df_indices[gc_idx] = num_group_exprs + agg_exprs.len();
        agg_exprs.push(expr);
    }
    let num_stage1_payload_cols = num_group_exprs + agg_exprs.len();
    for (win_idx, win) in targetlist.window_aggregates.iter().enumerate() {
        if let WindowAggKind::CombinePdbAgg(request) = &win.kind {
            agg_exprs.push(
                pdb_precombine_agg(request, plan)?.alias(targetlist.precombine_name(win_idx)),
            );
        }
    }

    let having_expr = having_filter
        .map(|having| {
            let having_ctx = FilterExprExecContext {
                targetlist: Some(targetlist),
                plan: Some(plan),
            };
            having.to_datafusion(&having_ctx).ok_or_else(|| {
                DataFusionError::Internal(
                    "Failed to translate HAVING clause to DataFusion expression".to_string(),
                )
            })
        })
        .transpose()?;

    // Step 4: Apply aggregate, then HAVING (post-aggregate)
    let pdb_plan = (!pdb_entries.is_empty())
        .then(|| PdbAggPlan::build(&pdb_entries, group_exprs.len(), agg_exprs.len()))
        .transpose()?;
    let (having_expr, pdb_root_having) = match (&pdb_plan, group_exprs.is_empty()) {
        (Some(_), true) => (None, having_expr),
        _ => (having_expr, None),
    };
    let mut df = match &pdb_plan {
        Some(pdb_plan) => apply_pdb_aggregate(
            df,
            pdb_plan,
            group_exprs,
            agg_exprs,
            &pdb_filters,
            having_expr,
            plan,
        )?,
        None => {
            // Deliberately *not* `DataFrame::aggregate`: that hardcodes
            // `add_implicit_group_by_exprs(true)`, which appends every column
            // functionally determined by the group key to the group expression
            // list (MySQL-style `SELECT col ... GROUP BY pk`). If any scanned
            // columns are unique or functionally dependent, that expansion would
            // widen the group key behind our back and invalidate
            // `group_df_indices` - the aggregate columns would no longer start
            // where `project_aggregate_row_to_slot` expects them, and the
            // projection would silently read a grouping column as an aggregate
            // result.
            //
            // Postgres has already validated and fully enumerated the GROUP BY
            // clause by the time we get here, so the implicit expansion has
            // nothing to add. Functional dependencies still reach the optimizer
            // via the plan schema; only the group-key rewrite is suppressed.
            let options = LogicalPlanBuilderOptions::new().with_add_implicit_group_by_exprs(false);
            let (state, plan) = df.into_parts();
            let aggregated = LogicalPlanBuilder::from(plan)
                .with_options(options)
                .aggregate(group_exprs, agg_exprs)?
                .build()?;
            let df = DataFrame::new(state, aggregated);
            match having_expr {
                Some(expr) => df.filter(expr)?,
                None => df,
            }
        }
    };

    // Step 5: Apply TopK and/or Stage 2 window aggregates (`OVER ()`).
    let sort_exprs: Vec<Sort> = topk
        .map(|t| {
            t.sorts
                .iter()
                .filter_map(|(target, dir)| {
                    // A distance aggregate holds the score, which orders the other way.
                    let is_vector_dist = matches!(
                        target,
                        TopKSortTarget::Aggregate(idx)
                            if matches!(targetlist.aggregates[*idx].agg_kind, AggKind::VectorDistance(_))
                    );
                    if is_vector_dist && !has_vector_order {
                        return None;
                    }
                    let sort_column = target.resolve_sort_column(targetlist, plan);
                    Some(
                        Expr::Column(sort_column)
                            .sort(dir.is_asc() != is_vector_dist, dir.is_nulls_first()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    if targetlist.window_aggregates.is_empty() {
        // Without window aggregates, add sort + limit so DataFusion's built-in
        // TopKAggregation optimizer rule can push the limit into AggregateExec
        // for group-key and MIN/MAX ordering, or use SortExec(fetch=K) for
        // COUNT/SUM/AVG ordering.
        if let Some(topk) = topk {
            if !sort_exprs.is_empty() {
                df = df.sort(sort_exprs)?;
            }
            let limit = topk
                .limit
                .as_ref()
                .and_then(|l| l.static_value())
                .map(|&v| v as usize);
            let offset = topk
                .offset
                .as_ref()
                .and_then(|o| o.static_value())
                .map_or(0, |&v| v as usize);
            if offset > 0 || limit.is_some() {
                df = df.limit(offset, limit)?;
            }
        }
    } else {
        // Stage 2: Ungrouped Aggregate combining `topk_as_agg` over the Stage 1
        // group/aggregate columns with `pdb_combine_agg` and any SQL `OVER ()`
        // window aggregates, followed by `unnest_columns` to fan out the window
        // results across the surviving group rows.
        let stage1_cols = df.schema().columns();
        let payload_cols = &stage1_cols[..num_stage1_payload_cols];
        let payload_exprs: Vec<Expr> = payload_cols.iter().cloned().map(Expr::Column).collect();
        let estate = planstate
            .map(|ps| unsafe { (*ps).state })
            .filter(|s| !s.is_null());
        let has_unbound_param = estate.is_none()
            && topk.is_some_and(|t| {
                t.limit.as_ref().is_some_and(|l| l.is_param())
                    || t.offset.as_ref().is_some_and(|o| o.is_param())
            });
        let (topk_expr, post_select_limit) = if has_unbound_param {
            let topk = topk.expect("checked above");
            let expr = match &topk.limit {
                Some(limit) => {
                    let lo = LimitOffset {
                        limit: limit.clone(),
                        offset: topk.offset.clone(),
                    };
                    topk_as_agg(&payload_exprs, sort_exprs, &lo, &[], false)
                }
                None => topk_as_agg_static(&payload_exprs, sort_exprs, usize::MAX, &[], false),
            };
            (expr.alias(TOPK_AGG_ROWS_COL_NAME), None)
        } else {
            let estate_ptr = estate.unwrap_or(std::ptr::null_mut());
            let limit = LimitOffset::resolve_bound(
                topk.and_then(|t| t.limit.as_ref()),
                estate_ptr,
                LimitClauseKind::Limit,
            )
            .map_err(DataFusionError::Execution)?;
            let offset = LimitOffset::resolve_bound(
                topk.and_then(|t| t.offset.as_ref()),
                estate_ptr,
                LimitClauseKind::Offset,
            )
            .map_err(DataFusionError::Execution)?
            .unwrap_or(0);
            let fetch = limit
                .map(|l| offset.saturating_add(l))
                .unwrap_or(usize::MAX);
            let expr = topk_as_agg_static(&payload_exprs, sort_exprs, fetch, &[], false)
                .alias(TOPK_AGG_ROWS_COL_NAME);
            let post_limit = (offset > 0).then_some((offset, limit));
            (expr, post_limit)
        };

        let mut stage2_aggs = Vec::with_capacity(1 + targetlist.window_aggregates.len());
        stage2_aggs.push(topk_expr);
        for (win_idx, win) in targetlist.window_aggregates.iter().enumerate() {
            let win_expr = match &win.kind {
                WindowAggKind::CombinePdbAgg(request) => {
                    pdb_combine_agg(request, col(targetlist.precombine_name(win_idx)))?
                }
                WindowAggKind::SqlAgg { op, input, numeric } => {
                    let input_expr = input.as_ref().map(|inp| match inp {
                        WindowAggInput::GroupColumn(gc_idx) => {
                            Expr::Column(payload_cols[group_df_indices[*gc_idx]].clone())
                        }
                        WindowAggInput::Aggregate(agg_idx) => {
                            col(targetlist.aggregate_name(*agg_idx))
                        }
                    });
                    let (udaf, args) = op.udaf_with_args(input_expr, numeric.as_ref())?;
                    udaf.call(args)
                }
            };
            stage2_aggs.push(win_expr.alias(targetlist.window_aggregate_name(win_idx)));
        }

        df = df.aggregate(vec![], stage2_aggs)?;
        df = df.unnest_columns(&[TOPK_AGG_ROWS_COL_NAME])?;

        let mut select_exprs =
            Vec::with_capacity(num_stage1_payload_cols + targetlist.window_aggregates.len());
        for (i, c) in payload_cols.iter().enumerate() {
            select_exprs.push(
                get_field(col(TOPK_AGG_ROWS_COL_NAME), format!("c{i}"))
                    .alias_qualified(c.relation.clone(), &c.name),
            );
        }
        for win_idx in 0..targetlist.window_aggregates.len() {
            select_exprs.push(col(targetlist.window_aggregate_name(win_idx)));
        }
        df = df.select(select_exprs)?;
        if let Some((offset, limit)) = post_select_limit {
            df = df.limit(offset, limit)?;
        }
    }

    Ok(JoinAggregatePlan {
        logical: optimize_logical_plan(df)?,
        group_df_indices,
        num_group_exprs,
        pdb_plan,
        pdb_root_having,
    })
}

/// An array key in a `pdb.agg()` spec that must be unnested.
struct ArrayKeyToUnnest {
    key_idx: usize,
    source_alias: String,
    field_name: String,
}

/// Build the aggregate logical plan for `pdb.agg()`.
///
/// Unnesting changes relation cardinality, so levels that do not group by an
/// array key must not see expanded rows. When array keys are grouped, levels
/// are partitioned by the distinct set of array keys they require. Each group
/// is built as an `Aggregate` unnested only for its required array keys. If a
/// group contains multiple levels (e.g. root and scalar term levels), they
/// share a single pass over the join via DataFusion grouping sets, with their
/// local grouping IDs remapped to the unified bit layout before unioning.
fn build_pdb_aggregate_plan(
    input: LogicalPlan,
    pdb_plan: &PdbAggPlan,
    plan: &RelNode,
    all_group_exprs: &[Expr],
    all_agg_exprs: &[Expr],
    grouping: &[Expr],
) -> Result<LogicalPlan> {
    let array_keys: Vec<ArrayKeyToUnnest> = pdb_plan
        .keys
        .iter()
        .enumerate()
        .filter(|(_, key)| {
            key.field.is_array
                && !is_lateral_unnest(plan, key.field.plan_position, &key.field.field_name)
        })
        .map(|(key_idx, key)| {
            let source = plan
                .source_at_plan_position(key.field.plan_position)
                .unwrap_or_else(|| {
                    panic!("no source at plan_position {}", key.field.plan_position)
                });
            let alias = RelationAlias::new(source.scan_info.alias.as_deref())
                .execution(source.plan_position);
            ArrayKeyToUnnest {
                key_idx,
                source_alias: alias,
                field_name: key.field.field_name.clone(),
            }
        })
        .collect();
    // Suppress implicit group-by widening (matching `build_join_aggregate_plan`),
    // so functionally dependent columns are not appended to the group key.
    let options = LogicalPlanBuilderOptions::new().with_add_implicit_group_by_exprs(false);
    if array_keys.is_empty() {
        return LogicalPlanBuilder::from(input)
            .with_options(options)
            .aggregate(grouping.to_vec(), all_agg_exprs.to_vec())?
            .build();
    }

    let num_outer = pdb_plan.num_outer_group_cols();
    let num_keys = pdb_plan.keys.len();

    // Group levels by the array keys they require so levels sharing the same
    // unnest depth (e.g. the root level and any scalar levels preceding an array)
    // share a single Aggregate and scan the join only once.
    let mut groups: Vec<(Vec<usize>, Vec<usize>)> = Vec::new();
    for (level_idx, level) in pdb_plan.levels.iter().enumerate() {
        let needed: Vec<usize> = array_keys
            .iter()
            .filter(|ak| level.contains(&(num_outer + ak.key_idx)))
            .map(|ak| ak.key_idx)
            .collect();
        if let Some(group) = groups.iter_mut().find(|g| g.0 == needed) {
            group.1.push(level_idx);
        } else {
            groups.push((needed, vec![level_idx]));
        }
    }

    let mut level_plans = Vec::with_capacity(groups.len());

    // Under MPP, cloned union groups must not share segment pools: each group past the first gets
    // pools one source list apart (matching the launch's `i % sources` manifest replay).
    let pool_stride = plan.sources().len();
    for (group_idx, (needed_keys, levels_in_group)) in groups.into_iter().enumerate() {
        let mut level_plan = if group_idx == 0 {
            input.clone()
        } else {
            isolate_cloned_sources(input.clone(), group_idx * pool_stride)?
        };
        for ak in &array_keys {
            if needed_keys.contains(&ak.key_idx) {
                level_plan = unnest_plan_column(
                    level_plan,
                    &ak.source_alias,
                    &ak.field_name,
                    NullHandling::PreserveAndExpandEmpty,
                    // A `terms` bucket counts a row once for each of its distinct terms.
                    true,
                )?;
            }
        }

        let (level_agg, distinct_positions) = if levels_in_group.len() == 1 {
            let level_idx = levels_in_group[0];
            let level = &pdb_plan.levels[level_idx];
            let level_group_exprs: Vec<Expr> =
                level.iter().map(|&p| all_group_exprs[p].clone()).collect();
            let agg = LogicalPlanBuilder::from(level_plan)
                .with_options(options.clone())
                .aggregate(level_group_exprs, all_agg_exprs.to_vec())?
                .build()?;
            (agg, level.clone())
        } else {
            let mut sets = Vec::with_capacity(levels_in_group.len());
            let mut distinct_positions = Vec::new();
            for &level_idx in &levels_in_group {
                let set: Vec<Expr> = pdb_plan.levels[level_idx]
                    .iter()
                    .map(|&p| {
                        if !distinct_positions.contains(&p) {
                            distinct_positions.push(p);
                        }
                        all_group_exprs[p].clone()
                    })
                    .collect();
                sets.push(set);
            }
            let agg = LogicalPlanBuilder::from(level_plan)
                .with_options(options.clone())
                .aggregate(
                    vec![Expr::GroupingSet(GroupingSet::GroupingSets(sets))],
                    all_agg_exprs.to_vec(),
                )?
                .build()?;
            (agg, distinct_positions)
        };

        // Project level_agg output to the unified schema:
        // [group_exprs..., key_exprs..., __grouping_id, all_agg_exprs...]
        let mut project_exprs = Vec::with_capacity(num_outer + num_keys + 1 + all_agg_exprs.len());
        let columns = level_agg.schema().columns();

        // 1. Outer SQL group columns (always first in level_agg schema)
        for col in columns.iter().take(num_outer) {
            project_exprs.push(Expr::Column(col.clone()));
        }

        // 2. Key expressions (__pdb_k0, __pdb_k1, ...)
        for (k, key) in pdb_plan.keys.iter().enumerate() {
            if distinct_positions.contains(&(num_outer + k)) {
                project_exprs.push(col(format!("__pdb_k{k}")));
            } else {
                let null_expr = Expr::Cast(Cast::new(
                    Box::new(lit(ScalarValue::Null)),
                    pdb_value_type(&key.field, key.missing.as_ref()),
                ))
                .alias(format!("__pdb_k{k}"));
                project_exprs.push(null_expr);
            }
        }

        // 3. Grouping ID (constant for a single level, remapped from local bitmask if grouped)
        if levels_in_group.len() == 1 {
            project_exprs.push(
                lit(pdb_plan.grouping_id_for_level(levels_in_group[0]))
                    .alias(Aggregate::INTERNAL_GROUPING_ID),
            );
        } else {
            let id_u64 = Expr::Cast(Cast::new(
                Box::new(col(Aggregate::INTERNAL_GROUPING_ID)),
                DataType::UInt64,
            ));
            let mut case_builder = datafusion::prelude::case(id_u64);
            for &level_idx in &levels_in_group {
                let local_id = (0..distinct_positions.len())
                    .filter(|&j| !pdb_plan.levels[level_idx].contains(&distinct_positions[j]))
                    .fold(0u64, |acc, j| {
                        acc | (1u64 << (distinct_positions.len() - 1 - j))
                    });
                let global_id = pdb_plan.grouping_id_for_level(level_idx);
                case_builder = case_builder.when(lit(local_id), lit(global_id));
            }
            let grouping_id_expr = case_builder
                .otherwise(lit(0u64))?
                .alias(Aggregate::INTERNAL_GROUPING_ID);
            project_exprs.push(grouping_id_expr);
        }

        // 4. Aggregates and metrics (always at the tail of level_agg schema)
        let aggs_start = columns.len().saturating_sub(all_agg_exprs.len());
        for col in &columns[aggs_start..] {
            project_exprs.push(Expr::Column(col.clone()));
        }

        let projected_level = LogicalPlanBuilder::from(level_agg)
            .project(project_exprs)?
            .build()?;
        level_plans.push(projected_level);
    }

    if level_plans.len() == 1 {
        Ok(level_plans.into_iter().next().unwrap())
    } else {
        let mut it = level_plans.into_iter();
        let mut combined = it.next().unwrap();
        for next_level in it {
            combined = LogicalPlanBuilder::from(combined)
                .union(next_level)?
                .build()?;
        }
        Ok(combined)
    }
}

/// Under MPP, move every `PgSearchTableProvider` in a cloned union group to the segment pool
/// `offset` past its own.
fn isolate_cloned_sources(plan: LogicalPlan, offset: usize) -> Result<LogicalPlan> {
    plan.transform(|node| {
        let LogicalPlan::TableScan(mut scan) = node else {
            return Ok(Transformed::no(node));
        };
        let Some(provider) = pg_search_provider_from_scan(&scan) else {
            return Ok(Transformed::no(LogicalPlan::TableScan(scan)));
        };
        let Some(idx) = provider.source_idx() else {
            return Ok(Transformed::no(LogicalPlan::TableScan(scan)));
        };
        let mut provider = provider.clone();
        provider.set_source_idx(idx + offset);
        scan.source = Arc::new(DefaultTableSource::new(Arc::new(provider)));
        Ok(Transformed::yes(LogicalPlan::TableScan(scan)))
    })
    .map(|t| t.data)
}

/// Aggregate with every `pdb.agg()` level folded in as grouping sets, then
/// project to the column order [`PdbAggPlan`] documents.
///
/// `HAVING` only judges the SQL level. A bucket row of a group the clause drops
/// stays in the output, and the assembler ignores it for lack of a root row.
fn apply_pdb_aggregate(
    df: DataFrame,
    pdb_plan: &PdbAggPlan,
    group_exprs: Vec<Expr>,
    agg_exprs: Vec<Expr>,
    pdb_filters: &HashMap<usize, Expr>,
    having_expr: Option<Expr>,
    plan: &RelNode,
) -> Result<DataFrame> {
    let key_exprs: Vec<Expr> = pdb_plan
        .keys
        .iter()
        .enumerate()
        .map(|(i, key)| pdb_key_expr(key, plan).alias(format!("__pdb_k{i}")))
        .collect();
    let metric_exprs: Vec<Expr> = pdb_plan
        .metrics
        .iter()
        .enumerate()
        .map(|(j, metric)| pdb_metric_expr(metric, plan, pdb_filters).alias(format!("__pdb_m{j}")))
        .collect();

    let num_std_aggs = agg_exprs.len();
    let mut all_group_exprs = group_exprs.clone();
    all_group_exprs.extend(key_exprs);
    let grouping = if pdb_plan.has_grouping_sets() {
        let sets = pdb_plan
            .levels
            .iter()
            .map(|level| level.iter().map(|&p| all_group_exprs[p].clone()).collect())
            .collect();
        vec![Expr::GroupingSet(GroupingSet::GroupingSets(sets))]
    } else {
        group_exprs.clone()
    };
    let mut all_agg_exprs = agg_exprs;
    all_agg_exprs.extend(metric_exprs);

    let (session_state, input) = df.into_parts();
    let aggregated = build_pdb_aggregate_plan(
        input,
        pdb_plan,
        plan,
        &all_group_exprs,
        &all_agg_exprs,
        &grouping,
    )?;
    let mut df = DataFrame::new(session_state, aggregated);

    if let Some(having) = having_expr {
        let guarded = match pdb_plan.grouping_id_col() {
            Some(_) => col(Aggregate::INTERNAL_GROUPING_ID)
                .not_eq(lit(pdb_plan.root_grouping_id()))
                .or(having),
            None => having,
        };
        df = df.filter(guarded)?;
    }

    // The aggregate lays its output out as group expressions, `__grouping_id`
    // when there are grouping sets, then aggregates. Read it back by position,
    // into the order the plan lays out: a group key can be a call rather than a
    // column, so it cannot be named again here, and the CSE pass renames
    // aggregates later.
    let output: Vec<Expr> = df
        .schema()
        .columns()
        .into_iter()
        .map(Expr::Column)
        .collect();
    let num_group = group_exprs.len();
    let num_keys = pdb_plan.keys.len();
    let aggs_start = output.len() - num_std_aggs - pdb_plan.metrics.len();
    let select: Vec<Expr> = pdb_plan
        .columns()
        .map(|column| {
            let position = match column {
                PdbAggColumn::GroupKey(i) => i,
                PdbAggColumn::Key(i) => num_group + i,
                PdbAggColumn::GroupingId => num_group + num_keys,
                PdbAggColumn::StdAgg(i) => aggs_start + i,
                PdbAggColumn::Metric(i) => aggs_start + num_std_aggs + i,
            };
            output[position].clone()
        })
        .collect();
    df.select(select)
}

/// Tantivy compares `missing` with the terms as text, so only the stored
/// spelling of a `uuid` is the same key.
fn is_uuid_term(missing: &Key) -> bool {
    let Key::Str(s) = missing else {
        return false;
    };
    uuid_term_to_bytes(s.as_bytes())
        .and_then(|bytes| uuid_bytes_to_term(&bytes))
        .is_some_and(|term| term == *s)
}

/// `FixedSizeBinary` cannot hold a `missing` that is not a `uuid`, so such a
/// key groups on the `uuid` text, as Tantivy does.
fn uuid_as_text(field: &PdbAggFieldRef, missing: Option<&Key>) -> bool {
    field.field_type.is_uuid() && missing.is_some_and(|missing| !is_uuid_term(missing))
}

/// The Arrow type of a key or metric argument after its `missing` is applied.
pub(crate) fn pdb_value_type(field: &PdbAggFieldRef, missing: Option<&Key>) -> DataType {
    if uuid_as_text(field, missing) {
        DataType::Utf8View
    } else {
        field.field_type.arrow_data_type()
    }
}

/// The text the index stores for a `uuid`, from its 16 bytes.
fn uuid_text(bytes: Expr) -> Expr {
    let text = regexp_replace(
        encode(bytes, lit("hex")),
        lit("^(.{8})(.{4})(.{4})(.{4})(.{12})$"),
        lit(r"\1-\2-\3-\4-\5"),
        None,
    );
    Expr::Cast(Cast::new(Box::new(text), DataType::Utf8View))
}

/// A key or metric argument with its `missing` applied.
fn pdb_value_expr(column: Expr, field: &PdbAggFieldRef, missing: Option<&Key>) -> Expr {
    let column = if uuid_as_text(field, missing) {
        uuid_text(column)
    } else {
        column
    };
    match missing {
        None => column,
        Some(missing) => coalesce(vec![column, pdb_missing_lit(missing, field)]),
    }
}

/// The `missing` key as Tantivy reads it, before the cast to the column's type.
fn pdb_missing_literal(missing: &Key, field: &PdbAggFieldRef) -> ScalarValue {
    match missing {
        Key::Str(s) if field.field_type.is_uuid() && is_uuid_term(missing) => {
            let bytes = uuid_term_to_bytes(s.as_bytes()).expect("`is_uuid_term` parsed it");
            ScalarValue::FixedSizeBinary(UUID_BYTE_WIDTH, Some(bytes.to_vec()))
        }
        Key::Str(s) => ScalarValue::from(s.as_str()),
        Key::I64(v) => ScalarValue::from(*v),
        Key::U64(v) => ScalarValue::from(*v),
        // A timestamp column takes its literal as whole microseconds.
        Key::F64(v) if field.is_datetime() => ScalarValue::from(*v as i64),
        Key::F64(v) => ScalarValue::from(*v),
    }
}

/// The `missing` literal in the column's own Arrow type, so `coalesce` neither
/// widens the key column nor fails on a text column with a numeric literal.
fn pdb_missing_lit(missing: &Key, field: &PdbAggFieldRef) -> Expr {
    Expr::Cast(Cast::new(
        Box::new(lit(pdb_missing_literal(missing, field))),
        pdb_value_type(field, Some(missing)),
    ))
}

/// [`pdb_missing_lit`] as a value, for a key written over the NULL elements of
/// an array column once the `pdb_agg` accumulator has exploded it.
pub(crate) fn pdb_missing_scalar(missing: &Key, field: &PdbAggFieldRef) -> Result<ScalarValue> {
    pdb_missing_literal(missing, field).cast_to(&pdb_value_type(field, Some(missing)))
}

pub(crate) fn pdb_key_expr(key: &PdbKeySpec, plan: &RelNode) -> Expr {
    let column = make_plan_position_col_with(
        plan,
        key.field.plan_position,
        &key.field.field_name,
        key.field.is_array,
    );
    pdb_value_expr(column, &key.field, key.missing.as_ref())
}

/// A metric as an aggregate call: the function, its arguments, and the Arrow
/// `DataType` of its column argument (`None` for `DocCount` and `CappedCount`).
pub(crate) struct PdbMetricCall {
    pub udaf: Arc<AggregateUDF>,
    pub args: Vec<Expr>,
    pub arg0_type: Option<DataType>,
}

/// The aggregate call a metric runs as. `column` supplies the metric's field as
/// a column of the caller's plan. The function and the number of arguments
/// depend on the metric alone, so a caller that only needs those can pass any
/// expression for the column.
pub(crate) fn pdb_metric_call(
    metric: &PdbMetricSpec,
    column: impl FnOnce(&PdbAggFieldRef) -> Expr,
) -> PdbMetricCall {
    let (stat, field, missing) = match metric {
        PdbMetricSpec::DocCount { .. } => {
            return PdbMetricCall {
                udaf: count_udaf(),
                args: vec![lit(1)],
                arg0_type: None,
            };
        }
        PdbMetricSpec::CappedCount { up_to, .. } => {
            return PdbMetricCall {
                udaf: capped_count_udaf(),
                args: vec![lit(*up_to)],
                arg0_type: None,
            };
        }
        PdbMetricSpec::Stat {
            stat,
            field,
            missing,
            ..
        } => (stat, field, missing),
    };
    let column = pdb_value_expr(column(field), field, missing.as_ref());
    // A sum runs in f64 like Tantivy's, which also keeps an integer sum
    // from overflowing. Timestamps have no direct f64 cast.
    let as_f64 = |column: Expr| {
        let column = if field.is_datetime() {
            Expr::Cast(Cast::new(Box::new(column), DataType::Int64))
        } else {
            column
        };
        Expr::Cast(Cast::new(Box::new(column), DataType::Float64))
    };
    let raw_type = pdb_value_type(field, missing.as_ref());
    let (udaf, args, arg0_type) = match stat {
        PdbStat::Count => (count_udaf(), vec![column], raw_type),
        // NUMERIC takes the decimal accumulator the SQL aggregates use; the
        // assembler decodes its blob.
        PdbStat::Sum if field.field_type.is_numeric() => {
            let (udaf, args) = numeric_sum_func_with_args(column, &field.field_type);
            (udaf, args, raw_type)
        }
        PdbStat::Sum => (sum_udaf(), vec![as_f64(column)], DataType::Float64),
        PdbStat::Min => (min_udaf(), vec![column], raw_type),
        PdbStat::Max => (max_udaf(), vec![column], raw_type),
        // Tantivy's own sketch, salted by the column type the way a
        // segment collection is.
        PdbStat::Cardinality => (
            tantivy_cardinality_udaf(),
            vec![
                column,
                lit(ScalarValue::UInt8(Some(field.column_type().to_code()))),
            ],
            raw_type,
        ),
    };
    PdbMetricCall {
        udaf,
        args,
        arg0_type: Some(arg0_type),
    }
}

fn pdb_metric_expr(
    metric: &PdbMetricSpec,
    plan: &RelNode,
    pdb_filters: &HashMap<usize, Expr>,
) -> Expr {
    let call = pdb_metric_call(metric, |field| {
        make_plan_position_col(plan, field.plan_position, &field.field_name)
    });
    let expr = call.udaf.call(call.args);
    let (PdbMetricSpec::DocCount { entry_filter }
    | PdbMetricSpec::CappedCount { entry_filter, .. }
    | PdbMetricSpec::Stat { entry_filter, .. }) = metric;
    match entry_filter.and_then(|i| pdb_filters.get(&i)) {
        Some(filter) => with_filter(expr, filter.clone()),
        None => expr,
    }
}

/// `SUM` over a NUMERIC column: the scaled-Int64 or the decimal-bytes accumulator,
/// by storage. The `Numeric64` UDAFs take the scale as a plan literal so it
/// survives plan serialization for parallel and MPP execution; decimal-bytes
/// values are self-describing.
pub fn numeric_sum_func_with_args(
    col: Expr,
    field_type: &SearchFieldType,
) -> (Arc<AggregateUDF>, Vec<Expr>) {
    match field_type {
        SearchFieldType::Numeric64(_, scale) => {
            (numeric64_sum_udaf(), vec![col, lit(*scale as i32)])
        }
        _ => (numeric_bytes_sum_udaf(), vec![col]),
    }
}

fn numeric_sum(col: Expr, field_type: &SearchFieldType) -> Expr {
    let (udf, args) = numeric_sum_func_with_args(col, field_type);
    udf.call(args)
}

pub fn numeric_avg_func_with_args(
    col: Expr,
    field_type: &SearchFieldType,
) -> (Arc<AggregateUDF>, Vec<Expr>) {
    match field_type {
        SearchFieldType::Numeric64(_, scale) => {
            (numeric64_avg_udaf(), vec![col, lit(*scale as i32)])
        }
        _ => (numeric_bytes_avg_udaf(), vec![col]),
    }
}

/// `AVG` over a NUMERIC column; see [`numeric_sum`].
fn numeric_avg(col: Expr, field_type: &SearchFieldType) -> Expr {
    let (udf, args) = numeric_avg_func_with_args(col, field_type);
    udf.call(args)
}

/// Recursively lower a [`RelNode`] tree into a DataFusion [`DataFrame`] for AggregateScan.
///
/// Handles Scan, Join, Filter, and Unnest operators. Unlike JoinScan's variant, this:
/// - Does NOT handle LIMIT, ORDER BY, DISTINCT, or output projection
///   (those are handled by the aggregate layer above)
/// - Is single-threaded (no partitioning logic)
#[allow(clippy::too_many_arguments)]
fn build_relnode_df<'a>(
    ctx: &'a SessionContext,
    node: &'a RelNode,
    top_level_plan: &'a RelNode,
    custom_exprs: &'a [*mut pg_sys::Node],
    custom_scan_tlist: *mut pg_sys::List,
    expr_context: Option<*mut pg_sys::ExprContext>,
    explain_only: bool,
    mpp_manifests: Option<&'a [SearchIndexManifest]>,
) -> LocalBoxFuture<'a, Result<DataFrame>> {
    async move {
        match node {
            RelNode::Scan(source) => {
                let plan_position = source.plan_position;
                let df = build_source_df(
                    ctx,
                    source,
                    top_level_plan,
                    plan_position,
                    expr_context,
                    explain_only,
                    mpp_manifests,
                )
                .await?;
                let alias =
                    RelationAlias::new(source.scan_info.alias.as_deref()).execution(plan_position);
                Ok(df.alias(&alias)?)
            }
            RelNode::Join(join) => {
                let left_df = build_relnode_df(
                    ctx,
                    &join.left,
                    top_level_plan,
                    custom_exprs,
                    custom_scan_tlist,
                    expr_context,
                    explain_only,
                    mpp_manifests,
                )
                .await?;
                let right_df = build_relnode_df(
                    ctx,
                    &join.right,
                    top_level_plan,
                    custom_exprs,
                    custom_scan_tlist,
                    expr_context,
                    explain_only,
                    mpp_manifests,
                )
                .await?;

                let mut sources = join.left.sources();
                sources.extend(join.right.sources());
                build_join_df_with_filter(left_df, right_df, join, &sources, &[], &[])
            }
            RelNode::Filter(filter) => {
                let df = build_relnode_df(
                    ctx,
                    &filter.input,
                    top_level_plan,
                    custom_exprs,
                    custom_scan_tlist,
                    expr_context,
                    explain_only,
                    mpp_manifests,
                )
                .await?;

                let sources = filter.input.output_sources();

                // Translate custom_exprs (non-@@@ cross-table predicates) using
                // PredicateTranslator, mirroring JoinScan's scan_state.rs:562-576.
                // After setrefs, Vars in custom_exprs are INDEX_VAR references
                // that index into custom_scan_tlist. We need a mapper to resolve
                // them back to the correct DataFusion column names.
                let translated_exprs: Vec<_> = if custom_exprs.is_empty() {
                    Vec::new()
                } else {
                    let lateral_unnests = filter.input.lateral_unnests();
                    let mapper = AggregateIndexVarMapper {
                        sources: &sources,
                        custom_scan_tlist,
                        lateral_unnests,
                    };
                    let translator =
                        PredicateTranslator::new(&sources).with_mapper(Box::new(mapper));
                    custom_exprs
                        .iter()
                        .enumerate()
                        .map(|(i, &expr_node)| {
                            translator.translate(expr_node).ok_or_else(|| {
                                DataFusionError::Internal(format!(
                                    "Failed to translate aggregate custom expression at index {i}"
                                ))
                            })
                        })
                        .collect::<Result<_>>()?
                };

                apply_join_level_filter(
                    df,
                    &filter.predicate,
                    &translated_exprs,
                    &mut 0,
                    &sources,
                    /* handle_mark = */ false,
                )
            }
            RelNode::Unnest(unnest) => {
                let df = build_relnode_df(
                    ctx,
                    &unnest.input,
                    top_level_plan,
                    custom_exprs,
                    custom_scan_tlist,
                    expr_context,
                    explain_only,
                    mpp_manifests,
                )
                .await?;
                apply_relnode_unnest(df, unnest)
            }
        }
    }
    .boxed_local()
}

/// Maps INDEX_VAR references (from setrefs-transformed custom_exprs) back to
/// DataFusion column names. In the aggregate scan, custom_scan_tlist mirrors
/// the plan's targetlist (plus any Vars we added for predicates), and INDEX_VAR
/// varattno indexes into it. We resolve each Var by looking up the original
/// (rti, attno) from custom_scan_tlist and finding the corresponding source.
struct AggregateIndexVarMapper<'a> {
    sources: &'a [&'a JoinSource],
    custom_scan_tlist: *mut pg_sys::List,
    lateral_unnests: Vec<&'a LateralUnnestInfo>,
}

impl<'a> AggregateIndexVarMapper<'a> {
    /// Resolve INDEX_VAR references to the Var's original `(rti, attno)`.
    fn original_var(
        &self,
        varno: pg_sys::Index,
        varattno: pg_sys::AttrNumber,
    ) -> Option<(pg_sys::Index, pg_sys::AttrNumber)> {
        if varno == pg_sys::INDEX_VAR as pg_sys::Index {
            // INDEX_VAR: look up the original Var from custom_scan_tlist.
            // varattno is 1-indexed into the target list.
            let tlist =
                unsafe { pgrx::PgList::<pg_sys::TargetEntry>::from_pg(self.custom_scan_tlist) };
            let idx = (varattno - 1) as usize;
            let te = unsafe { &*tlist.get_ptr(idx)? };
            if unsafe { (*te.expr).type_ } != pg_sys::NodeTag::T_Var {
                return None;
            }
            let var = unsafe { &*(te.expr as *mut pg_sys::Var) };
            Some((var.varno as pg_sys::Index, var.varattno))
        } else {
            Some((varno, varattno))
        }
    }

    fn numeric_field_type(
        &self,
        varno: pg_sys::Index,
        varattno: pg_sys::AttrNumber,
    ) -> Option<SearchFieldType> {
        let (rti, attno) = self.original_var(varno, varattno)?;
        let source = self.sources.iter().find(|s| s.contains_rti(rti))?;
        source.numeric_field_type(attno)
    }

    fn resolve_column(&self, varno: pg_sys::Index, varattno: pg_sys::AttrNumber) -> Option<Expr> {
        let (rti, attno) = self.original_var(varno, varattno)?;

        if let Some(unnest_info) = self
            .lateral_unnests
            .iter()
            .find(|u| u.function_rti.0 == rti)
        {
            let source = self
                .sources
                .iter()
                .find(|s| s.contains_rti(unnest_info.source_rti.0))?;
            let alias = RelationAlias::new(source.scan_info.alias.as_deref())
                .execution(source.plan_position);
            return Some(datafusion::logical_expr::col(format!(
                "{}_{}",
                alias, unnest_info.field_name
            )));
        }

        let source = self.sources.iter().find(|s| s.contains_rti(rti))?;
        let field_name = source.column_name(attno)?;
        if self
            .lateral_unnests
            .iter()
            .any(|u| source.contains_rti(u.source_rti.0) && u.field_name == field_name)
        {
            let alias = RelationAlias::new(source.scan_info.alias.as_deref())
                .execution(source.plan_position);
            Some(datafusion::logical_expr::col(format!(
                "{alias}_{field_name}"
            )))
        } else {
            Some(make_source_col(source, &field_name))
        }
    }
}

impl<'a> ColumnMapper for AggregateIndexVarMapper<'a> {
    fn map_var(&self, varno: pg_sys::Index, varattno: pg_sys::AttrNumber) -> Option<Expr> {
        // NUMERIC fast fields are storage-encoded, so native operators would read
        // scaled integers. Refuse them so the `PgExprUdf` fallback decodes them.
        if self.numeric_field_type(varno, varattno).is_some() {
            return None;
        }
        self.resolve_column(varno, varattno)
    }

    fn udf_input(
        &self,
        varno: pg_sys::Index,
        varattno: pg_sys::AttrNumber,
    ) -> Option<(Expr, InputDecode)> {
        let field_type = self.numeric_field_type(varno, varattno)?;
        let decode = InputDecode::StorageEncoded {
            is_avg: false,
            field_type: Some(field_type),
        };
        Some((self.resolve_column(varno, varattno)?, decode))
    }
}

/// Context for the **exec phase** — translating a [`FilterExpr`] IR into a
/// DataFusion [`Expr`].
///
/// HAVING provides `targetlist` and `plan` for resolving `AggRef`/`GroupRef`;
/// FILTER provides `plan` (a `RelNode` tree) for resolving `ColumnRef`.
///
/// This is distinct from the build-phase context in `datafusion_build.rs`,
/// which carries raw planner `JoinAggSource`s instead of a `RelNode` tree.
pub struct FilterExprExecContext<'a> {
    pub targetlist: Option<&'a JoinAggregateTargetList>,
    pub plan: Option<&'a RelNode>,
}

impl FilterExpr {
    /// Translate this expression to a DataFusion `Expr`.
    ///
    /// Used for both HAVING (pass `targetlist`) and per-aggregate FILTER (pass `plan`).
    pub fn to_datafusion(&self, ctx: &FilterExprExecContext<'_>) -> Option<Expr> {
        use datafusion::logical_expr::Operator;

        match self {
            FilterExpr::AggRef(idx) => {
                let tl = ctx.targetlist?;
                if *idx < tl.aggregates.len() {
                    Some(Expr::Column(Column::new_unqualified(
                        tl.aggregate_name(*idx),
                    )))
                } else {
                    None
                }
            }
            FilterExpr::GroupRef(idx) => {
                let tl = ctx.targetlist?;
                let plan = ctx.plan?;
                (*idx < tl.group_columns.len()).then(|| {
                    Expr::Column(TopKSortTarget::GroupColumn(*idx).resolve_sort_column(tl, plan))
                })
            }
            FilterExpr::ColumnRef(ColumnRef {
                plan_position,
                field_name,
                ..
            }) => {
                let plan = ctx.plan?;
                Some(make_plan_position_col(plan, *plan_position, field_name))
            }
            FilterExpr::SearchTag {
                plan_position,
                predicate,
            } => {
                // Same lookup as `translate_join_level_expr`: the scan emits one
                // boolean column per tagged query, matched by query equality.
                let source = ctx.plan?.source_at_plan_position(*plan_position)?;
                let crate::scan::ScanMode::Tagged { local_queries, .. } = &source.scan_info.mode
                else {
                    return None;
                };
                let tagged = local_queries
                    .iter()
                    .find(|tq| tq.query == predicate.query)?;
                Some(col(&tagged.tag_name))
            }
            FilterExpr::LitInt(v) => Some(lit(*v)),
            FilterExpr::LitFloat(v) => Some(lit(*v)),
            FilterExpr::LitDecimal { value, scale } => Some(lit(ScalarValue::Decimal128(
                Some(value.parse().ok()?),
                38,
                *scale,
            ))),
            FilterExpr::LitBool(v) => Some(lit(*v)),
            FilterExpr::LitString(v) => Some(lit(v.clone())),
            FilterExpr::LitUuid(v) => Some(lit(ScalarValue::FixedSizeBinary(
                UUID_BYTE_WIDTH,
                Some(v.to_vec()),
            ))),
            FilterExpr::BinOp { left, op, right } => {
                let l = left.to_datafusion(ctx)?;
                let r = right.to_datafusion(ctx)?;
                let df_op = match op {
                    CompareOp::Eq => Operator::Eq,
                    CompareOp::NotEq => Operator::NotEq,
                    CompareOp::Lt => Operator::Lt,
                    CompareOp::LtEq => Operator::LtEq,
                    CompareOp::Gt => Operator::Gt,
                    CompareOp::GtEq => Operator::GtEq,
                };
                Some(Expr::BinaryExpr(datafusion::logical_expr::BinaryExpr::new(
                    Box::new(l),
                    df_op,
                    Box::new(r),
                )))
            }
            FilterExpr::And(children) => {
                let exprs: Vec<Expr> = children
                    .iter()
                    .map(|c| c.to_datafusion(ctx))
                    .collect::<Option<Vec<Expr>>>()?;
                let mut result = exprs.into_iter();
                let first = result.next()?;
                Some(result.fold(first, |acc, e| acc.and(e)))
            }
            FilterExpr::Or(children) => {
                let exprs: Vec<Expr> = children
                    .iter()
                    .map(|c| c.to_datafusion(ctx))
                    .collect::<Option<Vec<Expr>>>()?;
                let mut result = exprs.into_iter();
                let first = result.next()?;
                Some(result.fold(first, |acc, e| acc.or(e)))
            }
            FilterExpr::Not(inner) => {
                let e = inner.to_datafusion(ctx)?;
                Some(Expr::Not(Box::new(e)))
            }
            FilterExpr::IsNull(inner) => {
                let e = inner.to_datafusion(ctx)?;
                Some(e.is_null())
            }
            FilterExpr::IsNotNull(inner) => {
                let e = inner.to_datafusion(ctx)?;
                Some(e.is_not_null())
            }
        }
    }
}

/// Build a DataFusion [`DataFrame`] for a single scan source.
async fn build_source_df(
    ctx: &SessionContext,
    source: &JoinSource,
    plan: &RelNode,
    plan_position: usize,
    expr_context: Option<*mut pg_sys::ExprContext>,
    explain_only: bool,
    mpp_manifests: Option<&[SearchIndexManifest]>,
) -> Result<DataFrame> {
    let scan_info = source.scan_info.clone();
    let alias = RelationAlias::new(scan_info.alias.as_deref()).execution(plan_position);
    let fields: Vec<WhichFastField> = source
        .scan_info
        .fields
        .iter()
        .map(|f| f.field.clone())
        .collect();

    // MPP-aware provider setup. Every source gets its segments sliced across PG
    // parallel workers via `parallel_state.checkout_segment_for_source(plan_position)`
    // when this is an MPP plan.
    let is_mpp = mpp_manifests.is_some() || ctx.state().config().target_partitions() > 1;
    let source_idx = is_mpp.then_some(plan_position);
    let mut provider = PgSearchTableProvider::new(scan_info, fields.clone(), source_idx);
    // The leader claims segments out of the DSM pool the same manifests populate, so its own
    // reader is built from the source's manifest. This plan never crosses the codec that
    // injects the manifest for JoinScan, so do it here.
    if let Some(manifests) = mpp_manifests {
        let manifest = manifests.get(plan_position).unwrap_or_else(|| {
            panic!(
                "missing captured manifest for aggregate source at plan_position {plan_position}"
            )
        });
        provider.set_manifest(manifest.clone());
    }
    if let crate::scan::ScanMode::Tagged { local_queries, .. } = &source.scan_info.mode {
        for tq in local_queries {
            provider.add_match_tag_column(&tq.tag_name);
        }
    }
    // Thread `expr_context` for per-row HeapFilter evaluation. Runtime Postgres expressions
    // and parameters are pre-solved before `build_join_aggregate_plan` enters `block_on`.
    provider.set_expr_context(expr_context);
    provider.set_explain_only(explain_only);

    // Strings leave the scan deferred, so the placement rule can put each half of their
    // lookup where it pays and the aggregate can group on term ordinals. Visibility stays in
    // the scan: a post-join check trades one check per scanned row for one per joined row,
    // and nothing models when that pays.
    let mut required_early: crate::api::HashSet<String> = Default::default();
    for jk in plan.join_keys() {
        if source.contains_rti(jk.outer_rti)
            && let Some(col) = source.column_name(jk.outer_attno)
        {
            required_early.insert(col);
        }
        if source.contains_rti(jk.inner_rti)
            && let Some(col) = source.column_name(jk.inner_attno)
        {
            required_early.insert(col);
        }
    }
    for (rti, attno) in plan.filter_input_vars() {
        if source.contains_rti(rti)
            && let Some(col) = source.column_name(attno)
        {
            required_early.insert(col);
        }
    }
    let display_alias =
        RelationAlias::new(source.scan_info.alias.as_deref()).display(plan_position);

    // A distinct vector scan's key is read at the scan, so rows reach the aggregate with values
    // that compare across segments.
    if let Some(crate::api::OrderByFeature::VectorDistance {
        distinct_by: Some(key),
        ..
    }) = source
        .scan_info
        .vector_order_by
        .as_ref()
        .map(|ob| &ob.feature)
    {
        required_early.insert(key.field.to_string());
    }
    provider.set_score_alias(&ScoreColumn::new(&display_alias).to_string());
    provider.set_vector_score_alias(&VectorScoreColumn::new(&display_alias).to_string());
    provider.configure_deferred_outputs(&required_early, crate::scan::VisibilityMode::Eager);

    let df = register_source_table(ctx, alias.as_str(), provider).await?;

    // Select fields AND ensure CTID is aliased consistently with JoinScan
    let mut exprs = Vec::new();
    for df_field in df.schema().fields().iter() {
        let name = df_field.name();
        let expr = match fields.iter().find(|w| w.name() == *name) {
            Some(WhichFastField::Ctid) => {
                make_col(alias.as_str(), name).alias(CtidColumn::new(plan_position).to_string())
            }
            _ => make_col(alias.as_str(), name),
        };
        exprs.push(expr);
    }

    if exprs.is_empty() {
        // No fields at all — this can happen for COUNT(*) where no columns are
        // referenced from this source. Return the raw DataFrame.
        Ok(df)
    } else {
        df.select(exprs)
    }
}

pub(super) fn is_lateral_unnest(plan: &RelNode, plan_position: usize, field_name: &str) -> bool {
    let Some(source) = plan.source_at_plan_position(plan_position) else {
        return false;
    };
    plan.lateral_unnests()
        .iter()
        .any(|u| source.contains_rti(u.source_rti.0) && u.field_name == field_name)
}

/// Build a DataFusion column expression for a targetlist ref by its
/// previously-resolved `plan_position`.
fn make_plan_position_col_with(
    plan: &RelNode,
    plan_position: usize,
    field_name: &str,
    is_unnested: bool,
) -> Expr {
    let source = plan
        .source_at_plan_position(plan_position)
        .unwrap_or_else(|| panic!("no source at plan_position {plan_position}"));
    let alias =
        RelationAlias::new(source.scan_info.alias.as_deref()).execution(source.plan_position);
    if is_unnested {
        col(format!("{alias}_{field_name}"))
    } else {
        make_col(&alias, field_name)
    }
}

pub(crate) fn make_plan_position_col(
    plan: &RelNode,
    plan_position: usize,
    field_name: &str,
) -> Expr {
    make_plan_position_col_with(
        plan,
        plan_position,
        field_name,
        is_lateral_unnest(plan, plan_position, field_name),
    )
}

/// Replace an `Expr::AggregateFunction` with the same call but `distinct=true`.
/// Non-aggregate-function expressions are returned unchanged.
fn with_distinct(expr: Expr) -> Expr {
    match expr {
        Expr::AggregateFunction(af) => Expr::AggregateFunction(AggregateFunction::new_udf(
            af.func,
            af.params.args,
            true,
            af.params.filter,
            af.params.order_by,
            af.params.null_treatment,
        )),
        other => other,
    }
}

/// Replace an `Expr::AggregateFunction` with the same call but `filter=Some(...)`.
/// Non-aggregate-function expressions are returned unchanged.
fn with_filter(expr: Expr, filter: Expr) -> Expr {
    match expr {
        Expr::AggregateFunction(af) => Expr::AggregateFunction(AggregateFunction::new_udf(
            af.func,
            af.params.args,
            af.params.distinct,
            Some(Box::new(filter)),
            af.params.order_by,
            af.params.null_treatment,
        )),
        other => other,
    }
}

fn arithmetic_expr(expr: &str, column: Expr) -> Result<Expr> {
    // Planning admitted exactly one Var and bound it to this column.
    struct Input(Expr);
    impl ColumnMapper for Input {
        fn map_var(&self, _: pg_sys::Index, _: pg_sys::AttrNumber) -> Option<Expr> {
            Some(self.0.clone())
        }
    }
    unsafe { translate_pg_node_string(expr, &[], Box::new(Input(column)), "aggregate arithmetic") }
}

/// Build a DataFusion column expression for an aggregate's first field reference.
fn agg_field_col(agg: &JoinAggregateEntry, plan: &RelNode) -> Result<Expr> {
    let r = agg.field_refs.first().ok_or_else(|| {
        DataFusionError::Internal("non-COUNT(*) aggregate must have a field reference".to_string())
    })?;
    let column = make_plan_position_col(plan, r.plan_position, &r.field_name);
    match &r.arithmetic {
        Some(expr) => arithmetic_expr(expr, column),
        None => Ok(column),
    }
}

/// Convert aggregate ORDER BY entries to DataFusion `Sort` expressions.
fn agg_order_by_exprs(order_by: &[AggOrderByEntry], plan: &RelNode) -> Vec<Sort> {
    order_by
        .iter()
        .map(|entry| {
            Sort::new(
                make_plan_position_col(plan, entry.plan_position, &entry.field_name),
                entry.direction.is_asc(),
                entry.direction.is_nulls_first(),
            )
        })
        .collect()
}

/// Build DataFusion column expressions for all of an aggregate's field references.
/// Used for multi-column DISTINCT (e.g. `COUNT(DISTINCT col1, col2)`).
fn agg_field_cols(agg: &JoinAggregateEntry, plan: &RelNode) -> Result<Vec<Expr>> {
    agg.field_refs
        .iter()
        .map(|r| Ok(make_plan_position_col(plan, r.plan_position, &r.field_name)))
        .collect()
}
