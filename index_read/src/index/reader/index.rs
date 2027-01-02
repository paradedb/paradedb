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

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::fmt::{Debug, Display};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use crate::aggregate::capped_counts_collector::StopWhenReached;
use crate::aggregate::mvcc_collector::MVCCFilterCollector;
use crate::api::version::Version;
use crate::api::{
    CTID_FIELD_NAME, FieldName, HashMap, HashSet, OrderByFeature, OrderByInfo, SortDirection,
};
use crate::gucs;
use crate::index::directory::utils::load_metas;
use crate::index::fast_fields_helper::FFHelper;
use crate::index::mvcc::{MVCCDirectory, MvccSatisfies, SegmentPins, SegmentView};
use crate::index::reader::io_stats;
use crate::index::reader::scorer::{DeferredScorer, LazyWeight, ScorerIter};
use crate::index::reader::sort_by_range::SortByRange;
use crate::index::reader::vector::{
    SharedVectorRouting, VectorFilterWeight, VectorRoutingResults, probe_params,
};
use crate::index::reader::vector_scan_stats::VectorScanStats;
use crate::index::segment_pruning::SegmentStatsSnapshot;
use crate::index::setup_tokenizers;
use crate::index::stats::{EmpiricalStats, PartitionSegments, SegmentStats};
use crate::postgres::columnar_remedy::UnreadableField;
use crate::postgres::heap::VisibilityChecker;
use crate::postgres::options::{SortByDirection, SortByField};
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::sequentialscan::KeySet;
use crate::postgres::storage::metadata::{CleanupAdmission, MetaPage};
use crate::postgres::types::TantivyValue;
use crate::query::SearchQueryInput;
use crate::query::estimate::{EstimateContext, PgColumnStats, QueryEstimate};
use crate::query::estimate_tree::QueryWithEstimates;
use crate::query::proximity::ProximityClause;
use crate::query::proximity::highlight::{
    Expansions, FieldFilter, Highlighter, leaves, split_proximity, without_exclusions,
};
use crate::query::segment_pruning::SegmentPruner;
use crate::scan::info::RowEstimate;
use crate::schema::{SearchFieldType, SearchIndexSchema};

use anyhow::{Context, Result};
use pgrx::PgLogLevel;
use pgrx::pg_sys::BlockNumber;
use tantivy::aggregation::DistributedAggregationCollector;
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tantivy::collector::sort_key::{
    ComparatorEnum, SortByBytes, SortByErasedType, SortBySimilarityScore, SortByStaticFastValue,
    SortByString,
};
use tantivy::collector::{Collector, SegmentCollector, SortKeyComputer, TopDocs};
use tantivy::columnar::Cardinality;
use tantivy::index::{Index, Order, SegmentId, SegmentMetaInventory};
use tantivy::query::{
    BooleanQuery, BoostQuery, ConstScoreQuery, EnableScoring, QueryParser, Scorer,
    UnpositionedScorer, Weight,
};
use tantivy::schema::Field;
use tantivy::snippet::SnippetGenerator;
use tantivy::vector::{
    TopClustersBySimilarityCollector, TopDocsByVectorSimilarity, TopDocsByVectorSimilarityBuilder,
    VectorFilterStrategy, VectorSearchBudget, VectorSegment, VectorSimilarityFruit,
};
use tantivy::{
    DateTime, DocAddress, DocId, DocSet, IndexReader, ReloadPolicy, Score, Searcher,
    SegmentOrdinal, SegmentReader, TantivyDocument, TantivyError, Term, query::Query,
    schema::OwnedValue,
};

/// The maximum number of sort-features/`OrderByInfo`s supported for
/// `SearchIndexReader::search_top_k_in_segments`.
pub const MAX_TOPK_FEATURES: usize = 5;

const DEFAULT_VECTOR_MATCH_FRACTION: f64 = 0.01;

#[cold]
#[track_caller]
fn report_segment_collection_error(index: &PgSearchRelation, error: TantivyError) -> ! {
    // Tantivy exposes this failure as a string, not a distinct error variant.
    // Keep its quoted field name and leave unrelated collection errors intact.
    if let TantivyError::InvalidArgument(message) = &error
        && let Some(field) = message
            .strip_prefix("Field ")
            .and_then(|message| message.strip_suffix(" is not configured as fast field"))
    {
        UnreadableField::not_columnar(format!("field {field}"), index, field.trim_matches('"'))
            .report(str::to_string);
    }
    if let TantivyError::SchemaError(message) = error {
        panic!("{message}");
    }
    panic!("should be able to collect in segment: {error:?}");
}

#[derive(Debug, Clone, Copy)]
pub struct DocsEstimate {
    pub matching_docs: usize,
    pub total_docs: u64,
    pub query_cost: u64,
}

/// A count-only summary of the pruning proof for this reader's segment snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SegmentPruningEstimate {
    pub candidate_segments: usize,
    pub pruned_segments: usize,
    pub candidate_docs: u64,
}

fn scale_largest_segment_estimate(value: u64, segment_doc_proportion: f64) -> u64 {
    if segment_doc_proportion > 0.0 {
        (value as f64 / segment_doc_proportion).ceil() as u64
    } else {
        value
    }
}

fn scorer_estimate(weight: &dyn Weight, reader: &SegmentReader) -> (u64, u64) {
    let mut scorer = weight
        .scorer(reader, 1.0)
        .expect("creating scorer for estimation should not fail");
    let mut count = scorer.size_hint() as u64;
    let mut cost = scorer.cost().drive.0;
    if count == 0 {
        count = scorer.count_including_deleted() as u64;
        cost = cost.max(count);
    }
    (count, cost)
}

/// Represents a matching document from a tantivy search.  Typically, it is returned as an Iterator
/// Item alongside the originating tantivy [`DocAddress`]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchIndexScore {
    pub bm25: f32,
}

impl SearchIndexScore {
    #[inline]
    pub fn new(score: Score) -> Self {
        Self { bm25: score }
    }
}

impl PartialOrd for SearchIndexScore {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.bm25.partial_cmp(&other.bm25)
    }
}

/// See `SearchIndexReader::top_in_segments`.
type TopKWithAggregate<T> = (
    Vec<((T, Option<Score>), DocAddress)>,
    Option<IntermediateAggregationResults>,
);

/// Maximum number of documents to return in a single Top-K window pull.
#[derive(Clone, Copy, Debug)]
pub struct TopKLimit(pub usize);

/// Number of leading documents to skip in a Top-K window pull.
#[derive(Clone, Copy, Debug)]
pub struct TopKOffset(pub usize);

/// Window bounds (`limit` and `offset`) for a Top-K search pull.
#[derive(Clone, Copy, Debug)]
pub struct TopKWindow {
    pub limit: TopKLimit,
    pub offset: TopKOffset,
}

/// Candidates already visited by lazy Top-K. The flag records membership in a ranked window.
pub type TopKEmittedDocs = HashMap<DocAddress, bool>;

pub enum VectorRouting {
    Local,
    Shared(
        Arc<SharedVectorRouting>,
        Arc<tantivy::vector::AtomicVectorWork>,
    ),
}

#[derive(Clone, Copy, Debug)]
enum SegmentQueryKind {
    Unconstrained,
    RangeConstrained,
}

/// Top-k results, aggregations, and per-segment metrics.
pub struct TopKSearch {
    /// Search results.
    pub results: Vec<(SearchIndexScore, DocAddress)>,
    /// Optional aggregations.
    pub aggregation_results: Option<IntermediateAggregationResults>,
    /// Per-segment vector scan statistics.
    pub vector_stats: VectorScanStats,
}

impl TopKSearch {
    pub fn new(
        results: Vec<(SearchIndexScore, DocAddress)>,
        aggregation_results: Option<IntermediateAggregationResults>,
    ) -> Self {
        Self {
            results,
            aggregation_results,
            vector_stats: VectorScanStats::default(),
        }
    }

    pub fn with_vector_stats(
        results: Vec<(SearchIndexScore, DocAddress)>,
        aggregation_results: Option<IntermediateAggregationResults>,
        vector_stats: VectorScanStats,
    ) -> Self {
        Self {
            results,
            aggregation_results,
            vector_stats,
        }
    }

    fn new_for_score(
        results: impl IntoIterator<Item = (Score, DocAddress)>,
        aggregation_results: Option<IntermediateAggregationResults>,
    ) -> Self {
        Self::new(
            results
                .into_iter()
                .map(|(score, doc_address)| {
                    let scored = SearchIndexScore { bm25: score };
                    (scored, doc_address)
                })
                .collect(),
            aggregation_results,
        )
    }

    /// After a TopDocs search on a field, we have a valid field value, which this method will
    /// discard.
    ///
    /// TODO: We could in theory actually render that field using a virtual tuple (for the right
    /// query), similar to what we do in fast-fields execution.
    fn new_for_discarded_field<T>(results: TopKWithAggregate<T>) -> Self {
        let (results, aggregation_results) = results;
        Self::new_for_score(
            results
                .into_iter()
                .map(|((_, score), doc)| (score.unwrap_or(1.0), doc)),
            aggregation_results,
        )
    }
}

pub use crate::index::needs_rebuild;

/// Builds the PostgreSQL error for vector storage this build can't read without a rebuild.
pub fn vector_format_error_report(
    index_name: &str,
    error: &tantivy::TantivyError,
) -> Option<pgrx::pg_sys::panic::ErrorReport> {
    needs_rebuild(error).then(|| {
        pgrx::pg_sys::panic::ErrorReport::new(
            pgrx::PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
            format!("index {index_name:?} has an unsupported vector storage format: {error}"),
            pgrx::function_name!(),
        )
        .set_hint(format!("Rebuild index {index_name:?} with REINDEX."))
    })
}

fn report_vector_error(index_name: &str, error: &tantivy::TantivyError) {
    if let Some(report) = vector_format_error_report(index_name, error) {
        report.report(PgLogLevel::ERROR);
    }
}

/// Base filter applied to a segment during a Random Access (`RA`) point lookup.
pub enum RaBaseFilter {
    /// Base query is `AllQuery` and the segment is unconstrained by partition bounds
    /// (every live document matches with base score `0.0`).
    MatchAll,
    /// Segment requires evaluating the weight as a `0.0`-score filter (a `partially_included`
    /// segment's `partition_bounds` on an `AllQuery` base, a disjunctive scan's base query, an
    /// unscored base query, or their conjunction), so its non-scoring `ConstScorer` is never
    /// added to the document score.
    Filter(Arc<LazyWeight>),
    /// Segment requires evaluating the weight, and the base query itself contributes its BM25
    /// score (`!unconstrained_is_match_all && need_scores`).
    Scored(Arc<LazyWeight>),
}

impl RaBaseFilter {
    fn filter(&self) -> Option<&Arc<LazyWeight>> {
        match self {
            Self::Filter(weight) => Some(weight),
            Self::MatchAll | Self::Scored(_) => None,
        }
    }

    fn scored(&self) -> Option<&Arc<LazyWeight>> {
        match self {
            Self::Scored(weight) => Some(weight),
            Self::MatchAll | Self::Filter(_) => None,
        }
    }
}

/// Controls which matching documents a Random Access (`RA`) lookup returns on a
/// `ScanMode::Disjunctive` leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RaMatchFilter {
    /// Return every document satisfying the join key and `base_query` (Tier-2 `RA`),
    /// recording whether each document also matched a local disjunct.
    All,
    /// Return only documents satisfying the join key, `base_query`, and at least one
    /// local disjunct (Tier-1 `RA`).
    MatchedOnly,
}

/// A single document hit returned by [`SearchIndexReader::search_ra_lookup`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RaLookupHit {
    pub score: SearchIndexScore,
    pub doc_address: DocAddress,
    /// Whether this document matched at least one local disjunct (`true` unconditionally
    /// for non-disjunctive scans and `RaMatchFilter::MatchedOnly` lookups).
    pub matched_disjunct: bool,
}

/// Reusable base query weights for Random Access (`RA`) point lookups in `lazy_sort` mode.
pub struct RaLookupWeights {
    /// Base filter for unconstrained segments (or all candidate segments when not range-partitioned).
    unconstrained: RaBaseFilter,
    /// Partition segment sets and range-constrained filter for boundary segments when range-partitioned.
    constrained: Option<(PartitionSegments, RaBaseFilter)>,
    /// Optional union of local disjunct queries (`ScanMode::Disjunctive`) used to drive
    /// `RaMatchFilter::MatchedOnly` lookups and (when `ordered_disjunct_weights` is `None`) to
    /// test disjunct membership and score matched documents.
    disjunct_weight: Option<Arc<LazyWeight>>,
    /// Constant score contributed by `base_query` to every matching `RA` row (`0.0` for `All` or
    /// zero-constant bases).
    constant_base_score: Score,
    /// Per-disjunct weights in tag order when `constant_base_score != 0.0` and there are multiple
    /// local disjuncts, so `RA` folds `(((base + s_0) + s_1) + ...)` in the same `f32` order as
    /// `ScanMode::Tagged` (`HashJoinExec`).
    ordered_disjunct_weights: Option<Vec<Arc<LazyWeight>>>,
}

/// Lazily initialized per-segment evaluator for `ScanMode::Disjunctive` `RA` lookups.
///
/// Reports disjunct membership separately from BM25 score so neither a `0.0`-scoring disjunct nor
/// a nonzero `constant_base_score` conflates OR membership with `score > 0.0`.
struct DisjunctScorer<'a> {
    segment_reader: &'a SegmentReader,
    disjunct_weight: Option<&'a Arc<LazyWeight>>,
    ordered_weights: Option<&'a [Arc<LazyWeight>]>,
    constant_base_score: Score,
    union_scorer: Option<Box<dyn Scorer>>,
    ordered_scorers: Option<Vec<Box<dyn Scorer>>>,
}

impl<'a> DisjunctScorer<'a> {
    fn new(
        segment_reader: &'a SegmentReader,
        disjunct_weight: Option<&'a Arc<LazyWeight>>,
        ordered_weights: Option<&'a [Arc<LazyWeight>]>,
        constant_base_score: Score,
    ) -> Self {
        Self {
            segment_reader,
            disjunct_weight,
            ordered_weights,
            constant_base_score,
            union_scorer: None,
            ordered_scorers: None,
        }
    }

    /// Evaluates disjunct membership and total BM25 score (including `constant_base_score`)
    /// for `target_doc`.
    fn eval(&mut self, target_doc: DocId) -> (bool, Score) {
        if let Some(weights) = self.ordered_weights {
            let scorers = self.ordered_scorers.get_or_insert_with(|| {
                weights
                    .iter()
                    .map(|w| {
                        w.get()
                            .scorer(self.segment_reader, 1.0)
                            .expect("ordered disjunct scorer should be constructable")
                    })
                    .collect()
            });
            let mut matched = false;
            let mut score = self.constant_base_score;
            for scorer in scorers.iter_mut() {
                let mut cur = scorer.doc();
                if cur < target_doc {
                    cur = scorer.seek(target_doc);
                }
                if cur == target_doc {
                    matched = true;
                    score += scorer.score();
                }
            }
            return (matched, score);
        }

        let Some(weight) = self.disjunct_weight else {
            return (true, self.constant_base_score);
        };
        let scorer = self.union_scorer.get_or_insert_with(|| {
            weight
                .get()
                .scorer(self.segment_reader, 1.0)
                .expect("disjunct scorer should be constructable")
        });
        let mut cur = scorer.doc();
        if cur < target_doc {
            cur = scorer.seek(target_doc);
        }
        if cur == target_doc {
            let disjunct_score = scorer.score();
            let total = if self.constant_base_score == 0.0 {
                disjunct_score
            } else {
                self.constant_base_score + disjunct_score
            };
            (true, total)
        } else {
            (false, self.constant_base_score)
        }
    }
}

/// How [`intersect_scorer_with_lookup`] computes the final score for each surviving document.
enum RaDriverScoreMode<'a> {
    /// Use `driver.score()` plus `constant_base_score` (skipping the addition when `0.0`).
    DriverPlusBase(Score),
    /// Ignore `driver.score()` and fold scores through [`DisjunctScorer::eval`] in tag order.
    FromDisjunctScorer {
        ordered_weights: &'a [Arc<LazyWeight>],
        constant_base_score: Score,
    },
}

/// Lazily initialized per-segment base filter for `RA` lookups.
// TODO: When the base filter scorer has `cost().probe.prefers_batching()` (e.g. a pushed-down
// `TermPredicateQuery`), batch candidate `DocId`s in `collect_lookup_only_segment` and
// `intersect_scorer_with_lookup` via `DocSet::seek_danger_batch` instead of scalar `seek_danger`.
struct SegmentBaseFilter<'a> {
    segment_reader: &'a SegmentReader,
    weight: Option<&'a Arc<LazyWeight>>,
    candidate_size: u32,
    state: Option<(UnpositionedScorer, DocId)>,
}

impl<'a> SegmentBaseFilter<'a> {
    fn new(
        segment_reader: &'a SegmentReader,
        weight: Option<&'a Arc<LazyWeight>>,
        candidate_size: u32,
    ) -> Self {
        Self {
            segment_reader,
            weight,
            candidate_size,
            state: None,
        }
    }

    fn matches(&mut self, target_doc: DocId) -> bool {
        let Some(weight) = self.weight else {
            return true;
        };
        // Weights without an unpositioned candidate fast path (such as inverted-index
        // `RangeQuery` or multi-clause `BooleanQuery` from `and_query`) fall back to
        // `Weight::scorer`, which positions the scorer at its first matching document
        // (`scorer.lower_bound()`) and records `last_seek_pos_opt` on any child `RangeDocSet`.
        // Tracking `min_doc` avoids calling `seek_danger` with a `target_doc` below the
        // scorer's current lower bound (which would underflow `new_seek - last_seek_pos`
        // in `RangeDocSet::is_last_seek_distance_large`).
        let (scorer, min_doc) = self.state.get_or_insert_with(|| {
            let scorer = weight
                .get()
                .scorer_for_candidates_unpositioned(
                    self.segment_reader,
                    1.0,
                    tantivy::query::CandidateHint::Estimated(self.candidate_size.max(1)),
                )
                .expect("base filter scorer should be constructable");
            let first_doc = scorer.lower_bound();
            (scorer, first_doc)
        });
        if target_doc < *min_doc {
            return false;
        }
        match scorer.seek_danger(target_doc) {
            tantivy::SeekDangerResult::Found => {
                *min_doc = target_doc.saturating_add(1);
                true
            }
            tantivy::SeekDangerResult::SeekLowerBound(next_bound) => {
                *min_doc = next_bound;
                false
            }
        }
    }
}

/// Evaluates an unscored-base segment (`RaBaseFilter::MatchAll` or `RaBaseFilter::Filter`) for
/// `RaMatchFilter::All` lookups, iterating `lookup_weight` directly, probing any
/// `base_filter_weight` lazily via `seek_danger`, and evaluating [`DisjunctScorer`] for both
/// disjunct membership and score.
#[allow(clippy::too_many_arguments)]
fn collect_lookup_only_segment(
    segment_ord: SegmentOrdinal,
    segment_reader: &SegmentReader,
    lookup_weight: &dyn Weight,
    base_filter_weight: Option<&Arc<LazyWeight>>,
    weights: &RaLookupWeights,
    score_threshold: Option<Score>,
    emitted_docs: &mut TopKEmittedDocs,
    results: &mut Vec<RaLookupHit>,
) {
    let alive_bitset = segment_reader.alive_bitset();
    let mut lookup_scorer = lookup_weight
        .scorer(segment_reader, 1.0)
        .expect("lookup scorer should be constructable");
    let mut base_filter = SegmentBaseFilter::new(
        segment_reader,
        base_filter_weight,
        lookup_scorer.size_hint(),
    );
    let mut disjunct_scorer = DisjunctScorer::new(
        segment_reader,
        weights.disjunct_weight.as_ref(),
        weights.ordered_disjunct_weights.as_deref(),
        weights.constant_base_score,
    );

    let mut doc_id = lookup_scorer.doc();
    while doc_id != tantivy::TERMINATED {
        let addr = DocAddress::new(segment_ord, doc_id);
        if alive_bitset.is_none_or(|b| b.is_alive(doc_id))
            && !emitted_docs.contains_key(&addr)
            && base_filter.matches(doc_id)
        {
            let (matched_disjunct, score) = disjunct_scorer.eval(doc_id);
            if score_threshold.is_none_or(|t| score > t) {
                emitted_docs.insert(addr, false);
                results.push(RaLookupHit {
                    score: SearchIndexScore::new(score),
                    doc_address: addr,
                    matched_disjunct,
                });
            }
        }
        doc_id = lookup_scorer.advance();
    }
}

/// Intersects a driving [`Scorer`] (either a [`tantivy::query::PruningScorer`] or a standard
/// [`Scorer`]) with `lookup_weight`'s candidate-aware [`TermSetQuery`](tantivy::query::TermSetQuery)
/// scorer via `seek_danger`. Every surviving document matched the driver (either the conjunctive
/// base query or the disjunct union), so `matched_disjunct` is unconditionally `true`.
#[allow(clippy::too_many_arguments)]
fn intersect_scorer_with_lookup<S: Scorer + ?Sized>(
    segment_ord: SegmentOrdinal,
    segment_reader: &SegmentReader,
    driver: &mut S,
    score_mode: RaDriverScoreMode<'_>,
    lookup_weight: &dyn Weight,
    score_threshold: Option<Score>,
    base_filter_weight: Option<&Arc<LazyWeight>>,
    emitted_docs: &mut TopKEmittedDocs,
    results: &mut Vec<RaLookupHit>,
) {
    if driver.doc() == tantivy::TERMINATED {
        return;
    }
    let candidate_size = driver.size_hint().max(1);
    enum LookupProbe {
        FastBitset(Box<dyn Scorer>),
        Unpositioned(UnpositionedScorer),
    }

    impl LookupProbe {
        fn seek_danger(&mut self, target: DocId) -> tantivy::SeekDangerResult {
            match self {
                Self::FastBitset(scorer) => scorer.seek_danger(target),
                Self::Unpositioned(scorer) => scorer.seek_danger(target),
            }
        }

        fn advance_fast_bitset(&mut self) -> Option<DocId> {
            match self {
                Self::FastBitset(scorer) => Some(scorer.advance()),
                Self::Unpositioned(_) => None,
            }
        }
    }

    let lookup_scorer = lookup_weight
        .scorer_for_candidates_unpositioned(
            segment_reader,
            1.0,
            tantivy::query::CandidateHint::Estimated(candidate_size),
        )
        .expect("lookup scorer should be constructable");
    if lookup_scorer.is_empty() {
        return;
    }
    let (mut lookup_probe, first_lookup_doc) = if lookup_scorer.has_fast_bitset() {
        let scorer = lookup_scorer.into_positioned();
        let first_doc = scorer.doc();
        (LookupProbe::FastBitset(scorer), first_doc)
    } else {
        let first_doc = lookup_scorer.lower_bound();
        (LookupProbe::Unpositioned(lookup_scorer), first_doc)
    };
    if first_lookup_doc == tantivy::TERMINATED {
        return;
    }

    let alive_bitset = segment_reader.alive_bitset();
    let mut base_filter =
        SegmentBaseFilter::new(segment_reader, base_filter_weight, candidate_size);
    let mut disjunct_scorer = match score_mode {
        RaDriverScoreMode::FromDisjunctScorer {
            ordered_weights,
            constant_base_score,
        } => Some(DisjunctScorer::new(
            segment_reader,
            None,
            Some(ordered_weights),
            constant_base_score,
        )),
        RaDriverScoreMode::DriverPlusBase(_) => None,
    };

    let mut doc_id = driver.doc();
    if doc_id < first_lookup_doc {
        doc_id = driver.seek(first_lookup_doc);
    }
    while doc_id != tantivy::TERMINATED {
        match lookup_probe.seek_danger(doc_id) {
            tantivy::SeekDangerResult::Found => {
                let addr = DocAddress::new(segment_ord, doc_id);
                if alive_bitset.is_none_or(|b| b.is_alive(doc_id))
                    && !emitted_docs.contains_key(&addr)
                    && base_filter.matches(doc_id)
                {
                    let score = match (&mut disjunct_scorer, &score_mode) {
                        (Some(scorer), _) => scorer.eval(doc_id).1,
                        (None, RaDriverScoreMode::DriverPlusBase(base)) => {
                            let d = driver.score();
                            if *base == 0.0 { d } else { *base + d }
                        }
                        (None, RaDriverScoreMode::FromDisjunctScorer { .. }) => unreachable!(),
                    };
                    if score_threshold.is_none_or(|t| score > t) {
                        emitted_docs.insert(addr, false);
                        results.push(RaLookupHit {
                            score: SearchIndexScore::new(score),
                            doc_address: addr,
                            matched_disjunct: true,
                        });
                    }
                }
                if let Some(next_target) = lookup_probe.advance_fast_bitset() {
                    if next_target == tantivy::TERMINATED {
                        break;
                    }
                    doc_id = if next_target > doc_id + 1 {
                        driver.seek(next_target)
                    } else {
                        driver.advance()
                    };
                } else {
                    doc_id = driver.advance();
                }
            }
            tantivy::SeekDangerResult::SeekLowerBound(next_target) => {
                if next_target == tantivy::TERMINATED {
                    break;
                }
                doc_id = if next_target > doc_id + 1 {
                    driver.seek(next_target)
                } else {
                    driver.advance()
                };
            }
        }
    }
}

/// A set of search results across multiple segments.
///
/// May be consumed via `Iterator`, or directly via its methods in a segment-aware fashion.
pub struct MultiSegmentSearchResults {
    searcher: Searcher,
    iterators: Vec<ScorerIter>,
    lazy_iterators: Option<Box<dyn Iterator<Item = ScorerIter> + Send>>,
    lazy_estimated_rows: Option<u64>,
}

/// A score which sorts in ascending direction.
#[derive(PartialEq, Clone, Debug)]
struct AscendingScore {
    score: Score,
}

impl PartialOrd for AscendingScore {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.score.partial_cmp(&other.score).map(|o| o.reverse())
    }
}

impl MultiSegmentSearchResults {
    pub fn current_segment(&mut self) -> Option<&mut ScorerIter> {
        if crate::postgres::customscan::mpp::check_for_interrupts_or_cancel() {
            return None;
        }
        if self.iterators.is_empty()
            && let Some(ref mut lazy) = self.lazy_iterators
            && let Some(next_iter) = lazy.next()
        {
            self.iterators.push(next_iter);
        }
        self.iterators.last_mut()
    }

    pub fn current_segment_pop(&mut self) -> Option<ScorerIter> {
        self.iterators.pop()
    }

    pub fn segment_ids(&self) -> Vec<SegmentId> {
        self.iterators.iter().map(|it| it.segment_id()).collect()
    }

    /// Returns the total estimated number of documents across all segments in these results.
    ///
    /// This has no visible sideeffects, but it requires actually opening all DeferredScorers
    /// for this iterator (if they are not lazy).
    pub fn estimated_doc_count(&self) -> u64 {
        if let Some(rows) = self.lazy_estimated_rows {
            rows
        } else {
            self.iterators
                .iter()
                .map(|iter| iter.estimated_doc_count() as u64)
                .sum()
        }
    }

    /// Consumes and returns all segment iterators along with the searcher.
    ///
    /// This is useful for DataFusion integration where each segment iterator
    /// becomes a separate partition in the execution plan. The searcher is needed
    /// to create single-segment wrappers via `from_single_segment`.
    pub fn into_segments(self) -> (Searcher, Vec<ScorerIter>) {
        (self.searcher, self.iterators)
    }

    /// Creates a new `MultiSegmentSearchResults` from a single segment iterator.
    ///
    /// This is used for per-segment partition scanning in DataFusion integration.
    pub fn from_single_segment(searcher: Searcher, scorer_iter: ScorerIter) -> Self {
        Self {
            searcher,
            iterators: vec![scorer_iter],
            lazy_iterators: None,
            lazy_estimated_rows: None,
        }
    }

    /// Creates an empty `MultiSegmentSearchResults` retaining `searcher` for segment reader access.
    pub fn empty(searcher: Searcher) -> Self {
        Self {
            searcher,
            iterators: Vec::new(),
            lazy_iterators: None,
            lazy_estimated_rows: None,
        }
    }

    pub fn searcher(&self) -> &Searcher {
        &self.searcher
    }
}

impl Iterator for MultiSegmentSearchResults {
    type Item = (SearchIndexScore, DocAddress);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let last = self.current_segment()?;
            match last.next() {
                Some((score, doc_address)) => {
                    return Some((SearchIndexScore { bm25: score }, doc_address));
                }
                None => {
                    // last iterator is empty, pop it and loop around to the next one
                    self.current_segment_pop();
                    continue;
                }
            }
        }
    }
}

/// Defines auxiliary `Collector`s that may be used in parallel/around Top K.
///
/// The TopDocs collectors themselves are highly specialized based on field and query types, and so
/// usually cannot have their types spelled all the way out: they are defined by the method calls
/// below `search_top_k_in_segments`. This struct defines optional wrappers and neighbors for that
/// core Top K collector.
pub struct TopKAuxiliaryCollector {
    /// If aggregations should be computed alongside Top K, the collector to use.
    pub aggregation_collector: DistributedAggregationCollector,
    /// If MVCC filtering should be applied up front, then the visibility checker to use for that.
    ///
    /// Note: If set, visibility checking is applied to _both_ the Top K and to any
    /// aggregation collector: this is because once you've bothered to filter for MVCC, you might
    /// as well feed the filtered result to Top K too.
    ///
    /// `None` means either that MVCC filtering was not requested, or that it is solved lazily
    /// inside `aggregation_collector` (cardinality-only over string fields). In both cases Top K
    /// gets no pre-filtering here: the caller must verify visibility of the results and re-query
    /// if necessary, exactly as when no auxiliary collector is present.
    pub vischeck: Option<VisibilityChecker>,
}

/// Reader over a ParadeDB Tantivy index snapshot, encapsulating segment checkout,
/// query compilation, segment pruning, and search execution.
///
/// TODO: Decompose `SearchIndexReader` into smaller, focused components (e.g. separating
/// index/segment lifecycle, query compilation & selectivity estimation, and `SA`/`RA`/Top-K
/// search execution).
pub struct SearchIndexReader {
    index_rel: PgSearchRelation,
    searcher: Searcher,
    schema: SearchIndexSchema,
    underlying_reader: IndexReader,
    underlying_index: Index,
    query: Arc<dyn Query>,
    estimate_from_statistics: bool,
    segment_stats_snapshot: Arc<SegmentStatsSnapshot>,
    /// The original query, retained for pruning only when a predicate references a field with
    /// segment statistics. This eligibility check needs no segment statistics. Keep the whole
    /// query so mixed Boolean branches retain their original meaning; segment decisions still
    /// happen on demand.
    pruning_query: Option<Arc<SearchQueryInput>>,
    need_scores: bool,
    total_segment_count: usize,
    total_docs: u64,
    index_created_by_version: Option<Version>,
    /// Query-level reader initialization time.
    scan_init_ns: u64,
    /// The directory `underlying_index` opened over; kept to capture this reader's
    /// [`SegmentView`].
    directory: MVCCDirectory,

    vector_segments_valid: OnceCell<tantivy::Result<()>>,
    pub vector_routing_plan: Option<Arc<SharedVectorRouting>>,
    pub vector_filter_strategy: Option<VectorFilterStrategy>,
    topk_rejected_docs: HashSet<DocAddress>,
    /// Whether a Top K vector search returns per-segment scan statistics in
    /// [`TopKSearch::vector_stats`]. A scan whose statistics nothing reads turns it off.
    pub vector_segment_info: bool,
    pruning_estimate: OnceLock<SegmentPruningEstimate>,
    candidate_segments: Arc<[OnceLock<bool>]>,

    // Keep cleanup admission alive across reader clones.
    _cleanup_lock: Arc<CleanupAdmission>,
}

/// A queryless snapshot of visible segments used to initialize parallel JoinScan and
/// AggregateScan sources without requiring executor state. Clones are cheap handles to the same
/// backend-local components, keeping the captured segment set and its pins alive together.
#[derive(Clone)]
pub struct SearchIndexManifest(Rc<SearchIndexManifestInner>);

struct SearchIndexManifestInner {
    components: IndexComponents,
}

impl std::fmt::Debug for SearchIndexManifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchIndexManifest")
            .field(
                "segments",
                &self.components().searcher.segment_readers().len(),
            )
            .finish_non_exhaustive()
    }
}

impl Clone for SearchIndexReader {
    fn clone(&self) -> Self {
        Self {
            index_rel: self.index_rel.clone(),
            searcher: self.searcher.clone(),
            schema: self.schema.clone(),
            underlying_reader: self.underlying_reader.clone(),
            underlying_index: self.underlying_index.clone(),
            query: self.query(),
            estimate_from_statistics: self.estimate_from_statistics,
            segment_stats_snapshot: Arc::clone(&self.segment_stats_snapshot),
            pruning_query: self.pruning_query.clone(),
            need_scores: self.need_scores,
            total_segment_count: self.total_segment_count,
            total_docs: self.total_docs,
            index_created_by_version: self.index_created_by_version,
            scan_init_ns: self.scan_init_ns,
            directory: self.directory.clone(),
            vector_segments_valid: self.vector_segments_valid.clone(),
            vector_routing_plan: self.vector_routing_plan.clone(),
            vector_filter_strategy: self.vector_filter_strategy,
            topk_rejected_docs: self.topk_rejected_docs.clone(),
            vector_segment_info: self.vector_segment_info,
            pruning_estimate: self.pruning_estimate.clone(),
            candidate_segments: Arc::clone(&self.candidate_segments),
            _cleanup_lock: self._cleanup_lock.clone(),
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
pub mod test_support {
    use super::PgSearchRelation;
    use super::SearchIndexReader;
    use crate::api::FieldName;
    use crate::index::mvcc::MvccSatisfies;
    use crate::postgres::pdb_owned_value::PdbOwnedValue;
    use crate::query::SearchQueryInput;
    use crate::query::pdb_query::pdb;
    use pgrx::Spi;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    /// How many times the index was actually opened (metadata walk, pins, searcher build).
    /// Tests use it to prove reuse paths perform zero additional opens.
    pub static INDEX_COMPONENT_OPENS: AtomicUsize = AtomicUsize::new(0);

    pub fn range_query(field: &str, lower: i64, upper: i64) -> SearchQueryInput {
        SearchQueryInput::FieldedQuery {
            field: FieldName::from(field),
            query: pdb::Query::Range {
                lower_bound: std::ops::Bound::Included(PdbOwnedValue::I64(lower)),
                upper_bound: std::ops::Bound::Included(PdbOwnedValue::I64(upper)),
            },
        }
    }

    pub fn term_query(field: &str, value: &str) -> SearchQueryInput {
        SearchQueryInput::FieldedQuery {
            field: FieldName::from(field),
            query: pdb::Query::Term {
                value: PdbOwnedValue::Str(value.to_string()),
            },
        }
    }

    /// Opens the index a test just created through SPI.
    pub fn open_index(name: &str) -> PgSearchRelation {
        unsafe { pgrx::pg_sys::CommandCounterIncrement() };
        let oid = Spi::get_one::<pgrx::pg_sys::Oid>(&format!("SELECT '{name}'::regclass::oid"))
            .unwrap()
            .unwrap();
        PgSearchRelation::open(oid)
    }

    pub fn open_snapshot_reader(
        index_rel: &PgSearchRelation,
        query: SearchQueryInput,
        need_scores: bool,
    ) -> SearchIndexReader {
        SearchIndexReader::open(
            index_rel,
            Arc::new(query),
            need_scores,
            MvccSatisfies::Snapshot,
        )
        .unwrap()
    }

    /// Every entry point of `reader` agrees with Tantivy searching the same query over every
    /// segment, so candidate filtering changed nothing observable.
    pub fn assert_pruning_matches_tantivy(reader: &SearchIndexReader, expected: usize) {
        use tantivy::collector::{Count, TopDocs};

        let query = reader.query();
        assert_eq!(
            reader.searcher().search(query.as_ref(), &Count).unwrap(),
            expected,
            "{query:?}"
        );
        assert_eq!(reader.search().count(), expected, "{query:?}");
        assert_eq!(
            reader.count_matched_docs().unwrap(),
            expected as u64,
            "{query:?}"
        );
        assert_eq!(reader.collect(Count), expected, "{query:?}");
        if reader.need_scores() {
            assert_eq!(
                reader.collect(TopDocs::with_limit(10).order_by_score()),
                reader
                    .searcher()
                    .search(query.as_ref(), &TopDocs::with_limit(10).order_by_score())
                    .unwrap(),
                "{query:?}"
            );
        }
    }
    /// Test fixture shared by the reuse/laziness tests: a table + ParadeDB index laid out as
    /// `immutable_batches` frozen segments of 10 rows (batch 0's titles contain "silver dragon",
    /// later batches "quiet river"), plus an optional 5-row mutable segment. Returns the opened
    /// index relation and the heap relation's OID.
    pub fn segmented_index_fixture(
        name: &str,
        immutable_batches: usize,
        with_mutable: bool,
    ) -> (PgSearchRelation, pgrx::pg_sys::Oid) {
        let mut sql = format!(
            "CREATE TABLE {name} (id bigint PRIMARY KEY, title text NOT NULL);
             CREATE INDEX {name}_idx ON {name}
             USING paradedb (id, (title::pdb.unicode_words('columnar=true')))
             WITH (partition_by = 'id', target_segment_count = 8, background_layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;"
        );
        for batch in 0..immutable_batches {
            let (lo, hi) = (batch * 10 + 1, batch * 10 + 10);
            let words = if batch == 0 {
                "silver dragon"
            } else {
                "quiet river"
            };
            sql.push_str(&format!(
                "INSERT INTO {name} SELECT g, '{words} ' || g FROM generate_series({lo}, {hi}) g;"
            ));
        }
        if with_mutable {
            let lo = immutable_batches * 10 + 1;
            sql.push_str(&format!(
                "SET paradedb.global_mutable_segment_rows = 10000;
                 INSERT INTO {name} SELECT g, 'mutable ' || g FROM generate_series({lo}, {}) g;",
                lo + 4
            ));
        }
        sql.push_str("RESET paradedb.global_mutable_segment_rows;");
        Spi::run(&sql).expect("fixture setup");
        unsafe { pgrx::pg_sys::CommandCounterIncrement() };

        let index_oid =
            Spi::get_one::<pgrx::pg_sys::Oid>(&format!("SELECT '{name}_idx'::regclass::oid"))
                .unwrap()
                .unwrap();
        let heap_oid =
            Spi::get_one::<pgrx::pg_sys::Oid>(&format!("SELECT '{name}'::regclass::oid"))
                .unwrap()
                .unwrap();
        (PgSearchRelation::open(index_oid), heap_oid)
    }
}

#[derive(Clone)]
struct IndexComponents {
    cleanup_lock: Arc<CleanupAdmission>,
    directory: MVCCDirectory,
    index: Index,
    /// Statistics of `searcher`'s segments, opened on first use. Built once per open, so readers
    /// sharing a manifest share one lazily opened cache.
    segment_stats_snapshot: Arc<SegmentStatsSnapshot>,
    reader: IndexReader,
    searcher: Searcher,
    total_segment_count: usize,
    total_docs: u64,
    schema: SearchIndexSchema,
}

impl SearchIndexReader {
    pub fn index_rel(&self) -> &PgSearchRelation {
        &self.index_rel
    }

    pub fn estimate_vector_matches(&self) -> f64 {
        let stats = PgColumnStats::new(&self.schema);
        self.candidate_segment_readers()
            .map(|(_, reader)| {
                let ctx = EstimateContext::new(reader, &stats);
                self.query.estimate_docs(&ctx).ok().flatten().map_or(
                    f64::from(reader.num_docs()) * DEFAULT_VECTOR_MATCH_FRACTION,
                    |estimate| estimate.live_docs(reader) as f64,
                )
            })
            .sum()
    }

    pub fn estimate_vector_match_fraction(&self) -> f64 {
        let docs = self
            .candidate_segment_readers()
            .map(|(_, reader)| u64::from(reader.num_docs()))
            .sum::<u64>();
        self.estimate_vector_matches() / docs.max(1) as f64
    }

    pub fn vector_filter_strategy(&self) -> VectorFilterStrategy {
        self.vector_filter_strategy
            .expect("vector filter strategy must be selected before routing or collection")
    }

    pub fn set_topk_rejected_docs(&mut self, docs: HashSet<DocAddress>) {
        self.topk_rejected_docs = docs;
    }

    fn top_docs(&self, limit: usize, offset: usize) -> TopDocs {
        TopDocs::with_limit(limit)
            .and_offset(offset)
            .ignore(self.topk_rejected_docs.iter().copied())
    }

    pub fn plan_vector_filter(&self, name: &FieldName) -> Result<VectorFilterStrategy> {
        self.plan_vector_filter_with_matches(name, self.estimate_vector_matches().ceil() as usize)
    }

    pub fn plan_vector_filter_with_matches(
        &self,
        name: &FieldName,
        estimated_matches: usize,
    ) -> Result<VectorFilterStrategy> {
        let field = self.schema.tantivy_schema().get_field(&name.root())?;
        let segments = self
            .candidate_segment_readers()
            .map(VectorSegment::from)
            .collect::<Vec<_>>();
        Ok(VectorFilterStrategy::plan(
            field,
            self.weight().as_ref(),
            estimated_matches,
            gucs::vector_max_scan_levels(),
            &segments,
        )?)
    }

    /// Whether `VectorFilterStrategy::plan` would select shortlist post-filtering
    /// (`PostFilterStage::AfterQuantizedScoring`) for `name` given `estimated_matches` and a
    /// filter that uses fast fields.
    pub fn supports_shortlist_post_filter(
        &self,
        name: &FieldName,
        estimated_matches: usize,
        uses_fast_fields: bool,
    ) -> Result<bool> {
        struct FastFieldHintWeight;
        impl Weight for FastFieldHintWeight {
            fn uses_fast_fields(&self) -> bool {
                true
            }
            fn scorer(
                &self,
                _reader: &SegmentReader,
                _boost: Score,
            ) -> tantivy::Result<Box<dyn Scorer>> {
                unreachable!("FastFieldHintWeight is only used for VectorFilterStrategy::plan")
            }
            fn explain(
                &self,
                _reader: &SegmentReader,
                _doc: DocId,
            ) -> tantivy::Result<tantivy::query::Explanation> {
                unreachable!("FastFieldHintWeight is only used for VectorFilterStrategy::plan")
            }
        }

        if !uses_fast_fields
            || estimated_matches < tantivy::vector::MIN_SHORTLIST_FILTER_MATCHES
            || gucs::vector_max_scan_levels() == 0
        {
            return Ok(false);
        }
        let field = self.schema.tantivy_schema().get_field(&name.root())?;
        let segments = self
            .candidate_segment_readers()
            .map(VectorSegment::from)
            .collect::<Vec<_>>();
        let strategy = VectorFilterStrategy::plan(
            field,
            &FastFieldHintWeight,
            estimated_matches,
            gucs::vector_max_scan_levels(),
            &segments,
        )?;
        Ok(matches!(
            strategy,
            VectorFilterStrategy::Post {
                stage: tantivy::vector::PostFilterStage::AfterQuantizedScoring,
                ..
            }
        ))
    }

    pub fn vector_search_budget(&self, name: &FieldName) -> VectorSearchBudget {
        let field = self
            .schema
            .tantivy_schema()
            .get_field(&name.root())
            .expect("vector field should exist");
        let segments = self
            .candidate_segment_readers()
            .map(VectorSegment::from)
            .collect::<Vec<_>>();
        VectorSearchBudget::for_segments(field, &probe_params(self), &segments)
            .inspect_err(|error| report_vector_error(self.index_rel.name(), error))
            .expect("vector budget should be valid")
    }

    pub fn vector_routing_plan(
        &self,
        name: &FieldName,
        query: &[f32],
        match_fraction: f64,
        budget: VectorSearchBudget,
    ) -> VectorRoutingResults {
        let field = self
            .schema
            .tantivy_schema()
            .get_field(&name.root())
            .expect("vector field should exist");
        let segments = self
            .candidate_segment_readers()
            .map(|(ordinal, reader)| {
                let mut segment = VectorSegment::from((ordinal, reader));
                segment.partition_centroid = SegmentStats::of_reader(reader)
                    .expect("segment stats should be readable")
                    .and_then(|stats| {
                        stats
                            .vector_partition(field)
                            .expect("partition centroid should be readable")
                    })
                    .map(Into::into);
                segment
            })
            .collect::<Vec<_>>();
        let router = TopClustersBySimilarityCollector::new(
            field,
            query.to_vec(),
            probe_params(self),
            match_fraction,
        )
        .expect("vector routing parameters should be valid")
        .with_budget(budget)
        .without_candidate_limit();
        let candidates = router
            .collect_segments(&segments, |ord| {
                pgrx::check_for_interrupts();
                if let Some(stats) = &self.directory.io_stats {
                    stats.end_segment(self.searcher.segment_reader(ord).segment_id());
                }
            })
            .inspect_err(|error| report_vector_error(self.index_rel.name(), error))
            .expect("vector routing should not fail");
        let mut by_segment = crate::api::HashMap::default();
        for candidate in candidates {
            by_segment
                .entry(candidate.node.0)
                .or_insert_with(Vec::new)
                .push(candidate);
        }
        VectorRoutingResults {
            budget,
            candidates: by_segment,
            statistics: router.take_statistics(),
        }
    }

    /// Validates this reader's visible vector headers once, including an unsuccessful check.
    /// An unsupported format raises a PostgreSQL error and does not return; other errors are returned.
    pub fn validate_vector_segments(&self) -> Result<()> {
        let result = self.vector_segments_valid.get_or_init(|| {
            self.searcher
                .segment_readers()
                .iter()
                .try_for_each(SegmentReader::validate_vector_format)
        });
        match result {
            Ok(()) => Ok(()),
            Err(error) => match vector_format_error_report(self.index_rel.name(), error) {
                Some(report) => {
                    report.report(pgrx::PgLogLevel::ERROR);
                    unreachable!("PostgreSQL ERROR reports do not return")
                }
                None => Err(error.clone().into()),
            },
        }
    }

    /// Returns the minimum and maximum heap block numbers represented in the segment.
    pub fn block_bounds(segment: &SegmentReader) -> Result<Option<RangeInclusive<BlockNumber>>> {
        let field = segment.schema().get_field(CTID_FIELD_NAME)?;
        let stats = SegmentStats::of_reader(segment)?;
        let empirical = stats
            .map(|stats| stats.empirical(field))
            .transpose()?
            .flatten();
        let (min, max) = if let Some(EmpiricalStats {
            min: PdbOwnedValue::U64(min),
            max: PdbOwnedValue::U64(max),
            nullable: false,
        }) = empirical
        {
            (min, max)
        } else {
            let ctids = segment.fast_fields().u64(CTID_FIELD_NAME)?;
            if ctids.get_cardinality() != Cardinality::Full || ctids.num_docs() != segment.max_doc()
            {
                return Ok(None);
            }
            (ctids.min_value(), ctids.max_value())
        };
        let first =
            BlockNumber::try_from(min >> 16).context("heap block number exceeds BlockNumber")?;
        let last =
            BlockNumber::try_from(max >> 16).context("heap block number exceeds BlockNumber")?;
        Ok(Some(first..=last))
    }

    fn open_index_components(
        index_relation: &PgSearchRelation,
        mvcc_style: MvccSatisfies,
        needs_tokenizer_manager: bool,
        io_stats: Option<io_stats::Trace>,
    ) -> Result<IndexComponents> {
        let _metadata = io_stats.as_ref().map(|stats| stats.external("Metadata"));
        #[cfg(any(test, feature = "pg_test"))]
        test_support::INDEX_COMPONENT_OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let cleanup_lock = Arc::new(MetaPage::admit_reader(index_relation));

        let mut directory = mvcc_style.directory(index_relation);
        directory.io_stats = io_stats;
        let mut index = crate::index::open_index(directory.clone())?;
        index.settings_mut().bitmap_postings.use_for_queries = gucs::enable_bitmap_postings();
        let total_segment_count = directory
            .total_segment_count()
            .load(std::sync::atomic::Ordering::Relaxed);
        let total_docs = directory
            .total_docs()
            .load(std::sync::atomic::Ordering::Relaxed) as u64;
        let schema = index_relation.schema()?;
        if needs_tokenizer_manager {
            setup_tokenizers(index_relation, &mut index)?;
        }

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let searcher = reader.searcher();
        let segment_stats_snapshot = SegmentStatsSnapshot::capture(&searcher, &directory);

        Ok(IndexComponents {
            cleanup_lock,
            directory,
            index,
            segment_stats_snapshot,
            reader,
            searcher,
            total_segment_count,
            total_docs,
            schema,
        })
    }

    /// Open a tantivy index where, if searched, will return zero results, but has access to all
    /// the underlying [`SegmentReader`]s and such as specified by the `mvcc_style`.
    pub fn empty(index_relation: &PgSearchRelation, mvcc_style: MvccSatisfies) -> Result<Self> {
        Self::open(
            index_relation,
            Arc::new(SearchQueryInput::Empty),
            false,
            mvcc_style,
        )
    }

    /// Open a tantivy index that, when searched, will return the results of the specified [`SearchQueryInput`].
    pub fn open(
        index_relation: &PgSearchRelation,
        search_query_input: Arc<SearchQueryInput>,
        need_scores: bool,
        mvcc_style: MvccSatisfies,
    ) -> Result<Self> {
        let needs_tokenizer_manager = search_query_input.needs_tokenizer();
        Self::open_with_context(
            index_relation,
            search_query_input,
            need_scores,
            mvcc_style,
            None,
            None,
            needs_tokenizer_manager,
            None,
        )
    }

    /// Open a tantivy index with optional expression context for proper postgres expression evaluation
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_context(
        index_relation: &PgSearchRelation,
        search_query_input: Arc<SearchQueryInput>,
        need_scores: bool,
        mvcc_style: MvccSatisfies,
        expr_context: Option<NonNull<pgrx::pg_sys::ExprContext>>,
        planstate: Option<NonNull<pgrx::pg_sys::PlanState>>,
        needs_tokenizer_manager: bool,
        io_stats: Option<io_stats::Trace>,
    ) -> Result<Self> {
        let scan_init_start = Instant::now();
        let scan_init_io = io_stats.as_ref().map(io_stats::Trace::begin_scan_init);
        // Derive the tokenizer need from the query as well as the caller's flag: a caller
        // passing `false` alongside a query that tokenizes must not silently parse wrong.
        let needs_tokenizer_manager =
            needs_tokenizer_manager || search_query_input.needs_tokenizer();
        let components = Self::open_index_components(
            index_relation,
            mvcc_style,
            needs_tokenizer_manager,
            io_stats,
        )?;
        let mut reader = Self::from_components(
            index_relation,
            components,
            search_query_input,
            need_scores,
            expr_context,
            planstate,
        )?;
        drop(scan_init_io);
        reader.scan_init_ns = scan_init_start.elapsed().as_nanos() as u64;
        Ok(reader)
    }

    /// Build a reader over `manifest`'s already-open components: same searcher, same frozen
    /// segment set, no additional I/O. A fresh open would also install the index's
    /// tokenizers, so [`register_tokenizers`] does that here, into the managers the
    /// manifest's searcher already shares.
    ///
    /// [`register_tokenizers`]: crate::index::search::register_tokenizers
    pub fn from_manifest(
        manifest: &SearchIndexManifest,
        index_relation: &PgSearchRelation,
        search_query_input: Arc<SearchQueryInput>,
        need_scores: bool,
        expr_context: Option<NonNull<pgrx::pg_sys::ExprContext>>,
        needs_tokenizer_manager: bool,
    ) -> Result<Self> {
        let scan_init_start = Instant::now();
        let scan_init_io = manifest
            .components()
            .directory
            .io_stats
            .as_ref()
            .map(io_stats::Trace::begin_scan_init);
        if needs_tokenizer_manager || search_query_input.needs_tokenizer() {
            crate::index::search::register_tokenizers(
                index_relation,
                &manifest.components().index,
            )?;
        }
        let mut reader = Self::from_components(
            index_relation,
            manifest.components().clone(),
            search_query_input,
            need_scores,
            expr_context,
            None,
        )?;
        drop(scan_init_io);
        reader.scan_init_ns = scan_init_start.elapsed().as_nanos() as u64;
        Ok(reader)
    }

    /// The shared tail of [`Self::open_with_context`] and [`Self::from_manifest`].
    fn from_components(
        index_relation: &PgSearchRelation,
        components: IndexComponents,
        search_query_input: Arc<SearchQueryInput>,
        need_scores: bool,
        expr_context: Option<NonNull<pgrx::pg_sys::ExprContext>>,
        planstate: Option<NonNull<pgrx::pg_sys::PlanState>>,
    ) -> Result<Self> {
        let IndexComponents {
            cleanup_lock,
            directory,
            index,
            segment_stats_snapshot,
            reader,
            searcher,
            total_segment_count,
            total_docs,
            schema,
        } = components;

        let index_created_by_version = {
            let _metadata = directory
                .io_stats
                .as_ref()
                .map(|stats| stats.external("Metadata"));
            index_relation.created_by_version()
        };
        let need_scores = need_scores || search_query_input.need_scores();
        let parser = || {
            QueryParser::for_index(
                &index,
                schema.fields().map(|(field, _)| field).collect::<Vec<_>>(),
            )
        };
        let pruning_query = SegmentPruner::has_prunable_predicate(&schema, &search_query_input)
            .then(|| search_query_input.clone());
        let estimate_from_statistics = search_query_input.supports_statistics_estimation();
        let query = Arc::unwrap_or_clone(search_query_input)
            .into_tantivy_query(
                &schema,
                index_created_by_version,
                &parser,
                &searcher,
                index_relation.oid(),
                index_relation.rel_oid(),
                expr_context,
                planstate,
            )
            .unwrap_or_else(|e| panic!("{e}"));

        let candidate_segments = (0..searcher.segment_readers().len())
            .map(|_| OnceLock::new())
            .collect();

        Ok(Self {
            index_rel: index_relation.clone(),
            searcher,
            schema,
            underlying_reader: reader,
            underlying_index: index,
            query: Arc::from(query),
            estimate_from_statistics,
            segment_stats_snapshot,
            pruning_query,
            need_scores,
            total_segment_count,
            total_docs,
            index_created_by_version,
            scan_init_ns: 0,
            directory,
            _cleanup_lock: cleanup_lock,
            vector_segments_valid: OnceCell::new(),
            vector_routing_plan: None,
            vector_filter_strategy: None,
            topk_rejected_docs: Default::default(),
            vector_segment_info: true,
            pruning_estimate: OnceLock::new(),
            candidate_segments,
        })
    }

    pub fn segment_ids(&self) -> Vec<SegmentId> {
        self.searcher
            .segment_readers()
            .iter()
            .map(|r| r.segment_id())
            .collect()
    }

    pub fn scan_init_ns(&self) -> u64 {
        self.scan_init_ns
    }

    pub fn add_scan_init_ns(&mut self, elapsed_ns: u64) {
        self.scan_init_ns = self.scan_init_ns.saturating_add(elapsed_ns);
    }

    /// This reader's segment metadata, without selecting a mutable representation.
    pub fn segment_view(&self) -> SegmentView {
        SegmentView::capture(self.searcher.segment_readers(), &self.directory)
    }

    /// Freeze this reader's mutable representation for [`MvccSatisfies::ParallelWorker`].
    pub fn segment_view_for_parallel_workers(&self) -> SegmentView {
        self.segment_view().for_parallel_workers(&self.directory)
    }

    /// Take over this reader's pins on its segments, so they outlive the reader. See
    /// [`SegmentPins`].
    pub fn segment_pins(&self) -> SegmentPins {
        self.directory.segment_pins(self._cleanup_lock.clone())
    }

    pub fn cleanup_admission(&self) -> Arc<CleanupAdmission> {
        self._cleanup_lock.clone()
    }

    pub fn need_scores(&self) -> bool {
        self.need_scores
    }

    /// The compiled query. Segment pruning happens in the reader's search and collection
    /// methods, not in the query.
    pub fn query(&self) -> Arc<dyn Query> {
        self.query.clone()
    }

    /// Returns a reader matching the same documents as `self` but scoring each one `score`.
    pub fn with_constant_score(mut self, score: Score) -> Self {
        self.query = Arc::new(ConstScoreQuery::new(self.query.box_clone(), score));
        self
    }

    /// Conjoin a zero-scoring filter without changing how the original query computes scores.
    pub fn inject_filter(&mut self, filter: Box<dyn Query>) {
        let mut query = self.query.box_clone();
        if self.need_scores && query.is::<BooleanQuery>() {
            // Flattening the conjunction can change the order of floating-point score additions.
            query = Box::new(BoostQuery::new(query, 1.0));
        }
        self.inject_and_query(query, filter);
    }

    /// Pruning still uses the original query input because adding a conjunction can only
    /// narrow the result. Keep the compiled query so resolved Params are preserved.
    fn inject_and_query(&mut self, query: Box<dyn Query>, additional_query: Box<dyn Query>) {
        self.query = Arc::new(BooleanQuery::intersection(vec![query, additional_query]));
        self.pruning_estimate = OnceLock::new();
        self.estimate_from_statistics = false;
    }

    /// Pruning keeps deciding from the original query input, which stays correct because a
    /// further AND never makes a rejected segment match. The compiled query is kept as is: it may
    /// contain Params resolved with an execution ExprContext.
    pub fn and_query(mut self, additional_query: Box<dyn Query>) -> Self {
        self.inject_and_query(self.query.box_clone(), additional_query);
        self
    }

    /// Compiles a non-empty slice of `disjunct_queries` into a single `Occur::Should` union query.
    fn make_disjunct_union_query(
        &self,
        disjunct_queries: &[Arc<SearchQueryInput>],
    ) -> Option<Box<dyn Query>> {
        if disjunct_queries.is_empty() {
            return None;
        }
        let mut should_clauses: Vec<(tantivy::query::Occur, Box<dyn Query>)> = disjunct_queries
            .iter()
            .map(|q| (tantivy::query::Occur::Should, self.make_query(q, None)))
            .collect();
        if should_clauses.len() == 1 {
            Some(should_clauses.pop().unwrap().1)
        } else {
            Some(Box::new(tantivy::query::BooleanQuery::new(should_clauses)))
        }
    }

    /// Build a reader for Sorted Access (`SA`) over a `ScanMode::Disjunctive` leaf that has a
    /// nonzero constant base score and multiple local disjuncts.
    ///
    /// Folds `(((base + q_0) + q_1) + ...)` in tag order (matching `ScanMode::Tagged` /
    /// `HashJoinExec` bit-for-bit in `f32`) while intersecting with `ConstScore(q_0 OR q_1 ..., 0.0)`
    /// so `SA` only visits documents matching at least one local disjunct and never scans
    /// base-only rows.
    pub fn with_disjunctive_scored_base_sa_queries(
        mut self,
        disjunct_queries: &[Arc<SearchQueryInput>],
    ) -> Self {
        use tantivy::query::Occur;
        let Some(disjunct_union) = self.make_disjunct_union_query(disjunct_queries) else {
            return self;
        };
        let mut folded = self.query.box_clone();
        for query in disjunct_queries {
            if folded.is::<BooleanQuery>() {
                // Keep the order of floating-point additions across nested clauses.
                folded = Box::new(BoostQuery::new(folded, 1.0));
            }
            let mut should = self.make_query(query, None);
            if should.is::<BooleanQuery>() {
                should = Box::new(BoostQuery::new(should, 1.0));
            }
            folded = Box::new(BooleanQuery::new(vec![
                (Occur::Must, folded),
                (Occur::Should, should),
            ]));
        }
        if folded.is::<BooleanQuery>() {
            folded = Box::new(BoostQuery::new(folded, 1.0));
        }
        let disjunct_filter: Box<dyn Query> = Box::new(ConstScoreQuery::new(disjunct_union, 0.0));
        self.inject_and_query(folded, disjunct_filter);
        self
    }

    /// Build a reader for Sorted Access (`SA`) over a disjunctive scan (`ScanMode::Disjunctive`) by
    /// restricting `SA` to documents that match at least one of `disjunct_queries`.
    /// When `replace_query` is true (i.e. `base_query` is `SearchQueryInput::All` and no
    /// additional filter was pushed into `self`), the union of `disjunct_queries` replaces
    /// the `AllQuery` directly so Tantivy can use Block-Max WAND over the disjunct postings.
    /// Otherwise the union is intersected with the reader's query; when that query has a
    /// constant score, tantivy still prunes the union with Block-Max WAND
    /// (`SpecializedScorer::FilteredTermUnion`).
    pub fn with_disjunctive_sa_queries(
        mut self,
        replace_query: bool,
        disjunct_queries: &[Arc<SearchQueryInput>],
    ) -> Self {
        let Some(disjunct_union) = self.make_disjunct_union_query(disjunct_queries) else {
            return self;
        };
        if replace_query {
            self.query = Arc::from(disjunct_union);
            self.pruning_estimate = OnceLock::new();
            self.estimate_from_statistics = false;
            self
        } else {
            self.and_query(disjunct_union)
        }
    }

    /// Compiled without an expression context: only the reader's own query carries resolved
    /// Params, and it is kept as is.
    #[cfg(any(test, feature = "pg_test"))]
    pub fn and_query_input(&self, query: &SearchQueryInput) -> Self {
        self.clone().and_query(self.make_query(query, None))
    }

    fn pruner(&self) -> SegmentPruner<'_> {
        SegmentPruner::new(
            &self.segment_stats_snapshot,
            &self.schema,
            self.index_created_by_version,
        )
    }

    /// Whether a search would visit `ord`: it has live docs and the static `pruning_query`
    /// does not exclude it.
    pub fn is_candidate(&self, ord: SegmentOrdinal) -> bool {
        *self.candidate_segments[ord as usize].get_or_init(|| {
            self.segment_num_docs(self.searcher.segment_reader(ord)) > 0
                && self
                    .pruning_query
                    .as_ref()
                    .is_none_or(|query| self.pruner().can_match(ord, query))
        })
    }

    fn directory_segment_num_docs(directory: &MVCCDirectory, reader: &SegmentReader) -> u64 {
        directory
            .segment_num_docs(&reader.segment_id())
            .map(|n| n as u64)
            .unwrap_or_else(|| u64::from(reader.num_docs()))
    }

    fn segment_num_docs(&self, reader: &SegmentReader) -> u64 {
        Self::directory_segment_num_docs(&self.directory, reader)
    }

    /// Compiles a tantivy `Weight` for a tagged search query.
    pub fn compile_match_weight(
        &self,
        query_input: &SearchQueryInput,
        need_scores: bool,
    ) -> tantivy::Result<Box<dyn tantivy::query::Weight>> {
        let tantivy_query = self.make_query(query_input, None);
        tantivy_query.weight(enable_scoring(need_scores, self.searcher()))
    }

    /// Count matched docs by summing `Weight::count` across segments.
    ///
    /// For term-like queries (term, or term wrapped in boost/const-score) on
    /// segments without deletes this reads the stored doc_freq from the term
    /// dictionary without touching postings; other queries drain their
    /// docsets without scoring or collection overhead. Counts raw index
    /// entries: no MVCC filtering.
    pub fn count_matched_docs(&self) -> tantivy::Result<u64> {
        let weight = self
            .query
            .weight(enable_scoring(self.need_scores, &self.searcher).with_bitmap_postings(true))?;
        let mut total = 0u64;
        for (_, segment_reader) in self.candidate_segment_readers() {
            total += u64::from(weight.count(segment_reader)?);
        }
        Ok(total)
    }

    pub fn weight(&self) -> Box<dyn Weight> {
        self.query
            .weight(enable_scoring(self.need_scores, &self.searcher))
            .expect("weight should be constructable")
    }

    fn make_query(
        &self,
        search_query_input: &SearchQueryInput,
        expr_context: Option<NonNull<pgrx::pg_sys::ExprContext>>,
    ) -> Box<dyn Query> {
        search_query_input
            .clone()
            .into_tantivy_query(
                &self.schema,
                self.index_created_by_version,
                &|| {
                    QueryParser::for_index(
                        &self.underlying_index,
                        self.schema
                            .fields()
                            .map(|(field, _)| field)
                            .collect::<Vec<_>>(),
                    )
                },
                &self.searcher,
                self.index_rel.oid(),
                self.index_rel.rel_oid(),
                expr_context,
                None, // no planstate
            )
            .unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn index_created_by_version(&self) -> Option<Version> {
        self.index_created_by_version
    }

    pub fn get_doc(&self, doc_address: DocAddress) -> tantivy::Result<TantivyDocument> {
        self.searcher.doc(doc_address)
    }

    /// Returns the index size, in bytes, according to tantivy
    pub fn byte_size(&self) -> Result<u64> {
        Ok(self
            .underlying_reader
            .searcher()
            .space_usage()
            .map(|space| space.total().get_bytes())?)
    }

    /// The full frozen view, including segments excluded from this reader's search.
    pub fn segment_readers(&self) -> &[SegmentReader] {
        self.searcher.segment_readers()
    }

    pub fn schema(&self) -> &SearchIndexSchema {
        &self.schema
    }

    /// Collect the visible CTID of every matching document into a memory-bounded [`KeySet`],
    /// resolving HOT chains against the active snapshot before building the set.
    pub fn collect_ctidset(&self, visibility: &mut VisibilityChecker) -> KeySet {
        const VISIBILITY_BATCH_SIZE: usize = 1024;

        visibility.set_ffhelper(Arc::new(FFHelper::for_ctid(self)));

        let mut search_results = self.search();
        let mut doc_ids = Vec::with_capacity(VISIBILITY_BATCH_SIZE);
        let mut resolved = Vec::with_capacity(VISIBILITY_BATCH_SIZE);
        let mut visible_ctids = Vec::new().into_iter();

        KeySet::build_from(std::iter::from_fn(move || {
            loop {
                if let Some(ctid) = visible_ctids.next() {
                    return Some(
                        TantivyValue::try_from(ctid)
                            .expect("ctid should convert to a Tantivy value"),
                    );
                }

                let seg = search_results.current_segment()?;
                let seg_ord = seg.segment_ord();

                doc_ids.clear();
                while doc_ids.len() < VISIBILITY_BATCH_SIZE {
                    if let Some((_, doc_addr)) = seg.next() {
                        doc_ids.push(doc_addr.doc_id);
                    } else {
                        break;
                    }
                }

                if doc_ids.is_empty() {
                    search_results.current_segment_pop();
                    continue;
                }

                let ctids = visibility.resolve_segment_docs(seg_ord, &doc_ids, &mut resolved);
                visible_ctids = ctids.iter_visible().collect::<Vec<_>>().into_iter();
            }
        }))
    }

    pub fn searcher(&self) -> &Searcher {
        &self.searcher
    }

    /// Returns the total number of segments in the index, according to the MVCC directory.
    pub fn total_segment_count(&self) -> usize {
        self.total_segment_count
    }

    /// Selects the MVCC segment-loading strategy for plan-time estimation.
    ///
    /// When the query contains predicates that can prune segments via `.stats`, open all segment
    /// headers (`MvccSatisfies::Snapshot` — which is lazy and does not open segment components)
    /// so `SegmentPruner` can filter to candidate segments before estimating. Otherwise, open only
    /// the largest segment (`MvccSatisfies::LargestSegment`).
    ///
    /// TODO: <https://github.com/paradedb/paradedb/issues/6976> will maintain persistent, index-wide
    /// summary statistics so estimation no longer needs to sample a single largest segment.
    pub fn mvcc_for_estimation(
        index_relation: &PgSearchRelation,
        search_query_input: &SearchQueryInput,
    ) -> MvccSatisfies {
        if index_relation
            .schema()
            .is_ok_and(|schema| SegmentPruner::has_prunable_predicate(&schema, search_query_input))
        {
            MvccSatisfies::Snapshot
        } else {
            MvccSatisfies::LargestSegment
        }
    }

    /// Returns the number of candidate segments after static pruning when all segments are
    /// loaded (`MvccSatisfies::Snapshot`), or `total_segment_count` when opened with
    /// `MvccSatisfies::LargestSegment`.
    pub fn estimated_segment_count(&self) -> usize {
        if self.pruning_query.is_some()
            && self.searcher.segment_readers().len() == self.total_segment_count
        {
            self.segment_pruning_estimate().candidate_segments
        } else {
            self.total_segment_count
        }
    }

    /// Estimates the number of candidate segments for `search_query_input` without building a
    /// Tantivy `Query` or `TokenizerManager`.
    ///
    /// When `search_query_input` contains a prunable predicate, opens `MvccSatisfies::Snapshot`
    /// and counts segments that survive [`SegmentPruner`]. Otherwise, counts the segments of the
    /// segment list visible to the snapshot, without opening the index.
    pub fn estimate_segment_count(
        index_relation: &PgSearchRelation,
        schema: &SearchIndexSchema,
        search_query_input: Option<Arc<SearchQueryInput>>,
    ) -> usize {
        if let Some(query) = search_query_input
            && SegmentPruner::has_prunable_predicate(schema, &query)
        {
            let index_created_by_version = index_relation.created_by_version();
            let components =
                Self::open_index_components(index_relation, MvccSatisfies::Snapshot, false, None)
                    .expect("custom_scan: should be able to open index");
            let pruner = SegmentPruner::new(
                &components.segment_stats_snapshot,
                &components.schema,
                index_created_by_version,
            );
            components
                .searcher
                .segment_readers()
                .iter()
                .enumerate()
                .filter(|&(ord, reader)| {
                    Self::directory_segment_num_docs(&components.directory, reader) > 0
                        && pruner.can_match(ord as SegmentOrdinal, &query)
                })
                .count()
        } else {
            // SAFETY: `index_relation` is an open pg_search index whose schema is `schema`, read
            // in a transaction during planning.
            unsafe {
                load_metas(
                    index_relation,
                    &SegmentMetaInventory::default(),
                    &MvccSatisfies::LargestSegment,
                    schema.tantivy_schema(),
                )
            }
            .expect("custom_scan: should be able to read the segment list")
            .total_segments
        }
    }

    /// Returns the total number of docs in the index, according to the MVCC directory.
    pub fn total_docs(&self) -> u64 {
        self.total_docs
    }

    fn non_empty_segment_count(&self) -> usize {
        self.searcher
            .segment_readers()
            .iter()
            .filter(|r| self.segment_num_docs(r) > 0)
            .count()
    }

    fn pruning_estimate_from_candidates(
        &self,
        candidates: &[(SegmentOrdinal, &SegmentReader)],
    ) -> SegmentPruningEstimate {
        let non_empty_segments = self.non_empty_segment_count();
        let candidate_segments = candidates.len();
        let candidate_docs = if self.pruning_query.is_none() {
            self.total_docs
        } else {
            candidates
                .iter()
                .map(|(_, r)| self.segment_num_docs(r))
                .sum()
        };
        SegmentPruningEstimate {
            candidate_segments,
            pruned_segments: non_empty_segments.saturating_sub(candidate_segments),
            candidate_docs,
        }
    }

    /// Returns the cached segment pruning estimate if it has already been computed.
    pub fn cached_segment_pruning_estimate(&self) -> Option<SegmentPruningEstimate> {
        self.pruning_estimate.get().copied()
    }

    /// Counts the candidate and pruned segments in this reader's snapshot.
    pub fn segment_pruning_estimate(&self) -> SegmentPruningEstimate {
        *self.pruning_estimate.get_or_init(|| {
            if self.pruning_query.is_none() {
                SegmentPruningEstimate {
                    candidate_segments: self.non_empty_segment_count(),
                    pruned_segments: 0,
                    candidate_docs: self.total_docs,
                }
            } else {
                let candidates: Vec<(SegmentOrdinal, &SegmentReader)> =
                    self.candidate_segment_readers().collect();
                self.pruning_estimate_from_candidates(&candidates)
            }
        })
    }

    pub fn segment_stats_snapshot(&self) -> &Arc<SegmentStatsSnapshot> {
        &self.segment_stats_snapshot
    }

    /// Returns the sort order of the index segments, if the index was created with `sort_by`.
    ///
    /// This reads from the Tantivy index settings stored in the index metadata.
    /// Returns `None` if the index was not created with segment sorting.
    pub fn sort_order(&self) -> Option<SortByField> {
        let settings = self.underlying_index.settings();
        settings.sort_by_field.as_ref().map(|sort_field| {
            let direction = match sort_field.order {
                Order::Asc => SortByDirection::Asc,
                Order::Desc => SortByDirection::Desc,
            };
            SortByField::new(FieldName::from(sort_field.field.clone()), direction)
        })
    }

    pub fn validate_checksum(&self) -> Result<std::collections::HashSet<PathBuf>> {
        Ok(self.underlying_index.validate_checksum()?)
    }

    /// The highlighter for `column`, built over every indexed field the column is stored under.
    ///
    /// A column can back more than one field: an alias carries its own tokenizer over the same
    /// text, and a column indexed only through an aliased expression has no field of its own.
    /// Which of those fields a query matched cannot be read off the index, because term
    /// lookups go through the segment readers and an empty index reports that nothing is
    /// addressed at all. So the fields come from the index settings, and the generator selects
    /// fragments over the union of their matches.
    ///
    /// Nothing under a `must_not` is highlighted. In a text field that a proximity clause
    /// searches, only the occurrences the clause matches are: see [`FieldFilter`].
    pub fn highlighter(
        &self,
        field_name: impl AsRef<str> + Display,
        query: &SearchQueryInput,
        expr_context: Option<NonNull<pgrx::pg_sys::ExprContext>>,
    ) -> Highlighter {
        let query = &without_exclusions(query);
        let fields = self.snippet_fields(&field_name);
        let generator = SnippetGenerator::create_for_fields(
            &self.searcher,
            &self.make_query(query, expr_context),
            fields.iter().map(|field| field.field()).collect::<Vec<_>>(),
        )
        .unwrap_or_else(|err| {
            panic!("failed to create snippet generator for field: {field_name}... {err}")
        });

        let (rest, clauses) = split_proximity(query);
        let mut filters = Vec::new();
        if !clauses.is_empty() {
            let rest = self.make_query(&rest, expr_context);
            // A JSON field keeps highlighting every occurrence: its terms carry a path.
            for field in fields.iter().filter(|field| field.is_text()) {
                filters.extend(self.field_filter(field.field(), &clauses, rest.as_ref()));
            }
        }
        Highlighter::new(generator, filters)
    }

    /// What a snippet replays on the text of `field`. `None` when no clause searches it.
    fn field_filter(
        &self,
        field: Field,
        clauses: &[(FieldName, ProximityClause)],
        rest: &dyn Query,
    ) -> Option<FieldFilter> {
        let clauses: Vec<ProximityClause> = clauses
            .iter()
            .filter(|(name, _)| {
                self.schema
                    .search_field(name.root())
                    .is_some_and(|search_field| search_field.field() == field)
            })
            .map(|(_, clause)| clause.clone())
            .collect();
        if clauses.is_empty() {
            return None;
        }

        // Terms as the snippet generator collects them: across every segment. A regex is
        // capped per segment on the index, so a row can highlight a term its own segment
        // cut off, as the generator does with the terms of the rest of the query.
        let mut open_terms = std::collections::HashSet::new();
        let mut expansions = Expansions::new();
        for segment_reader in self.searcher.segment_readers() {
            rest.query_terms(field, segment_reader, &mut |term, _| {
                if term.field() == field
                    && let Some(text) = term.value().as_str()
                {
                    open_terms.insert(text.to_lowercase());
                }
            });
            for leaf in clauses.iter().flat_map(leaves) {
                if let ProximityClause::Regex {
                    pattern,
                    max_expansions,
                } = leaf
                {
                    let terms = leaf
                        .terms(field, Some(segment_reader))
                        .unwrap_or_else(|err| panic!("failed to expand regex {pattern:?}: {err}"));
                    expansions
                        .entry((pattern.as_str().to_string(), *max_expansions))
                        .or_default()
                        .extend(terms.map(|term| term.into_owned()));
                }
            }
        }

        let analyzer = self
            .searcher
            .index()
            .tokenizer_for_field(field)
            .unwrap_or_else(|err| panic!("no tokenizer for field {field:?}: {err}"));
        Some(FieldFilter::new(
            field, analyzer, clauses, expansions, open_terms,
        ))
    }

    /// The fields a snippet of `column` reads: the field named after it, and every other text
    /// field backed by the same column.
    fn snippet_fields(
        &self,
        field_name: &(impl AsRef<str> + Display),
    ) -> Vec<crate::schema::SearchField> {
        let named = self.schema.search_field(field_name);
        if let Some(field) = &named
            && !(field.is_text() || field.is_json())
        {
            panic!(
                "failed to create snippet generator for field: {field_name}... can only highlight text fields"
            )
        }

        let mut fields: Vec<_> = named.into_iter().collect();
        let siblings: Vec<_> = self
            .fields_backed_by(field_name.as_ref())
            .into_iter()
            .filter(|sibling| sibling.is_text() || sibling.is_json())
            .filter(|sibling| !fields.iter().any(|field| field.field() == sibling.field()))
            .collect();
        fields.extend(siblings);
        if fields.is_empty() {
            panic!(
                "cannot generate snippet for field {field_name} because it was not found in the index"
            )
        }
        fields
    }

    /// Every indexed field whose text comes from the heap column `column`.
    ///
    /// Two spellings reach the same column: a field configured with the column as its source,
    /// which the schema resolves on its own, and an indexed expression carrying an alias,
    /// whose source column is only recoverable by looking at the expression's `Var`. A column
    /// indexed solely through the second spelling has no field of its own, so this is also
    /// what lets highlighting resolve it at all.
    fn fields_backed_by(&self, column: &str) -> Vec<crate::schema::SearchField> {
        let mut fields = self.schema.fields_sourced_from(column);
        let Some(heaprel) = self.index_rel.heap_relation() else {
            return fields;
        };
        let expressions = self.index_rel.index_expressions();
        for (field, data) in self.schema.categorized_fields().iter() {
            let crate::postgres::utils::FieldSource::Expression { att_idx, .. } = data.source
            else {
                continue;
            };
            if fields.iter().any(|existing| existing == field) {
                continue;
            }
            let matches_column = unsafe {
                expressions
                    .get_ptr(att_idx)
                    .map(|expr| crate::postgres::utils::strip_tokenizer_cast(expr.cast()))
                    .and_then(|node| crate::nodecast!(Var, node))
                    .and_then(|var| crate::api::operator::attname_from_var(&heaprel, var))
                    .is_some_and(|attname| attname.as_ref() == column)
            };
            if matches_column {
                fields.push(field.clone());
            }
        }
        fields
    }

    /// Search the Tantivy index for matching documents.
    ///
    /// The order of returned docs is unspecified.
    ///
    /// It has no understanding of Postgres MVCC visibility.  It is the caller's responsibility to
    /// handle that, if it's necessary.
    pub fn search(&self) -> MultiSegmentSearchResults {
        self.search_segments(
            self.searcher()
                .segment_readers()
                .iter()
                .map(|s| s.segment_id()),
        )
    }

    /// Search specific index segments for matching documents.
    ///
    /// The order of returned docs is unspecified.
    ///
    /// It has no understanding of Postgres MVCC visibility.  It is the caller's responsibility to
    /// handle that, if it's necessary.
    pub fn search_segments(
        &self,
        segment_ids: impl Iterator<Item = SegmentId>,
    ) -> MultiSegmentSearchResults {
        let weight = Arc::new(LazyWeight::new(
            self.query(),
            self.need_scores,
            self.searcher.clone(),
        ));
        let iterators = self
            .segment_readers_in_segments(segment_ids)
            .map(|(segment_ord, segment_reader)| {
                ScorerIter::new(
                    DeferredScorer::new(Arc::clone(&weight), segment_reader.clone()),
                    segment_ord,
                    segment_reader.clone(),
                )
            })
            .collect();

        MultiSegmentSearchResults {
            searcher: self.searcher.clone(),
            iterators,
            lazy_iterators: None,
            lazy_estimated_rows: None,
        }
    }

    /// Search specific index segments with different queries for fully included vs partially included segments.
    ///
    /// Fully included segments evaluate against `self` (the unconstrained base query),
    /// while partially included segments also evaluate `partition_bounds`. Both variants share
    /// the base query weight, so scored text preparation runs only once per task.
    pub fn search_segments_with_range_filter(
        &self,
        segments: &PartitionSegments,
        partition_bounds: &SearchQueryInput,
    ) -> MultiSegmentSearchResults {
        let included = segments.included.iter().copied();
        let partially_included = segments.partially_included.iter().copied();
        let unconstrained_weight = Arc::new(LazyWeight::new(
            self.query(),
            self.need_scores,
            self.searcher.clone(),
        ));
        let range_query = Box::new(ConstScoreQuery::new(
            self.make_query(partition_bounds, None),
            0.0,
        ));
        let constrained_weight = Arc::new(unconstrained_weight.and_query(range_query));
        let mut iterators = Vec::new();
        for (segment_ord, segment_reader) in self.segment_readers_in_segments(included) {
            iterators.push(ScorerIter::new(
                DeferredScorer::new(Arc::clone(&unconstrained_weight), segment_reader.clone()),
                segment_ord,
                segment_reader.clone(),
            ));
        }
        for (segment_ord, segment_reader) in self.segment_readers_in_segments(partially_included) {
            iterators.push(ScorerIter::new(
                DeferredScorer::new(Arc::clone(&constrained_weight), segment_reader.clone()),
                segment_ord,
                segment_reader.clone(),
            ));
        }
        MultiSegmentSearchResults {
            searcher: self.searcher.clone(),
            iterators,
            lazy_iterators: None,
            lazy_estimated_rows: None,
        }
    }

    /// Prepare reusable base query weights for Random Access (`RA`) point lookups in `lazy_sort` mode.
    ///
    /// When `disjunct_queries` is non-empty (`ScanMode::Disjunctive` scans), prepares `disjunct_weight`
    /// over the union of `disjunct_queries` to drive `RaMatchFilter::MatchedOnly` probes and report
    /// disjunct membership without `ActiveTagScorer`. When `constant_base_score != 0.0`, preserves
    /// the base filter's score (folding per-disjunct weights in tag order when there are multiple
    /// local disjuncts).
    pub fn prepare_ra_lookup_weights(
        &self,
        range_target: Option<&(PartitionSegments, SearchQueryInput)>,
        unconstrained_is_match_all: bool,
        disjunct_queries: &[Arc<SearchQueryInput>],
        constant_base_score: Score,
    ) -> RaLookupWeights {
        let unconstrained = if unconstrained_is_match_all {
            RaBaseFilter::MatchAll
        } else {
            let contributes_score = self.need_scores && disjunct_queries.is_empty();
            let weight = Arc::new(LazyWeight::new(
                self.query(),
                contributes_score,
                self.searcher.clone(),
            ));
            if contributes_score {
                RaBaseFilter::Scored(weight)
            } else {
                RaBaseFilter::Filter(weight)
            }
        };
        let constrained = range_target.map(|(segments, partition_bounds)| {
            let range_query = Box::new(ConstScoreQuery::new(
                self.make_query(partition_bounds, None),
                0.0,
            ));
            let filter = match &unconstrained {
                RaBaseFilter::MatchAll => RaBaseFilter::Filter(Arc::new(LazyWeight::new(
                    Arc::from(*range_query),
                    false,
                    self.searcher.clone(),
                ))),
                RaBaseFilter::Filter(base) => {
                    RaBaseFilter::Filter(Arc::new(base.and_query(range_query)))
                }
                RaBaseFilter::Scored(base) => {
                    RaBaseFilter::Scored(Arc::new(base.and_query(range_query)))
                }
            };
            (segments.clone(), filter)
        });
        let disjunct_weight = self
            .make_disjunct_union_query(disjunct_queries)
            .map(|union_query| {
                Arc::new(LazyWeight::new(
                    union_query.into(),
                    self.need_scores,
                    self.searcher.clone(),
                ))
            });
        let ordered_disjunct_weights = (self.need_scores
            && constant_base_score != 0.0
            && disjunct_queries.len() > 1)
            .then(|| {
                disjunct_queries
                    .iter()
                    .map(|q| {
                        Arc::new(LazyWeight::new(
                            self.make_query(q, None).into(),
                            true,
                            self.searcher.clone(),
                        ))
                    })
                    .collect()
            });

        RaLookupWeights {
            unconstrained,
            constrained,
            disjunct_weight,
            constant_base_score,
            ordered_disjunct_weights,
        }
    }

    /// Execute a Random Access (`RA`) point lookup against the index using pre-prepared
    /// [`RaLookupWeights`], skipping segments that contain no un-emitted matching documents.
    ///
    /// `match_filter` controls whether a `ScanMode::Disjunctive` scan returns only disjunct-matched
    /// rows (`RaMatchFilter::MatchedOnly`) or all rows matching `base_query` (`RaMatchFilter::All`),
    /// independently of `score_threshold`.
    pub fn search_ra_lookup(
        &self,
        weights: &RaLookupWeights,
        lookup_query: Box<dyn Query>,
        match_filter: RaMatchFilter,
        score_threshold: Option<Score>,
        emitted_docs: &mut TopKEmittedDocs,
    ) -> Vec<RaLookupHit> {
        let lookup_weight = lookup_query
            .weight(EnableScoring::disabled_from_searcher(&self.searcher))
            .expect("lookup weight should be constructable");
        let mut results = Vec::new();

        if let Some((ref segments, ref constrained_filter)) = weights.constrained {
            for (segment_ord, segment_reader) in
                self.segment_readers_in_segments(segments.included.iter().copied())
            {
                self.search_ra_segment(
                    segment_ord,
                    segment_reader,
                    &weights.unconstrained,
                    weights,
                    lookup_weight.as_ref(),
                    match_filter,
                    score_threshold,
                    emitted_docs,
                    &mut results,
                );
            }
            for (segment_ord, segment_reader) in
                self.segment_readers_in_segments(segments.partially_included.iter().copied())
            {
                self.search_ra_segment(
                    segment_ord,
                    segment_reader,
                    constrained_filter,
                    weights,
                    lookup_weight.as_ref(),
                    match_filter,
                    score_threshold,
                    emitted_docs,
                    &mut results,
                );
            }
        } else {
            for (segment_ord, segment_reader) in self.candidate_segment_readers() {
                self.search_ra_segment(
                    segment_ord,
                    segment_reader,
                    &weights.unconstrained,
                    weights,
                    lookup_weight.as_ref(),
                    match_filter,
                    score_threshold,
                    emitted_docs,
                    &mut results,
                );
            }
        }

        results
    }

    /// Evaluates a single segment for [`Self::search_ra_lookup`] according to its [`RaBaseFilter`].
    #[allow(clippy::too_many_arguments)]
    fn search_ra_segment(
        &self,
        segment_ord: SegmentOrdinal,
        segment_reader: &SegmentReader,
        base_filter: &RaBaseFilter,
        weights: &RaLookupWeights,
        lookup_weight: &dyn Weight,
        match_filter: RaMatchFilter,
        score_threshold: Option<Score>,
        emitted_docs: &mut TopKEmittedDocs,
        results: &mut Vec<RaLookupHit>,
    ) {
        if let Some(base_weight) = base_filter.scored() {
            // When `base_weight` is the sole score source (conjunctive scan), push `threshold`
            // directly into its `PruningScorer` (Block-Max WAND).
            if base_weight.supports_rank_lookup_pruning()
                && let Some(threshold) = score_threshold
            {
                let mut pruning_scorer = base_weight
                    .get()
                    .pruning_scorer(segment_reader, 1.0, threshold)
                    .expect("pruning scorer should be constructable");
                intersect_scorer_with_lookup(
                    segment_ord,
                    segment_reader,
                    pruning_scorer.as_mut(),
                    RaDriverScoreMode::DriverPlusBase(0.0),
                    lookup_weight,
                    Some(threshold),
                    None,
                    emitted_docs,
                    results,
                );
            } else {
                let mut base_scorer = base_weight
                    .get()
                    .scorer(segment_reader, 1.0)
                    .expect("base scorer should be constructable");
                intersect_scorer_with_lookup(
                    segment_ord,
                    segment_reader,
                    base_scorer.as_mut(),
                    RaDriverScoreMode::DriverPlusBase(0.0),
                    lookup_weight,
                    score_threshold,
                    None,
                    emitted_docs,
                    results,
                );
            }
            return;
        }

        // For Tier-1 (`RaMatchFilter::MatchedOnly`), drive from `disjunct_weight` directly so
        // base-only rows are never visited, regardless of `constant_base_score` or whether a
        // disjunct scores `0.0`.
        if match_filter == RaMatchFilter::MatchedOnly {
            let Some(disjunct) = weights.disjunct_weight.as_ref() else {
                return;
            };
            if let Some(ordered_weights) = weights.ordered_disjunct_weights.as_deref() {
                let mut disjunct_scorer = disjunct
                    .get()
                    .scorer(segment_reader, 1.0)
                    .expect("disjunct scorer should be constructable");
                intersect_scorer_with_lookup(
                    segment_ord,
                    segment_reader,
                    disjunct_scorer.as_mut(),
                    RaDriverScoreMode::FromDisjunctScorer {
                        ordered_weights,
                        constant_base_score: weights.constant_base_score,
                    },
                    lookup_weight,
                    score_threshold,
                    base_filter.filter(),
                    emitted_docs,
                    results,
                );
            } else if let Some(threshold) = score_threshold
                && weights.constant_base_score == 0.0
                && disjunct.supports_rank_lookup_pruning()
            {
                let mut pruning_scorer = disjunct
                    .get()
                    .pruning_scorer(segment_reader, 1.0, threshold)
                    .expect("pruning scorer should be constructable");
                intersect_scorer_with_lookup(
                    segment_ord,
                    segment_reader,
                    pruning_scorer.as_mut(),
                    RaDriverScoreMode::DriverPlusBase(0.0),
                    lookup_weight,
                    Some(threshold),
                    base_filter.filter(),
                    emitted_docs,
                    results,
                );
            } else {
                let mut disjunct_scorer = disjunct
                    .get()
                    .scorer(segment_reader, 1.0)
                    .expect("disjunct scorer should be constructable");
                intersect_scorer_with_lookup(
                    segment_ord,
                    segment_reader,
                    disjunct_scorer.as_mut(),
                    RaDriverScoreMode::DriverPlusBase(weights.constant_base_score),
                    lookup_weight,
                    score_threshold,
                    base_filter.filter(),
                    emitted_docs,
                    results,
                );
            }
            return;
        }

        collect_lookup_only_segment(
            segment_ord,
            segment_reader,
            lookup_weight,
            base_filter.filter(),
            weights,
            score_threshold,
            emitted_docs,
            results,
        );
    }

    /// Search all available index segments for matching documents using lazy checkout from the
    /// parallel state to allow load balancing across parallel workers.
    ///
    /// `source_idx = Some(i)` routes to `checkout_segment_for_source(i)` for MPP
    /// non-partitioning sources. `None` uses the single-counter `checkout_segment_for_source(0)` path.
    ///
    /// `estimated_rows` is required because a lazily-evaluated iterator does not inherently know
    /// which or how many segments it will eventually open, and thus cannot compute an accurate
    /// sum of matching documents by asking each segment upfront. It should be passed the value
    /// computed during Postgres query planning.
    pub fn search_lazy(
        &self,
        parallel_state: *mut crate::postgres::ParallelScanState,
        source_idx: Option<usize>,
        estimated_rows: u64,
    ) -> MultiSegmentSearchResults {
        /// Claims segments from the shared scan state and yields the ordinal of each one this
        /// reader would search, deciding per claimed segment so a worker never evaluates
        /// segments it does not own.
        struct ParallelCandidateIterator {
            parallel_state: *mut crate::postgres::ParallelScanState,
            source_idx: Option<usize>,
            reader: SearchIndexReader,
        }
        // SAFETY: the pointer addresses DSM shared memory; the state's mutex serializes
        // every access, including the cross-process claims this iterator drives. The reader
        // holds `Rc` schema state that is only ever touched on the Postgres main thread via
        // `run_on_main_thread` and dropped via `MainThread`. `Send`/`Sync` are required so
        // `SearchResults::new_lazy` can store the iterator as `Box<dyn Iterator<...> + Send + Sync>`.
        unsafe impl Send for ParallelCandidateIterator {}
        unsafe impl Sync for ParallelCandidateIterator {}
        impl Iterator for ParallelCandidateIterator {
            type Item = SegmentOrdinal;
            fn next(&mut self) -> Option<Self::Item> {
                loop {
                    if crate::postgres::customscan::mpp::check_for_interrupts_or_cancel() {
                        return None;
                    }
                    let segment_id = unsafe {
                        match self.source_idx {
                            Some(idx) => (*self.parallel_state).checkout_segment_for_source(idx),
                            None => {
                                crate::postgres::customscan::parallel::checkout_segment_for_source(
                                    self.parallel_state,
                                    0,
                                )
                            }
                        }
                    }?;
                    let ord = self
                        .reader
                        .segment_ordinal_by_id(&segment_id)
                        .unwrap_or_else(|| {
                            panic!(
                                "segment {segment_id} should exist in this {} reader's {} segments",
                                self.reader.directory.mvcc_style_name(),
                                self.reader.searcher.segment_readers().len()
                            )
                        });
                    if self.reader.is_candidate(ord) {
                        return Some(ord);
                    }
                }
            }
        }

        let candidates = ParallelCandidateIterator {
            parallel_state,
            source_idx,
            reader: self.clone(),
        };
        let searcher = self.searcher.clone();
        let weight = Arc::new(LazyWeight::new(
            self.query(),
            self.need_scores,
            searcher.clone(),
        ));

        let lazy_iterators = candidates.map(move |segment_ord| {
            let segment_reader = searcher.segment_reader(segment_ord);
            ScorerIter::new(
                DeferredScorer::new(Arc::clone(&weight), segment_reader.clone()),
                segment_ord,
                segment_reader.clone(),
            )
        });

        MultiSegmentSearchResults {
            searcher: self.searcher.clone(),
            iterators: vec![],
            lazy_iterators: Some(Box::new(lazy_iterators)),
            lazy_estimated_rows: Some(estimated_rows),
        }
    }

    /// Search the Tantivy index for "any unordered N" matching documents in specific segments.
    ///
    /// It has no understanding of Postgres MVCC visibility.  It is the caller's responsibility to
    /// handle that, if it's necessary.
    pub fn search_top_k_unordered_in_segments(
        &self,
        segment_ids: impl Iterator<Item = SegmentId>,
        n: usize,
        offset: usize,
    ) -> TopKSearch {
        // Do an un-ordered search.
        TopKSearch::new(
            self.search_segments(segment_ids)
                .skip(offset)
                .take(n)
                .collect(),
            None,
        )
    }

    /// Search specific range-partitioned segments for an unordered window of matching documents.
    ///
    /// Fully included segments evaluate against the unconstrained base query, while partially
    /// included segments also evaluate `partition_bounds`.
    pub fn search_top_k_unordered_segments_with_range_filter(
        &self,
        segments: &PartitionSegments,
        partition_bounds: &SearchQueryInput,
        window: TopKWindow,
    ) -> TopKSearch {
        TopKSearch::new(
            self.search_segments_with_range_filter(segments, partition_bounds)
                .skip(window.offset.0)
                .take(window.limit.0)
                .collect(),
            None,
        )
    }

    /// Mirrors the sort-shape branch in `search_top_k_in_segments`.
    pub fn orderby_uses_score_desc_topk_collector(orderby_info: &[OrderByInfo]) -> bool {
        matches!(
            orderby_info.first(),
            Some(OrderByInfo {
                feature: OrderByFeature::Score { .. },
                direction,
            }) if !direction.is_asc()
        )
    }

    /// Search the Tantivy index for the Top K matching documents in specific segments.
    /// Segments are consumed lazily, except when local vector routing collects all segments together.
    ///
    /// The documents are returned in either score or field order, in the given direction: at least
    /// one `OrderByInfo` must be defined.
    ///
    /// If a TopKAuxiliaryCollector with a vischeck is provided, this method pre-filters for MVCC
    /// visibility. Otherwise — no auxiliary collector, or one whose vischeck is `None` because
    /// MVCC is solved lazily inside its aggregation collector — it is up to the caller to filter
    /// the results for MVCC visibility, and re-query if necessary.
    ///
    /// `parallel_state_holding_shared_threshold` should only be passed if we intend to query with a shared_threshold
    ///
    /// Vector probe statistics are returned per segment in [`TopKSearch::vector_stats`].
    #[allow(clippy::too_many_arguments)]
    pub fn search_top_k_in_segments(
        &self,
        segments: impl Iterator<Item = SegmentId>,
        orderby_info: &[OrderByInfo],
        n: usize,
        offset: usize,
        aux_collector: Option<TopKAuxiliaryCollector>,
        parallel_state_holding_shared_threshold: Option<*mut crate::postgres::ParallelScanState>,
        routing: &VectorRouting,
    ) -> TopKSearch {
        self.search_top_k_in_segments_internal(
            segments.map(|id| (id, SegmentQueryKind::Unconstrained)),
            None,
            orderby_info,
            TopKWindow {
                limit: TopKLimit(n),
                offset: TopKOffset(offset),
            },
            aux_collector,
            parallel_state_holding_shared_threshold,
            routing,
        )
    }

    /// Search specific range-partitioned segments for the Top-K matching documents.
    ///
    /// Fully included segments evaluate against the unconstrained base query, while partially
    /// included segments also evaluate `partition_bounds`.
    pub fn search_top_k_segments_with_range_filter(
        &self,
        segments: &PartitionSegments,
        partition_bounds: &SearchQueryInput,
        orderby_info: &[OrderByInfo],
        window: TopKWindow,
        routing: &VectorRouting,
    ) -> TopKSearch {
        let segment_iter = segments
            .included
            .iter()
            .copied()
            .map(|id| (id, SegmentQueryKind::Unconstrained))
            .chain(
                segments
                    .partially_included
                    .iter()
                    .copied()
                    .map(|id| (id, SegmentQueryKind::RangeConstrained)),
            );
        self.search_top_k_in_segments_internal(
            segment_iter,
            Some(partition_bounds),
            orderby_info,
            window,
            None,
            None,
            routing,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn search_top_k_in_segments_internal(
        &self,
        segments: impl Iterator<Item = (SegmentId, SegmentQueryKind)>,
        partition_bounds: Option<&SearchQueryInput>,
        orderby_info: &[OrderByInfo],
        window: TopKWindow,
        aux_collector: Option<TopKAuxiliaryCollector>,
        parallel_state_holding_shared_threshold: Option<*mut crate::postgres::ParallelScanState>,
        routing: &VectorRouting,
    ) -> TopKSearch {
        let n = window.limit.0;
        let offset = window.offset.0;
        let (first_orderby_info, erased_features) = self.prepare_features(orderby_info);
        match first_orderby_info {
            OrderByInfo {
                feature:
                    OrderByFeature::Field {
                        name: sort_field, ..
                    },
                direction,
            } => {
                let field = self
                    .schema
                    .search_field(sort_field)
                    .expect("sort field should exist in index schema");
                let order: ComparatorEnum = (*direction).into();

                macro_rules! sort_fast_value {
                    ($type:ty) => {{
                        let mut computer = SortByStaticFastValue::<$type>::for_field(sort_field);
                        if let Some(state) = parallel_state_holding_shared_threshold {
                            computer = computer.with_shared_threshold(Some(std::sync::Arc::new(
                                crate::postgres::shared_threshold::new_fast_value_threshold(
                                    state,
                                    order.clone(),
                                ),
                            )));
                        }
                        TopKSearch::new_for_discarded_field(self.top_in_segments(
                            segments,
                            partition_bounds,
                            (computer, order),
                            erased_features,
                            window,
                            aux_collector,
                        ))
                    }};
                }

                // A range is indexed as a tantivy JSON object, so `value_type()` below reports
                // `Type::Json`, which no arm handles — it would reach the catch-all `panic!`.
                // Dispatch on the Postgres type instead: tantivy cannot distinguish a range's
                // JSON from a user-supplied JSON column, and only the former is sortable (see
                // `SearchField::is_sortable`). `SortByRange` compares the bound sub-columns the
                // way Postgres' `range_cmp` does.
                if matches!(field.field_type(), SearchFieldType::Range(_)) {
                    return TopKSearch::new_for_discarded_field(self.top_in_segments(
                        segments,
                        partition_bounds,
                        (SortByRange::for_field(sort_field), order),
                        erased_features,
                        window,
                        aux_collector,
                    ));
                }

                match field.field_entry().field_type().value_type() {
                    tantivy::schema::Type::Str => {
                        TopKSearch::new_for_discarded_field(self.top_in_segments(
                            segments,
                            partition_bounds,
                            (SortByString::for_field(sort_field), order),
                            erased_features,
                            window,
                            aux_collector,
                        ))
                    }
                    tantivy::schema::Type::U64 => sort_fast_value!(u64),
                    tantivy::schema::Type::I64 => sort_fast_value!(i64),
                    tantivy::schema::Type::F64 => sort_fast_value!(f64),
                    tantivy::schema::Type::Bool => sort_fast_value!(bool),
                    tantivy::schema::Type::Date => sort_fast_value!(DateTime),
                    tantivy::schema::Type::Bytes => {
                        TopKSearch::new_for_discarded_field(self.top_in_segments(
                            segments,
                            partition_bounds,
                            (SortByBytes::for_field(sort_field), order),
                            erased_features,
                            window,
                            aux_collector,
                        ))
                    }
                    tantivy::schema::Type::Facet => {
                        unimplemented!("Cannot sort by facet field")
                    }
                    x => {
                        // NOTE: This list of supported field types must be synced with
                        // `SearchField::is_sortable`.
                        panic!("Unsupported order-by field type: {x:?}");
                    }
                }
            }
            OrderByInfo {
                feature: OrderByFeature::Var { .. },
                ..
            } => unimplemented!("Sorting by variable is not supported in raw index search"),
            OrderByInfo {
                feature: OrderByFeature::Score { .. },
                direction,
            } if !erased_features.is_empty() => {
                // If we've directly sorted on the score, then we have it available here.
                let order: ComparatorEnum = (*direction).into();
                let mut computer = SortBySimilarityScore::new();
                if let Some(state) = parallel_state_holding_shared_threshold {
                    computer =
                        SortBySimilarityScore::with_shared_threshold(Some(std::sync::Arc::new(
                            crate::postgres::shared_threshold::new_score_threshold(state),
                        )));
                }
                let (top_docs, aggregation_results) = self.top_in_segments(
                    segments,
                    partition_bounds,
                    (computer, order),
                    erased_features,
                    window,
                    aux_collector,
                );
                TopKSearch::new_for_score(
                    top_docs.into_iter().map(|((f, _), doc)| (f, doc)),
                    aggregation_results,
                )
            }
            OrderByInfo {
                feature: OrderByFeature::Score { .. },
                direction,
            } => self.top_by_score_in_segments(
                segments,
                partition_bounds,
                *direction,
                window,
                aux_collector,
                parallel_state_holding_shared_threshold,
            ),
            OrderByInfo {
                feature: OrderByFeature::NullTest { .. },
                ..
            } => unreachable!("NullTest ORDER BY is only used in JoinScan"),
            OrderByInfo {
                feature: OrderByFeature::ScoreSum { .. },
                ..
            } => unreachable!("ScoreSum ORDER BY is only used in JoinScan"),
            OrderByInfo {
                feature: OrderByFeature::DistinctExpr { .. },
                ..
            } => unreachable!("DISTINCT expression ORDER BY is only used in JoinScan"),
            OrderByInfo {
                feature:
                    OrderByFeature::VectorDistance {
                        name,
                        query_vector,
                        distinct_by,
                        ..
                    },
                ..
            } => {
                if orderby_info[1..].iter().any(|o| o.is_score()) {
                    unreachable!(
                        "the planner declines pdb.score() as a tiebreaker of a vector distance ORDER BY"
                    );
                }
                // Only the field ID is needed; constructing a SearchField loads PostgreSQL
                // metadata and tokenizer settings for every indexed field.
                let tantivy_field = self
                    .schema
                    .tantivy_schema()
                    .get_field(&name.root())
                    .expect("vector field should exist in index schema");
                let query_vector = query_vector
                    .resolved()
                    .expect("vector ORDER BY query vector was never resolved")
                    .to_vec();
                let max_scan_levels = gucs::vector_max_scan_levels();
                let mut collector = self
                    .top_docs(n, offset)
                    .order_by_similarity(tantivy_field, query_vector)
                    .with_probe_params(probe_params(self))
                    .with_max_scan_levels(max_scan_levels);
                if let Some(key) = distinct_by {
                    let field = self
                        .schema
                        .tantivy_schema()
                        .get_field(&key.field.root())
                        .expect("distinct key should exist in index schema");
                    collector = collector.distinct_by(field, key.nulls);
                }
                if let Some(state) = parallel_state_holding_shared_threshold {
                    collector = collector.with_shared_threshold(std::sync::Arc::new(
                        crate::postgres::shared_threshold::new_score_threshold(state),
                    ));
                }

                let mut erased_features = erased_features;
                let score_index = erased_features.score_index();
                let mut tie_breaks = Vec::with_capacity(erased_features.len());
                while let Some(feature) = erased_features.pop() {
                    tie_breaks.push(feature);
                }
                tie_breaks.reverse();
                if let Some(i) = score_index {
                    tie_breaks.remove(i);
                }

                // Record only collected candidates, in the same lazy order as their fruits.
                // Rejected segment IDs have no corresponding ProbeStats entry.
                let collected_ids = std::cell::RefCell::new(Vec::new());
                let readers =
                    self.segment_readers_with_query_kind(segments)
                        .inspect(|(_, reader, _)| {
                            collected_ids.borrow_mut().push(reader.segment_id());
                        });
                let batches: Box<dyn Iterator<Item = Vec<_>>> = match routing {
                    VectorRouting::Shared(..) => Box::new(readers.map(|reader| vec![reader])),
                    VectorRouting::Local => Box::new(std::iter::once(readers.collect())),
                };
                // Fruit is `VectorSimilarityFruit` — hits plus per-segment
                // ProbeStats — for every tie-break shape.
                let tie_break_count = tie_breaks.len();
                let mut tie_breaks = tie_breaks.into_iter();
                let mut next = || tie_breaks.next().expect("tie-break feature should exist");
                let (fruit, aggregation_results) = match tie_break_count {
                    0 => self.collect_vector_maybe_auxiliary(
                        batches,
                        tantivy_field,
                        partition_bounds,
                        collector,
                        aux_collector,
                        routing,
                    ),
                    1 => self.collect_vector_maybe_auxiliary(
                        batches,
                        tantivy_field,
                        partition_bounds,
                        collector.with_tie_break(next()),
                        aux_collector,
                        routing,
                    ),
                    2 => self.collect_vector_maybe_auxiliary(
                        batches,
                        tantivy_field,
                        partition_bounds,
                        collector.with_tie_break((next(), next())),
                        aux_collector,
                        routing,
                    ),
                    3 => self.collect_vector_maybe_auxiliary(
                        batches,
                        tantivy_field,
                        partition_bounds,
                        collector.with_tie_break((next(), next(), next())),
                        aux_collector,
                        routing,
                    ),
                    4 => self.collect_vector_maybe_auxiliary(
                        batches,
                        tantivy_field,
                        partition_bounds,
                        collector.with_tie_break((next(), next(), next(), next())),
                        aux_collector,
                        routing,
                    ),
                    x => panic!(
                        "Unsupported sort-field count: {}. At most {MAX_TOPK_FEATURES} are supported.",
                        x + 1
                    ),
                };
                let segment_ids = collected_ids.into_inner();
                let mut vector_stats = VectorScanStats::default();
                if self.vector_segment_info {
                    assert_eq!(
                        segment_ids.len(),
                        fruit.stats.len(),
                        "vector Fruit must yield one ProbeStats per collected segment"
                    );
                    for (segment, stats) in segment_ids.iter().zip(fruit.stats) {
                        vector_stats.record(*segment, stats);
                    }
                    if let Some(first) = segment_ids.first() {
                        vector_stats.add_reader_init_ns(*first, self.scan_init_ns);
                    }
                }
                if let Some(trace) = &self.directory.io_stats {
                    vector_stats.record_buffers(trace.take_segments());
                }
                let scored_results: Vec<(SearchIndexScore, DocAddress)> = fruit
                    .results
                    .into_iter()
                    .map(|(score, doc_address)| (SearchIndexScore { bm25: score }, doc_address))
                    .collect();
                TopKSearch::with_vector_stats(scored_results, aggregation_results, vector_stats)
            }
        }
    }

    /// Called by `search_top_k_in_segments`.
    ///
    /// `search_top_k_in_segments` is specialized for all combinations of:
    /// 1. first sort field type -- via the generic `S: SortKeyComputer` parameter of this method. This
    ///    gets us unboxed/optimized comparison for the first feature, which always receives more
    ///    comparison than the remaining features (sometimes a lot more).
    /// 2. supported sort field counts (from 1 to MAX_TOPK_FEATURES) -- by calls to
    ///    `top_for_orderable_in_segments` for varying tuple lengths. Ordering on tuples is what is
    ///    supported by `TopDocs::order_by`, because it avoids allocation, and allows for the most
    ///    inlining of comparisons.
    ///
    /// To avoid a combinatorial explosion of generated code we do not support specializing more
    /// than the first sort field type: to do so, we'd likely need a macro which generated all
    /// possible permutations of `S: SortKeyComputer` types for three columns (which would be 7^3=343 copies
    /// of the method at time of writing).
    #[allow(clippy::type_complexity)]
    fn top_in_segments<S>(
        &self,
        segments: impl Iterator<Item = (SegmentId, SegmentQueryKind)>,
        partition_bounds: Option<&SearchQueryInput>,
        first_feature: S,
        mut erased_features: ErasedFeatures,
        window: TopKWindow,
        aux_collector: Option<TopKAuxiliaryCollector>,
    ) -> TopKWithAggregate<S::SortKey>
    where
        S: SortKeyComputer + Clone + Send + 'static,
    {
        let n = window.limit.0;
        let offset = window.offset.0;
        let readers = self.segment_readers_with_query_kind(segments);
        // if last erased feature is score, then we need to return the score
        match erased_features.len() {
            0 => {
                let top_docs_collector = self
                    .top_docs(n, offset)
                    .order_by::<S::SortKey>(first_feature);

                let (top_docs, aggregation_results) = self.collect_maybe_auxiliary(
                    readers,
                    partition_bounds,
                    top_docs_collector,
                    aux_collector,
                );

                (
                    top_docs
                        .into_iter()
                        .map(|(f, doc)| ((f, None), doc))
                        .collect(),
                    aggregation_results,
                )
            }
            1 => {
                let erased_feature = erased_features.pop().unwrap();
                let top_docs_collector = self
                    .top_docs(n, offset)
                    .order_by((first_feature, erased_feature));

                let (top_docs, aggregation_results) = self.collect_maybe_auxiliary(
                    readers,
                    partition_bounds,
                    top_docs_collector,
                    aux_collector,
                );

                (
                    top_docs
                        .into_iter()
                        .map(|((f, erased1), doc)| {
                            let maybe_score = erased_features.try_get_score(&[erased1]);
                            ((f, maybe_score), doc)
                        })
                        .collect(),
                    aggregation_results,
                )
            }
            2 => {
                let erased_feature2 = erased_features.pop().unwrap();
                let erased_feature1 = erased_features.pop().unwrap();
                let top_docs_collector = self.top_docs(n, offset).order_by((
                    first_feature,
                    erased_feature1,
                    erased_feature2,
                ));

                let (top_docs, aggregation_results) = self.collect_maybe_auxiliary(
                    readers,
                    partition_bounds,
                    top_docs_collector,
                    aux_collector,
                );

                (
                    top_docs
                        .into_iter()
                        .map(|((f, erased1, erased2), doc)| {
                            let maybe_score = erased_features.try_get_score(&[erased1, erased2]);
                            ((f, maybe_score), doc)
                        })
                        .collect(),
                    aggregation_results,
                )
            }
            3 => {
                let erased_feature3 = erased_features.pop().unwrap();
                let erased_feature2 = erased_features.pop().unwrap();
                let erased_feature1 = erased_features.pop().unwrap();
                let top_docs_collector = self.top_docs(n, offset).order_by((
                    first_feature,
                    erased_feature1,
                    erased_feature2,
                    erased_feature3,
                ));

                let (top_docs, aggregation_results) = self.collect_maybe_auxiliary(
                    readers,
                    partition_bounds,
                    top_docs_collector,
                    aux_collector,
                );

                (
                    top_docs
                        .into_iter()
                        .map(|((f, erased1, erased2, erased3), doc)| {
                            let maybe_score =
                                erased_features.try_get_score(&[erased1, erased2, erased3]);
                            ((f, maybe_score), doc)
                        })
                        .collect(),
                    aggregation_results,
                )
            }
            4 => {
                let erased_feature4 = erased_features.pop().unwrap();
                let erased_feature3 = erased_features.pop().unwrap();
                let erased_feature2 = erased_features.pop().unwrap();
                let erased_feature1 = erased_features.pop().unwrap();
                let top_docs_collector = self.top_docs(n, offset).order_by((
                    first_feature,
                    erased_feature1,
                    erased_feature2,
                    erased_feature3,
                    erased_feature4,
                ));

                let (top_docs, aggregation_results) = self.collect_maybe_auxiliary(
                    readers,
                    partition_bounds,
                    top_docs_collector,
                    aux_collector,
                );

                (
                    top_docs
                        .into_iter()
                        .map(|((f, erased1, erased2, erased3, erased4), doc)| {
                            let maybe_score = erased_features
                                .try_get_score(&[erased1, erased2, erased3, erased4]);
                            ((f, maybe_score), doc)
                        })
                        .collect(),
                    aggregation_results,
                )
            }
            x => {
                if erased_features.score_index() == Some(x - 1) {
                    panic!(
                        "Unsupported sort-field count: {}. At most {} are supported when `pdb.score` is requested.",
                        x,
                        MAX_TOPK_FEATURES - 1
                    )
                } else {
                    panic!(
                        "Unsupported sort-field count: {}. At most {MAX_TOPK_FEATURES} are supported.",
                        x + 1,
                    )
                }
            }
        }
    }

    /// Order by score only.
    ///
    /// NOTE: This is a special case for a single score feature: the score-only codepath is highly
    /// specialized due to Block-WAND, and at least 15% faster than `TopDocs::order_by` when
    /// sorting on only the score. We should try to close that gap over time, but for now we
    /// special case it.
    ///
    /// NOTE: Scores cannot be NULL, so we do not need to differentiate the nulls-first/last cases.
    ///
    /// `parallel_state_holding_shared_threshold` should only be passed if we intend to query with a shared_threshold
    fn top_by_score_in_segments(
        &self,
        segments: impl Iterator<Item = (SegmentId, SegmentQueryKind)>,
        partition_bounds: Option<&SearchQueryInput>,
        sortdir: SortDirection,
        window: TopKWindow,
        aux_collector: Option<TopKAuxiliaryCollector>,
        parallel_state_holding_shared_threshold: Option<*mut crate::postgres::ParallelScanState>,
    ) -> TopKSearch {
        let n = window.limit.0;
        let offset = window.offset.0;
        // NOTE: which `sortdir` arm uses the Block-WAND pruning collector below
        // (only Desc, via `order_by::<Score>`) defines
        // `orderby_uses_score_desc_topk_collector` -- the plan-time gate that costs
        // ordered TopK as serial-vs-parallel (#4664). If you change which direction
        // prunes here, update that predicate to match, or the planner will mis-cost.
        let readers = self.segment_readers_with_query_kind(segments);
        match sortdir {
            // requires tweaking the score, which is a bit slower
            SortDirection::AscNullsFirst | SortDirection::AscNullsLast => {
                let top_docs_collector = self.top_docs(n, offset).tweak_score(
                    move |_segment_reader: &tantivy::SegmentReader| {
                        move |_doc: DocId, original_score: Score| AscendingScore {
                            score: original_score,
                        }
                    },
                );

                let (top_docs, aggregation_results) = self.collect_maybe_auxiliary(
                    readers,
                    partition_bounds,
                    top_docs_collector,
                    aux_collector,
                );

                TopKSearch::new_for_score(
                    top_docs
                        .into_iter()
                        .map(|(score, doc_address)| (score.score, doc_address)),
                    aggregation_results,
                )
            }

            // can use tantivy's score directly, which allows for Block-WAND
            SortDirection::DescNullsFirst | SortDirection::DescNullsLast => {
                let mut computer = SortBySimilarityScore::new();
                if let Some(state) = parallel_state_holding_shared_threshold {
                    computer =
                        SortBySimilarityScore::with_shared_threshold(Some(std::sync::Arc::new(
                            crate::postgres::shared_threshold::new_score_threshold(state),
                        )));
                }

                let top_docs_collector = self.top_docs(n, offset).order_by::<Score>(computer);

                let (top_docs, aggregation_results) = self.collect_maybe_auxiliary(
                    readers,
                    partition_bounds,
                    top_docs_collector,
                    aux_collector,
                );

                TopKSearch::new_for_score(top_docs, aggregation_results)
            }
        }
    }

    /// Given an estimate of the total number of rows in the relation, return estimates of:
    /// 1. The number of rows which will be matched by the configured query.
    /// 2. The total number of rows in the index (estimated if total_docs is Unknown).
    /// 3. Tantivy's relative cost to drive the configured query's docset.
    ///
    /// Prunes segments using `.stats` first, then samples the largest surviving candidate segment
    /// and scales its estimates to the candidate portion of the relation.
    ///
    /// TODO: <https://github.com/paradedb/paradedb/issues/6976> will replace single-segment sampling
    /// with persistent index-wide summary statistics, avoiding both the assumption that the
    /// largest surviving segment is representative of the rest and the plan-time cost of opening
    /// term dictionaries across every surviving segment.
    pub fn estimate_docs(&self, total_docs: RowEstimate) -> DocsEstimate {
        if self.segment_readers().is_empty() {
            return DocsEstimate {
                matching_docs: 0,
                total_docs: 0,
                query_cost: 0,
            };
        }

        // When the caller's total is unknown or 0 we can't use the heap
        // proportion, so fall back to the index's own doc count. Either way the
        // largest candidate segment is then scaled up to the candidate portion of that total.
        let total_docs = match total_docs {
            RowEstimate::Known(total_docs) if total_docs > 0 => total_docs,
            _ => self.total_docs(),
        };

        let Some((largest_reader, segment_doc_proportion)) =
            self.largest_estimation_candidate(total_docs as f64)
        else {
            return DocsEstimate {
                matching_docs: 0,
                total_docs,
                query_cost: 0,
            };
        };

        let stats = PgColumnStats::new(&self.schema);
        let ctx = EstimateContext::new(largest_reader, &stats);
        let (count, mut cost) = self
            .estimate_from_statistics
            .then(|| self.query.estimate_docs(&ctx).ok().flatten())
            .flatten()
            .map(|estimate| (estimate.live_docs(largest_reader), estimate.cost))
            .unwrap_or_else(|| scorer_estimate(self.weight().as_ref(), largest_reader));
        if let Some(shortest_posting_list) = self.shortest_posting_list(largest_reader) {
            cost = cost.max(shortest_posting_list);
        }

        DocsEstimate {
            matching_docs: scale_largest_segment_estimate(count, segment_doc_proportion) as usize,
            total_docs,
            query_cost: scale_largest_segment_estimate(cost, segment_doc_proportion),
        }
    }

    /// Returns the largest candidate segment reader and its document proportion for scaling.
    ///
    /// Populates `self.pruning_estimate` over all candidate segments (including mutable segments),
    /// then excludes mutable segments from the estimation sample whenever at least one persisted
    /// segment exists in the reader so plan-time estimation never materializes mutable segments
    /// from the heap.
    ///
    /// TODO: <https://github.com/paradedb/paradedb/issues/6976> will replace this largest-segment
    /// sampling heuristic with index-wide summary statistics.
    fn largest_estimation_candidate(&self, total_docs: f64) -> Option<(&SegmentReader, f64)> {
        let mut candidates: Vec<(SegmentOrdinal, &SegmentReader)> =
            self.candidate_segment_readers().collect();
        let all_candidate_docs: u64 = candidates
            .iter()
            .map(|(_, r)| self.segment_num_docs(r))
            .sum();
        let _ = self
            .pruning_estimate
            .set(self.pruning_estimate_from_candidates(&candidates));

        let persisted_reader_docs: u64 = self
            .segment_readers()
            .iter()
            .filter(|r| !self.directory.is_mutable(&r.segment_id()))
            .map(|r| self.segment_num_docs(r))
            .sum();
        let (candidate_docs, reader_docs) = if persisted_reader_docs > 0 {
            candidates.retain(|(_, r)| !self.directory.is_mutable(&r.segment_id()));
            let candidate_docs = candidates
                .iter()
                .map(|(_, r)| self.segment_num_docs(r))
                .sum();
            (candidate_docs, persisted_reader_docs)
        } else {
            let reader_docs = self
                .segment_readers()
                .iter()
                .map(|r| self.segment_num_docs(r))
                .sum();
            (all_candidate_docs, reader_docs)
        };

        if candidate_docs == 0 {
            return None;
        }
        let (_, largest_reader) = candidates
            .into_iter()
            .max_by_key(|&(ord, r)| (self.segment_num_docs(r), ord))?;
        let reader_proportion = reader_docs.max(1) as f64 / total_docs.max(1.0);
        let segment_doc_proportion = (self.segment_num_docs(largest_reader) as f64
            / candidate_docs as f64)
            * reader_proportion;
        Some((largest_reader, segment_doc_proportion))
    }

    /// Estimates the fraction `[0.0, 1.0]` of documents in this index matched by `query_input`,
    /// sampled on the largest candidate segment.
    pub fn estimate_query_selectivity(&self, query_input: &SearchQueryInput) -> f64 {
        let heuristic = gucs::enable_heuristic_selectivity()
            .then(|| query_input.expensive_selectivity_heuristic())
            .flatten();
        if let Some(selectivity) = heuristic {
            return selectivity.clamp(0.0, 1.0);
        }
        if query_input.has_postgres_expressions() || query_input.has_parameters() {
            return query_input.selectivity_heuristic().clamp(0.0, 1.0);
        }
        let Some((largest_reader, _)) = self.largest_estimation_candidate(self.total_docs() as f64)
        else {
            return 0.0;
        };
        let seg_docs = self.segment_num_docs(largest_reader);
        if seg_docs == 0 {
            return 0.0;
        }
        let query = self.make_query(query_input, None);
        let stats = PgColumnStats::new(&self.schema);
        let ctx = EstimateContext::new(largest_reader, &stats);
        let count = query_input
            .supports_statistics_estimation()
            .then(|| query.estimate_docs(&ctx).ok().flatten())
            .flatten()
            .map(|estimate| estimate.live_docs(largest_reader))
            .unwrap_or_else(|| {
                let weight = query
                    .weight(EnableScoring::disabled_from_searcher(&self.searcher))
                    .expect("weight should be constructable");
                weight
                    .scorer(largest_reader, 1.0)
                    .expect("creating scorer for estimation should not fail")
                    .size_hint() as u64
            });
        (count as f64 / seg_docs as f64).clamp(0.0, 1.0)
    }

    /// The length of the shortest posting list this query walks for its positional terms, or
    /// `None` when it has none. Lengths come from the term dictionary, so no postings are decoded.
    ///
    /// This floors what driving a phrase costs. Tantivy derives a phrase's cost from an
    /// intersection estimate that assumes the terms are independent, and the words of a phrase are
    /// anything but. The estimate shrinks with every term added while the scan keeps walking the
    /// same posting list, until a top-K over a common phrase looks cheap enough to leave serial.
    /// The scan still advances its cheapest list end to end and seeks the others in step, so it
    /// can never touch fewer documents than that list holds.
    ///
    /// A leaf that exposes no positional terms, a range or a plain term for one, never lowers the
    /// floor. A filter selective enough to drive a phrase scan itself therefore reads as more work
    /// than it is, costing one parallel setup. The under-count it replaces costs a whole-docset
    /// scan on a single core.
    fn shortest_posting_list(&self, segment_reader: &SegmentReader) -> Option<u64> {
        /// Past this many terms a query is a set union, not a conjunction, and a union already
        /// costs more than any one of its lists. Reading the rest would only spend plan time.
        const MAX_TERMS_INSPECTED: usize = 64;

        // Only the queries that need positions cost what they do because of the intersection
        // estimate, so only they need the floor. Everything else already reports the driving list
        // and would pay for a dictionary lookup that cannot change the answer.
        //
        // Each query reports the terms it holds whatever field it is asked about, so one pass
        // collects them. Asking per field would re-walk the tree once per column, and a proximity
        // clause would re-expand its regex every time.
        let (any_field, _) = self.schema.fields().next()?;
        let mut terms: HashSet<Term> = HashSet::default();
        self.query.query_terms(
            any_field,
            segment_reader,
            &mut |term: &Term, needs_positions| {
                if needs_positions && terms.len() < MAX_TERMS_INSPECTED {
                    terms.insert(term.clone());
                }
            },
        );

        terms
            .iter()
            .filter_map(|term| {
                let inverted_index = segment_reader.inverted_index(term.field()).ok()?;
                inverted_index.doc_freq(term).ok().map(u64::from)
            })
            .min()
    }

    /// Build a query tree with recursive estimates for EXPLAIN output.
    pub fn build_query_tree_with_estimates(
        &self,
        query_input: SearchQueryInput,
    ) -> Result<QueryWithEstimates> {
        let parser_closure = || {
            QueryParser::for_index(
                &self.underlying_index,
                self.schema
                    .fields()
                    .map(|(field, _)| field)
                    .collect::<Vec<_>>(),
            )
        };

        let (_tantivy_query, mut query_tree) = query_input.into_tantivy_query_with_tree(
            &self.schema,
            self.index_created_by_version,
            &parser_closure,
            &self.searcher,
            self.index_rel.oid(),
            self.index_rel.rel_oid(),
            None, // expr_context not needed for estimation
            None,
        )?;

        let total_docs = self.searcher.num_docs() as f64;
        self.estimate_docs_recursive(&mut query_tree, total_docs, &parser_closure);

        Ok(query_tree)
    }

    fn estimate_docs_recursive<QueryParserCtor: Fn() -> QueryParser>(
        &self,
        query_tree: &mut QueryWithEstimates,
        total_docs: f64,
        parser: &QueryParserCtor,
    ) {
        let Some((largest_reader, segment_doc_proportion)) =
            self.largest_estimation_candidate(total_docs)
        else {
            query_tree.traverse_mut(0, &mut |node, _depth| {
                node.estimated_docs = Some(0);
            });
            return;
        };

        // Keep EXPLAIN's child estimates on the same path as the whole query.
        let estimate_from_statistics = query_tree.query.supports_statistics_estimation();
        let stats = PgColumnStats::new(&self.schema);
        let ctx = EstimateContext::new(largest_reader, &stats);
        self.estimate_node_recursive(
            query_tree,
            &ctx,
            segment_doc_proportion,
            parser,
            estimate_from_statistics,
        );
    }

    fn estimate_node_recursive<QueryParserCtor: Fn() -> QueryParser>(
        &self,
        node: &mut QueryWithEstimates,
        ctx: &EstimateContext<'_>,
        segment_doc_proportion: f64,
        parser: &QueryParserCtor,
        estimate_from_statistics: bool,
    ) {
        // First, recursively estimate all children
        for child in node.children_mut() {
            self.estimate_node_recursive(
                child,
                ctx,
                segment_doc_proportion,
                parser,
                estimate_from_statistics,
            );
        }

        // For structural wrapper nodes (used for labeling in EXPLAIN output), inherit
        // estimate from child. These are placeholders created in into_tantivy_query_generic
        // to wrap children for better tree structure display.
        //
        // - Empty: used for Boolean clause labels ("Must Clause [0]", etc.)
        // - All: used for DisjunctionMax disjunct labels ("Disjunct [0]", etc.)
        //
        // Note: We check for exactly 1 child to distinguish structural wrappers from
        // actual leaf queries (e.g., real "All" query has 0 children and should be estimated).
        if matches!(&node.query, SearchQueryInput::Empty | SearchQueryInput::All)
            && node.children().len() == 1
            && let Some(child_estimate) = node.children()[0].estimated_docs
        {
            node.set_estimate(child_estimate);
            return;
        }

        let tantivy_query = node
            .query
            .clone()
            .into_tantivy_query(
                &self.schema,
                self.index_created_by_version,
                parser,
                &self.searcher,
                self.index_rel.oid(),
                self.index_rel.rel_oid(),
                None,
                None,
            )
            .expect("converting query for estimation should not fail");

        if estimate_from_statistics && let Ok(Some(estimate)) = tantivy_query.estimate_docs(ctx) {
            node.set_estimate(scale_largest_segment_estimate(
                estimate.live_docs(ctx.reader),
                segment_doc_proportion,
            ) as usize);
            return;
        }

        let weight = tantivy_query
            .weight(enable_scoring(node.query.need_scores(), &self.searcher))
            .expect("creating weight for estimation should not fail");

        let (count, _) = scorer_estimate(weight.as_ref(), ctx.reader);
        let estimated = scale_largest_segment_estimate(count, segment_doc_proportion) as usize;

        node.set_estimate(estimated);
    }

    pub fn collect<C: Collector>(&self, collector: C) -> C::Fruit {
        self.collect_readers(self.candidate_segment_readers(), collector)
    }

    /// [`Self::collect`] over the given segments only, consumed lazily like
    /// [`Self::search_segments`]: a parallel participant collects over the segments
    /// it has claimed and merges with the other participants afterwards.
    pub fn collect_segments<C: Collector>(
        &self,
        segment_ids: impl Iterator<Item = SegmentId>,
        collector: C,
    ) -> C::Fruit {
        self.collect_readers(self.segment_readers_in_segments(segment_ids), collector)
    }

    /// [`Self::collect`] of `wrap(aggregation)` that ends once every capped count of
    /// `aggregation` is above its limit: between the blocks of a segment, and before the
    /// next segment is opened. `wrap` must pass on to the aggregation only the rows that
    /// count.
    pub fn collect_until_reached<C: Collector>(
        &self,
        aggregation: DistributedAggregationCollector,
        wrap: impl FnOnce(DistributedAggregationCollector) -> C,
    ) -> C::Fruit {
        let Some(progress) = aggregation.count_progress().cloned() else {
            return self.collect(wrap(aggregation));
        };
        self.collect_readers(
            self.candidate_segment_readers()
                .take_while(|_| !progress.all_reached()),
            StopWhenReached::new(wrap(aggregation), Arc::clone(&progress)),
        )
    }

    fn collect_readers<'a, C: Collector>(
        &'a self,
        readers: impl Iterator<Item = (SegmentOrdinal, &'a SegmentReader)>,
        collector: C,
    ) -> C::Fruit {
        // Tantivy's `search` validates the collector before any segment is visited; do the same,
        // so a collector over an unknown field fails even when every segment is pruned.
        collector
            .check_schema(self.searcher.schema())
            .expect("search should not fail");
        let weight = self
            .query
            .weight(
                enable_scoring(self.need_scores, &self.searcher)
                    .with_bitmap_postings(collector.supports_bitmap_collection()),
            )
            .expect("creating a Weight from a Query should not fail");
        let fruits = self.collect_segment_readers(readers, &collector, weight.as_ref());
        collector
            .merge_fruits(fruits)
            .expect("search should not fail")
    }

    fn collect_vector_maybe_auxiliary<'a, S>(
        &self,
        reader_batches: impl Iterator<Item = Vec<(SegmentOrdinal, &'a SegmentReader, SegmentQueryKind)>>,
        vector_field: Field,
        partition_bounds: Option<&SearchQueryInput>,
        builder: TopDocsByVectorSimilarityBuilder<f32, S>,
        aux_collector: Option<TopKAuxiliaryCollector>,
        routing: &VectorRouting,
    ) -> (
        VectorSimilarityFruit,
        Option<IntermediateAggregationResults>,
    )
    where
        S: SortKeyComputer + Clone + Send + Sync + 'static,
    {
        let base = Arc::new(LazyWeight::new(self.query(), false, self.searcher.clone()));
        let constrained = partition_bounds.map(|bounds| {
            Arc::new(base.and_query(Box::new(ConstScoreQuery::new(
                self.make_query(bounds, None),
                0.0,
            ))))
        });
        let (aggregation, visibility) = match aux_collector {
            Some(TopKAuxiliaryCollector {
                aggregation_collector,
                vischeck,
            }) => (
                Some(aggregation_collector),
                vischeck.map(|checker| {
                    MVCCFilterCollector::new(tantivy::collector::DocSetCollector, checker)
                }),
            ),
            None => (None, None),
        };
        if let Some(stats) = &self.directory.io_stats {
            stats.reset();
        }
        let on_segment = |ord: SegmentOrdinal| {
            pgrx::check_for_interrupts();
            if let Some(stats) = &self.directory.io_stats {
                stats.end_segment(self.searcher.segment_reader(ord).segment_id());
            }
        };
        let shared_work = routing.work_for_pull();
        let mut collector: Option<TopDocsByVectorSimilarity<f32, S>> = None;
        let mut fruits = Vec::new();
        let mut aggregation_fruits = Vec::new();
        for readers in reader_batches {
            pgrx::check_for_interrupts();
            let mut weight = VectorFilterWeight {
                base: Arc::clone(&base),
                visible_docs: Default::default(),
                constrained: constrained.clone(),
                constrained_segments: readers
                    .iter()
                    .filter_map(|(_, reader, kind)| {
                        matches!(kind, SegmentQueryKind::RangeConstrained)
                            .then_some(reader.segment_id())
                    })
                    .collect(),
            };
            if let Some(visibility) = &visibility {
                for &(ordinal, reader, _) in &readers {
                    let (_, docs) = visibility
                        .collect_segment(&weight, ordinal, reader)
                        .expect("vector visibility should collect");
                    let mut visible = tantivy_common::BitSet::with_max_value(reader.max_doc());
                    for doc in docs {
                        visible.insert(doc);
                    }
                    weight.visible_docs.insert(reader.segment_id(), visible);
                    on_segment(ordinal);
                }
            }
            let use_centroids = matches!(routing, VectorRouting::Local) && readers.len() > 1;
            let segments = readers
                .iter()
                .map(|&(ordinal, reader, _)| {
                    let mut segment = VectorSegment::from((ordinal, reader));
                    if use_centroids {
                        segment.partition_centroid = SegmentStats::of_reader(reader)
                            .expect("segment stats should be readable")
                            .and_then(|stats| {
                                stats
                                    .vector_partition(vector_field)
                                    .expect("partition centroid should be readable")
                            })
                            .map(Into::into);
                        on_segment(ordinal);
                    }
                    segment
                })
                .collect::<Vec<_>>();
            match routing {
                VectorRouting::Local => {
                    collector = Some(
                        builder
                            .clone()
                            .build_for_segments(&weight, &segments, on_segment)
                            .inspect_err(|error| report_vector_error(self.index_rel.name(), error))
                            .expect("vector scan preparation should not fail"),
                    );
                }
                VectorRouting::Shared(shared, _) => {
                    let prepared = builder
                        .prepare(&weight, &segments, shared.budget, on_segment)
                        .expect("vector filters should prepare");
                    let routing_segments = prepared.routing_segments();
                    let inputs = if routing_segments.is_empty() {
                        prepared.with_candidates(Vec::new(), shared_work.clone())
                    } else {
                        let results = shared
                            .get()
                            .expect("vector routing results should be available");
                        let widen_rank_start = results
                            .candidates
                            .values()
                            .flatten()
                            .map(|c| c.rank)
                            .max()
                            .map_or(0, |rank| rank.saturating_add(1));
                        let candidates = routing_segments
                            .iter()
                            .flat_map(|segment| {
                                results
                                    .candidates
                                    .get(&segment.ordinal)
                                    .into_iter()
                                    .flatten()
                                    .copied()
                            })
                            .collect();
                        prepared
                            .with_candidates(candidates, shared_work.clone())
                            .map(|inputs| {
                                inputs
                                    .with_widen_rank_start(widen_rank_start)
                                    .with_routing_statistics(
                                        results
                                            .statistics
                                            .iter()
                                            .filter(|stat| {
                                                segments.iter().any(|segment| {
                                                    segment.ordinal == stat.segment_ordinal
                                                })
                                            })
                                            .cloned()
                                            .collect(),
                                    )
                            })
                    }
                    .expect("vector candidates should match prepared segments");
                    if let Some(collector) = &mut collector {
                        collector
                            .set_inputs(inputs)
                            .expect("vector assignment should match this query");
                    } else {
                        collector = Some(builder.clone().build(inputs));
                    }
                }
            }
            let collector = collector.as_ref().unwrap();
            fruits.extend(
                collector
                    .collect_segments(&weight, &segments, on_segment)
                    .inspect_err(|error| report_vector_error(self.index_rel.name(), error))
                    .expect("vector collection should not fail"),
            );
            for &(ordinal, reader, _) in &readers {
                if let Some(aggregation) = &aggregation {
                    aggregation_fruits.push(
                        aggregation
                            .collect_segment(&weight, ordinal, reader)
                            .expect("aggregation should collect"),
                    );
                }
                on_segment(ordinal);
            }
        }
        let collector = collector.unwrap_or_else(|| {
            builder
                .build_for_segments(base.get(), &[], on_segment)
                .expect("empty vector scan should prepare")
        });
        collector
            .check_schema(self.searcher.schema())
            .expect("vector schema should be valid");
        let aggregation = aggregation.map(|aggregation| {
            aggregation
                .merge_fruits(aggregation_fruits)
                .expect("aggregation should merge")
        });
        (
            collector
                .merge_segments(fruits, on_segment)
                .expect("vector results should merge"),
            aggregation,
        )
    }

    /// Collect for the given Collector, optionally paired with / wrapped with the given auxiliary
    /// Collector(s).
    fn collect_maybe_auxiliary<'a, C: Collector>(
        &self,
        readers: impl Iterator<Item = (SegmentOrdinal, &'a SegmentReader, SegmentQueryKind)>,
        partition_bounds: Option<&SearchQueryInput>,
        top_docs_collector: C,
        aux_collector: Option<TopKAuxiliaryCollector>,
    ) -> (C::Fruit, Option<IntermediateAggregationResults>) {
        let Some(aux_collector) = aux_collector else {
            // No auxiliary collector.
            let fruits = self.collect_segment_readers_by_query_kind(
                readers,
                partition_bounds,
                &top_docs_collector,
            );
            let top_docs = top_docs_collector
                .merge_fruits(fruits)
                .expect("should be able to merge Top K in segments");
            return (top_docs, None);
        };

        // We are executing a compound / tuple collection with an aggregation.
        let compound_collector = (top_docs_collector, aux_collector.aggregation_collector);

        // Optionally wrap in MVCC visibility filtering, if requested.
        if let Some(vischeck) = aux_collector.vischeck {
            let collector = MVCCFilterCollector::new(compound_collector, vischeck);
            let fruits =
                self.collect_segment_readers_by_query_kind(readers, partition_bounds, &collector);
            let (top_docs, aggregation_results) = collector
                .merge_fruits(fruits)
                .expect("should be able to merge Top K in segment");
            (top_docs, Some(aggregation_results))
        } else {
            let fruits = self.collect_segment_readers_by_query_kind(
                readers,
                partition_bounds,
                &compound_collector,
            );
            let (top_docs, aggregation_results) = compound_collector
                .merge_fruits(fruits)
                .expect("should be able to merge Top K in segment");
            (top_docs, Some(aggregation_results))
        }
    }

    /// Create erased Features for the given OrderByInfo, which must contain at least one item.
    ///
    /// See `top_in_segments` and `sort_features!`.
    ///
    /// Additionally, if we need scores, this method will ensure that at least one of
    /// these features is a SortBySimilarityScore (see comment within function below)
    fn prepare_features<'a>(
        &'_ self,
        orderby_infos: &'a [OrderByInfo],
    ) -> (&'a OrderByInfo, ErasedFeatures) {
        let (first_orderby_info, remainder) = orderby_infos
            .split_first()
            .expect("must have at least one `ORDER BY`.");
        let mut erased_features = ErasedFeatures::default();

        for orderby_info in remainder.iter() {
            match orderby_info {
                OrderByInfo {
                    feature:
                        OrderByFeature::Field {
                            name: sort_field, ..
                        },
                    direction,
                } => {
                    // NOTE: The list of supported field types for `SortByErasedType` must be synced with
                    // `SearchField::is_sortable`, except Range: `is_sortable` accepts it, but only as
                    // the leading key, which `sortable_at_position` enforces before we get here.
                    erased_features
                        .push_feature(SortByErasedType::for_field(sort_field), *direction);
                }
                OrderByInfo {
                    feature: OrderByFeature::Score { .. },
                    direction,
                } => {
                    erased_features.push_score_feature(*direction);
                }
                OrderByInfo {
                    feature: OrderByFeature::Var { .. },
                    ..
                } => unimplemented!("Sorting by variable is not supported in raw index search"),
                OrderByInfo {
                    feature: OrderByFeature::NullTest { .. },
                    ..
                } => unreachable!("NullTest ORDER BY is only used in JoinScan"),
                OrderByInfo {
                    feature: OrderByFeature::ScoreSum { .. },
                    ..
                } => unreachable!("ScoreSum ORDER BY is only used in JoinScan"),
                OrderByInfo {
                    feature: OrderByFeature::DistinctExpr { .. },
                    ..
                } => unreachable!("DISTINCT expression ORDER BY is only used in JoinScan"),
                OrderByInfo {
                    feature: OrderByFeature::VectorDistance { .. },
                    ..
                } => {
                    unreachable!(
                        "the planner declines a vector distance ORDER BY that is not the first key"
                    )
                }
            }
        }

        // if we need scores, but there's no score feature in the order by list,
        // we push an erased score feature to the end of the list for the purpose of holding scores
        if self.need_scores
            && erased_features.score_index().is_none()
            && !first_orderby_info.is_score()
        {
            erased_features.push_score_feature(SortDirection::DescNullsFirst);
        }

        (first_orderby_info, erased_features)
    }

    fn segment_ordinal_by_id(&self, segment_id: &SegmentId) -> Option<SegmentOrdinal> {
        self.segment_stats_snapshot.segment_ordinal(*segment_id)
    }

    fn candidates(
        &self,
        ordinals: impl Iterator<Item = SegmentOrdinal>,
    ) -> impl Iterator<Item = (SegmentOrdinal, &SegmentReader)> {
        ordinals
            .filter(move |ord| self.is_candidate(*ord))
            .map(move |ord| (ord, self.searcher.segment_reader(ord)))
    }

    pub fn candidate_segment_readers(
        &self,
    ) -> impl Iterator<Item = (SegmentOrdinal, &SegmentReader)> {
        self.candidates(0..self.searcher.segment_readers().len() as SegmentOrdinal)
    }

    /// NOTE: It is very important that this method consumes the input SegmentIds lazily, because
    /// some callers (the Top K exec method in particular) are producing them lazily by checking
    /// them out of shared mutable state as they go.
    fn segment_readers_in_segments(
        &self,
        segment_ids: impl Iterator<Item = SegmentId>,
    ) -> impl Iterator<Item = (SegmentOrdinal, &SegmentReader)> {
        self.candidates(segment_ids.map(move |segment_id| {
            self.segment_ordinal_by_id(&segment_id).unwrap_or_else(|| {
                panic!(
                    "segment {segment_id} should exist in this {} reader's {} segments",
                    self.directory.mvcc_style_name(),
                    self.searcher.segment_readers().len()
                )
            })
        }))
    }

    /// NOTE: Like `segment_readers_in_segments`, this method must consume `segments` lazily.
    fn segment_readers_with_query_kind(
        &self,
        segments: impl Iterator<Item = (SegmentId, SegmentQueryKind)>,
    ) -> impl Iterator<Item = (SegmentOrdinal, &SegmentReader, SegmentQueryKind)> {
        segments.filter_map(move |(segment_id, query_kind)| {
            let ord = self.segment_ordinal_by_id(&segment_id).unwrap_or_else(|| {
                panic!(
                    "segment {segment_id} should exist in this {} reader's {} segments",
                    self.directory.mvcc_style_name(),
                    self.searcher.segment_readers().len()
                )
            });
            self.is_candidate(ord)
                .then(|| (ord, self.searcher.segment_reader(ord), query_kind))
        })
    }

    fn collect_segment_readers<'a, C: Collector>(
        &self,
        readers: impl Iterator<Item = (SegmentOrdinal, &'a SegmentReader)>,
        collector: &C,
        weight: &dyn Weight,
    ) -> Vec<<<C as Collector>::Child as SegmentCollector>::Fruit> {
        if let Some(stats) = &self.directory.io_stats {
            stats.reset();
        }
        readers
            .take_while(|_| !crate::postgres::customscan::mpp::check_for_interrupts_or_cancel())
            .map(|(segment_ord, segment_reader)| {
                let fruit = collector
                    .collect_segment(weight, segment_ord, segment_reader)
                    .inspect_err(|error| report_vector_error(self.index_rel.name(), error))
                    .unwrap_or_else(|error| {
                        report_segment_collection_error(&self.index_rel, error)
                    });
                if let Some(stats) = &self.directory.io_stats {
                    stats.end_segment(segment_reader.segment_id());
                }
                fruit
            })
            .collect()
    }

    fn collect_segment_readers_by_query_kind<'a, C: Collector>(
        &self,
        readers: impl Iterator<Item = (SegmentOrdinal, &'a SegmentReader, SegmentQueryKind)>,
        partition_bounds: Option<&SearchQueryInput>,
        collector: &C,
    ) -> Vec<<<C as Collector>::Child as SegmentCollector>::Fruit> {
        let unconstrained_weight = Arc::new(LazyWeight::new(
            self.query(),
            self.need_scores,
            self.searcher.clone(),
        ));
        let constrained_weight = partition_bounds.map(|bounds| {
            let range_query = Box::new(ConstScoreQuery::new(self.make_query(bounds, None), 0.0));
            unconstrained_weight.and_query(range_query)
        });
        if let Some(stats) = &self.directory.io_stats {
            stats.reset();
        }
        readers
            .take_while(|_| !crate::postgres::customscan::mpp::check_for_interrupts_or_cancel())
            .map(|(segment_ord, segment_reader, query_kind)| {
                let weight = match query_kind {
                    SegmentQueryKind::Unconstrained => unconstrained_weight.get(),
                    SegmentQueryKind::RangeConstrained => constrained_weight
                        .as_ref()
                        .expect("RangeConstrained segment requires partition_bounds")
                        .get(),
                };
                let fruit = collector
                    .collect_segment(weight, segment_ord, segment_reader)
                    .inspect_err(|error| report_vector_error(self.index_rel.name(), error))
                    .unwrap_or_else(|error| {
                        report_segment_collection_error(&self.index_rel, error)
                    });
                if let Some(stats) = &self.directory.io_stats {
                    stats.end_segment(segment_reader.segment_id());
                }
                fruit
            })
            .collect()
    }
}

/// Shape-only inspection — never reads segment contents. The planning-time
/// gate relies on this to use a one-segment (`LargestSegment`) reader.
impl SearchIndexManifest {
    fn components(&self) -> &IndexComponents {
        &self.0.components
    }

    /// Capture the currently visible segment set without building a search query.
    pub fn capture(index_relation: &PgSearchRelation, mvcc_style: MvccSatisfies) -> Result<Self> {
        let components =
            SearchIndexReader::open_index_components(index_relation, mvcc_style, false, None)?;
        Ok(Self(Rc::new(SearchIndexManifestInner { components })))
    }

    /// This manifest's segment metadata, without selecting a mutable representation.
    pub fn segment_view(&self) -> SegmentView {
        SegmentView::capture(
            self.components().searcher.segment_readers(),
            &self.components().directory,
        )
    }

    /// Freeze this manifest's mutable representation for [`MvccSatisfies::ParallelWorker`].
    pub fn segment_view_for_parallel_workers(&self) -> SegmentView {
        self.segment_view()
            .for_parallel_workers(&self.components().directory)
    }
}

pub(super) fn enable_scoring(need_scores: bool, searcher: &Searcher) -> EnableScoring<'_> {
    if need_scores {
        EnableScoring::enabled_from_searcher(searcher)
            .with_disjunction_pruning(gucs::disjunction_pruning())
    } else {
        EnableScoring::disabled_from_searcher(searcher)
    }
}

#[derive(Default)]
pub struct ErasedFeatures {
    features: Vec<(SortByErasedType, SortDirection)>,
    // which, if any, of the erased features is the score feature
    // note: once https://github.com/quickwit-oss/tantivy/pull/2681#issuecomment-3340222261 is resolved,
    // this will be unnecessary
    score_index: Option<usize>,
}

impl ErasedFeatures {
    pub fn len(&self) -> usize {
        self.features.len()
    }

    pub fn is_empty(&self) -> bool {
        self.features.is_empty()
    }

    pub fn pop(&mut self) -> Option<(SortByErasedType, ComparatorEnum)> {
        self.features.pop().map(|(s, sort_direction)| {
            let order: ComparatorEnum = sort_direction.into();
            (s, order)
        })
    }

    /// Push a non-score feature.
    pub fn push_feature(&mut self, feature: SortByErasedType, direction: SortDirection) {
        self.features.push((feature, direction));
    }

    /// Push a score feature.
    pub fn push_score_feature(&mut self, direction: SortDirection) {
        self.score_index = Some(self.features.len());
        self.features
            .push((SortByErasedType::for_score(), direction));
    }

    pub fn score_index(&self) -> Option<usize> {
        self.score_index
    }

    pub fn try_get_score(&self, values: &[OwnedValue]) -> Option<Score> {
        self.score_index.and_then(|i| match values[i] {
            OwnedValue::F64(f) => Some(f as Score),
            OwnedValue::Null => None,
            _ => panic!("expected a f64 for the score"),
        })
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::test_support::{INDEX_COMPONENT_OPENS, segmented_index_fixture};
    use super::*;
    use std::collections::BTreeMap;

    /// Blocks the trace counted for `segment` since its last reset, taking every segment's
    /// counters.
    fn blocks_fetched(trace: &io_stats::Trace, segment: SegmentId) -> u64 {
        let mut map = serde_json::Map::new();
        if let Some(buffers) = trace.take_segments().get(&segment) {
            buffers.write_json(&mut map);
        }
        map.get("blocks_fetched")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    }
    use crate::index::segment_pruning::{InjectedStatsFailure, STATS_OPENS, inject_stats_failure};
    use crate::index::stats::SegmentStats;
    use crate::postgres::storage::mutable_cache;
    use crate::query::pdb_query::pdb;
    use crate::query::pdb_query::to_search_query_input;
    use crate::scan::range_partitioning::RangePartitioning;
    use pgrx::prelude::*;
    use std::iter::empty;
    use std::ops::Bound;
    use std::sync::atomic::Ordering as AtomicOrdering;
    use tantivy::index::SegmentComponent;
    use tantivy::vector::PostFilterStage;

    use super::test_support::{
        assert_pruning_matches_tantivy, open_index, open_snapshot_reader, range_query, term_query,
    };

    #[pg_test]
    fn topk_without_assigned_segments_skips_scoring_preparation() {
        let (index, _) = segmented_index_fixture("unassigned_topk", 2, true);
        let reader = open_snapshot_reader(&index, term_query("title", "silver"), true);
        let mutable = reader
            .segment_ids()
            .into_iter()
            .find(|id| reader.directory.is_mutable(id))
            .unwrap();
        let collector = TopDocs::with_limit(10).order_by_score();
        assert_eq!(
            reader.directory.mutable_segment_materialized(&mutable),
            Some(false)
        );
        let fruits = reader.collect_segment_readers_by_query_kind(empty(), None, &collector);
        assert!(fruits.is_empty());
        assert_eq!(
            reader.directory.mutable_segment_materialized(&mutable),
            Some(false)
        );

        let fruits = reader.collect_segment_readers_by_query_kind(
            reader
                .candidate_segment_readers()
                .map(|(ordinal, segment)| (ordinal, segment, SegmentQueryKind::Unconstrained)),
            None,
            &collector,
        );
        assert_eq!(
            reader.directory.mutable_segment_materialized(&mutable),
            Some(true)
        );
        assert_eq!(
            collector.merge_fruits(fruits).unwrap(),
            reader
                .searcher
                .search(reader.query().as_ref(), &collector)
                .unwrap()
        );
    }

    #[pg_test]
    fn bitmap_postings_are_requested_only_for_counts() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        use tantivy::collector::{Count, DocSetCollector};

        #[derive(Debug)]
        struct CheckBitmapOptIn {
            query: Box<dyn Query>,
            expected: bool,
            calls: Arc<AtomicUsize>,
        }

        impl Clone for CheckBitmapOptIn {
            fn clone(&self) -> Self {
                Self {
                    query: self.query.box_clone(),
                    expected: self.expected,
                    calls: Arc::clone(&self.calls),
                }
            }
        }

        impl Query for CheckBitmapOptIn {
            fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
                assert_eq!(scoring.bitmap_postings_enabled(), self.expected);
                self.calls.fetch_add(1, Relaxed);
                self.query.weight(scoring)
            }
        }

        let (index, _) = segmented_index_fixture("bitmap_opt_in", 2, false);
        for expected in [false, true] {
            let mut reader = open_snapshot_reader(&index, term_query("title", "silver"), false);
            let calls = Arc::new(AtomicUsize::new(0));
            reader.query = Arc::new(CheckBitmapOptIn {
                query: reader.query.box_clone(),
                expected,
                calls: Arc::clone(&calls),
            });
            if expected {
                assert_eq!(reader.collect(Count), 10);
                assert_eq!(reader.count_matched_docs().unwrap(), 10);
            } else {
                assert_eq!(reader.search().count(), 10);
                assert_eq!(reader.collect(DocSetCollector).len(), 10);
            }
            assert_eq!(calls.load(Relaxed), 2);
        }
    }

    #[pg_test]
    fn match_all_selectivity_opens_only_partial_indexes() {
        Spi::run(
            "CREATE TABLE match_all_full (id bigint PRIMARY KEY, title text NOT NULL);
             CREATE INDEX match_all_full_idx ON match_all_full USING paradedb (id, title);
             INSERT INTO match_all_full SELECT g, 'row ' || g FROM generate_series(1, 20) g;
             CREATE TABLE match_all_partial (id bigint PRIMARY KEY, title text NOT NULL);
             CREATE INDEX match_all_partial_idx ON match_all_partial USING paradedb (id, title)
             WHERE id > 5;
             INSERT INTO match_all_partial SELECT g, 'row ' || g FROM generate_series(1, 20) g;",
        )
        .unwrap();
        // SAFETY: this backend's own buffer usage counters, read on its main thread.
        let blocks = || unsafe {
            pg_sys::pgBufferUsage.shared_blks_hit + pg_sys::pgBufferUsage.shared_blks_read
        };
        for (name, partial) in [
            ("match_all_full_idx", false),
            ("match_all_partial_idx", true),
        ] {
            let index = open_index(name);
            let all = SearchQueryInput::WithIndex {
                oid: index.oid(),
                query: Box::new(SearchQueryInput::All),
            };
            let before = blocks();
            let selectivity = crate::api::operator::estimate_selectivity(&index, Arc::new(all));
            let read = blocks() - before;
            if partial {
                assert!(read > 0, "a partial index is opened for its estimate");
            } else {
                assert_eq!(selectivity, Some(1.0));
                assert_eq!(read, 0, "the estimate reads no buffers");
            }
        }
    }

    #[pg_test]
    fn vector_match_fraction_uses_range_statistics() {
        let (index, _) = segmented_index_fixture("vector_range_estimate", 1, false);
        let range = range_query("id", 9, 10);
        for query in [
            range.clone(),
            SearchQueryInput::Boolean {
                must: vec![SearchQueryInput::All, range.clone()],
                should: vec![],
                must_not: vec![],
                minimum_should_match: None,
            },
            SearchQueryInput::ConstScore {
                query: Box::new(range),
                score: 1.0,
            },
        ] {
            let mut reader = open_snapshot_reader(&index, query, false);
            assert_eq!(reader.estimate_vector_match_fraction(), 0.2);
            assert_eq!(reader.search().count(), 2);
            for (strategy, budget) in [
                (
                    VectorFilterStrategy::Pre {
                        uses_fast_fields: true,
                    },
                    28,
                ),
                (
                    VectorFilterStrategy::Post {
                        stage: PostFilterStage::BeforeQuantizedScoring,
                        estimated_selectivity: 0.2,
                    },
                    28,
                ),
                (
                    VectorFilterStrategy::Post {
                        stage: PostFilterStage::AfterQuantizedScoring,
                        estimated_selectivity: 0.2,
                    },
                    100,
                ),
            ] {
                reader.vector_filter_strategy = Some(strategy);
                assert_eq!(probe_params(&reader).max_probe, budget);
            }
        }
        for (query, expected) in [
            (SearchQueryInput::All, 1.0),
            (SearchQueryInput::Empty, 0.0),
            (
                SearchQueryInput::FieldedQuery {
                    field: "title".into(),
                    query: pdb::Query::Regex {
                        pattern: "sil.*".into(),
                    },
                },
                0.01,
            ),
        ] {
            let reader = open_snapshot_reader(&index, query, false);
            assert_eq!(reader.estimate_vector_match_fraction(), expected);
        }
        let (mutable, _) = segmented_index_fixture("vector_range_without_stats", 0, true);
        unsafe { pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot()) };
        let reader = open_snapshot_reader(&mutable, range_query("id", 1, 5), false);
        assert_eq!(reader.estimate_vector_match_fraction(), 0.01);
        drop(reader);
        unsafe { pg_sys::PopActiveSnapshot() };

        Spi::run(
            "CREATE TABLE vector_date_estimate AS
             SELECT g AS id, TIMESTAMPTZ '2000-01-01 00:00:00+00' + g * INTERVAL '1 microsecond' AS time
             FROM generate_series(1, 100) g;
             ALTER TABLE vector_date_estimate ADD PRIMARY KEY (id);
             CREATE INDEX vector_date_estimate_idx ON vector_date_estimate
             USING paradedb (id, time) WITH (target_segment_count = 1);",
        ).unwrap();
        let index = open_index("vector_date_estimate_idx");
        let query = SearchQueryInput::FieldedQuery {
            field: "time".into(),
            query: pdb::Query::Range {
                lower_bound: std::ops::Bound::Included(PdbOwnedValue::Date(
                    crate::postgres::datetime::PostgresDateTime::try_from_raw(91).unwrap(),
                )),
                upper_bound: std::ops::Bound::Unbounded,
            },
        };
        let reader = open_snapshot_reader(&index, query, false);
        assert_eq!(reader.estimate_vector_match_fraction(), 0.1);
        assert_eq!(reader.search().count(), 10);
    }

    #[pg_test]
    fn uniform_range_estimates_numeric_and_timestamp_bounds() {
        use crate::postgres::datetime::PostgresDateTime;

        Spi::run(
            "CREATE TABLE range_bounds_estimate AS
             SELECT g AS id, g::oid AS unsigned,
                    TIMESTAMPTZ '2000-01-01 00:00:00+00' + g * INTERVAL '1 microsecond' AS time,
                    9223372036854775707::bigint + g AS wide
             FROM generate_series(1, 100) g;
             ALTER TABLE range_bounds_estimate ADD PRIMARY KEY (id);
             CREATE INDEX range_bounds_estimate_idx ON range_bounds_estimate
             USING paradedb (id, unsigned, time, wide) WITH (target_segment_count = 1);",
        )
        .unwrap();
        let index = open_index("range_bounds_estimate_idx");
        for (field, value) in [
            ("id", PdbOwnedValue::I64 as fn(i64) -> PdbOwnedValue),
            ("unsigned", |value| PdbOwnedValue::U64(value as u64)),
            ("time", |value| {
                PdbOwnedValue::Date(PostgresDateTime::try_from_raw(value).unwrap())
            }),
            ("wide", |value| PdbOwnedValue::I64(i64::MAX - 100 + value)),
        ] {
            for (lower, upper, expected) in [
                (Bound::Included(91), Bound::Unbounded, 10),
                (Bound::Excluded(90), Bound::Unbounded, 10),
                (Bound::Unbounded, Bound::Included(10), 10),
                (Bound::Unbounded, Bound::Excluded(11), 10),
                (Bound::Included(100), Bound::Included(100), 1),
                (Bound::Included(20), Bound::Excluded(20), 0),
                (Bound::Included(90), Bound::Included(10), 0),
                (Bound::Excluded(100), Bound::Unbounded, 0),
                (Bound::Unbounded, Bound::Excluded(1), 0),
                (Bound::Unbounded, Bound::Unbounded, 100),
            ] {
                let query = SearchQueryInput::FieldedQuery {
                    field: field.into(),
                    query: pdb::Query::Range {
                        lower_bound: lower.map(value),
                        upper_bound: upper.map(value),
                    },
                };
                let reader = open_snapshot_reader(&index, query, false);
                let segment = reader.searcher.segment_reader(0);
                let stats = PgColumnStats::new(&reader.schema);
                let ctx = EstimateContext::new(segment, &stats);
                let estimate = reader.query.estimate_docs(&ctx).unwrap().unwrap();
                assert_eq!(estimate.live_docs(segment), expected, "{field}");
            }
        }
    }

    #[pg_test]
    fn uniform_range_estimates_float_constant_and_unknown_fields() {
        Spi::run(
            "CREATE TABLE range_float_estimate AS
             SELECT g AS id, (g - 1) * 100.0 / 99 AS score,
                    CASE WHEN g > 1 THEN (g - 1) * 100.0 / 99 END AS nullable,
                    100.0::float8 AS constant, 'NaN'::float8 AS nonfinite, 'a'::text AS name
             FROM generate_series(1, 100) g;
             ALTER TABLE range_float_estimate ALTER COLUMN score TYPE float8;
             ALTER TABLE range_float_estimate ALTER COLUMN nullable TYPE float8;
             ALTER TABLE range_float_estimate ADD PRIMARY KEY (id);
             CREATE INDEX range_float_estimate_idx ON range_float_estimate
             USING paradedb (id, score, nullable, constant, nonfinite, (name::pdb.literal))
             WITH (target_segment_count = 1);",
        )
        .unwrap();
        let index = open_index("range_float_estimate_idx");
        for (field, lower, upper, expected) in [
            ("score", Bound::Included(90.0), Bound::Unbounded, Some(10)),
            ("nullable", Bound::Included(90.0), Bound::Unbounded, None),
            ("nonfinite", Bound::Unbounded, Bound::Unbounded, None),
            (
                "constant",
                Bound::Included(90.0),
                Bound::Unbounded,
                Some(100),
            ),
            (
                "constant",
                Bound::Included(100.0),
                Bound::Included(100.0),
                Some(100),
            ),
            (
                "constant",
                Bound::Excluded(100.0),
                Bound::Unbounded,
                Some(0),
            ),
            (
                "constant",
                Bound::Unbounded,
                Bound::Excluded(100.0),
                Some(0),
            ),
        ] {
            let query = SearchQueryInput::FieldedQuery {
                field: field.into(),
                query: pdb::Query::Range {
                    lower_bound: lower.map(PdbOwnedValue::F64),
                    upper_bound: upper.map(PdbOwnedValue::F64),
                },
            };
            let reader = open_snapshot_reader(&index, query, false);
            let segment = reader.searcher.segment_reader(0);
            let stats = PgColumnStats::new(&reader.schema);
            let ctx = EstimateContext::new(segment, &stats);
            assert_eq!(
                reader
                    .query
                    .estimate_docs(&ctx)
                    .unwrap()
                    .map(|estimate| estimate.live_docs(segment)),
                expected,
                "{field}",
            );
        }
        let query = SearchQueryInput::FieldedQuery {
            field: "name".into(),
            query: pdb::Query::Range {
                lower_bound: Bound::Included(PdbOwnedValue::Str("a".into())),
                upper_bound: Bound::Included(PdbOwnedValue::Str("z".into())),
            },
        };
        let reader = open_snapshot_reader(&index, query, false);
        let segment = reader.searcher.segment_reader(0);
        let stats = PgColumnStats::new(&reader.schema);
        assert!(
            reader
                .query
                .estimate_docs(&EstimateContext::new(segment, &stats))
                .unwrap()
                .is_none()
        );
    }

    #[pg_test]
    fn statistics_estimation_uses_only_supported_query_trees() {
        let (index, _) = segmented_index_fixture("statistics_estimation", 1, false);
        let term = term_query("title", "silver");
        let phrase = SearchQueryInput::FieldedQuery {
            field: "title".into(),
            query: pdb::Query::TokenizedPhrase {
                phrase: "silver dragon".into(),
                slop: None,
                synonyms: None,
            },
        };
        let match_query = SearchQueryInput::FieldedQuery {
            field: "title".into(),
            query: pdb::Query::Match {
                value: "SILVER dragon".into(),
                tokenizer: None,
                distance: None,
                transposition_cost_one: None,
                prefix: None,
                conjunction_mode: Some(true),
                synonyms: None,
            },
        };
        let boolean = |must, should, must_not| SearchQueryInput::Boolean {
            must,
            should,
            must_not,
            minimum_should_match: None,
        };
        for (query, expected) in [
            (SearchQueryInput::All, 10),
            (SearchQueryInput::from_unfielded(pdb::Query::All), 10),
            (
                SearchQueryInput::FieldedQuery {
                    field: "title".into(),
                    query: pdb::Query::All,
                },
                10,
            ),
            (term.clone(), 10),
            (match_query.clone(), 10),
            (phrase.clone(), 1),
            (
                to_search_query_input(
                    "title".into(),
                    pdb::Query::ScoreAdjusted {
                        query: Box::new(pdb::Query::ScoreAdjusted {
                            query: Box::new(pdb::Query::TokenizedPhrase {
                                phrase: "silver dragon".into(),
                                slop: None,
                                synonyms: None,
                            }),
                            score: Some(pdb::ScoreAdjustStyle::Boost(2.0)),
                        }),
                        score: Some(pdb::ScoreAdjustStyle::Const(0.0)),
                    },
                ),
                1,
            ),
            (term_query("title", "absent"), 0),
            (
                boolean(vec![SearchQueryInput::All, term.clone()], vec![], vec![]),
                10,
            ),
            (
                boolean(vec![SearchQueryInput::All], vec![], vec![term.clone()]),
                0,
            ),
            (
                boolean(vec![term.clone(), phrase.clone()], vec![], vec![]),
                1,
            ),
            (
                boolean(
                    vec![term.clone()],
                    vec![],
                    vec![term_query("title", "absent")],
                ),
                10,
            ),
            (
                boolean(
                    vec![],
                    vec![
                        term.clone(),
                        boolean(vec![match_query.clone()], vec![], vec![]),
                    ],
                    vec![],
                ),
                10,
            ),
            (
                SearchQueryInput::WithIndex {
                    oid: index.oid(),
                    query: Box::new(phrase.clone()),
                },
                1,
            ),
            (range_query("id", 1, 5), 5),
        ] {
            for query in [
                query.clone(),
                SearchQueryInput::Boost {
                    query: Box::new(query.clone()),
                    factor: 2.0,
                },
                SearchQueryInput::ConstScore {
                    query: Box::new(SearchQueryInput::Boost {
                        query: Box::new(query),
                        factor: 2.0,
                    }),
                    score: 0.0,
                },
            ] {
                let reader = SearchIndexReader::open(
                    &index,
                    Arc::new(query.clone()),
                    false,
                    MvccSatisfies::LargestSegment,
                )
                .unwrap();
                assert!(reader.estimate_from_statistics, "{query:?}");
                let estimate = reader.estimate_docs(RowEstimate::Known(10));
                assert_eq!(estimate.matching_docs, expected, "{query:?}");
                assert_eq!(
                    reader
                        .build_query_tree_with_estimates(query.clone())
                        .unwrap()
                        .estimated_docs,
                    Some(expected),
                    "{query:?}"
                );
                assert_eq!(
                    reader.estimate_docs(RowEstimate::Known(100)).matching_docs,
                    expected * 10
                );
                assert_eq!(reader.estimate_docs(RowEstimate::Unknown).total_docs, 10);
            }
        }

        let mut fuzzy_match = match_query;
        if let SearchQueryInput::FieldedQuery {
            query: pdb::Query::Match { distance, .. },
            ..
        } = &mut fuzzy_match
        {
            *distance = Some(1);
        }
        for unsupported in [
            fuzzy_match,
            SearchQueryInput::Parse {
                query_string: "title:silver".into(),
                lenient: None,
                conjunction_mode: None,
            },
            SearchQueryInput::Parse {
                query_string: "title:\"silver dragon\"".into(),
                lenient: None,
                conjunction_mode: None,
            },
            SearchQueryInput::FieldedQuery {
                field: "title".into(),
                query: pdb::Query::Regex {
                    pattern: "sil.*".into(),
                },
            },
            to_search_query_input(
                "title".into(),
                pdb::Query::ScoreAdjusted {
                    query: Box::new(pdb::Query::Regex {
                        pattern: "sil.*".into(),
                    }),
                    score: Some(pdb::ScoreAdjustStyle::Boost(2.0)),
                },
            ),
        ] {
            for query in [
                unsupported.clone(),
                SearchQueryInput::Boost {
                    query: Box::new(unsupported.clone()),
                    factor: 2.0,
                },
                SearchQueryInput::ConstScore {
                    query: Box::new(unsupported.clone()),
                    score: 0.0,
                },
                boolean(vec![phrase.clone(), unsupported.clone()], vec![], vec![]),
                boolean(vec![], vec![term.clone(), unsupported.clone()], vec![]),
                boolean(vec![term.clone()], vec![], vec![unsupported]),
            ] {
                let reader = SearchIndexReader::open(
                    &index,
                    Arc::new(query.clone()),
                    false,
                    MvccSatisfies::LargestSegment,
                )
                .unwrap();
                assert!(!reader.estimate_from_statistics, "{query:?}");
                let segment = reader.searcher.segment_reader(0);
                let (count, mut cost) = scorer_estimate(reader.weight().as_ref(), segment);
                if let Some(shortest) = reader.shortest_posting_list(segment) {
                    cost = cost.max(shortest);
                }
                let estimate = reader.estimate_docs(RowEstimate::Known(10));
                assert_eq!(
                    (estimate.matching_docs, estimate.query_cost),
                    (count as usize, cost),
                    "{query:?}"
                );
                let mut tree = reader.build_query_tree_with_estimates(query).unwrap();
                assert_eq!(tree.estimated_docs, Some(count as usize));
                tree.traverse_mut(0, &mut |node, _| {
                    if node.query == phrase {
                        assert_eq!(node.estimated_docs, Some(10));
                    }
                });
            }
        }
        for (name, mutable, expected) in [
            ("statistics_empty", false, 0),
            ("statistics_mutable", true, 5),
        ] {
            let (index, _) = segmented_index_fixture(name, 0, mutable);
            unsafe { pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot()) };
            let reader = SearchIndexReader::open(
                &index,
                Arc::new(term_query("title", "mutable")),
                false,
                MvccSatisfies::LargestSegment,
            )
            .unwrap();
            let estimate = reader.estimate_docs(RowEstimate::Unknown);
            assert_eq!(estimate.matching_docs, expected);
            assert_eq!(estimate.total_docs, expected as u64);
            unsafe { pg_sys::PopActiveSnapshot() };
        }
    }

    #[pg_test]
    fn collect_ctidset_rebinds_visibility_to_each_reader() {
        let (index_rel, heap_oid) = segmented_index_fixture("ctidset_reader_reuse", 2, false);
        let heap_rel = PgSearchRelation::open(heap_oid);
        unsafe { pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot()) };
        let mut visibility =
            VisibilityChecker::with_rel_and_snap(&heap_rel, unsafe { pg_sys::GetActiveSnapshot() });
        let largest = SearchIndexReader::open(
            &index_rel,
            Arc::new(SearchQueryInput::All),
            false,
            MvccSatisfies::LargestSegment,
        )
        .unwrap();
        let KeySet::InMemory(largest_ctids) = largest.collect_ctidset(&mut visibility) else {
            panic!("expected an in-memory CTID set");
        };
        assert_eq!(largest_ctids.len(), 10);

        let reader = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        let KeySet::InMemory(all_ctids) = reader.collect_ctidset(&mut visibility) else {
            panic!("expected an in-memory CTID set");
        };
        assert_eq!(all_ctids.len(), 20);
        assert!(largest_ctids.is_subset(&all_ctids));
        unsafe { pg_sys::PopActiveSnapshot() };
    }

    #[pg_test]
    fn segment_pruning_preserves_unsigned_terms_encoded_as_signed_values() {
        Spi::run(
            "CREATE TABLE pruning_signed_terms (id bigint PRIMARY KEY, x bigint NOT NULL);
             CREATE INDEX pruning_signed_terms_idx ON pruning_signed_terms USING paradedb (id, x)
             WITH (partition_by = 'x', background_layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO pruning_signed_terms VALUES
                 (1, -1), (2, -2), (3, '-9223372036854775808'), (4, '9223372036854775807');
             RESET paradedb.global_mutable_segment_rows;",
        )
        .unwrap();
        let index_rel = open_index("pruning_signed_terms_idx");
        let field = FieldName::from("x");
        let mut queries = Vec::new();
        for value in [i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX - 1, u64::MAX] {
            // Only `i64::MAX` fits the field. No value in it is equal to a larger one.
            let expected = usize::from(value == i64::MAX as u64);
            let value = PdbOwnedValue::U64(value);
            for query in [
                SearchQueryInput::FieldedQuery {
                    field: field.clone(),
                    query: pdb::Query::Term {
                        value: value.clone(),
                    },
                },
                SearchQueryInput::FieldedQuery {
                    field: field.clone(),
                    query: pdb::Query::TermSet {
                        terms: vec![value.clone()],
                    },
                },
                SearchQueryInput::TermSet {
                    termset: Arc::new(std::collections::BTreeMap::from([(
                        field.clone(),
                        vec![value],
                    )])),
                },
            ] {
                queries.push((query, expected));
            }
        }
        // Both endpoints lie above the field's range, so no value falls between them.
        queries.push((
            SearchQueryInput::FieldedQuery {
                field,
                query: pdb::Query::Range {
                    lower_bound: Bound::Included(PdbOwnedValue::U64(u64::MAX - 1)),
                    upper_bound: Bound::Excluded(PdbOwnedValue::U64(u64::MAX)),
                },
            },
            0,
        ));
        let probe = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        let snapshot = probe.segment_stats_snapshot();
        let field = probe.schema().search_field("x").unwrap();
        assert!(!snapshot.is_empty());
        for ordinal in 0..snapshot.len() {
            assert!(
                snapshot.empirical(ordinal, &field).is_some(),
                "must exercise statistics"
            );
        }
        for (query, expected) in queries {
            for scoring in [false, true] {
                let reader = open_snapshot_reader(&index_rel, query.clone(), scoring);
                assert_pruning_matches_tantivy(&reader, expected);
                // A query that no value of the field can match prunes every segment.
                if expected == 0 {
                    let candidates = reader.segment_pruning_estimate().candidate_segments;
                    assert_eq!(candidates, 0, "{query:?}");
                }
            }
        }
    }

    /// `from_manifest` must reuse the capture's open (zero additional index opens) and must
    /// still install the index's tokenizers: the `Parse` query below matches rows only if
    /// the shared managers now hold them.
    #[pg_test]
    fn from_manifest_reuses_the_captured_open() {
        let (index_rel, _heap) = segmented_index_fixture("manifest_reuse_test", 2, false);
        let manifest = SearchIndexManifest::capture(&index_rel, MvccSatisfies::Snapshot)
            .expect("manifest capture");
        assert!(
            manifest.segment_view().len() >= 2,
            "fixture must span several segments"
        );

        let opens_before = INDEX_COMPONENT_OPENS.load(std::sync::atomic::Ordering::Relaxed);
        let reader = SearchIndexReader::from_manifest(
            &manifest,
            &index_rel,
            Arc::new(SearchQueryInput::Parse {
                query_string: "title:silver".to_string(),
                lenient: None,
                conjunction_mode: None,
            }),
            /* need_scores */ false,
            None,
            /* needs_tokenizer_manager */ true,
        )
        .expect("from_manifest");

        assert_eq!(
            INDEX_COMPONENT_OPENS.load(std::sync::atomic::Ordering::Relaxed),
            opens_before,
            "building a reader from a manifest must not open the index again"
        );
        assert_eq!(
            reader.segment_view(),
            manifest.segment_view(),
            "the reader replays the capture's frozen segment set"
        );
        assert_eq!(
            reader.search().count(),
            10,
            "the tokenized query resolves through the registered tokenizers"
        );
        // Registration must reach managers shared with the already-built searcher (execution
        // paths like MoreLikeThis and fast-field normalization look tokenizers up through it,
        // not through the parse-time index handle).
        use tantivy::tokenizer::{RawTokenizer, TextAnalyzer};
        let probe = || TextAnalyzer::from(RawTokenizer::default());
        manifest
            .components()
            .index
            .tokenizers()
            .register("test_probe", probe());
        manifest
            .components()
            .index
            .fast_field_tokenizer()
            .register("test_probe", probe());
        assert!(
            reader
                .searcher()
                .index()
                .tokenizers()
                .get("test_probe")
                .is_some(),
            "registering into the manifest's manager must be visible through the searcher"
        );
        assert!(
            reader
                .searcher()
                .index()
                .fast_field_tokenizer()
                .get("test_probe")
                .is_some(),
            "the fast-field manager must be shared the same way"
        );
    }

    #[pg_test]
    fn static_pruning_skips_scorer_construction() {
        use crate::index::reader::scorer::test_support::SCORERS_OPENED;

        let (index_rel, _heap) = segmented_index_fixture("static_segment_pruning_test", 4, false);
        let query = range_query("id", 1, 10);
        let reader = open_snapshot_reader(&index_rel, query, false);
        assert_eq!(reader.segment_pruning_estimate().candidate_segments, 1);
        SCORERS_OPENED.store(0, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(reader.search().count(), 10);
        assert_eq!(
            SCORERS_OPENED.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "only the candidate segment may open a scorer"
        );
    }

    #[pg_test]
    fn analyzed_text_and_uuid_terms_keep_segments_eligible() {
        Spi::run(
            "CREATE TABLE analyzed_pruning (id bigint PRIMARY KEY, title text NOT NULL, lit text NOT NULL, u uuid NOT NULL);
             CREATE INDEX analyzed_pruning_idx ON analyzed_pruning
             USING paradedb (id, (title::pdb.unicode_words('columnar=true')), (lit::pdb.literal), u)
             WITH (partition_by = 'id', target_segment_count = 8, background_layer_sizes = '0',
                   text_fields = '{\"u\": {\"tokenizer\": {\"type\": \"default\"}, \"fast\": true}}');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO analyzed_pruning
             SELECT g, 'silver dragon ' || g, 'silver dragon ' || g, '550e8400-e29b-41d4-a716-446655440000'::uuid
             FROM generate_series(1, 10) g;
             INSERT INTO analyzed_pruning
             SELECT g, 'quiet river ' || g, 'quiet river ' || g, '650e8400-e29b-41d4-a716-446655440000'::uuid
             FROM generate_series(11, 20) g;
             RESET paradedb.global_mutable_segment_rows;",
        ).unwrap();
        let index_rel = open_index("analyzed_pruning_idx");
        let probe = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        assert_eq!(probe.total_segment_count(), 2);
        let with_partition_predicate = |query| SearchQueryInput::Boolean {
            must: vec![range_query("id", 1, 20), query],
            should: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };
        // UUID keeps its search field type even though its Tantivy field is analyzed text.
        // Both tokens lie outside the whole-value bounds in at least one segment.
        for (name, token, expected) in [("title", "silver", 10), ("u", "e29b", 20)] {
            let field = probe.schema().search_field(name).unwrap();
            let snapshot = probe.segment_stats_snapshot();
            assert!(
                (0..snapshot.len()).all(|ord| snapshot.empirical(ord, &field).is_some()),
                "the analyzed-field guard must run with available whole-value statistics"
            );
            let value = PdbOwnedValue::Str(token.to_string());
            for query in [
                pdb::Query::Term {
                    value: value.clone(),
                },
                pdb::Query::TermSet {
                    terms: vec![value.clone()],
                },
                pdb::Query::Range {
                    lower_bound: Bound::Included(value.clone()),
                    upper_bound: Bound::Included(value),
                },
            ] {
                let reader = open_snapshot_reader(
                    &index_rel,
                    with_partition_predicate(SearchQueryInput::FieldedQuery {
                        field: FieldName::from(name),
                        query,
                    }),
                    false,
                );
                assert_eq!(
                    reader.segment_pruning_estimate().candidate_segments,
                    2,
                    "whole-value statistics cannot reject analyzed tokens: {name}"
                );
            }
            let reader = open_snapshot_reader(
                &index_rel,
                with_partition_predicate(term_query(name, token)),
                false,
            );
            assert_pruning_matches_tantivy(&reader, expected);
        }
        // Whole-value terms are what the statistics describe.
        let reader = open_snapshot_reader(
            &index_rel,
            with_partition_predicate(term_query("lit", "silver dragon 1")),
            false,
        );
        assert_eq!(reader.segment_pruning_estimate().candidate_segments, 1);
        assert_pruning_matches_tantivy(&reader, 1);
    }

    /// One partition's scan omits the range filter on fully included segments and keeps it on
    /// partially included ones. The exact query over every segment is the oracle for rows (and
    /// for scores, on `All`); the two-reader form is the oracle for scores on every query, and
    /// the base weight is prepared once, lazily, for both variants.
    #[pg_test]
    fn partition_filter_is_omitted_only_when_redundant() {
        use crate::index::stats::segments_for_partition;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        #[derive(Debug)]
        struct CountPreparation {
            query: Box<dyn Query>,
            calls: Arc<AtomicUsize>,
        }

        impl Clone for CountPreparation {
            fn clone(&self) -> Self {
                Self {
                    query: self.query.box_clone(),
                    calls: Arc::clone(&self.calls),
                }
            }
        }

        impl Query for CountPreparation {
            fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
                self.calls.fetch_add(1, Relaxed);
                self.query.weight(scoring)
            }
        }

        fn scored_hits(
            results: impl Iterator<Item = (SearchIndexScore, DocAddress)>,
        ) -> BTreeMap<(SegmentOrdinal, DocId), f32> {
            results
                .map(|(score, doc)| ((doc.segment_ord, doc.doc_id), score.bm25))
                .collect()
        }
        let check = |index_rel: &PgSearchRelation,
                     query: &SearchQueryInput,
                     scoring: bool,
                     partitioning: &RangePartitioning,
                     partition: usize,
                     expected_all: usize,
                     expected_included: usize,
                     expected_partial: usize| {
            let mut reader = open_snapshot_reader(index_rel, query.clone(), scoring);
            let bounds = partitioning.partition_bounds(partition);
            let segments = segments_for_partition(&reader, partitioning, partition);
            assert_eq!(
                (segments.included.len(), segments.partially_included.len()),
                (expected_included, expected_partial),
                "{query:?}, {bounds:?}"
            );

            let make_bounds_query =
                || Box::new(ConstScoreQuery::new(reader.make_query(&bounds, None), 0.0));
            let exact = scored_hits(reader.clone().and_query(make_bounds_query()).search());
            let is_all = matches!(query, SearchQueryInput::All);
            if is_all {
                assert_eq!(exact.len(), expected_all, "{bounds:?}");
            }
            // Partition bounds are wrapped in ConstScoreQuery(..., 0.0) so they do not
            // alter scores. Applying the range across all segments or per group matches
            // the per-partition search.
            let per_group = scored_hits(
                reader
                    .search_segments(segments.included.iter().copied())
                    .chain(
                        reader
                            .clone()
                            .and_query(make_bounds_query())
                            .search_segments(segments.partially_included.iter().copied()),
                    ),
            );

            let calls = Arc::new(AtomicUsize::new(0));
            reader.query = Arc::new(CountPreparation {
                query: reader.query.box_clone(),
                calls: Arc::clone(&calls),
            });
            let scan = reader.search_segments_with_range_filter(&segments, &bounds);
            assert_eq!(calls.load(Relaxed), 0, "preparation must remain lazy");
            let actual = scored_hits(scan);
            assert_eq!(actual.len(), exact.len(), "{query:?}, {bounds:?}");
            assert_eq!(actual, exact, "{query:?}, scoring={scoring}, {bounds:?}");
            assert_eq!(
                actual, per_group,
                "{query:?}, scoring={scoring}, {bounds:?}"
            );
            assert_eq!(
                calls.load(Relaxed),
                usize::from(expected_included > 0) + usize::from(expected_partial > 0)
            );
        };

        // Fixture ids 1..=20 over two NOT NULL segments holding 1..=10 and 11..=20.
        let (index_rel, _heap) = segmented_index_fixture("contained_range_filter_test", 2, false);
        let text = SearchQueryInput::Boolean {
            must: vec![],
            should: vec![term_query("title", "silver"), term_query("title", "quiet")],
            must_not: vec![],
            minimum_should_match: Some(1),
        };
        for query in [
            SearchQueryInput::All,
            term_query("title", "silver"),
            term_query("title", "absent"),
            text.clone(),
            SearchQueryInput::Boost {
                query: Box::new(text.clone()),
                factor: 2.5,
            },
            SearchQueryInput::ConstScore {
                query: Box::new(text),
                score: 3.0,
            },
        ] {
            for scoring in [false, true] {
                for (split, partition, expected_all, included, partial) in [
                    (11, 0, 10, 1, 0),
                    (11, 1, 10, 1, 0),
                    (5, 0, 4, 0, 1),
                    (15, 0, 14, 1, 1),
                    (15, 1, 6, 0, 1),
                    (100, 1, 0, 0, 0),
                ] {
                    let partitioning = RangePartitioning {
                        partition_by: FieldName::from("id"),
                        split_points: vec![PdbOwnedValue::I64(split)],
                    };
                    check(
                        &index_rel,
                        &query,
                        scoring,
                        &partitioning,
                        partition,
                        expected_all,
                        included,
                        partial,
                    );
                }
            }
        }

        Spi::run(
            "CREATE TABLE nullable_partition_filter (id bigint PRIMARY KEY, value bigint);
             CREATE INDEX nullable_partition_filter_idx ON nullable_partition_filter
             USING paradedb (id, value)
             WITH (target_segment_count = 8, background_layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO nullable_partition_filter VALUES (1, 10), (2, 20), (3, NULL);
             RESET paradedb.global_mutable_segment_rows;",
        )
        .unwrap();
        let index_rel = open_index("nullable_partition_filter_idx");
        let reader = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        let field = reader.schema().search_field("value").unwrap();
        assert_eq!(reader.segment_ids().len(), 1);
        assert!(
            reader
                .segment_stats_snapshot()
                .empirical(0, &field)
                .unwrap()
                .nullable
        );
        // Partition 0 owns the NULL rows, so a nullable segment inside its value range is fully
        // included and searches without the partition filter: all three rows belong to it.
        // With the edge inside the segment, partition 0 keeps the NULL row and drops the value
        // above the edge. Partition 1 does not own NULLs, so the same segment stays partially
        // included and the filter excludes the NULL row.
        for (split, partition, expected_all, included, partial) in
            [(21, 0, 3, 1, 0), (15, 0, 2, 0, 1), (5, 1, 2, 0, 1)]
        {
            let partitioning = RangePartitioning {
                partition_by: FieldName::from("value"),
                split_points: vec![PdbOwnedValue::I64(split)],
            };
            for scoring in [false, true] {
                check(
                    &index_rel,
                    &SearchQueryInput::All,
                    scoring,
                    &partitioning,
                    partition,
                    expected_all,
                    included,
                    partial,
                );
            }
        }
    }

    #[pg_test]
    fn statistics_are_read_only_when_a_decision_needs_them() {
        use crate::index::segment_pruning::EMPIRICAL_READS;
        use std::sync::atomic::Ordering::Relaxed;

        let (index_rel, _heap) = segmented_index_fixture("direct_segment_checks", 4, true);

        STATS_OPENS.store(0, Relaxed);
        let unprovable = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        assert_eq!(unprovable.search().count(), 45);
        assert_eq!(
            STATS_OPENS.load(Relaxed),
            0,
            "a query without a provable predicate must not open any .stats component"
        );
        // Planning estimates prune candidate segments using .stats before estimating.
        let estimating = SearchIndexReader::open(
            &index_rel,
            Arc::new(range_query("id", 100, 200)),
            false,
            MvccSatisfies::LargestSegment,
        )
        .unwrap();
        assert_eq!(
            STATS_OPENS.load(Relaxed),
            0,
            "opening a reader must not open statistics"
        );
        let estimate = estimating.estimate_docs(RowEstimate::Known(40));
        assert_eq!(estimate.matching_docs, 0);
        assert_eq!(estimate.query_cost, 0);
        assert_eq!(
            STATS_OPENS.load(Relaxed),
            1,
            "estimating docs prunes using the segment's statistics"
        );
        assert_eq!(estimating.segment_pruning_estimate().candidate_segments, 0);
        assert_eq!(
            STATS_OPENS.load(Relaxed),
            1,
            "subsequent pruning checks reuse the opened statistics"
        );

        let manifest = SearchIndexManifest::capture(&index_rel, MvccSatisfies::Snapshot).unwrap();
        let query = SearchQueryInput::Boolean {
            must: vec![range_query("id", 1, 30), range_query("id", 5, 25)],
            should: vec![],
            must_not: vec![],
            minimum_should_match: None,
        };
        EMPIRICAL_READS.store(0, Relaxed);
        STATS_OPENS.store(0, Relaxed);
        let reader = SearchIndexReader::from_manifest(
            &manifest,
            &index_rel,
            Arc::new(query),
            false,
            None,
            false,
        )
        .unwrap();
        assert_eq!(reader.segment_ids().len(), 5);
        assert_eq!(
            reader.segment_pruning_estimate().candidate_segments,
            4,
            "the mutable segment has no statistics and must remain a candidate"
        );
        assert_eq!(
            EMPIRICAL_READS.load(Relaxed),
            7,
            "three segments need both conjuncts; the fourth stops after the impossible first conjunct"
        );
        assert_pruning_matches_tantivy(&reader, 21);
        let derived = reader.and_query_input(&range_query("id", 11, 20));
        assert_pruning_matches_tantivy(&derived, 10);
        assert_eq!(
            EMPIRICAL_READS.load(Relaxed),
            7,
            "subsequent searches and derived readers reuse cached per-segment candidacy"
        );
        let sibling = SearchIndexReader::from_manifest(
            &manifest,
            &index_rel,
            Arc::new(range_query("id", 31, 40)),
            false,
            None,
            false,
        )
        .unwrap();
        assert_pruning_matches_tantivy(&sibling, 10);
        assert_eq!(
            STATS_OPENS.load(Relaxed),
            5,
            "derived readers and manifest siblings reuse opened components, including absence"
        );
        let fresh = open_snapshot_reader(&index_rel, range_query("id", 31, 40), false);
        assert_pruning_matches_tantivy(&fresh, 10);
        assert_eq!(
            STATS_OPENS.load(Relaxed),
            10,
            "a new execution view opens its own components"
        );
    }

    #[pg_test]
    fn collect_validates_the_collector_before_pruning() {
        let (index_rel, _heap) = segmented_index_fixture("collector_schema_check", 2, false);
        let reader = open_snapshot_reader(&index_rel, range_query("id", 100, 200), false);
        assert_eq!(
            reader.segment_pruning_estimate().candidate_segments,
            0,
            "the query must prune every segment so no segment collection can raise the error"
        );
        let error = pgrx::PgTryBuilder::new(std::panic::AssertUnwindSafe(|| {
            reader.collect(
                TopDocs::with_limit(1)
                    .order_by(SortByStaticFastValue::<i64>::for_field("no_such_field")),
            );
            None
        }))
        .catch_others(|caught| match caught {
            pgrx::pg_sys::panic::CaughtError::RustPanic { ereport, .. } => {
                Some(ereport.message().to_string())
            }
            other => other.rethrow(),
        })
        .execute()
        .expect("an unknown sort field must fail even with nothing to collect");
        assert!(error.contains("no_such_field"), "{error}");
    }

    #[pg_test]
    fn term_sets_read_each_field_at_most_once_per_segment() {
        use crate::index::segment_pruning::EMPIRICAL_READS;
        use std::collections::BTreeMap;
        use std::sync::atomic::Ordering::Relaxed;

        Spi::run("CREATE TABLE grouped_term_proofs (id bigint PRIMARY KEY, x bigint NOT NULL, title text NOT NULL);
            CREATE INDEX grouped_term_proofs_idx ON grouped_term_proofs USING paradedb
            (id, x, (title::pdb.unicode_words('columnar=true')))
            WITH (partition_by = 'id,x', background_layer_sizes = '0');
            SET paradedb.global_mutable_segment_rows = 0;
            INSERT INTO grouped_term_proofs SELECT g, g + 1000, 'alpha beta' FROM generate_series(1, 10) g;
            INSERT INTO grouped_term_proofs SELECT g, g + 1000, 'alpha beta' FROM generate_series(11, 20) g;
            RESET paradedb.global_mutable_segment_rows;").unwrap();
        let index_rel = open_index("grouped_term_proofs_idx");
        let mut same_field: BTreeMap<FieldName, Vec<PdbOwnedValue>> = BTreeMap::from([(
            FieldName::from("id"),
            (1000..1512).map(PdbOwnedValue::I64).collect(),
        )]);
        // Duplicates neither multiply results nor create additional field proof passes.
        same_field
            .entry(FieldName::from("id"))
            .and_modify(|values| values.extend([PdbOwnedValue::I64(10), PdbOwnedValue::I64(10)]));
        let mut mixed_fields = same_field.clone();
        mixed_fields.insert(FieldName::from("x"), vec![PdbOwnedValue::I64(1011)]);
        let mut unsupported = mixed_fields.clone();
        unsupported.insert(
            FieldName::from("title"),
            vec![PdbOwnedValue::Str("alpha".into())],
        );
        for (termset, expected, candidates, passes) in [
            (Arc::new(BTreeMap::new()), 0, 0, 0),
            (Arc::new(same_field), 1, 1, 1),
            (Arc::new(mixed_fields), 2, 2, 2),
            (Arc::new(unsupported), 20, 2, 2),
        ] {
            for scoring in [false, true] {
                EMPIRICAL_READS.store(0, Relaxed);
                let reader = open_snapshot_reader(
                    &index_rel,
                    SearchQueryInput::TermSet {
                        termset: termset.clone(),
                    },
                    scoring,
                );
                assert_eq!(reader.segment_ids().len(), 2);
                assert_eq!(
                    reader.segment_pruning_estimate().candidate_segments,
                    candidates
                );
                assert!(
                    EMPIRICAL_READS.load(Relaxed) <= passes * 2,
                    "each supported field is read at most once per segment; disjunction can stop earlier"
                );
                if passes == 1 {
                    assert_eq!(
                        EMPIRICAL_READS.load(Relaxed),
                        2,
                        "the single-field case checks both segments despite having hundreds of terms"
                    );
                }
                assert_pruning_matches_tantivy(&reader, expected);
            }
        }
    }

    #[pg_test]
    fn candidate_iteration_keeps_ordinals_and_lazy_checkout() {
        use std::cell::Cell;
        let (index_rel, _heap) = segmented_index_fixture("candidate_iteration", 4, false);
        let reader = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        let checked_out = Cell::new(0);
        let ids = reader.segment_ids();
        let mut readers = reader.segment_readers_in_segments(
            ids.iter()
                .copied()
                .inspect(|_| checked_out.set(checked_out.get() + 1)),
        );
        assert_eq!(checked_out.get(), 0);
        assert_eq!(readers.next().unwrap().0, 0);
        assert_eq!(
            checked_out.get(),
            1,
            "requesting one segment must not consume the remaining work"
        );
        drop(readers);
        let narrowed = open_snapshot_reader(&index_rel, range_query("id", 11, 20), false);
        let weakened = narrowed.and_query(Box::new(tantivy::query::AllQuery));
        assert_eq!(weakened.segment_pruning_estimate().candidate_segments, 1);
        assert_eq!(weakened.search().count(), 10);
    }

    #[pg_test]
    fn vector_parallelism_uses_work_only_for_filters() {
        Spi::run(
            "SET max_parallel_workers_per_gather = 2;
             SET parallel_setup_cost = 0;
             SET parallel_tuple_cost = 0;
             SET paradedb.min_rows_per_worker = 0;
             CREATE TABLE vector_parallelism (id bigint PRIMARY KEY, category text, embedding pdb.vector(3), heap_value bigint DEFAULT 1);
             CREATE INDEX vector_parallelism_idx ON vector_parallelism
             USING paradedb (id, (category::pdb.literal), embedding pdb.vector_l2_ops)
             WITH (background_layer_sizes = '0', layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO vector_parallelism (id, category, embedding) SELECT g, CASE WHEN g % 2 = 0 THEN 'keep' ELSE 'other' END, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(1,100) g;
             INSERT INTO vector_parallelism (id, category, embedding) SELECT g, CASE WHEN g % 2 = 0 THEN 'keep' ELSE 'other' END, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(101,200) g;
             SET vector_parallelism.filter = 'keep OR other';
             SET vector_parallelism.range = '[2 TO 100]';
             RESET paradedb.global_mutable_segment_rows;"
        ).unwrap();
        for (predicate, workers, parallel) in [
            ("", 2, false),
            ("AND category = 'keep'", 2, false),
            (
                "AND category @@@ pdb.parse_with_field(current_setting('vector_parallelism.filter'))",
                2,
                false,
            ),
            ("AND id > 1", 2, true),
            (
                "AND id @@@ pdb.parse_with_field(current_setting('vector_parallelism.range'))",
                2,
                true,
            ),
            ("AND heap_value = 1", 2, false),
            ("AND category = 'keep' AND heap_value = 1", 2, false),
            ("AND category = 'keep'", 0, false),
            ("AND id > 1", 0, false),
            ("AND heap_value = 1", 0, false),
        ] {
            Spi::run(&format!("SET max_parallel_workers_per_gather = {workers}")).unwrap();
            let plan = Spi::get_one::<pgrx::Json>(&format!(
                "EXPLAIN (VERBOSE, COSTS OFF, FORMAT JSON) SELECT id FROM vector_parallelism WHERE id @@@ pdb.all() {predicate} ORDER BY embedding <-> '[1,1,0]'::pdb.vector LIMIT 5"
            )).unwrap().unwrap().0;
            let mut nodes = vec![&plan[0]["Plan"]];
            let mut found = false;
            let mut workers = false;
            while let Some(node) = nodes.pop() {
                workers |= node["Workers Planned"].as_u64().unwrap_or(0) > 0;
                if node["Index"] == "vector_parallelism_idx" {
                    found = true;
                    assert_eq!(node["Parallel Aware"], parallel, "{plan}");
                    assert_eq!(node["Worker Selection"], "Vector work", "{plan}");
                    if predicate.contains("heap_value") {
                        assert_eq!(
                            node["Vector Search"]["Filtering"], "Deferred until execution",
                            "{plan}"
                        );
                        assert!(
                            node["Tantivy Query"].to_string().contains("heap_filter"),
                            "{plan}"
                        );
                    }
                    if predicate.contains("category") {
                        assert!(
                            node["Tantivy Query"].to_string().contains("category"),
                            "{plan}"
                        );
                        assert!(node.get("Filter").is_none(), "{plan}");
                    }
                }
                if let Some(children) = node["Plans"].as_array() {
                    nodes.extend(children);
                }
            }
            assert!(found, "{plan}");
            assert_eq!(workers, parallel, "{plan}");
        }
        Spi::run(
            "ANALYZE vector_parallelism;
             UPDATE pg_class SET reltuples = 10000000 WHERE oid = 'vector_parallelism'::regclass;
             SET max_parallel_workers_per_gather = 2;
             SET paradedb.vector_cluster_max_probe = 65536;",
        )
        .unwrap();
        for (predicate, parallel) in [("", false), ("AND category = 'keep'", true)] {
            let plan = Spi::get_one::<pgrx::Json>(&format!(
                "EXPLAIN (VERBOSE, COSTS OFF, FORMAT JSON) SELECT id FROM vector_parallelism WHERE id @@@ pdb.all() {predicate} ORDER BY embedding <-> '[1,1,0]'::pdb.vector LIMIT 5"
            )).unwrap().unwrap().0;
            let mut nodes = vec![&plan[0]["Plan"]];
            let mut found = false;
            while let Some(node) = nodes.pop() {
                if node["Index"] == "vector_parallelism_idx" {
                    found = true;
                    assert_eq!(node["Parallel Aware"], parallel, "{plan}");
                    assert_eq!(node["Worker Selection"], "Vector work", "{plan}");
                }
                if let Some(children) = node["Plans"].as_array() {
                    nodes.extend(children);
                }
            }
            assert!(found, "{plan}");
        }
    }

    #[pg_test]
    fn non_vector_topk_keeps_segment_collection_lazy() {
        let (index_rel, _) = segmented_index_fixture("lazy_sorted_segments", 3, false);
        let query = SearchQueryInput::Boolean {
            must: vec![],
            should: vec![term_query("title", "silver"), term_query("title", "quiet")],
            must_not: vec![],
            minimum_should_match: None,
        };
        let field_order = OrderByInfo {
            feature: OrderByFeature::Field {
                name: FieldName::from("id"),
                rti: 0,
            },
            direction: SortDirection::AscNullsLast,
        };
        let score_order = OrderByInfo {
            feature: OrderByFeature::Score { rti: 0 },
            direction: SortDirection::DescNullsLast,
        };
        for order in [
            vec![field_order.clone()],
            vec![score_order.clone()],
            vec![score_order, field_order],
        ] {
            let trace = io_stats::Trace::default();
            let reader = SearchIndexReader::open_with_context(
                &index_rel,
                Arc::new(query.clone()),
                true,
                MvccSatisfies::Snapshot,
                None,
                None,
                false,
                Some(trace.clone()),
            )
            .unwrap();
            let ids = reader.segment_ids();
            assert_eq!(ids.len(), 3);
            let segments = ids.iter().copied().enumerate().map(|(i, id)| {
                if i > 0 {
                    assert!(
                        blocks_fetched(&trace, ids[i - 1]) > 0,
                        "collection must finish before claiming the next segment: {order:?}"
                    );
                }
                id
            });
            let top = reader.search_top_k_in_segments(
                segments,
                &order,
                50,
                0,
                None,
                None,
                &VectorRouting::Local,
            );
            assert_eq!(top.results.len(), 30);
        }
    }

    #[pg_test(error = "canceling statement due to user request")]
    fn global_vector_topk_checks_for_interrupts() {
        Spi::run(
            "CREATE TABLE cancel_vectors (id bigint PRIMARY KEY, embedding pdb.vector(3));
             CREATE INDEX cancel_vectors_idx ON cancel_vectors
             USING paradedb (id, embedding pdb.vector_l2_ops)
             WITH (background_layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO cancel_vectors SELECT g, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(1,10) g;
             INSERT INTO cancel_vectors SELECT g, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(11,20) g;
             RESET paradedb.global_mutable_segment_rows;",
        )
        .unwrap();
        let index_rel = open_index("cancel_vectors_idx");
        let mut reader = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        reader.vector_filter_strategy = Some(VectorFilterStrategy::Pre {
            uses_fast_fields: false,
        });
        let ids = reader.segment_ids();
        assert_eq!(ids.len(), 2);
        let order = [OrderByInfo {
            feature: OrderByFeature::VectorDistance {
                name: FieldName::from("embedding"),
                rti: 0,
                query_vector: crate::api::QueryVector::Resolved(vec![1.0, 0.0, 0.0]),
                metric: crate::vector::metric::VectorMetric::L2,
                distinct_by: None,
            },
            direction: SortDirection::AscNullsLast,
        }];
        let segments = ids.into_iter().inspect(|_| unsafe {
            pg_sys::QueryCancelPending = 1;
            pg_sys::InterruptPending = 1;
        });
        reader.search_top_k_in_segments(segments, &order, 10, 0, None, None, &VectorRouting::Local);
        panic!("global vector collection ignored cancellation");
    }

    #[pg_test]
    fn vector_topk_with_aggregation_and_visibility() {
        use crate::api::QueryVector;
        use crate::vector::metric::VectorMetric;
        use tantivy::aggregation::{AggContextParams, AggregationLimitsGuard};
        Spi::run(
            "CREATE TABLE vector_window (id bigint PRIMARY KEY, embedding pdb.vector(3));
             INSERT INTO vector_window SELECT g, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(1,20) g;
             CREATE INDEX vector_window_idx ON vector_window USING paradedb (id, embedding pdb.vector_l2_ops)
             WITH (background_layer_sizes = '0');
             DELETE FROM vector_window WHERE id = 1;"
        ).unwrap();
        unsafe { pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot()) };
        let index_rel = open_index("vector_window_idx");
        let heap = PgSearchRelation::open(
            Spi::get_one::<pg_sys::Oid>("SELECT 'vector_window'::regclass::oid")
                .unwrap()
                .unwrap(),
        );
        let mut reader = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        reader.vector_filter_strategy = Some(VectorFilterStrategy::Pre {
            uses_fast_fields: false,
        });
        let order = vec![OrderByInfo {
            feature: OrderByFeature::VectorDistance {
                name: FieldName::from("embedding"),
                rti: 0,
                query_vector: QueryVector::Resolved(vec![0.0, 1.0, 0.0]),
                metric: VectorMetric::L2,
                distinct_by: None,
            },
            direction: SortDirection::AscNullsLast,
        }];
        for visible in [false, true] {
            let request: tantivy::aggregation::agg_req::Aggregations =
                serde_json::from_value(serde_json::json!({"total":{"value_count":{"field":"id"}}}))
                    .unwrap();
            let aggregation_collector = DistributedAggregationCollector::from_aggs(
                request.clone(),
                AggContextParams::new(
                    Default::default(),
                    reader.searcher().index().tokenizers().clone(),
                ),
            );
            let vischeck = visible.then(|| {
                let mut check = VisibilityChecker::with_rel_and_snap(&heap, unsafe {
                    pg_sys::GetActiveSnapshot()
                });
                check.set_ffhelper(Arc::new(FFHelper::for_ctid(&reader)));
                check
            });
            let top = reader.search_top_k_in_segments(
                reader.segment_ids().into_iter(),
                &order,
                3,
                0,
                Some(TopKAuxiliaryCollector {
                    aggregation_collector,
                    vischeck,
                }),
                None,
                &VectorRouting::Local,
            );
            let ids = top
                .results
                .iter()
                .map(|(_, doc)| {
                    reader
                        .searcher()
                        .segment_reader(doc.segment_ord)
                        .fast_fields()
                        .i64("id")
                        .unwrap()
                        .first(doc.doc_id)
                        .unwrap()
                })
                .collect::<Vec<_>>();
            assert_eq!(
                ids,
                if visible {
                    vec![2, 3, 4]
                } else {
                    vec![1, 2, 3]
                }
            );
            let results = top
                .aggregation_results
                .unwrap()
                .into_final_result(request, AggregationLimitsGuard::default())
                .unwrap();
            let results = serde_json::to_value(results).unwrap();
            assert_eq!(
                results["total"]["value"].as_f64().unwrap(),
                if visible { 19.0 } else { 20.0 }
            );
        }
        unsafe { pg_sys::PopActiveSnapshot() };
    }

    #[pg_test]
    fn vector_topk_reports_only_collected_candidates() {
        use crate::api::QueryVector;
        use crate::vector::metric::VectorMetric;
        Spi::run(
            "CREATE TABLE candidate_vectors (id bigint PRIMARY KEY, embedding pdb.vector(3));
             SET paradedb.vector_allow_scalar_partition = on;
             CREATE INDEX candidate_vectors_idx ON candidate_vectors
             USING paradedb (id, embedding pdb.vector_l2_ops)
             WITH (partition_by = 'id', target_segment_count = 8, background_layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO candidate_vectors SELECT g, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(1,10) g;
             INSERT INTO candidate_vectors SELECT g, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(11,20) g;
             RESET paradedb.global_mutable_segment_rows;",
        ).unwrap();
        let index_rel = open_index("candidate_vectors_idx");
        let base = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        assert_eq!(base.segment_ids().len(), 2);
        let pre = VectorFilterStrategy::Pre {
            uses_fast_fields: true,
        };
        let post = VectorFilterStrategy::Post {
            stage: PostFilterStage::BeforeQuantizedScoring,
            estimated_selectivity: 0.5,
        };
        let late = VectorFilterStrategy::Post {
            stage: PostFilterStage::AfterQuantizedScoring,
            estimated_selectivity: 0.5,
        };
        for (lo, hi, expected_rows, expected_segments) in [
            (1, 10, 10, 1),
            (11, 20, 10, 1),
            (1, 20, 20, 2),
            (99, 100, 0, 0),
        ] {
            for reverse in [false, true] {
                for (tie_break, individual_segments, strategy) in [
                    (false, false, pre),
                    (true, false, pre),
                    (false, true, pre),
                    (true, true, pre),
                    (false, false, post),
                    (true, false, post),
                    (false, true, post),
                    (true, true, post),
                    (false, false, late),
                    (true, false, late),
                    (false, true, late),
                    (true, true, late),
                ] {
                    let trace = io_stats::Trace::default();
                    let mut reader = SearchIndexReader::open_with_context(
                        &index_rel,
                        Arc::new(range_query("id", lo, hi)),
                        false,
                        MvccSatisfies::Snapshot,
                        None,
                        None,
                        false,
                        Some(trace.clone()),
                    )
                    .unwrap();
                    reader.vector_filter_strategy = Some(strategy);
                    let mut ids = reader.segment_ids();
                    if reverse {
                        ids.reverse();
                    }
                    let mut order = vec![OrderByInfo {
                        feature: OrderByFeature::VectorDistance {
                            name: FieldName::from("embedding"),
                            rti: 0,
                            query_vector: QueryVector::Resolved(vec![1.0, 0.0, 0.0]),
                            metric: VectorMetric::L2,
                            distinct_by: None,
                        },
                        direction: SortDirection::AscNullsLast,
                    }];
                    if tie_break {
                        order.push(OrderByInfo {
                            feature: OrderByFeature::Field {
                                name: FieldName::from("id"),
                                rti: 0,
                            },
                            direction: SortDirection::AscNullsLast,
                        });
                    }
                    let routing = if individual_segments {
                        let results = reader.vector_routing_plan(
                            &FieldName::from("embedding"),
                            &[1.0, 0.0, 0.0],
                            reader.estimate_vector_match_fraction(),
                            reader.vector_search_budget(&FieldName::from("embedding")),
                        );
                        let bytes = serde_cbor::to_vec(&results).unwrap();
                        let results =
                            serde_cbor::from_slice::<VectorRoutingResults>(&bytes).unwrap();
                        let shared = if reverse {
                            SharedVectorRouting {
                                budget: results.budget,
                                results: OnceLock::new(),
                                work: OnceLock::new(),
                                shared: None,
                            }
                        } else {
                            SharedVectorRouting::from(results)
                        };
                        VectorRouting::Shared(Arc::new(shared), Default::default())
                    } else {
                        VectorRouting::Local
                    };
                    let checked_out = std::cell::Cell::new(0);
                    let first_id = ids[0];
                    let ids = ids.into_iter().inspect(|_| {
                        if individual_segments && expected_segments == 2 && checked_out.get() == 1 {
                            assert!(
                                blocks_fetched(&trace, first_id) > 0,
                                "collection must finish before claiming another segment"
                            );
                        }
                        checked_out.set(checked_out.get() + 1);
                    });
                    let top =
                        reader.search_top_k_in_segments(ids, &order, 50, 0, None, None, &routing);
                    let docs = top
                        .results
                        .into_iter()
                        .map(|(_, doc)| doc)
                        .collect::<Vec<_>>();
                    assert_eq!(docs.len(), expected_rows);
                    for doc in &docs {
                        let id = reader
                            .searcher()
                            .segment_reader(doc.segment_ord)
                            .fast_fields()
                            .i64("id")
                            .unwrap()
                            .first(doc.doc_id)
                            .unwrap();
                        assert!((lo..=hi).contains(&id), "excluded segment returned id {id}");
                    }
                    let segment_info = top.vector_stats.segment_info();
                    assert_eq!(segment_info.len(), expected_segments);
                    let returned_segments = docs
                        .iter()
                        .map(|doc| {
                            reader
                                .searcher()
                                .segment_reader(doc.segment_ord)
                                .segment_id()
                        })
                        .collect::<HashSet<_>>();
                    assert_eq!(
                        segment_info.keys().copied().collect::<HashSet<_>>(),
                        returned_segments,
                        "statistics must name the actual returned segments, regardless of input order"
                    );
                }
            }
        }
    }

    #[pg_test]
    fn vector_topk_retry_replays_a_spent_shared_budget() {
        use crate::api::QueryVector;
        use crate::vector::metric::VectorMetric;
        use tantivy::vector::SharedVectorWork;
        Spi::run(
            "SET paradedb.vector_clustering_threshold = 1;
             SET paradedb.global_mutable_segment_rows = 0;
             SET paradedb.vector_cluster_max_probe = 1;
             CREATE TABLE retry_vectors (id bigint PRIMARY KEY, embedding pdb.vector(3));
             SET paradedb.vector_allow_scalar_partition = on;
             CREATE INDEX retry_vectors_idx ON retry_vectors
             USING paradedb (id, embedding pdb.vector_l2_ops)
             WITH (partition_by = 'id', target_segment_count = 1, background_layer_sizes = '0');
             INSERT INTO retry_vectors SELECT g, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(1,10) g;
             INSERT INTO retry_vectors SELECT g, ARRAY[g::real,1,0]::pdb.vector FROM generate_series(11,20) g;
             REINDEX INDEX retry_vectors_idx;",
        ).unwrap();
        let index_rel = open_index("retry_vectors_idx");
        let mut reader = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        reader.vector_filter_strategy = Some(VectorFilterStrategy::Pre {
            uses_fast_fields: false,
        });
        let field = FieldName::from("embedding");
        let query = vec![1.0, 0.0, 0.0];
        let plan = Arc::new(SharedVectorRouting::from(reader.vector_routing_plan(
            &field,
            &query,
            1.0,
            reader.vector_search_budget(&field),
        )));
        let spent = Arc::new(tantivy::vector::AtomicVectorWork::default());
        let routing = VectorRouting::Shared(Arc::clone(&plan), Arc::clone(&spent));
        let order = [OrderByInfo {
            feature: OrderByFeature::VectorDistance {
                name: field,
                rti: 0,
                query_vector: QueryVector::Resolved(query),
                metric: VectorMetric::L2,
                distinct_by: None,
            },
            direction: SortDirection::AscNullsLast,
        }];
        let search = |limit, offset, routing: &VectorRouting| {
            reader
                .search_top_k_in_segments(
                    reader.segment_ids().into_iter(),
                    &order,
                    limit,
                    offset,
                    None,
                    None,
                    routing,
                )
                .results
                .into_iter()
                .map(|(_, doc)| doc)
                .collect::<Vec<_>>()
        };
        let expected = search(10, 0, &VectorRouting::Local);
        assert_eq!(expected.len(), 10);
        let mut actual = search(5, 0, &routing);
        assert_eq!(actual.len(), 5);
        assert!(spent.charged() > 0.0);
        // A peer can finish its last cluster after the shared ceiling is reached.
        plan.work().charge_at(0, 1.0);
        let charged = plan.work().charged();
        actual.extend(search(5, 5, &routing));
        assert_eq!(actual, expected);
        assert_eq!(plan.work().charged(), charged);
    }

    #[pg_test]
    fn pruning_requires_a_query_predicate_on_a_field_with_statistics() {
        use crate::index::segment_pruning::EMPIRICAL_READS;
        use std::sync::atomic::Ordering::Relaxed;

        let boolean = |must, should, must_not| SearchQueryInput::Boolean {
            must,
            should,
            must_not,
            minimum_should_match: None,
        };
        let id = range_query("id", 1, 10);
        let bucket = range_query("bucket", 2, 2);
        let mut queries = vec![
            (SearchQueryInput::All, 20, false),
            (bucket.clone(), 10, true),
            (boolean(vec![], vec![bucket.clone()], vec![]), 10, true),
            (
                boolean(vec![SearchQueryInput::All], vec![], vec![bucket.clone()]),
                10,
                true,
            ),
            (id.clone(), 10, true),
            (
                boolean(vec![id.clone(), bucket.clone()], vec![], vec![]),
                0,
                true,
            ),
            // The unrelated OR branch must remain in the proof: it matches the second segment.
            (
                boolean(vec![], vec![id.clone(), bucket.clone()], vec![]),
                20,
                true,
            ),
            // An unprunable OR branch forces every segment to remain a candidate, so statistics
            // cannot exclude any segment and must not be opened.
            (
                boolean(vec![], vec![id.clone(), SearchQueryInput::All], vec![]),
                20,
                false,
            ),
            // Positive Exists cannot exclude a segment from .stats (nullable only indicates that
            // at least one row is NULL), whereas negated Exists (IS NULL) can exclude non-null
            // segments.
            (
                SearchQueryInput::FieldedQuery {
                    field: FieldName::from("id"),
                    query: pdb::Query::Exists,
                },
                20,
                false,
            ),
            (
                boolean(
                    vec![SearchQueryInput::All],
                    vec![],
                    vec![SearchQueryInput::FieldedQuery {
                        field: FieldName::from("id"),
                        query: pdb::Query::Exists,
                    }],
                ),
                0,
                true,
            ),
            (
                boolean(vec![SearchQueryInput::All], vec![], vec![id.clone()]),
                10,
                true,
            ),
            (
                SearchQueryInput::Boost {
                    query: Box::new(id.clone()),
                    factor: 2.0,
                },
                10,
                true,
            ),
            (
                SearchQueryInput::TermSet {
                    termset: Arc::new(std::collections::BTreeMap::from([(
                        FieldName::from("id"),
                        vec![PdbOwnedValue::I64(1)],
                    )])),
                },
                1,
                true,
            ),
            // A disjunction keeps its strongest child.
            (
                SearchQueryInput::DisjunctionMax {
                    disjuncts: vec![range_query("id", 100, 200), range_query("id", 1, 20)],
                    tie_breaker: None,
                },
                20,
                true,
            ),
            (
                SearchQueryInput::DisjunctionMax {
                    disjuncts: vec![range_query("id", 100, 200), range_query("id", 100, 200)],
                    tie_breaker: None,
                },
                0,
                true,
            ),
            // A negative `minimum_should_match` compiles to `usize::MAX`, which exceeds the
            // single `should` clause so Tantivy rewrites the negated branch to an empty weight
            // (leaving `id` unexcluded). Pruning must stay sound under NOT.
            (
                boolean(
                    vec![id.clone()],
                    vec![],
                    vec![SearchQueryInput::Boolean {
                        must: vec![],
                        should: vec![SearchQueryInput::All],
                        must_not: vec![],
                        minimum_should_match: Some(-1),
                    }],
                ),
                10,
                true,
            ),
        ];
        // Naming a field with statistics in a match-all clause cannot make its statistics useful.
        // Exercise both score adjustments, including nesting, without changing query scores.
        for query in [
            pdb::Query::All,
            pdb::Query::Term {
                value: 11_i64.into(),
            },
        ] {
            let relevant = !matches!(query, pdb::Query::All);
            let boosted = pdb::Query::ScoreAdjusted {
                query: Box::new(query.clone()),
                score: Some(pdb::ScoreAdjustStyle::Boost(2.0)),
            };
            let constant = pdb::Query::ScoreAdjusted {
                query: Box::new(query.clone()),
                score: Some(pdb::ScoreAdjustStyle::Const(3.0)),
            };
            let nested = pdb::Query::ScoreAdjusted {
                query: Box::new(boosted.clone()),
                score: Some(pdb::ScoreAdjustStyle::Const(4.0)),
            };
            for query in [query, boosted, constant, nested] {
                queries.push((
                    boolean(
                        vec![SearchQueryInput::FieldedQuery {
                            field: FieldName::from("id"),
                            query,
                        }],
                        vec![],
                        vec![],
                    ),
                    if relevant { 1 } else { 20 },
                    relevant,
                ));
            }
        }
        for partitioned in [false, true] {
            let name = if partitioned {
                "pruning_relevance_partitioned"
            } else {
                "pruning_relevance_unpartitioned"
            };
            let options = if partitioned {
                "partition_by = 'id', background_layer_sizes = '0'"
            } else {
                "background_layer_sizes = '0'"
            };
            Spi::run(&format!(
                "CREATE TABLE {name} (id bigint PRIMARY KEY, bucket bigint NOT NULL);
                 CREATE INDEX {name}_idx ON {name} USING paradedb (id, bucket) WITH ({options});
                 SET paradedb.global_mutable_segment_rows = 0;
                 INSERT INTO {name} SELECT g, 1 FROM generate_series(1, 10) g;
                 INSERT INTO {name} SELECT g, 2 FROM generate_series(11, 20) g;
                 RESET paradedb.global_mutable_segment_rows;"
            ))
            .unwrap();
            let index_rel = open_index(&format!("{name}_idx"));
            // Both indexes contain usable statistics. Skipping them must be the relevance gate,
            // not a fixture without persisted components or empirical entries.
            let probe = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
            assert_eq!(probe.segment_ids().len(), 2);
            for name in ["id", "bucket"] {
                let field = probe.schema().search_field(name).unwrap();
                for ordinal in 0..2 {
                    assert!(
                        probe
                            .segment_stats_snapshot()
                            .empirical(ordinal, &field)
                            .is_some()
                    );
                }
            }
            for (query, expected, relevant) in &queries {
                for scoring in [false, true] {
                    STATS_OPENS.store(0, Relaxed);
                    EMPIRICAL_READS.store(0, Relaxed);
                    let reader = open_snapshot_reader(&index_rel, query.clone(), scoring);
                    assert_eq!(
                        STATS_OPENS.load(Relaxed),
                        0,
                        "eligibility must not read statistics"
                    );
                    let estimate = reader.segment_pruning_estimate();
                    assert_pruning_matches_tantivy(&reader, *expected);
                    let top = reader.search_top_k_unordered_in_segments(
                        reader.segment_ids().into_iter(),
                        30,
                        0,
                    );
                    assert_eq!(top.results.len(), *expected);
                    if *relevant {
                        assert_eq!(STATS_OPENS.load(Relaxed), 2);
                        assert!(EMPIRICAL_READS.load(Relaxed) > 0);
                    } else {
                        assert_eq!(estimate.candidate_segments, 2);
                        assert_eq!(STATS_OPENS.load(Relaxed), 0, "{query:?}");
                        assert_eq!(EMPIRICAL_READS.load(Relaxed), 0, "{query:?}");
                    }
                }
            }
        }
    }

    #[pg_test]
    fn unreadable_stats_abort_query() {
        let (index_rel, _heap) = segmented_index_fixture("unreadable_stats_test", 2, false);
        let probe = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        let id = probe.schema().search_field("id").unwrap();
        // No fixture row has an id in this range, so readable statistics rule every segment out.
        let range = RangePartitioning {
            partition_by: FieldName::from("id"),
            split_points: vec![PdbOwnedValue::I64(100), PdbOwnedValue::I64(201)],
        }
        .partition_range(1)
        .unwrap();
        let snapshot = probe.segment_stats_snapshot();
        let segment_ids = probe.segment_ids();
        assert_eq!(segment_ids.len(), 2);
        assert_eq!(
            snapshot
                .segments_intersecting_partition(&id, &range)
                .count(),
            0,
            "readable statistics must reject all segments before failure injection"
        );
        let segment = segment_ids[0];
        for operation in [
            InjectedStatsFailure::Open,
            InjectedStatsFailure::Empirical,
            InjectedStatsFailure::Logical,
        ] {
            let failure = inject_stats_failure(segment, operation);
            let reader = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
            let snapshot = reader.segment_stats_snapshot();
            let expected_message = match operation {
                InjectedStatsFailure::Open => format!(
                    "could not open segment statistics for {segment:?}: injected Open statistics failure"
                ),
                InjectedStatsFailure::Empirical => format!(
                    "could not read empirical statistics for field {:?} in segment {segment:?}: injected Empirical statistics failure",
                    id.field()
                ),
                InjectedStatsFailure::Logical => format!(
                    "could not read logical statistics for field {:?} in segment {segment:?}: injected Logical statistics failure",
                    id.field()
                ),
                InjectedStatsFailure::Missing => unreachable!(),
            };
            // Both consumers of the snapshot raise the same error: partition routing reads every
            // entry, the reader's own candidate decision reads only the empirical one.
            let pruning_reader =
                open_snapshot_reader(&index_rel, range_query("id", 100, 200), false);
            let routing = || {
                snapshot
                    .segments_intersecting_partition(&id, &range)
                    .count();
            };
            let deciding = || {
                pruning_reader.segment_pruning_estimate();
            };
            let mut probes: Vec<&dyn Fn()> = vec![&routing];
            if operation != InjectedStatsFailure::Logical {
                probes.push(&deciding);
            }
            for (attempt, probe) in (1..).zip(probes) {
                let error = pgrx::PgTryBuilder::new(std::panic::AssertUnwindSafe(|| {
                    probe();
                    None
                }))
                .catch_others(|caught| match caught {
                    pgrx::pg_sys::panic::CaughtError::ErrorReport(report) => {
                        Some(report.message().to_string())
                    }
                    other => other.rethrow(),
                })
                .execute();
                assert_eq!(
                    error.as_deref(),
                    Some(expected_message.as_str()),
                    "an unreadable component must raise the specific query error: {operation:?}"
                );
                assert_eq!(
                    failure.hits(),
                    attempt,
                    "each probe must reach the real operation's injected error"
                );
            }
            drop(failure);
            assert_eq!(
                snapshot
                    .segments_intersecting_partition(&id, &range)
                    .count(),
                0,
                "a failed read must not cache absence or make the segment permanently eligible"
            );
        }
    }

    #[pg_test]
    fn missing_stats_fall_back_to_fast_field_headers() {
        Spi::run(
            "CREATE TABLE missing_stats_fast_fallback (
                 id bigint PRIMARY KEY,
                 active boolean NOT NULL,
                 created_at timestamp NOT NULL,
                 tag text NOT NULL,
                 nullable_num bigint
             );
             CREATE INDEX missing_stats_fast_fallback_idx ON missing_stats_fast_fallback
             USING paradedb (id, active, created_at, (tag::pdb.literal), nullable_num)
             WITH (background_layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO missing_stats_fast_fallback
             SELECT g, false, TIMESTAMP '2024-01-01 00:00:00' + (g || ' days')::interval, 'alpha',
                    CASE WHEN g = 1 THEN NULL ELSE 1 END
             FROM generate_series(1, 10) g;
             INSERT INTO missing_stats_fast_fallback
             SELECT g, true, TIMESTAMP '2025-01-01 00:00:00' + (g || ' days')::interval, 'beta', 1
             FROM generate_series(11, 20) g;
             RESET paradedb.global_mutable_segment_rows;",
        )
        .unwrap();
        let index_rel = open_index("missing_stats_fast_fallback_idx");
        let probe = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        let segment_ids = probe.segment_ids();
        assert_eq!(segment_ids.len(), 2);

        let guards: Vec<_> = segment_ids
            .iter()
            .map(|&segment| inject_stats_failure(segment, InjectedStatsFailure::Missing))
            .collect();

        let bool_query = SearchQueryInput::FieldedQuery {
            field: FieldName::from("active"),
            query: pdb::Query::Term {
                value: PdbOwnedValue::Bool(true),
            },
        };
        let date_range_2024 = SearchQueryInput::FieldedQuery {
            field: FieldName::from("created_at"),
            query: pdb::Query::Range {
                lower_bound: Bound::Included(PdbOwnedValue::Str("2024-01-01T00:00:00Z".into())),
                upper_bound: Bound::Included(PdbOwnedValue::Str("2024-12-31T23:59:59Z".into())),
            },
        };
        let date_range_empty = SearchQueryInput::FieldedQuery {
            field: FieldName::from("created_at"),
            query: pdb::Query::Range {
                lower_bound: Bound::Included(PdbOwnedValue::Str("2026-01-01T00:00:00Z".into())),
                upper_bound: Bound::Included(PdbOwnedValue::Str("2026-12-31T23:59:59Z".into())),
            },
        };
        let not_nullable_range = SearchQueryInput::Boolean {
            must: vec![SearchQueryInput::All],
            should: vec![],
            must_not: vec![range_query("nullable_num", 1, 1)],
            minimum_should_match: None,
        };
        let not_nullable_term = SearchQueryInput::Boolean {
            must: vec![SearchQueryInput::All],
            should: vec![],
            must_not: vec![SearchQueryInput::FieldedQuery {
                field: FieldName::from("nullable_num"),
                query: pdb::Query::Term {
                    value: PdbOwnedValue::I64(1),
                },
            }],
            minimum_should_match: None,
        };
        let not_nullable_exists = SearchQueryInput::Boolean {
            must: vec![SearchQueryInput::All],
            should: vec![],
            must_not: vec![SearchQueryInput::FieldedQuery {
                field: FieldName::from("nullable_num"),
                query: pdb::Query::Exists,
            }],
            minimum_should_match: None,
        };

        for (query, expected_candidates, expected_docs) in [
            (range_query("id", 1, 10), 1, 10),
            (range_query("id", 11, 20), 1, 10),
            (range_query("id", 1, 20), 2, 20),
            (range_query("id", 100, 200), 0, 0),
            (bool_query, 1, 10),
            (date_range_2024, 1, 10),
            (date_range_empty, 0, 0),
            // Segment 1 has min=1, max=1, nullable=false so `must_not` prunes it; segment 0 has
            // min=1, max=1, nullable=true so it stays a candidate and yields the 1 NULL row.
            (not_nullable_range, 1, 1),
            (not_nullable_term, 1, 1),
            (not_nullable_exists, 1, 1),
            // Dictionary-backed (`Str`) columns are not read from `.fast`, so all segments stay
            // candidates when `.stats` is absent.
            (term_query("tag", "alpha"), 2, 10),
        ] {
            for scoring in [false, true] {
                let reader = open_snapshot_reader(&index_rel, query.clone(), scoring);
                let estimate = reader.segment_pruning_estimate();
                assert_eq!(
                    estimate.candidate_segments, expected_candidates,
                    "{query:?}"
                );
                assert_eq!(
                    estimate.pruned_segments,
                    2 - expected_candidates,
                    "{query:?}"
                );
                assert_pruning_matches_tantivy(&reader, expected_docs);
            }
        }

        for guard in &guards {
            assert!(
                guard.hits() > 0,
                "every segment must have hidden its .stats component and used the .fast fallback"
            );
        }

        Spi::run("SET paradedb.enable_segment_pruning = off;").unwrap();
        STATS_OPENS.store(0, std::sync::atomic::Ordering::Relaxed);
        let disabled = open_snapshot_reader(&index_rel, range_query("id", 100, 200), false);
        let estimate = disabled.segment_pruning_estimate();
        assert_eq!(estimate.candidate_segments, 2);
        assert_eq!(estimate.pruned_segments, 0);
        assert_eq!(
            STATS_OPENS.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "disabling paradedb.enable_segment_pruning must skip statistics opens"
        );
        assert_pruning_matches_tantivy(&disabled, 0);
        Spi::run("RESET paradedb.enable_segment_pruning;").unwrap();
    }

    /// Missing statistics retain mutable segments without materializing their in-memory index.
    #[pg_test]
    fn mutable_segments_remain_eligible_without_statistics() {
        let (index_rel, _heap) = segmented_index_fixture("mutable_stats_test", 1, true);
        let directory = MvccSatisfies::Snapshot.directory(&index_rel);
        let index = crate::index::open_index(directory.clone()).unwrap();
        let mutable = index
            .searchable_segments()
            .unwrap()
            .into_iter()
            .find(|segment| directory.is_mutable(&segment.id()))
            .expect("fixture must include a mutable segment");
        let mutable_id = mutable.id();
        assert_eq!(
            directory.mutable_segment_materialized(&mutable_id),
            Some(false)
        );
        assert!(SegmentStats::of_segment(&mutable).unwrap().is_none());
        assert_eq!(
            directory.mutable_segment_materialized(&mutable_id),
            Some(false),
            "probing .stats must not build the in-memory index"
        );
        // A component the segment does have must still materialize it.
        mutable.open_read(SegmentComponent::Terms).unwrap();
        assert_eq!(
            directory.mutable_segment_materialized(&mutable_id),
            Some(true)
        );

        let cache_state = || {
            mutable_cache::load_cache().map(|cache| {
                let _guard = cache.lock.acquire_exclusive();
                unsafe { cache.slots() }
                    .iter()
                    .filter(|slot| slot.key.index_oid == index_rel.oid())
                    .map(|slot| {
                        (
                            slot.key,
                            slot.active_readers.load(AtomicOrdering::Acquire),
                            slot.usage_count.load(AtomicOrdering::Relaxed),
                        )
                    })
                    .collect::<Vec<_>>()
            })
        };
        let before = cache_state();
        Spi::run("EXPLAIN SELECT id FROM mutable_stats_test WHERE title ||| 'silver'").unwrap();
        assert_eq!(
            cache_state(),
            before,
            "EXPLAIN must not pin or heat mutable slots"
        );
        let manifest = SearchIndexManifest::capture(&index_rel, MvccSatisfies::Snapshot).unwrap();
        assert_eq!(manifest.segment_view().len(), 2);
        assert_eq!(
            cache_state(),
            before,
            "manifest capture must not pin or heat slots"
        );
        assert_eq!(
            manifest
                .components()
                .directory
                .mutable_segment_materialized(&mutable_id),
            Some(false),
            "capturing a manifest must not open cached mutable contents"
        );

        let reader = open_snapshot_reader(&index_rel, SearchQueryInput::All, false);
        let _fast_fields = FFHelper::for_ctid(&reader);
        assert_eq!(
            cache_state(),
            before,
            "reading segment metadata must not pin or heat mutable slots"
        );
        assert_eq!(
            reader.directory.mutable_segment_materialized(&mutable_id),
            Some(false),
            "constructing a fast-field helper must not open cached mutable contents"
        );
        let field = reader.schema().search_field("id").unwrap();
        assert_eq!(reader.segment_ids().len(), 2);
        let snapshot = reader.segment_stats_snapshot();
        let ordinal = snapshot.segment_index(mutable_id).unwrap();
        assert!(snapshot.empirical(ordinal, &field).is_none());
        let range = RangePartitioning {
            partition_by: FieldName::from("id"),
            split_points: vec![PdbOwnedValue::I64(100), PdbOwnedValue::I64(201)],
        }
        .partition_range(1)
        .unwrap();
        for _ in 0..2 {
            assert_eq!(
                snapshot
                    .segments_intersecting_partition(&field, &range)
                    .collect::<Vec<_>>(),
                vec![mutable_id],
                "missing statistics retain the mutable segment while readable bounds prune the other"
            );
        }
        assert_eq!(reader.search().count(), 15);
        let impossible_query = range_query("id", 100, 200);
        let impossible = open_snapshot_reader(&index_rel, impossible_query.clone(), false);
        assert_eq!(impossible.segment_pruning_estimate().candidate_segments, 1);
        assert_eq!(
            impossible.estimate_docs(RowEstimate::Unknown).matching_docs,
            0
        );
        assert_eq!(
            impossible
                .build_query_tree_with_estimates(impossible_query)
                .unwrap()
                .estimated_docs,
            Some(0)
        );
        assert_eq!(
            impossible
                .directory
                .mutable_segment_materialized(&mutable_id),
            Some(false),
            "estimation must not materialize a mutable segment when persisted segments are pruned"
        );
        assert_pruning_matches_tantivy(&impossible, 0);
        // The immutable segment fits this range; the mutable one cannot prove coverage.
        use crate::index::stats::segments_for_partition;
        let partitioning = RangePartitioning {
            partition_by: FieldName::from("id"),
            split_points: vec![PdbOwnedValue::I64(11)],
        };
        let partition_segments = segments_for_partition(&reader, &partitioning, 0);
        assert!(!partition_segments.partially_included.is_empty());
        let bounds = range_query("id", 1, 10);
        let matching = open_snapshot_reader(&index_rel, bounds.clone(), false);
        assert_eq!(
            matching.estimate_docs(RowEstimate::Unknown).matching_docs,
            15
        );
        assert_eq!(
            matching
                .build_query_tree_with_estimates(bounds.clone())
                .unwrap()
                .estimated_docs,
            Some(15)
        );
        assert_eq!(
            matching.directory.mutable_segment_materialized(&mutable_id),
            Some(false),
            "estimation must scale persisted segments without materializing the mutable segment"
        );
        let results = reader.search_segments_with_range_filter(&partition_segments, &bounds);
        assert_eq!(results.count(), 10);
        assert_pruning_matches_tantivy(&reader.and_query_input(&bounds), 10);
    }

    #[pg_test]
    fn prepared_plan_reopens_the_execution_manifest_after_a_segment_merge() {
        use crate::index::writer::index::{Mergeable, SearchIndexMerger};

        let (index_rel, _heap) = segmented_index_fixture("merge_freshness_pruning_test", 4, false);
        // The regress suite covers new, updated and deleted rows under a generic plan; a merge is
        // the case where the planned segments no longer exist at all.
        Spi::run(
            "SET plan_cache_mode = force_generic_plan;
             PREPARE merge_freshness_query(bigint, bigint) AS
             SELECT count(*)
             FROM merge_freshness_pruning_test
             WHERE title @@@ 'quiet' AND id BETWEEN $1 AND $2;
             EXECUTE merge_freshness_query(11, 20);",
        )
        .unwrap();

        let mut merger =
            SearchIndexMerger::open(&index_rel, MvccSatisfies::Mergeable).expect("open merger");
        let mut segment_ids = merger
            .searchable_segment_ids()
            .expect("mergeable segments")
            .into_iter()
            .collect::<Vec<_>>();
        segment_ids.sort_unstable();
        assert_eq!(
            segment_ids.len(),
            4,
            "fixture must begin with four segments"
        );
        assert!(
            merger
                .merge_segments(&segment_ids)
                .expect("foreground merge"),
            "the test must replace the original segment generation"
        );
        unsafe { pgrx::pg_sys::CommandCounterIncrement() };

        assert_eq!(
            Spi::get_one::<i64>("EXECUTE merge_freshness_query(21, 30)")
                .unwrap()
                .unwrap(),
            10,
            "execution after the merge must resolve the new segment generation"
        );
        Spi::run("DEALLOCATE merge_freshness_query; RESET plan_cache_mode;").unwrap();
    }
}
