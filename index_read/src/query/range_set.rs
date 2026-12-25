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

//! A query for the documents whose value is in any range of a set, such as
//! `column <@ multirange`.
//!
//! One `RangeQuery` per range reads the column once per range. [`RangeSetQuery`] reads it once and
//! looks up each value in the sorted ranges.

use std::ops::{Bound, RangeInclusive};
use std::sync::Arc;

use tantivy::columnar::{
    Cardinality, Column, ColumnType, ColumnValueCache, ColumnValues, MonotonicallyMappableToU64,
};
use tantivy::query::{
    BoundsRange, CandidateHint, ConstScorer, EmptyScorer, EnableScoring, Explanation,
    FastFieldRangeWeight, Query, Scorer, UnpositionedScorer, Weight,
};
use tantivy::schema::FieldType;
use tantivy::{
    DateTime, DocId, DocSet, DocSetCost, DriveCost, Order, ProbeCost, Score, SeekDangerResult,
    SegmentReader, TERMINATED, TantivyError, Term,
};

use crate::postgres::datetime::PostgresDateTime;
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::types::is_datetime_type;
use crate::schema::{SearchField, SearchFieldType};

/// The first block after a seek is small, because the match can be near. Each later block is twice
/// as long, because a long scan is cheaper in long blocks.
const MIN_BLOCK_DOCS: u32 = 128;
const MAX_BLOCK_DOCS: u32 = 4096;

/// Sorted ranges that don't overlap or touch, in the `u64` order of a column.
#[derive(Clone, Debug, PartialEq)]
struct RangeSet(Arc<[RangeInclusive<u64>]>);

impl RangeSet {
    fn new(ranges: impl IntoIterator<Item = RangeInclusive<u64>>) -> Self {
        let mut ranges: Vec<_> = ranges.into_iter().filter(|r| !r.is_empty()).collect();
        ranges.sort_unstable_by_key(|range| *range.start());
        ranges.dedup_by(|next, merged| {
            let touches = *next.start() <= merged.end().saturating_add(1);
            if touches {
                *merged = *merged.start()..=*merged.end().max(next.end());
            }
            touches
        });
        Self(ranges.into())
    }

    fn clamp(&self, min: u64, max: u64) -> Self {
        let first = self.0.partition_point(|range| *range.end() < min);
        let end = self.0.partition_point(|range| *range.start() <= max);
        Self(
            self.0[first..end.max(first)]
                .iter()
                .map(|range| *range.start().max(&min)..=*range.end().min(&max))
                .collect(),
        )
    }

    fn range_at_or_after(&self, value: u64) -> Option<&RangeInclusive<u64>> {
        self.0
            .get(self.0.partition_point(|range| *range.end() < value))
    }

    fn contains(&self, value: u64) -> bool {
        self.range_at_or_after(value)
            .is_some_and(|range| *range.start() <= value)
    }

    /// The set of `!value` for each value in this set.
    fn complement_values(&self) -> Self {
        Self(
            self.0
                .iter()
                .rev()
                .map(|range| !range.end()..=!range.start())
                .collect(),
        )
    }

    /// Assumes that the values of the column are uniform in `[min, max]`.
    fn uniform_matches(&self, num_docs: u32, min: u64, max: u64) -> u32 {
        let width = |start: u64, end: u64| (end - start) as f64 + 1.0;
        let covered: f64 = self.0.iter().map(|r| width(*r.start(), *r.end())).sum();
        (f64::from(num_docs) * covered / width(min, max)).ceil() as u32
    }
}

/// Matches the documents whose value in a columnar integer or date field is in a [`RangeSet`].
#[derive(Clone, Debug)]
pub(super) struct RangeSetQuery {
    pub(super) field: SearchField,
    ranges: RangeSet,
}

impl RangeSetQuery {
    pub(super) fn new(
        field: SearchField,
        ranges: impl IntoIterator<Item = (Bound<Term>, Bound<Term>)>,
    ) -> Self {
        let ranges = ranges
            .into_iter()
            .filter_map(|(lower, upper)| {
                let start = match lower {
                    Bound::Included(term) => term_to_u64(&term),
                    Bound::Excluded(term) => term_to_u64(&term).checked_add(1)?,
                    Bound::Unbounded => u64::MIN,
                };
                let end = match upper {
                    Bound::Included(term) => term_to_u64(&term),
                    Bound::Excluded(term) => term_to_u64(&term).checked_sub(1)?,
                    Bound::Unbounded => u64::MAX,
                };
                Some(start..=end)
            })
            .collect::<Vec<_>>();
        Self {
            field,
            ranges: RangeSet::new(ranges),
        }
    }

    /// The ranges as values that compare with the column statistics.
    pub(super) fn value_bounds(&self) -> Vec<(Bound<PdbOwnedValue>, Bound<PdbOwnedValue>)> {
        let to_date = |date: Result<PostgresDateTime, _>| date.ok().map(PdbOwnedValue::Date);
        let to_value = |value| match self.field.field_type() {
            SearchFieldType::Date(_) => to_date(DateTime::from_u64(value).try_into()),
            SearchFieldType::I64(oid) if is_datetime_type(oid) => {
                to_date(PostgresDateTime::try_from_raw(i64::from_u64(value)))
            }
            _ => Some(PdbOwnedValue::I64(i64::from_u64(value))),
        };
        let to_bound = |value| match value {
            u64::MIN | u64::MAX => Bound::Unbounded,
            _ => to_value(value).map_or(Bound::Unbounded, Bound::Included),
        };
        self.ranges
            .0
            .iter()
            .map(|range| (to_bound(*range.start()), to_bound(*range.end())))
            .collect()
    }
}

fn term_to_u64(term: &Term) -> u64 {
    let value = term.value();
    value
        .as_i64()
        .map(MonotonicallyMappableToU64::to_u64)
        .or_else(|| value.as_date().map(MonotonicallyMappableToU64::to_u64))
        .expect("a range set term should be an integer or a date")
}

impl Query for RangeSetQuery {
    fn weight(&self, _enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(RangeSetWeight {
            field: self.field.field(),
            ranges: self.ranges.clone(),
        }))
    }
}

struct RangeSetWeight {
    field: tantivy::schema::Field,
    ranges: RangeSet,
}

impl RangeSetWeight {
    fn single_range(
        &self,
        reader: &SegmentReader,
        range: &RangeInclusive<u64>,
    ) -> FastFieldRangeWeight {
        let is_date = matches!(
            reader.schema().get_field_entry(self.field).field_type(),
            FieldType::Date(_)
        );
        let term = |value: u64| {
            Bound::Included(if is_date {
                Term::from_field_date(self.field, DateTime::from_u64(value))
            } else {
                Term::from_field_i64(self.field, i64::from_u64(value))
            })
        };
        FastFieldRangeWeight::new(BoundsRange::new(term(*range.start()), term(*range.end())))
    }
}

impl Weight for RangeSetWeight {
    fn uses_fast_fields(&self) -> bool {
        true
    }

    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        self.scorer_for_candidates_unpositioned(
            reader,
            boost,
            CandidateHint::Estimated(reader.max_doc()),
        )
        .map(UnpositionedScorer::into_positioned)
    }

    fn scorer_for_candidates_unpositioned(
        &self,
        reader: &SegmentReader,
        boost: Score,
        candidate_hint: CandidateHint,
    ) -> tantivy::Result<UnpositionedScorer> {
        let empty = || UnpositionedScorer::from_positioned(Box::new(EmptyScorer));
        let field_name = reader.schema().get_field_name(self.field);
        let Some((column, _)) = reader
            .fast_fields()
            .u64_lenient_for_type(Some(&[ColumnType::I64, ColumnType::DateTime]), field_name)?
        else {
            return Ok(empty());
        };
        if column.values.num_vals() == 0 {
            return Ok(empty());
        }

        let ranges = self.ranges.clamp(column.min_value(), column.max_value());
        match ranges.0.as_ref() {
            [] => return Ok(empty()),
            [range] => {
                return self
                    .single_range(reader, range)
                    .scorer_for_candidates_unpositioned(reader, boost, candidate_hint);
            }
            _ => {}
        }

        let order = reader
            .index()
            .settings()
            .sort_by_field
            .as_ref()
            .filter(|sort_by| sort_by.field == field_name)
            .map(|sort_by| sort_by.order);
        let scorer: Box<dyn Scorer> =
            match order.and_then(|order| SortedRangeSetDocSet::try_new(&column, &ranges, order)) {
                Some(docset) => Box::new(ConstScorer::new(docset, boost)),
                None => Box::new(ConstScorer::new(RangeSetDocSet::new(column, ranges), boost)),
            };
        Ok(UnpositionedScorer::from_unpositioned(scorer))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.doc() > doc || scorer.seek(doc) != doc {
            return Err(TantivyError::InvalidArgument(format!(
                "Document #({doc}) does not match"
            )));
        }
        Ok(Explanation::new("Const", scorer.score()))
    }
}

/// Scans the column in blocks, or checks one document at a time in [`DocSet::seek_danger`].
struct RangeSetDocSet {
    column: Column<u64>,
    ranges: RangeSet,
    size_hint: u32,
    /// Matches of the last block, consumed up to `position`.
    docs: Vec<DocId>,
    position: usize,
    /// The first document that no block has read.
    next_doc: DocId,
    block_docs: u32,
    values: Vec<u64>,
    cache: ColumnValueCache,
}

impl RangeSetDocSet {
    /// Reads no values. `doc()` is a lower bound until the first `seek`.
    fn new(column: Column<u64>, ranges: RangeSet) -> Self {
        let size_hint =
            ranges.uniform_matches(column.num_docs(), column.min_value(), column.max_value());
        Self {
            column,
            ranges,
            size_hint,
            docs: Vec::new(),
            position: 0,
            next_doc: 0,
            block_docs: MIN_BLOCK_DOCS,
            values: Vec::new(),
            cache: ColumnValueCache::default(),
        }
    }

    fn restart_at(&mut self, doc: DocId) {
        self.docs.clear();
        self.position = 0;
        self.next_doc = doc;
    }

    /// Reads blocks until one has a match.
    fn next_block(&mut self) -> DocId {
        let num_docs = self.column.num_docs();
        self.docs.clear();
        self.position = 0;
        while self.docs.is_empty() && self.next_doc < num_docs {
            let start = self.next_doc;
            let end = start.saturating_add(self.block_docs).min(num_docs);
            let rows = self.column.index.docid_range_to_rowids(start..end);
            self.values.resize(rows.len(), 0);
            self.column
                .values
                .get_range(u64::from(rows.start), &mut self.values);
            self.docs.extend(
                rows.zip(&self.values)
                    .filter(|(_, value)| self.ranges.contains(**value))
                    .map(|(row, _)| row),
            );
            self.column
                .index
                .select_batch_in_place(start, &mut self.docs);
            self.next_doc = end;
            self.block_docs = (self.block_docs * 2).min(MAX_BLOCK_DOCS);
        }
        self.doc()
    }
}

impl DocSet for RangeSetDocSet {
    fn advance(&mut self) -> DocId {
        self.position += 1;
        match self.docs.get(self.position) {
            Some(doc) => *doc,
            None => self.next_block(),
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if target >= self.next_doc {
            self.restart_at(target);
            self.block_docs = MIN_BLOCK_DOCS;
            return self.next_block();
        }
        let mut doc = self.doc();
        while doc < target {
            doc = self.advance();
        }
        doc
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        if target >= self.column.num_docs() {
            self.restart_at(TERMINATED);
            return SeekDangerResult::SeekLowerBound(TERMINATED);
        }
        let matches = self.column.index.value_row_ids(target).any(|row| {
            let value = self.column.values.get_val_with_cache(row, &mut self.cache);
            self.ranges.contains(value)
        });
        self.restart_at(target + 1);
        if matches {
            self.docs.push(target);
            SeekDangerResult::Found
        } else {
            SeekDangerResult::SeekLowerBound(target + 1)
        }
    }

    fn doc(&self) -> DocId {
        match self.docs.get(self.position) {
            Some(doc) => *doc,
            None if self.next_doc < self.column.num_docs() => self.next_doc,
            None => TERMINATED,
        }
    }

    fn size_hint(&self) -> u32 {
        self.size_hint
    }

    fn cost(&self) -> DocSetCost {
        DocSetCost::new(
            DriveCost(u64::from(self.column.num_docs())),
            ProbeCost::FAST_FIELD,
        )
    }
}

/// Finds each run of matches with a binary search. The segment must be sorted by the column.
struct SortedRangeSetDocSet {
    values: Arc<dyn ColumnValues<u64>>,
    /// XOR with `!0` reverses the order of the values of a descending column.
    flip: u64,
    ranges: RangeSet,
    size_hint: u32,
    /// The document of row 0. The other rows are the documents after it.
    first_doc: DocId,
    doc: DocId,
    /// The end of the run of matches that `doc` is in.
    run_end: DocId,
}

impl SortedRangeSetDocSet {
    /// Reads no values. `doc()` is a lower bound until the first `seek`.
    fn try_new(column: &Column<u64>, ranges: &RangeSet, order: Order) -> Option<Self> {
        if column.get_cardinality() == Cardinality::Multivalued {
            return None;
        }
        let num_vals = column.values.num_vals();
        let mut ends = vec![0, num_vals.checked_sub(1)?];
        column.index.select_batch_in_place(0, &mut ends);
        // NULLs are at one end of a sorted segment, so the rows have consecutive documents.
        let [first_doc, last_doc] = ends[..] else {
            return None;
        };
        if last_doc - first_doc != num_vals - 1 {
            return None;
        }

        let size_hint = ranges.uniform_matches(num_vals, column.min_value(), column.max_value());
        let (flip, ranges) = match order {
            Order::Asc => (0, ranges.clone()),
            Order::Desc => (!0, ranges.complement_values()),
        };
        Some(Self {
            values: column.values.clone(),
            flip,
            ranges,
            size_hint,
            first_doc,
            doc: first_doc,
            run_end: 0,
        })
    }

    fn value(&self, row: u32) -> u64 {
        self.values.get_val(row) ^ self.flip
    }

    /// The first row at or after `row` whose value is not `before`.
    fn partition_rows(&self, mut row: u32, before: impl Fn(u64) -> bool) -> u32 {
        let mut end = self.values.num_vals();
        while row < end {
            let mid = row + (end - row) / 2;
            if before(self.value(mid)) {
                row = mid + 1;
            } else {
                end = mid;
            }
        }
        row
    }

    fn next_run(&self, mut row: u32) -> Option<std::ops::Range<u32>> {
        while row < self.values.num_vals() {
            let range = self.ranges.range_at_or_after(self.value(row))?;
            row = self.partition_rows(row, |value| value < *range.start());
            let end = self.partition_rows(row, |value| value <= *range.end());
            if row < end {
                return Some(row..end);
            }
        }
        None
    }
}

impl DocSet for SortedRangeSetDocSet {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        self.seek(self.doc + 1)
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if target < self.run_end {
            self.doc = target;
            return target;
        }
        (self.doc, self.run_end) = match self.next_run(target.saturating_sub(self.first_doc)) {
            Some(run) => (self.first_doc + run.start, self.first_doc + run.end),
            None => (TERMINATED, TERMINATED),
        };
        self.doc
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        if target >= self.doc {
            self.seek(target);
        }
        if self.doc == target && target != TERMINATED {
            SeekDangerResult::Found
        } else {
            SeekDangerResult::SeekLowerBound(self.doc)
        }
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.size_hint
    }

    fn cost(&self) -> DocSetCost {
        DocSetCost::new(DriveCost(u64::from(self.size_hint)), ProbeCost::FAST_FIELD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::SearchFieldConfig;
    use proptest::prelude::*;
    use rstest::rstest;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tantivy::collector::DocSetCollector;
    use tantivy::columnar::ColumnIndex;
    use tantivy::schema::{FAST, Field, OwnedValue, Schema};
    use tantivy::{Index, IndexSettings, IndexSortByField, Searcher, TantivyDocument};

    fn index(docs: &[Vec<i64>], order: Option<Order>) -> (SearchField, Searcher) {
        let mut schema = Schema::builder();
        let field = schema.add_i64_field("n", FAST);
        let field_type = SearchFieldType::I64(pgrx::pg_sys::INT8OID);
        index_of(schema.build(), field, field_type, docs, order, |value| {
            OwnedValue::I64(*value)
        })
    }

    fn index_of<T>(
        schema: Schema,
        field: Field,
        field_type: SearchFieldType,
        docs: &[Vec<T>],
        order: Option<Order>,
        to_value: impl Fn(&T) -> OwnedValue,
    ) -> (SearchField, Searcher) {
        let index = Index::builder()
            .schema(schema.clone())
            .settings(IndexSettings {
                sort_by_field: order.map(|order| IndexSortByField {
                    field: "n".to_string(),
                    order,
                }),
                ..Default::default()
            })
            .create_in_ram()
            .unwrap();
        let mut writer = index
            .writer_with_num_threads::<TantivyDocument>(1, 15_000_000)
            .unwrap();
        for values in docs {
            let mut doc = TantivyDocument::default();
            for value in values {
                doc.add_field_value(field, &to_value(value));
            }
            writer.add_document(doc).unwrap();
        }
        writer.commit().unwrap();
        let search_field = SearchField::for_testing(
            field,
            &schema,
            field_type,
            SearchFieldConfig::default_numeric(),
        );
        (search_field, index.reader().unwrap().searcher())
    }

    fn query(field: &SearchField, ranges: &[(i64, i64)]) -> RangeSetQuery {
        let term = |value| Bound::Included(Term::from_field_i64(field.field(), value));
        let ranges = ranges.iter().map(|(start, end)| (term(*start), term(*end)));
        RangeSetQuery::new(field.clone(), ranges)
    }

    #[rstest]
    #[case::overlapping(&[(5, 9), (0, 6)], &[(0, 9)])]
    #[case::adjacent(&[(0, 4), (5, 9)], &[(0, 9)])]
    #[case::nested(&[(0, 9), (2, 3), (11, 12)], &[(0, 9), (11, 12)])]
    #[case::at_the_maximum(&[(7, u64::MAX), (u64::MAX, u64::MAX)], &[(7, u64::MAX)])]
    #[case::inverted(&[(9, 0)], &[])]
    fn normalizes_ranges(#[case] ranges: &[(u64, u64)], #[case] expected: &[(u64, u64)]) {
        let ranges = RangeSet::new(ranges.iter().map(|(start, end)| *start..=*end));
        let actual: Vec<_> = ranges.0.iter().map(|r| (*r.start(), *r.end())).collect();
        assert_eq!(actual, expected);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(96))]

        #[test]
        fn agrees_with_a_check_of_each_document(
            docs in (0..=2usize, 0..=1usize).prop_flat_map(|(max, min)| {
                prop::collection::vec(
                    prop::collection::vec(-100..100i64, min.min(max)..=max),
                    1..700,
                )
            }),
            ranges in prop::collection::vec((-120..120i64, 0..25i64), 0..7),
            order in prop::option::of(prop_oneof![Just(Order::Asc), Just(Order::Desc)]),
            mut targets in prop::collection::vec(0..700u32, 1..40),
        ) {
            let multivalued = docs.iter().any(|values| values.len() > 1);
            let (field, searcher) = index(&docs, order.filter(|_| !multivalued));
            let ranges: Vec<_> = ranges.into_iter().map(|(start, len)| (start, start + len)).collect();
            let weight = query(&field, &ranges)
                .weight(EnableScoring::disabled_from_searcher(&searcher))
                .unwrap();
            let reader = searcher.segment_reader(0);
            let column = reader.fast_fields().i64("n").unwrap();
            let expected: Vec<DocId> = (0..reader.max_doc())
                .filter(|doc| {
                    column.values_for_doc(*doc).any(|value| {
                        ranges.iter().any(|(start, end)| (*start..=*end).contains(&value))
                    })
                })
                .collect();
            let next = |target: DocId| {
                expected.iter().copied().find(|doc| *doc >= target).unwrap_or(TERMINATED)
            };

            let mut scorer = weight.scorer(reader, 1.0).unwrap();
            let mut actual = Vec::new();
            while scorer.doc() != TERMINATED {
                actual.push(scorer.doc());
                scorer.advance();
            }
            prop_assert_eq!(&actual, &expected);

            targets.sort_unstable();
            targets.dedup();
            let mut scorer = weight.scorer(reader, 1.0).unwrap();
            for target in &targets {
                if scorer.doc() <= *target {
                    prop_assert_eq!(scorer.seek(*target), next(*target));
                }
            }

            let hint = CandidateHint::Estimated(1);
            let mut unpositioned = weight
                .scorer_for_candidates_unpositioned(reader, 1.0, hint)
                .unwrap();
            let mut positioned = weight.scorer(reader, 1.0).unwrap();
            for target in targets {
                for result in [unpositioned.seek_danger(target), positioned.seek_danger(target)] {
                    match result {
                        SeekDangerResult::Found => prop_assert_eq!(next(target), target),
                        SeekDangerResult::SeekLowerBound(bound) => {
                            prop_assert!(target < bound && bound <= next(target + 1));
                            prop_assert_ne!(next(target), target);
                        }
                    }
                }
                if next(target) == target {
                    prop_assert_eq!(positioned.doc(), target);
                    prop_assert_eq!(positioned.advance(), next(target + 1));
                    // The next target must be after the current document.
                    positioned = weight.scorer(reader, 1.0).unwrap();
                }
            }
        }
    }

    /// Old indexes store dates and timestamps in a Tantivy date field.
    #[rstest]
    #[case::one_range(&[(2, 4)], &[2, 3, 4])]
    #[case::two_ranges(&[(8, 20), (2, 3)], &[2, 3, 8, 9])]
    fn matches_a_date_field(#[case] ranges: &[(i64, i64)], #[case] expected: &[DocId]) {
        let mut schema = Schema::builder();
        let field = schema.add_date_field("n", FAST);
        let docs: Vec<_> = (0..10).map(|secs| vec![secs]).collect();
        let (search_field, searcher) = index_of(
            schema.build(),
            field,
            SearchFieldType::Date(pgrx::pg_sys::TIMESTAMPOID),
            &docs,
            None,
            |secs| OwnedValue::Date(DateTime::from_timestamp_secs(*secs)),
        );
        let term = |secs| {
            Bound::Included(Term::from_field_date(
                field,
                DateTime::from_timestamp_secs(secs),
            ))
        };
        let query = RangeSetQuery::new(
            search_field,
            ranges.iter().map(|(start, end)| (term(*start), term(*end))),
        );
        let docs = searcher.search(&query, &DocSetCollector).unwrap();
        let docs: BTreeSet<_> = docs.into_iter().map(|address| address.doc_id).collect();
        assert_eq!(docs, expected.iter().copied().collect());
    }

    /// The values `0..len`, which counts its reads.
    struct CountingValues {
        len: u32,
        reads: Arc<AtomicUsize>,
    }

    impl ColumnValues<u64> for CountingValues {
        fn get_val(&self, row: u32) -> u64 {
            self.reads.fetch_add(1, Ordering::Relaxed);
            u64::from(row)
        }

        fn min_value(&self) -> u64 {
            0
        }

        fn max_value(&self) -> u64 {
            u64::from(self.len) - 1
        }

        fn num_vals(&self) -> u32 {
            self.len
        }
    }

    #[test]
    fn reads_only_the_values_it_needs() {
        let reads = Arc::new(AtomicUsize::new(0));
        let column = Column {
            index: ColumnIndex::Full,
            values: Arc::new(CountingValues {
                len: 1 << 20,
                reads: reads.clone(),
            }),
        };
        let ranges = RangeSet::new([10..=19, 500_000..=500_009]);

        let mut docset = RangeSetDocSet::new(column.clone(), ranges.clone());
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        assert_eq!(docset.seek_danger(500_005), SeekDangerResult::Found);
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        let mut docset = SortedRangeSetDocSet::try_new(&column, &ranges, Order::Asc).unwrap();
        assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
        let mut matches = 0;
        docset.seek(0);
        while docset.doc() != TERMINATED {
            matches += 1;
            docset.advance();
        }
        assert_eq!(matches, 20);
        assert!(reads.load(Ordering::Relaxed) < 128);
    }
}
