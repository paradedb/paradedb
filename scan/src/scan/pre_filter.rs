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

//! Pre-materialization dynamic filter support.
//!
//! See the [JoinScan README](../../postgres/customscan/joinscan/README.md) for
//! how dynamic filters fit into the overall pruning pipeline.
//!
//! Dynamic filters allow parent operators (e.g. `SortExec(TopK)` or `HashJoinExec`)
//! to push filters down into scan nodes so that rows failing the filter are pruned
//! before column materialization.
//!
//! There are two distinct mechanisms for dynamic filter pushdown, with an explicit boundary
//! between operator-synthesized bare filters and user `OR` disjunctions:
//!
//! 1. **Query-Time Pushdown (Index):** Filters known before the scan begins are intercepted
//!    during the first `poll_next` of the scan stream and converted into native Tantivy queries
//!    `AND`ed into the main search query:
//!    - Bare `DynamicFilterPhysicalExpr`s from `HashJoinExec` (`InList` / `HashTableLookupExpr`)
//!      become `TermSetQuery` or `TermPredicateQuery`.
//!    - Compound `OR` disjunctions containing a `DynamicFilterPhysicalExpr` (rewritten from a
//!      `FilterExec` above a `RightMark` `HashJoinExec`, whose non-dynamic-filter arms all satisfy
//!      [`is_disjunct_arm_supported_by_scan`]) become `BooleanQuery::union` or `EmptyQuery`.
//!
//!    Pushed-down expressions are replaced with `lit(true)` so they are not evaluated again.
//!
//! 2. **Pre-Filter Pushdown (Fast Fields):** Applies only to bare `DynamicFilterPhysicalExpr`s
//!    (evolving Top K thresholds from `SortExec` / `SegmentedTopKExec`, multi-column numeric
//!    `HashTableLookupExpr`s, or high-density numeric `InList`s kept off Tantivy `LinearScan` on
//!    standard unsorted scans; see [`InListLinearFallback`]). `PreFilter`s run *after* the search
//!    but *before* heap visibility (`fetch_ctids`) and Arrow column materialization, evaluating
//!    directly against raw segment fast fields (where text, bytes, `uuid`, and deferred columns
//!    are segment-local `UInt64` term ordinals rather than decoded values). Because of that
//!    representation, `PreFilter` rewrites only `(Column, Literal)` and `Column IN (Literals)` on
//!    string-like columns and never evaluates compound `RightMark` `OR` expressions: if query-time
//!    index pushdown declines a `RightMark` disjunction, the outer `FilterExec` above
//!    `HashJoinExec` evaluates it once over decoded Arrow columns.
//!
//! # Data Flow
//!
//! ```text
//! HashJoinExec / SortExec(TopK)
//!   creates bare DynamicFilterPhysicalExpr (e.g. "col IN (...)" or "val < current_threshold")
//!   or RightMark FilterExec rewrite ("local_arm OR DynamicFilter[...]")
//!        │
//!        │  FilterPushdown pass
//!        ▼
//! PgSearchScanPlan                   ← handle_child_pushdown_filters stores bare dynamic
//!   .dynamic_filters                   filters and scan-supported RightMark OR disjunctions.
//!        │
//!        │  at first poll_next
//!        ▼
//! try_dynamic_filter_pushdown()      ← Converts eligible bare filters (TermSetQuery /
//!                                      TermPredicateQuery) and RightMark OR disjunctions
//!                                      (BooleanQuery::union / EmptyQuery) into Tantivy Queries
//!                                      on the SearchIndexReader, rewriting pushed exprs to true.
//!        │
//!        │  on first batch or when DynamicFilterTracker::changed() fires
//!        ▼
//! build_filters()                    ← calls DynamicFilterPhysicalExpr::current() on bare
//!   → collect_filters()                dynamic filters only (skipping compound ORs and
//!   → Vec<PreFilter>                   lit(true)), and decomposes into PreFilter(s).
//!        │
//!        ▼
//! Scanner::next()                    ← applies PreFilters via apply_arrow()
//!   prunes doc IDs in-place            before materializing Arrow columns.
//! ```
//!
//! # Native DataFusion Evaluation
//!
//! `PreFilter`s do not execute custom matching logic. Instead, they leverage native DataFusion
//! `PhysicalExpr` evaluation over a mock `RecordBatch` containing the fetched fast-field columns at
//! their original schema indices (with zero-allocation `NullArray` placeholders in unreferenced slots).
//! For string columns, to avoid expensive materialization, the `PreFilter` rewrites the expression once
//! per segment (cached by `SegmentOrdinal`): translating string literals into local `UInt64` ordinal
//! bounds or `InList` ordinal hash sets and evaluating directly against the fetched term ordinals.
//! This allows complex expressions (e.g. `IS NULL OR col < 'abc'`) to be seamlessly evaluated by
//! Arrow's vectorized compute kernels.
//!
//! # Observability
//!
//! `EXPLAIN (ANALYZE)` on a `PgSearchScan` node reports query-time pushdown via
//! `dynamic_filter_pushdown_<strategy>` (`TermSetQuery`) and
//! `dynamic_filter_pushdown_hash_<strategy>` (`TermPredicateQuery`), and batch-level
//! pre-filtering via `rows_pruned` and `rows_scanned` (`rows_pruned > 0` confirms
//! pre-filtering ran), and its `dynamic_filters=[...]` annotation lists the dynamic filters
//! attached to it with the values they ended with (`DynamicFilter [ empty ]` if a producer never
//! published one). A plain `EXPLAIN` shows how many are attached, `dynamic_filters=N`.

use std::borrow::Cow;
use std::ops::Bound;
use std::sync::Arc;

use arrow_schema::SchemaRef;
use datafusion::arrow::array::{
    Array, ArrayRef, BinaryViewArray, BooleanArray, FixedSizeBinaryArray, Float64Array, Int64Array,
    NullArray, StringViewArray, TimestampMicrosecondArray, UInt64Array,
};
use datafusion::arrow::buffer::Buffer;
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use datafusion::arrow::record_batch::{RecordBatch, RecordBatchOptions};
use datafusion::common::ScalarValue;
use datafusion::common::tree_node::{Transformed, TransformedResult, TreeNode, TreeNodeRecursion};
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_expr::expressions::{
    BinaryExpr, Column, DynamicFilterPhysicalExpr, IsNotNullExpr, IsNullExpr, Literal, NotExpr, lit,
};
use datafusion::physical_expr_common::physical_expr::proto_encode::PhysicalExprEncodeCtx;
use datafusion::physical_plan::expressions::InListExpr;
use datafusion::physical_plan::joins::HashTableLookupExpr;
use datafusion_proto::protobuf::PhysicalExprNode;
use parking_lot::Mutex;
use tantivy::columnar::{ColumnType, MonotonicallyMappableToU64};
use tantivy::{ProbeCost, ProbePerDocCost, ProbeSetupCost, Score, SegmentOrdinal};

use crate::api::{FieldName, HashSet};
use crate::index::fast_fields_helper::{FFHelper, FFType, NULL_TERM_ORDINAL};
use crate::postgres::pdb_owned_value::{PdbOwnedValue, PdbOwnedValueScalarExt};
use crate::postgres::types_arrow::datetime_to_pg_micros;
use crate::query::pdb_query::pdb;
use crate::query::{SearchQueryInput, canonicalize_f64_zero_bounds, value_to_term, value_to_terms};
use crate::scan::deferred_encode::is_deferred_field;
use crate::schema::{
    FastFieldNormalizerExt, SearchFieldType, UUID_BYTE_WIDTH, uuid_bytes_to_term,
    uuid_term_to_bytes,
};
use tantivy::Term;
use tantivy::query::{
    AllQuery, BooleanQuery, BoundsRange, ConstScoreQuery, EmptyQuery, ExactFastField,
    ExactPostings, ExistsQuery, Occur, Query, TermPredicate, TermPredicateQuery, TermQuery,
    TermSetQuery, TermSetStrategyConfig, TinySet,
};
use tantivy::schema::{DATE_TIME_PRECISION_INDEXED, FieldType, IndexRecordOption};

/// Point-lookup request payload pushed from [`crate::scan::rank_join_exec::RankJoinExec`] down to
/// [`crate::scan::execution_plan::PgSearchScanPlan`] (and across nested `RankJoinExec` nodes) to
/// trigger on-demand Random Access (`RA`) fetches for a batch of unresolved join keys.
///
/// # How `RankLookupPhysicalExpr` differs from a normal dynamic filter
///
/// If a rank join only needed Sorted Access (`SA`), its child inputs would simply be standard
/// sorted `SendableRecordBatchStream` iterators with no special side-channel. Random Access (`RA`),
/// however, acts like an extension trait on `Stream` that adds point-lookup methods and richer
/// exhaustion states. Because DataFusion's `ExecutionPlan::execute` returns an opaque
/// `SendableRecordBatchStream` wrapped by intermediate unary operators (`ProjectionExec`,
/// `FilterPassthroughExec`, `TantivyFetchExec`, `TantivyDecodeExec`, `VisibilityFilterExec`),
/// `RankJoinExec` cannot call custom methods on the leaf stream directly. Instead, it tunnels a
/// synchronous, bidirectional RPC protocol through DataFusion's [`DynamicFilterPhysicalExpr`]:
///
/// 1. **One-shot RPC request/reset lifecycle (not a persistent monotonic filter):**
///    Normal dynamic filters (`HashJoinExec`'s build-side `InListExpr` / `HashTableLookupExpr`, or
///    `SortExec` / `SegmentedTopKExec`'s rolling threshold) are published once or tightened
///    monotonically and restrict every subsequent batch. By contrast, `RankJoinExec` writes a
///    `RankLookupPhysicalExpr` into a side's `DynamicFilterPhysicalExpr` immediately before polling
///    `child_stream.next().await`
///    for an `RA` probe. At the top of `poll_next` in `lazy_sort.rs`,
///    `LazySortStreamState::take_pending_ra_lookup` immediately consumes the request by resetting
///    `dyn_filter.update(lit(true))` and executes a single out-of-band `reader.search_ra_lookup`
///    batch without advancing the `SA` window cursor (yielding an empty `RecordBatch` if 0 rows
///    matched, since returning `None` would close the stream).
///
/// 2. **Reverse (child `->` parent) exhaustion signaling:**
///    When a leaf scan exhausts its `SA` stream, `LazySortStreamState::signal_parent_sa_exhausted`
///    writes a sentinel literal back into the same `DynamicFilterPhysicalExpr` and yields an empty
///    `RecordBatch` so `RankJoinExec` can distinguish why the batch was empty while keeping the
///    stream open for future `RA` probes:
///    - `lit(false)` (`ExhaustionBehavior::KeepAliveForRa`): `SA` is exhausted, but `RA` remains
///      capable of probing the unvisited tail of the index.
///    - `lit(ScalarValue::Boolean(None))` (`ExhaustionBehavior::SignalBothExhausted`): both `SA`
///      and `RA` are exhausted because `SA` has already visited every matching document.
///
/// 3. **Automatic column-index remapping & cascading (`N >= 3`) interception:**
///    Because `RankLookupPhysicalExpr` implements [`PhysicalExpr`] (`children()` returning `cols`
///    and `with_new_children()` rebuilding `cols`), DataFusion's `FilterPushdown` pass and
///    intermediate `ProjectionExec` nodes automatically remap its `Column` indices as it travels
///    down the physical plan. In a cascading multi-way rank join, an inner `RankJoinExec`
///    intercepts its parent's `DynamicFilterPhysicalExpr`, translates `score_threshold` via
///    `ScoreCombiner::threshold_for`, and forwards a remapped `RankLookupPhysicalExpr` to its own
///    children.
///
/// 4. **Dual execution mode (leaf Tantivy query vs intermediate in-memory `evaluate`):**
///    - At a leaf `PgSearchScanPlan`, `PhysicalExpr::evaluate` is never called on
///      `RankLookupPhysicalExpr`. Instead, [`try_convert_rank_lookup_to_query`] converts `cols`
///      and `keys` into a Tantivy `TermSetQuery` (or `BooleanQuery` for composite keys), and
///      `score_threshold` (`score > threshold`) is passed directly into
///      `SearchIndexReader::search_ra_lookup` to drive Tantivy's `PruningScorer` (Block-Max WAND).
///    - At an intermediate `RankJoinExec` (`find_matching_buffered_rows`),
///      `RankLookupPhysicalExpr::evaluate(&batch)` *is* called as an Arrow [`PhysicalExpr`] to
///      filter batches that the inner join already buffered in memory during prior `SA` pulls.
#[derive(Debug, Clone)]
pub struct RankLookupPhysicalExpr {
    cols: Vec<Arc<dyn PhysicalExpr>>,
    keys: Vec<Vec<ScalarValue>>,
    /// Optional minimum score threshold using strict greater-than (`score > threshold`) semantics,
    /// matching Tantivy's `PruningScorer`.
    score_threshold: Option<Score>,
}

impl RankLookupPhysicalExpr {
    pub fn new(cols: Vec<Arc<dyn PhysicalExpr>>, keys: Vec<Vec<ScalarValue>>) -> Self {
        Self {
            cols,
            keys,
            score_threshold: None,
        }
    }

    pub fn with_score_threshold(mut self, score_threshold: Option<Score>) -> Self {
        self.score_threshold = score_threshold;
        self
    }

    pub fn with_cols(mut self, cols: Vec<Arc<dyn PhysicalExpr>>) -> Self {
        self.cols = cols;
        self
    }

    pub fn with_keys_and_threshold(
        &self,
        keys: Vec<Vec<ScalarValue>>,
        score_threshold: Option<Score>,
    ) -> Self {
        Self {
            cols: self.cols.clone(),
            keys,
            score_threshold,
        }
    }

    pub fn keys(&self) -> &[Vec<ScalarValue>] {
        &self.keys
    }

    pub fn score_threshold(&self) -> Option<Score> {
        self.score_threshold
    }
}

impl std::fmt::Display for RankLookupPhysicalExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RankLookup([")?;
        for (i, c) in self.cols.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{c}")?;
        }
        if let Some(t) = self.score_threshold {
            write!(f, "], keys={}, score_threshold={t})", self.keys.len())
        } else {
            write!(f, "], keys={})", self.keys.len())
        }
    }
}

impl PartialEq for RankLookupPhysicalExpr {
    fn eq(&self, other: &Self) -> bool {
        self.cols.len() == other.cols.len()
            && self
                .cols
                .iter()
                .zip(other.cols.iter())
                .all(|(a, b)| a.as_ref() == b.as_ref())
            && self.keys == other.keys
            && self.score_threshold.map(f32::to_bits) == other.score_threshold.map(f32::to_bits)
    }
}

impl Eq for RankLookupPhysicalExpr {}

impl std::hash::Hash for RankLookupPhysicalExpr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.cols.len().hash(state);
        for c in &self.cols {
            c.as_ref().hash(state);
        }
        self.keys.hash(state);
        self.score_threshold.map(f32::to_bits).hash(state);
    }
}

impl PhysicalExpr for RankLookupPhysicalExpr {
    fn data_type(&self, _input_schema: &Schema) -> datafusion::common::Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn nullable(&self, _input_schema: &Schema) -> datafusion::common::Result<bool> {
        Ok(false)
    }

    fn evaluate(
        &self,
        batch: &RecordBatch,
    ) -> datafusion::common::Result<datafusion::physical_plan::ColumnarValue> {
        let num_rows = batch.num_rows();
        if self.cols.is_empty() || self.keys.is_empty() || num_rows == 0 {
            return Ok(datafusion::physical_plan::ColumnarValue::Array(Arc::new(
                BooleanArray::from(vec![false; num_rows]),
            )));
        }

        let mut col_arrays = Vec::with_capacity(self.cols.len());
        for col_expr in &self.cols {
            let val = col_expr.evaluate(batch)?;
            col_arrays.push(val.into_array(num_rows)?);
        }

        let mut matches = Vec::with_capacity(num_rows);
        if self.cols.len() == 1 {
            let mut key_set = HashSet::default();
            for k in &self.keys {
                if let Some(v) = k.first() {
                    key_set.insert(v.clone());
                }
            }
            let arr = &col_arrays[0];
            for row_idx in 0..num_rows {
                let sv = ScalarValue::try_from_array(arr.as_ref(), row_idx)?;
                matches.push(!sv.is_null() && key_set.contains(&sv));
            }
        } else {
            let mut key_set: HashSet<Vec<ScalarValue>> = HashSet::default();
            for k in &self.keys {
                key_set.insert(k.clone());
            }
            let mut row_key = Vec::with_capacity(self.cols.len());
            for row_idx in 0..num_rows {
                row_key.clear();
                let mut any_null = false;
                for arr in &col_arrays {
                    let sv = ScalarValue::try_from_array(arr.as_ref(), row_idx)?;
                    if sv.is_null() {
                        any_null = true;
                        break;
                    }
                    row_key.push(sv);
                }
                matches.push(!any_null && key_set.contains(&row_key));
            }
        }

        Ok(datafusion::physical_plan::ColumnarValue::Array(Arc::new(
            BooleanArray::from(matches),
        )))
    }

    fn children(&self) -> Vec<&Arc<dyn PhysicalExpr>> {
        self.cols.iter().collect()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn PhysicalExpr>>,
    ) -> datafusion::common::Result<Arc<dyn PhysicalExpr>> {
        Ok(Arc::new(Self {
            cols: children,
            keys: self.keys.clone(),
            score_threshold: self.score_threshold,
        }))
    }

    fn fmt_sql(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }

    /// Encodes as `lit(true)`, which is the idle state of the lookup filter.
    ///
    /// A `RankLookupPhysicalExpr` is not a monotonically-tightening predicate. It's a request from
    /// a `RankJoinStream` for a specific batch of rows, and only means something while that stream
    /// is awaiting the result. A serialized copy has nothing making such a request, and therefore
    /// shouldn't carry a pending one. So we just encode as `lit(true)` instead.
    fn try_to_proto(
        &self,
        ctx: &PhysicalExprEncodeCtx<'_>,
    ) -> datafusion::common::Result<Option<PhysicalExprNode>> {
        Ok(Some(ctx.encode_child(&lit(true))?))
    }
}

/// Returns `true` if `col_name` with Arrow `data_type` can be converted into a Tantivy query
/// by [`try_convert_rank_lookup_to_query`].
pub fn supports_ra_lookup_column(
    col_name: &str,
    data_type: &DataType,
    schema: &crate::schema::SearchIndexSchema,
) -> bool {
    let Some(field) = schema.search_field(col_name) else {
        return false;
    };
    if field.is_text() && !field.is_keyword() {
        return false;
    }
    let tantivy_schema = schema.tantivy_schema();
    let Ok(tantivy_field) = tantivy_schema.get_field(col_name) else {
        return false;
    };
    let tantivy_field_type = tantivy_schema.get_field_entry(tantivy_field).field_type();
    if !tantivy_field_type.is_indexed()
        || matches!(
            tantivy_field_type,
            tantivy::schema::FieldType::JsonObject(_)
        )
    {
        return false;
    }
    PdbOwnedValue::supports_execution_data_type(data_type, &field.field_type())
}

/// Returns `true` if `col_name` with Arrow `data_type` can push down a single-column dynamic join
/// filter (`InListExpr` or `HashTableLookupExpr`) into Tantivy via [`try_dynamic_filter_pushdown`]
/// regardless of build-side cardinality, taking `paradedb.hash_join_filter_pushdown` into account.
pub fn supports_probe_dynamic_filter_column(
    col_name: &str,
    data_type: &DataType,
    schema: &crate::schema::SearchIndexSchema,
) -> bool {
    match crate::gucs::hash_join_filter_pushdown() {
        crate::gucs::HashJoinFilterPushdown::Auto | crate::gucs::HashJoinFilterPushdown::Hash => {}
        crate::gucs::HashJoinFilterPushdown::InList | crate::gucs::HashJoinFilterPushdown::Off => {
            return false;
        }
    }
    let Some(search_field) = schema.search_field(col_name) else {
        return false;
    };
    let tantivy_schema = schema.tantivy_schema();
    let Ok(tantivy_field) = tantivy_schema.get_field(col_name) else {
        return false;
    };
    let tantivy_field_type = tantivy_schema.get_field_entry(tantivy_field).field_type();
    resolve_predicate_substrates(data_type, &search_field, tantivy_field_type).is_some()
}

/// Convert a [`RankLookupPhysicalExpr`] into a zero-scoring Tantivy query (`ConstScoreQuery(..., 0.0)`)
/// suitable for `reader.and_query(...)` during a Random Access (`RA`) point lookup.
pub fn try_convert_rank_lookup_to_query(
    lookup: &RankLookupPhysicalExpr,
    output_schema: &Schema,
    schema: &crate::schema::SearchIndexSchema,
    index_created_by_version: Option<crate::api::version::Version>,
    strategy_sink: Option<Arc<std::sync::atomic::AtomicU8>>,
) -> Option<Box<dyn Query>> {
    if lookup.cols.is_empty() || lookup.keys.is_empty() {
        return None;
    }

    let tantivy_schema = schema.tantivy_schema();
    if lookup.cols.len() == 1 {
        let col = lookup.cols[0].downcast_ref::<Column>()?;
        let output_field = output_schema.fields().get(col.index())?;
        if output_field.name() != col.name() {
            return None;
        }
        let field = schema.search_field(output_field.name())?;
        if field.is_text() && !field.is_keyword() {
            return None;
        }
        let field_type = field.field_type();
        let tantivy_field = tantivy_schema.get_field(output_field.name()).ok()?;
        let tantivy_field_type = tantivy_schema.get_field_entry(tantivy_field).field_type();

        let mut terms = Vec::with_capacity(lookup.keys.len());
        for key_tuple in &lookup.keys {
            let scalar = key_tuple.first()?;
            if scalar.is_null() {
                continue;
            }
            let owned_value = PdbOwnedValue::from_execution_scalar(scalar, &field_type)?;
            let matched_terms = value_to_terms(
                tantivy_field,
                &owned_value,
                tantivy_field_type,
                None,
                None,
                index_created_by_version,
            )
            .ok()?;
            if matched_terms.is_empty() {
                return None;
            }
            terms.extend(matched_terms);
        }
        if terms.is_empty() {
            return None;
        }
        let cfg = TermSetStrategyConfig {
            gallop_enabled: crate::gucs::term_set_gallop_enabled(),
            bitset_max_density_unique: crate::gucs::term_set_bitset_max_density_unique()
                .max(crate::gucs::term_set_bitset_max_density_multi()),
            bitset_max_density_multi: crate::gucs::term_set_bitset_max_density_multi(),
            strategy_sink,
            ..TermSetStrategyConfig::default()
        };
        let term_set_query = TermSetQuery::new(terms)
            .with_strategy_config(cfg)
            .with_exact_fast_field(field.exact_fast_field_for_term_set());
        return Some(Box::new(ConstScoreQuery::new(term_set_query, 0.0)));
    }

    // Composite key: OR of ANDed TermQuerys
    let mut col_infos = Vec::with_capacity(lookup.cols.len());
    for col_expr in &lookup.cols {
        let col = col_expr.downcast_ref::<Column>()?;
        let output_field = output_schema.fields().get(col.index())?;
        if output_field.name() != col.name() {
            return None;
        }
        let field = schema.search_field(output_field.name())?;
        if field.is_text() && !field.is_keyword() {
            return None;
        }
        let tantivy_field = tantivy_schema.get_field(output_field.name()).ok()?;
        let tantivy_field_type = tantivy_schema.get_field_entry(tantivy_field).field_type();
        col_infos.push((field.field_type(), tantivy_field, tantivy_field_type));
    }

    let mut tuple_queries: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(lookup.keys.len());
    for key_tuple in &lookup.keys {
        if key_tuple.len() != col_infos.len() {
            return None;
        }
        let mut conj: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(col_infos.len());
        let mut any_null = false;
        for (scalar, (field_type, tantivy_field, tantivy_field_type)) in
            key_tuple.iter().zip(col_infos.iter())
        {
            if scalar.is_null() {
                any_null = true;
                break;
            }
            let owned_value = PdbOwnedValue::from_execution_scalar(scalar, field_type)?;
            let matched_terms = value_to_terms(
                *tantivy_field,
                &owned_value,
                tantivy_field_type,
                None,
                None,
                index_created_by_version,
            )
            .ok()?;
            let key_query: Box<dyn Query> = match matched_terms.len() {
                0 => return None,
                1 => Box::new(TermQuery::new(
                    matched_terms.into_iter().next().unwrap(),
                    IndexRecordOption::Basic,
                )),
                _ => Box::new(BooleanQuery::union(
                    matched_terms
                        .into_iter()
                        .map(|t| {
                            Box::new(TermQuery::new(t, IndexRecordOption::Basic)) as Box<dyn Query>
                        })
                        .collect(),
                )),
            };
            conj.push((Occur::Must, key_query));
        }
        if !any_null && !conj.is_empty() {
            tuple_queries.push((Occur::Should, Box::new(BooleanQuery::new(conj))));
        }
    }

    if tuple_queries.is_empty() {
        return None;
    }
    Some(Box::new(ConstScoreQuery::new(
        BooleanQuery::new(tuple_queries),
        0.0,
    )))
}

/// A pre-materialization filter applied inside `Scanner::next()`.
///
/// Wraps a DataFusion `PhysicalExpr` that has been validated to only contain
/// operations we can evaluate early (e.g. before fetching expensive string dictionaries).
pub struct PreFilter {
    /// The validated DataFusion physical expression.
    pub expr: Arc<dyn PhysicalExpr>,
    /// The indices of the fast fields this expression requires.
    pub required_columns: Vec<usize>,
    /// Cached segment-rewritten expression `(segment_ord, rewritten_expr)` so
    /// `apply_arrow` only runs the AST rewrite once per segment rather than
    /// on every batch.
    cached_segment_expr: Mutex<Option<(SegmentOrdinal, Arc<dyn PhysicalExpr>)>>,
}

/// A wrapper bundling a list of `PreFilter`s with the schema they apply to.
pub struct PreFilters<'a> {
    pub filters: &'a [PreFilter],
    pub schema: &'a SchemaRef,
}

impl PreFilter {
    /// Evaluate the pre-filter against a batch of memoized fast-field columns.
    /// Returns a boolean mask of rows that pass the filter.
    pub fn apply_arrow(
        &self,
        ffhelper: &FFHelper,
        segment_ord: SegmentOrdinal,
        memoized_columns: &[Option<ArrayRef>],
        schema: &SchemaRef,
        num_rows: usize,
    ) -> Result<BooleanArray, String> {
        // 1. Rewrite the expression for the current segment (cached per segment_ord).
        // String literal comparisons and `InList`s are rewritten to segment-local ordinal
        // comparisons/sets. Caching by `segment_ord` is safe because `build_filters` unwraps
        // top-level `DynamicFilterPhysicalExpr::current()`, `is_supported` rejects nested
        // `DynamicFilterPhysicalExpr`s, and `PgSearchScanPlan` rebuilds `PreFilter`s whenever
        // `DynamicFilterTracker::changed()` reports an update — so `self.expr` is static for the
        // lifetime of this `PreFilter`.
        let rewritten_expr = {
            let mut cache = self.cached_segment_expr.lock();
            if let Some((cached_ord, cached_expr)) = cache.as_ref()
                && *cached_ord == segment_ord
            {
                Arc::clone(cached_expr)
            } else {
                let rewritten = self
                    .expr
                    .clone()
                    .transform_down(|node| {
                        if let Some(binary) = node.downcast_ref::<BinaryExpr>() {
                            if let Some(rewritten) =
                                try_rewrite_binary(binary, ffhelper, segment_ord, schema)?
                            {
                                // Leaf `Column op Literal` has already been rewritten; jump
                                // past its children.
                                return Ok(Transformed::new(
                                    rewritten,
                                    true,
                                    TreeNodeRecursion::Jump,
                                ));
                            }
                        } else if let Some(in_list) = node.downcast_ref::<InListExpr>() {
                            if let Some(rewritten) =
                                try_rewrite_in_list(in_list, ffhelper, segment_ord, schema)?
                            {
                                return Ok(Transformed::new(
                                    rewritten,
                                    true,
                                    TreeNodeRecursion::Jump,
                                ));
                            }
                            if in_list.expr().is::<Column>() {
                                // Skip `InListExpr::map_children`, which calls `children()` and
                                // allocates/clones a `Vec` of every literal in `in_list.list()`.
                                return Ok(Transformed::new(node, false, TreeNodeRecursion::Jump));
                            }
                        } else if node.is::<HashTableLookupExpr>() {
                            return Ok(Transformed::new(node, false, TreeNodeRecursion::Jump));
                        }
                        Ok(Transformed::no(node))
                    })
                    .data()
                    .map_err(|e| format!("Failed to rewrite string expr: {}", e))?;
                *cache = Some((segment_ord, Arc::clone(&rewritten)));
                rewritten
            }
        };

        // 2. Build a RecordBatch from memoized_columns preserving original schema column indices.
        // Non-required columns are filled with zero-buffer `NullArray` placeholders so we don't
        // need to remap `Column` indices. Even inside the per-segment cache, remapping `col` in a
        // numeric `InListExpr` would have to go through `InListExpr::with_new_children` (since
        // `InListExpr::new` is private in DataFusion), allocating and cloning the entire literal
        // list twice per segment.
        let null_array: ArrayRef = Arc::new(NullArray::new(num_rows));
        let mut fields: Vec<Field> = schema
            .fields()
            .iter()
            .map(|f| Field::new(f.name(), DataType::Null, true))
            .collect();
        let mut arrays: Vec<ArrayRef> = vec![null_array; schema.fields().len()];

        for &ff_index in &self.required_columns {
            let mut array = memoized_columns[ff_index]
                .as_ref()
                .ok_or_else(|| format!("Column {} not fetched", ff_index))?
                .clone();

            let schema_field = schema.field(ff_index);
            let schema_type = schema_field.data_type();

            // Cast numeric fast fields to match the expected DataFusion schema type
            if !is_string_like_field(schema_field) && array.data_type() != schema_type {
                array = cast(&array, schema_type).map_err(|e| {
                    format!(
                        "Failed to cast columnar field from {:?} to DataFusion schema type {:?}: {}",
                        array.data_type(), schema_type, e
                    )
                })?;
            }
            // Note: The schema of the array might differ from the global schema
            // (e.g. UInt64 ordinals instead of Utf8). DataFusion `Column` exprs just extract by name/index,
            // so we must build the batch schema to match the *actual* array types we pass in.
            fields[ff_index] = Field::new(schema_field.name(), array.data_type().clone(), true);
            arrays[ff_index] = array;
        }

        let batch_schema = Arc::new(Schema::new(fields));
        let options = RecordBatchOptions::new().with_row_count(Some(num_rows));
        let batch = RecordBatch::try_new_with_options(batch_schema, arrays, &options)
            .map_err(|e| format!("Failed to build RecordBatch: {}", e))?;

        // 3. Evaluate the rewritten expression natively via DataFusion.
        let columnar_value = rewritten_expr
            .evaluate(&batch)
            .map_err(|e| format!("Failed to evaluate expr: {}", e))?;

        let array = columnar_value
            .into_array(num_rows)
            .map_err(|e| format!("Failed to convert into array: {}", e))?;

        let bool_array = array
            .as_any()
            .downcast_ref::<BooleanArray>()
            .ok_or_else(|| "Result is not a BooleanArray".to_string())?
            .clone();

        Ok(bool_array)
    }
}

/// Recursively decomposes and validates a `PhysicalExpr` into `PreFilter`s.
///
/// Top-level `AND` operations are split into separate `PreFilter`s to allow early
/// short-circuiting in the scanner. Expressions containing unsupported nodes
/// (e.g. non-comparison operators, functions) are safely skipped.
///
/// Note: [`RankLookupPhysicalExpr`] is intentionally not handled here because
/// `LazySortStreamState::take_pending_ra_lookup` consumes any pending `RA` request and resets its
/// [`DynamicFilterPhysicalExpr`] to `lit(true)` at the top of `poll_next`, before `SA` window
/// pre-filter collection runs.
pub fn collect_filters(
    expr: &Arc<dyn PhysicalExpr>,
    schema: &SchemaRef,
    out: &mut Vec<PreFilter>,
    score_col_schema_idx: Option<usize>,
    score_threshold: &mut Option<Score>,
) -> datafusion::error::Result<()> {
    // Split top-level ANDs to maximize early pruning
    if let Some(binary) = expr.downcast_ref::<BinaryExpr>()
        && matches!(binary.op(), Operator::And)
    {
        collect_filters(
            binary.left(),
            schema,
            out,
            score_col_schema_idx,
            score_threshold,
        )?;
        collect_filters(
            binary.right(),
            schema,
            out,
            score_col_schema_idx,
            score_threshold,
        )?;
        return Ok(());
    }

    // Ignore trivial `true` literals (e.g. uninitialized TopK dynamic filters or
    // `InList` / `HashTableLookupExpr` nodes rewritten to `lit(true)` after index pushdown).
    if let Some(lit) = expr.downcast_ref::<Literal>()
        && matches!(lit.value(), ScalarValue::Boolean(Some(true)))
    {
        return Ok(());
    }

    let threshold = match (
        try_extract_score_threshold(expr, score_col_schema_idx),
        &score_threshold,
    ) {
        (Some(new), Some(existing)) => Some(new.max(*existing)),
        (Some(new), None) => Some(new),
        (None, Some(existing)) => Some(*existing),
        (None, None) => None,
    };
    *score_threshold = threshold;

    // Check if the expression is supported for pre-filtering
    let mut required_columns = Vec::new();
    if is_supported(expr, schema, &mut required_columns)? {
        required_columns.sort_unstable();
        required_columns.dedup();
        out.push(PreFilter {
            expr: Arc::clone(expr),
            required_columns,
            cached_segment_expr: Mutex::new(None),
        });
    }
    Ok(())
}

/// Check for expressions that we know always evaluate to false
fn expr_always_false(expr: &Arc<dyn PhysicalExpr>, score_col_schema_idx: usize) -> bool {
    // FALSE literals are obviously always false
    if let Some(lit) = expr.downcast_ref::<Literal>() {
        return matches!(lit.value(), ScalarValue::Boolean(Some(false)));
    }
    // score is never null, so 'score IS NULL' is always false
    if let Some(is_null_expr) = expr.downcast_ref::<IsNullExpr>()
        && let Some(col) = is_null_expr.arg().downcast_ref::<Column>()
    {
        return col.index() == score_col_schema_idx;
    }
    false
}

/// Attempt to extract a minimum score threshold from the expression. Bounds propagate as:
/// - `score > t`  => `t`
/// - `score = t`  => `t.next_down()` (rows at exactly `t` must survive)
/// - `AND`        => the maximum of the bounds from either side (both conjuncts must hold, so the tighter bound holds)
/// - `OR`  
///     - If both sides contain a bound, keep the minimum. If one side has a bound, use
///       it only in the case the other side always evaluates to false. Any OR with a
///       possibly-true non-score expression cannot provide a threshold, as the non-score
///       arm may be true
///
/// The returned threshold value assumes the threshold check uses > (greater-than) semantics.
/// ASSUMPTION: We intentionally don't check the Operator::Lt variant as DataFusion always puts the column
/// on the left.
///
/// This is necessary for using the blockmax-wand optimization in joins
fn try_extract_score_threshold(
    expr: &Arc<dyn PhysicalExpr>,
    score_col_schema_idx: Option<usize>,
) -> Option<Score> {
    let score_col_schema_idx = score_col_schema_idx?;
    let binary_expr = expr.downcast_ref::<BinaryExpr>()?;
    match binary_expr.op() {
        Operator::Gt => {
            // Look for a binary expr that looks like: score > f32
            let col = binary_expr.left().downcast_ref::<Column>()?;
            if col.index() != score_col_schema_idx {
                return None;
            }
            match binary_expr.right().downcast_ref::<Literal>()?.value() {
                ScalarValue::Float32(Some(t)) => Some(*t),
                _ => None,
            }
        }
        Operator::Eq | Operator::GtEq => {
            // Look for a binary expr that looks like: score = f32 or score >= f32
            let col = binary_expr.left().downcast_ref::<Column>()?;
            if col.index() != score_col_schema_idx {
                return None;
            }
            match binary_expr.right().downcast_ref::<Literal>()?.value() {
                // PruningScorer's assume the threshold has greater-than semantics, so
                // take the next representable value below the eq/gte check to keep the threshold valid
                ScalarValue::Float32(Some(t)) => Some(t.next_down()),
                _ => None,
            }
        }
        Operator::And => {
            match (
                try_extract_score_threshold(binary_expr.left(), Some(score_col_schema_idx)),
                try_extract_score_threshold(binary_expr.right(), Some(score_col_schema_idx)),
            ) {
                (Some(left), Some(right)) => Some(left.max(right)),
                (Some(v), None) | (None, Some(v)) => Some(v),
                (None, None) => None,
            }
        }
        Operator::Or => {
            // Members of an OR expression that are always false can be safely ignored, so we can
            // try to pull the score threshold from the other side.
            if expr_always_false(binary_expr.left(), score_col_schema_idx) {
                try_extract_score_threshold(binary_expr.right(), Some(score_col_schema_idx))
            } else if expr_always_false(binary_expr.right(), score_col_schema_idx) {
                try_extract_score_threshold(binary_expr.left(), Some(score_col_schema_idx))
            }
            // If both sides have a threshold-containing part, take the lower threshold: then any matching
            // row satisfies one of the arms and therefore exceeds the smaller bound, so pruning by it is safe
            else if let (Some(left), Some(right)) = (
                try_extract_score_threshold(binary_expr.left(), Some(score_col_schema_idx)),
                try_extract_score_threshold(binary_expr.right(), Some(score_col_schema_idx)),
            ) {
                Some(left.min(right))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Helper to centrally identify string, bytes, dictionary, and deferred string columns. A
/// deferred column is a `UInt64` of term ordinals that string literals compare against once
/// `try_rewrite_binary` has translated them, so it counts as a string here.
pub(crate) fn is_string_like_field(field: &Field) -> bool {
    is_deferred_field(field)
        || matches!(
            field.data_type(),
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView
                | DataType::FixedSizeBinary(UUID_BYTE_WIDTH)
                | DataType::Dictionary(_, _)
        )
}
/// Validates that a physical `Column`'s index is within `schema`.
///
/// Physical `Column` indices are remapped to the scan schema during `FilterPushdown`; an
/// out-of-bounds index indicates a plan remapping bug rather than an unsupported predicate, so we
/// surface it as an internal error rather than silently leaving pre-filter performance on the
/// table in release/benchmark builds.
fn check_column_index(col: &Column, schema: &Schema) -> datafusion::error::Result<usize> {
    let idx = col.index();
    if idx < schema.fields().len() {
        Ok(idx)
    } else {
        Err(datafusion::common::internal_datafusion_err!(
            "pre_filter: column '{}' has physical index {} which is out of bounds \
             for schema with {} fields",
            col.name(),
            idx,
            schema.fields().len()
        ))
    }
}

/// Returns `true` if `expr` references any column whose schema field is loaded into `PreFilter`
/// as segment-local `UInt64` dictionary ordinals (`is_string_like_field`).
fn expr_references_string_like_column(
    expr: &Arc<dyn PhysicalExpr>,
    schema: &SchemaRef,
) -> datafusion::error::Result<bool> {
    let mut found = false;
    expr.apply(|node| {
        if let Some(col) = node.downcast_ref::<Column>() {
            let idx = check_column_index(col, schema)?;
            if is_string_like_field(schema.field(idx)) {
                found = true;
                return Ok(TreeNodeRecursion::Stop);
            }
        }
        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(found)
}

/// Validates that an expression only contains nodes we can evaluate during pre-filtering.
///
/// NOTE: When this function returns `TreeNodeRecursion::Stop`, it correctly halts *all*
/// traversal across the entire expression tree. If an OR branch contains an unsupported
/// child, the entire expression is rejected.
fn is_supported(
    expr: &Arc<dyn PhysicalExpr>,
    schema: &SchemaRef,
    required_columns: &mut Vec<usize>,
) -> datafusion::error::Result<bool> {
    let mut supported = true;
    expr.apply(|node| {
        if let Some(col) = node.downcast_ref::<Column>() {
            required_columns.push(check_column_index(col, schema)?);
        } else if node.is::<Literal>() {
            // Allowed
        } else if let Some(binary) = node.downcast_ref::<BinaryExpr>() {
            // Only logical and simple comparison operators are allowed
            match binary.op() {
                Operator::And | Operator::Or => {}
                Operator::Eq
                | Operator::NotEq
                | Operator::Lt
                | Operator::LtEq
                | Operator::Gt
                | Operator::GtEq => {
                    // String, bytes, `uuid`, and deferred columns are loaded into `PreFilter` as
                    // segment-local `UInt64` dictionary ordinals. Only `(Column, Literal)` /
                    // `(Literal, Column)` comparisons with a byte-extractable literal are
                    // rewritten by `try_rewrite_binary`; any other comparison (such as
                    // `col_a = col_b`) would compare unrelated dictionary ordinals.
                    if expr_references_string_like_column(binary.left(), schema)?
                        || expr_references_string_like_column(binary.right(), schema)?
                    {
                        let is_rewritable = match (
                            binary.left().downcast_ref::<Column>(),
                            binary.right().downcast_ref::<Literal>(),
                            binary.left().downcast_ref::<Literal>(),
                            binary.right().downcast_ref::<Column>(),
                        ) {
                            (Some(_), Some(lit), _, _) | (_, _, Some(lit), Some(_)) => {
                                extract_bytes_from_scalar(lit.value(), false).is_some()
                            }
                            _ => false,
                        };
                        if !is_rewritable {
                            supported = false;
                            return Ok(TreeNodeRecursion::Stop);
                        }
                    }
                }
                _ => {
                    supported = false;
                    return Ok(TreeNodeRecursion::Stop);
                }
            }
        } else if node.is::<IsNullExpr>() || node.is::<NotExpr>() {
            // Allowed
        } else if let Some(in_list) = node.downcast_ref::<InListExpr>() {
            if !is_supported(in_list.expr(), schema, required_columns)?
                || !in_list.list().iter().all(|e| e.is::<Literal>())
            {
                supported = false;
                return Ok(TreeNodeRecursion::Stop);
            }
            if expr_references_string_like_column(in_list.expr(), schema)? {
                // `try_rewrite_in_list` only rewrites a bare `Column` with byte-extractable
                // literals into segment-local `UInt64` ordinals.
                let all_extractable = in_list.expr().is::<Column>()
                    && in_list.list().iter().all(|e| {
                        e.downcast_ref::<Literal>().is_some_and(|lit| {
                            extract_bytes_from_scalar(lit.value(), false).is_some()
                        })
                    });
                if !all_extractable {
                    supported = false;
                    return Ok(TreeNodeRecursion::Stop);
                }
            }
            // All items in `in_list.list()` are verified `Literal`s. Skip visiting
            // `InListExpr::children()`, which allocates a `Vec` of `1 + list.len()` refs.
            return Ok(TreeNodeRecursion::Jump);
        } else if node.is::<HashTableLookupExpr>() {
            // Eligible single-column `HashTableLookupExpr`s are already converted to
            // `TermPredicateQuery` and replaced with `lit(true)` by `try_dynamic_filter_pushdown`
            // (unless disabled by `paradedb.hash_join_filter_pushdown`). Remaining lookups (e.g.
            // multi-column composite keys, lookups nested under `OR`, or when predicate pushdown is
            // disabled) can only run in `PreFilter` on non-string columns because string fast
            // fields carry segment-local `UInt64` ordinals rather than `Utf8View` values here.
            let mut is_numeric = true;
            let mut lookup_columns = Vec::new();

            // We manually inspect the subtree to check the data types of the columns it uses
            node.apply(|sub_node| {
                if let Some(col) = sub_node.downcast_ref::<Column>() {
                    let idx = check_column_index(col, schema)?;
                    if is_string_like_field(schema.field(idx)) {
                        is_numeric = false;
                        return Ok(TreeNodeRecursion::Stop);
                    }
                    lookup_columns.push(idx);
                }
                Ok(TreeNodeRecursion::Continue)
            })?;

            if !is_numeric {
                supported = false;
                return Ok(TreeNodeRecursion::Stop);
            }

            required_columns.extend(lookup_columns);

            // We tell DataFusion's main traversal loop to skip visiting
            // the children of this HashTableLookupExpr, as the child is likely
            // an internal DataFusion hashing node that isn't on our allowlist.
            return Ok(TreeNodeRecursion::Jump);
        } else {
            // Any other node type (e.g. CAST, LIKE, UDFs) blocks the expression from pre-filtering
            supported = false;
            return Ok(TreeNodeRecursion::Stop);
        }

        Ok(TreeNodeRecursion::Continue)
    })?;
    Ok(supported)
}

/// Attempts to rewrite a binary expression involving a String/Bytes column and a Literal
/// into an equivalent expression over segment-local ordinals.
fn try_rewrite_binary(
    binary: &BinaryExpr,
    ffhelper: &FFHelper,
    segment_ord: SegmentOrdinal,
    schema: &SchemaRef,
) -> datafusion::error::Result<Option<Arc<dyn PhysicalExpr>>> {
    let left_col = binary.left().downcast_ref::<Column>();
    let right_lit = binary.right().downcast_ref::<Literal>();

    if let (Some(col), Some(lit)) = (left_col, right_lit) {
        return rewrite_col_op_lit(col, binary.op(), lit, ffhelper, segment_ord, schema);
    }

    let left_lit = binary.left().downcast_ref::<Literal>();
    let right_col = binary.right().downcast_ref::<Column>();

    if let (Some(lit), Some(col)) = (left_lit, right_col)
        && let Some(flipped_op) = flip_operator(binary.op())
    {
        return rewrite_col_op_lit(col, &flipped_op, lit, ffhelper, segment_ord, schema);
    }

    Ok(None)
}

/// The dictionary term a literal compares as. A `uuid` literal is its 16 bytes, which a text
/// dictionary (`uuid_as_text`) stores as text.
fn extract_bytes_from_scalar(
    scalar: &ScalarValue,
    uuid_as_text: bool,
) -> Option<Option<Cow<'_, [u8]>>> {
    match scalar {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => Some(Some(Cow::Borrowed(s.as_bytes()))),
        ScalarValue::Binary(Some(b))
        | ScalarValue::LargeBinary(Some(b))
        | ScalarValue::BinaryView(Some(b)) => Some(Some(Cow::Borrowed(b.as_slice()))),
        ScalarValue::FixedSizeBinary(UUID_BYTE_WIDTH, Some(b)) if uuid_as_text => {
            Some(Some(Cow::Owned(uuid_bytes_to_term(b)?.into_bytes())))
        }
        ScalarValue::FixedSizeBinary(UUID_BYTE_WIDTH, Some(b)) => {
            Some(Some(Cow::Borrowed(b.as_slice())))
        }

        ScalarValue::Utf8(None)
        | ScalarValue::LargeUtf8(None)
        | ScalarValue::Utf8View(None)
        | ScalarValue::Binary(None)
        | ScalarValue::LargeBinary(None)
        | ScalarValue::BinaryView(None)
        | ScalarValue::FixedSizeBinary(UUID_BYTE_WIDTH, None) => Some(None),

        _ => None,
    }
}

/// Attempts to rewrite a String/Bytes `col [NOT] IN (...)` expression into an equivalent
/// `InListExpr` over segment-local `UInt64` term ordinals (backed by DataFusion's pre-built
/// `StaticFilter` hash set).
fn try_rewrite_in_list(
    in_list: &InListExpr,
    ffhelper: &FFHelper,
    segment_ord: SegmentOrdinal,
    schema: &SchemaRef,
) -> datafusion::error::Result<Option<Arc<dyn PhysicalExpr>>> {
    let col = match in_list.expr().downcast_ref::<Column>() {
        Some(col) => col,
        None => return Ok(None),
    };
    let ff_index = check_column_index(col, schema)?;
    let ff_type = ffhelper.column(segment_ord, ff_index);

    let dict = match ff_type {
        FFType::Text(c) => c.dictionary(),
        FFType::Bytes(c) => c.dictionary(),
        // No column in this segment, so the row's value is NULL and so is any comparison
        // with it. A native evaluation would see the `Null`-typed placeholder array instead
        // and reject the comparison.
        FFType::Junk => return Ok(Some(Arc::new(Literal::new(ScalarValue::Boolean(None))))),
        _ => return Ok(None), // Not a string/bytes column. Leave for native DataFusion eval
    };

    let mut ordinals = Vec::with_capacity(in_list.list().len());

    for lit_expr in in_list.list() {
        let lit = match lit_expr.downcast_ref::<Literal>() {
            Some(lit) => lit,
            None => return Ok(None),
        };
        let uuid_as_text = matches!(ff_type, FFType::Text(_));
        let term = match extract_bytes_from_scalar(lit.value(), uuid_as_text) {
            Some(Some(b)) => b,
            Some(None) => {
                // Push None to preserve 3VL semantics when a NULL is in the IN list
                ordinals.push(None);
                continue;
            }
            None => return Ok(None), // Early abort if non-string literal is found
        };
        let bytes: &[u8] = &term;

        // Terms absent from this segment's dictionary map to `NULL_TERM_ORDINAL` (a sentinel
        // ordinal that no non-null row in the segment can hold) rather than `None`, which
        // would falsely introduce SQL `NULL` 3VL semantics into `NOT IN`.
        let target_ord = dict
            .term_ord(bytes)
            .map_err(|e| {
                datafusion::error::DataFusionError::Execution(format!("Tantivy dict error: {}", e))
            })?
            .unwrap_or(NULL_TERM_ORDINAL);
        ordinals.push(Some(target_ord));
    }

    // Convert the raw vector directly into an Arrow array
    let array = Arc::new(UInt64Array::from(ordinals)) as Arc<dyn Array>;
    let new_col_expr = Arc::new(col.clone()) as Arc<dyn PhysicalExpr>;

    // The rewritten column carries term ordinals, so the validation schema must
    // declare it as `UInt64` to match the ordinal array we just built.
    let mut ord_fields: Vec<Field> = schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    ord_fields[ff_index] = Field::new(
        schema.field(ff_index).name(),
        DataType::UInt64,
        schema.field(ff_index).is_nullable(),
    );
    let ord_schema = Schema::new(ord_fields);
    let new_in_list =
        InListExpr::try_new_from_array(new_col_expr, array, in_list.negated(), &ord_schema)
            .map_err(|e| {
                datafusion::error::DataFusionError::Execution(format!(
                    "try_new_from_array failed: {}",
                    e
                ))
            })?;

    Ok(Some(Arc::new(new_in_list)))
}

/// Rewrites `Column op Literal` to `Column(UInt64) op Literal(UInt64)` if the column is a string type.
fn rewrite_col_op_lit(
    col: &Column,
    op: &Operator,
    lit: &Literal,
    ffhelper: &FFHelper,
    segment_ord: SegmentOrdinal,
    schema: &SchemaRef,
) -> datafusion::error::Result<Option<Arc<dyn PhysicalExpr>>> {
    let ff_index = check_column_index(col, schema)?;
    let ff_type = ffhelper.column(segment_ord, ff_index);

    let uuid_as_text = matches!(ff_type, FFType::Text(_));
    let term = match extract_bytes_from_scalar(lit.value(), uuid_as_text) {
        Some(Some(b)) => b,
        Some(None) => return Ok(Some(Arc::new(Literal::new(ScalarValue::Boolean(None))))),
        None => return Ok(None), // Not a string/bytes literal. Leave for native DataFusion eval over numerics.
    };
    let bytes: &[u8] = &term;

    let dict = match ff_type {
        FFType::Text(c) => c.dictionary(),
        FFType::Bytes(c) => c.dictionary(),
        // No column in this segment, so the row's value is NULL and so is any comparison
        // with it. A native evaluation would see the `Null`-typed placeholder array instead
        // and reject the comparison.
        FFType::Junk => return Ok(Some(Arc::new(Literal::new(ScalarValue::Boolean(None))))),
        _ => return Ok(None), // Not a string/bytes column. Leave for native DataFusion eval over numerics.
    };

    if op == &Operator::NotEq {
        let ord_opt = dict.term_ord(bytes).map_err(|e| {
            datafusion::error::DataFusionError::Execution(format!("Tantivy dict error: {}", e))
        })?;
        // If the term does not exist, all non-null values match.
        // We use NULL_TERM_ORDINAL to represent an ordinal that does not exist in the data.
        let target_ord = ord_opt.unwrap_or(NULL_TERM_ORDINAL);

        let col_expr = Arc::new(col.clone()) as Arc<dyn PhysicalExpr>;
        let lit_expr =
            Arc::new(Literal::new(ScalarValue::UInt64(Some(target_ord)))) as Arc<dyn PhysicalExpr>;
        return Ok(Some(
            Arc::new(BinaryExpr::new(col_expr, Operator::NotEq, lit_expr)) as Arc<dyn PhysicalExpr>,
        ));
    }

    // Convert string bounds to native string bounds.
    let (lower, upper) = match op {
        Operator::Lt => (Bound::Unbounded, Bound::Excluded(bytes)),
        Operator::LtEq => (Bound::Unbounded, Bound::Included(bytes)),
        Operator::Gt => (Bound::Excluded(bytes), Bound::Unbounded),
        Operator::GtEq => (Bound::Included(bytes), Bound::Unbounded),
        Operator::Eq => (Bound::Included(bytes), Bound::Included(bytes)),
        _ => return Ok(None),
    };

    // Lookup ordinal bounds.
    let (lo_ord, hi_ord) = dict.term_bounds_to_ord(lower, upper).map_err(|e| {
        datafusion::error::DataFusionError::Execution(format!("Tantivy dict error: {}", e))
    })?;

    // The Column must point to the correct index in our mock RecordBatch
    let col_expr = Arc::new(col.clone()) as Arc<dyn PhysicalExpr>;

    let mut exprs = Vec::new();
    match lo_ord {
        Bound::Included(ord) => {
            let lit_expr =
                Arc::new(Literal::new(ScalarValue::UInt64(Some(ord)))) as Arc<dyn PhysicalExpr>;
            exprs.push(
                Arc::new(BinaryExpr::new(col_expr.clone(), Operator::GtEq, lit_expr))
                    as Arc<dyn PhysicalExpr>,
            );
        }
        Bound::Excluded(ord) => {
            let lit_expr =
                Arc::new(Literal::new(ScalarValue::UInt64(Some(ord)))) as Arc<dyn PhysicalExpr>;
            exprs.push(
                Arc::new(BinaryExpr::new(col_expr.clone(), Operator::Gt, lit_expr))
                    as Arc<dyn PhysicalExpr>,
            );
        }
        Bound::Unbounded => {}
    }

    match hi_ord {
        Bound::Included(ord) => {
            let lit_expr =
                Arc::new(Literal::new(ScalarValue::UInt64(Some(ord)))) as Arc<dyn PhysicalExpr>;
            exprs.push(
                Arc::new(BinaryExpr::new(col_expr.clone(), Operator::LtEq, lit_expr))
                    as Arc<dyn PhysicalExpr>,
            );
        }
        Bound::Excluded(ord) => {
            let lit_expr =
                Arc::new(Literal::new(ScalarValue::UInt64(Some(ord)))) as Arc<dyn PhysicalExpr>;
            exprs.push(
                Arc::new(BinaryExpr::new(col_expr.clone(), Operator::Lt, lit_expr))
                    as Arc<dyn PhysicalExpr>,
            );
        }
        Bound::Unbounded => {}
    }

    if exprs.is_empty() {
        // Condition represents the entire dictionary range.
        Ok(Some(Arc::new(Literal::new(ScalarValue::Boolean(Some(
            true,
        ))))))
    } else if exprs.len() == 1 {
        Ok(Some(exprs.into_iter().next().unwrap()))
    } else {
        // Map exact bounds (lo_ord AND hi_ord) via AND
        Ok(Some(Arc::new(BinaryExpr::new(
            exprs[0].clone(),
            Operator::And,
            exprs[1].clone(),
        ))))
    }
}

/// Flips a comparison operator so that `Literal op Column` becomes `Column flipped_op Literal`.
fn flip_operator(op: &Operator) -> Option<Operator> {
    match op {
        Operator::Lt => Some(Operator::Gt),
        Operator::LtEq => Some(Operator::GtEq),
        Operator::Gt => Some(Operator::Lt),
        Operator::GtEq => Some(Operator::LtEq),
        Operator::Eq => Some(Operator::Eq),
        Operator::NotEq => Some(Operator::NotEq),
        _ => None,
    }
}

fn extract_physical_scalar_value(expr: &Arc<dyn PhysicalExpr>) -> Option<ScalarValue> {
    if let Some(lit) = expr.downcast_ref::<Literal>() {
        return Some(lit.value().clone());
    }
    None
}

fn extract_pushdown_candidates<'a>(
    expr: &'a Arc<dyn PhysicalExpr>,
    in_lists: &mut Vec<&'a Arc<dyn PhysicalExpr>>,
    hash_lookups: &mut Vec<&'a Arc<dyn PhysicalExpr>>,
) {
    if expr.is::<InListExpr>() {
        in_lists.push(expr);
    } else if expr.is::<HashTableLookupExpr>() {
        hash_lookups.push(expr);
    } else if let Some(binary) = expr.downcast_ref::<BinaryExpr>()
        && matches!(binary.op(), Operator::And)
    {
        extract_pushdown_candidates(binary.left(), in_lists, hash_lookups);
        extract_pushdown_candidates(binary.right(), in_lists, hash_lookups);
    }
}

/// Tantivy [`TermPredicate`] adapter around a single-column DataFusion membership expression
/// ([`HashTableLookupExpr`] or fallback [`InListExpr`]).
///
/// Evaluates the remapped expression over a 1-column `RecordBatch` carrying the scan schema's
/// exact Arrow `DataType` so DataFusion's type-sensitive hashing (`Utf8View` inlined views vs
/// `Utf8`, `ArrayMap` integer offsets) matches `HashJoinExec`.
struct ExprTermPredicate {
    expr: Arc<dyn PhysicalExpr>,
    batch_schema: SchemaRef,
    probe_data_type: DataType,
}

impl std::fmt::Debug for ExprTermPredicate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExprTermPredicate")
            .field("expr", &self.expr)
            .field("probe_data_type", &self.probe_data_type)
            .finish()
    }
}

impl ExprTermPredicate {
    fn evaluate_array(&self, array: ArrayRef, num_rows: usize, out: &mut [TinySet]) {
        debug_assert_eq!(array.data_type(), &self.probe_data_type);
        let options = RecordBatchOptions::new().with_row_count(Some(num_rows));
        let batch = RecordBatch::try_new_with_options(
            Arc::clone(&self.batch_schema),
            vec![array],
            &options,
        )
        .expect("ExprTermPredicate batch schema must match array type and row count");

        let result = self
            .expr
            .evaluate(&batch)
            .and_then(|cv| cv.into_array(num_rows))
            .expect("ExprTermPredicate expression evaluation must succeed");

        let bool_arr = result
            .as_any()
            .downcast_ref::<BooleanArray>()
            .expect("ExprTermPredicate expression must produce a BooleanArray");

        if bool_arr.null_count() == 0 {
            let chunks = bool_arr.values().bit_chunks();
            for (dst, word) in out.iter_mut().zip(chunks.iter()) {
                *dst = TinySet::deserialize(word.to_le_bytes());
            }
            if chunks.remainder_len() > 0 {
                out[chunks.iter().len()] =
                    TinySet::deserialize(chunks.remainder_bits().to_le_bytes());
            }
        } else {
            for i in 0..num_rows {
                if bool_arr.is_valid(i) && bool_arr.value(i) {
                    out[i / 64].insert_mut((i % 64) as u32);
                }
            }
        }
    }
}

impl TermPredicate for ExprTermPredicate {
    fn filter_bytes(&self, data: &[u8], offsets: &[u32], out: &mut [TinySet]) {
        let num_rows = offsets.len().saturating_sub(1);
        if num_rows == 0 {
            return;
        }
        // `resolve_predicate_substrates` restricts bytes/string columns to the types
        // emitted by `SearchFieldType::arrow_data_type` (`BinaryView`, `FixedSizeBinary` for a
        // `uuid`, and `Utf8View`).
        let term = |i: usize| &data[offsets[i] as usize..offsets[i + 1] as usize];
        let array: ArrayRef = if matches!(self.probe_data_type, DataType::BinaryView) {
            Arc::new(BinaryViewArray::from_iter_values((0..num_rows).map(term)))
        } else if matches!(self.probe_data_type, DataType::FixedSizeBinary(_)) {
            let width = UUID_BYTE_WIDTH as usize;
            let terms = &data[offsets[0] as usize..offsets[num_rows] as usize];
            // A text UUID takes 36 bytes, so the batch size distinguishes the two layouts.
            let values = if terms.len() == num_rows * width {
                terms.to_vec()
            } else {
                let mut values = Vec::with_capacity(num_rows * width);
                for i in 0..num_rows {
                    values.extend_from_slice(
                        &uuid_term_to_bytes(term(i)).expect("a uuid column holds only uuid terms"),
                    );
                }
                values
            };
            Arc::new(
                FixedSizeBinaryArray::try_new(UUID_BYTE_WIDTH, Buffer::from(values), None)
                    .expect("every uuid value is UUID_BYTE_WIDTH bytes"),
            )
        } else {
            let mut views = Vec::with_capacity(num_rows);
            for i in 0..num_rows {
                let s = std::str::from_utf8(term(i))
                    .expect("Tantivy Str dictionary entry must be valid UTF-8");
                views.push(s);
            }
            Arc::new(StringViewArray::from_iter_values(views))
        };
        self.evaluate_array(array, num_rows, out);
    }

    fn filter_monotonic_u64s(&self, col_type: ColumnType, values: &[u64], out: &mut [TinySet]) {
        let num_rows = values.len();
        if num_rows == 0 {
            return;
        }
        // `WhichFastField::arrow_data_type` / `SearchFieldType::arrow_data_type` widens all
        // integer and float scan columns to 64-bit (`Int64`, `UInt64`, `Float64`) and all
        // datetime columns to `Timestamp(Microsecond, None)`, so narrow numeric types never
        // appear in `self.probe_data_type`.
        let array: ArrayRef = match (col_type, &self.probe_data_type) {
            (ColumnType::I64, DataType::Timestamp(TimeUnit::Microsecond, None)) => {
                Arc::new(TimestampMicrosecondArray::from_iter_values(
                    values
                        .iter()
                        .map(|&v| <i64 as MonotonicallyMappableToU64>::from_u64(v)),
                ))
            }
            (ColumnType::I64, DataType::Int64) => Arc::new(Int64Array::from_iter_values(
                values
                    .iter()
                    .map(|&v| <i64 as MonotonicallyMappableToU64>::from_u64(v)),
            )),
            (ColumnType::U64, DataType::UInt64) => {
                Arc::new(UInt64Array::from_iter_values(values.iter().copied()))
            }
            (ColumnType::F64, DataType::Float64) => Arc::new(Float64Array::from_iter_values(
                values
                    .iter()
                    .map(|&v| <f64 as MonotonicallyMappableToU64>::from_u64(v)),
            )),
            (ColumnType::Bool, DataType::Boolean) => {
                Arc::new(BooleanArray::from_iter(values.iter().map(|&v| {
                    Some(<bool as MonotonicallyMappableToU64>::from_u64(v))
                })))
            }
            (ColumnType::DateTime, DataType::Timestamp(TimeUnit::Microsecond, None)) => Arc::new(
                TimestampMicrosecondArray::from_iter_values(values.iter().map(|&v| {
                    datetime_to_pg_micros(
                        <tantivy::DateTime as MonotonicallyMappableToU64>::from_u64(v),
                    )
                })),
            ),
            _ => unreachable!("unsupported (ColumnType, DataType) pair in ExprTermPredicate"),
        };
        self.evaluate_array(array, num_rows, out);
    }

    fn probe_cost(&self) -> ProbeCost {
        // Each invocation allocates a 1-column Arrow `RecordBatch` and dispatches into
        // DataFusion's vectorized `PhysicalExpr::evaluate`. Setting `setup` above
        // `ProbeCost::BATCH_SETUP_THRESHOLD` ensures Tantivy batches probes through
        // `seek_danger_batch` / `BatchFilteredScorer` and defers evaluation past WAND/MaxScore
        // score pruning.
        ProbeCost::new(ProbeSetupCost(300), ProbePerDocCost(10))
    }
}

/// Extracts optional tightest `[lower, upper]` `Term` bounds on `col` from top-level `AND`
/// conjuncts (such as the `col >= min AND col <= max` bounds published alongside
/// `HashTableLookupExpr` by `HashJoinExec`).
fn extract_conjunct_term_bounds(
    expr: &Arc<dyn PhysicalExpr>,
    col: &Column,
    field_type: &crate::schema::SearchFieldType,
    tantivy_field: tantivy::schema::Field,
    tantivy_field_type: &FieldType,
    index_created_by_version: Option<crate::api::version::Version>,
) -> BoundsRange<Term> {
    if let FieldType::Date(opts) = tantivy_field_type
        && opts.get_precision() != DATE_TIME_PRECISION_INDEXED
    {
        return BoundsRange::new(Bound::Unbounded, Bound::Unbounded);
    }

    struct ConjunctBoundsVisitor<'a> {
        col: &'a Column,
        field_type: &'a crate::schema::SearchFieldType,
        tantivy_field: tantivy::schema::Field,
        tantivy_field_type: &'a FieldType,
        index_created_by_version: Option<crate::api::version::Version>,
        bounds: BoundsRange<Term>,
    }

    impl ConjunctBoundsVisitor<'_> {
        fn visit(&mut self, node: &Arc<dyn PhysicalExpr>) {
            let Some(binary) = node.downcast_ref::<BinaryExpr>() else {
                return;
            };
            if matches!(binary.op(), Operator::And) {
                self.visit(binary.left());
                self.visit(binary.right());
                return;
            }

            let (col, op, lit) = if let (Some(c), Some(l)) = (
                binary.left().downcast_ref::<Column>(),
                binary.right().downcast_ref::<Literal>(),
            ) {
                (c, *binary.op(), l)
            } else if let (Some(l), Some(c), Some(flipped)) = (
                binary.left().downcast_ref::<Literal>(),
                binary.right().downcast_ref::<Column>(),
                flip_operator(binary.op()),
            ) {
                (c, flipped, l)
            } else {
                return;
            };

            if col.index() != self.col.index()
                || col.name() != self.col.name()
                || lit.value().is_null()
            {
                return;
            }
            let Some(owned) = PdbOwnedValue::from_execution_scalar(lit.value(), self.field_type)
            else {
                return;
            };
            let (lower_val, upper_val) = match op {
                Operator::GtEq => {
                    canonicalize_f64_zero_bounds(Bound::Included(owned), Bound::Unbounded)
                }
                Operator::Gt => {
                    canonicalize_f64_zero_bounds(Bound::Excluded(owned), Bound::Unbounded)
                }
                Operator::LtEq => {
                    canonicalize_f64_zero_bounds(Bound::Unbounded, Bound::Included(owned))
                }
                Operator::Lt => {
                    canonicalize_f64_zero_bounds(Bound::Unbounded, Bound::Excluded(owned))
                }
                Operator::Eq => canonicalize_f64_zero_bounds(
                    Bound::Included(owned.clone()),
                    Bound::Included(owned),
                ),
                _ => return,
            };
            let to_term_bound = |bound: Bound<PdbOwnedValue>| -> Option<Bound<Term>> {
                match bound {
                    Bound::Unbounded => Some(Bound::Unbounded),
                    Bound::Included(v) => value_to_term(
                        self.tantivy_field,
                        &v,
                        self.tantivy_field_type,
                        None,
                        None,
                        self.index_created_by_version,
                    )
                    .ok()
                    .flatten()
                    .map(Bound::Included),
                    Bound::Excluded(v) => value_to_term(
                        self.tantivy_field,
                        &v,
                        self.tantivy_field_type,
                        None,
                        None,
                        self.index_created_by_version,
                    )
                    .ok()
                    .flatten()
                    .map(Bound::Excluded),
                }
            };
            let (Some(lower_term), Some(upper_term)) =
                (to_term_bound(lower_val), to_term_bound(upper_val))
            else {
                return;
            };

            let tighten_lo = |current: &mut Bound<Term>, candidate: Bound<Term>| {
                let replace = match (&*current, &candidate) {
                    (Bound::Unbounded, _) => true,
                    (Bound::Included(cur), Bound::Included(cand)) => {
                        cand.serialized_value_bytes() > cur.serialized_value_bytes()
                    }
                    (Bound::Included(cur), Bound::Excluded(cand)) => {
                        cand.serialized_value_bytes() >= cur.serialized_value_bytes()
                    }
                    (Bound::Excluded(cur), Bound::Included(cand)) => {
                        cand.serialized_value_bytes() > cur.serialized_value_bytes()
                    }
                    (Bound::Excluded(cur), Bound::Excluded(cand)) => {
                        cand.serialized_value_bytes() > cur.serialized_value_bytes()
                    }
                    (_, Bound::Unbounded) => false,
                };
                if replace {
                    *current = candidate;
                }
            };
            let tighten_hi = |current: &mut Bound<Term>, candidate: Bound<Term>| {
                let replace = match (&*current, &candidate) {
                    (Bound::Unbounded, _) => true,
                    (Bound::Included(cur), Bound::Included(cand)) => {
                        cand.serialized_value_bytes() < cur.serialized_value_bytes()
                    }
                    (Bound::Included(cur), Bound::Excluded(cand)) => {
                        cand.serialized_value_bytes() <= cur.serialized_value_bytes()
                    }
                    (Bound::Excluded(cur), Bound::Included(cand)) => {
                        cand.serialized_value_bytes() < cur.serialized_value_bytes()
                    }
                    (Bound::Excluded(cur), Bound::Excluded(cand)) => {
                        cand.serialized_value_bytes() < cur.serialized_value_bytes()
                    }
                    (_, Bound::Unbounded) => false,
                };
                if replace {
                    *current = candidate;
                }
            };

            tighten_lo(&mut self.bounds.lower_bound, lower_term);
            tighten_hi(&mut self.bounds.upper_bound, upper_term);
        }
    }

    let mut visitor = ConjunctBoundsVisitor {
        col,
        field_type,
        tantivy_field,
        tantivy_field_type,
        index_created_by_version,
        bounds: BoundsRange::new(Bound::Unbounded, Bound::Unbounded),
    };
    visitor.visit(expr);
    visitor.bounds
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PredicateSubstrates {
    has_fast_field: bool,
    exact_postings: ExactPostings,
}

struct ResolvedPushdownColumn<'a> {
    scan_field: &'a Field,
    search_field: crate::schema::SearchField,
    tantivy_field: tantivy::schema::Field,
    tantivy_field_type: &'a FieldType,
}

/// Validates that `col` maps to an eager, non-list column in `scan_schema` backed by an existing
/// Tantivy field in `schema`.
fn resolve_pushdown_column<'a>(
    col: &Column,
    scan_schema: &'a Schema,
    schema: &'a crate::schema::SearchIndexSchema,
) -> Option<ResolvedPushdownColumn<'a>> {
    let scan_field = scan_schema.fields().get(col.index())?;
    if scan_field.name() != col.name()
        || is_deferred_field(scan_field)
        || matches!(
            scan_field.data_type(),
            DataType::List(_) | DataType::LargeList(_) | DataType::FixedSizeList(..)
        )
    {
        return None;
    }

    let search_field = schema.search_field(col.name())?;
    let tantivy_schema = schema.tantivy_schema();
    let tantivy_field = tantivy_schema.get_field(col.name()).ok()?;
    let tantivy_field_type = tantivy_schema.get_field_entry(tantivy_field).field_type();
    Some(ResolvedPushdownColumn {
        scan_field,
        search_field,
        tantivy_field,
        tantivy_field_type,
    })
}

/// Checks whether `probe_data_type`, `search_field`, and `tantivy_field_type` store identical
/// raw values in Tantivy (without lossy normalization, facet `\0` encoding, IPv6 mapping, or
/// JSON path prefixes) and returns the usable fast-field / exact-postings substrates when at
/// least one can evaluate [`ExprTermPredicate`].
///
/// Only the 8 scalar Arrow types emitted by `SearchFieldType::arrow_data_type` (`Int64`,
/// `UInt64`, `Float64`, `Boolean`, `Timestamp(Microsecond, None)`, `Utf8View`, `BinaryView`,
/// `FixedSizeBinary`)
/// are matched here because eager named scan columns never carry narrower numeric or non-view
/// string/binary Arrow types.
fn resolve_predicate_substrates(
    probe_data_type: &DataType,
    search_field: &crate::schema::SearchField,
    tantivy_field_type: &FieldType,
) -> Option<PredicateSubstrates> {
    use crate::schema::SearchFieldType;

    let (has_exact_fast_field, exact_postings) = match tantivy_field_type {
        FieldType::I64(opts)
            if matches!(
                search_field.field_type(),
                SearchFieldType::I64(_) | SearchFieldType::Numeric64(..)
            ) && matches!(
                probe_data_type,
                DataType::Int64 | DataType::Timestamp(TimeUnit::Microsecond, None)
            ) =>
        {
            (
                opts.is_fast(),
                if opts.is_indexed() {
                    ExactPostings::Available
                } else {
                    ExactPostings::Unavailable
                },
            )
        }
        FieldType::U64(opts)
            if matches!(search_field.field_type(), SearchFieldType::U64(_))
                && matches!(probe_data_type, DataType::UInt64) =>
        {
            (
                opts.is_fast(),
                if opts.is_indexed() {
                    ExactPostings::Available
                } else {
                    ExactPostings::Unavailable
                },
            )
        }
        FieldType::F64(opts)
            if matches!(search_field.field_type(), SearchFieldType::F64(_))
                && matches!(probe_data_type, DataType::Float64) =>
        {
            (
                opts.is_fast(),
                if opts.is_indexed() {
                    ExactPostings::Available
                } else {
                    ExactPostings::Unavailable
                },
            )
        }
        FieldType::Bool(opts)
            if matches!(search_field.field_type(), SearchFieldType::Bool(_))
                && matches!(probe_data_type, DataType::Boolean) =>
        {
            (
                opts.is_fast(),
                if opts.is_indexed() {
                    ExactPostings::Available
                } else {
                    ExactPostings::Unavailable
                },
            )
        }
        FieldType::Date(opts)
            if matches!(search_field.field_type(), SearchFieldType::Date(_))
                && matches!(
                    probe_data_type,
                    DataType::Timestamp(TimeUnit::Microsecond, None)
                ) =>
        {
            (
                opts.is_fast(),
                if opts.is_indexed() && opts.get_precision() == DATE_TIME_PRECISION_INDEXED {
                    ExactPostings::Available
                } else {
                    ExactPostings::Unavailable
                },
            )
        }
        FieldType::Bytes(opts)
            if (search_field.is_numeric_bytes()
                && matches!(probe_data_type, DataType::BinaryView))
                || (matches!(search_field.field_type(), SearchFieldType::UuidBytes(_))
                    && *probe_data_type == search_field.field_type().arrow_data_type()) =>
        {
            (
                opts.is_fast(),
                if opts.is_indexed() {
                    ExactPostings::Available
                } else {
                    ExactPostings::Unavailable
                },
            )
        }
        FieldType::Str(opts)
            if matches!(
                search_field.field_type(),
                SearchFieldType::Text(_)
                    | SearchFieldType::Tokenized(..)
                    | SearchFieldType::Uuid(_)
            ) && *probe_data_type == search_field.field_type().arrow_data_type() =>
        {
            // Reject normalized fast fields (e.g. `citext` or `normalizer=lowercase`):
            // `TermSetWeight` reads the `StrColumn` dictionary directly, which would
            // hash lowercased strings rather than the scan's raw values.
            if opts.is_fast() && !opts.has_raw_fast_field() {
                return None;
            }
            let raw_postings = if opts.get_indexing_options().is_some() && search_field.is_keyword()
            {
                ExactPostings::Available
            } else {
                ExactPostings::Unavailable
            };
            (opts.is_fast(), raw_postings)
        }
        _ => return None,
    };

    if !has_exact_fast_field && exact_postings == ExactPostings::Unavailable {
        return None;
    }
    Some(PredicateSubstrates {
        has_fast_field: has_exact_fast_field,
        exact_postings,
    })
}

/// Checks whether `try_convert_in_list_to_query` can convert an `InListExpr` on this column into
/// a `TermSetQuery`, and whether the resulting `TermSetWeight` will report `uses_fast_fields()`.
fn resolve_in_list_substrates(
    probe_data_type: &DataType,
    search_field: &crate::schema::SearchField,
    tantivy_field_type: &FieldType,
) -> Option<PredicateSubstrates> {
    if search_field.is_text() && !search_field.is_keyword() {
        return None;
    }
    if !PdbOwnedValue::supports_execution_data_type(probe_data_type, &search_field.field_type()) {
        return None;
    }
    let has_fast_field = match tantivy_field_type {
        FieldType::U64(opts)
        | FieldType::I64(opts)
        | FieldType::F64(opts)
        | FieldType::Bool(opts) => opts.is_fast(),
        FieldType::Str(_) => {
            search_field.exact_fast_field_for_term_set() == ExactFastField::Available
        }
        FieldType::Bytes(opts) if search_field.is_uuid_bytes() => opts.is_fast(),
        _ => return None,
    };
    let exact_postings = if tantivy_field_type.is_indexed() {
        ExactPostings::Available
    } else {
        ExactPostings::Unavailable
    };
    if !has_fast_field && exact_postings == ExactPostings::Unavailable {
        return None;
    }
    Some(PredicateSubstrates {
        has_fast_field,
        exact_postings,
    })
}

/// How reliably [`try_dynamic_filter_pushdown`] can push at least one entry in `dynamic_filters`
/// into Tantivy on workers, and whether the resulting `TermSetWeight` uses fast fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DynamicFilterPushdownEligibility {
    /// No dynamic filter is eligible for index pushdown.
    None,
    /// Pushdown depends on runtime build-side cardinality fitting in an `InListExpr` (for example
    /// `HashJoinFilterPushdown::InList`, or a normalized keyword text column under `Auto` where
    /// `TermSetQuery` can push `InListExpr` but `TermPredicateQuery` rejects it).
    Conditional { uses_fast_fields: bool },
    /// At least one dynamic filter is guaranteed to push down regardless of build-side
    /// cardinality (`HashJoinFilterPushdown::Auto` or `Hash`).
    Guaranteed { uses_fast_fields: bool },
}

impl DynamicFilterPushdownEligibility {
    /// Combines pushdown eligibility across multiple dynamic filters on the same scan.
    ///
    /// `BooleanWeight::uses_fast_fields` is true if any pushed sub-weight uses fast fields, so a
    /// guaranteed fast-field filter dominates. Whenever pushdown is only conditional, keep the
    /// conservative (lower `match_fraction`) outcome so routing never under-provisions clusters.
    fn merge(self, other: Self) -> Self {
        use DynamicFilterPushdownEligibility as E;
        match (self, other) {
            (
                E::Guaranteed {
                    uses_fast_fields: true,
                },
                _,
            )
            | (
                _,
                E::Guaranteed {
                    uses_fast_fields: true,
                },
            ) => E::Guaranteed {
                uses_fast_fields: true,
            },
            (
                E::Guaranteed {
                    uses_fast_fields: false,
                },
                _,
            )
            | (
                _,
                E::Guaranteed {
                    uses_fast_fields: false,
                },
            ) => E::Guaranteed {
                uses_fast_fields: false,
            },
            (
                E::Conditional {
                    uses_fast_fields: false,
                },
                _,
            )
            | (
                _,
                E::Conditional {
                    uses_fast_fields: false,
                },
            ) => E::Conditional {
                uses_fast_fields: false,
            },
            (
                E::Conditional {
                    uses_fast_fields: true,
                },
                _,
            )
            | (
                _,
                E::Conditional {
                    uses_fast_fields: true,
                },
            ) => E::Conditional {
                uses_fast_fields: true,
            },
            (E::None, E::None) => E::None,
        }
    }
}

/// Returns `true` if `expr` is or contains at least one [`DynamicFilterPhysicalExpr`].
pub fn contains_dynamic_filter(expr: &Arc<dyn PhysicalExpr>) -> bool {
    expr.exists(|node| Ok(node.is::<DynamicFilterPhysicalExpr>()))
        .unwrap_or(false)
}

/// Replaces every [`DynamicFilterPhysicalExpr`] in `expr` with its current snapshot expression.
pub fn snapshot_dynamic_expr(
    expr: &Arc<dyn PhysicalExpr>,
) -> datafusion::error::Result<Arc<dyn PhysicalExpr>> {
    if let Some(dynamic) = expr.downcast_ref::<DynamicFilterPhysicalExpr>() {
        return dynamic.current();
    }
    Ok(Arc::clone(expr)
        .transform_down(|node| {
            if let Some(dynamic) = node.downcast_ref::<DynamicFilterPhysicalExpr>() {
                return Ok(Transformed::new(
                    dynamic.current()?,
                    true,
                    TreeNodeRecursion::Jump,
                ));
            }
            Ok(Transformed::no(node))
        })?
        .data)
}

/// Returns `true` if `expr` evaluates to `true` unconditionally (either a `true` literal or a
/// top-level `OR` tree containing a `true` literal).
pub fn is_trivially_true_expr(expr: &Arc<dyn PhysicalExpr>) -> bool {
    if let Some(lit) = expr.downcast_ref::<Literal>() {
        return matches!(lit.value(), ScalarValue::Boolean(Some(true)));
    }
    if let Some(bin) = expr.downcast_ref::<BinaryExpr>()
        && matches!(bin.op(), Operator::Or)
    {
        return is_trivially_true_expr(bin.left()) || is_trivially_true_expr(bin.right());
    }
    false
}

fn flatten_or_arms<'a>(expr: &'a Arc<dyn PhysicalExpr>, out: &mut Vec<&'a Arc<dyn PhysicalExpr>>) {
    if let Some(bin) = expr.downcast_ref::<BinaryExpr>()
        && matches!(bin.op(), Operator::Or)
    {
        flatten_or_arms(bin.left(), out);
        flatten_or_arms(bin.right(), out);
        return;
    }
    out.push(expr);
}

fn extract_col_op_lit_for_tantivy<'a>(
    left: &'a Arc<dyn PhysicalExpr>,
    right: &'a Arc<dyn PhysicalExpr>,
    op: Operator,
) -> Option<(&'a Column, Operator, ScalarValue)> {
    if let (Some(col), Some(scalar)) = (
        left.downcast_ref::<Column>(),
        extract_physical_scalar_value(right),
    ) && matches!(
        op,
        Operator::Eq | Operator::Lt | Operator::LtEq | Operator::Gt | Operator::GtEq
    ) {
        return Some((col, op, scalar));
    }
    if let (Some(scalar), Some(col), Some(flipped)) = (
        extract_physical_scalar_value(left),
        right.downcast_ref::<Column>(),
        flip_operator(&op),
    ) && matches!(
        flipped,
        Operator::Eq | Operator::Lt | Operator::LtEq | Operator::Gt | Operator::GtEq
    ) {
        return Some((col, flipped, scalar));
    }
    None
}

/// Returns `true` if a non-dynamic-filter arm of a pushed `RightMark` disjunction (for example a
/// `ScanMode::Tagged` match-tag column, `col IS NULL`, or a fast-field comparison) can be compiled
/// into a Tantivy query by [`try_dynamic_filter_pushdown`].
pub fn is_disjunct_arm_supported_by_scan(
    arm: &Arc<dyn PhysicalExpr>,
    scan_mode: &crate::scan::ScanMode,
    schema: &crate::schema::SearchIndexSchema,
) -> bool {
    if let Some(lit) = arm.downcast_ref::<Literal>() {
        return matches!(lit.value(), ScalarValue::Boolean(Some(_)));
    }
    if let Some(col) = arm.downcast_ref::<Column>() {
        if let crate::scan::ScanMode::Tagged { local_queries, .. } = scan_mode
            && local_queries.iter().any(|tq| tq.tag_name == col.name())
        {
            return true;
        }
        return schema.search_field(col.name()).is_some_and(|field| {
            matches!(field.field_type(), SearchFieldType::Bool(_)) && field.is_fast()
        });
    }
    if let Some(is_null) = arm.downcast_ref::<IsNullExpr>() {
        return is_null.arg().downcast_ref::<Column>().is_some_and(|col| {
            schema
                .tantivy_schema()
                .get_field(col.name())
                .ok()
                .is_some_and(|f| schema.tantivy_schema().get_field_entry(f).is_fast())
        });
    }
    if let Some(is_not_null) = arm.downcast_ref::<IsNotNullExpr>() {
        return is_not_null
            .arg()
            .downcast_ref::<Column>()
            .is_some_and(|col| {
                schema
                    .tantivy_schema()
                    .get_field(col.name())
                    .ok()
                    .is_some_and(|f| schema.tantivy_schema().get_field_entry(f).is_fast())
            });
    }
    if let Some(not) = arm.downcast_ref::<NotExpr>()
        && let Some(is_null) = not.arg().downcast_ref::<IsNullExpr>()
    {
        return is_null.arg().downcast_ref::<Column>().is_some_and(|col| {
            schema
                .tantivy_schema()
                .get_field(col.name())
                .ok()
                .is_some_and(|f| schema.tantivy_schema().get_field_entry(f).is_fast())
        });
    }
    if let Some(bin) = arm.downcast_ref::<BinaryExpr>() {
        match bin.op() {
            Operator::And => {
                return is_disjunct_arm_supported_by_scan(bin.left(), scan_mode, schema)
                    && is_disjunct_arm_supported_by_scan(bin.right(), scan_mode, schema);
            }
            Operator::Eq => {
                if bin
                    .right()
                    .downcast_ref::<Literal>()
                    .is_some_and(|l| matches!(l.value(), ScalarValue::Boolean(Some(true))))
                {
                    return is_disjunct_arm_supported_by_scan(bin.left(), scan_mode, schema);
                }
                if bin
                    .left()
                    .downcast_ref::<Literal>()
                    .is_some_and(|l| matches!(l.value(), ScalarValue::Boolean(Some(true))))
                {
                    return is_disjunct_arm_supported_by_scan(bin.right(), scan_mode, schema);
                }
            }
            _ => {}
        }
        if let Some((col, _, scalar)) =
            extract_col_op_lit_for_tantivy(bin.left(), bin.right(), *bin.op())
        {
            if scalar.is_null() {
                return true;
            }
            let Some(field) = schema.search_field(col.name()) else {
                return false;
            };
            if !field.is_fast() || (field.is_text() && !field.is_keyword()) {
                return false;
            }
            return PdbOwnedValue::from_execution_scalar(&scalar, &field.field_type()).is_some();
        }
    }
    false
}

/// Returns `true` when a non-bare compound dynamic filter (from a `RightMark` `FilterExec`
/// rewrite) is a top-level `OR` disjunction with at least one bare [`DynamicFilterPhysicalExpr`]
/// arm and whose non-dynamic-filter arms all satisfy [`is_disjunct_arm_supported_by_scan`].
///
/// Shared by `PgSearchScanPlan::handle_child_pushdown_filters` and
/// `classify_single_dynamic_filter` so the scan only accepts compound `OR` dynamic filters that
/// query-time index pushdown can compile into Tantivy queries.
pub fn is_compound_dynamic_filter_supported_by_scan(
    expr: &Arc<dyn PhysicalExpr>,
    scan_mode: &crate::scan::ScanMode,
    schema: &crate::schema::SearchIndexSchema,
) -> bool {
    let Some(bin) = expr.downcast_ref::<BinaryExpr>() else {
        return false;
    };
    if !matches!(bin.op(), Operator::Or) || !contains_dynamic_filter(expr) {
        return false;
    }
    let mut arms = Vec::new();
    flatten_or_arms(expr, &mut arms);
    let mut saw_df = false;
    for arm in arms {
        if arm.is::<DynamicFilterPhysicalExpr>() {
            saw_df = true;
        } else if !is_disjunct_arm_supported_by_scan(arm, scan_mode, schema) {
            return false;
        }
    }
    saw_df
}

fn classify_single_dynamic_filter(
    df: &Arc<dyn PhysicalExpr>,
    scan_mode: &crate::scan::ScanMode,
    scan_schema: &Schema,
    schema: &crate::schema::SearchIndexSchema,
    pushdown_mode: crate::gucs::HashJoinFilterPushdown,
) -> DynamicFilterPushdownEligibility {
    use crate::gucs::HashJoinFilterPushdown;

    if !df.is::<DynamicFilterPhysicalExpr>() {
        if let Some(bin) = df.downcast_ref::<BinaryExpr>()
            && matches!(bin.op(), Operator::Or)
            && contains_dynamic_filter(df)
        {
            let mut arms = Vec::new();
            flatten_or_arms(df, &mut arms);
            let mut saw_df = false;
            let mut any_conditional = false;
            let mut any_fast_fields = false;
            for arm in arms {
                if arm.is::<DynamicFilterPhysicalExpr>() {
                    saw_df = true;
                    match classify_single_dynamic_filter(
                        arm,
                        scan_mode,
                        scan_schema,
                        schema,
                        pushdown_mode,
                    ) {
                        DynamicFilterPushdownEligibility::None => {
                            return DynamicFilterPushdownEligibility::None;
                        }
                        DynamicFilterPushdownEligibility::Conditional { uses_fast_fields } => {
                            any_conditional = true;
                            any_fast_fields |= uses_fast_fields;
                        }
                        DynamicFilterPushdownEligibility::Guaranteed { uses_fast_fields } => {
                            any_fast_fields |= uses_fast_fields;
                        }
                    }
                } else if !is_disjunct_arm_supported_by_scan(arm, scan_mode, schema) {
                    return DynamicFilterPushdownEligibility::None;
                }
            }
            if !saw_df {
                return DynamicFilterPushdownEligibility::None;
            }
            return if any_conditional {
                DynamicFilterPushdownEligibility::Conditional {
                    uses_fast_fields: any_fast_fields,
                }
            } else {
                DynamicFilterPushdownEligibility::Guaranteed {
                    uses_fast_fields: any_fast_fields,
                }
            };
        }
        return DynamicFilterPushdownEligibility::None;
    }
    let children = df.children();
    if children.len() != 1 {
        return DynamicFilterPushdownEligibility::None;
    }
    let Some(col) = children[0].downcast_ref::<Column>() else {
        return DynamicFilterPushdownEligibility::None;
    };
    let Some(resolved) = resolve_pushdown_column(col, scan_schema, schema) else {
        return DynamicFilterPushdownEligibility::None;
    };
    let probe_data_type = resolved.scan_field.data_type();

    match pushdown_mode {
        HashJoinFilterPushdown::Off => DynamicFilterPushdownEligibility::None,
        HashJoinFilterPushdown::Hash => resolve_predicate_substrates(
            probe_data_type,
            &resolved.search_field,
            resolved.tantivy_field_type,
        )
        .map_or(DynamicFilterPushdownEligibility::None, |s| {
            DynamicFilterPushdownEligibility::Guaranteed {
                uses_fast_fields: s.has_fast_field,
            }
        }),
        HashJoinFilterPushdown::Auto => {
            if let Some(s) = resolve_predicate_substrates(
                probe_data_type,
                &resolved.search_field,
                resolved.tantivy_field_type,
            ) {
                DynamicFilterPushdownEligibility::Guaranteed {
                    uses_fast_fields: s.has_fast_field,
                }
            } else if let Some(s) = resolve_in_list_substrates(
                probe_data_type,
                &resolved.search_field,
                resolved.tantivy_field_type,
            ) {
                DynamicFilterPushdownEligibility::Conditional {
                    uses_fast_fields: s.has_fast_field,
                }
            } else {
                DynamicFilterPushdownEligibility::None
            }
        }
        HashJoinFilterPushdown::InList => resolve_in_list_substrates(
            probe_data_type,
            &resolved.search_field,
            resolved.tantivy_field_type,
        )
        .map_or(DynamicFilterPushdownEligibility::None, |s| {
            DynamicFilterPushdownEligibility::Conditional {
                uses_fast_fields: s.has_fast_field,
            }
        }),
    }
}

/// Classifies `dynamic_filters` against `scan_schema`, `schema`, and `pushdown_mode` using the
/// same bare-column, Arrow-type, index-compatibility, and GUC rules as
/// [`try_dynamic_filter_pushdown`].
pub fn classify_dynamic_filter_pushdown(
    dynamic_filters: &[Arc<dyn PhysicalExpr>],
    scan_mode: &crate::scan::ScanMode,
    scan_schema: &Schema,
    schema: &crate::schema::SearchIndexSchema,
    pushdown_mode: crate::gucs::HashJoinFilterPushdown,
) -> DynamicFilterPushdownEligibility {
    if pushdown_mode == crate::gucs::HashJoinFilterPushdown::Off {
        return DynamicFilterPushdownEligibility::None;
    }
    let mut combined = DynamicFilterPushdownEligibility::None;
    for df in dynamic_filters {
        combined = combined.merge(classify_single_dynamic_filter(
            df,
            scan_mode,
            scan_schema,
            schema,
            pushdown_mode,
        ));
        if combined
            == (DynamicFilterPushdownEligibility::Guaranteed {
                uses_fast_fields: true,
            })
        {
            break;
        }
    }
    combined
}

/// Extracts the single probe [`Column`] from a [`HashTableLookupExpr`] or non-negated
/// [`InListExpr`] and remaps that column to index `0` for [`ExprTermPredicate`]'s 1-column batch.
///
/// Only bare `Column` probes are accepted (matching `try_convert_in_list_to_query` and
/// `RankJoinRule::leaf_supports_probe_pushdown`): same-family integer joins (`int4 = int8`)
/// already share `DataType::Int64`, while cross-type Postgres join keys (such as `float8 = int4`)
/// arrive as a `CastExpr` or `pdb_eval_expr_*` call over the scan column, so they are rejected.
fn remap_predicate_expr_to_zero(
    expr_arc: &Arc<dyn PhysicalExpr>,
) -> Option<(&Column, Arc<dyn PhysicalExpr>)> {
    let children = expr_arc.children();
    let (probe_expr, rest_children): (&Arc<dyn PhysicalExpr>, &[&Arc<dyn PhysicalExpr>]) =
        if let Some(in_list) = expr_arc.downcast_ref::<InListExpr>() {
            if in_list.negated() || children.is_empty() {
                return None;
            }
            (children[0], &children[1..])
        } else if children.len() == 1 {
            (children[0], &[])
        } else {
            // TODO: Support multi-column composite HashTableLookupExpr pushdown.
            return None;
        };

    let col = probe_expr.downcast_ref::<Column>()?;
    let zero_col: Arc<dyn PhysicalExpr> = Arc::new(Column::new(col.name(), 0));

    let mut new_children = Vec::with_capacity(1 + rest_children.len());
    new_children.push(zero_col);
    new_children.extend(rest_children.iter().map(|c| Arc::clone(c)));
    let remapped_expr = Arc::clone(expr_arc).with_new_children(new_children).ok()?;
    Some((col, remapped_expr))
}

fn try_convert_predicate_to_query(
    expr_arc: &Arc<dyn PhysicalExpr>,
    root_expr: &Arc<dyn PhysicalExpr>,
    scan_schema: &Schema,
    schema: &crate::schema::SearchIndexSchema,
    index_created_by_version: Option<crate::api::version::Version>,
    strategy_sink: Option<Arc<std::sync::atomic::AtomicU8>>,
) -> Option<Box<dyn Query>> {
    let (col, remapped_expr) = remap_predicate_expr_to_zero(expr_arc)?;
    let resolved = resolve_pushdown_column(col, scan_schema, schema)?;
    let probe_data_type = resolved.scan_field.data_type().clone();
    let exact_postings = resolve_predicate_substrates(
        &probe_data_type,
        &resolved.search_field,
        resolved.tantivy_field_type,
    )?
    .exact_postings;

    let batch_schema = Arc::new(Schema::new(vec![Field::new(
        col.name(),
        probe_data_type.clone(),
        true,
    )]));

    let field_type = resolved.search_field.field_type();
    let bounds = if resolved.search_field.stats_order_matches_values() {
        extract_conjunct_term_bounds(
            root_expr,
            col,
            &field_type,
            resolved.tantivy_field,
            resolved.tantivy_field_type,
            index_created_by_version,
        )
    } else {
        BoundsRange::new(Bound::Unbounded, Bound::Unbounded)
    };

    let cfg = TermSetStrategyConfig {
        gallop_enabled: crate::gucs::term_set_gallop_enabled(),
        bitset_max_density_unique: crate::gucs::term_set_bitset_max_density_unique(),
        bitset_max_density_multi: crate::gucs::term_set_bitset_max_density_multi(),
        strategy_sink,
        ..TermSetStrategyConfig::default()
    };

    let predicate = Arc::new(ExprTermPredicate {
        expr: remapped_expr,
        batch_schema,
        probe_data_type,
    });
    // `resolve_predicate_substrates` already rejected non-`"raw"` fast fields on `Str`
    // columns, so `ExactFastField::Available` lets `TermSetWeight` use the raw `StrColumn`
    // dictionary for both `pdb.literal` (`"keyword"` + `"raw"`) and tokenized `TEXT | FAST`
    // columns with `ExactPostings::Unavailable`.
    let pred_query = TermPredicateQuery::new(resolved.tantivy_field, predicate)
        .with_bounds(bounds)
        .with_exact_postings(exact_postings)
        .with_exact_fast_field(ExactFastField::Available)
        .with_strategy_config(cfg);
    Some(Box::new(ConstScoreQuery::new(pred_query, 0.0)))
}

/// Policy for join-derived `InList` predicates whose density exceeds the `BitsetFromPostings`
/// threshold and would fall back to Tantivy's `LinearScan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InListLinearFallback {
    /// Keep the `InListExpr` as a vectorized batch-level `PreFilter` (`build_standard_stream`).
    KeepAsPreFilter,
    /// Push the `TermSetQuery` into the Tantivy reader anyway (`build_lazy_sort_stream`), so
    /// top-K collectors (`TopDocsByVectorSimilarity` / `TopDocs`) only collect join-matching
    /// documents rather than running expanding unfiltered top-K windows.
    PushToIndex,
}

/// Outcome of trying to convert one join-derived `InList` predicate into a `TermSetQuery`.
enum InListPushdown {
    /// AND the converted `TermSetQuery` into the tantivy search.
    Query(Box<dyn Query>),
    /// Not convertible to a `TermSetQuery` (e.g. tokenized text, datetime, or `NumericBytes`);
    /// fall back to [`try_convert_predicate_to_query`] (`TermPredicateQuery`).
    FallbackToPredicate,
    /// Intentionally keep as a batch-level pre-filter (negated, empty, or high-density numeric
    /// `InList` deferred by `InListLinearFallback::KeepAsPreFilter`).
    Keep,
}

fn try_convert_in_list_to_query(
    in_list: &InListExpr,
    schema: &crate::schema::SearchIndexSchema,
    index_created_by_version: Option<crate::api::version::Version>,
    strategy_sink: Option<Arc<std::sync::atomic::AtomicU8>>,
    max_segment_docs: u32,
    sorted_by_field: Option<&str>,
    linear_fallback: InListLinearFallback,
) -> InListPushdown {
    if in_list.negated() || in_list.list().is_empty() {
        return InListPushdown::Keep;
    }

    let Some(col) = in_list.expr().downcast_ref::<Column>() else {
        return InListPushdown::Keep;
    };
    let Some(field) = schema.search_field(col.name()) else {
        return InListPushdown::Keep;
    };

    // On standard unsorted scans (`InListLinearFallback::KeepAsPreFilter`), integrating a
    // numeric `InList` into the Tantivy query only pays when the segments admit an index-driven
    // strategy. Past its density gate `TermSetWeight` falls back to `LinearScan`, a per-candidate
    // fast-field probe inside the scorer. Keeping a dense numeric `InListExpr` as a batch-level
    // `PreFilter` instead evaluates its vectorized `static_filter` hash set over the fast-field
    // batch before heap visibility (`fetch_ctids`) and non-filter column materialization.
    // Keyword text columns (`field.is_text()`), `uuid` bytes columns, fields without a fast
    // representation, and columns the segments are sorted by all push down directly
    // (`TermSetWeight` resolves dictionary ordinals / postings or gallops the sorted column
    // inside the search).
    // On `lazy_sort` scans (`InListLinearFallback::PushToIndex`), leaving the `InList` out of
    // the Tantivy query causes the top-K collector to fill its window with non-matching rows
    // that `PreFilter` then discards, forcing expanding top-K re-queries; always push to the
    // index so the top-K collector filters during collection.
    if linear_fallback == InListLinearFallback::KeepAsPreFilter {
        let linear_fallback_possible = field.is_fast()
            && !field.is_text()
            && !field.is_uuid_bytes()
            && !(crate::gucs::term_set_gallop_enabled() && sorted_by_field == Some(col.name()));
        let density = in_list.list().len() as f64 / max_segment_docs.max(1) as f64;
        if linear_fallback_possible && density > crate::gucs::term_set_bitset_max_density_multi() {
            return InListPushdown::Keep;
        }
    }

    if field.is_text() && !field.is_keyword() {
        return InListPushdown::FallbackToPredicate;
    }

    let field_type = field.field_type();
    let tantivy_schema = schema.tantivy_schema();
    let Ok(tantivy_field) = tantivy_schema.get_field(col.name()) else {
        return InListPushdown::Keep;
    };
    let tantivy_field_type = tantivy_schema.get_field_entry(tantivy_field).field_type();

    let mut terms = Vec::with_capacity(in_list.list().len());
    for expr in in_list.list() {
        let Some(scalar) = extract_physical_scalar_value(expr) else {
            return InListPushdown::FallbackToPredicate;
        };
        if scalar.is_null() {
            continue;
        }
        // Join-derived InList members are Arrow execution values. For
        // Numeric64 that means already-scaled Int64 — do not re-apply scale
        // via from_scalar (see #6158).
        let Some(owned_value) = PdbOwnedValue::from_execution_scalar(&scalar, &field_type) else {
            return InListPushdown::FallbackToPredicate;
        };
        let Ok(matched_terms) = value_to_terms(
            tantivy_field,
            &owned_value,
            tantivy_field_type,
            None,
            None,
            index_created_by_version,
        ) else {
            return InListPushdown::FallbackToPredicate;
        };
        if matched_terms.is_empty() {
            return InListPushdown::FallbackToPredicate;
        }
        terms.extend(matched_terms);
    }
    if terms.is_empty() {
        return InListPushdown::Keep;
    }

    // Build a strategy config from the paradedb.term_set_* GUCs so the
    // dispatch thresholds (gallop kill-switch and first-column bitset
    // density gates) can be tuned in production without a recompile.
    // Defaults mirror `TermSetStrategyConfig::default()` in tantivy;
    // `subsequent_bitset_max_density` stays at the tantivy default via
    // struct update syntax. The optional `strategy_sink` is a per-scan
    // AtomicU8 the planner stores its decision into so EXPLAIN ANALYZE
    // can report which strategy fired.
    let cfg = TermSetStrategyConfig {
        gallop_enabled: crate::gucs::term_set_gallop_enabled(),
        bitset_max_density_unique: crate::gucs::term_set_bitset_max_density_unique(),
        bitset_max_density_multi: crate::gucs::term_set_bitset_max_density_multi(),
        strategy_sink,
        ..TermSetStrategyConfig::default()
    };

    let term_set_query = TermSetQuery::new(terms)
        .with_strategy_config(cfg)
        .with_exact_fast_field(field.exact_fast_field_for_term_set());
    let const_score_query = ConstScoreQuery::new(term_set_query, 0.0);
    InListPushdown::Query(Box::new(const_score_query) as Box<dyn Query>)
}

/// Per-flavor strategy sinks passed into [`try_dynamic_filter_pushdown`].
pub struct DynamicFilterStrategySinks {
    inlist: Option<Arc<std::sync::atomic::AtomicU8>>,
    hash: Option<Arc<std::sync::atomic::AtomicU8>>,
}

impl DynamicFilterStrategySinks {
    pub fn new(
        inlist: Option<Arc<std::sync::atomic::AtomicU8>>,
        hash: Option<Arc<std::sync::atomic::AtomicU8>>,
    ) -> Self {
        Self { inlist, hash }
    }
}

/// Which dynamic-filter flavors were pushed down into the Tantivy query by
/// [`try_dynamic_filter_pushdown`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DynamicFilterPushdownOutcome {
    pub inlist: bool,
    pub hash: bool,
    /// A disjunctive filter (such as `tag OR DF`) was pushed into the Tantivy query (including
    /// when every dynamic-filter arm evaluated to `lit(false)` on an empty build side).
    pub disjunctive: bool,
}

enum DisjunctArmQuery {
    Query(Box<dyn Query>),
    AlwaysFalse,
    AlwaysTrue,
    Unsupported,
}

#[allow(clippy::too_many_arguments)]
fn try_convert_disjunct_arm_to_query(
    arm: &Arc<dyn PhysicalExpr>,
    reader: &crate::index::reader::index::SearchIndexReader,
    scan_mode: &crate::scan::ScanMode,
    scan_schema: &Schema,
    pushdown_mode: crate::gucs::HashJoinFilterPushdown,
    sinks: &DynamicFilterStrategySinks,
    max_segment_docs: u32,
    sorted_by_field: Option<&str>,
    linear_fallback: InListLinearFallback,
    arm_outcome: &mut DynamicFilterPushdownOutcome,
) -> DisjunctArmQuery {
    let schema = reader.schema();
    let index_created_by_version = reader.index_created_by_version();

    if let Some(lit) = arm.downcast_ref::<Literal>() {
        return match lit.value() {
            ScalarValue::Boolean(Some(false)) => DisjunctArmQuery::AlwaysFalse,
            ScalarValue::Boolean(Some(true)) => DisjunctArmQuery::AlwaysTrue,
            _ => DisjunctArmQuery::Unsupported,
        };
    }

    if let Some(dynamic) = arm.downcast_ref::<DynamicFilterPhysicalExpr>() {
        if !dynamic.is_complete() {
            return DisjunctArmQuery::Unsupported;
        }
        let Ok(current_expr) = dynamic.current() else {
            return DisjunctArmQuery::Unsupported;
        };
        if let Some(lit) = current_expr.downcast_ref::<Literal>() {
            return match lit.value() {
                ScalarValue::Boolean(Some(false)) => DisjunctArmQuery::AlwaysFalse,
                ScalarValue::Boolean(Some(true)) => DisjunctArmQuery::AlwaysTrue,
                _ => DisjunctArmQuery::Unsupported,
            };
        }

        let mut extracted_in_lists = Vec::new();
        let mut extracted_hash_lookups = Vec::new();
        extract_pushdown_candidates(
            &current_expr,
            &mut extracted_in_lists,
            &mut extracted_hash_lookups,
        );
        let mut queries: Vec<Box<dyn Query>> = Vec::new();

        if pushdown_mode == crate::gucs::HashJoinFilterPushdown::Hash {
            extracted_hash_lookups.extend(extracted_in_lists);
        } else {
            for in_list_arc in extracted_in_lists {
                let in_list = in_list_arc.downcast_ref::<InListExpr>().unwrap();
                match try_convert_in_list_to_query(
                    in_list,
                    schema,
                    index_created_by_version,
                    sinks.inlist.clone(),
                    max_segment_docs,
                    sorted_by_field,
                    linear_fallback,
                ) {
                    InListPushdown::Query(query) => {
                        queries.push(query);
                        arm_outcome.inlist = true;
                    }
                    InListPushdown::FallbackToPredicate
                        if pushdown_mode == crate::gucs::HashJoinFilterPushdown::Auto =>
                    {
                        extracted_hash_lookups.push(in_list_arc);
                    }
                    InListPushdown::FallbackToPredicate | InListPushdown::Keep => {}
                }
            }
        }

        if pushdown_mode != crate::gucs::HashJoinFilterPushdown::InList {
            for predicate_arc in extracted_hash_lookups {
                if let Some(query) = try_convert_predicate_to_query(
                    predicate_arc,
                    &current_expr,
                    scan_schema,
                    schema,
                    index_created_by_version,
                    sinks.hash.clone(),
                ) {
                    queries.push(query);
                    arm_outcome.hash = true;
                }
            }
        }

        return match queries.len() {
            0 => DisjunctArmQuery::Unsupported,
            1 => DisjunctArmQuery::Query(queries.pop().unwrap()),
            _ => DisjunctArmQuery::Query(Box::new(ConstScoreQuery::new(
                BooleanQuery::intersection(queries),
                0.0,
            ))),
        };
    }

    if let Some(col) = arm.downcast_ref::<Column>() {
        if let crate::scan::ScanMode::Tagged { local_queries, .. } = scan_mode
            && let Some(tq) = local_queries.iter().find(|tq| tq.tag_name == col.name())
        {
            let query = reader.compile_query(&tq.query);
            return DisjunctArmQuery::Query(Box::new(ConstScoreQuery::new(query, 0.0)));
        }
        if let Some(field) = schema.search_field(col.name())
            && matches!(field.field_type(), SearchFieldType::Bool(_))
            && field.is_fast()
        {
            let sqi = SearchQueryInput::FieldedQuery {
                field: FieldName::from(col.name().to_string()),
                query: pdb::Query::Term {
                    value: PdbOwnedValue::Bool(true),
                },
            };
            let query = reader.compile_query(&sqi);
            return DisjunctArmQuery::Query(Box::new(ConstScoreQuery::new(query, 0.0)));
        }
        return DisjunctArmQuery::Unsupported;
    }

    if let Some(is_null) = arm.downcast_ref::<IsNullExpr>() {
        let Some(col) = is_null.arg().downcast_ref::<Column>() else {
            return DisjunctArmQuery::Unsupported;
        };
        let tantivy_schema = schema.tantivy_schema();
        let Ok(tantivy_field) = tantivy_schema.get_field(col.name()) else {
            return DisjunctArmQuery::Unsupported;
        };
        let field_type = tantivy_schema.get_field_entry(tantivy_field).field_type();
        if !field_type.is_fast() {
            return DisjunctArmQuery::Unsupported;
        }
        let exists = ExistsQuery::new(col.name().to_string(), field_type.is_json());
        let not_exists = BooleanQuery::new(vec![
            (Occur::Must, Box::new(AllQuery)),
            (Occur::MustNot, Box::new(exists)),
        ]);
        return DisjunctArmQuery::Query(Box::new(ConstScoreQuery::new(not_exists, 0.0)));
    }

    let is_not_null_col = arm
        .downcast_ref::<IsNotNullExpr>()
        .and_then(|e| e.arg().downcast_ref::<Column>())
        .or_else(|| {
            arm.downcast_ref::<NotExpr>()
                .and_then(|n| n.arg().downcast_ref::<IsNullExpr>())
                .and_then(|e| e.arg().downcast_ref::<Column>())
        });
    if let Some(col) = is_not_null_col {
        let tantivy_schema = schema.tantivy_schema();
        let Ok(tantivy_field) = tantivy_schema.get_field(col.name()) else {
            return DisjunctArmQuery::Unsupported;
        };
        let field_type = tantivy_schema.get_field_entry(tantivy_field).field_type();
        if !field_type.is_fast() {
            return DisjunctArmQuery::Unsupported;
        }
        let exists = ExistsQuery::new(col.name().to_string(), field_type.is_json());
        return DisjunctArmQuery::Query(Box::new(ConstScoreQuery::new(exists, 0.0)));
    }

    if let Some(bin) = arm.downcast_ref::<BinaryExpr>() {
        match bin.op() {
            Operator::And => {
                let left = try_convert_disjunct_arm_to_query(
                    bin.left(),
                    reader,
                    scan_mode,
                    scan_schema,
                    pushdown_mode,
                    sinks,
                    max_segment_docs,
                    sorted_by_field,
                    linear_fallback,
                    arm_outcome,
                );
                let right = try_convert_disjunct_arm_to_query(
                    bin.right(),
                    reader,
                    scan_mode,
                    scan_schema,
                    pushdown_mode,
                    sinks,
                    max_segment_docs,
                    sorted_by_field,
                    linear_fallback,
                    arm_outcome,
                );
                return match (left, right) {
                    (DisjunctArmQuery::AlwaysFalse, _) | (_, DisjunctArmQuery::AlwaysFalse) => {
                        DisjunctArmQuery::AlwaysFalse
                    }
                    (DisjunctArmQuery::AlwaysTrue, other)
                    | (other, DisjunctArmQuery::AlwaysTrue) => other,
                    (DisjunctArmQuery::Query(l), DisjunctArmQuery::Query(r)) => {
                        DisjunctArmQuery::Query(Box::new(ConstScoreQuery::new(
                            BooleanQuery::intersection(vec![l, r]),
                            0.0,
                        )))
                    }
                    (DisjunctArmQuery::Unsupported, _) | (_, DisjunctArmQuery::Unsupported) => {
                        DisjunctArmQuery::Unsupported
                    }
                };
            }
            Operator::Eq => {
                if bin
                    .right()
                    .downcast_ref::<Literal>()
                    .is_some_and(|l| matches!(l.value(), ScalarValue::Boolean(Some(true))))
                {
                    return try_convert_disjunct_arm_to_query(
                        bin.left(),
                        reader,
                        scan_mode,
                        scan_schema,
                        pushdown_mode,
                        sinks,
                        max_segment_docs,
                        sorted_by_field,
                        linear_fallback,
                        arm_outcome,
                    );
                }
                if bin
                    .left()
                    .downcast_ref::<Literal>()
                    .is_some_and(|l| matches!(l.value(), ScalarValue::Boolean(Some(true))))
                {
                    return try_convert_disjunct_arm_to_query(
                        bin.right(),
                        reader,
                        scan_mode,
                        scan_schema,
                        pushdown_mode,
                        sinks,
                        max_segment_docs,
                        sorted_by_field,
                        linear_fallback,
                        arm_outcome,
                    );
                }
            }
            _ => {}
        }
        if let Some((col, op, scalar)) =
            extract_col_op_lit_for_tantivy(bin.left(), bin.right(), *bin.op())
        {
            if scalar.is_null() {
                return DisjunctArmQuery::AlwaysFalse;
            }
            let Some(field) = schema.search_field(col.name()) else {
                return DisjunctArmQuery::Unsupported;
            };
            if !field.is_fast() || (field.is_text() && !field.is_keyword()) {
                return DisjunctArmQuery::Unsupported;
            }
            let Some(value) = PdbOwnedValue::from_execution_scalar(&scalar, &field.field_type())
            else {
                return DisjunctArmQuery::Unsupported;
            };
            let query_kind = match op {
                Operator::Eq => pdb::Query::Term { value },
                Operator::Lt => pdb::Query::Range {
                    lower_bound: Bound::Unbounded,
                    upper_bound: Bound::Excluded(value),
                },
                Operator::LtEq => pdb::Query::Range {
                    lower_bound: Bound::Unbounded,
                    upper_bound: Bound::Included(value),
                },
                Operator::Gt => pdb::Query::Range {
                    lower_bound: Bound::Excluded(value),
                    upper_bound: Bound::Unbounded,
                },
                Operator::GtEq => pdb::Query::Range {
                    lower_bound: Bound::Included(value),
                    upper_bound: Bound::Unbounded,
                },
                _ => return DisjunctArmQuery::Unsupported,
            };
            let sqi = SearchQueryInput::FieldedQuery {
                field: FieldName::from(col.name().to_string()),
                query: query_kind,
            };
            let query = reader.compile_query(&sqi);
            return DisjunctArmQuery::Query(Box::new(ConstScoreQuery::new(query, 0.0)));
        }
    }

    DisjunctArmQuery::Unsupported
}

/// Try to push down `InList` and `HashTableLookupExpr` expressions from `dynamic_filters`
/// into the search query, gated by `paradedb.hash_join_filter_pushdown`.
///
/// Handles both bare [`DynamicFilterPhysicalExpr`]s (from `Inner` / `Semi` / `Right` joins)
/// and disjunctive `OR` predicates containing one or more [`DynamicFilterPhysicalExpr`]s (from
/// `RightMark` joins with an enclosing `FilterExec`, e.g. `tag OR DF_c [OR DF_o]`): a disjunction
/// is pushed all-or-nothing as a Tantivy `BooleanQuery::union` (or `EmptyQuery` when every arm is
/// `false`) and replaced with `lit(true)`.
///
/// This is called during the first `poll_next` of the scan stream to convert eligible
/// build-side predicates from `HashJoinExec` into native Tantivy `TermSetQuery` or
/// `TermPredicateQuery` filters (`InListExpr`s that cannot build a `TermSetQuery`, such as
/// tokenized text, datetimes, or `NumericBytes`, fall back to `TermPredicateQuery` under
/// `auto` mode).
///
/// If any expressions are successfully pushed down, this function:
/// 1. Combines them into a `BooleanQuery` and `AND`s it into the `reader`'s query.
/// 2. Mutates the provided `dynamic_filters` array in-place, rewriting the DataFusion
///    expressions to replace the pushed down nodes with `lit(true)` so they are not evaluated again.
/// 3. Returns a [`DynamicFilterPushdownOutcome`] indicating which filter flavors pushed down.
pub fn try_dynamic_filter_pushdown(
    reader: &mut crate::index::reader::index::SearchIndexReader,
    scan_mode: &crate::scan::ScanMode,
    scan_schema: &Schema,
    dynamic_filters: &mut [Arc<dyn PhysicalExpr>],
    sinks: DynamicFilterStrategySinks,
    linear_fallback: InListLinearFallback,
) -> DynamicFilterPushdownOutcome {
    let pushdown_mode = crate::gucs::hash_join_filter_pushdown();
    if pushdown_mode == crate::gucs::HashJoinFilterPushdown::Off {
        return DynamicFilterPushdownOutcome::default();
    }

    let mut pushed_down_queries: Vec<Box<dyn Query>> = Vec::new();
    let mut pushed_down_pointers = HashSet::default();
    let mut outcome = DynamicFilterPushdownOutcome::default();
    let schema = reader.schema();
    let index_created_by_version = reader.index_created_by_version();
    let max_segment_docs = reader
        .segment_readers()
        .iter()
        .map(|sr| sr.num_docs())
        .max()
        .unwrap_or(0);
    let sorted_by_field = reader.sort_order().map(|s| s.field_name.to_string());

    for df in dynamic_filters {
        let Some(dynamic) = df.downcast_ref::<DynamicFilterPhysicalExpr>() else {
            if let Some(bin) = df.downcast_ref::<BinaryExpr>()
                && matches!(bin.op(), Operator::Or)
                && contains_dynamic_filter(df)
            {
                let mut arms = Vec::new();
                flatten_or_arms(df, &mut arms);
                let mut disjunct_queries: Vec<Box<dyn Query>> = Vec::new();
                let mut arm_outcome = DynamicFilterPushdownOutcome::default();
                let mut can_push = true;
                for arm in arms {
                    match try_convert_disjunct_arm_to_query(
                        arm,
                        reader,
                        scan_mode,
                        scan_schema,
                        pushdown_mode,
                        &sinks,
                        max_segment_docs,
                        sorted_by_field.as_deref(),
                        linear_fallback,
                        &mut arm_outcome,
                    ) {
                        DisjunctArmQuery::Query(q) => disjunct_queries.push(q),
                        DisjunctArmQuery::AlwaysFalse => {}
                        DisjunctArmQuery::AlwaysTrue | DisjunctArmQuery::Unsupported => {
                            can_push = false;
                            break;
                        }
                    }
                }
                if can_push {
                    let combined: Box<dyn Query> = match disjunct_queries.len() {
                        0 => Box::new(EmptyQuery),
                        1 => disjunct_queries.pop().unwrap(),
                        _ => Box::new(ConstScoreQuery::new(
                            BooleanQuery::union(disjunct_queries),
                            0.0,
                        )),
                    };
                    pushed_down_queries.push(combined);
                    outcome.inlist |= arm_outcome.inlist;
                    outcome.hash |= arm_outcome.hash;
                    outcome.disjunctive = true;
                    *df = Arc::new(Literal::new(ScalarValue::Boolean(Some(true))));
                }
            }
            continue;
        };
        let Ok(current_expr) = dynamic.current() else {
            continue;
        };

        let mut extracted_in_lists = Vec::new();
        let mut extracted_hash_lookups = Vec::new();
        extract_pushdown_candidates(
            &current_expr,
            &mut extracted_in_lists,
            &mut extracted_hash_lookups,
        );

        if pushdown_mode == crate::gucs::HashJoinFilterPushdown::Hash {
            extracted_hash_lookups.extend(extracted_in_lists);
        } else {
            for in_list_arc in extracted_in_lists {
                let in_list = in_list_arc.downcast_ref::<InListExpr>().unwrap();

                match try_convert_in_list_to_query(
                    in_list,
                    schema,
                    index_created_by_version,
                    sinks.inlist.clone(),
                    max_segment_docs,
                    sorted_by_field.as_deref(),
                    linear_fallback,
                ) {
                    InListPushdown::Query(query) => {
                        pushed_down_queries.push(query);
                        pushed_down_pointers.insert(Arc::as_ptr(in_list_arc) as *const () as usize);
                        outcome.inlist = true;
                    }
                    InListPushdown::FallbackToPredicate
                        if pushdown_mode == crate::gucs::HashJoinFilterPushdown::Auto =>
                    {
                        extracted_hash_lookups.push(in_list_arc);
                    }
                    InListPushdown::FallbackToPredicate | InListPushdown::Keep => {}
                }
            }
        }

        if pushdown_mode != crate::gucs::HashJoinFilterPushdown::InList {
            for predicate_arc in extracted_hash_lookups {
                if let Some(query) = try_convert_predicate_to_query(
                    predicate_arc,
                    &current_expr,
                    scan_schema,
                    schema,
                    index_created_by_version,
                    sinks.hash.clone(),
                ) {
                    pushed_down_queries.push(query);
                    pushed_down_pointers.insert(Arc::as_ptr(predicate_arc) as *const () as usize);
                    outcome.hash = true;
                }
            }
        }

        if !pushed_down_pointers.is_empty() {
            // Rewrite the expression to replace those nodes with lit(true)
            let rewritten = current_expr
                .clone()
                .transform_down(|node| {
                    if pushed_down_pointers.contains(&(Arc::as_ptr(&node) as *const () as usize)) {
                        Ok(Transformed::new(
                            Arc::new(Literal::new(ScalarValue::Boolean(Some(true)))),
                            true,
                            TreeNodeRecursion::Jump,
                        ))
                    } else if node.is::<InListExpr>() || node.is::<HashTableLookupExpr>() {
                        // A sibling membership node that stayed in `PreFilter` cannot contain
                        // nested membership nodes; jump past `map_children` to avoid cloning.
                        Ok(Transformed::new(node, false, TreeNodeRecursion::Jump))
                    } else {
                        Ok(Transformed::no(node))
                    }
                })
                .unwrap()
                .data;

            // Replace the DynamicFilterPhysicalExpr with the rewritten normal expression!
            *df = rewritten;
            pushed_down_pointers.clear();
        }
    }

    if !pushed_down_queries.is_empty() {
        let combined_musts: Vec<(Occur, Box<dyn Query>)> = pushed_down_queries
            .into_iter()
            .map(|q| (Occur::Must, q))
            .collect();
        let boolean_query = BooleanQuery::new(combined_musts);
        reader.inject_filter(Box::new(boolean_query));
    }

    outcome
}

#[cfg(test)]
mod tests {
    use super::try_extract_score_threshold;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, is_not_null, is_null, lit};
    use datafusion::scalar::ScalarValue;
    use std::sync::Arc;

    const SCORE_IDX: usize = 0;
    const ID_IDX: usize = 1;

    fn score() -> Arc<dyn PhysicalExpr> {
        Arc::new(Column::new("pdb.score()", SCORE_IDX))
    }

    fn id() -> Arc<dyn PhysicalExpr> {
        Arc::new(Column::new("id", ID_IDX))
    }

    fn f32_lit(v: f32) -> Arc<dyn PhysicalExpr> {
        lit(ScalarValue::Float32(Some(v)))
    }

    fn int_lit(v: i64) -> Arc<dyn PhysicalExpr> {
        lit(ScalarValue::Int64(Some(v)))
    }

    fn bin(
        left: Arc<dyn PhysicalExpr>,
        op: Operator,
        right: Arc<dyn PhysicalExpr>,
    ) -> Arc<dyn PhysicalExpr> {
        Arc::new(BinaryExpr::new(left, op, right))
    }

    #[test]
    fn score_threshold_bare_gt_is_exact() {
        // Single-key `ORDER BY score DESC` publish. The extracted threshold is the
        // unrelaxed t: with no tiebreakers, a row tied with the cutoff can never
        // displace it, so the scorer's strict `score > t` mirrors the filter exactly.
        let expr = bin(score(), Operator::Gt, f32_lit(1.5));
        assert_eq!(
            try_extract_score_threshold(&expr, Some(SCORE_IDX)),
            Some(1.5f32)
        );
    }

    #[test]
    fn score_threshold_lexicographic_chain_with_score_leading() {
        // `ORDER BY score DESC, id ASC` publish: score > t OR (score = t AND id < v).
        // Rows tied at t may still win on the tiebreaker, so the extracted bound is
        // next_down(t): under the scorer's strict `>` semantics that keeps score >= t.
        let chain = bin(
            bin(score(), Operator::Gt, f32_lit(1.5)),
            Operator::Or,
            bin(
                bin(score(), Operator::Eq, f32_lit(1.5)),
                Operator::And,
                bin(id(), Operator::Lt, int_lit(10)),
            ),
        );
        assert_eq!(
            try_extract_score_threshold(&chain, Some(SCORE_IDX)),
            Some(1.5f32.next_down())
        );
    }

    #[test]
    fn score_threshold_nulls_first_wrapper() {
        // DESC NULLS FIRST publish: score IS NULL OR score > t. The IS NULL arm can
        // never match (every scored doc has a score), so the bound still holds.
        let expr = bin(
            is_null(score()).unwrap(),
            Operator::Or,
            bin(score(), Operator::Gt, f32_lit(1.5)),
        );
        assert_eq!(
            try_extract_score_threshold(&expr, Some(SCORE_IDX)),
            Some(1.5f32)
        );
    }

    #[test]
    fn score_threshold_conjunctive_null_guard() {
        // DESC NULLS LAST publish: score IS NOT NULL AND score > t. A conjunct's
        // bound holds for the whole conjunction, so extraction is sound.
        let expr = bin(
            is_not_null(score()).unwrap(),
            Operator::And,
            bin(score(), Operator::Gt, f32_lit(1.5)),
        );
        assert_eq!(
            try_extract_score_threshold(&expr, Some(SCORE_IDX)),
            Some(1.5f32)
        );

        // Two ANDed bounds must tighten to their maximum; two ORed bounds relax to their minimum.
        let both_and = bin(
            bin(score(), Operator::Gt, f32_lit(1.5)),
            Operator::And,
            bin(score(), Operator::Gt, f32_lit(3.0)),
        );
        assert_eq!(
            try_extract_score_threshold(&both_and, Some(SCORE_IDX)),
            Some(3.0f32)
        );
        let both_or = bin(
            bin(score(), Operator::Gt, f32_lit(1.5)),
            Operator::Or,
            bin(score(), Operator::Gt, f32_lit(3.0)),
        );
        assert_eq!(
            try_extract_score_threshold(&both_or, Some(SCORE_IDX)),
            Some(1.5f32)
        );
    }

    #[test]
    fn score_threshold_rejected_when_score_is_tiebreaker() {
        // `ORDER BY id ASC, score DESC` publish: id < v OR (id = v AND score > t).
        // The left arm admits rows of ANY score, so the expression implies no score
        // bound; extracting t here would block-prune rows that match via `id < v`.
        let chain = bin(
            bin(id(), Operator::Lt, int_lit(10)),
            Operator::Or,
            bin(
                bin(id(), Operator::Eq, int_lit(10)),
                Operator::And,
                bin(score(), Operator::Gt, f32_lit(1.5)),
            ),
        );
        assert_eq!(try_extract_score_threshold(&chain, Some(SCORE_IDX)), None);
    }

    #[test]
    fn score_threshold_rejects_foreign_shapes() {
        // Gt on a non-score column.
        let other_col = bin(id(), Operator::Gt, f32_lit(1.5));
        assert_eq!(
            try_extract_score_threshold(&other_col, Some(SCORE_IDX)),
            None
        );

        // Non-Float32 literal: the score column is always Float32, so a Float64
        // comparison (e.g. cast-normalized by an optimizer pass) must not parse.
        let f64_cmp = bin(score(), Operator::Gt, lit(ScalarValue::Float64(Some(1.5))));
        assert_eq!(try_extract_score_threshold(&f64_cmp, Some(SCORE_IDX)), None);

        // The lit(true) placeholder every dynamic filter holds before the first
        // TopK publish.
        assert_eq!(
            try_extract_score_threshold(&lit(true), Some(SCORE_IDX)),
            None
        );
    }

    #[test]
    fn collect_filters_skips_true_literals_and_supports_in_list() {
        use super::collect_filters;
        use datafusion::arrow::array::Int64Array;
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::physical_plan::expressions::InListExpr;

        let schema = Arc::new(Schema::new(vec![
            Field::new("pdb.score()", DataType::Float32, true),
            Field::new("id", DataType::Int64, true),
        ]));

        // Standalone `lit(true)` should produce no PreFilters.
        let mut filters = Vec::new();
        let mut threshold = None;
        collect_filters(
            &lit(true),
            &schema,
            &mut filters,
            Some(SCORE_IDX),
            &mut threshold,
        )
        .unwrap();
        assert!(filters.is_empty());

        // `lit(true) AND id IN (1, 2, 3)` should skip `lit(true)` and keep only the `InListExpr`
        // with `required_columns == [ID_IDX]`.
        let array = Arc::new(Int64Array::from(vec![1, 2, 3]));
        let in_list = Arc::new(InListExpr::try_new_from_array(id(), array, false, &schema).unwrap())
            as Arc<dyn PhysicalExpr>;
        let conj = bin(lit(true), Operator::And, in_list);
        collect_filters(
            &conj,
            &schema,
            &mut filters,
            Some(SCORE_IDX),
            &mut threshold,
        )
        .unwrap();
        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0].required_columns, vec![ID_IDX]);

        // Multiple ANDed score thresholds collected into `collect_filters` must tighten to max.
        let multi_thresh = bin(
            bin(score(), Operator::Gt, f32_lit(1.5)),
            Operator::And,
            bin(score(), Operator::Gt, f32_lit(3.0)),
        );
        collect_filters(
            &multi_thresh,
            &schema,
            &mut filters,
            Some(SCORE_IDX),
            &mut threshold,
        )
        .unwrap();
        assert_eq!(threshold, Some(3.0f32));

        // An out-of-bounds physical column index must return an internal error.
        let oob_col = Arc::new(Column::new("missing", 99)) as Arc<dyn PhysicalExpr>;
        let oob_expr = bin(oob_col, Operator::Eq, int_lit(1));
        assert!(
            collect_filters(
                &oob_expr,
                &schema,
                &mut filters,
                Some(SCORE_IDX),
                &mut threshold,
            )
            .is_err()
        );

        // String / `uuid` columns carry segment-local dictionary ordinals in `PreFilter`:
        // `(Column, Literal)` is supported, while `Column op Column` must be rejected (numeric
        // `Column = Column` remains supported).
        let mixed_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, true),
            Field::new("other_id", DataType::Int64, true),
            Field::new("a", DataType::Utf8View, true),
            Field::new("b", DataType::Utf8View, true),
            Field::new("u1", DataType::FixedSizeBinary(16), true),
            Field::new("u2", DataType::FixedSizeBinary(16), true),
        ]));
        let c = |name, idx| Arc::new(Column::new(name, idx)) as Arc<dyn PhysicalExpr>;
        let str_lit = |s: &str| lit(ScalarValue::Utf8(Some(s.to_string())));
        let cases: [(&str, Arc<dyn PhysicalExpr>, bool); 6] = [
            (
                "int_col_eq_col",
                bin(c("id", 0), Operator::Eq, c("other_id", 1)),
                true,
            ),
            (
                "str_col_eq_lit",
                bin(c("a", 2), Operator::Eq, str_lit("x")),
                true,
            ),
            (
                "str_col_eq_col",
                bin(c("a", 2), Operator::Eq, c("b", 3)),
                false,
            ),
            (
                "str_col_neq_col",
                bin(c("a", 2), Operator::NotEq, c("b", 3)),
                false,
            ),
            (
                "str_col_gte_col",
                bin(c("a", 2), Operator::GtEq, c("b", 3)),
                false,
            ),
            (
                "uuid_col_eq_col",
                bin(c("u1", 4), Operator::Eq, c("u2", 5)),
                false,
            ),
        ];
        for (label, expr, expected_supported) in cases {
            let mut out = Vec::new();
            let mut thresh = None;
            collect_filters(&expr, &mixed_schema, &mut out, None, &mut thresh).unwrap();
            assert_eq!(
                !out.is_empty(),
                expected_supported,
                "unexpected PreFilter support for {label}"
            );
        }
    }

    #[test]
    fn expr_term_predicate_remaps_and_evaluates_in_list() {
        use super::{ExprTermPredicate, remap_predicate_expr_to_zero};
        use datafusion::arrow::array::{StringViewArray, TimestampMicrosecondArray};
        use datafusion::arrow::datatypes::{DataType, Field, Schema, TimeUnit};
        use datafusion::physical_plan::expressions::InListExpr;
        use tantivy::columnar::{ColumnType, MonotonicallyMappableToU64};
        use tantivy::query::{TermPredicate, TinySet};

        // Timestamp InList on column index 1 (non-zero) remapped to 0 and evaluated via
        // `filter_monotonic_u64s`.
        let ts_type = DataType::Timestamp(TimeUnit::Microsecond, None);
        let ts_schema = Arc::new(Schema::new(vec![
            Field::new("pad", DataType::Int64, true),
            Field::new("ts", ts_type.clone(), true),
        ]));
        let ts_col = Arc::new(Column::new("ts", 1)) as Arc<dyn PhysicalExpr>;
        let ts_vals = Arc::new(TimestampMicrosecondArray::from(vec![100_i64, 300_i64]));
        let ts_in_list =
            Arc::new(InListExpr::try_new_from_array(ts_col, ts_vals, false, &ts_schema).unwrap())
                as Arc<dyn PhysicalExpr>;

        let (col, remapped) = remap_predicate_expr_to_zero(&ts_in_list).unwrap();
        assert_eq!(col.index(), 1);
        let pred = ExprTermPredicate {
            expr: remapped,
            batch_schema: Arc::new(Schema::new(vec![Field::new("ts", ts_type.clone(), true)])),
            probe_data_type: ts_type,
        };
        let encoded: Vec<u64> = [50_i64, 100, 200, 300]
            .into_iter()
            .map(MonotonicallyMappableToU64::to_u64)
            .collect();
        let mut out = [TinySet::empty()];
        pred.filter_monotonic_u64s(ColumnType::I64, &encoded, &mut out);
        assert_eq!(out[0].into_iter().collect::<Vec<_>>(), vec![1, 3]);

        // StringView InList on column index 1 evaluated via `filter_bytes`.
        let str_schema = Arc::new(Schema::new(vec![
            Field::new("pad", DataType::Int64, true),
            Field::new("body", DataType::Utf8View, true),
        ]));
        let str_col = Arc::new(Column::new("body", 1)) as Arc<dyn PhysicalExpr>;
        let str_vals = Arc::new(StringViewArray::from(vec!["alpha", "gamma"]));
        let str_in_list = Arc::new(
            InListExpr::try_new_from_array(str_col, str_vals, false, &str_schema).unwrap(),
        ) as Arc<dyn PhysicalExpr>;

        let (_, remapped_str) = remap_predicate_expr_to_zero(&str_in_list).unwrap();
        let str_pred = ExprTermPredicate {
            expr: remapped_str,
            batch_schema: Arc::new(Schema::new(vec![Field::new(
                "body",
                DataType::Utf8View,
                true,
            )])),
            probe_data_type: DataType::Utf8View,
        };
        let data = b"alphabeta_gammadelta";
        let offsets = [0u32, 5, 10, 15, 20];
        let mut out = [TinySet::empty()];
        str_pred.filter_bytes(data, &offsets, &mut out);
        assert_eq!(out[0].into_iter().collect::<Vec<_>>(), vec![0, 2]);

        // Negated InList must be rejected.
        let neg_col = Arc::new(Column::new("body", 1)) as Arc<dyn PhysicalExpr>;
        let neg_vals = Arc::new(StringViewArray::from(vec!["alpha"]));
        let neg_in_list =
            Arc::new(InListExpr::try_new_from_array(neg_col, neg_vals, true, &str_schema).unwrap())
                as Arc<dyn PhysicalExpr>;
        assert!(remap_predicate_expr_to_zero(&neg_in_list).is_none());
    }
}
