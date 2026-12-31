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

use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::sync::Arc;

use tantivy::columnar::{Cardinality, ColumnType};
use tantivy::query::{
    BooleanWeight, BoundsRange, CandidateHint, EmptyWeight, EnableScoring, ExistsQuery,
    Explanation, FastFieldRangeWeight, Occur, Query, Scorer, SumCombiner, TermPredicate,
    TermPredicateQuery, TinySet, UnpositionedScorer, Weight,
};
use tantivy::schema::Field;
use tantivy::{DocId, ProbeCost, Score, SegmentReader, Term};
use tantivy_common::u64_to_i64;

// JSON input can bypass PostgreSQL's multirange normalization.
fn normalize_ranges(ranges: impl IntoIterator<Item = (Bound<i64>, Bound<i64>)>) -> Vec<(i64, i64)> {
    let mut ranges: Vec<_> = ranges
        .into_iter()
        .filter_map(|(lower, upper)| {
            let start = match lower {
                Included(n) => n,
                Excluded(n) => n.checked_add(1)?,
                Unbounded => i64::MIN,
            };
            let end = match upper {
                Included(n) => n,
                Excluded(n) => n.checked_sub(1)?,
                Unbounded => i64::MAX,
            };
            (start <= end).then_some((start, end))
        })
        .collect();
    ranges.sort_unstable();
    ranges.dedup_by(|next, prev| {
        if next.0 > prev.1.saturating_add(1) {
            return false;
        }
        prev.1 = prev.1.max(next.1);
        true
    });
    ranges
}

#[derive(Clone, Debug)]
pub(super) struct RangeSetQuery {
    field: Field,
    ranges: Arc<[(i64, i64)]>,
}

impl RangeSetQuery {
    pub(super) fn new(
        field: Field,
        bounds: impl IntoIterator<Item = (Bound<i64>, Bound<i64>)>,
    ) -> Self {
        Self {
            field,
            ranges: normalize_ranges(bounds).into(),
        }
    }

    pub(super) fn ranges(&self) -> &[(i64, i64)] {
        &self.ranges
    }
}

impl Query for RangeSetQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(RangeSetWeight {
            query: self.clone(),
            scoring: scoring.is_scoring_enabled(),
        }))
    }
}

struct RangeSetWeight {
    query: RangeSetQuery,
    scoring: bool,
}

impl RangeSetWeight {
    fn segment_weight(
        &self,
        reader: &SegmentReader,
        probing: bool,
    ) -> tantivy::Result<Box<dyn Weight>> {
        let RangeSetQuery { field, ranges } = &self.query;
        let name = reader.schema().get_field_name(*field);
        let unscored = EnableScoring::disabled_from_schema(reader.schema());
        let Some(column) = reader.fast_fields().column_opt::<i64>(name)? else {
            return Ok(Box::new(EmptyWeight));
        };
        if column.values.num_vals() == 0 {
            return Ok(Box::new(EmptyWeight));
        }
        let (min, max) = (column.min_value(), column.max_value());
        let start = ranges.partition_point(|&(_, hi)| hi < min);
        let remaining = &ranges[start..];
        let matching = &remaining[..remaining.partition_point(|&(lo, _)| lo <= max)];
        let range_weight = |&(lo, hi): &(i64, i64)| -> Box<dyn Weight> {
            let term = |n| Included(Term::from_field_i64(*field, n));
            Box::new(FastFieldRangeWeight::new(BoundsRange::new(
                term(lo),
                term(hi),
            )))
        };
        match matching {
            [] => return Ok(Box::new(EmptyWeight)),
            [(lo, hi)] if *lo <= min && *hi >= max => {
                return ExistsQuery::new(name.to_owned(), false).weight(unscored);
            }
            [range] => return Ok(range_weight(range)),
            _ => {}
        }

        // Binary search skips gaps on a sorted column. Candidate probes need only one lookup.
        let sort = reader.index().settings().sort_by_field.as_ref();
        let sorted = sort.is_some_and(|sort| sort.field == name)
            && column.get_cardinality() != Cardinality::Multivalued;
        if sorted && !probing {
            let weights = matching
                .iter()
                .map(|range| (Occur::Should, range_weight(range)))
                .collect();
            return Ok(Box::new(BooleanWeight::with_minimum_number_should_match(
                weights,
                1,
                self.scoring,
                Box::new(SumCombiner::default),
            )));
        }

        // Only a sorted scan excludes NULLs from Tantivy's document count.
        let span = u128::from(min.abs_diff(max)) + 1;
        let covered: u128 = matching
            .iter()
            .map(|&(lo, hi)| u128::from(lo.max(min).abs_diff(hi.min(max))) + 1)
            .sum();
        let values = u128::from(column.values.num_vals());
        let docs = if sorted {
            values
        } else {
            u128::from(column.num_docs())
        };
        let keys = span.min(docs);
        let predicate = RangeSetPredicate {
            ranges: Arc::clone(ranges),
            estimated_keys: (keys * covered * values.min(docs)).div_ceil(span * docs) as u64,
        };
        TermPredicateQuery::new(*field, Arc::new(predicate)).weight(unscored)
    }
}

impl Weight for RangeSetWeight {
    fn uses_fast_fields(&self) -> bool {
        true
    }

    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        self.segment_weight(reader, false)?.scorer(reader, boost)
    }

    fn scorer_for_candidates_unpositioned(
        &self,
        reader: &SegmentReader,
        boost: Score,
        hint: CandidateHint,
    ) -> tantivy::Result<UnpositionedScorer> {
        self.segment_weight(reader, true)?
            .scorer_for_candidates_unpositioned(reader, boost, hint)
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.segment_weight(reader, false)?.explain(reader, doc)
    }
}

#[derive(Debug)]
struct RangeSetPredicate {
    ranges: Arc<[(i64, i64)]>,
    estimated_keys: u64,
}

impl TermPredicate for RangeSetPredicate {
    fn filter_bytes(&self, _data: &[u8], _offsets: &[u32], _out: &mut [TinySet]) {
        unreachable!("a range set needs a numeric column");
    }

    fn filter_monotonic_u64s(&self, _col_type: ColumnType, values: &[u64], out: &mut [TinySet]) {
        for (i, &value) in values.iter().enumerate() {
            let value = u64_to_i64(value);
            let first = self.ranges.partition_point(|&(_, hi)| hi < value);
            if self.ranges.get(first).is_some_and(|&(lo, _)| lo <= value) {
                out[i / 64].insert_mut((i % 64) as u32);
            }
        }
    }

    fn estimated_distinct_keys(&self) -> Option<u64> {
        Some(self.estimated_keys)
    }

    fn probe_cost(&self) -> ProbeCost {
        // `TermPredicateQuery` adds the column read. The sum is `ProbeCost::FAST_FIELD_LOOKUP`.
        ProbeCost::per_doc(5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::ops::RangeBounds;
    use tantivy_common::i64_to_u64;

    fn bound() -> impl Strategy<Value = Bound<i64>> {
        let value = prop_oneof![8 => -75i64..75, 1 => Just(i64::MIN), 1 => Just(i64::MAX)];
        prop_oneof![4 => value.clone().prop_map(Included), 4 => value.prop_map(Excluded), 1 => Just(Unbounded)]
    }

    proptest! {
        #[test]
        fn matches_the_union_of_the_input_ranges(
            ranges in proptest::collection::vec((bound(), bound()), 0..20)
        ) {
            let normalized = normalize_ranges(ranges.iter().copied());
            prop_assert!(normalized.windows(2).all(|w| w[1].0 > w[0].1.saturating_add(1)));
            let predicate = RangeSetPredicate { ranges: normalized.into(), estimated_keys: 0 };
            let values: Vec<_> = (-76..=76)
                .chain([i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX])
                .collect();
            let encoded: Vec<_> = values.iter().copied().map(i64_to_u64).collect();
            let mut out = vec![TinySet::EMPTY; values.len().div_ceil(64)];
            predicate.filter_monotonic_u64s(ColumnType::I64, &encoded, &mut out);
            for (i, value) in values.iter().enumerate() {
                let expected = ranges.iter().any(|r| r.contains(value));
                prop_assert_eq!(out[i / 64].contains((i % 64) as u32), expected);
            }
        }
    }
}
