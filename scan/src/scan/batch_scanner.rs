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

use crate::index::fast_fields_helper::{
    FFHelper, FFType, FieldCardinality, FieldDelivery, TermKind, WhichFastField,
};
use crate::index::reader::index::{MultiSegmentSearchResults, RaLookupHit, SearchIndexScore};
use crate::postgres::heap::{VisibilityChecker, VisibilityCtids, VisibilityMask};
use crate::scan::deferred_encode::pack_doc_addresses;
use arrow_array::builder::{BooleanBuilder, UInt64Builder};
use arrow_array::{
    Array, ArrayRef, BooleanArray, Float32Array, RecordBatch, RecordBatchOptions, UInt64Array,
};
use arrow_buffer::{BooleanBuffer, BooleanBufferBuilder};
use arrow_schema::SchemaRef;
use datafusion::arrow::compute;
use std::sync::Arc;
use tantivy::query::Scorer;
use tantivy::{DocId, DocSet, Score, SegmentOrdinal};

/// The maximum number of rows to batch materialize in memory while iterating over a result set.
///
/// Setting this value larger reduces the cost of our joins to the term dictionary by allowing more
/// terms to be looked up at a time, but increases our memory usage by forcing more column values to
/// be held in memory at a time.
const MAX_BATCH_SIZE: usize = 128_000;

/// The maximum number of rows to batch when all string/byte columns are
/// deferred during late materialization. Aligned with DataFusion's default
/// batch size, since we are not fetching string dictionaries during the scan phase.
const DEFERRED_BATCH_SIZE: usize = 8_192;

/// Compact `ids` (and optional `orig_indices`) and `memoized_columns` in-place based on a boolean mask.
fn compact_with_mask(
    ids: &mut Vec<DocId>,
    mut orig_indices: Option<&mut Vec<usize>>,
    memoized_columns: &mut [Option<ArrayRef>],
    mask: &BooleanArray,
) {
    if mask.false_count() == 0 && mask.null_count() == 0 {
        return;
    }

    // Compact ids (and optional orig_indices).
    let mut write_idx = 0;
    for (read_idx, valid) in mask.iter().enumerate() {
        if valid == Some(true) {
            if read_idx != write_idx {
                ids[write_idx] = ids[read_idx];
                if let Some(orig) = orig_indices.as_deref_mut() {
                    orig[write_idx] = orig[read_idx];
                }
            }
            write_idx += 1;
        }
    }
    ids.truncate(write_idx);
    if let Some(orig) = orig_indices {
        orig.truncate(write_idx);
    }

    // Compact memoized columns
    for opt_col in memoized_columns {
        if let Some(col) = opt_col {
            *opt_col = Some(compute::filter(col, mask).expect("Filter failed"));
        }
    }
}

fn ensure_column_fetched(
    memoized_columns: &mut [Option<ArrayRef>],
    which_fast_fields: &[WhichFastField],
    ffhelper: &FFHelper,
    segment_ord: SegmentOrdinal,
    ff_index: usize,
    ids: &[DocId],
) {
    if memoized_columns[ff_index].is_some() {
        return;
    }
    match &which_fast_fields[ff_index] {
        WhichFastField::Named {
            field_type: search_field_type,
            cardinality,
            ..
        } => {
            let column = ffhelper.column(segment_ord, ff_index);
            memoized_columns[ff_index] = Some(match cardinality {
                FieldCardinality::Scalar => {
                    column.fetch_values_or_ords_to_arrow(ids, *search_field_type)
                }
                FieldCardinality::List => {
                    column.fetch_array_values_or_ords_to_arrow(ids, *search_field_type)
                }
            });
        }
        WhichFastField::Score(_)
        | WhichFastField::VectorScore(_)
        | WhichFastField::Ctid
        | WhichFastField::TableOid
        | WhichFastField::Junk(_)
        | WhichFastField::MatchTag(_)
        | WhichFastField::DisjunctMatch(_)
        | WhichFastField::DocAddress => {}
        WhichFastField::DeferredCtid(alias) => {
            panic!(
                "pre-filter referenced DeferredCtid column '{alias}' at index {ff_index} \
                 — this indicates a planning bug"
            );
        }
    }
}

/// A batch of visible tuples and their fast field values.
#[derive(Default)]
pub struct Batch {
    /// The number of rows in this batch.
    pub num_rows: usize,

    /// The current batch of fast field values, indexed by FFIndex, then by row.
    /// This uses Arrow arrays for efficient columnar storage.
    pub fields: Vec<Option<ArrayRef>>,
}

impl Batch {
    /// Convert the batch to an Arrow `RecordBatch`.
    pub fn to_record_batch(&self, schema: &SchemaRef) -> RecordBatch {
        let columns: Vec<ArrayRef> = self
            .fields
            .iter()
            .enumerate()
            .map(|(i, field)| {
                field.clone().unwrap_or_else(|| {
                    let data_type = schema.field(i).data_type();
                    arrow_array::new_null_array(data_type, self.num_rows)
                })
            })
            .collect();

        let options = RecordBatchOptions::new().with_row_count(Some(self.num_rows));
        RecordBatch::try_new_with_options(schema.clone(), columns, &options)
            .expect("Failed to create RecordBatch")
    }
}

/// A scanner that iterates over search results in batches, fetching fast fields.
///
/// This scanner consumes [`WhichFastField`] column selectors, which represent "widened" Postgres types
/// (e.g. storage types), and produces Arrow arrays corresponding to those widened types.
pub struct Scanner {
    search_results: MultiSegmentSearchResults,
    batch_size: usize,
    which_fast_fields: Vec<WhichFastField>,
    table_oid: u32,
    visibility_results: Vec<Option<u64>>,
    visibility_mask: Vec<bool>,
    /// When true, visibility checking is deferred to VisibilityFilterExec.
    /// Packed DocAddresses are emitted instead of real ctids.
    defer_visibility: bool,
    /// Deferred columns (by `which_fast_fields` index) whose term ordinals this scan resolves
    /// itself, so they leave the scan as State 1 in doc order instead of as doc addresses.
    fetch_ordinals_in_scan: Vec<bool>,
    /// Candidate rows reaching the pre-materialization filter stage (before visibility checks),
    /// counted on every batch even when no active `PreFilter` is present (e.g. while a dynamic
    /// filter is still `lit(true)`).
    pub pre_filter_rows_scanned: usize,
    /// Rows removed by pre-materialization filters.
    pub pre_filter_rows_pruned: usize,
    /// The highest score threshold pushed into a segment scorer, if any was.
    pub max_pushed_score_threshold: Option<Score>,
    score_threshold: Option<Score>,
    tagged_queries: Vec<TaggedMatchQuery>,
    current_segment_ord: Option<SegmentOrdinal>,
    active_tag_scorers: Vec<ActiveTagScorer>,
}

/// A tagged search query whose scorer is lazily evaluated per-segment.
pub struct TaggedMatchQuery {
    pub tag_name: String,
    pub weight: Box<dyn tantivy::query::Weight>,
}

struct ActiveTagScorer {
    tag_name: String,
    scorer: Box<dyn Scorer>,
}

impl ActiveTagScorer {
    /// Evaluates this tag scorer against a batch of `ids` (within `start_doc..=end_doc`),
    /// accumulating BM25 scores into `scores` (when `Some`) and populating `memoized_columns`
    /// if this `MatchTag` column is requested.
    fn evaluate_batch(
        &mut self,
        ids: &[DocId],
        end_doc: DocId,
        mut scores: Option<&mut [Score]>,
        which_fast_fields: &[WhichFastField],
        memoized_columns: &mut [Option<ArrayRef>],
    ) {
        // 1. Only allocate/build the BooleanArray if this tag is actually needed
        let is_needed = which_fast_fields.iter().any(|ff| match ff {
            WhichFastField::MatchTag(name) => name == &self.tag_name,
            _ => false,
        });

        // 2. Pre-allocate and zero-fill the bit-packed buffer directly (1 bit per entry)
        let mut builder = if is_needed {
            let mut b = BooleanBufferBuilder::new(ids.len());
            b.advance(ids.len()); // zero-initializes ids.len() bits
            Some(b)
        } else {
            None
        };

        // TODO: When `scores.is_none()` (or `tag_scorer.constant_score().is_some()`), use
        // `DocSet::seek_danger_batch` over `ids` (tracking `lower_bound` across batches) to avoid
        // walking forward past misses on `seek()` and to batch high-setup tag scorers.
        let tag_scorer = &mut self.scorer;
        let mut id_idx = 0;

        while id_idx < ids.len() {
            let target = ids[id_idx];
            let mut cur_doc = tag_scorer.doc();

            if cur_doc < target {
                cur_doc = tag_scorer.seek(target);
            }

            if cur_doc == tantivy::TERMINATED || cur_doc > end_doc {
                break;
            }

            if cur_doc == target {
                if let Some(b) = builder.as_mut() {
                    b.set_bit(id_idx, true);
                }
                if let Some(scores) = scores.as_mut() {
                    scores[id_idx] += tag_scorer.score();
                }
                tag_scorer.advance();
                id_idx += 1;
            } else {
                // cur_doc > target: skip ids until target catches up to cur_doc
                id_idx += 1;
                while id_idx < ids.len() && ids[id_idx] < cur_doc {
                    id_idx += 1;
                }
            }
        }

        // 3. Construct the BooleanArray in O(1) zero-copy if needed
        if let Some(mut b) = builder {
            let array: ArrayRef = Arc::new(BooleanArray::new(b.finish(), None));
            for (idx, ff) in which_fast_fields.iter().enumerate() {
                if let WhichFastField::MatchTag(name) = ff
                    && name == &self.tag_name
                {
                    memoized_columns[idx] = Some(Arc::clone(&array));
                }
            }
        }
    }
}

impl Scanner {
    /// Create a new scanner for the given search results.
    ///
    /// `batch_size_hint` is an optional hint for the batch size. It will be clamped to
    /// `MAX_BATCH_SIZE`.
    ///
    /// Note: `batch_size_hint` should only be provided when we have a very good idea of how
    /// many total rows will be requested (e.g. `LIMIT` queries where `ColumnarExecState`
    /// is the top-level node). In all other cases (e.g. `JoinScan`, `TableProvider`), it
    /// should be `None` to allow the default batch size to be used, which is optimized for
    /// columnar string lookups.
    pub fn new(
        search_results: MultiSegmentSearchResults,
        batch_size_hint: Option<usize>,
        which_fast_fields: Vec<WhichFastField>,
        table_oid: u32,
    ) -> Self {
        let all_strings_deferred = !which_fast_fields.iter().any(|wff| {
            matches!(
                wff,
                WhichFastField::Named {
                    field_type,
                    delivery: FieldDelivery::Eager,
                    ..
                } if field_type.is_dictionary_storage()
            )
        });

        let default_batch_size = if all_strings_deferred {
            DEFERRED_BATCH_SIZE
        } else {
            MAX_BATCH_SIZE
        };

        let batch_size = batch_size_hint
            .unwrap_or(default_batch_size)
            .clamp(1, default_batch_size);

        let defer_visibility = which_fast_fields
            .iter()
            .any(|wff| matches!(wff, WhichFastField::DeferredCtid(_)));

        let fetch_ordinals_in_scan = vec![false; which_fast_fields.len()];

        Self {
            search_results,
            batch_size,
            which_fast_fields,
            table_oid,
            visibility_results: Vec::new(),
            visibility_mask: Vec::new(),
            defer_visibility,
            fetch_ordinals_in_scan,
            pre_filter_rows_scanned: 0,
            pre_filter_rows_pruned: 0,
            max_pushed_score_threshold: None,
            score_threshold: None,
            tagged_queries: Vec::new(),
            current_segment_ord: None,
            active_tag_scorers: Vec::new(),
        }
    }

    /// Resolve the named deferred columns' term ordinals inside the scan, while the rows are
    /// still in doc order, so only their dictionary decode is deferred.
    pub fn fetch_ordinals_in_scan(&mut self, field_names: &[String]) {
        for (ff_index, wff) in self.which_fast_fields.iter().enumerate() {
            if let WhichFastField::Named {
                name,
                delivery: FieldDelivery::Deferred,
                ..
            } = wff
                && field_names.contains(name)
            {
                self.fetch_ordinals_in_scan[ff_index] = true;
            }
        }
    }

    /// Adds a tagged search query whose scorer will be lazily evaluated per-segment.
    pub fn add_tagged_query(&mut self, tag_name: String, weight: Box<dyn tantivy::query::Weight>) {
        self.tagged_queries
            .push(TaggedMatchQuery { tag_name, weight });
    }

    /// Compiles and registers any `ScanMode::Tagged` match queries on this scanner.
    pub fn register_tagged_queries(
        &mut self,
        scan_mode: &crate::scan::ScanMode,
        reader: &crate::index::reader::index::SearchIndexReader,
        need_scores: bool,
    ) -> datafusion::common::Result<()> {
        if let crate::scan::ScanMode::Tagged { local_queries, .. } = scan_mode {
            for tq in local_queries {
                let weight = reader
                    .compile_match_weight(&tq.query, need_scores)
                    .map_err(|e| {
                        datafusion::common::DataFusionError::Internal(format!(
                            "Failed to compile match weight for tag {}: {e}",
                            tq.tag_name
                        ))
                    })?;
                self.add_tagged_query(tq.tag_name.clone(), weight);
            }
        }
        Ok(())
    }

    fn ensure_segment_tag_scorers(&mut self, segment_ord: SegmentOrdinal) {
        if self.current_segment_ord != Some(segment_ord) {
            self.active_tag_scorers.clear();
            if !self.tagged_queries.is_empty() {
                let segment_reader = self.search_results.searcher().segment_reader(segment_ord);
                for tq in &self.tagged_queries {
                    let scorer = tq.weight.scorer(segment_reader, 1.0).unwrap_or_else(|e| {
                        panic!("Failed to create scorer for tag {}: {e}", tq.tag_name)
                    });
                    self.active_tag_scorers.push(ActiveTagScorer {
                        tag_name: tq.tag_name.clone(),
                        scorer,
                    });
                }
            }
            self.current_segment_ord = Some(segment_ord);
        }
    }

    /// Override the batch size. Clamped to `1..=MAX_BATCH_SIZE`.
    pub fn set_batch_size(&mut self, size: usize) {
        self.batch_size = size.clamp(1, MAX_BATCH_SIZE);
    }

    /// Returns whether score threshold pushdown into the underlying Tantivy segment scorer
    /// is supported.
    ///
    /// Scorer-level threshold pushdown (e.g. BlockMax-WAND) requires the base scorer to
    /// produce the complete, final score. When tagged queries are active, scores are
    /// accumulated post-scan across multiple match tags in [`Self::populate_scores_for_batch`],
    /// so segment scorer thresholding is bypassed and score filtering is instead handled
    /// post-accumulation by pre-filters.
    pub fn can_pushdown_score_threshold(&self) -> bool {
        self.tagged_queries.is_empty()
    }

    /// Sets the score threshold to be pushed down to the underlying segment scorer.
    /// We assume the threshold will monotonically increase, and uses
    /// greater-than (>) semantics.
    ///
    /// If [`Self::can_pushdown_score_threshold`] is false (e.g. tagged queries are present),
    /// the threshold is ignored at the segment-scorer level and enforced post-accumulation
    /// via pre-filters.
    pub fn set_score_threshold(&mut self, threshold: Option<Score>) {
        self.score_threshold = threshold;
    }

    fn try_get_batch_ids(
        &mut self,
        mut can_match: impl FnMut(SegmentOrdinal) -> bool,
    ) -> Option<(SegmentOrdinal, Vec<Score>, Vec<DocId>)> {
        debug_assert!(self.batch_size > 0);
        let can_pushdown = self.can_pushdown_score_threshold();
        loop {
            let scorer_iter = self.search_results.current_segment()?;
            // A batch that ends on the segment's last doc leaves it queued: drop it here, so
            // `can_match` never sees (and a skip count never includes) a finished segment.
            if scorer_iter.is_exhausted() {
                self.search_results.current_segment_pop();
                continue;
            }
            let segment_ord = scorer_iter.segment_ord();
            if !can_match(segment_ord) {
                self.search_results.current_segment_pop();
                continue;
            }
            let scorer_iter = self.search_results.current_segment()?;
            if can_pushdown && let Some(threshold) = self.score_threshold {
                scorer_iter.set_threshold(threshold);
                self.max_pushed_score_threshold = Some(
                    self.max_pushed_score_threshold
                        .map_or(threshold, |max| max.max(threshold)),
                );
            }

            let Some((first_score, first_id)) = scorer_iter.next() else {
                // This segment was completely empty or exhausted: remove it and move to the next.
                self.search_results.current_segment_pop();
                continue;
            };
            debug_assert_eq!(first_id.segment_ord, segment_ord);

            // Collect a batch of ids/scores for this segment.
            let cap = self
                .batch_size
                .min(scorer_iter.remaining_docs_upper_bound(first_id.doc_id));
            let mut scores = Vec::with_capacity(cap);
            let mut ids = Vec::with_capacity(cap);
            scores.push(first_score);
            ids.push(first_id.doc_id);

            while ids.len() < self.batch_size {
                let Some((score, id)) = scorer_iter.next() else {
                    // No more results for the current segment: remove it.
                    self.search_results.current_segment_pop();
                    break;
                };
                // TODO: Further decompose `ScorerIter` to avoid (re)constructing a `DocAddress`.
                debug_assert_eq!(id.segment_ord, segment_ord);
                scores.push(score);
                ids.push(id.doc_id);
            }

            return Some((segment_ord, scores, ids));
        }
    }

    /// Populates `memoized_columns` for requested `MatchTag`, `DisjunctMatch`, `Score`, and
    /// `VectorScore` fields.
    ///
    /// For tagged scans with a BM25 `Score` column, evaluating each match tag mutates `scores`
    /// by accumulating the matched tag's BM25 score onto the base query score in-place for each row.
    fn populate_scores_for_batch(
        &mut self,
        ids: &[DocId],
        mut scores: Vec<Score>,
        disjunct_matches: Option<Vec<bool>>,
        memoized_columns: &mut [Option<ArrayRef>],
    ) {
        let has_bm25_score = self.which_fast_fields.iter().any(|ff| ff.is_score());
        let has_vector_score = self.which_fast_fields.iter().any(|ff| ff.is_vector_score());
        // `SearchIndexScore` only carries a single `f32` score per document (either BM25 or
        // vector similarity; see <https://github.com/paradedb/paradedb/issues/7141>), so a single
        // leaf scan must never request both `Score` and `VectorScore`.
        assert!(
            !(has_bm25_score && has_vector_score),
            "Scanner cannot populate both BM25 Score and VectorScore on the same table scan"
        );
        if !self.active_tag_scorers.is_empty() && !ids.is_empty() {
            let end_doc = *ids.last().unwrap();
            for active_tag in &mut self.active_tag_scorers {
                active_tag.evaluate_batch(
                    ids,
                    end_doc,
                    has_bm25_score.then_some(scores.as_mut_slice()),
                    &self.which_fast_fields,
                    memoized_columns,
                );
            }
        }

        if self
            .which_fast_fields
            .iter()
            .any(|ff| matches!(ff, WhichFastField::DisjunctMatch(_)))
        {
            let matched_array: ArrayRef = match disjunct_matches {
                Some(flags) => Arc::new(BooleanArray::from(flags)),
                None => Arc::new(BooleanArray::new(BooleanBuffer::new_set(ids.len()), None)),
            };
            for (idx, ff) in self.which_fast_fields.iter().enumerate() {
                if matches!(ff, WhichFastField::DisjunctMatch(_)) {
                    memoized_columns[idx] = Some(Arc::clone(&matched_array));
                }
            }
        }

        if has_bm25_score || has_vector_score {
            let scores_array = Arc::new(Float32Array::from(scores)) as ArrayRef;
            for (idx, ff) in self.which_fast_fields.iter().enumerate() {
                if ff.is_score() || ff.is_vector_score() {
                    memoized_columns[idx] = Some(scores_array.clone());
                }
            }
        }
    }

    /// Fetch the next batch of results, applying visibility checks and
    /// pre-materialization filters.
    ///
    /// `pre_filters` are applied before visibility checks and column
    /// materialization, allowing string-column filters (including dynamically
    /// generated lexicographical thresholds) to operate natively on cheap
    /// term ordinals rather than requiring expensive dictionary lookups.
    ///
    /// A segment for which `can_match` returns false is dropped before its next batch, and
    /// before its scorer opens if it has not been read yet.
    pub fn next(
        &mut self,
        ffhelper: &Arc<FFHelper>,
        visibility: &mut VisibilityChecker,
        pre_filters: Option<&crate::scan::pre_filter::PreFilters<'_>>,
        can_match: impl FnMut(SegmentOrdinal) -> bool,
    ) -> datafusion::common::Result<Option<Batch>> {
        if crate::postgres::customscan::mpp::check_for_interrupts_or_cancel() {
            return Err(crate::postgres::customscan::mpp::interrupted());
        }
        let Some((segment_ord, scores, ids)) = self.try_get_batch_ids(can_match) else {
            return Ok(None);
        };
        Ok(Some(self.materialize_segment_batch(
            segment_ord,
            scores,
            ids,
            None,
            None,
            ffhelper,
            visibility,
            pre_filters,
        )))
    }

    /// Materializes a Top-K window of `(SearchIndexScore, DocAddress)` hits across segments into
    /// a single `RecordBatch` preserving the input Top-K row ordering.
    ///
    /// Any `WhichFastField::DisjunctMatch` column is populated as `true` for every row because
    /// `SA` pulls on `ScanMode::Disjunctive` scans only visit disjunct-matching documents.
    pub fn materialize_topk_window(
        &mut self,
        results: &[(SearchIndexScore, tantivy::DocAddress)],
        ffhelper: &Arc<FFHelper>,
        visibility: &mut VisibilityChecker,
        pre_filters: Option<&crate::scan::pre_filter::PreFilters<'_>>,
        schema: &SchemaRef,
    ) -> datafusion::common::Result<Option<RecordBatch>> {
        self.materialize_hits_window(
            results.len(),
            results.iter().enumerate().map(|(i, (_, addr))| (i, *addr)),
            |orig_idx| results[orig_idx].0.bm25,
            None,
            ffhelper,
            visibility,
            pre_filters,
            schema,
        )
    }

    /// Materializes Random Access (`RA`) [`RaLookupHit`]s across segments into a single
    /// `RecordBatch`, populating any `WhichFastField::DisjunctMatch` column from each hit's
    /// `matched_disjunct` flag.
    pub fn materialize_ra_hits(
        &mut self,
        hits: &[RaLookupHit],
        ffhelper: &Arc<FFHelper>,
        visibility: &mut VisibilityChecker,
        pre_filters: Option<&crate::scan::pre_filter::PreFilters<'_>>,
        schema: &SchemaRef,
    ) -> datafusion::common::Result<Option<RecordBatch>> {
        self.materialize_hits_window(
            hits.len(),
            hits.iter().enumerate().map(|(i, hit)| (i, hit.doc_address)),
            |orig_idx| hits[orig_idx].score.bm25,
            Some(&|orig_idx| hits[orig_idx].matched_disjunct),
            ffhelper,
            visibility,
            pre_filters,
            schema,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_hits_window(
        &mut self,
        len: usize,
        doc_addresses: impl Iterator<Item = (usize, tantivy::DocAddress)>,
        score_at: impl Fn(usize) -> Score,
        matched_at: Option<&dyn Fn(usize) -> bool>,
        ffhelper: &Arc<FFHelper>,
        visibility: &mut VisibilityChecker,
        pre_filters: Option<&crate::scan::pre_filter::PreFilters<'_>>,
        schema: &SchemaRef,
    ) -> datafusion::common::Result<Option<RecordBatch>> {
        if crate::postgres::customscan::mpp::check_for_interrupts_or_cancel() {
            return Err(crate::postgres::customscan::mpp::interrupted());
        }
        if len == 0 {
            return Ok(None);
        }
        // Consecutive SA windows or RA lookups on a single-segment index can revisit the same
        // `segment_ord` with smaller `DocId`s than the previous window; reset `current_segment_ord`
        // so forward-only `ActiveTagScorer`s are re-instantiated from DocId 0 for each window.
        self.current_segment_ord = None;

        let num_segments = ffhelper.num_segments();
        let mut slot_by_orig_idx: Vec<Option<(usize, usize)>> = vec![None; len];
        let mut seg_batches: Vec<RecordBatch> = Vec::new();

        crate::index::fast_fields_helper::for_each_segment(
            num_segments,
            doc_addresses,
            |segment_ord, rows| {
                let mut orig_indices = Vec::with_capacity(rows.len());
                let mut ids = Vec::with_capacity(rows.len());
                let mut scores = Vec::with_capacity(rows.len());
                let mut disjunct_matches = matched_at.map(|_| Vec::with_capacity(rows.len()));
                for (orig_idx, doc_id) in rows {
                    orig_indices.push(orig_idx);
                    ids.push(doc_id);
                    scores.push(score_at(orig_idx));
                    if let (Some(flags), Some(get_matched)) = (&mut disjunct_matches, matched_at) {
                        flags.push(get_matched(orig_idx));
                    }
                }
                let batch = self.materialize_segment_batch(
                    segment_ord,
                    scores,
                    ids,
                    disjunct_matches,
                    Some(&mut orig_indices),
                    ffhelper,
                    visibility,
                    pre_filters,
                );
                if batch.num_rows > 0 {
                    let seg_batch_idx = seg_batches.len();
                    for (row_in_seg, &orig_idx) in orig_indices.iter().enumerate() {
                        slot_by_orig_idx[orig_idx] = Some((seg_batch_idx, row_in_seg));
                    }
                    seg_batches.push(batch.to_record_batch(schema));
                }
                Ok(())
            },
        )
        .expect("segment iteration should succeed");

        let interleave_indices: Vec<(usize, usize)> =
            slot_by_orig_idx.into_iter().flatten().collect();
        if interleave_indices.is_empty() {
            return Ok(None);
        }

        if seg_batches.len() == 1
            && interleave_indices
                .iter()
                .enumerate()
                .all(|(i, &(b, r))| b == 0 && r == i)
        {
            return Ok(seg_batches.pop());
        }

        let num_rows = interleave_indices.len();
        let columns: Vec<ArrayRef> = (0..schema.fields().len())
            .map(|col_idx| {
                let col_refs: Vec<&dyn Array> = seg_batches
                    .iter()
                    .map(|rb| rb.column(col_idx).as_ref())
                    .collect();
                compute::interleave(&col_refs, &interleave_indices)
                    .expect("Failed to interleave segment column")
            })
            .collect();

        let options = RecordBatchOptions::new().with_row_count(Some(num_rows));
        Ok(Some(
            RecordBatch::try_new_with_options(schema.clone(), columns, &options)
                .expect("Failed to create RecordBatch"),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_segment_batch(
        &mut self,
        segment_ord: SegmentOrdinal,
        scores: Vec<Score>,
        mut ids: Vec<DocId>,
        disjunct_matches: Option<Vec<bool>>,
        mut orig_indices: Option<&mut Vec<usize>>,
        ffhelper: &Arc<FFHelper>,
        visibility: &mut VisibilityChecker,
        pre_filters: Option<&crate::scan::pre_filter::PreFilters<'_>>,
    ) -> Batch {
        self.ensure_segment_tag_scorers(segment_ord);

        // Memoize fetched columns to avoid redundant fetches.
        // - Numeric columns: stores the values directly.
        // - Text/Bytes columns: stores the term ordinals (UInt64Array).
        // This allows pre-filters to operate on the ordinals cheaply, and we only materialize
        // the string/bytes values at the end when constructing the Batch.
        // We must compact these arrays whenever we filter rows (pre-filtering or visibility)
        // to keep them aligned with `ids`.
        let mut memoized_columns: Vec<Option<ArrayRef>> = vec![None; self.which_fast_fields.len()];

        // TODO: Determine which pre-filters can safely be applied before calculating
        // scores/match-tags to avoid evaluating tag scorers on rows that will be pruned.
        self.populate_scores_for_batch(&ids, scores, disjunct_matches, &mut memoized_columns);

        // Apply pre-materialization filters before visibility checks (which require the ctid), and
        // before dictionary lookups.
        let before = ids.len();
        self.pre_filter_rows_scanned += before;
        if let Some(pre_filters) = pre_filters {
            for pre_filter in pre_filters.filters {
                if ids.is_empty() {
                    break;
                }
                for &ff_index in &pre_filter.required_columns {
                    ensure_column_fetched(
                        &mut memoized_columns,
                        &self.which_fast_fields,
                        ffhelper,
                        segment_ord,
                        ff_index,
                        &ids,
                    );
                }
                let mask = pre_filter
                    .apply_arrow(
                        ffhelper,
                        segment_ord,
                        &memoized_columns,
                        pre_filters.schema,
                        ids.len(),
                    )
                    .unwrap_or_else(|e| panic!("Pre-filter failed: {e}"));
                compact_with_mask(
                    &mut ids,
                    orig_indices.as_deref_mut(),
                    &mut memoized_columns,
                    &mask,
                );
            }
            self.pre_filter_rows_pruned += before - ids.len();
        }

        let ctids_array = self.fetch_ctids(
            ffhelper,
            visibility,
            segment_ord,
            &mut ids,
            orig_indices,
            &mut memoized_columns,
        );

        // Pre-fetch any eager named columns that weren't already fetched by pre-filters,
        // plus the deferred columns whose ordinals are fetched here rather than above.
        for (ff_index, which_ff) in self.which_fast_fields.iter().enumerate() {
            if which_ff.is_eager_named() || self.fetch_ordinals_in_scan[ff_index] {
                ensure_column_fetched(
                    &mut memoized_columns,
                    &self.which_fast_fields,
                    ffhelper,
                    segment_ord,
                    ff_index,
                    &ids,
                );
            }
        }

        // Execute batch lookups of the fast-field values, fetch term content from the dictionaries,
        // and construct the batch.
        let fields = self
            .which_fast_fields
            .iter()
            .enumerate()
            .map(|(ff_index, which_ff)| match which_ff {
                WhichFastField::Ctid => Some(ctids_array.clone().unwrap()),
                WhichFastField::Score(_) | WhichFastField::VectorScore(_) => {
                    Some(memoized_columns[ff_index].clone().unwrap())
                }
                WhichFastField::TableOid => {
                    let mut builder = arrow_array::builder::UInt32Builder::with_capacity(ids.len());
                    for _ in 0..ids.len() {
                        builder.append_value(self.table_oid);
                    }
                    Some(Arc::new(builder.finish()) as ArrayRef)
                }
                WhichFastField::Junk(_) => None,
                WhichFastField::Named {
                    delivery: FieldDelivery::Eager,
                    cardinality: FieldCardinality::Scalar,
                    field_type,
                    ..
                } => {
                    let col_array = memoized_columns[ff_index].clone().unwrap();

                    match ffhelper.column(segment_ord, ff_index) {
                        // No column in this segment: `to_record_batch` fills typed NULLs.
                        FFType::Junk => None,
                        column @ (FFType::Text(_) | FFType::Bytes(_)) => {
                            let ords_array = col_array
                                .as_any()
                                .downcast_ref::<UInt64Array>()
                                .expect("Expected UInt64Array for term ordinals");
                            Some(
                                TermKind::of(field_type)
                                    .decode(column, ords_array)
                                    .expect("Failed to lookup ordinals"),
                            )
                        }
                        _ => Some(col_array),
                    }
                }
                WhichFastField::Named {
                    delivery: FieldDelivery::Eager,
                    cardinality: FieldCardinality::List,
                    field_type,
                    ..
                } => {
                    let col_array = memoized_columns[ff_index].clone().unwrap();
                    match ffhelper.column(segment_ord, ff_index) {
                        // No column in this segment: `to_record_batch` fills typed NULLs.
                        FFType::Junk => None,
                        column => Some(
                            column
                                .decode_list_ords(col_array, TermKind::of(field_type))
                                .expect("Failed to lookup ordinals"),
                        ),
                    }
                }
                // A deferred column leaves as packed doc addresses (State 0) unless its term
                // ordinals were already read, by a pre-filter or because the column is
                // fetched in the scan, in which case it leaves as packed ordinals (State 1).
                WhichFastField::DeferredCtid(_) => Some(Arc::new(
                    crate::scan::deferred_encode::pack_deferred_ctid_doc_addresses(
                        segment_ord,
                        &ids,
                    ),
                ) as ArrayRef),
                WhichFastField::Named {
                    delivery: FieldDelivery::Deferred,
                    ..
                } => match &memoized_columns[ff_index] {
                    Some(_) if matches!(ffhelper.column(segment_ord, ff_index), FFType::Junk) => {
                        None
                    }
                    Some(col_array) => {
                        let ordinals = col_array
                            .as_any()
                            .downcast_ref::<UInt64Array>()
                            .expect("Expected UInt64Array for deferred ordinals");
                        Some(crate::scan::deferred_encode::build_state_term_ordinals(
                            segment_ord,
                            ordinals,
                        ))
                    }
                    None => Some(crate::scan::deferred_encode::build_state_doc_address(
                        segment_ord,
                        &ids,
                    )),
                },
                WhichFastField::DocAddress => {
                    Some(Arc::new(pack_doc_addresses(segment_ord, &ids)) as ArrayRef)
                }
                WhichFastField::MatchTag(tag_name) | WhichFastField::DisjunctMatch(tag_name) => {
                    Some(memoized_columns[ff_index].clone().unwrap_or_else(|| {
                        panic!(
                            "Match column '{tag_name}' at index {ff_index} was not populated during batch scan in segment {segment_ord}"
                        )
                    }))
                }
            })
            .collect();

        Batch {
            num_rows: ids.len(),
            fields,
        }
    }

    /// Checks visibility and fetches the `ctid` column if needed, compacting `ids`
    /// (and optional `orig_indices`) and `memoized_columns` in-place when invisible rows are encountered.
    fn fetch_ctids(
        &mut self,
        ffhelper: &Arc<FFHelper>,
        visibility: &mut VisibilityChecker,
        segment_ord: SegmentOrdinal,
        ids: &mut Vec<DocId>,
        orig_indices: Option<&mut Vec<usize>>,
        memoized_columns: &mut [Option<ArrayRef>],
    ) -> Option<ArrayRef> {
        if self.defer_visibility {
            // defer_visibility=true always uses DeferredCtid, never WhichFastField::Ctid.
            // A physical Ctid column in this path indicates a planning bug.
            debug_assert!(
                !self
                    .which_fast_fields
                    .iter()
                    .any(|f| matches!(f, WhichFastField::Ctid)),
                "defer_visibility=true but WhichFastField::Ctid is present — planning bug"
            );
            // No real ctid lookup needed.
            return None;
        }

        if visibility.ffhelper().is_none() {
            visibility.set_ffhelper(Arc::clone(ffhelper));
        }

        let needs_ctid = self
            .which_fast_fields
            .iter()
            .any(|f| matches!(f, WhichFastField::Ctid));

        if needs_ctid {
            let ctids =
                visibility.check_segment_docs(segment_ord, ids, &mut self.visibility_results);

            let mut ctids_builder = UInt64Builder::with_capacity(ids.len());
            for ctid in ctids.iter_visible() {
                ctids_builder.append_value(ctid);
            }

            if let VisibilityCtids::Some(ctids_slice) = ctids {
                let mut visibility_mask_builder = BooleanBuilder::with_capacity(ids.len());
                for maybe_visible_ctid in ctids_slice {
                    visibility_mask_builder.append_value(maybe_visible_ctid.is_some());
                }
                compact_with_mask(
                    ids,
                    orig_indices,
                    memoized_columns,
                    &visibility_mask_builder.finish(),
                );
            }
            Some(Arc::new(ctids_builder.finish()) as ArrayRef)
        } else {
            let mask =
                visibility.check_segment_docs_mask(segment_ord, ids, &mut self.visibility_mask);

            if let VisibilityMask::Some(mask) = mask {
                let mut mask_builder = BooleanBufferBuilder::new(ids.len());
                mask_builder.append_slice(mask);
                let mask = BooleanArray::new(mask_builder.finish(), None);

                compact_with_mask(ids, orig_indices, memoized_columns, &mask);
            }
            None
        }
    }
}
