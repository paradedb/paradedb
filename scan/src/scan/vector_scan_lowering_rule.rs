// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.
#![allow(rustdoc::private_intra_doc_links)]

//! Physical optimizer rule (`VectorScanLoweringRule`) that lowers vector [`PgSearchScanPlan`]
//! leaves not already claimed by [`RankJoinRule`] into concrete vector execution operators:
//!
//! 1. Top-K vector queries under `SortExec(fetch=K)` (primary `ORDER BY pdb.vector_score DESC
//!    NULLS LAST`): lowered into two-pass [`VectorClusterScanExec`] + [`VectorScoreExec`]
//!    (`VectorScoreMode::TwoPass`), placing `VectorClusterScanExec` on the probe (right) side of
//!    every `HashJoinExec` along the spine and `VectorScoreExec` above joins, visibility checks,
//!    and non-score filters.
//! 2. Remaining vector scans (non-Top-K `ORDER BY`, `ASC`/`NULLS FIRST`, secondary vector sort
//!    keys, BM25 `pdb.score()` + vector on the same table, window functions, or nullable
//!    outer-join sides): lowered into a standard scan emitting `doc_address` wrapped in exact
//!    [`VectorScoreExec`] (`VectorScoreMode::Exact`).
//!
//! # Why Separate From `RankJoinRule` (and Why `PartitionMode::Partitioned` Is Preserved)
//!
//! [`RankJoinRule`] rewrites single-stage co-located Top-K plans (`RankJoinExec` and ordered
//! `lazy_sort` probe joins), which must keep their join and leaf scan inside one MPP stage
//! (`PartitionMode::Partitioned` only when range co-partitioned, otherwise
//! `PartitionMode::CollectLeft`).
//!
//! By contrast, two-pass `VectorClusterScanExec` + `VectorScoreExec` emits unordered batches into
//! a standard `HashJoinExec` + `SortExec(TopK)` pipeline:
//! - It does NOT rely on probe-order preservation across `HashJoinExec`.
//! - It CAN execute `HashJoinExec` in `PartitionMode::Partitioned` across `NetworkShuffleExec`,
//!   splitting large build sides (e.g. millions of rows) across workers instead of duplicating the
//!   build hash table on every worker under `CollectLeft`.
//! - `VectorScoreExec` propagates the Top-K threshold `T` back to `VectorClusterScanExec` across
//!   stage boundaries via `DynamicFilterPhysicalExpr` (`upper_threshold_filter`, registered with
//!   `DynamicFilterMergePolicy::IntersectOnUpdate`).
//!
//! Therefore, `VectorScanLoweringRule` runs right after [`RankJoinRule`] (and before
//! `EnsureRequirements`) and preserves `JoinSelection`'s / `RangeCoPartitionedJoinRule`'s
//! `PartitionMode` decision rather than forcing `CollectLeft`. When swapping a vector leaf from
//! the build (left) side to the probe (right) side of a `HashJoinExec`, it re-evaluates the
//! `CollectLeft` vs `Partitioned` threshold against the new build side (`join.right()`).
//!
//! [`RankJoinRule`]: crate::scan::rank_join_rule::RankJoinRule

use std::sync::Arc;

use datafusion::common::Result;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::logical_expr::JoinType;
use datafusion::physical_expr::LexOrdering;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::projection::ProjectionExpr;
use datafusion::physical_expr::utils::collect_columns;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::joins::{HashJoinExec, PartitionMode};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::{ExecutionPlan, replace_children_if_necessary};

use crate::api::FieldName;
use crate::postgres::customscan::joinscan::VectorScoreColumn;
use crate::postgres::customscan::joinscan::range_partitioning_rule::is_hash_join_range_co_partitioned;
use crate::postgres::customscan::joinscan::visibility_filter::VisibilityFilterExec;
use crate::scan::ScanMode;
use crate::scan::execution_plan::{PgSearchScanPlan, TopKSelectivity};
use crate::scan::rank_join_rule::{
    any_scan, estimate_subtree_selectivity, join_schema_left_len, scan_has_bm25_score,
};
use crate::scan::tantivy_decode_exec::TantivyDecodeExec;
use crate::scan::tantivy_fetch_exec::TantivyFetchExec;
use crate::scan::vector_cluster_scan_exec::{UpstreamFilterShape, VectorClusterScanExec};
use crate::scan::vector_score_exec::{
    DocAddressRetention, ExactScorePlacement, VectorScoreExec, VectorScoreMode,
};

/// Physical optimizer rule that lowers vector `PgSearchScanPlan` leaves not claimed by
/// `RankJoinRule` into two-pass `VectorClusterScanExec` + `VectorScoreExec` or exact
/// `VectorScoreExec`.
#[derive(Debug, Default)]
pub struct VectorScanLoweringRule;

impl VectorScanLoweringRule {
    pub fn new() -> Self {
        Self
    }
}

impl PhysicalOptimizerRule for VectorScanLoweringRule {
    fn name(&self) -> &str {
        "VectorScanLoweringRule"
    }

    fn schema_check(&self) -> bool {
        true
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        if !any_scan(&plan, |s| s.vector_order_by().is_some()) {
            return Ok(plan);
        }

        // Pass 1: lower eligible Top-K vector spines under `SortExec(fetch=K)` into two-pass
        // `VectorClusterScanExec` + `VectorScoreExec`, preserving `PartitionMode::Partitioned`
        // for large non-co-partitioned joins.
        let rewritten = plan
            .transform_down(|node| {
                let Some(sort_exec) = node.downcast_ref::<SortExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(k) = sort_exec.fetch() else {
                    return Ok(Transformed::no(node));
                };
                if !any_scan(sort_exec.input(), |s| {
                    s.vector_order_by().is_some()
                        && !s.lazy_sort().is_some_and(|ls| ls.ordering.is_some())
                }) {
                    return Ok(Transformed::no(node));
                }

                let Some(rewritten_input) = try_rewrite_two_pass_vector_join(
                    sort_exec.input(),
                    sort_exec.expr(),
                    k.max(1),
                    config,
                )?
                else {
                    return Ok(Transformed::no(node));
                };

                let new_sort =
                    replace_children_if_necessary(Arc::clone(&node), vec![rewritten_input])?;
                Ok(Transformed::new(new_sort, true, TreeNodeRecursion::Jump))
            })
            .map(|t| t.data)?;

        // Pass 2: any remaining vector `PgSearchScanPlan` that was not placed on a
        // `RankJoinExec`, `lazy_sort`, or two-pass `VectorClusterScanExec` spine (e.g.
        // `ORDER BY vec <=> q DESC`, secondary vector sort keys, unbounded `ORDER BY`, BM25
        // `pdb.score()` + vector on the same table, window functions, or nullable outer-join
        // sides) is lowered to a standard scan emitting `doc_address` wrapped in exact
        // `VectorScoreExec`.
        let rewritten = rewritten
            .transform_up(|node| {
                let Some(scan) = node.downcast_ref::<PgSearchScanPlan>() else {
                    return Ok(Transformed::no(node));
                };
                if scan.vector_order_by().is_none()
                    || scan.lazy_sort().is_some_and(|ls| ls.ordering.is_some())
                {
                    return Ok(Transformed::no(node));
                }
                let Some((
                    base_scan,
                    doc_addr_idx,
                    score_col_name,
                    vector_field,
                    query_vector,
                    source_idx,
                    reader,
                )) = scan.into_exact_vector_doc_address_scan()?
                else {
                    return Ok(Transformed::no(node));
                };
                let indexrelid = base_scan.indexrelid();
                let table_alias = base_scan.table_alias().to_string();
                let score_exec = VectorScoreExec::try_new(
                    Arc::new(base_scan),
                    indexrelid,
                    source_idx,
                    table_alias,
                    vector_field,
                    query_vector,
                    doc_addr_idx,
                    VectorScoreMode::Exact {
                        placement: ExactScorePlacement::ReplaceDocAddress,
                    },
                    score_col_name,
                    reader,
                )?;
                Ok(Transformed::yes(
                    Arc::new(score_exec) as Arc<dyn ExecutionPlan>
                ))
            })
            .map(|t| t.data)?;

        Ok(rewritten)
    }
}

/// Metadata returned up the probe spine when a leaf [`PgSearchScanPlan`] is rewritten into a
/// [`VectorClusterScanExec`].
struct TwoPassVectorLeafInfo {
    indexrelid: u32,
    source_idx: Option<usize>,
    table_alias: String,
    vector_field: FieldName,
    query_vector: Arc<[f32]>,
    score_col_name: String,
    reader: Option<crate::index::reader::index::SearchIndexReader>,
}

/// Rewrites a vector Top-K subtree under `SortExec(fetch=k)` into a two-pass plan:
/// `VectorClusterScanExec` at the vector leaf (always on the probe/right side of any
/// `HashJoinExec` with `coalesce_batches = false`), emitting `__vector_score_upper` +
/// `doc_address`, paired with [`VectorScoreExec`] placed above joins, visibility checks, and
/// non-score filters (and below `SortExec` / `FilterExec` referencing `pdb.vector_score` /
/// `ProjectionExec` / `TantivyDecodeExec` / `CoalescePartitionsExec`).
fn try_rewrite_two_pass_vector_join(
    node: &Arc<dyn ExecutionPlan>,
    required_ordering: &LexOrdering,
    k: usize,
    config: &ConfigOptions,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    let primary = &required_ordering[0];
    if !primary.options.descending || primary.options.nulls_first {
        return Ok(None);
    }
    let Some(score_col) = primary.expr.downcast_ref::<Column>() else {
        return Ok(None);
    };
    insert_vector_score_above_join_spine(node, score_col.index(), k, config)
}

/// Descends from `SortExec.input()` past operators that either consume `pdb.vector_score`
/// (`FilterExec` touching score, `ProjectionExec`) or sit above exact scoring
/// (`TantivyDecodeExec`, `TantivyFetchExec`, `CoalescePartitionsExec`), then inserts
/// [`VectorScoreExec`] right above the highest filter/visibility/join boundary.
fn insert_vector_score_above_join_spine(
    node: &Arc<dyn ExecutionPlan>,
    score_col_idx: usize,
    k: usize,
    config: &ConfigOptions,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    if node.is::<TantivyDecodeExec>()
        || node.is::<TantivyFetchExec>()
        || node.is::<CoalescePartitionsExec>()
    {
        let child = node.children()[0];
        let Some(new_child) =
            insert_vector_score_above_join_spine(child, score_col_idx, k, config)?
        else {
            return Ok(None);
        };
        return Ok(Some(replace_children_if_necessary(
            Arc::clone(node),
            vec![new_child],
        )?));
    }

    if let Some(proj) = node.downcast_ref::<ProjectionExec>() {
        let Some(proj_expr) = proj.expr().get(score_col_idx) else {
            return Ok(None);
        };
        let Some(in_col) = proj_expr.expr.downcast_ref::<Column>() else {
            return Ok(None);
        };
        let Some(new_child) =
            insert_vector_score_above_join_spine(proj.input(), in_col.index(), k, config)?
        else {
            return Ok(None);
        };
        return Ok(Some(replace_children_if_necessary(
            Arc::clone(node),
            vec![new_child],
        )?));
    }

    if let Some(filter) = node.downcast_ref::<FilterExec>() {
        let child_score_idx = match filter.projection().as_deref() {
            Some(proj) => match proj.get(score_col_idx) {
                Some(&idx) => idx,
                None => return Ok(None),
            },
            None => score_col_idx,
        };
        let filter_reads_score = collect_columns(filter.predicate())
            .iter()
            .any(|c| c.index() == child_score_idx);
        if filter_reads_score {
            // `FilterExec` evaluates a predicate on `pdb.vector_score`: `VectorScoreExec` must
            // run below `FilterExec` so the predicate sees exact scores.
            let Some(new_child) =
                insert_vector_score_above_join_spine(filter.input(), child_score_idx, k, config)?
            else {
                return Ok(None);
            };
            return Ok(Some(replace_children_if_necessary(
                Arc::clone(node),
                vec![new_child],
            )?));
        }
    }

    // Found the insertion point (above `VisibilityFilterExec`, non-score `FilterExec`,
    // `HashJoinExec`, or leaf): rewrite the spine below to `VectorClusterScanExec` and wrap with
    // `VectorScoreExec`.
    let orig_num_cols = node.schema().fields().len();
    let Some((rewritten_child, doc_address_col_idx, leaf_info)) = rewrite_vector_cluster_spine(
        node,
        score_col_idx,
        k,
        TopKSelectivity::ALL,
        UpstreamFilterShape::None,
        config,
    )?
    else {
        return Ok(None);
    };

    let retention = if rewritten_child.schema().fields().len() > orig_num_cols {
        debug_assert_eq!(doc_address_col_idx, orig_num_cols);
        DocAddressRetention::DropAfterScoring
    } else {
        DocAddressRetention::Keep
    };
    let score_exec = VectorScoreExec::try_new(
        rewritten_child,
        leaf_info.indexrelid,
        leaf_info.source_idx,
        leaf_info.table_alias,
        leaf_info.vector_field,
        leaf_info.query_vector,
        doc_address_col_idx,
        VectorScoreMode::TwoPass {
            upper_score_col_idx: score_col_idx,
            doc_address_retention: retention,
        },
        leaf_info.score_col_name,
        leaf_info.reader,
    )?;
    Ok(Some(Arc::new(score_exec)))
}

type VectorClusterSpineRewrite = (Arc<dyn ExecutionPlan>, usize, TwoPassVectorLeafInfo);

/// Selects the [`PartitionMode`] for a [`HashJoinExec`] whose inputs are being swapped so that
/// `join.right()` becomes the new build (left) side and the vector spine becomes the probe (right)
/// side.
///
/// Mirrors DataFusion's `JoinSelection` broadcast threshold check against the new build side
/// (`join.right()`), while preserving `PartitionMode::Partitioned` when inputs are range
/// co-partitioned.
fn select_swapped_join_partition_mode(
    join: &HashJoinExec,
    is_range_co_partitioned: bool,
    config: &ConfigOptions,
) -> Result<PartitionMode> {
    if is_range_co_partitioned {
        return Ok(PartitionMode::Partitioned);
    }
    if join.partition_mode() == &PartitionMode::Auto {
        return Ok(PartitionMode::Auto);
    }
    if config.execution.target_partitions <= 1 {
        return Ok(PartitionMode::CollectLeft);
    }
    #[allow(deprecated)]
    let stats = join.right().partition_statistics(None)?;
    let threshold_bytes = config.optimizer.hash_join_single_partition_threshold;
    let threshold_rows = config.optimizer.hash_join_single_partition_threshold_rows;
    let collect_left = match (
        stats.total_byte_size.get_value(),
        stats.num_rows.get_value(),
    ) {
        (Some(&bytes), _) if bytes >= threshold_bytes => false,
        (_, Some(&rows)) if rows >= threshold_rows => false,
        (None, None) => false,
        _ => true,
    };
    Ok(if collect_left {
        PartitionMode::CollectLeft
    } else {
        PartitionMode::Partitioned
    })
}

/// Rewrites the spine from `VectorScoreExec`'s child down to the vector `PgSearchScanPlan`,
/// converting the leaf to [`VectorClusterScanExec`], placing it on the probe (right) side of
/// every `HashJoinExec` (`coalesce_batches = false`), and threading `doc_address` up to the
/// insertion point while keeping all existing columns at their exact original positions.
fn rewrite_vector_cluster_spine(
    node: &Arc<dyn ExecutionPlan>,
    score_col_idx: usize,
    k: usize,
    upstream_selectivity: TopKSelectivity,
    upstream_filter_shape: UpstreamFilterShape,
    config: &ConfigOptions,
) -> Result<Option<VectorClusterSpineRewrite>> {
    if let Some(scan) = node.downcast_ref::<PgSearchScanPlan>() {
        // Leave scans already configured by `RankJoinRule` (standalone `lazy_sort` or explicit
        // `vector_join_probe_mode = 'lazy_topk'`) untouched.
        if scan.lazy_sort().is_some_and(|ls| ls.ordering.is_some()) {
            return Ok(None);
        }
        let Some(ob) = scan.vector_order_by() else {
            return Ok(None);
        };
        let Some((field, query, _)) = ob.as_vector_distance() else {
            return Ok(None);
        };
        if scan_has_bm25_score(scan)
            || !matches!(
                scan.scan_mode(),
                ScanMode::Standard { .. } | ScanMode::Tagged { .. }
            )
        {
            return Ok(None);
        }
        let schema = scan.schema();
        let Some(score_field) = schema.fields().get(score_col_idx) else {
            return Ok(None);
        };
        if !VectorScoreColumn::is_vector_score_column(score_field.name()) {
            return Ok(None);
        }
        let score_col_name = score_field.name().clone();
        let source_idx = {
            let guard = scan
                .core
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*guard {
                crate::scan::execution_plan::ExecutionState::Shared { scan_state, .. }
                | crate::scan::execution_plan::ExecutionState::RangePartitioned {
                    scan_state,
                    ..
                } => crate::postgres::customscan::mpp::run_on_main_thread(|token| {
                    scan_state.get(token).source_idx
                }),
                _ => None,
            }
        };
        let (cluster_scan, cols) = VectorClusterScanExec::from_pg_search_scan(
            scan,
            field.clone(),
            Arc::from(query),
            score_col_idx,
            k,
            upstream_selectivity,
            upstream_filter_shape,
        )?;
        let reader = cluster_scan.clone_reader();
        let info = TwoPassVectorLeafInfo {
            indexrelid: cluster_scan.indexrelid(),
            source_idx,
            table_alias: cluster_scan.table_alias().to_string(),
            vector_field: field.clone(),
            query_vector: Arc::clone(cluster_scan.query_vector()),
            score_col_name,
            reader,
        };
        return Ok(Some((
            Arc::new(cluster_scan),
            cols.doc_address_col_idx,
            info,
        )));
    }

    if let Some(vis) = node.downcast_ref::<VisibilityFilterExec>() {
        let child = vis.children()[0];
        let (child_score_idx, new_proj_opt) = match vis.projection() {
            Some(proj) => {
                let Some(&idx) = proj.get(score_col_idx) else {
                    return Ok(None);
                };
                (idx, Some(proj.to_vec()))
            }
            None => (score_col_idx, None),
        };
        let Some((new_child, child_doc_addr_idx, info)) = rewrite_vector_cluster_spine(
            child,
            child_score_idx,
            k,
            upstream_selectivity,
            upstream_filter_shape,
            config,
        )?
        else {
            return Ok(None);
        };
        let (rebuilt, out_doc_addr_idx) = match new_proj_opt {
            None => (
                replace_children_if_necessary(Arc::clone(node), vec![new_child])?,
                child_doc_addr_idx,
            ),
            Some(mut proj) => {
                let out_idx = match proj.iter().position(|&i| i == child_doc_addr_idx) {
                    Some(existing) => existing,
                    None => {
                        proj.push(child_doc_addr_idx);
                        proj.len() - 1
                    }
                };
                let rebuilt = VisibilityFilterExec::try_new(
                    new_child,
                    vis.plan_pos_oids().to_vec(),
                    vis.table_names().to_vec(),
                    Some(proj),
                )?;
                (Arc::new(rebuilt) as Arc<dyn ExecutionPlan>, out_idx)
            }
        };
        return Ok(Some((rebuilt, out_doc_addr_idx, info)));
    }

    if let Some(filter) = node.downcast_ref::<FilterExec>() {
        let child = filter.input();
        let (child_score_idx, new_proj_opt) = match filter.projection().as_deref() {
            Some(proj) => {
                let Some(&idx) = proj.get(score_col_idx) else {
                    return Ok(None);
                };
                (idx, Some(proj.to_vec()))
            }
            None => (score_col_idx, None),
        };
        if collect_columns(filter.predicate())
            .iter()
            .any(|c| c.index() == child_score_idx)
        {
            return Ok(None);
        }
        let Some((new_child, child_doc_addr_idx, info)) = rewrite_vector_cluster_spine(
            child,
            child_score_idx,
            k,
            upstream_selectivity,
            UpstreamFilterShape::HasUnpushedFilter,
            config,
        )?
        else {
            return Ok(None);
        };
        let (rebuilt, out_doc_addr_idx) = match new_proj_opt {
            None => (
                replace_children_if_necessary(Arc::clone(node), vec![new_child])?,
                child_doc_addr_idx,
            ),
            Some(mut proj) => {
                let out_idx = match proj.iter().position(|&i| i == child_doc_addr_idx) {
                    Some(existing) => existing,
                    None => {
                        proj.push(child_doc_addr_idx);
                        proj.len() - 1
                    }
                };
                let rebuilt = datafusion::physical_plan::filter::FilterExecBuilder::new(
                    Arc::clone(filter.predicate()),
                    new_child,
                )
                .apply_projection(Some(proj))?
                .build()?;
                (Arc::new(rebuilt) as Arc<dyn ExecutionPlan>, out_idx)
            }
        };
        return Ok(Some((rebuilt, out_doc_addr_idx, info)));
    }

    if let Some(proj) = node.downcast_ref::<ProjectionExec>() {
        let Some(score_pe) = proj.expr().get(score_col_idx) else {
            return Ok(None);
        };
        let Some(in_score_col) = score_pe.expr.downcast_ref::<Column>() else {
            return Ok(None);
        };
        let Some((new_child, child_doc_addr_idx, info)) = rewrite_vector_cluster_spine(
            proj.input(),
            in_score_col.index(),
            k,
            upstream_selectivity,
            upstream_filter_shape,
            config,
        )?
        else {
            return Ok(None);
        };
        let new_child_schema = new_child.schema();
        let mut exprs: Vec<ProjectionExpr> = proj.expr().to_vec();
        let upper_name = new_child_schema.field(in_score_col.index()).name().clone();
        exprs[score_col_idx] = ProjectionExpr::new(
            Arc::new(Column::new(&upper_name, in_score_col.index())),
            upper_name,
        );
        let out_doc_addr_idx = match exprs.iter().position(|pe| {
            pe.expr
                .downcast_ref::<Column>()
                .is_some_and(|c| c.index() == child_doc_addr_idx)
        }) {
            Some(existing) => existing,
            None => {
                let doc_name = new_child_schema.field(child_doc_addr_idx).name().clone();
                exprs.push(ProjectionExpr::new(
                    Arc::new(Column::new(&doc_name, child_doc_addr_idx)),
                    doc_name,
                ));
                exprs.len() - 1
            }
        };
        let rebuilt =
            Arc::new(ProjectionExec::try_new(exprs, new_child)?) as Arc<dyn ExecutionPlan>;
        return Ok(Some((rebuilt, out_doc_addr_idx, info)));
    }

    if node.is::<CoalescePartitionsExec>() {
        let Some((new_child, child_doc_addr_idx, info)) = rewrite_vector_cluster_spine(
            node.children()[0],
            score_col_idx,
            k,
            upstream_selectivity,
            upstream_filter_shape,
            config,
        )?
        else {
            return Ok(None);
        };
        let rebuilt = replace_children_if_necessary(Arc::clone(node), vec![new_child])?;
        return Ok(Some((rebuilt, child_doc_addr_idx, info)));
    }

    let Some(join) = node.downcast_ref::<HashJoinExec>() else {
        return Ok(None);
    };
    let unproj_score_idx = match join.projection.as_deref() {
        Some(proj) => match proj.get(score_col_idx) {
            Some(&idx) => idx,
            None => return Ok(None),
        },
        None => score_col_idx,
    };
    let old_left_len = join_schema_left_len(*join.join_type(), &join.left().schema());
    let vector_on_right = unproj_score_idx >= old_left_len;
    let is_range_co_partitioned = is_hash_join_range_co_partitioned(join)?;

    // Preserve `JoinSelection` / `RangeCoPartitionedJoinRule`'s partition mode when the vector
    // leaf is already on the probe (right) side, and re-evaluate against the new build side when
    // swapping inputs.
    let mode = if vector_on_right {
        *join.partition_mode()
    } else {
        select_swapped_join_partition_mode(join, is_range_co_partitioned, config)?
    };

    // A non-co-partitioned `PartitionMode::Partitioned` join runs behind a `NetworkShuffleExec`,
    // where `HashTableLookupExpr` cannot cross the stage boundary and only range bounds (or
    // bounded `InList` unions) reach `VectorClusterScanExec`. Mark it as having an unpushed
    // filter so `VectorClusterScanExec` disables premature RateAPS stopping and relies on `T`.
    let crosses_hash_shuffle = mode == PartitionMode::Partitioned && !is_range_co_partitioned;
    let child_filter_shape = if crosses_hash_shuffle
        || join.filter().is_some()
        || join.on().len() > 1
        || matches!(*join.join_type(), JoinType::LeftAnti | JoinType::RightAnti)
    {
        UpstreamFilterShape::HasUnpushedFilter
    } else if matches!(
        *join.join_type(),
        JoinType::Inner | JoinType::LeftSemi | JoinType::RightSemi
    ) {
        upstream_filter_shape.with_pushable_equi_join()
    } else {
        upstream_filter_shape
    };

    if vector_on_right {
        // Vector leaf is on the RIGHT (probe) side. Only rewrite when the right side is preserved.
        if !matches!(
            *join.join_type(),
            JoinType::Inner | JoinType::Right | JoinType::RightSemi | JoinType::RightAnti
        ) {
            return Ok(None);
        }
        let right_score_idx = unproj_score_idx - old_left_len;
        let child_sel = upstream_selectivity.and(estimate_subtree_selectivity(join.left()));
        let Some((new_right, right_doc_addr_idx, info)) = rewrite_vector_cluster_spine(
            join.right(),
            right_score_idx,
            k,
            child_sel,
            child_filter_shape,
            config,
        )?
        else {
            return Ok(None);
        };
        let unproj_doc_addr_idx = old_left_len + right_doc_addr_idx;
        let (new_proj, out_doc_addr_idx) = match join.projection.as_deref() {
            None => (None, unproj_doc_addr_idx),
            Some(proj) => {
                let mut p = proj.to_vec();
                let out_idx = match p.iter().position(|&i| i == unproj_doc_addr_idx) {
                    Some(existing) => existing,
                    None => {
                        p.push(unproj_doc_addr_idx);
                        p.len() - 1
                    }
                };
                (Some(p), out_idx)
            }
        };
        let new_join = join
            .builder()
            .with_new_children(vec![Arc::clone(join.left()), new_right])?
            .with_projection(new_proj)
            .with_partition_mode(mode)
            .with_coalesce_batches(false)
            .build_exec()?;
        Ok(Some((new_join, out_doc_addr_idx, info)))
    } else {
        // Vector leaf is on the LEFT (build) side. Swap inputs so `VectorClusterScanExec` sits on
        // the probe (right) side when the left side is preserved (`Inner`, `Left`, `LeftSemi`,
        // `LeftAnti`).
        if !matches!(
            *join.join_type(),
            JoinType::Inner | JoinType::Left | JoinType::LeftSemi | JoinType::LeftAnti
        ) {
            return Ok(None);
        }
        let child_sel = upstream_selectivity.and(estimate_subtree_selectivity(join.right()));
        let Some((new_left, left_doc_addr_idx, info)) = rewrite_vector_cluster_spine(
            join.left(),
            unproj_score_idx,
            k,
            child_sel,
            child_filter_shape,
            config,
        )?
        else {
            return Ok(None);
        };
        let new_left_width = new_left.schema().fields().len();
        let old_left_width = join.left().schema().fields().len();
        let left_delta = new_left_width.saturating_sub(old_left_width);
        let right_width = join.right().schema().fields().len();

        let (new_proj, out_doc_addr_idx) = match join.projection.as_deref() {
            Some(proj) => {
                // Shift any right-side column indices by `left_delta` since `new_left` grew by
                // the appended `doc_address` column, then include `left_doc_addr_idx`.
                let mut shifted: Vec<usize> = proj
                    .iter()
                    .map(|&idx| {
                        if idx < old_left_width {
                            idx
                        } else {
                            idx + left_delta
                        }
                    })
                    .collect();
                let out_idx = match shifted.iter().position(|&i| i == left_doc_addr_idx) {
                    Some(existing) => existing,
                    None => {
                        shifted.push(left_doc_addr_idx);
                        shifted.len() - 1
                    }
                };
                (Some(shifted), out_idx)
            }
            None => (None, left_doc_addr_idx),
        };

        let updated = join
            .builder()
            .with_new_children(vec![new_left, Arc::clone(join.right())])?
            .with_projection(new_proj)
            .with_coalesce_batches(false)
            .build()?;
        let swapped = updated.swap_inputs(mode)?;

        // When `join.projection` was `None` on `Inner` / `Left` and `new_left` appended
        // `doc_address` at `old_left_width`, `swap_inputs` wrapped the join in a `ProjectionExec`
        // outputting `[new_left..., old_right...]`, which shifts `old_right` columns by `+1`.
        // Move `doc_address` to the end (`old_left_width + right_width`) so all existing column
        // indices stay identical to the original join output!
        if join.projection.is_none()
            && left_delta > 0
            && matches!(*join.join_type(), JoinType::Inner | JoinType::Left)
            && let Some(proj_exec) = swapped.downcast_ref::<ProjectionExec>()
        {
            let mut exprs = proj_exec.expr().to_vec();
            let doc_expr = exprs.remove(left_doc_addr_idx);
            exprs.push(doc_expr);
            let final_idx = old_left_width + right_width;
            debug_assert_eq!(exprs.len() - 1, final_idx);
            let reordered = Arc::new(ProjectionExec::try_new(
                exprs,
                Arc::clone(proj_exec.input()),
            )?) as Arc<dyn ExecutionPlan>;
            return Ok(Some((reordered, final_idx, info)));
        }

        Ok(Some((swapped, out_doc_addr_idx, info)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_schema::{DataType, Field, Schema};
    use datafusion::common::stats::Precision;
    use datafusion::common::{NullEquality, Statistics};
    use datafusion::physical_plan::empty::EmptyExec;
    use datafusion::physical_plan::{
        DisplayAs, DisplayFormatType, PlanProperties, SendableRecordBatchStream,
    };
    use std::fmt;

    #[derive(Debug)]
    struct StatsPlan {
        inner: EmptyExec,
        stats: Statistics,
    }

    impl StatsPlan {
        fn new(schema: Arc<Schema>, rows: Precision<usize>, bytes: Precision<usize>) -> Self {
            Self {
                inner: EmptyExec::new(schema),
                stats: Statistics {
                    num_rows: rows,
                    total_byte_size: bytes,
                    column_statistics: vec![],
                },
            }
        }
    }

    impl DisplayAs for StatsPlan {
        fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "StatsPlan")
        }
    }

    impl ExecutionPlan for StatsPlan {
        fn name(&self) -> &str {
            "StatsPlan"
        }

        fn properties(&self) -> &Arc<PlanProperties> {
            self.inner.properties()
        }

        fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
            vec![]
        }

        fn apply_expressions(
            &self,
            _f: &mut dyn FnMut(
                &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
            ) -> Result<TreeNodeRecursion>,
        ) -> Result<TreeNodeRecursion> {
            Ok(TreeNodeRecursion::Continue)
        }

        fn with_new_children(
            self: Arc<Self>,
            _children: Vec<Arc<dyn ExecutionPlan>>,
        ) -> Result<Arc<dyn ExecutionPlan>> {
            Ok(self)
        }

        fn execute(
            &self,
            partition: usize,
            context: Arc<datafusion::execution::TaskContext>,
        ) -> Result<SendableRecordBatchStream> {
            self.inner.execute(partition, context)
        }

        #[allow(deprecated)]
        fn partition_statistics(&self, _partition: Option<usize>) -> Result<Arc<Statistics>> {
            Ok(Arc::new(self.stats.clone()))
        }
    }

    #[test]
    fn select_swapped_join_partition_mode_respects_thresholds_and_copartitioning() -> Result<()> {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
        let mut cfg = ConfigOptions::new();
        cfg.execution.target_partitions = 8;
        cfg.optimizer.hash_join_single_partition_threshold_rows = 131_072;
        cfg.optimizer.hash_join_single_partition_threshold = 1_048_576;

        let make_join = |right_rows: Precision<usize>,
                         right_bytes: Precision<usize>,
                         orig_mode: PartitionMode|
         -> Result<HashJoinExec> {
            let left: Arc<dyn ExecutionPlan> = Arc::new(StatsPlan::new(
                Arc::clone(&schema),
                Precision::Inexact(10_000_000),
                Precision::Absent,
            ));
            let right: Arc<dyn ExecutionPlan> =
                Arc::new(StatsPlan::new(Arc::clone(&schema), right_rows, right_bytes));
            HashJoinExec::try_new(
                left,
                right,
                vec![(
                    Arc::new(Column::new("id", 0)),
                    Arc::new(Column::new("id", 0)),
                )],
                None,
                &JoinType::Inner,
                None,
                orig_mode,
                NullEquality::NullEqualsNothing,
                false,
            )
        };

        // Small new build side -> CollectLeft.
        let small = make_join(
            Precision::Inexact(500),
            Precision::Absent,
            PartitionMode::Partitioned,
        )?;
        assert_eq!(
            select_swapped_join_partition_mode(&small, false, &cfg)?,
            PartitionMode::CollectLeft
        );

        // Large new build side (>= threshold_rows) -> Partitioned.
        let large = make_join(
            Precision::Inexact(2_400_000),
            Precision::Absent,
            PartitionMode::CollectLeft,
        )?;
        assert_eq!(
            select_swapped_join_partition_mode(&large, false, &cfg)?,
            PartitionMode::Partitioned
        );

        // Unknown stats on new build side -> Partitioned.
        let unknown = make_join(
            Precision::Absent,
            Precision::Absent,
            PartitionMode::CollectLeft,
        )?;
        assert_eq!(
            select_swapped_join_partition_mode(&unknown, false, &cfg)?,
            PartitionMode::Partitioned
        );

        // Byte-size threshold exceeded -> Partitioned even when row count is below row threshold.
        let wide = make_join(
            Precision::Inexact(1_000),
            Precision::Inexact(2_000_000),
            PartitionMode::CollectLeft,
        )?;
        assert_eq!(
            select_swapped_join_partition_mode(&wide, false, &cfg)?,
            PartitionMode::Partitioned
        );

        // Range co-partitioned -> always Partitioned even when small.
        assert_eq!(
            select_swapped_join_partition_mode(&small, true, &cfg)?,
            PartitionMode::Partitioned
        );

        // Single target partition -> CollectLeft even when large.
        let mut single_cfg = cfg.clone();
        single_cfg.execution.target_partitions = 1;
        assert_eq!(
            select_swapped_join_partition_mode(&large, false, &single_cfg)?,
            PartitionMode::CollectLeft
        );

        // Threshold = 0 forces Partitioned even on small inputs.
        let mut zero_thresh_cfg = cfg.clone();
        zero_thresh_cfg
            .optimizer
            .hash_join_single_partition_threshold_rows = 0;
        assert_eq!(
            select_swapped_join_partition_mode(&small, false, &zero_thresh_cfg)?,
            PartitionMode::Partitioned
        );

        // Verify `EmptyExec` has 1 partition so `StatsPlan` doesn't accidentally rely on anything.
        assert_eq!(
            small.properties().output_partitioning().partition_count(),
            1
        );
        Ok(())
    }
}
