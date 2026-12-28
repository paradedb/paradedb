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

use std::ops::{Bound, RangeBounds};

use tantivy::columnar::ColumnType;
use tantivy::query::{TermPredicate, TinySet};
use tantivy::{ProbeCost, Term};

/// Matches a value in any of the ranges, so that one scan of the column checks all of them.
#[derive(Debug)]
pub(super) struct RangeSetPredicate(Vec<(Bound<u64>, Bound<u64>)>);

impl RangeSetPredicate {
    /// The ranges must be sorted and not overlap.
    pub(super) fn new(ranges: &[(Bound<Term>, Bound<Term>)]) -> Self {
        let to_u64 = |bound: &Bound<Term>| {
            bound.as_ref().map(|term| {
                term.value()
                    .as_u64_lenient()
                    .expect("a range set should have numeric bounds")
            })
        };
        Self(
            ranges
                .iter()
                .map(|(lower, upper)| (to_u64(lower), to_u64(upper)))
                .collect(),
        )
    }

    fn contains(&self, value: u64) -> bool {
        let first = self
            .0
            .partition_point(|(_, upper)| !(Bound::Unbounded, *upper).contains(&value));
        self.0
            .get(first)
            .is_some_and(|range| range.contains(&value))
    }
}

impl TermPredicate for RangeSetPredicate {
    fn filter_bytes(&self, _data: &[u8], _offsets: &[u32], _out: &mut [TinySet]) {
        unreachable!("a range set needs a numeric column");
    }

    fn filter_monotonic_u64s(&self, _col_type: ColumnType, values: &[u64], out: &mut [TinySet]) {
        for (i, value) in values.iter().enumerate() {
            if self.contains(*value) {
                out[i / 64].insert_mut((i % 64) as u32);
            }
        }
    }

    fn probe_cost(&self) -> ProbeCost {
        // `TermPredicateQuery` adds the column read. The sum is `ProbeCost::FAST_FIELD_LOOKUP`.
        ProbeCost::per_doc(5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Bound::{Excluded, Included, Unbounded};

    #[test]
    fn matches_the_values_in_the_ranges() {
        let ranges = [
            (Unbounded, Excluded(3)),
            (Excluded(3), Included(5)),
            (Included(70), Excluded(72)),
            (Excluded(140), Unbounded),
        ];
        let values: Vec<u64> = (0..150).collect();
        let mut out = vec![TinySet::EMPTY; values.len().div_ceil(64)];
        RangeSetPredicate(ranges.to_vec()).filter_monotonic_u64s(
            ColumnType::I64,
            &values,
            &mut out,
        );
        let matches = |value: &u64| out[*value as usize / 64].contains(*value as u32 % 64);
        let actual: Vec<u64> = values.iter().copied().filter(matches).collect();
        let expected: Vec<u64> = [0, 1, 2, 4, 5, 70, 71]
            .into_iter()
            .chain(141..150)
            .collect();
        assert_eq!(actual, expected);
    }
}
