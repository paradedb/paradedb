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

//! Physical optimizer rule (`RankJoinRule`) that rewrites eligible top-K scored
//! `HashJoinExec` nodes into [`RankJoinExec`] and configures leaf [`PgSearchScanPlan`]s
//! with [`LazySortConfig`].
//!
//! # Plan-Time Heuristics & Query Shapes
//!
//! `RankJoinRule` chooses between one-pass `HashJoinExec` (which scans in `DocId` order and
//! pushes a build-side dynamic filter) and pull-based [`RankJoinExec`] (`SA` expanding Top-K
//! windows + lazy `RA` `TermSetQuery` point lookups) using three gates:
//!
//! 1. **Gate 1 (Leaf `SA` / `RA` Eligibility)**:
//!    - Scored leaves (`OrderByFeature::Score`) must have at least one non-constant-score BM25
//!      query (`!SearchQueryInput::is_constant_score`) so Tantivy's `TopDocs` / Block-Max WAND
//!      collector can prune by score.
//!    - Vector-ordered leaves (`OrderByFeature::VectorDistance`, exposed as
//!      `pdb.vector_score({table})`) and non-score fast-field sorts (`OrderByFeature::Field`) are
//!      allowed when every join on the path from the root `RankJoinExec` to the leaf is
//!      single-sided (`LeftScore` or `RightScore`, across `Inner`, `LeftSemi`, `RightSemi`,
//!      `LeftMark`, or `RightMark` joins), and any secondary tie-breaker columns on the same leaf
//!      are sortable fast fields.
//!    - For `LeftMark` / `RightMark` joins beneath an enclosing pure-`OR` `FilterExec` (e.g.
//!      `j_tag OR __mark_0 [OR __mark_1 ...]`), [`MarkDisjunctionState`] tracks unobserved columns
//!      and propagates the disjunction arms down the preserved spine so each [`RankJoinExec`] can
//!      configure [`MarkEvalMode::Mark`] (`short_circuit` to skip `RA` probes when an earlier arm
//!      already holds, and `drop_unmatched` on the outermost mark join to drop unmatched rows
//!      before emission). Because `VisibilityFilterExec` above `FilterExec` (or an enclosing
//!      join above a child `FilterExec`) prevents DataFusion's `LimitPushdown` from pushing
//!      `fetch=K` into `FilterExec`, `cap_filter_batch_size` caps `FilterExec`'s output batch
//!      size to `K` along the pure-`SA` / probe spine.
//!    - When the root `HashJoinExec` has a pure-`OR` cross-table search tag filter
//!      (`ScanMode::Tagged`) and no mark joins, `try_elide_disjunctive_tags` attempts to strip the
//!      boolean `__<alias>_tag_<idx>` columns and convert the leaves to `ScanMode::Disjunctive` for
//!      two-sided score joins (falling back to the original `ScanMode::Tagged` subtree if the
//!      join is single-sided or fails any gate). A leaf's single-table `base_query` (for
//!      example a row-level security policy on an indexed column) is kept as a `0.0`-score
//!      filter on both `SA` and `RA`; a base that scores (`SearchQueryInput::is_pushdown_filter`
//!      refuses it), or one with heap filters, blocks the conversion.
//!
//! 2. **Gate 2 (Score Contribution Balance & Disjunctive Restriction)**:
//!    - When both sides contribute to the monotonic `ORDER BY` expression (`uses_left &&
//!      uses_right`), their maximum score swings `delta_l`, `delta_r` must satisfy
//!      `min(delta_l, delta_r) >= 0.20 * max(delta_l, delta_r)`
//!      ([`SCORE_BALANCE_THRESHOLD`]) so heavily lopsided expressions do not scan the weaker
//!      side to completion.
//!    - When `paradedb.rank_join_min_rows > 0`, two-sided `RankJoinExec` is restricted to
//!      tagless disjunctive (`ScanMode::Disjunctive`) subtrees (where `HashJoinExec` over
//!      `ScanMode::Tagged` would otherwise have to scan every row matching `base_query`),
//!      keeping conjunctive (`ScanMode::Standard`) two-sided joins on parallel `HashJoinExec`
//!      with dynamic filter pushdown.
//!
//! 3. **Gate 3 (Cardinality, Unscored Selectivity & Initial Window Scaling)**:
//!    - Requires `K <= 1,000` ([`MAX_RANK_JOIN_K`]), estimated rows `>=`
//!      `paradedb.rank_join_min_rows` on every joined input, and worst-case candidate survival
//!      `sa_survival >= threshold` across unscored (`RA`) inputs of single-sided (`NRJN`) joins
//!      (using disjunctive survival `P_any = 1 - (1 - sel_j) * prod_i (1 - sel_{c_i})` across
//!      `LeftMark` / `RightMark` chains, evaluated at the outermost mark join) and peer
//!      `base_query` filters of `ScanMode::Disjunctive` joins, where `threshold` is:
//!      - `paradedb.rank_join_unscored_selectivity_threshold` (default `0.08`,
//!        [`crate::gucs::UNSCORED_SELECTIVITY_THRESHOLD`]) for BM25/field and two-sided joins,
//!      - `paradedb.vector_rank_join_unscored_selectivity_threshold` (default `0.40`,
//!        [`crate::gucs::VECTOR_UNSCORED_SELECTIVITY_THRESHOLD`]) for single-sided vector joins
//!        with fixed-width keys or `< 1,000,000` estimated string/bytes build rows, capped back to
//!        `paradedb.rank_join_unscored_selectivity_threshold` when a string/bytes/dictionary join
//!        key's estimated build cardinality is `>= 1,000,000`
//!        ([`VECTOR_STRING_KEY_MAX_LAZY_SORT_BUILD_ROWS`]).
//!    - Scales each `SA` leaf's `initial_window` inversely by the product of its peer subtrees'
//!      [`RaSelectivity`] (and any `ScanMode::Tagged` selectivity) via
//!      [`TopKSelectivity::compute_initial_window`], excluding the leaf's own `base_query`
//!      because its `SA` scan already applies it.
//!    - When `RankJoinExec` is declined on a single-sided top-K join (e.g. when the unscored
//!      build side is selective below the effective threshold, or for
//!      `OrderByFeature::VectorDistance` when `K > 1,000` or `paradedb.enable_rank_join = false`),
//!      [`try_rewrite_lazy_sort_probe_join`] places the sorted branch on the probe (right) side of
//!      `HashJoinExec` (`PartitionMode::Partitioned` when range co-partitioned, or
//!      `PartitionMode::CollectLeft` otherwise), disables output batch coalescing
//!      (`with_coalesce_batches(false)`) on `HashJoinExec` along the probe spine, pushes any outer
//!      [`VisibilityFilterExec`] below the `HashJoinExec` onto its build and probe inputs
//!      (allowing `LimitPushdown` to push `fetch=K` directly into `HashJoinExec`), and configures
//!      the probe leaf scan with `LazySortConfig` (`LazyParallelMode::WorkerPool`).
//!    - For `OrderByFeature::Score` and `OrderByFeature::Field`, [`try_rewrite_lazy_sort_probe_join`]
//!      requires single-column equi-join keys along the probe spine whose probe leaf columns
//!      support dynamic filter pushdown (`TermSetQuery` / `TermPredicateQuery`) — plus, for
//!      `RightMark` / `LeftMark` joins, pushable local disjunct arms (`supports_disjunct_arm`) so
//!      the probe leaf compiles the enclosing `OR` disjunction into a Tantivy `BooleanQuery::union`
//!      — falling through to standard `HashJoinExec` + `SortExec(TopK)` otherwise. For
//!      `OrderByFeature::VectorDistance` (which has no non-`lazy_sort` scan fallback until
//!      <https://github.com/paradedb/paradedb/issues/7496>), Gate 3 keeps `RankJoinExec` when
//!      `sa_survival < threshold` unless the probe join keys support dynamic filter pushdown.
//!
//! # Why Physical-Time Optimization & Tag Elision (`ScanMode::Tagged` -> `ScanMode::Disjunctive`)
//!
//! During initial logical plan construction (`JoinScan::validate_and_build_clause` and
//! `build_source_df`), cross-table search predicates are always lowered to `ScanMode::Tagged`
//! with boolean match-tag columns (`__<alias>_tag_<idx>`) on each leaf `PgSearchTableProvider`.
//! Keeping search predicates as ordinary boolean tag columns throughout logical optimization
//! allows DataFusion's standard logical passes (`PushDownFilter`, `OuterJoinToInner`,
//! `SimplifyExpressions`, `OptimizeProjections`) to push, simplify, and project them uniformly
//! without committing to a join strategy before physical plan shape is known.
//!
//! Deciding whether a join subtree can use [`RankJoinExec`] (and whether a disjunctive tag
//! filter can be absorbed into `ScanMode::Disjunctive` leaf scans) depends on physical-plan
//! properties that only exist after physical planning:
//! - whether `TopKPushdown` produced a top-level `SortExec(fetch=K)` with `K <= 1,000`,
//! - the concrete `HashJoinExec` join tree, join keys, and `TantivyDecodeExec` placement, and
//! - the opened `SearchIndexReader` segment and selectivity estimates required by Gates 1-3.
//!
//! When a root `HashJoinExec` has a pure-`OR` cross-table tag `JoinFilter`, `RankJoinRule`
//! tentatively "undoes" the logical tag-column rewrite via [`try_elide_disjunctive_tags`]:
//! stripping the `__<alias>_tag_<idx>` columns from leaf scans and intermediate projections/joins,
//! removing the `JoinFilter`, and converting the leaves from `ScanMode::Tagged` to
//! `ScanMode::Disjunctive`. If the resulting candidate passes all rank-join eligibility gates,
//! it is rewritten to [`RankJoinExec`]; otherwise `RankJoinRule` falls back to the original
//! `ScanMode::Tagged` subtree so `HashJoinExec` (or a single-sided `NRJN` join) still evaluates
//! the boolean tag filter.
//!
//! # Optimizer Rule Ordering & MPP Co-Partitioning
//!
//! In `build_base_session` (`pg_search/src/postgres/customscan/joinscan/scan_state.rs`),
//! `RankJoinRule` is registered in the physical optimizer pipeline:
//! - *after* `LateMaterializationRule` and `RangeCoPartitionedJoinRule`, so deferred column
//!   decode nodes (`TantivyDecodeExec`) and range-partitioned join modes are already placed.
//!   Because `RankJoinExec` requires in-memory `DynamicFilterPhysicalExpr` RPC channels within
//!   each task and cross-stage dynamic filters are not yet supported (TODO:
//!   <https://github.com/paradedb/paradedb/issues/5559>,
//!   <https://github.com/paradedb/paradedb/issues/7242>), `subtree_join_partition_mode`
//!   selects `PartitionMode::Partitioned` (preserving `RangePartitioned` leaf scans for single-stage
//!   MPP execution) iff every `HashJoinExec` in the subtree was range co-partitioned on the same
//!   partition count (`> 1`); otherwise it falls back to `PartitionMode::CollectLeft` and collapses
//!   leaf scans to a single `Shared` partition;
//! - *before* `EnsureRequirements`, so `EnforceSorting` sees that `RankJoinExec` satisfies the
//!   `SortExec(fetch=K)` ordering and replaces `SortExec(fetch=K)` with `GlobalLimitExec(fetch=K)`
//!   (or `SortPreservingMergeExec(fetch=K)` over `LocalLimitExec(fetch=K)` when `Partitioned`);
//! - *before* `ProjectionPushdown` and `FilterPushdown` (post-optimization phase), so
//!   `ProjectionPushdown` embeds intermediate `ProjectionExec`s into `RankJoinExec` (via
//!   `try_swapping_with_projection`) and `RankJoinExec::gather_filters_for_pushdown` can push its
//!   `DynamicFilterPhysicalExpr` (`RankLookupPhysicalExpr`) down through nested `RankJoinExec`s
//!   to leaf `PgSearchScanPlan`s;
//! - *before* `DeferredPlacementRule`, so `make_fields_eager` can pull any secondary tie-breaker
//!   columns referenced by `RankJoinExec` into the leaf scans before final placement.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use arrow_array::{RecordBatch, RecordBatchOptions};
use arrow_schema::{DataType, Schema, SchemaRef, SortOptions};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode, TreeNodeRecursion};
use datafusion::common::{DataFusionError, JoinSide, NullEquality, Result, ScalarValue};
use datafusion::logical_expr::{ColumnarValue, JoinType, Operator};
use datafusion::physical_expr::expressions::{BinaryExpr, CastExpr, Column, Literal, TryCastExpr};
use datafusion::physical_expr::projection::ProjectionExpr;
use datafusion::physical_expr::utils::collect_columns;
use datafusion::physical_expr::{LexOrdering, PhysicalExpr, PhysicalSortExpr};
use datafusion::physical_expr_common::physical_expr::is_volatile;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::joins::utils::JoinFilter;
use datafusion::physical_plan::joins::{HashJoinExec, PartitionMode};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::{
    ExecutionPlan, ExecutionPlanProperties, Partitioning, replace_children_if_necessary,
};

use crate::api::{FieldName, OrderByFeature, OrderByInfo, SortDirection};
use crate::postgres::customscan::joinscan::range_partitioning_rule::is_hash_join_range_co_partitioned;
use crate::postgres::customscan::joinscan::visibility_filter::VisibilityFilterExec;
use crate::postgres::customscan::joinscan::{ScoreColumn, VectorScoreColumn};
use crate::query::SearchQueryInput;
use crate::scan::ScanMode;
use crate::scan::deferred_lookup::PhysicalDeferredField;
use crate::scan::execution_plan::{
    LazyParallelMode, LazySortConfig, PgSearchScanPlan, TopKSelectivity,
};
use crate::scan::rank_join_exec::{
    InputScorePair, MarkEvalMode, RankJoinExec, RankJoinInputs, RankJoinSortExprs, ScoreCombiner,
};
use crate::scan::tantivy_decode_exec::TantivyDecodeExec;
use crate::scan::tantivy_fetch_exec::TantivyFetchExec;

/// Maximum `LIMIT + OFFSET` (`K`) eligible for `RankJoinExec`.
const MAX_RANK_JOIN_K: usize = 1_000;

/// Minimum ratio `min(delta_l_max, delta_r_max) / max(delta_l_max, delta_r_max)`
/// required by Gate 2 so heavily lopsided two-sided score queries do not force `RankJoinExec`
/// to scan the weaker-scored input to completion.
const SCORE_BALANCE_THRESHOLD: f64 = 0.20;

/// Maximum estimated build-side rows on a string/bytes/dictionary join key before a single-sided
/// vector join caps `paradedb.vector_rank_join_unscored_selectivity_threshold` back to
/// `paradedb.rank_join_unscored_selectivity_threshold` so large string-dictionary decodes stay
/// on `RankJoinExec` rather than materializing millions of strings into a `HashJoinExec` build
/// side.
///
/// Revisit once <https://github.com/quickwit-oss/tantivy/issues/3298> reduces string dictionary
/// decode cost.
const VECTOR_STRING_KEY_MAX_LAZY_SORT_BUILD_ROWS: u64 = 1_000_000;

/// Physical optimizer rule that replaces top-K scored `HashJoinExec`s with `RankJoinExec`.
#[derive(Debug, Default)]
pub struct RankJoinRule;

impl RankJoinRule {
    pub fn new() -> Self {
        Self
    }
}

impl PhysicalOptimizerRule for RankJoinRule {
    fn name(&self) -> &str {
        "RankJoinRule"
    }

    fn schema_check(&self) -> bool {
        true
    }

    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let enable_rank_join = crate::gucs::enable_rank_join();
        let has_vector_order_by = any_scan(&plan, |s| s.vector_order_by().is_some());
        if !enable_rank_join && !has_vector_order_by {
            return Ok(plan);
        }
        let min_rows = crate::gucs::rank_join_min_rows();

        let rewritten = plan
            .transform_down(|node| {
                let Some(sort_exec) = node.downcast_ref::<SortExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(k) = sort_exec.fetch() else {
                    return Ok(Transformed::no(node));
                };
                if !has_vector_order_by && k == 0 {
                    return Ok(Transformed::no(node));
                };

                let Some(rewritten_input) = try_rewrite_under_sort(
                    sort_exec.input(),
                    sort_exec.expr(),
                    k.max(1),
                    min_rows,
                )?
                else {
                    return Ok(Transformed::no(node));
                };

                let new_sort =
                    replace_children_if_necessary(Arc::clone(&node), vec![rewritten_input])?;
                Ok(Transformed::new(new_sort, true, TreeNodeRecursion::Jump))
            })
            .map(|t| t.data)?;

        if any_scan(&rewritten, |s| {
            s.is_tagless_disjunctive() && s.lazy_sort().is_none()
        }) {
            return Err(DataFusionError::Internal(
                "RankJoinRule produced a ScanMode::Disjunctive scan without lazy_sort".to_string(),
            ));
        }

        // Until cluster-ordered `pdb.vector_score` scans with Top-K dynamic filter pushdown are
        // supported outside `TopDocs::order_by_similarity`
        // (<https://github.com/paradedb/paradedb/issues/7496>), a vector `ORDER BY` leaf must be
        // placed on the ordered `SA` / probe spine by this rule.
        if any_scan(&rewritten, |s| {
            s.vector_order_by().is_some() && s.lazy_sort().is_none_or(|ls| ls.ordering.is_none())
        }) {
            return Err(DataFusionError::Internal(
                "RankJoinRule could not configure lazy_sort for vector distance ORDER BY"
                    .to_string(),
            ));
        }

        Ok(rewritten)
    }
}

/// Reason why `RankJoinRule` declined to rewrite a score-ordered top-K join into `RankJoinExec`.
#[derive(Debug, Clone, PartialEq)]
pub enum RankJoinDeclineReason {
    /// `LIMIT + OFFSET` (`K`) exceeds `MAX_RANK_JOIN_K`.
    LimitExceedsMax { k: usize, max_k: usize },
    /// Cross-table `OR` leaf scan has a non-indexed heap filter alongside its tagged predicates.
    DisjunctiveLeafHasHeapFilter { table: String },
    /// Cross-table `OR` leaf scan combines its tagged predicates with a scored or disjunctive
    /// per-table `base_query` that `RankJoinExec` cannot evaluate as a `0.0`-score filter.
    DisjunctiveLeafBaseNotPushdownFilter { table: String },
    /// Cross-table search join filter is not a pure `OR` disjunction covering all tagged predicates.
    DisjunctiveFilterNotPureOr,
    /// Cross-table `OR` join has a single-sided score `ORDER BY` that omits `pdb.score(...)`
    /// from one or more joined sides.
    DisjunctiveSingleSidedScoreSort,
    /// `LeftMark`/`RightMark` join (`LEFT`/`RIGHT JOIN` with cross-table `OR`, or
    /// `OR EXISTS`/`OR IN`) sorts by `pdb.score(...)` whose search predicate is an `OR` arm
    /// (`ScanMode::Tagged`) rather than a required `AND` conjunct.
    MarkJoinDisjunctiveScoreSort,
    /// Cross-table `OR` join has a score `ORDER BY` (e.g. a positive constant offset
    /// `s_l + s_r + 1`) that fails disjunctive positivity
    /// (`f(s_l, s_r) > 0 <=> s_l > 0 || s_r > 0`).
    DisjunctiveCombinerNotPositive,
    /// Join operator or join type is not supported by `RankJoinExec`.
    UnsupportedJoinType(JoinType),
    /// Plan node above or inside the join subtree is not supported by `RankJoinExec`.
    UnsupportedPlanNode(String),
    /// Primary `ORDER BY` expression is not a supported monotonic score combination.
    UnsupportedScoreExpression,
    /// Join condition is not a column-to-column equi-join or join key cannot be routed to leaf
    /// `RA` index point lookups.
    UnsupportedJoinKeys,
    /// Two-sided conjunctive (`ScanMode::Standard`) score join stays on parallel `HashJoinExec`
    /// when `paradedb.rank_join_min_rows > 0`.
    ConjunctiveTwoSidedJoin,
    /// A scored leaf scan has only constant-score predicates (e.g. `pdb.all()`).
    ConstantScoreLeaf { table: String },
    /// Score contribution range on a two-sided score join is non-positive or non-finite.
    DegenerateScoreRange,
    /// Score contribution ratio between the two sides of a two-sided score join falls
    /// below `SCORE_BALANCE_THRESHOLD`.
    ScoreImbalance { ratio: f64, threshold: f64 },
    /// Estimated matching rows on at least one join input is below `paradedb.rank_join_min_rows`.
    BelowMinRows {
        estimated_rows: u64,
        min_rows: usize,
    },
    /// Unscored (`RA`) input selectivity in a single-sided join or unscored `base_query`
    /// selectivity in a `ScanMode::Disjunctive` join falls below
    /// `paradedb.rank_join_unscored_selectivity_threshold`, and `lazy_sort` probe join also declined.
    LowUnscoredSelectivity { selectivity: f64, threshold: f64 },
}

impl std::fmt::Display for RankJoinDeclineReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LimitExceedsMax { k, max_k } => write!(
                f,
                "LIMIT + OFFSET ({k}) exceeds maximum rank join threshold ({max_k})"
            ),
            Self::DisjunctiveLeafHasHeapFilter { table } => write!(
                f,
                "table \"{table}\" has a non-indexed filter alongside a cross-table OR predicate"
            ),
            Self::DisjunctiveLeafBaseNotPushdownFilter { table } => write!(
                f,
                "table \"{table}\" combines a cross-table OR predicate with a scored or disjunctive per-table predicate"
            ),
            Self::DisjunctiveFilterNotPureOr => write!(
                f,
                "cross-table search filter is not a pure OR disjunction across all joined tables"
            ),
            Self::DisjunctiveSingleSidedScoreSort => write!(
                f,
                "ORDER BY scores only one side of a cross-table OR join; include pdb.score() from all OR branches"
            ),
            Self::MarkJoinDisjunctiveScoreSort => write!(
                f,
                "ORDER BY pdb.score() on a LEFT/RIGHT JOIN or OR EXISTS/IN disjunction requires the scored search predicate to be a required AND filter rather than an OR branch"
            ),
            Self::DisjunctiveCombinerNotPositive => write!(
                f,
                "ORDER BY score expression on a cross-table OR join must be positive if and only if at least one branch matches"
            ),
            Self::UnsupportedJoinType(join_type) => {
                write!(f, "{join_type} join is not supported by RankJoinExec")
            }
            Self::UnsupportedPlanNode(node_name) => {
                write!(f, "operator {node_name} is not supported by RankJoinExec")
            }
            Self::UnsupportedScoreExpression => write!(
                f,
                "ORDER BY expression is not a monotonic descending combination of pdb.score() columns"
            ),
            Self::UnsupportedJoinKeys => {
                write!(f, "join key column does not support indexed point lookups")
            }
            Self::ConjunctiveTwoSidedJoin => write!(
                f,
                "two-sided conjunctive score join prefers parallel HashJoinExec when paradedb.rank_join_min_rows > 0"
            ),
            Self::ConstantScoreLeaf { table } => write!(
                f,
                "scored table \"{table}\" has only constant-score predicates"
            ),
            Self::DegenerateScoreRange => {
                write!(f, "non-positive or non-finite score range on join input")
            }
            Self::ScoreImbalance { ratio, threshold } => write!(
                f,
                "score contribution ratio ({ratio:.3}) is below balance threshold ({threshold:.2})"
            ),
            Self::BelowMinRows {
                estimated_rows,
                min_rows,
            } => write!(
                f,
                "estimated matching rows ({estimated_rows}) is below paradedb.rank_join_min_rows ({min_rows})"
            ),
            Self::LowUnscoredSelectivity {
                selectivity,
                threshold,
            } => write!(
                f,
                "unscored input selectivity ({selectivity:.3}) is below paradedb.rank_join_unscored_selectivity_threshold ({threshold:.3})"
            ),
        }
    }
}

/// Error returned by `RankJoinRule` rewrite passes, distinguishing a planned decline reason
/// from a fatal DataFusion execution-plan construction error.
enum RankJoinRewriteError {
    Declined(RankJoinDeclineReason),
    DataFusion(DataFusionError),
}

impl From<RankJoinDeclineReason> for RankJoinRewriteError {
    fn from(reason: RankJoinDeclineReason) -> Self {
        Self::Declined(reason)
    }
}

impl From<DataFusionError> for RankJoinRewriteError {
    fn from(err: DataFusionError) -> Self {
        Self::DataFusion(err)
    }
}

type RewriteResult<T> = std::result::Result<T, RankJoinRewriteError>;

/// Probability `[0.0, 1.0]` that a join key probed *into* a subtree via `RA` passes that
/// subtree's unscored filters (`resolved_query` on unscored `Standard` leaves, or `base_query`
/// on unscored `Tagged` and scored `Disjunctive` leaves).
#[derive(Debug, Clone, Copy, PartialEq)]
struct RaSelectivity(TopKSelectivity);

/// Worst-case survival probability `[0.0, 1.0]` across peer `RA` subtrees for candidates pulled
/// *from* `SA` leaves in this subtree. Excludes each `SA` leaf's own `base_query`, which its `SA`
/// scan already evaluates before emitting candidates.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SaSurvival(TopKSelectivity);

/// Whether Gate 3 enforces `paradedb.rank_join_unscored_selectivity_threshold` immediately inside
/// [`SubtreeScoreStats::combine`] or defers the check to [`try_rewrite_under_sort`].
///
/// Single-sided vector joins defer to [`try_rewrite_under_sort`] both so
/// [`effective_unscored_selectivity_threshold`] can apply
/// `paradedb.vector_rank_join_unscored_selectivity_threshold` (and the root
/// `max_string_key_build_rows` cap) and, until <https://github.com/paradedb/paradedb/issues/7496>
/// lands, so `RankJoinExec` is kept when [`try_rewrite_lazy_sort_probe_join`] cannot push the
/// join filter into Tantivy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectivityGate {
    /// Enforce `sa_survival >= threshold` immediately (`Score`, `Field`, and two-sided joins).
    Enforce,
    /// Defer `sa_survival >= threshold` to [`try_rewrite_under_sort`] on single-sided vector joins
    /// so the vector selectivity threshold / large string-key cap and dynamic filter pushdown
    /// eligibility are evaluated at the root.
    DeferUntilProbeCheck,
}

/// Maximum total document count (`PgSearchScanPlan::total_docs`) among leaves in a subtree,
/// combined with [`RaSelectivity`] to estimate the build-side cardinality of an unscored join
/// subtree (e.g. `u JOIN p` scales with `p.total_docs * (u_sel * p_sel)` rather than
/// `min(u.est, p.est)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MaxLeafTotalDocs(u64);

/// Maximum estimated build-side row count across any join in a subtree whose equi-join keys
/// include a string, bytes, or dictionary column (`is_string_like_field`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct StringKeyBuildRows(u64);

/// Whether a `HashJoinExec` joins on any string/bytes/dictionary column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinKeyKind {
    FixedWidth,
    StringLike,
}

/// Primary ordering family of a `RankJoinExec` subtree for Gate 3 selectivity calibration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RankOrderingKind {
    ScoreOrField,
    VectorDistance,
}

/// Configured selectivity cutoffs from `paradedb.rank_join_unscored_selectivity_threshold` and
/// `paradedb.vector_rank_join_unscored_selectivity_threshold`.
#[derive(Debug, Clone, Copy)]
struct UnscoredSelectivityThresholds {
    score_or_field: TopKSelectivity,
    vector: TopKSelectivity,
}

impl UnscoredSelectivityThresholds {
    fn from_gucs() -> Self {
        Self {
            score_or_field: TopKSelectivity(crate::gucs::rank_join_unscored_selectivity_threshold()),
            vector: TopKSelectivity(crate::gucs::vector_rank_join_unscored_selectivity_threshold()),
        }
    }
}

/// Computes the effective Gate 3 selectivity cutoff for a single-sided top-K join.
///
/// Single-sided vector joins use `paradedb.vector_rank_join_unscored_selectivity_threshold`
/// (default `0.40`) for numeric keys and small (`< 1M` row) string/bytes builds, and cap back to
/// `paradedb.rank_join_unscored_selectivity_threshold` (`0.08`) when a string/bytes join key's
/// build side is estimated at `>= 1M` rows (unless the vector threshold is explicitly set to
/// `1.0` to force `lazy_sort` probe joins).
fn effective_unscored_selectivity_threshold(
    ordering_kind: RankOrderingKind,
    string_key_build_rows: StringKeyBuildRows,
    thresholds: UnscoredSelectivityThresholds,
) -> f64 {
    match ordering_kind {
        RankOrderingKind::ScoreOrField => thresholds.score_or_field.0,
        RankOrderingKind::VectorDistance => {
            let vector = thresholds.vector.0;
            if vector >= 1.0 {
                return vector;
            }
            if string_key_build_rows.0 >= VECTOR_STRING_KEY_MAX_LAZY_SORT_BUILD_ROWS {
                vector.min(thresholds.score_or_field.0)
            } else {
                vector
            }
        }
    }
}

fn classify_hash_join_key_kind(join: &HashJoinExec) -> JoinKeyKind {
    let left_schema = join.left().schema();
    let right_schema = join.right().schema();
    let has_string_key = join.on().iter().any(|(l, r)| {
        let left_is_str = l
            .downcast_ref::<Column>()
            .and_then(|c| left_schema.fields().get(c.index()))
            .is_some_and(|f| crate::scan::pre_filter::is_string_like_field(f));
        let right_is_str = r
            .downcast_ref::<Column>()
            .and_then(|c| right_schema.fields().get(c.index()))
            .is_some_and(|f| crate::scan::pre_filter::is_string_like_field(f));
        left_is_str || right_is_str
    });
    if has_string_key {
        JoinKeyKind::StringLike
    } else {
        JoinKeyKind::FixedWidth
    }
}

/// Statistics and score range for a join input subtree used by Gates 2 and 3
/// and for sizing per-leaf initial `SA` windows via [`TopKSelectivity`].
#[derive(Debug, Clone, Copy)]
struct SubtreeScoreStats {
    estimated_rows: u64,
    max_leaf_total_docs: MaxLeafTotalDocs,
    ra_selectivity: RaSelectivity,
    sa_survival: SaSurvival,
    /// Conjunctive survival before any enclosing `LeftMark` / `RightMark` disjunction chain.
    base_conjunctive_survival: TopKSelectivity,
    /// Disjunctive survival accumulated across a `LeftMark` / `RightMark` chain (`P_any`).
    mark_chain_survival: Option<TopKSelectivity>,
    max_string_key_build_rows: StringKeyBuildRows,
    tagged_selectivity: Option<TopKSelectivity>,
    score_min: f64,
    score_max: f64,
}

impl SubtreeScoreStats {
    fn estimated_build_rows(&self) -> u64 {
        (self.max_leaf_total_docs.0 as f64 * self.ra_selectivity.0.0)
            .round()
            .max(0.0) as u64
    }

    /// Verifies Gate 1 (non-constant BM25 score when `is_score_sort` is true) and computes
    /// `[0.0, score_max]` for a leaf scan.
    pub fn from_leaf_queries(
        is_score_sort: bool,
        base_query: &SearchQueryInput,
        disjunct_queries: &[Arc<SearchQueryInput>],
        estimated_rows: u64,
        total_docs: MaxLeafTotalDocs,
    ) -> Option<Self> {
        // TODO: Remove this constant-score restriction once `RankJoinExec` and `LazySortExec`
        // can handle constant-score inputs (e.g. `pdb.all()` or negated predicates lowered to
        // `ConstScore(Exists, 0.0) + must_not`) without degenerate upper-bound pruning or
        // `CursorMode::ScoredDisjunctive` mistaking a `0.0`-score disjunct match for an
        // unmatched `RA` row (`from_sa = score > 0.0`).
        let base_has_score = !base_query.is_constant_score();
        let disjuncts_have_score =
            !disjunct_queries.is_empty() && disjunct_queries.iter().all(|q| !q.is_constant_score());
        if is_score_sort && !base_has_score && !disjuncts_have_score {
            return None;
        }
        let score_max = if is_score_sort {
            let base = if base_has_score {
                base_query.estimate_max_score()
            } else {
                0.0
            };
            let disjunct_max = disjunct_queries
                .iter()
                .filter(|q| !q.is_constant_score())
                .map(|q| q.estimate_max_score())
                .fold(0.0_f64, f64::max);
            (base + disjunct_max).max(1.0)
        } else {
            1.0
        };
        Some(Self {
            estimated_rows,
            max_leaf_total_docs: total_docs,
            ra_selectivity: RaSelectivity(TopKSelectivity::ALL),
            sa_survival: SaSurvival(TopKSelectivity::ALL),
            base_conjunctive_survival: TopKSelectivity::ALL,
            mark_chain_survival: None,
            max_string_key_build_rows: StringKeyBuildRows(0),
            tagged_selectivity: None,
            score_min: 0.0,
            score_max,
        })
    }

    pub fn combine_tagged(
        left: Option<TopKSelectivity>,
        right: Option<TopKSelectivity>,
    ) -> Option<TopKSelectivity> {
        match (left, right) {
            (Some(l), Some(r)) => Some(l.or(r)),
            (Some(l), None) => Some(l),
            (None, Some(r)) => Some(r),
            (None, None) => None,
        }
    }

    /// Verifies Gate 2 (score balance when both sides are scored) and Gate 3 (`min_rows`, plus
    /// `paradedb.rank_join_unscored_selectivity_threshold` unless deferred via
    /// [`SelectivityGate::DeferUntilProbeCheck`]), and computes the combined
    /// `[score_min, score_max]` across `combiner`.
    fn combine(
        combiner: &ScoreCombiner,
        join_type: JoinType,
        left: Self,
        right: Self,
        join_key_kind: JoinKeyKind,
        min_rows: usize,
        selectivity_gate: SelectivityGate,
    ) -> std::result::Result<Self, RankJoinDeclineReason> {
        let uses_left = combiner.uses_left();
        let uses_right = combiner.uses_right();
        let f_max_max = combiner.eval(InputScorePair {
            left: left.score_max,
            right: right.score_max,
        });
        let f_min_max = combiner.eval(InputScorePair {
            left: left.score_min,
            right: right.score_max,
        });
        let f_max_min = combiner.eval(InputScorePair {
            left: left.score_max,
            right: right.score_min,
        });

        // Gate 2: When both sides are scored, both must contribute comparably to the combined score.
        if uses_left && uses_right {
            let delta_l = (f_max_max - f_min_max).abs();
            let delta_r = (f_max_max - f_max_min).abs();
            if delta_l <= 0.0 || delta_r <= 0.0 || !delta_l.is_finite() || !delta_r.is_finite() {
                return Err(RankJoinDeclineReason::DegenerateScoreRange);
            }
            let min_delta = delta_l.min(delta_r);
            let max_delta = delta_l.max(delta_r);
            if min_delta < SCORE_BALANCE_THRESHOLD * max_delta {
                return Err(RankJoinDeclineReason::ScoreImbalance {
                    ratio: min_delta / max_delta,
                    threshold: SCORE_BALANCE_THRESHOLD,
                });
            }
        }

        let min_matched = left.estimated_rows.min(right.estimated_rows);
        let max_leaf_total_docs = left.max_leaf_total_docs.max(right.max_leaf_total_docs);
        let ra_selectivity = RaSelectivity(left.ra_selectivity.0.and(right.ra_selectivity.0));
        let is_mark_join = matches!(join_type, JoinType::LeftMark | JoinType::RightMark);
        let (sa_survival, base_conjunctive_survival, mark_chain_survival, tagged_selectivity) =
            if is_mark_join && (uses_left ^ uses_right) {
                let (preserved, unscored) = if uses_left {
                    (&left, &right)
                } else {
                    (&right, &left)
                };
                // Disjunctive survival across `j_tag OR mark_1 [OR mark_2 ...]`:
                //   P_any = 1 - (1 - sel_j) * prod_i (1 - sel_{c_i})
                let prev_disj = preserved
                    .mark_chain_survival
                    .or(preserved.tagged_selectivity)
                    .unwrap_or(TopKSelectivity(0.0));
                let next_disj = prev_disj.or(unscored.ra_selectivity.0);
                let effective = preserved.base_conjunctive_survival.and(next_disj);
                (
                    SaSurvival(effective),
                    preserved.base_conjunctive_survival,
                    Some(next_disj),
                    None,
                )
            } else {
                let sa_survival = match (uses_left, uses_right) {
                    (true, false) => SaSurvival(left.sa_survival.0.and(right.ra_selectivity.0)),
                    (false, true) => SaSurvival(right.sa_survival.0.and(left.ra_selectivity.0)),
                    (true, true) => {
                        let left_surv = left.sa_survival.0.and(right.ra_selectivity.0).0;
                        let right_surv = right.sa_survival.0.and(left.ra_selectivity.0).0;
                        SaSurvival(TopKSelectivity(left_surv.min(right_surv)))
                    }
                    (false, false) => SaSurvival(TopKSelectivity::ALL),
                };
                let base_conj = match (uses_left, uses_right) {
                    (true, false) => left.base_conjunctive_survival.and(right.ra_selectivity.0),
                    (false, true) => right.base_conjunctive_survival.and(left.ra_selectivity.0),
                    _ => sa_survival.0,
                };
                (
                    sa_survival,
                    base_conj,
                    None,
                    Self::combine_tagged(left.tagged_selectivity, right.tagged_selectivity),
                )
            };
        let unscored_string_build_rows = match (uses_left, uses_right, join_key_kind) {
            (true, false, JoinKeyKind::StringLike) => {
                StringKeyBuildRows(right.estimated_build_rows())
            }
            (false, true, JoinKeyKind::StringLike) => {
                StringKeyBuildRows(left.estimated_build_rows())
            }
            _ => StringKeyBuildRows(0),
        };
        let max_string_key_build_rows = left
            .max_string_key_build_rows
            .max(right.max_string_key_build_rows)
            .max(unscored_string_build_rows);

        // Gate 3: Both inputs must meet the minimum row threshold (`rank_join_min_rows`),
        // and peer `RA` survival across unscored inputs of single-sided (`NRJN`) joins or
        // peer `base_query` filters of `ScanMode::Disjunctive` joins must meet
        // `paradedb.rank_join_unscored_selectivity_threshold` (unless deferred for a single-sided
        // vector join).
        if min_rows > 0 {
            if min_matched < min_rows as u64 {
                return Err(RankJoinDeclineReason::BelowMinRows {
                    estimated_rows: min_matched,
                    min_rows,
                });
            }
            let enforce_selectivity =
                (uses_left && uses_right) || selectivity_gate == SelectivityGate::Enforce;
            if enforce_selectivity {
                let threshold = crate::gucs::rank_join_unscored_selectivity_threshold();
                if sa_survival.0.0 < threshold {
                    return Err(RankJoinDeclineReason::LowUnscoredSelectivity {
                        selectivity: sa_survival.0.0,
                        threshold,
                    });
                }
            }
        }

        let corners = [
            combiner.eval(InputScorePair {
                left: left.score_min,
                right: right.score_min,
            }),
            f_min_max,
            f_max_min,
            f_max_max,
        ];
        Ok(Self {
            estimated_rows: min_matched,
            max_leaf_total_docs,
            ra_selectivity,
            sa_survival,
            base_conjunctive_survival,
            mark_chain_survival,
            max_string_key_build_rows,
            tagged_selectivity,
            score_min: corners.into_iter().fold(f64::INFINITY, f64::min),
            score_max: corners.into_iter().fold(f64::NEG_INFINITY, f64::max),
        })
    }
}

/// Controls whether leaf scans in a join branch may sort by a feature that `search_ra_lookup`
/// cannot `RA`-score (`OrderByFeature::Field` or `OrderByFeature::VectorDistance`). Such sorts
/// are only valid when every join from the root `RankJoinExec` down to the leaf scan is
/// single-sided (`ScoreCombiner::LeftScore` or `ScoreCombiner::RightScore`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldSortPolicy {
    Allowed,
    Disallowed,
}

/// Whether `try_rewrite_scored_branch` is descending from the root `SortExec` (which must
/// terminate at a `HashJoinExec`) or from a parent `HashJoinExec` into one of its scored
/// children (which may terminate at either a nested `HashJoinExec` or a leaf `PgSearchScanPlan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchLevel {
    RootJoin,
    ChildBranch,
}

/// Result of decomposing a join's primary score sort expression across its left and right children.
#[derive(Debug, Clone)]
struct DecomposedJoinScore {
    left_sort_expr: PhysicalSortExpr,
    right_sort_expr: PhysicalSortExpr,
    combiner: ScoreCombiner,
}

/// Walks down from a top-K consumer (`SortExec` in `RankJoinRule`, or `AggregateExec` in
/// `VectorDistinctRule`) through pass-through nodes to find, verify (Gates 1, 2, and 3),
/// and rewrite an eligible `HashJoinExec` subtree into `RankJoinExec` in a single pass, or falls
/// back to [`try_rewrite_lazy_sort_probe_join`] when `RankJoinExec` is declined on a single-sided
/// top-K join.
///
/// When the root `HashJoinExec` has a pure-`OR` cross-table search tag filter (`ScanMode::Tagged`
/// with pushed-filter or `SearchQueryInput::All` base queries), attempts to elide the tag columns
/// and convert leaf scans to `ScanMode::Disjunctive` first (for two-sided score joins where `SA`
/// and `RA` filter by `base_query` with score `0.0` and score by the union of `disjunct_queries`).
/// If the tagless candidate is rejected by `try_rewrite_scored_branch` (e.g. single-sided `NRJN`
/// join or failed gate), falls back to the original `ScanMode::Tagged` subtree so the `JoinFilter`
/// is never lost.
///
/// TODO: Reorder joins based on rank / score correlation rather than relying solely on the
/// selectivity-driven join tree topology chosen by PostgreSQL (`collect_join_sources_join_rel`).
/// In multi-way joins:
/// - For single-sided (`NRJN`) sorts (`A JOIN B JOIN C` sorted by `C`), if PostgreSQL groups the
///   two unscored relations first as `(A JOIN B) JOIN C`, `try_rewrite_unscored_branch` rewrites
///   the unscored side into a nested `RA`-only `RankJoinExec`, whereas reordering to
///   `((C JOIN B) JOIN A)` can place the more selective unscored relation first so `C` probes it
///   before probing the broader relation.
/// - For multi-sided scored joins, ordering joins by score contribution / rank correlation and
///   fanout (rather than pure filter selectivity) would tighten the top-K threshold earlier and
///   reduce wasted `SA` window expansions and `RA` point lookups.
pub(crate) fn try_rewrite_under_sort(
    node: &Arc<dyn ExecutionPlan>,
    required_ordering: &LexOrdering,
    k: usize,
    min_rows: usize,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    let mut eager_fields = Vec::new();
    let mut decline_reason = None;
    if crate::gucs::enable_rank_join() {
        let selectivity_gate = if any_scan(node, |s| s.vector_order_by().is_some()) {
            SelectivityGate::DeferUntilProbeCheck
        } else {
            SelectivityGate::Enforce
        };
        match try_rewrite_rank_join(
            node,
            required_ordering,
            k,
            min_rows,
            selectivity_gate,
            &mut eager_fields,
        ) {
            Ok((rewritten, root_stats)) => {
                let is_vector_rank_join = any_scan(&rewritten, |s| {
                    s.lazy_sort()
                        .and_then(|ls| ls.orderby_info.as_ref())
                        .and_then(|obs| obs.first())
                        .is_some_and(OrderByInfo::is_vector_distance)
                });
                let ordering_kind = if is_vector_rank_join {
                    RankOrderingKind::VectorDistance
                } else {
                    RankOrderingKind::ScoreOrField
                };
                let threshold = effective_unscored_selectivity_threshold(
                    ordering_kind,
                    root_stats.max_string_key_build_rows,
                    UnscoredSelectivityThresholds::from_gucs(),
                );
                let below_threshold = min_rows > 0 && root_stats.sa_survival.0.0 < threshold;
                if below_threshold && !is_vector_rank_join {
                    decline_reason = Some(RankJoinDeclineReason::LowUnscoredSelectivity {
                        selectivity: root_stats.sa_survival.0.0,
                        threshold,
                    });
                } else {
                    // TODO(<https://github.com/paradedb/paradedb/issues/7496>): Once
                    // cluster-ordered `pdb.vector_score` scans with Top-K dynamic filter pushdown
                    // exist, decline `RankJoinExec` uniformly on `below_threshold` without
                    // checking `ProbePushdownState::RequireAll`.
                    if below_threshold {
                        let mut probe_eager_fields = Vec::new();
                        if let Some(probe_plan) = try_rewrite_lazy_sort_probe_join(
                            node,
                            required_ordering,
                            &[],
                            LazySortProbeContext {
                                k,
                                level: BranchLevel::RootJoin,
                                min_rows,
                                pushdown_state: ProbePushdownState::RequireAll,
                                unpushed_join_selectivity: TopKSelectivity::ALL,
                                mark_disj_selectivity: None,
                            },
                            Vec::new(),
                            &mut probe_eager_fields,
                            &mut Vec::new(),
                        )? {
                            let probe_plan =
                                crate::scan::deferred_placement_rule::make_fields_eager(
                                    probe_plan,
                                    &probe_eager_fields,
                                )?;
                            return Ok(Some(probe_plan));
                        }
                    }
                    let root_peer_selectivity = root_stats
                        .tagged_selectivity
                        .unwrap_or(TopKSelectivity::ALL);
                    let rewritten = apply_sa_initial_window(rewritten, k, root_peer_selectivity)?;
                    let rewritten = crate::scan::deferred_placement_rule::make_fields_eager(
                        rewritten,
                        &eager_fields,
                    )?;
                    return Ok(Some(rewritten));
                }
            }
            Err(RankJoinRewriteError::DataFusion(err)) => return Err(err),
            Err(RankJoinRewriteError::Declined(reason)) => {
                decline_reason = Some(reason);
            }
        }
    }
    eager_fields.clear();
    let pushdown_state = if crate::gucs::enable_rank_join() && k <= MAX_RANK_JOIN_K {
        ProbePushdownState::IntactOrVectorFallback
    } else {
        ProbePushdownState::LostForVectorFallback
    };
    if let Some(rewritten) = try_rewrite_lazy_sort_probe_join(
        node,
        required_ordering,
        &[],
        LazySortProbeContext {
            k,
            level: BranchLevel::RootJoin,
            min_rows,
            pushdown_state,
            unpushed_join_selectivity: TopKSelectivity::ALL,
            mark_disj_selectivity: None,
        },
        Vec::new(),
        &mut eager_fields,
        &mut Vec::new(),
    )? {
        let rewritten =
            crate::scan::deferred_placement_rule::make_fields_eager(rewritten, &eager_fields)?;
        return Ok(Some(rewritten));
    }
    if let Some(reason) = decline_reason
        && has_hash_join(node)
        && primary_sort_references_score(node, required_ordering)
        && (min_rows == 0 || !any_scan(node, |s| s.planner_estimated_rows() < min_rows as u64))
    {
        crate::postgres::planner_warnings::warn_rank_join_not_used(&reason.to_string());
    }
    Ok(None)
}

fn try_rewrite_rank_join(
    node: &Arc<dyn ExecutionPlan>,
    required_ordering: &LexOrdering,
    k: usize,
    min_rows: usize,
    selectivity_gate: SelectivityGate,
    eager_fields: &mut Vec<PhysicalDeferredField>,
) -> RewriteResult<(Arc<dyn ExecutionPlan>, SubtreeScoreStats)> {
    if k > MAX_RANK_JOIN_K {
        return Err(RankJoinDeclineReason::LimitExceedsMax {
            k,
            max_k: MAX_RANK_JOIN_K,
        }
        .into());
    }
    let mut tag_decline = None;
    if !has_mark_join(node) && any_scan(node, |s| matches!(s.scan_mode(), ScanMode::Tagged { .. }))
    {
        match try_elide_disjunctive_tags(node) {
            Ok(tagless_node) => {
                let join_mode = subtree_join_partition_mode(&tagless_node)?;
                match try_rewrite_scored_branch(
                    &tagless_node,
                    required_ordering,
                    &[],
                    ScoredBranchContext {
                        min_rows,
                        join_mode,
                        field_sort_policy: FieldSortPolicy::Allowed,
                        selectivity_gate,
                        level: BranchLevel::RootJoin,
                        filter_batch_cap: Some(k),
                        mark_disjunctions: Vec::new(),
                        outer_unobserved_cols: HashSet::new(),
                    },
                    eager_fields,
                ) {
                    Ok(rewritten) => return Ok(rewritten),
                    Err(err @ RankJoinRewriteError::DataFusion(_)) => return Err(err),
                    Err(RankJoinRewriteError::Declined(reason)) => {
                        tag_decline = Some(reason);
                    }
                }
            }
            Err(err @ RankJoinRewriteError::DataFusion(_)) => return Err(err),
            Err(RankJoinRewriteError::Declined(reason)) => {
                tag_decline = Some(reason);
            }
        }
        eager_fields.clear();
    }
    let join_mode = subtree_join_partition_mode(node)?;
    match try_rewrite_scored_branch(
        node,
        required_ordering,
        &[],
        ScoredBranchContext {
            min_rows,
            join_mode,
            field_sort_policy: FieldSortPolicy::Allowed,
            selectivity_gate,
            level: BranchLevel::RootJoin,
            filter_batch_cap: Some(k),
            mark_disjunctions: Vec::new(),
            outer_unobserved_cols: HashSet::new(),
        },
        eager_fields,
    ) {
        Ok(rewritten) => Ok(rewritten),
        Err(err @ RankJoinRewriteError::DataFusion(_)) => Err(err),
        Err(RankJoinRewriteError::Declined(branch_reason)) => {
            Err(tag_decline.unwrap_or(branch_reason).into())
        }
    }
}

/// Returns `true` when the primary sort expression in `ordering` (after unprojecting through any
/// pass-through operators above the root join) references at least one `pdb.score(...)` column.
fn primary_sort_references_score(
    mut node: &Arc<dyn ExecutionPlan>,
    ordering: &LexOrdering,
) -> bool {
    let mut current_ordering = ordering.clone();
    while let Ok(Some(next_ordering)) = map_ordering_through_passthrough(node, &current_ordering) {
        current_ordering = next_ordering;
        node = node.children()[0];
    }
    let expr = if let Some(join) = node.downcast_ref::<HashJoinExec>()
        && let Ok(Some(unproj)) = unproject_join_expr(join, &current_ordering[0].expr)
    {
        unproj
    } else {
        Arc::clone(&current_ordering[0].expr)
    };
    collect_columns(&expr)
        .iter()
        .any(|col| ScoreColumn::is_score_column(col.name()))
}

/// Returns `PartitionMode::Partitioned` iff every `HashJoinExec` in `node` is range
/// co-partitioned on the same partition count (`> 1`), with no `CoalescePartitionsExec`
/// inside `node` and all leaf `PgSearchScanPlan`s matching that range partition count.
/// When satisfied, the entire rank-join subtree executes within a single MPP stage without
/// cross-stage dynamic filters. Otherwise returns `PartitionMode::CollectLeft`.
///
/// TODO: Support cross-stage dynamic filters for full MPP `RankJoinExec` execution across
/// non-co-partitioned stages: <https://github.com/paradedb/paradedb/issues/5559>,
/// <https://github.com/paradedb/paradedb/issues/7242>.
fn subtree_join_partition_mode(node: &Arc<dyn ExecutionPlan>) -> Result<PartitionMode> {
    let mut expected_partitions: Option<usize> = None;
    let mut all_co_partitioned = true;
    node.apply(|plan| {
        if plan.is::<CoalescePartitionsExec>() {
            all_co_partitioned = false;
            return Ok(TreeNodeRecursion::Stop);
        }
        if let Some(join) = plan.downcast_ref::<HashJoinExec>() {
            if !is_hash_join_range_co_partitioned(join)? {
                all_co_partitioned = false;
                return Ok(TreeNodeRecursion::Stop);
            }
            let part_count = join.left().output_partitioning().partition_count();
            if expected_partitions
                .replace(part_count)
                .is_some_and(|prev| prev != part_count)
            {
                all_co_partitioned = false;
                return Ok(TreeNodeRecursion::Stop);
            }
        } else if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>() {
            let partitioning = scan.properties().output_partitioning();
            let part_count = partitioning.partition_count();
            if !matches!(partitioning, Partitioning::Range(_))
                || part_count <= 1
                || expected_partitions
                    .replace(part_count)
                    .is_some_and(|prev| prev != part_count)
            {
                all_co_partitioned = false;
                return Ok(TreeNodeRecursion::Stop);
            }
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    if all_co_partitioned && expected_partitions.is_some_and(|n| n > 1) {
        Ok(PartitionMode::Partitioned)
    } else {
        Ok(PartitionMode::CollectLeft)
    }
}

/// Checks whether the join subtree rooted under `node` has a root `HashJoinExec` whose `filter`
/// is a pure `OR` chain covering every `ScanMode::Tagged` predicate across every leaf scan in
/// the join subtree, with no intermediate `HashJoinExec` filters. If so, returns a candidate
/// plan with the root `HashJoinExec.filter` removed, the tag columns stripped from leaf scans
/// and intermediate projections/joins, and leaf scans converted to `ScanMode::Disjunctive`.
fn try_elide_disjunctive_tags(
    node: &Arc<dyn ExecutionPlan>,
) -> RewriteResult<Arc<dyn ExecutionPlan>> {
    let mut elided_tags = None;
    let mut matched_tags = BTreeSet::new();
    let (stripped_plan, root_old_to_new) =
        strip_disjunctive_tags_from_plan(node, &mut elided_tags, &mut matched_tags)?;

    // Every filter column must be produced by a leaf `ScanMode::Tagged` scan, and the output
    // schema at `node` (immediately below `SortExec`) must not expose any elided tag columns.
    let all_tags_matched = elided_tags.is_some_and(|tags| matched_tags.len() == tags.len());
    let schema_unchanged = root_old_to_new
        .iter()
        .copied()
        .eq((0..root_old_to_new.len()).map(Some));
    if !all_tags_matched || !schema_unchanged {
        return Err(RankJoinDeclineReason::DisjunctiveFilterNotPureOr.into());
    }
    Ok(stripped_plan)
}

fn extract_pure_or_filter_columns(filter: &JoinFilter) -> Option<BTreeSet<String>> {
    let bin = filter.expression().downcast_ref::<BinaryExpr>()?;
    if *bin.op() != Operator::Or {
        return None;
    }
    let mut cols = BTreeSet::new();
    if !collect_or_filter_columns(filter.expression(), filter.schema(), &mut cols) {
        return None;
    }
    (!cols.is_empty()).then_some(cols)
}

fn collect_or_filter_columns(
    expr: &Arc<dyn PhysicalExpr>,
    filter_schema: &SchemaRef,
    out: &mut BTreeSet<String>,
) -> bool {
    if let Some(bin) = expr.downcast_ref::<BinaryExpr>()
        && *bin.op() == Operator::Or
    {
        return collect_or_filter_columns(bin.left(), filter_schema, out)
            && collect_or_filter_columns(bin.right(), filter_schema, out);
    }
    if let Some(col) = expr.downcast_ref::<Column>()
        && col.index() < filter_schema.fields().len()
    {
        out.insert(filter_schema.field(col.index()).name().clone());
        return true;
    }
    false
}

/// Positional `old_col_idx -> Option<new_col_idx>` mapping produced when stripping elided tag columns.
type ColumnIndexMap = Vec<Option<usize>>;

/// Verifies and strips `elided_tags` from leaf `PgSearchScanPlan`s through intermediate
/// `HashJoinExec`s and `ProjectionExec`s, returning the updated plan and the positional
/// `old_col_idx -> Option<new_col_idx>` mapping for `node`'s output schema.
fn strip_disjunctive_tags_from_plan(
    node: &Arc<dyn ExecutionPlan>,
    elided_tags: &mut Option<BTreeSet<String>>,
    matched_tags: &mut BTreeSet<String>,
) -> RewriteResult<(Arc<dyn ExecutionPlan>, ColumnIndexMap)> {
    if let Some(scan) = node.downcast_ref::<PgSearchScanPlan>() {
        let tags = elided_tags
            .as_ref()
            .ok_or(RankJoinDeclineReason::DisjunctiveFilterNotPureOr)?;
        let (new_scan, old_to_new) = scan.with_elided_disjunctive_tags(tags, matched_tags)?;
        return Ok((Arc::new(new_scan), old_to_new));
    }

    if let Some(proj) = node.downcast_ref::<ProjectionExec>() {
        let (new_input, child_old_to_new) =
            strip_disjunctive_tags_from_plan(proj.input(), elided_tags, matched_tags)?;
        let new_input_schema = new_input.schema();
        let mut new_exprs = Vec::with_capacity(proj.expr().len());
        let mut my_old_to_new = Vec::with_capacity(proj.expr().len());
        for proj_expr in proj.expr() {
            match remap_physical_expr_columns(
                &proj_expr.expr,
                &child_old_to_new,
                &new_input_schema,
            )? {
                Some(remapped_expr) => {
                    my_old_to_new.push(Some(new_exprs.len()));
                    new_exprs.push(ProjectionExpr::new(remapped_expr, proj_expr.alias.clone()));
                }
                None if proj_expr.expr.is::<Column>() => my_old_to_new.push(None),
                None => return Err(RankJoinDeclineReason::DisjunctiveFilterNotPureOr.into()),
            }
        }
        if new_exprs.is_empty() {
            return Err(RankJoinDeclineReason::DisjunctiveFilterNotPureOr.into());
        }
        let new_proj = ProjectionExec::try_new(new_exprs, new_input)?;
        return Ok((Arc::new(new_proj), my_old_to_new));
    }

    if let Some(join) = node.downcast_ref::<HashJoinExec>() {
        if *join.join_type() != JoinType::Inner {
            return Err(RankJoinDeclineReason::UnsupportedJoinType(*join.join_type()).into());
        }
        check_hash_join_eligible(join, &[])?;
        if elided_tags.is_none() {
            let tags = join
                .filter()
                .and_then(extract_pure_or_filter_columns)
                .ok_or(RankJoinDeclineReason::DisjunctiveFilterNotPureOr)?;
            *elided_tags = Some(tags);
        } else if join.filter().is_some() {
            return Err(RankJoinDeclineReason::DisjunctiveFilterNotPureOr.into());
        }
        let (new_left, left_map) =
            strip_disjunctive_tags_from_plan(join.left(), elided_tags, matched_tags)?;
        let (new_right, right_map) =
            strip_disjunctive_tags_from_plan(join.right(), elided_tags, matched_tags)?;
        let new_left_schema = new_left.schema();
        let new_right_schema = new_right.schema();
        let mut new_on = Vec::with_capacity(join.on().len());
        for (l_key, r_key) in join.on() {
            let new_l = remap_physical_expr_columns(l_key, &left_map, &new_left_schema)?
                .ok_or(RankJoinDeclineReason::DisjunctiveFilterNotPureOr)?;
            let new_r = remap_physical_expr_columns(r_key, &right_map, &new_right_schema)?
                .ok_or(RankJoinDeclineReason::DisjunctiveFilterNotPureOr)?;
            new_on.push((new_l, new_r));
        }

        let new_left_len = new_left_schema.fields().len();
        let mut unproj_map = Vec::with_capacity(left_map.len() + right_map.len());
        unproj_map.extend(left_map.iter().copied());
        unproj_map.extend(
            right_map
                .iter()
                .map(|opt| opt.map(|new_r| new_left_len + new_r)),
        );

        let (new_projection, my_old_to_new) = match &join.projection {
            Some(proj_indices) => {
                let mut new_proj = Vec::with_capacity(proj_indices.len());
                let mut out_map = Vec::with_capacity(proj_indices.len());
                for &old_unproj_idx in proj_indices.iter() {
                    let mapped = unproj_map.get(old_unproj_idx).copied().flatten();
                    out_map.push(mapped.map(|_| new_proj.len()));
                    if let Some(new_unproj_idx) = mapped {
                        new_proj.push(new_unproj_idx);
                    }
                }
                if new_proj.is_empty() {
                    return Err(RankJoinDeclineReason::DisjunctiveFilterNotPureOr.into());
                }
                (Some(new_proj), out_map)
            }
            None => (None, unproj_map),
        };

        let new_join = HashJoinExec::try_new(
            new_left,
            new_right,
            new_on,
            None,
            join.join_type(),
            new_projection,
            *join.partition_mode(),
            join.null_equality(),
            join.null_aware,
        )?;
        return Ok((Arc::new(new_join), my_old_to_new));
    }

    if is_passthrough_node(node) {
        let (new_child, child_old_to_new) =
            strip_disjunctive_tags_from_plan(node.children()[0], elided_tags, matched_tags)?;
        if !node.is::<CoalescePartitionsExec>()
            && !child_old_to_new
                .iter()
                .copied()
                .eq((0..child_old_to_new.len()).map(Some))
        {
            return Err(RankJoinDeclineReason::DisjunctiveFilterNotPureOr.into());
        }
        let rebuilt = replace_children_if_necessary(Arc::clone(node), vec![new_child])?;
        return Ok((rebuilt, child_old_to_new));
    }

    Err(RankJoinDeclineReason::UnsupportedPlanNode(node.name().to_string()).into())
}

fn remap_physical_expr_columns(
    expr: &Arc<dyn PhysicalExpr>,
    old_to_new: &[Option<usize>],
    new_schema: &SchemaRef,
) -> Result<Option<Arc<dyn PhysicalExpr>>> {
    map_expr_columns(expr, |col| {
        let new_idx = old_to_new.get(col.index()).copied().flatten()?;
        let field = new_schema.fields().get(new_idx)?;
        Some(Arc::new(Column::new(field.name(), new_idx)))
    })
}

fn map_expr_columns(
    expr: &Arc<dyn PhysicalExpr>,
    mut map_col: impl FnMut(&Column) -> Option<Arc<dyn PhysicalExpr>>,
) -> Result<Option<Arc<dyn PhysicalExpr>>> {
    let mut valid = true;
    let rewritten = Arc::clone(expr)
        .transform_down(|node| {
            if let Some(col) = node.downcast_ref::<Column>() {
                let Some(replacement) = map_col(col) else {
                    valid = false;
                    return Ok(Transformed::no(node));
                };
                return Ok(Transformed::new(replacement, true, TreeNodeRecursion::Jump));
            }
            Ok(Transformed::no(node))
        })?
        .data;
    Ok(valid.then_some(rewritten))
}

fn map_ordering_columns(
    ordering: &LexOrdering,
    mut map_col: impl FnMut(&Column) -> Option<Arc<dyn PhysicalExpr>>,
) -> Result<Option<LexOrdering>> {
    let mut mapped = Vec::with_capacity(ordering.len());
    for sort_expr in ordering.iter() {
        let Some(expr) = map_expr_columns(&sort_expr.expr, &mut map_col)? else {
            return Ok(None);
        };
        mapped.push(PhysicalSortExpr {
            expr,
            options: sort_expr.options,
        });
    }
    Ok(LexOrdering::new(mapped))
}

fn compute_initial_window(k: usize, selectivity: TopKSelectivity) -> f64 {
    let scale_factor = crate::gucs::topk_retry_scale_factor().max(2) as f64
        * crate::gucs::limit_fetch_multiplier();
    selectivity.compute_initial_window(k, scale_factor)
}

/// Role of a leaf [`PgSearchScanPlan`] in a [`RankJoinExec`] tree when computing its
/// [`RaSelectivity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeafRole {
    /// Scored (`SA`) leaf (`initial_window > 0.0`): only `ScanMode::Disjunctive`'s unscored
    /// `base_query` restricts incoming `RA` probes.
    ScoredSa,
    /// Unscored (`RA`-only) leaf (`initial_window == 0.0`): incoming `RA` probes are restricted by
    /// `resolved_query` (`Standard`) or `base_query` (`Tagged`).
    UnscoredRa,
}

fn scan_ra_selectivity(scan: &PgSearchScanPlan, role: LeafRole) -> RaSelectivity {
    let sel = match (role, scan.scan_mode()) {
        (LeafRole::UnscoredRa, ScanMode::Standard { .. }) => scan.estimated_selectivity(),
        (LeafRole::UnscoredRa, ScanMode::Tagged { base_query, .. })
        | (LeafRole::ScoredSa, ScanMode::Disjunctive { base_query, .. }) => {
            if matches!(base_query.as_ref(), SearchQueryInput::All) {
                TopKSelectivity::ALL
            } else {
                scan.estimated_selectivity()
            }
        }
        _ => TopKSelectivity::ALL,
    };
    RaSelectivity(sel)
}

fn subtree_ra_selectivity(node: &Arc<dyn ExecutionPlan>) -> RaSelectivity {
    if let Some(scan) = node.downcast_ref::<PgSearchScanPlan>() {
        let role = if scan.lazy_sort().is_some_and(|ls| ls.initial_window > 0.0) {
            LeafRole::ScoredSa
        } else {
            LeafRole::UnscoredRa
        };
        return scan_ra_selectivity(scan, role);
    }
    let combined = node
        .children()
        .into_iter()
        .map(|child| subtree_ra_selectivity(child).0)
        .fold(TopKSelectivity::ALL, TopKSelectivity::and);
    RaSelectivity(combined)
}

fn apply_sa_initial_window(
    plan: Arc<dyn ExecutionPlan>,
    k: usize,
    peer_selectivity: TopKSelectivity,
) -> Result<Arc<dyn ExecutionPlan>> {
    apply_sa_initial_window_inner(plan, k, peer_selectivity, None)
}

fn apply_sa_initial_window_inner(
    plan: Arc<dyn ExecutionPlan>,
    k: usize,
    peer_selectivity: TopKSelectivity,
    mark_disj_accum: Option<TopKSelectivity>,
) -> Result<Arc<dyn ExecutionPlan>> {
    if let Some(rj) = plan.downcast_ref::<RankJoinExec>() {
        let left_ra = subtree_ra_selectivity(rj.left()).0;
        let right_ra = subtree_ra_selectivity(rj.right()).0;
        let (new_left, new_right) = match rj.join_type {
            JoinType::LeftMark => {
                let next_disj = mark_disj_accum.unwrap_or(TopKSelectivity(0.0)).or(right_ra);
                let new_left = apply_sa_initial_window_inner(
                    Arc::clone(rj.left()),
                    k,
                    peer_selectivity,
                    Some(next_disj),
                )?;
                (new_left, Arc::clone(rj.right()))
            }
            JoinType::RightMark => {
                let next_disj = mark_disj_accum.unwrap_or(TopKSelectivity(0.0)).or(left_ra);
                let new_right = apply_sa_initial_window_inner(
                    Arc::clone(rj.right()),
                    k,
                    peer_selectivity,
                    Some(next_disj),
                )?;
                (Arc::clone(rj.left()), new_right)
            }
            _ => {
                let new_left = apply_sa_initial_window_inner(
                    Arc::clone(rj.left()),
                    k,
                    peer_selectivity.and(right_ra),
                    mark_disj_accum,
                )?;
                let new_right = apply_sa_initial_window_inner(
                    Arc::clone(rj.right()),
                    k,
                    peer_selectivity.and(left_ra),
                    mark_disj_accum,
                )?;
                (new_left, new_right)
            }
        };
        return replace_children_if_necessary(plan, vec![new_left, new_right]);
    }
    if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>()
        && let Some(ls) = scan.lazy_sort()
        && ls.initial_window > 0.0
    {
        let effective_sel = match mark_disj_accum {
            Some(mark_disj) => {
                let local_tag = scan
                    .estimated_tagged_selectivity()
                    .unwrap_or(TopKSelectivity(0.0));
                peer_selectivity.and(mark_disj.or(local_tag))
            }
            None => peer_selectivity,
        };
        let mut updated_ls = ls.clone();
        updated_ls.initial_window = compute_initial_window(k, effective_sel);
        return Ok(Arc::new(scan.clone().with_lazy_sort(updated_ls)));
    }
    if plan.children().is_empty() {
        return Ok(plan);
    }
    let new_children = plan
        .children()
        .into_iter()
        .map(|child| {
            apply_sa_initial_window_inner(Arc::clone(child), k, peer_selectivity, mark_disj_accum)
        })
        .collect::<Result<Vec<_>>>()?;
    replace_children_if_necessary(plan, new_children)
}

/// Collects the deferred `decode` fields referenced by any sort key in `ordering` so
/// `make_fields_eager` can decode them at the leaf scan. This includes the primary sort key, which
/// is deferred when it is a string or bytes column (see `resolve_scan_sort_key_order_by`):
/// a deferred column emits per-segment term ordinals, which are not comparable across segments.
fn collect_decode_sort_fields(
    decode: &TantivyDecodeExec,
    ordering: &LexOrdering,
    out: &mut Vec<PhysicalDeferredField>,
) {
    for sort_expr in ordering.iter() {
        for col in collect_columns(&sort_expr.expr) {
            if let Some(field) = decode
                .deferred_fields()
                .iter()
                .find(|f| f.col_idx == col.index())
                && !out.contains(field)
            {
                out.push(field.clone());
            }
        }
    }
}

type JoinKeySets = Vec<Vec<Arc<dyn PhysicalExpr>>>;

/// Maps the set of output column indices of `node` that are never observed by any operator above
/// `node` down to the corresponding set of input column indices of `node.children()[0]` that are
/// never observed above or by `node` itself.
fn map_unobserved_cols_through_node(
    node: &Arc<dyn ExecutionPlan>,
    unobserved_out: &HashSet<usize>,
) -> HashSet<usize> {
    if let Some(proj) = node.downcast_ref::<ProjectionExec>() {
        let in_len = proj.input().schema().fields().len();
        let mut observed_inputs = HashSet::new();
        for (out_idx, pe) in proj.expr().iter().enumerate() {
            if !unobserved_out.contains(&out_idx) {
                for col in collect_columns(&pe.expr) {
                    observed_inputs.insert(col.index());
                }
            }
        }
        return (0..in_len)
            .filter(|i| !observed_inputs.contains(i))
            .collect();
    }

    if let Some(vis) = node.downcast_ref::<VisibilityFilterExec>() {
        let in_len = vis.children()[0].schema().fields().len();
        return match vis.projection() {
            Some(proj) => {
                let mut observed_inputs = HashSet::new();
                for (out_idx, &in_idx) in proj.iter().enumerate() {
                    if !unobserved_out.contains(&out_idx) {
                        observed_inputs.insert(in_idx);
                    }
                }
                (0..in_len)
                    .filter(|i| !observed_inputs.contains(i))
                    .collect()
            }
            None => unobserved_out.clone(),
        };
    }

    if let Some(filter) = node.downcast_ref::<FilterExec>() {
        let in_len = filter.input().schema().fields().len();
        let mut observed_inputs = HashSet::new();
        for col in collect_columns(filter.predicate()) {
            observed_inputs.insert(col.index());
        }
        match filter.projection() {
            Some(proj) => {
                for (out_idx, &in_idx) in proj.iter().enumerate() {
                    if !unobserved_out.contains(&out_idx) {
                        observed_inputs.insert(in_idx);
                    }
                }
            }
            None => {
                for i in 0..in_len {
                    if !unobserved_out.contains(&i) {
                        observed_inputs.insert(i);
                    }
                }
            }
        }
        return (0..in_len)
            .filter(|i| !observed_inputs.contains(i))
            .collect();
    }

    if let Some(decode) = node.downcast_ref::<TantivyDecodeExec>() {
        let mut unobserved = unobserved_out.clone();
        for field in decode.deferred_fields() {
            unobserved.remove(&field.col_idx);
        }
        return unobserved;
    }

    if let Some(fetch) = node.downcast_ref::<TantivyFetchExec>() {
        let mut unobserved = unobserved_out.clone();
        for field in fetch.fetch_fields() {
            unobserved.remove(&field.col_idx);
        }
        return unobserved;
    }

    if node.is::<CoalescePartitionsExec>() {
        return unobserved_out.clone();
    }

    HashSet::new()
}

/// Maps `unobserved_out` (column indices in `join.schema()` never observed above `join`)
/// back to `(left_unobserved, right_unobserved)` in each child's schema, excluding columns
/// read internally by `join.on()` or `join.filter()`.
fn map_unobserved_cols_through_join(
    join: &HashJoinExec,
    unobserved_out: &HashSet<usize>,
) -> (HashSet<usize>, HashSet<usize>) {
    let left_raw_len = join.left().schema().fields().len();
    let right_raw_len = join.right().schema().fields().len();
    let observed_join_cols: HashSet<usize> = match &join.projection {
        Some(proj) => proj
            .iter()
            .enumerate()
            .filter_map(|(out_idx, &join_idx)| {
                (!unobserved_out.contains(&out_idx)).then_some(join_idx)
            })
            .collect(),
        None => (0..join.join_schema().fields().len())
            .filter(|idx| !unobserved_out.contains(idx))
            .collect(),
    };

    let mut observed_left = HashSet::new();
    let mut observed_right = HashSet::new();
    match *join.join_type() {
        JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full => {
            for idx in observed_join_cols {
                if idx < left_raw_len {
                    observed_left.insert(idx);
                } else if idx - left_raw_len < right_raw_len {
                    observed_right.insert(idx - left_raw_len);
                }
            }
        }
        JoinType::LeftSemi | JoinType::LeftAnti | JoinType::LeftMark => {
            for idx in observed_join_cols {
                if idx < left_raw_len {
                    observed_left.insert(idx);
                }
            }
        }
        JoinType::RightSemi | JoinType::RightAnti | JoinType::RightMark => {
            for idx in observed_join_cols {
                if idx < right_raw_len {
                    observed_right.insert(idx);
                }
            }
        }
    }

    for (l_expr, r_expr) in join.on() {
        for col in collect_columns(l_expr) {
            observed_left.insert(col.index());
        }
        for col in collect_columns(r_expr) {
            observed_right.insert(col.index());
        }
    }
    if let Some(filter) = join.filter() {
        for ci in filter.column_indices() {
            match ci.side {
                JoinSide::Left => {
                    observed_left.insert(ci.index);
                }
                JoinSide::Right => {
                    observed_right.insert(ci.index);
                }
                JoinSide::None => {}
            }
        }
    }

    let left_unobserved = (0..left_raw_len)
        .filter(|i| !observed_left.contains(i))
        .collect();
    let right_unobserved = (0..right_raw_len)
        .filter(|i| !observed_right.contains(i))
        .collect();
    (left_unobserved, right_unobserved)
}

#[derive(Clone)]
struct MarkDisjunctionState {
    /// Positive disjunctive arms of an enclosing `FilterExec` at the current node's schema.
    arms: Vec<Arc<dyn PhysicalExpr>>,
    /// Column indices at the current node whose values are dropped by or above the enclosing
    /// `FilterExec` and never observed outside the disjunction itself.
    unobserved_cols: HashSet<usize>,
    /// `true` at the outermost mark join beneath the `FilterExec` (which may drop rows failing
    /// every arm of the disjunction directly).
    is_outermost_mark_join: bool,
}

impl MarkDisjunctionState {
    fn from_filter(filter: &FilterExec, outer_unobserved: &HashSet<usize>) -> Option<Self> {
        let mut arms = Vec::new();
        split_disjunction(filter.predicate(), &mut arms);
        if arms.is_empty() {
            return None;
        }
        let in_len = filter.input().schema().fields().len();
        let unobserved_cols = match filter.projection() {
            Some(proj) => {
                let mut observed_inputs = HashSet::new();
                for (out_idx, &in_idx) in proj.iter().enumerate() {
                    if !outer_unobserved.contains(&out_idx) {
                        observed_inputs.insert(in_idx);
                    }
                }
                (0..in_len)
                    .filter(|i| !observed_inputs.contains(i))
                    .collect()
            }
            None => outer_unobserved.clone(),
        };
        Some(Self {
            arms,
            unobserved_cols,
            is_outermost_mark_join: true,
        })
    }

    fn map_through_passthrough(&self, node: &Arc<dyn ExecutionPlan>) -> Result<Option<Self>> {
        let unobserved_cols = map_unobserved_cols_through_node(node, &self.unobserved_cols);

        if let Some(proj) = node.downcast_ref::<ProjectionExec>() {
            let proj_exprs = proj.expr();
            let mut mapped_arms = Vec::with_capacity(self.arms.len());
            for arm in &self.arms {
                let Some(mapped) = map_expr_columns(arm, |col| {
                    proj_exprs.get(col.index()).map(|pe| Arc::clone(&pe.expr))
                })?
                else {
                    return Ok(None);
                };
                mapped_arms.push(mapped);
            }
            return Ok(Some(Self {
                arms: mapped_arms,
                unobserved_cols,
                is_outermost_mark_join: self.is_outermost_mark_join,
            }));
        }

        let filter_or_vis_proj = node
            .downcast_ref::<VisibilityFilterExec>()
            .map(|v| v.projection())
            .or_else(|| {
                node.downcast_ref::<FilterExec>()
                    .map(|f| f.projection().as_deref())
            });
        if let Some(maybe_proj) = filter_or_vis_proj {
            let mapped_arms = if let Some(proj) = maybe_proj {
                let in_schema = node.children()[0].schema();
                let mut mapped_arms = Vec::with_capacity(self.arms.len());
                for arm in &self.arms {
                    let Some(mapped) =
                        map_expr_columns(arm, |col| unproject_column(col, proj, &in_schema))?
                    else {
                        return Ok(None);
                    };
                    mapped_arms.push(mapped);
                }
                mapped_arms
            } else {
                self.arms.clone()
            };
            return Ok(Some(Self {
                arms: mapped_arms,
                unobserved_cols,
                is_outermost_mark_join: self.is_outermost_mark_join,
            }));
        }

        if let Some(decode) = node.downcast_ref::<TantivyDecodeExec>() {
            let deferred = decode.deferred_fields();
            let references_deferred = self.arms.iter().any(|arm| {
                collect_columns(arm)
                    .iter()
                    .any(|c| deferred.iter().any(|f| f.col_idx == c.index()))
            });
            if references_deferred {
                return Ok(None);
            }
            return Ok(Some(Self {
                arms: self.arms.clone(),
                unobserved_cols,
                is_outermost_mark_join: self.is_outermost_mark_join,
            }));
        }

        if let Some(fetch) = node.downcast_ref::<TantivyFetchExec>() {
            let fetched = fetch.fetch_fields();
            let references_fetched = self.arms.iter().any(|arm| {
                collect_columns(arm)
                    .iter()
                    .any(|c| fetched.iter().any(|f| f.col_idx == c.index()))
            });
            if references_fetched {
                return Ok(None);
            }
            return Ok(Some(Self {
                arms: self.arms.clone(),
                unobserved_cols,
                is_outermost_mark_join: self.is_outermost_mark_join,
            }));
        }

        if node.is::<CoalescePartitionsExec>() {
            return Ok(Some(Self {
                arms: self.arms.clone(),
                unobserved_cols,
                is_outermost_mark_join: self.is_outermost_mark_join,
            }));
        }

        Ok(None)
    }

    /// Consumes this disjunction state at a `LeftMark` / `RightMark` `HashJoinExec`, returning
    /// `(mark_eval, child_disjunction)` for the preserved scored branch.
    fn consume_for_mark_join(
        &self,
        join: &HashJoinExec,
    ) -> Result<Option<(MarkEvalMode, Option<Self>)>> {
        let join_type = *join.join_type();
        let left_len = join.left().schema().fields().len();
        let right_len = join.right().schema().fields().len();
        let (mark_join_idx, preserved_side, preserved_len) = match join_type {
            JoinType::LeftMark => (left_len, ExprSide::LeftOnly, left_len),
            JoinType::RightMark => (right_len, ExprSide::RightOnly, right_len),
            _ => return Ok(None),
        };

        let mut unproj_arms = Vec::with_capacity(self.arms.len());
        for arm in &self.arms {
            let Some(unproj) = unproject_join_expr(join, arm)? else {
                return Ok(None);
            };
            unproj_arms.push(unproj);
        }

        // Map unobserved output columns back to unprojected join-schema coordinates.
        let unproj_unobserved: HashSet<usize> = match &join.projection {
            Some(proj) => {
                let mut observed_join_cols = HashSet::new();
                for (out_idx, &join_idx) in proj.iter().enumerate() {
                    if !self.unobserved_cols.contains(&out_idx) {
                        observed_join_cols.insert(join_idx);
                    }
                }
                (0..join.join_schema().fields().len())
                    .filter(|i| !observed_join_cols.contains(i))
                    .collect()
            }
            None => self.unobserved_cols.clone(),
        };

        let mut saw_positive_mark = false;
        let mut other_arms = Vec::new();
        for arm in unproj_arms {
            if is_positive_mark_arm(&arm, mark_join_idx) {
                saw_positive_mark = true;
            } else if collect_columns(&arm)
                .iter()
                .any(|c| c.index() == mark_join_idx)
            {
                // Non-positive reference to this mark column (e.g. `NOT mark`, `mark = false`).
                return Ok(None);
            } else {
                let side = classify_expr_side_for_join(&arm, join_type, left_len, right_len);
                if side != preserved_side && side != ExprSide::Constant {
                    return Ok(None);
                }
                // Both `LeftMark` and `RightMark` place preserved columns at `0..preserved_len`,
                // so preserved-side column indices already match the preserved child's schema.
                other_arms.push(arm);
            }
        }

        if !saw_positive_mark {
            return Ok(None);
        }

        let mark_is_unobserved = unproj_unobserved.contains(&mark_join_idx);
        // Volatile arms must not be evaluated in both `RankJoinStream::short_circuit`
        // and the enclosing `FilterExec`: two evaluations can disagree and drop rows
        // whose inner join matched (or run side effects twice). Only non-volatile
        // arms may short-circuit `RA` lookups, and `drop_unmatched` is only sound
        // when every other arm is covered by `short_circuit` (so `!short_circuit &&
        // !matched` guarantees the full disjunction is false).
        let pure_other_arms: Vec<Arc<dyn PhysicalExpr>> = other_arms
            .iter()
            .filter(|arm| !is_volatile(arm))
            .cloned()
            .collect();
        let all_other_arms_pure = pure_other_arms.len() == other_arms.len();
        let short_circuit = if mark_is_unobserved && !pure_other_arms.is_empty() {
            Some(fold_or(pure_other_arms))
        } else {
            None
        };
        let drop_unmatched = self.is_outermost_mark_join
            && (other_arms.is_empty() || (all_other_arms_pure && short_circuit.is_some()));

        let preserved_join_side = match join_type {
            JoinType::LeftMark => JoinSide::Left,
            JoinType::RightMark => JoinSide::Right,
            _ => unreachable!(),
        };
        let mut join_observed = HashSet::new();
        for (l, r) in join.on() {
            let expr = match preserved_join_side {
                JoinSide::Left => l,
                JoinSide::Right => r,
                JoinSide::None => unreachable!(),
            };
            for col in collect_columns(expr) {
                join_observed.insert(col.index());
            }
        }
        if let Some(filter) = join.filter() {
            for ci in filter.column_indices() {
                if ci.side == preserved_join_side {
                    join_observed.insert(ci.index);
                }
            }
        }
        let child_unobserved: HashSet<usize> = unproj_unobserved
            .into_iter()
            .filter(|&idx| idx < preserved_len && !join_observed.contains(&idx))
            .collect();
        let child_state = (!other_arms.is_empty()).then_some(Self {
            arms: other_arms,
            unobserved_cols: child_unobserved,
            is_outermost_mark_join: false,
        });

        Ok(Some((
            MarkEvalMode::Mark {
                short_circuit,
                drop_unmatched,
            },
            child_state,
        )))
    }
}

fn split_disjunction(expr: &Arc<dyn PhysicalExpr>, out: &mut Vec<Arc<dyn PhysicalExpr>>) {
    if let Some(bin) = expr.downcast_ref::<BinaryExpr>()
        && *bin.op() == Operator::Or
    {
        split_disjunction(bin.left(), out);
        split_disjunction(bin.right(), out);
        return;
    }
    out.push(Arc::clone(expr));
}

fn fold_or(exprs: Vec<Arc<dyn PhysicalExpr>>) -> Arc<dyn PhysicalExpr> {
    exprs
        .into_iter()
        .reduce(|acc, e| Arc::new(BinaryExpr::new(acc, Operator::Or, e)))
        .expect("fold_or requires at least one expression")
}

fn is_true_literal(expr: &Arc<dyn PhysicalExpr>) -> bool {
    expr.downcast_ref::<Literal>()
        .is_some_and(|lit| matches!(lit.value(), ScalarValue::Boolean(Some(true))))
}

fn is_positive_mark_arm(expr: &Arc<dyn PhysicalExpr>, mark_idx: usize) -> bool {
    if expr
        .downcast_ref::<Column>()
        .is_some_and(|c| c.index() == mark_idx)
    {
        return true;
    }
    if let Some(bin) = expr.downcast_ref::<BinaryExpr>()
        && *bin.op() == Operator::Eq
    {
        let left_mark = bin
            .left()
            .downcast_ref::<Column>()
            .is_some_and(|c| c.index() == mark_idx);
        let right_mark = bin
            .right()
            .downcast_ref::<Column>()
            .is_some_and(|c| c.index() == mark_idx);
        return (left_mark && is_true_literal(bin.right()))
            || (right_mark && is_true_literal(bin.left()));
    }
    false
}

fn has_mark_join(plan: &Arc<dyn ExecutionPlan>) -> bool {
    plan.exists(|n| {
        Ok(n.downcast_ref::<HashJoinExec>()
            .is_some_and(|j| matches!(*j.join_type(), JoinType::LeftMark | JoinType::RightMark)))
    })
    .unwrap_or(false)
}

/// Caps `FilterExec`'s output `LimitedBatchCoalescer` target batch size to `cap` when `plan` is a
/// `FilterExec` sitting above a top-K `RankJoinExec` or lazy-sorted probe join.
///
/// When `VisibilityFilterExec` sits between `LimitExec(fetch=K)` and `FilterExec`, DataFusion's
/// `LimitPushdown` cannot push `fetch=K` into `FilterExec`, leaving `FilterExec` coalescing up to
/// 8,192 surviving rows before emitting its first batch and forcing `RankJoinExec` to pull orders
/// of magnitude more `SA` rows and `RA` lookups than needed for `LIMIT K`.
fn cap_filter_batch_size(
    plan: Arc<dyn ExecutionPlan>,
    cap: usize,
) -> Result<Arc<dyn ExecutionPlan>> {
    if let Some(filter) = plan.downcast_ref::<FilterExec>() {
        let target = cap.min(filter.batch_size()).max(1);
        if target < filter.batch_size() {
            return Ok(Arc::new(filter.with_batch_size(target)?));
        }
    }
    Ok(plan)
}

#[derive(Clone)]
struct ScoredBranchContext {
    min_rows: usize,
    join_mode: PartitionMode,
    field_sort_policy: FieldSortPolicy,
    selectivity_gate: SelectivityGate,
    level: BranchLevel,
    /// Cap applied to `FilterExec::with_batch_size` along the pure-`SA` spine so
    /// `LimitedBatchCoalescer` emits after `K` rows instead of buffering 8,192 rows when
    /// `VisibilityFilterExec` or an enclosing join blocks `LimitPushdown`.
    filter_batch_cap: Option<usize>,
    mark_disjunctions: Vec<MarkDisjunctionState>,
    /// Columns in the current node's output schema that are never observed above it (e.g.
    /// dropped by an outer `ProjectionExec` below `SortExec`, before `ProjectionPushdown`
    /// embeds that projection into `FilterExec`).
    outer_unobserved_cols: HashSet<usize>,
}

fn try_rewrite_scored_branch(
    node: &Arc<dyn ExecutionPlan>,
    required_ordering: &LexOrdering,
    parent_key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
    ctx: ScoredBranchContext,
    eager_fields: &mut Vec<PhysicalDeferredField>,
) -> RewriteResult<(Arc<dyn ExecutionPlan>, SubtreeScoreStats)> {
    // `FilterExec`'s `LimitedBatchCoalescer` swallows empty batches from `RA` point lookups
    // and `KeepAliveForRa` exhaustion, breaking `RankJoinExec`'s 1-to-1 `RA` protocol and
    // hanging when an enclosing `RankJoinExec` pushes lookup filters into this branch
    // (`!parent_key_sets.is_empty()`). When `parent_key_sets.is_empty()` (above the root
    // `RankJoinExec`, or on a pure-`SA` branch of a single-sided `NRJN` join whose leaf uses
    // `ExhaustionBehavior::TerminateStream`), `FilterExec` terminates cleanly on `None`.
    if !parent_key_sets.is_empty() && node.is::<FilterExec>() {
        return Err(RankJoinDeclineReason::UnsupportedPlanNode(node.name().to_string()).into());
    }
    if let Some(child_ordering) = map_ordering_through_passthrough(node, required_ordering)? {
        let child_key_sets = map_key_sets_through_passthrough(node, parent_key_sets)
            .ok_or(RankJoinDeclineReason::UnsupportedJoinKeys)?;
        let filter_batch_cap = ctx.filter_batch_cap;
        let mut next_mark_disjunctions = Vec::with_capacity(ctx.mark_disjunctions.len() + 1);
        for state in &ctx.mark_disjunctions {
            if let Some(mapped) = state.map_through_passthrough(node)? {
                next_mark_disjunctions.push(mapped);
            }
        }
        if let Some(filter) = node.downcast_ref::<FilterExec>()
            && has_mark_join(filter.input())
            && let Some(state) =
                MarkDisjunctionState::from_filter(filter, &ctx.outer_unobserved_cols)
        {
            next_mark_disjunctions.push(state);
        }
        let next_outer_unobserved =
            map_unobserved_cols_through_node(node, &ctx.outer_unobserved_cols);
        let mut child_ctx = ctx;
        child_ctx.mark_disjunctions = next_mark_disjunctions;
        child_ctx.outer_unobserved_cols = next_outer_unobserved;
        let (new_child, stats) = try_rewrite_scored_branch(
            node.children()[0],
            &child_ordering,
            &child_key_sets,
            child_ctx,
            eager_fields,
        )?;
        if let Some(decode) = node.downcast_ref::<TantivyDecodeExec>() {
            collect_decode_sort_fields(decode, required_ordering, eager_fields);
        }
        let mut rebuilt = replace_children_if_necessary(Arc::clone(node), vec![new_child])?;
        if let Some(cap) = filter_batch_cap {
            rebuilt = cap_filter_batch_size(rebuilt, cap)?;
        }
        return Ok((rebuilt, stats));
    }
    if is_passthrough_node(node) || node.is::<FilterExec>() {
        return Err(RankJoinDeclineReason::UnsupportedScoreExpression.into());
    }

    if ctx.level == BranchLevel::ChildBranch
        && let Some(scan) = node.downcast_ref::<PgSearchScanPlan>()
    {
        if !leaf_supports_key_sets(scan, parent_key_sets) {
            return Err(RankJoinDeclineReason::UnsupportedJoinKeys.into());
        }
        return Ok(try_rewrite_scored_leaf(
            scan,
            required_ordering,
            ctx.join_mode,
            ctx.field_sort_policy,
        )?);
    }

    let join = node
        .downcast_ref::<HashJoinExec>()
        .ok_or_else(|| RankJoinDeclineReason::UnsupportedPlanNode(node.name().to_string()))?;
    check_hash_join_eligible(join, parent_key_sets)?;

    let unprojected_ordering = unproject_join_ordering(join, required_ordering)?;
    let left_schema = join.left().schema();
    let right_schema = join.right().schema();
    let left_len = join_schema_left_len(*join.join_type(), &left_schema);
    let left_raw_len = left_schema.fields().len();
    let right_raw_len = right_schema.fields().len();
    let decomposed = analyze_join_score_expr(
        &unprojected_ordering[0],
        *join.join_type(),
        &left_schema,
        &right_schema,
    )
    .ok_or(RankJoinDeclineReason::UnsupportedScoreExpression)?;

    let uses_left = decomposed.combiner.uses_left();
    let uses_right = decomposed.combiner.uses_right();
    match *join.join_type() {
        JoinType::Inner => {}
        JoinType::LeftSemi | JoinType::LeftMark if uses_left && !uses_right => {}
        JoinType::RightSemi | JoinType::RightMark if uses_right && !uses_left => {}
        other => return Err(RankJoinDeclineReason::UnsupportedJoinType(other).into()),
    }
    let is_mark_join = matches!(*join.join_type(), JoinType::LeftMark | JoinType::RightMark);
    let (mark_eval, child_mark_disjunctions, defer_selectivity_to_root) = if is_mark_join {
        let mut matched = None;
        for state in &ctx.mark_disjunctions {
            if let Some((eval_mode, child_state)) = state.consume_for_mark_join(join)? {
                matched = Some((
                    eval_mode,
                    child_state.into_iter().collect::<Vec<_>>(),
                    !state.is_outermost_mark_join,
                ));
                break;
            }
        }
        matched.unwrap_or((
            MarkEvalMode::Mark {
                short_circuit: None,
                drop_unmatched: false,
            },
            Vec::new(),
            true,
        ))
    } else {
        (MarkEvalMode::None, Vec::new(), false)
    };
    let has_disjunctive_scans = any_scan(node, PgSearchScanPlan::is_tagless_disjunctive);

    // Tagless disjunctive (`ScanMode::Disjunctive`) joins require `combiner` to satisfy
    // disjunctive positivity (`f(s_l, s_r) > 0 <=> s_l > 0 || s_r > 0`), rejecting both
    // single-sided (`NRJN`) combiners (which remain on `ScanMode::Tagged` with the join's
    // tag filter intact) and positive constant offsets (where an unmatched `(0, 0)` pair
    // would evaluate to `> 0.0`).
    // TODO: Support additive constant offsets (e.g. `s_l + s_r + c`) on tagless disjunctive
    // joins rather than declining (e.g. by tracking each child's zero-match baseline score or
    // stripping order-preserving additive constants from the combiner).
    if has_disjunctive_scans && !decomposed.combiner.preserves_disjunctive_positivity() {
        return Err(if !uses_left || !uses_right {
            RankJoinDeclineReason::DisjunctiveSingleSidedScoreSort.into()
        } else {
            RankJoinDeclineReason::DisjunctiveCombinerNotPositive.into()
        });
    }

    // Two-sided score joins (`uses_left && uses_right`) over conjunctive (`ScanMode::Standard`)
    // inputs suffer from multiplicative RA miss rates across independent predicates and slow
    // additive upper-bound decay compared to parallel MPP `HashJoinExec` with dynamic filter
    // pushdown. Only plan two-sided `RankJoinExec` when the subtree contains tagless disjunctive
    // (`ScanMode::Disjunctive`) scans (where the alternative `ScanMode::Tagged` must scan every
    // row matching `base_query`), or when `min_rows == 0` (used in tests to force `RankJoinExec`).
    if uses_left && uses_right && ctx.min_rows > 0 && !has_disjunctive_scans {
        return Err(RankJoinDeclineReason::ConjunctiveTwoSidedJoin.into());
    }

    let (left_key_sets, right_key_sets) =
        route_join_key_sets(join, parent_key_sets, Some(&decomposed.combiner))?
            .ok_or(RankJoinDeclineReason::UnsupportedJoinKeys)?;

    let child_field_sort_policy = if ctx.field_sort_policy == FieldSortPolicy::Allowed
        && matches!(
            decomposed.combiner,
            ScoreCombiner::LeftScore | ScoreCombiner::RightScore
        ) {
        FieldSortPolicy::Allowed
    } else {
        FieldSortPolicy::Disallowed
    };
    let (left_unobserved, right_unobserved) =
        map_unobserved_cols_through_join(join, &ctx.outer_unobserved_cols);
    let left_child_ctx = ScoredBranchContext {
        min_rows: ctx.min_rows,
        join_mode: ctx.join_mode,
        field_sort_policy: child_field_sort_policy,
        selectivity_gate: ctx.selectivity_gate,
        level: BranchLevel::ChildBranch,
        filter_batch_cap: ctx.filter_batch_cap,
        mark_disjunctions: if uses_left {
            child_mark_disjunctions.clone()
        } else {
            Vec::new()
        },
        outer_unobserved_cols: left_unobserved,
    };
    let right_child_ctx = ScoredBranchContext {
        min_rows: ctx.min_rows,
        join_mode: ctx.join_mode,
        field_sort_policy: child_field_sort_policy,
        selectivity_gate: ctx.selectivity_gate,
        level: BranchLevel::ChildBranch,
        filter_batch_cap: ctx.filter_batch_cap,
        mark_disjunctions: if uses_right {
            child_mark_disjunctions
        } else {
            Vec::new()
        },
        outer_unobserved_cols: right_unobserved,
    };

    let remap_mark_score_decline = |err: RankJoinRewriteError| -> RankJoinRewriteError {
        if is_mark_join
            && matches!(
                err,
                RankJoinRewriteError::Declined(
                    RankJoinDeclineReason::DisjunctiveSingleSidedScoreSort
                )
            )
        {
            RankJoinDeclineReason::MarkJoinDisjunctiveScoreSort.into()
        } else {
            err
        }
    };

    let (new_left, left_stats) = if uses_left {
        let mut left_sort_exprs = vec![decomposed.left_sort_expr.clone()];
        if !uses_right
            && unprojected_ordering.iter().skip(1).all(|tb| {
                classify_expr_side_for_join(
                    &tb.expr,
                    *join.join_type(),
                    left_raw_len,
                    right_raw_len,
                ) == ExprSide::LeftOnly
            })
        {
            left_sort_exprs.extend(unprojected_ordering.iter().skip(1).cloned());
        }
        let left_ordering = LexOrdering::new(left_sort_exprs)
            .ok_or(RankJoinDeclineReason::UnsupportedScoreExpression)?;
        try_rewrite_scored_branch(
            join.left(),
            &left_ordering,
            &left_key_sets,
            left_child_ctx,
            eager_fields,
        )
        .map_err(&remap_mark_score_decline)?
    } else {
        try_rewrite_unscored_branch(join.left(), &left_key_sets, ctx.join_mode)?
    };

    let (new_right, right_stats) = if uses_right {
        let mut right_sort_exprs = vec![decomposed.right_sort_expr.clone()];
        if !uses_left
            && unprojected_ordering.iter().skip(1).all(|tb| {
                classify_expr_side_for_join(
                    &tb.expr,
                    *join.join_type(),
                    left_raw_len,
                    right_raw_len,
                ) == ExprSide::RightOnly
            })
        {
            for tb in unprojected_ordering.iter().skip(1) {
                right_sort_exprs.push(PhysicalSortExpr {
                    expr: shift_right_expr(&tb.expr, left_len)?,
                    options: tb.options,
                });
            }
        }
        let right_ordering = LexOrdering::new(right_sort_exprs)
            .ok_or(RankJoinDeclineReason::UnsupportedScoreExpression)?;
        try_rewrite_scored_branch(
            join.right(),
            &right_ordering,
            &right_key_sets,
            right_child_ctx,
            eager_fields,
        )
        .map_err(&remap_mark_score_decline)?
    } else {
        try_rewrite_unscored_branch(join.right(), &right_key_sets, ctx.join_mode)?
    };

    let combine_gate = if defer_selectivity_to_root {
        SelectivityGate::DeferUntilProbeCheck
    } else {
        ctx.selectivity_gate
    };
    let combined_stats = SubtreeScoreStats::combine(
        &decomposed.combiner,
        *join.join_type(),
        left_stats,
        right_stats,
        classify_hash_join_key_kind(join),
        ctx.min_rows,
        combine_gate,
    )?;

    let rank_join = RankJoinExec::try_new_with_mark_eval(
        RankJoinInputs {
            left: new_left,
            right: new_right,
        },
        join.on().to_vec(),
        join.filter().cloned(),
        *join.join_type(),
        join.projection.as_deref().map(<[usize]>::to_vec),
        ctx.join_mode,
        RankJoinSortExprs {
            left: decomposed.left_sort_expr,
            right: decomposed.right_sort_expr,
            output: required_ordering.clone(),
        },
        decomposed.combiner,
        mark_eval,
    )?;

    Ok((Arc::new(rank_join), combined_stats))
}

fn any_scan(
    node: &Arc<dyn ExecutionPlan>,
    mut pred: impl FnMut(&PgSearchScanPlan) -> bool,
) -> bool {
    node.exists(|n| Ok(n.downcast_ref::<PgSearchScanPlan>().is_some_and(&mut pred)))
        .unwrap_or(false)
}

fn is_passthrough_node(node: &Arc<dyn ExecutionPlan>) -> bool {
    node.is::<ProjectionExec>()
        || node.is::<VisibilityFilterExec>()
        || node.is::<CoalescePartitionsExec>()
        || node.is::<TantivyDecodeExec>()
        || node.is::<TantivyFetchExec>()
}

/// Returns `true` when `proj` is a pure alias-free distinct-column projection whose child chain
/// terminates at an operator that embeds projections (`HashJoinExec` -> `RankJoinExec` or
/// `VisibilityFilterExec`), so `ProjectionPushdown` will absorb `proj` before `FilterPushdown`
/// runs.
fn projection_will_be_embedded(proj: &ProjectionExec) -> bool {
    let mut seen = BTreeSet::new();
    let is_pure_column_subset = proj.expr().iter().all(|pe| {
        pe.expr
            .downcast_ref::<Column>()
            .is_some_and(|c| c.name() == pe.alias && seen.insert(c.index()))
    });
    if !is_pure_column_subset {
        return false;
    }
    let mut child = proj.input();
    while let Some(inner_proj) = child.downcast_ref::<ProjectionExec>() {
        if !inner_proj.expr().iter().all(|pe| {
            pe.expr
                .downcast_ref::<Column>()
                .is_some_and(|c| c.name() == pe.alias)
        }) {
            return false;
        }
        child = inner_proj.input();
    }
    if child.is::<CoalescePartitionsExec>() {
        child = child.children()[0];
    }
    child.is::<HashJoinExec>() || child.is::<VisibilityFilterExec>()
}

/// Maps `key_sets` across a pass-through single-child operator (`ProjectionExec`,
/// `VisibilityFilterExec`, `TantivyDecodeExec`, `TantivyFetchExec`, `CoalescePartitionsExec`),
/// requiring every mapped key to remain a plain `Column`.
fn map_key_sets_through_passthrough(
    node: &Arc<dyn ExecutionPlan>,
    key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
) -> Option<Vec<Vec<Arc<dyn PhysicalExpr>>>> {
    if key_sets.is_empty() {
        return (is_passthrough_node(node) || node.is::<FilterExec>()).then(Vec::new);
    }
    if let Some(proj) = node.downcast_ref::<ProjectionExec>() {
        let proj_exprs = proj.expr();
        let will_embed = projection_will_be_embedded(proj);
        return key_sets
            .iter()
            .map(|keys| {
                keys.iter()
                    .map(|key| {
                        let col = key.downcast_ref::<Column>()?;
                        let pe = proj_exprs.get(col.index())?;
                        // DataFusion's `ProjectionExec::gather_filters_for_pushdown` resolves
                        // output columns by alias name (`Schema::index_of` / `column_with_name`),
                        // which collides when multiple output columns share the same alias and
                        // the `ProjectionExec` is not absorbed into its child by `ProjectionPushdown`.
                        if !will_embed
                            && proj_exprs
                                .iter()
                                .filter(|other| other.alias == pe.alias)
                                .count()
                                > 1
                        {
                            return None;
                        }
                        pe.expr.is::<Column>().then(|| Arc::clone(&pe.expr))
                    })
                    .collect()
            })
            .collect();
    }
    if let Some(filter) = node.downcast_ref::<FilterExec>() {
        let Some(proj) = filter.projection() else {
            return Some(key_sets.to_vec());
        };
        let in_schema = filter.input().schema();
        return key_sets
            .iter()
            .map(|keys| {
                keys.iter()
                    .map(|key| unproject_column(key.downcast_ref::<Column>()?, proj, &in_schema))
                    .collect()
            })
            .collect();
    }
    if let Some(vis) = node.downcast_ref::<VisibilityFilterExec>() {
        let Some(proj) = vis.projection() else {
            return Some(key_sets.to_vec());
        };
        let in_schema = vis.children()[0].schema();
        return key_sets
            .iter()
            .map(|keys| {
                keys.iter()
                    .map(|key| unproject_column(key.downcast_ref::<Column>()?, proj, &in_schema))
                    .collect()
            })
            .collect();
    }
    if node.is::<CoalescePartitionsExec>() {
        return Some(key_sets.to_vec());
    }
    if node.is::<TantivyDecodeExec>() || node.is::<TantivyFetchExec>() {
        let out_schema = node.schema();
        let in_schema = node.children()[0].schema();
        let valid = key_sets.iter().flatten().all(|key| {
            let Some(col) = key.downcast_ref::<Column>() else {
                return false;
            };
            col.index() < out_schema.fields().len()
                && col.index() < in_schema.fields().len()
                && out_schema.field(col.index()).data_type()
                    == in_schema.field(col.index()).data_type()
        });
        return valid.then(|| key_sets.to_vec());
    }
    None
}

/// Returns the number of left-side columns in `join.join_schema()` (`0` for `RightSemi` and
/// `RightMark`, whose `join_schema` starts with right-side columns `0..right_len`, and
/// `left_schema.fields().len()` for `Inner`, `LeftSemi`, and `LeftMark`).
fn join_schema_left_len(join_type: JoinType, left_schema: &SchemaRef) -> usize {
    match join_type {
        JoinType::RightSemi | JoinType::RightMark => 0,
        _ => left_schema.fields().len(),
    }
}

/// Routes incoming `parent_key_sets` across `join` to its `left` and `right` children, and
/// appends `join.on()`'s own `RA` lookup keys for each side that can be `RA`-probed.
fn route_join_key_sets(
    join: &HashJoinExec,
    parent_key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
    combiner: Option<&ScoreCombiner>,
) -> Result<Option<(JoinKeySets, JoinKeySets)>> {
    let uses_left = combiner.is_some_and(ScoreCombiner::uses_left);
    let uses_right = combiner.is_some_and(ScoreCombiner::uses_right);
    let join_type = *join.join_type();
    let left_len = join_schema_left_len(join_type, &join.left().schema());
    let left_raw_len = join.left().schema().fields().len();
    let right_raw_len = join.right().schema().fields().len();
    let mut left_key_sets = Vec::new();
    let mut right_key_sets = Vec::new();

    for key_set in parent_key_sets {
        if key_set.is_empty() {
            return Ok(None);
        }
        let mut target_side: Option<ExprSide> = None;
        let mut shifted = Vec::with_capacity(key_set.len());
        for key in key_set {
            if !key.is::<Column>() {
                return Ok(None);
            }
            let Some(unproj_key) = unproject_join_expr(join, key)? else {
                return Ok(None);
            };
            if !unproj_key.is::<Column>() {
                return Ok(None);
            }
            let side =
                classify_expr_side_for_join(&unproj_key, join_type, left_raw_len, right_raw_len);
            if !matches!(side, ExprSide::LeftOnly | ExprSide::RightOnly) {
                return Ok(None);
            }
            if target_side.replace(side).is_some_and(|prev| prev != side) {
                return Ok(None);
            }
            let child_expr = if side == ExprSide::LeftOnly {
                unproj_key
            } else {
                shift_right_expr(&unproj_key, left_len)?
            };
            shifted.push(child_expr);
        }
        match target_side {
            Some(ExprSide::LeftOnly) => left_key_sets.push(shifted),
            Some(ExprSide::RightOnly) => right_key_sets.push(shifted),
            _ => return Ok(None),
        }
    }

    // Matches `RankJoinExec::gather_filters_for_pushdown`:
    // - `left` receives `left_lookup_filter` when `uses_right || !parent_key_sets.is_empty()`
    // - `right` receives `right_lookup_filter` when `uses_left || !parent_key_sets.is_empty()`
    if uses_right || !parent_key_sets.is_empty() {
        left_key_sets.push(join.on().iter().map(|(l, _)| Arc::clone(l)).collect());
    }
    if uses_left || !parent_key_sets.is_empty() {
        right_key_sets.push(join.on().iter().map(|(_, r)| Arc::clone(r)).collect());
    }

    Ok(Some((left_key_sets, right_key_sets)))
}

fn leaf_supports_key_sets(
    scan: &PgSearchScanPlan,
    key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
) -> bool {
    key_sets.iter().flatten().all(|key| {
        key.downcast_ref::<Column>()
            .is_some_and(|col| scan.supports_ra_lookup_column(col.index()))
    })
}

fn leaf_supports_probe_pushdown(
    scan: &PgSearchScanPlan,
    key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
) -> bool {
    key_sets.iter().flatten().all(|key| {
        key.downcast_ref::<Column>()
            .is_some_and(|col| scan.supports_probe_dynamic_filter_column(col.index()))
    })
}

/// Inspects and rewrites an unscored child branch of a single-sided (`NRJN`) join: either a
/// leaf `PgSearchScanPlan` in `ScanMode::Standard` or `ScanMode::Tagged`, or a nested
/// `HashJoinExec` whose parent join keys map cleanly to one child side for cascading `RA` lookups.
fn try_rewrite_unscored_branch(
    node: &Arc<dyn ExecutionPlan>,
    parent_key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
    join_mode: PartitionMode,
) -> RewriteResult<(Arc<dyn ExecutionPlan>, SubtreeScoreStats)> {
    if parent_key_sets.is_empty() {
        return Err(RankJoinDeclineReason::UnsupportedJoinKeys.into());
    }
    // `FilterExec` cannot sit beneath a `RankJoinExec`: its `LimitedBatchCoalescer` swallows
    // empty batches from `lazy_sort=0` RA lookups / SA exhaustion and loops forever.
    if node.is::<FilterExec>() {
        return Err(RankJoinDeclineReason::UnsupportedPlanNode(node.name().to_string()).into());
    }
    if let Some(child_key_sets) = map_key_sets_through_passthrough(node, parent_key_sets) {
        let (new_child, stats) =
            try_rewrite_unscored_branch(node.children()[0], &child_key_sets, join_mode)?;
        let rebuilt = replace_children_if_necessary(Arc::clone(node), vec![new_child])?;
        return Ok((rebuilt, stats));
    }
    if is_passthrough_node(node) {
        return Err(RankJoinDeclineReason::UnsupportedJoinKeys.into());
    }
    if let Some(join) = node.downcast_ref::<HashJoinExec>() {
        check_hash_join_eligible(join, parent_key_sets)?;
        let (left_key_sets, right_key_sets) = route_join_key_sets(join, parent_key_sets, None)?
            .ok_or(RankJoinDeclineReason::UnsupportedJoinKeys)?;

        let (new_left, left_stats) =
            try_rewrite_unscored_branch(join.left(), &left_key_sets, join_mode)?;
        let (new_right, right_stats) =
            try_rewrite_unscored_branch(join.right(), &right_key_sets, join_mode)?;
        let max_leaf_total_docs = left_stats
            .max_leaf_total_docs
            .max(right_stats.max_leaf_total_docs);
        let ra_selectivity = RaSelectivity(
            left_stats
                .ra_selectivity
                .0
                .and(right_stats.ra_selectivity.0),
        );
        let mut stats = SubtreeScoreStats {
            estimated_rows: left_stats.estimated_rows.min(right_stats.estimated_rows),
            max_leaf_total_docs,
            ra_selectivity,
            sa_survival: SaSurvival(TopKSelectivity::ALL),
            base_conjunctive_survival: TopKSelectivity::ALL,
            mark_chain_survival: None,
            max_string_key_build_rows: left_stats
                .max_string_key_build_rows
                .max(right_stats.max_string_key_build_rows),
            tagged_selectivity: SubtreeScoreStats::combine_tagged(
                left_stats.tagged_selectivity,
                right_stats.tagged_selectivity,
            ),
            score_min: 0.0,
            score_max: 0.0,
        };
        if classify_hash_join_key_kind(join) == JoinKeyKind::StringLike {
            stats.max_string_key_build_rows = stats
                .max_string_key_build_rows
                .max(StringKeyBuildRows(stats.estimated_build_rows()));
        }
        let dummy_zero = zero_sort_expr(SortOptions {
            descending: true,
            nulls_first: false,
        });
        let rank_join = RankJoinExec::try_new(
            RankJoinInputs {
                left: new_left,
                right: new_right,
            },
            join.on().to_vec(),
            join.filter().cloned(),
            *join.join_type(),
            join.projection.as_deref().map(<[usize]>::to_vec),
            join_mode,
            RankJoinSortExprs {
                left: dummy_zero.clone(),
                right: dummy_zero.clone(),
                output: LexOrdering::new(vec![dummy_zero]).unwrap(),
            },
            ScoreCombiner::Constant(0.0),
        )?;
        return Ok((Arc::new(rank_join), stats));
    }
    let scan = node
        .downcast_ref::<PgSearchScanPlan>()
        .ok_or_else(|| RankJoinDeclineReason::UnsupportedPlanNode(node.name().to_string()))?;
    if !leaf_supports_key_sets(scan, parent_key_sets) {
        return Err(RankJoinDeclineReason::UnsupportedJoinKeys.into());
    }
    let tagged_selectivity = match scan.scan_mode() {
        ScanMode::Standard { .. } => None,
        ScanMode::Tagged { .. } => scan.estimated_tagged_selectivity(),
        _ => return Err(RankJoinDeclineReason::DisjunctiveSingleSidedScoreSort.into()),
    };
    let stats = SubtreeScoreStats {
        estimated_rows: scan.planner_estimated_rows(),
        max_leaf_total_docs: MaxLeafTotalDocs(scan.total_docs()),
        ra_selectivity: scan_ra_selectivity(scan, LeafRole::UnscoredRa),
        sa_survival: SaSurvival(TopKSelectivity::ALL),
        base_conjunctive_survival: TopKSelectivity::ALL,
        mark_chain_survival: None,
        max_string_key_build_rows: StringKeyBuildRows(0),
        tagged_selectivity,
        score_min: 0.0,
        score_max: 0.0,
    };
    let configured_scan = configure_leaf_lazy_sort(
        scan,
        LazySortConfig {
            orderby_info: None,
            ordering: None,
            initial_window: 0.0,
            unpushed_join_selectivity: TopKSelectivity::ALL,
            parallel_mode: LazyParallelMode::Unpartitioned,
            telemetry: None,
        },
        join_mode,
    );
    Ok((Arc::new(configured_scan), stats))
}

fn try_rewrite_scored_leaf(
    scan: &PgSearchScanPlan,
    required_ordering: &LexOrdering,
    join_mode: PartitionMode,
    field_sort_policy: FieldSortPolicy,
) -> std::result::Result<(Arc<dyn ExecutionPlan>, SubtreeScoreStats), RankJoinDeclineReason> {
    let required_sort = &required_ordering[0];
    let order_by = resolve_scan_order_by(scan, required_sort, field_sort_policy)
        .ok_or(RankJoinDeclineReason::UnsupportedScoreExpression)?;
    let total_docs = MaxLeafTotalDocs(scan.total_docs());
    let stats = match scan.scan_mode() {
        ScanMode::Standard { .. } => SubtreeScoreStats::from_leaf_queries(
            order_by.is_score(),
            scan.resolved_query(),
            &[],
            scan.planner_estimated_rows(),
            total_docs,
        ),
        ScanMode::Tagged { base_query, .. } if !order_by.is_score() => {
            SubtreeScoreStats::from_leaf_queries(
                false,
                base_query,
                &[],
                scan.planner_estimated_rows(),
                total_docs,
            )
            .map(|mut s| {
                s.tagged_selectivity = scan.estimated_tagged_selectivity();
                s
            })
        }
        ScanMode::Disjunctive {
            disjunct_queries, ..
        } => SubtreeScoreStats::from_leaf_queries(
            order_by.is_score(),
            // The base scores `0.0` on both `SA` and `RA` (`prepare_sa_and_ra`).
            &SearchQueryInput::All,
            disjunct_queries,
            scan.planner_estimated_rows(),
            total_docs,
        )
        .map(|mut s| {
            s.ra_selectivity = scan_ra_selectivity(scan, LeafRole::ScoredSa);
            s
        }),
        ScanMode::Tagged { .. } => {
            return Err(RankJoinDeclineReason::DisjunctiveSingleSidedScoreSort);
        }
    };
    let stats = stats.ok_or_else(|| RankJoinDeclineReason::ConstantScoreLeaf {
        table: scan.table_alias().to_string(),
    })?;
    let (orderby_info, leaf_ordering) = if let Some(all_order_bys) =
        resolve_leaf_order_bys(scan, order_by.clone(), required_ordering)
    {
        (Some(all_order_bys), Some(required_ordering.clone()))
    } else {
        (
            Some(vec![order_by]),
            LexOrdering::new(vec![required_sort.clone()]),
        )
    };
    // Placeholder `initial_window: 1.0` marks this leaf as `SA`; `try_rewrite_under_sort`
    // replaces it with the final selectivity-scaled window once the full join tree's
    // `SubtreeScoreStats` has been computed.
    let configured_scan = configure_leaf_lazy_sort(
        scan,
        LazySortConfig {
            orderby_info,
            ordering: leaf_ordering,
            initial_window: 1.0,
            unpushed_join_selectivity: TopKSelectivity::ALL,
            parallel_mode: LazyParallelMode::Unpartitioned,
            telemetry: None,
        },
        join_mode,
    );
    Ok((Arc::new(configured_scan), stats))
}

/// Tracks whether dynamic join filter pushdown (`TermSetQuery` / `TermPredicateQuery`) holds along
/// the probe spine of [`try_rewrite_lazy_sort_probe_join`].
///
/// TODO(<https://github.com/paradedb/paradedb/issues/7496>): Once cluster-ordered
/// `pdb.vector_score` scans with Top-K dynamic filter pushdown land, vector and non-vector
/// single-sided joins can share `RequireAll` and fall through to `HashJoinExec` + `SortExec(TopK)`
/// whenever pushdown is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbePushdownState {
    /// Every join along the probe spine must support dynamic filter pushdown into the leaf
    /// (`RankJoinExec` was otherwise eligible on a selective vector join; abort on failure so
    /// [`RankJoinExec`] is preserved).
    RequireAll,
    /// Dynamic filter pushdown is intact along the probe spine (`Score`, `Field`, and `VectorDistance`
    /// leaves are all eligible); if an upstream join cannot push down, transition to
    /// [`Self::LostForVectorFallback`].
    IntactOrVectorFallback,
    /// Dynamic filter pushdown is unavailable (`enable_rank_join = false`, `k > MAX_RANK_JOIN_K`,
    /// composite join key, or residual `JoinFilter`); only `OrderByFeature::VectorDistance` leaves
    /// remain allowed because they have no non-`lazy_sort` scan yet (`#7496`).
    LostForVectorFallback,
}

/// Top-down context threaded through [`try_rewrite_lazy_sort_probe_join`].
#[derive(Clone, Copy)]
struct LazySortProbeContext {
    k: usize,
    level: BranchLevel,
    min_rows: usize,
    pushdown_state: ProbePushdownState,
    unpushed_join_selectivity: TopKSelectivity,
    /// Disjunctive build-side survival probability accumulated across `LeftMark` / `RightMark`
    /// joins beneath an enclosing `FilterExec` disjunction.
    mark_disj_selectivity: Option<TopKSelectivity>,
}

/// A per-table MVCC visibility check extracted from an outer [`VisibilityFilterExec`] above a
/// `HashJoinExec` so it can be pushed down onto the build or probe input that owns `plan_pos`.
#[derive(Clone, Debug)]
struct PendingVisibilityCheck {
    plan_pos: usize,
    table_name: String,
    rel_oid: pgrx::pg_sys::Oid,
}

fn has_hash_join(plan: &Arc<dyn ExecutionPlan>) -> bool {
    plan.exists(|n| Ok(n.is::<HashJoinExec>())).unwrap_or(false)
}

/// Drains and returns all [`PendingVisibilityCheck`]s from `pending_vis` whose `__ctid_<plan_pos>`
/// column is present in `schema`.
fn take_matching_visibility_checks(
    pending_vis: &mut Vec<PendingVisibilityCheck>,
    schema: &SchemaRef,
) -> Vec<PendingVisibilityCheck> {
    let mut matched = Vec::new();
    let mut remaining = Vec::with_capacity(pending_vis.len());
    for item in pending_vis.drain(..) {
        let ctid_name =
            crate::postgres::customscan::joinscan::CtidColumn::new(item.plan_pos).to_string();
        if schema.column_with_name(&ctid_name).is_some() {
            matched.push(item);
        } else {
            remaining.push(item);
        }
    }
    *pending_vis = remaining;
    matched
}

/// Wraps `plan` with a [`VisibilityFilterExec`] for `checks`, placing the visibility check
/// beneath any leading [`TantivyDecodeExec`] / [`TantivyFetchExec`] nodes so deferred column
/// lookups only run on MVCC-visible rows.
fn wrap_with_pending_visibility(
    plan: Arc<dyn ExecutionPlan>,
    checks: &[PendingVisibilityCheck],
) -> Result<Arc<dyn ExecutionPlan>> {
    if checks.is_empty() {
        return Ok(plan);
    }
    let mut lookups = Vec::new();
    let mut current = plan;
    while current.is::<TantivyDecodeExec>() || current.is::<TantivyFetchExec>() {
        let child = Arc::clone(current.children()[0]);
        lookups.push(current);
        current = child;
    }
    let plan_pos_oids = checks.iter().map(|c| (c.plan_pos, c.rel_oid)).collect();
    let table_names = checks.iter().map(|c| c.table_name.clone()).collect();
    let mut result = Arc::new(VisibilityFilterExec::new(
        current,
        plan_pos_oids,
        table_names,
    )?) as Arc<dyn ExecutionPlan>;
    for lookup in lookups.into_iter().rev() {
        result = replace_children_if_necessary(lookup, vec![result])?;
    }
    Ok(result)
}

/// Estimates the combined selectivity `[0.0, 1.0]` of a build-side subtree from its leaf
/// `PgSearchScanPlan::estimated_selectivity()`.
fn estimate_subtree_selectivity(plan: &Arc<dyn ExecutionPlan>) -> TopKSelectivity {
    if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>() {
        return scan.estimated_selectivity();
    }
    if let Some(join) = plan.downcast_ref::<HashJoinExec>() {
        return estimate_subtree_selectivity(join.left())
            .and(estimate_subtree_selectivity(join.right()));
    }
    if plan.children().len() == 1 {
        return estimate_subtree_selectivity(plan.children()[0]);
    }
    TopKSelectivity::ALL
}

/// Routes `parent_key_sets` through `join` to `probe_side` and appends `join`'s own probe-side
/// equi-join key, returning `None` if `join` has composite join keys (`join.on().len() != 1`)
/// or if any parent key cannot be unprojected cleanly.
fn route_probe_join_key_sets(
    join: &HashJoinExec,
    parent_key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
    probe_side: ExprSide,
) -> Result<Option<JoinKeySets>> {
    // Composite join keys are not yet pushed into Tantivy as `TermSetQuery` / `TermPredicateQuery`.
    if join.on().len() != 1 {
        return Ok(None);
    }
    let join_type = *join.join_type();
    let left_len = join_schema_left_len(join_type, &join.left().schema());
    let left_raw_len = join.left().schema().fields().len();
    let right_raw_len = join.right().schema().fields().len();
    let mut routed = Vec::new();
    for key_set in parent_key_sets {
        if key_set.is_empty() {
            return Ok(None);
        }
        let mut target_side: Option<ExprSide> = None;
        let mut shifted = Vec::with_capacity(key_set.len());
        for key in key_set {
            if !key.is::<Column>() {
                return Ok(None);
            }
            let Some(unproj_key) = unproject_join_expr(join, key)? else {
                return Ok(None);
            };
            if !unproj_key.is::<Column>() {
                return Ok(None);
            }
            let side =
                classify_expr_side_for_join(&unproj_key, join_type, left_raw_len, right_raw_len);
            if !matches!(side, ExprSide::LeftOnly | ExprSide::RightOnly) {
                return Ok(None);
            }
            if target_side.replace(side).is_some_and(|prev| prev != side) {
                return Ok(None);
            }
            if side == probe_side {
                let child_expr = if side == ExprSide::LeftOnly {
                    unproj_key
                } else {
                    shift_right_expr(&unproj_key, left_len)?
                };
                shifted.push(child_expr);
            }
        }
        if !shifted.is_empty() {
            routed.push(shifted);
        }
    }
    match probe_side {
        ExprSide::LeftOnly => {
            routed.push(join.on().iter().map(|(l, _)| Arc::clone(l)).collect());
        }
        ExprSide::RightOnly => {
            routed.push(join.on().iter().map(|(_, r)| Arc::clone(r)).collect());
        }
        _ => return Ok(None),
    }
    Ok(Some(routed))
}

/// Updates `ctx` and routes `probe_key_sets` when descending into `probe_side` of `join`.
fn advance_probe_join_context(
    ctx: LazySortProbeContext,
    join: &HashJoinExec,
    build_input: &Arc<dyn ExecutionPlan>,
    probe_key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
    probe_side: ExprSide,
) -> Result<Option<(LazySortProbeContext, JoinKeySets)>> {
    let mut child_ctx = ctx;
    child_ctx.level = BranchLevel::ChildBranch;
    let build_sel = estimate_subtree_selectivity(build_input);
    if matches!(*join.join_type(), JoinType::LeftMark | JoinType::RightMark) {
        child_ctx.mark_disj_selectivity = Some(
            child_ctx
                .mark_disj_selectivity
                .unwrap_or(TopKSelectivity(0.0))
                .or(build_sel),
        );
    } else {
        child_ctx.unpushed_join_selectivity = child_ctx.unpushed_join_selectivity.and(build_sel);
    }

    let routed_keys = if child_ctx.pushdown_state != ProbePushdownState::LostForVectorFallback
        && join.filter().is_none()
    {
        route_probe_join_key_sets(join, probe_key_sets, probe_side)?
    } else {
        None
    };
    let Some(routed_keys) = routed_keys else {
        if child_ctx.pushdown_state == ProbePushdownState::RequireAll {
            return Ok(None);
        }
        child_ctx.pushdown_state = ProbePushdownState::LostForVectorFallback;
        return Ok(Some((child_ctx, Vec::new())));
    };
    Ok(Some((child_ctx, routed_keys)))
}

/// Rewrites a single-sided top-K `HashJoinExec` branch into a `lazy_sort`-probe `HashJoinExec`
/// when `RankJoinExec` is declined (e.g. when the unscored build side is selective
/// `< rank_join_unscored_selectivity_threshold` / `vector_rank_join_unscored_selectivity_threshold`,
/// or for `OrderByFeature::VectorDistance` when
/// `estimated_rows < rank_join_min_rows`, `k > MAX_RANK_JOIN_K`, or `enable_rank_join = false`).
///
/// Places the sorted branch on the probe (right) side of `HashJoinExec`
/// (`PartitionMode::Partitioned` when range co-partitioned, or `PartitionMode::CollectLeft`
/// otherwise), disables output batch coalescing (`with_coalesce_batches(false)`) on `HashJoinExec`
/// along the probe spine, pushes any outer [`VisibilityFilterExec`] below `HashJoinExec` onto its
/// build and probe inputs (so `EnforceSorting` + `LimitPushdown` convert `SortExec(fetch=K)` into
/// `HashJoinExec(fetch=K)`), and configures the probe leaf `PgSearchScanPlan` with
/// `LazySortConfig` (`LazyParallelMode::WorkerPool`, supporting `OrderByFeature::VectorDistance`,
/// `OrderByFeature::Score`, or `OrderByFeature::Field` plus any secondary tie-breakers).
///
/// Single-column equi-join keys on supported probe leaf columns push down into Tantivy at any
/// build cardinality when `paradedb.hash_join_filter_pushdown` allows `TermPredicateQuery`
/// (`auto` or `hash`: `TermSetQuery` for convertible `InListExpr`, `TermPredicateQuery` for
/// `HashTableLookupExpr` and fallback `InListExpr`). Unpushable joins (such as composite join keys or residual
/// `JoinFilter`s) fall through to `HashJoinExec` + `SortExec(TopK)` on `Score`/`Field` joins, keep
/// `RankJoinExec` on vector joins when `RankJoinExec` was otherwise eligible
/// ([`ProbePushdownState::RequireAll`]), and fall back to selectivity-scaled `lazy_sort` windows
/// when `RankJoinExec` was already declined ([`ProbePushdownState::LostForVectorFallback`]).
fn try_rewrite_lazy_sort_probe_join(
    node: &Arc<dyn ExecutionPlan>,
    required_ordering: &LexOrdering,
    probe_key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
    ctx: LazySortProbeContext,
    mark_disj: Vec<MarkDisjunctionState>,
    eager_fields: &mut Vec<PhysicalDeferredField>,
    pending_vis: &mut Vec<PendingVisibilityCheck>,
) -> Result<Option<Arc<dyn ExecutionPlan>>> {
    if let Some(vis) = node.downcast_ref::<VisibilityFilterExec>()
        && vis.projection().is_none()
        && has_hash_join(vis.children()[0])
    {
        for (&(plan_pos, rel_oid), table_name) in vis.plan_pos_oids().iter().zip(vis.table_names())
        {
            pending_vis.push(PendingVisibilityCheck {
                plan_pos,
                table_name: table_name.clone(),
                rel_oid,
            });
        }
        return try_rewrite_lazy_sort_probe_join(
            vis.children()[0],
            required_ordering,
            probe_key_sets,
            ctx,
            mark_disj,
            eager_fields,
            pending_vis,
        );
    }

    if let Some(child_ordering) = map_ordering_through_passthrough(node, required_ordering)? {
        let mut child_ctx = ctx;
        let mapped_keys = map_key_sets_through_passthrough(node, probe_key_sets);
        if mapped_keys.is_none() {
            if child_ctx.pushdown_state == ProbePushdownState::RequireAll {
                return Ok(None);
            }
            child_ctx.pushdown_state = ProbePushdownState::LostForVectorFallback;
        }
        let child_key_sets = mapped_keys.as_deref().unwrap_or(&[]);
        let mut child_mark_disj = Vec::with_capacity(mark_disj.len() + 1);
        for md in &mark_disj {
            if let Some(mapped) = md.map_through_passthrough(node)? {
                child_mark_disj.push(mapped);
            }
        }
        if let Some(filter) = node.downcast_ref::<FilterExec>()
            && has_mark_join(filter.input())
            && let Some(state) = MarkDisjunctionState::from_filter(filter, &HashSet::new())
        {
            child_mark_disj.push(state);
        }
        let Some(new_child) = try_rewrite_lazy_sort_probe_join(
            node.children()[0],
            &child_ordering,
            child_key_sets,
            child_ctx,
            child_mark_disj,
            eager_fields,
            pending_vis,
        )?
        else {
            return Ok(None);
        };
        if let Some(decode) = node.downcast_ref::<TantivyDecodeExec>() {
            collect_decode_sort_fields(decode, required_ordering, eager_fields);
        }
        if node.is::<CoalescePartitionsExec>()
            && new_child.output_partitioning().partition_count() == 1
        {
            return Ok(Some(new_child));
        }
        let rebuilt = cap_filter_batch_size(
            replace_children_if_necessary(Arc::clone(node), vec![new_child])?,
            ctx.k,
        )?;
        return Ok(Some(rebuilt));
    }

    if let Some(scan) = node.downcast_ref::<PgSearchScanPlan>() {
        if required_ordering.len() > crate::index::reader::index::MAX_TOPK_FEATURES {
            return Ok(None);
        }
        // Unlike `RankJoinExec`, the leaf sorts a string / bytes primary key natively, so fall back
        // to any key sortable at position `0`.
        let Some(primary_ob) =
            resolve_scan_order_by(scan, &required_ordering[0], FieldSortPolicy::Allowed)
                .or_else(|| resolve_scan_sort_key_order_by(scan, &required_ordering[0], 0))
        else {
            return Ok(None);
        };
        let disjunct_arms_pushable = mark_disj
            .iter()
            .all(|md| md.arms.iter().all(|arm| scan.supports_disjunct_arm(arm)));
        let pushdown_ready = ctx.level == BranchLevel::ChildBranch
            && !probe_key_sets.is_empty()
            && leaf_supports_probe_pushdown(scan, probe_key_sets)
            && disjunct_arms_pushable;
        let selectivity = if primary_ob.is_vector_distance() {
            if scan.vector_order_by().is_none()
                || !matches!(
                    scan.scan_mode(),
                    ScanMode::Standard { .. } | ScanMode::Tagged { .. }
                )
            {
                return Ok(None);
            }
            if ctx.pushdown_state == ProbePushdownState::RequireAll && !pushdown_ready {
                return Ok(None);
            }
            if ctx.mark_disj_selectivity.is_some() && pushdown_ready {
                TopKSelectivity::ALL
            } else {
                scan.estimated_tagged_selectivity()
                    .unwrap_or(TopKSelectivity::ALL)
            }
        } else {
            let scan_mode_allowed = match scan.scan_mode() {
                ScanMode::Standard { .. } => true,
                ScanMode::Tagged { .. } => {
                    ctx.mark_disj_selectivity.is_some() && !primary_ob.is_score()
                }
                ScanMode::Disjunctive { .. } => false,
            };
            if ctx.pushdown_state == ProbePushdownState::LostForVectorFallback
                || !pushdown_ready
                || scan.planner_estimated_rows() < ctx.min_rows as u64
                || !scan_mode_allowed
            {
                return Ok(None);
            }
            if primary_ob.is_score() && scan.resolved_query().is_constant_score() {
                return Ok(None);
            }
            TopKSelectivity::ALL
        };
        let Some(order_bys) = resolve_leaf_order_bys(scan, primary_ob, required_ordering) else {
            return Ok(None);
        };
        let unpushed_join_selectivity = match ctx.mark_disj_selectivity {
            Some(mark_disj_sel) => {
                let local_sel = scan
                    .estimated_tagged_selectivity()
                    .unwrap_or(TopKSelectivity(0.0));
                ctx.unpushed_join_selectivity
                    .and(mark_disj_sel.or(local_sel))
            }
            None => ctx.unpushed_join_selectivity,
        };
        let initial_window = compute_initial_window(ctx.k, selectivity);
        let configured_scan = Arc::new(scan.clone().with_lazy_sort(LazySortConfig {
            orderby_info: Some(order_bys),
            ordering: Some(required_ordering.clone()),
            initial_window,
            unpushed_join_selectivity,
            parallel_mode: LazyParallelMode::WorkerPool,
            telemetry: None,
        })) as Arc<dyn ExecutionPlan>;
        let probe_vis = take_matching_visibility_checks(pending_vis, &configured_scan.schema());
        if !pending_vis.is_empty() {
            return Ok(None);
        }
        return wrap_with_pending_visibility(configured_scan, &probe_vis).map(Some);
    }

    let Some(join) = node.downcast_ref::<HashJoinExec>() else {
        return Ok(None);
    };
    if check_hash_join_eligible(join, &[]).is_err() {
        return Ok(None);
    }

    let unprojected_ordering = unproject_join_ordering(join, required_ordering)?;
    let join_type = *join.join_type();
    let left_len = join_schema_left_len(join_type, &join.left().schema());
    let left_raw_len = join.left().schema().fields().len();
    let right_raw_len = join.right().schema().fields().len();

    let mut ordering_side = ExprSide::Constant;
    for sort_expr in unprojected_ordering.iter() {
        ordering_side = ordering_side.merge(classify_expr_side_for_join(
            &sort_expr.expr,
            join_type,
            left_raw_len,
            right_raw_len,
        ));
    }

    match (*join.join_type(), ordering_side) {
        (JoinType::Inner | JoinType::RightSemi | JoinType::RightMark, ExprSide::RightOnly) => {
            let child_mark_disj = if join_type == JoinType::RightMark {
                let mut matched = None;
                for md in &mark_disj {
                    if let Some((_, child_md)) = md.consume_for_mark_join(join)? {
                        matched = Some(child_md.into_iter().collect::<Vec<_>>());
                        break;
                    }
                }
                let Some(child_md) = matched else {
                    return Ok(None);
                };
                child_md
            } else {
                Vec::new()
            };
            let Some(right_ordering) = map_ordering_columns(&unprojected_ordering, |col| {
                Some(Arc::new(Column::new(col.name(), col.index() - left_len)))
            })?
            else {
                return Ok(None);
            };
            let Some((child_ctx, routed_keys)) = advance_probe_join_context(
                ctx,
                join,
                join.left(),
                probe_key_sets,
                ExprSide::RightOnly,
            )?
            else {
                return Ok(None);
            };
            let build_vis = take_matching_visibility_checks(pending_vis, &join.left().schema());
            let Some(new_right) = try_rewrite_lazy_sort_probe_join(
                join.right(),
                &right_ordering,
                &routed_keys,
                child_ctx,
                child_mark_disj,
                eager_fields,
                pending_vis,
            )?
            else {
                return Ok(None);
            };
            let build_left = wrap_with_pending_visibility(Arc::clone(join.left()), &build_vis)?;
            let mode = if is_hash_join_range_co_partitioned(join)? {
                PartitionMode::Partitioned
            } else {
                PartitionMode::CollectLeft
            };
            let new_join = join
                .builder()
                .with_new_children(vec![build_left, new_right])?
                .with_partition_mode(mode)
                .with_coalesce_batches(false)
                .build_exec()?;
            Ok(Some(new_join))
        }
        (JoinType::Inner | JoinType::LeftSemi | JoinType::LeftMark, ExprSide::LeftOnly) => {
            let child_mark_disj = if join_type == JoinType::LeftMark {
                let mut matched = None;
                for md in &mark_disj {
                    if let Some((_, child_md)) = md.consume_for_mark_join(join)? {
                        matched = Some(child_md.into_iter().collect::<Vec<_>>());
                        break;
                    }
                }
                let Some(child_md) = matched else {
                    return Ok(None);
                };
                child_md
            } else {
                Vec::new()
            };
            let Some((child_ctx, routed_keys)) = advance_probe_join_context(
                ctx,
                join,
                join.right(),
                probe_key_sets,
                ExprSide::LeftOnly,
            )?
            else {
                return Ok(None);
            };
            let build_vis = take_matching_visibility_checks(pending_vis, &join.right().schema());
            let Some(new_left) = try_rewrite_lazy_sort_probe_join(
                join.left(),
                &unprojected_ordering,
                &routed_keys,
                child_ctx,
                child_mark_disj,
                eager_fields,
                pending_vis,
            )?
            else {
                return Ok(None);
            };
            let build_left = wrap_with_pending_visibility(Arc::clone(join.right()), &build_vis)?;
            let mode = if is_hash_join_range_co_partitioned(join)? {
                PartitionMode::Partitioned
            } else {
                PartitionMode::CollectLeft
            };
            let updated = join
                .builder()
                .with_new_children(vec![new_left, build_left])?
                .with_coalesce_batches(false)
                .build()?;
            // Delegate to `HashJoinExec::swap_inputs`, which wraps unprojected `Inner` joins in
            // `reorder_output_after_swap` (`ProjectionExec`) rather than setting an embedded
            // `HashJoinExec::projection` prematurely. Keeping `HashJoinExec::projection` as `None`
            // allows the subsequent `ProjectionPushdown` pass to collapse any outer `ProjectionExec`
            // chain with the swap-reverting projection and embed the combined projection into the
            // join, avoiding stranded `ProjectionExec` nodes with duplicate field aliases that would
            // misroute parent `DynamicFilterPhysicalExpr`s in `FilterPushdown (Post)`.
            Ok(Some(updated.swap_inputs(mode)?))
        }
        _ => Ok(None),
    }
}

fn configure_leaf_lazy_sort(
    scan: &PgSearchScanPlan,
    lazy_sort: LazySortConfig,
    join_mode: PartitionMode,
) -> PgSearchScanPlan {
    let mut cloned = scan.clone();
    if join_mode != PartitionMode::Partitioned {
        cloned = cloned.into_single_shared_partition();
    }
    cloned.with_lazy_sort(lazy_sort)
}

fn resolve_scan_order_by(
    scan: &PgSearchScanPlan,
    required_sort: &PhysicalSortExpr,
    field_sort_policy: FieldSortPolicy,
) -> Option<OrderByInfo> {
    let col = required_sort.expr.downcast_ref::<Column>()?;
    let schema = scan.schema();
    let field_name = schema.fields().get(col.index())?.name();
    let feature = if ScoreColumn::is_score_column(field_name) {
        if !required_sort.options.descending {
            return None;
        }
        OrderByFeature::Score { rti: 0 }
    } else if field_sort_policy == FieldSortPolicy::Allowed
        && VectorScoreColumn::is_vector_score_column(field_name)
    {
        // TODO: Support on-demand `pdb.vector_score` evaluation on matched `DocId`s in
        // `search_ra_lookup` so two-sided (`HRJN`) rank joins can `RA`-score vector distances:
        // <https://github.com/paradedb/paradedb/issues/7141>.
        if !required_sort.options.descending {
            return None;
        }
        return scan.vector_order_by().cloned();
    } else if field_sort_policy == FieldSortPolicy::Allowed
        && scan.is_sortable_fast_field(col.index())
    {
        // TODO: Support `is_raw_sortable()` string and bytes fast fields as the primary sort key
        // in `RankJoinExec` (`try_rewrite_lazy_sort_probe_join` already does, via
        // `resolve_scan_sort_key_order_by`):
        // <https://github.com/paradedb/paradedb/issues/7244>.
        OrderByFeature::Field {
            name: FieldName::from(field_name.clone()),
            rti: 0,
        }
    } else {
        return None;
    };
    Some(OrderByInfo {
        feature,
        direction: SortDirection::from(required_sort.options),
    })
}

fn resolve_leaf_order_bys(
    scan: &PgSearchScanPlan,
    primary_ob: OrderByInfo,
    required_ordering: &LexOrdering,
) -> Option<Vec<OrderByInfo>> {
    if required_ordering.len() > crate::index::reader::index::MAX_TOPK_FEATURES {
        return None;
    }
    let mut order_bys = Vec::with_capacity(required_ordering.len());
    order_bys.push(primary_ob);
    for (idx, sort_expr) in required_ordering.iter().enumerate().skip(1) {
        order_bys.push(resolve_scan_sort_key_order_by(scan, sort_expr, idx)?);
    }
    Some(order_bys)
}

fn resolve_scan_sort_key_order_by(
    scan: &PgSearchScanPlan,
    required_sort: &PhysicalSortExpr,
    position: usize,
) -> Option<OrderByInfo> {
    let col = required_sort.expr.downcast_ref::<Column>()?;
    let schema = scan.schema();
    let field_name = schema.fields().get(col.index())?.name();
    let feature = if ScoreColumn::is_score_column(field_name) {
        if !required_sort.options.descending {
            return None;
        }
        OrderByFeature::Score { rti: 0 }
    } else if scan.is_sortable_at_position(col.index(), position) {
        OrderByFeature::Field {
            name: FieldName::from(field_name.clone()),
            rti: 0,
        }
    } else {
        return None;
    };
    Some(OrderByInfo {
        feature,
        direction: SortDirection::from(required_sort.options),
    })
}

/// Validates that `join` has a join type (`Inner`, `LeftSemi`, `RightSemi`, `LeftMark`,
/// or `RightMark`) and column equi-join keys (`NullEqualsNothing`, non-null-aware)
/// supported by `RankJoinExec`.
fn check_hash_join_eligible(
    join: &HashJoinExec,
    parent_key_sets: &[Vec<Arc<dyn PhysicalExpr>>],
) -> Result<(), RankJoinDeclineReason> {
    let join_type = *join.join_type();
    if !matches!(
        join_type,
        JoinType::Inner
            | JoinType::LeftSemi
            | JoinType::RightSemi
            | JoinType::LeftMark
            | JoinType::RightMark
    ) {
        return Err(RankJoinDeclineReason::UnsupportedJoinType(join_type));
    }
    // Mark joins in `RankJoinExec` are `SA`-only: `RankJoinStream`'s cascading
    // parent `RA` lookup path only constructs `CandidateRows::Pair`.
    if matches!(join_type, JoinType::LeftMark | JoinType::RightMark) && !parent_key_sets.is_empty()
    {
        return Err(RankJoinDeclineReason::UnsupportedJoinType(join_type));
    }
    if join.null_aware
        || join.null_equality() != NullEquality::NullEqualsNothing
        || join.on().is_empty()
        || !join
            .on()
            .iter()
            .all(|(l, r)| l.is::<Column>() && r.is::<Column>())
    {
        return Err(RankJoinDeclineReason::UnsupportedJoinKeys);
    }
    Ok(())
}

fn unproject_column(
    col: &Column,
    proj: &[usize],
    in_schema: &SchemaRef,
) -> Option<Arc<dyn PhysicalExpr>> {
    let &in_idx = proj.get(col.index())?;
    let field = in_schema.fields().get(in_idx)?;
    Some(Arc::new(Column::new(field.name(), in_idx)))
}

/// Maps `ordering` across a pass-through single-child operator (`ProjectionExec`,
/// `FilterExec`, `VisibilityFilterExec`, `TantivyDecodeExec`, `TantivyFetchExec`,
/// `CoalescePartitionsExec`).
pub(crate) fn map_ordering_through_passthrough(
    node: &Arc<dyn ExecutionPlan>,
    ordering: &LexOrdering,
) -> Result<Option<LexOrdering>> {
    if let Some(proj) = node.downcast_ref::<ProjectionExec>() {
        let proj_exprs = proj.expr();
        return map_ordering_columns(ordering, |col| {
            proj_exprs.get(col.index()).map(|pe| Arc::clone(&pe.expr))
        });
    }

    let filter_or_vis_proj = node
        .downcast_ref::<FilterExec>()
        .map(|f| f.projection().as_deref())
        .or_else(|| {
            node.downcast_ref::<VisibilityFilterExec>()
                .map(|v| v.projection())
        });
    if let Some(maybe_proj) = filter_or_vis_proj {
        let Some(proj) = maybe_proj else {
            return Ok(Some(ordering.clone()));
        };
        let in_schema = node.children()[0].schema();
        return map_ordering_columns(ordering, |col| unproject_column(col, proj, &in_schema));
    }

    if node.is::<CoalescePartitionsExec>() {
        return Ok(Some(ordering.clone()));
    }

    if node.is::<TantivyDecodeExec>() || node.is::<TantivyFetchExec>() {
        let out_schema = node.schema();
        let in_schema = node.children()[0].schema();
        let valid = ordering.iter().all(|sort_expr| {
            collect_columns(&sort_expr.expr).iter().all(|col| {
                col.index() < out_schema.fields().len() && col.index() < in_schema.fields().len()
            })
        });
        return Ok(valid.then(|| ordering.clone()));
    }

    Ok(None)
}

/// Maps `expr` from `join.schema()` (post-projection) to `join.join_schema()` (unprojected).
fn unproject_join_expr(
    join: &HashJoinExec,
    expr: &Arc<dyn PhysicalExpr>,
) -> Result<Option<Arc<dyn PhysicalExpr>>> {
    let Some(proj) = &join.projection else {
        return Ok(Some(Arc::clone(expr)));
    };
    let join_schema = join.join_schema();
    map_expr_columns(expr, |col| unproject_column(col, proj, join_schema))
}

/// Maps `ordering` from `join.schema()` (post-projection) to `join.join_schema()` (unprojected).
fn unproject_join_ordering(join: &HashJoinExec, ordering: &LexOrdering) -> Result<LexOrdering> {
    let mut mapped = Vec::with_capacity(ordering.len());
    for sort_expr in ordering.iter() {
        let expr = unproject_join_expr(join, &sort_expr.expr)?.expect("valid join projection");
        mapped.push(PhysicalSortExpr {
            expr,
            options: sort_expr.options,
        });
    }
    Ok(LexOrdering::new(mapped).expect("non-empty ordering"))
}

/// Side reference classification for a `PhysicalExpr` over `join_schema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExprSide {
    Constant,
    LeftOnly,
    RightOnly,
    Both,
}

impl ExprSide {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (ExprSide::Constant, x) | (x, ExprSide::Constant) => x,
            (ExprSide::LeftOnly, ExprSide::LeftOnly) => ExprSide::LeftOnly,
            (ExprSide::RightOnly, ExprSide::RightOnly) => ExprSide::RightOnly,
            _ => ExprSide::Both,
        }
    }
}

/// Classifies which side(s) of a `HashJoinExec`'s unprojected `join_schema` an expression
/// references, guarding trailing `mark` columns of `LeftMark` / `RightMark` (and out-of-range
/// indices on semi joins) as `ExprSide::Both` so they are never misclassified as a child side.
fn classify_expr_side_for_join(
    expr: &Arc<dyn PhysicalExpr>,
    join_type: JoinType,
    left_raw_len: usize,
    right_raw_len: usize,
) -> ExprSide {
    collect_columns(expr)
        .into_iter()
        .fold(ExprSide::Constant, |side, col| {
            let col_side = match join_type {
                JoinType::LeftSemi | JoinType::LeftMark => {
                    if col.index() < left_raw_len {
                        ExprSide::LeftOnly
                    } else {
                        ExprSide::Both
                    }
                }
                JoinType::RightSemi | JoinType::RightMark => {
                    if col.index() < right_raw_len {
                        ExprSide::RightOnly
                    } else {
                        ExprSide::Both
                    }
                }
                _ => {
                    if col.index() < left_raw_len {
                        ExprSide::LeftOnly
                    } else {
                        ExprSide::RightOnly
                    }
                }
            };
            side.merge(col_side)
        })
}

/// Evaluates a constant `PhysicalExpr` (referencing no columns) into an `f64`.
fn eval_constant_expr(expr: &Arc<dyn PhysicalExpr>) -> Option<f64> {
    if let Some(lit) = expr.downcast_ref::<Literal>() {
        return scalar_to_f64(lit.value());
    }
    let dummy_schema = Arc::new(Schema::empty());
    let dummy_batch = RecordBatch::try_new_with_options(
        dummy_schema,
        vec![],
        &RecordBatchOptions::new().with_row_count(Some(1)),
    )
    .ok()?;
    let val = expr.evaluate(&dummy_batch).ok()?;
    match val {
        ColumnarValue::Scalar(s) => scalar_to_f64(&s),
        ColumnarValue::Array(arr) => {
            let s = ScalarValue::try_from_array(&arr, 0).ok()?;
            scalar_to_f64(&s)
        }
    }
}

fn scalar_to_f64(scalar: &ScalarValue) -> Option<f64> {
    let ScalarValue::Float64(Some(v)) = scalar.cast_to(&DataType::Float64).ok()? else {
        return None;
    };
    v.is_finite().then_some(v)
}

fn unwrap_float_cast(expr: &Arc<dyn PhysicalExpr>) -> Option<(&Arc<dyn PhysicalExpr>, &DataType)> {
    if let Some(cast_expr) = expr.downcast_ref::<CastExpr>() {
        return Some((cast_expr.expr(), cast_expr.cast_type()));
    }
    if let Some(try_cast) = expr.downcast_ref::<TryCastExpr>() {
        return Some((try_cast.expr(), try_cast.cast_type()));
    }
    None
}

/// Shifts column indices in a `RightOnly` expression down by `left_len` so the resulting
/// `PhysicalExpr` is valid against `right_schema`.
fn shift_right_expr(
    expr: &Arc<dyn PhysicalExpr>,
    left_len: usize,
) -> Result<Arc<dyn PhysicalExpr>> {
    Ok(map_expr_columns(expr, |col| {
        Some(Arc::new(Column::new(col.name(), col.index() - left_len)))
    })?
    .expect("infallible shift"))
}

fn zero_sort_expr(options: SortOptions) -> PhysicalSortExpr {
    PhysicalSortExpr {
        expr: Arc::new(Literal::new(ScalarValue::Float64(Some(0.0)))),
        options,
    }
}

/// Flattens an `Operator::Plus` chain into its constituent operands, propagating a widening
/// `CAST(... AS Float64)` down into child operands when it wraps a `+` so regrouped terms keep
/// uniform Arrow types.
fn flatten_plus_chain(
    expr: &Arc<dyn PhysicalExpr>,
    target_cast: Option<&DataType>,
    out: &mut Vec<Arc<dyn PhysicalExpr>>,
) {
    if let Some((inner, cast_type)) = unwrap_float_cast(expr)
        && matches!(cast_type, DataType::Float64)
        && inner
            .downcast_ref::<BinaryExpr>()
            .is_some_and(|b| *b.op() == Operator::Plus)
    {
        flatten_plus_chain(inner, Some(&DataType::Float64), out);
        return;
    }

    if let Some(bin) = expr.downcast_ref::<BinaryExpr>()
        && *bin.op() == Operator::Plus
    {
        flatten_plus_chain(bin.left(), target_cast, out);
        flatten_plus_chain(bin.right(), target_cast, out);
        return;
    }

    let term = match target_cast {
        Some(dt)
            if !expr
                .downcast_ref::<CastExpr>()
                .is_some_and(|c| c.cast_type() == dt) =>
        {
            Arc::new(CastExpr::new(Arc::clone(expr), dt.clone(), None)) as Arc<dyn PhysicalExpr>
        }
        _ => Arc::clone(expr),
    };
    out.push(term);
}

fn fold_plus(terms: Vec<Arc<dyn PhysicalExpr>>) -> Arc<dyn PhysicalExpr> {
    terms
        .into_iter()
        .reduce(|acc, term| Arc::new(BinaryExpr::new(acc, Operator::Plus, term)))
        .expect("fold_plus requires at least one term")
}

/// Analyzes `sort_expr` over `join_schema` and decomposes it into
/// `(left_sort_expr, right_sort_expr, ScoreCombiner)` if it is a
/// valid monotonic combination of both sides.
fn analyze_join_score_expr(
    sort_expr: &PhysicalSortExpr,
    join_type: JoinType,
    left_schema: &SchemaRef,
    right_schema: &SchemaRef,
) -> Option<DecomposedJoinScore> {
    let left_len = join_schema_left_len(join_type, left_schema);
    let left_raw_len = left_schema.fields().len();
    let right_raw_len = right_schema.fields().len();
    let root_options = sort_expr.options;

    struct BuilderState {
        join_type: JoinType,
        left_len: usize,
        left_raw_len: usize,
        right_raw_len: usize,
        root_options: SortOptions,
        left_sort: Option<PhysicalSortExpr>,
        right_sort: Option<PhysicalSortExpr>,
    }

    impl BuilderState {
        fn record_leaf(
            &mut self,
            side: ExprSide,
            expr: &Arc<dyn PhysicalExpr>,
        ) -> Option<ScoreCombiner> {
            let (slot, candidate_expr, combiner) = match side {
                ExprSide::LeftOnly => (
                    &mut self.left_sort,
                    Arc::clone(expr),
                    ScoreCombiner::LeftScore,
                ),
                ExprSide::RightOnly => (
                    &mut self.right_sort,
                    shift_right_expr(expr, self.left_len).ok()?,
                    ScoreCombiner::RightScore,
                ),
                _ => return None,
            };
            let candidate = PhysicalSortExpr {
                expr: candidate_expr,
                options: self.root_options,
            };
            if slot.as_ref().is_some_and(|existing| existing != &candidate) {
                return None;
            }
            *slot = Some(candidate);
            Some(combiner)
        }

        /// Attempts to regroup a `+` chain whose terms span both join inputs in a different order
        /// than the join tree (for example, `((score(u) + score(p)) + score(o))` over
        /// `(p INNER o) INNER u` regroups to `left = score(p) + score(o)`, `right = score(u)`).
        ///
        /// Non-negativity of individual terms is enforced when single terms are validated by
        /// `self.analyze` and when multi-term groups are decomposed recursively on child joins.
        fn analyze_regrouped_sum(&mut self, expr: &Arc<dyn PhysicalExpr>) -> Option<ScoreCombiner> {
            let mut terms = Vec::new();
            flatten_plus_chain(expr, None, &mut terms);
            if terms.len() < 3 {
                return None;
            }

            let mut const_sum = 0.0;
            let mut left_terms = Vec::new();
            let mut right_terms = Vec::new();
            for term in terms {
                match classify_expr_side_for_join(
                    &term,
                    self.join_type,
                    self.left_raw_len,
                    self.right_raw_len,
                ) {
                    ExprSide::Constant => {
                        let c = eval_constant_expr(&term)?;
                        if c < 0.0 {
                            return None;
                        }
                        const_sum += c;
                    }
                    ExprSide::LeftOnly => left_terms.push(term),
                    ExprSide::RightOnly => right_terms.push(term),
                    ExprSide::Both => return None,
                }
            }

            if !const_sum.is_finite()
                || left_terms.is_empty()
                || right_terms.is_empty()
                || (left_terms.len() < 2 && right_terms.len() < 2)
            {
                return None;
            }

            let left_comb = if left_terms.len() == 1 {
                self.analyze(&left_terms[0])?
            } else {
                self.record_leaf(ExprSide::LeftOnly, &fold_plus(left_terms))?
            };
            let right_comb = if right_terms.len() == 1 {
                self.analyze(&right_terms[0])?
            } else {
                self.record_leaf(ExprSide::RightOnly, &fold_plus(right_terms))?
            };

            let mut comb = ScoreCombiner::Add(Box::new(left_comb), Box::new(right_comb));
            if const_sum > 0.0 {
                comb = ScoreCombiner::Add(
                    Box::new(comb),
                    Box::new(ScoreCombiner::Constant(const_sum)),
                );
            }
            Some(comb)
        }

        fn analyze(&mut self, expr: &Arc<dyn PhysicalExpr>) -> Option<ScoreCombiner> {
            let side = classify_expr_side_for_join(
                expr,
                self.join_type,
                self.left_raw_len,
                self.right_raw_len,
            );
            if side == ExprSide::Constant {
                return eval_constant_expr(expr)
                    .filter(|&c| c >= 0.0)
                    .map(ScoreCombiner::Constant);
            }

            // Unwrap numeric casts (`CAST(score AS FLOAT8)` / `FLOAT4`) so leaf columns
            // match `PgSearchScanPlan`'s native `pdb.score(...)` column without a cast wrapper.
            if let Some((inner, cast_type)) = unwrap_float_cast(expr) {
                if matches!(cast_type, DataType::Float32 | DataType::Float64) {
                    return self.analyze(inner);
                }
                return None;
            }

            // A bare `Column` on one side is always a leaf score or field input.
            if expr.is::<Column>() {
                return self.record_leaf(side, expr);
            }

            // Arithmetic score combinations (`Add`, `Mul`) are only valid for descending score sorts.
            if !self.root_options.descending {
                return None;
            }

            // If `expr` is a binary expression where BOTH operands belong to the same side
            // (e.g., `score_a + score_b` coming from a child 2-way join inside a 3-way join),
            // treat the whole subexpression as that child join's composite score leaf!
            if let Some(bin) = expr.downcast_ref::<BinaryExpr>() {
                let l_side = classify_expr_side_for_join(
                    bin.left(),
                    self.join_type,
                    self.left_raw_len,
                    self.right_raw_len,
                );
                let r_side = classify_expr_side_for_join(
                    bin.right(),
                    self.join_type,
                    self.left_raw_len,
                    self.right_raw_len,
                );
                if l_side == r_side && matches!(l_side, ExprSide::LeftOnly | ExprSide::RightOnly) {
                    return self.record_leaf(l_side, expr);
                }

                let saved_left = self.left_sort.clone();
                let saved_right = self.right_sort.clone();
                let direct = match bin.op() {
                    Operator::Plus => self.analyze(bin.left()).and_then(|l| {
                        self.analyze(bin.right())
                            .map(|r| ScoreCombiner::Add(Box::new(l), Box::new(r)))
                    }),
                    Operator::Multiply => {
                        // Constant boost factor `c * expr` or `expr * c` with `c > 0`.
                        if let Some(c) = eval_constant_expr(bin.left()) {
                            (c > 0.0).then_some(c).and_then(|c| {
                                self.analyze(bin.right()).map(|r| {
                                    ScoreCombiner::Mul(
                                        Box::new(ScoreCombiner::Constant(c)),
                                        Box::new(r),
                                    )
                                })
                            })
                        } else if let Some(c) = eval_constant_expr(bin.right()) {
                            (c > 0.0).then_some(c).and_then(|c| {
                                self.analyze(bin.left()).map(|l| {
                                    ScoreCombiner::Mul(
                                        Box::new(l),
                                        Box::new(ScoreCombiner::Constant(c)),
                                    )
                                })
                            })
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                if direct.is_some() {
                    return direct;
                }
                if *bin.op() == Operator::Plus {
                    self.left_sort = saved_left;
                    self.right_sort = saved_right;
                    return self.analyze_regrouped_sum(expr);
                }
                return None;
            }

            None
        }
    }

    let mut state = BuilderState {
        join_type,
        left_len,
        left_raw_len,
        right_raw_len,
        root_options,
        left_sort: None,
        right_sort: None,
    };
    let combiner = state.analyze(&sort_expr.expr)?;
    if !combiner.uses_left() && !combiner.uses_right() {
        return None;
    }
    let left_sort_expr = state
        .left_sort
        .unwrap_or_else(|| zero_sort_expr(root_options));
    let right_sort_expr = state
        .right_sort
        .unwrap_or_else(|| zero_sort_expr(root_options));

    Some(DecomposedJoinScore {
        left_sort_expr,
        right_sort_expr,
        combiner,
    })
}
