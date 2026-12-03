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

//! Per-document matching ranges of a [`ProximityClause`].
//!
//! A [`SpanSource`] keeps every match as a `[start, end)` range of token positions, so a nested
//! clause is measured from its real ends at any depth.

use crate::query::proximity::{ProximityClause, ProximityDistance};
use std::cmp::Ordering;
use tantivy::postings::Postings;
use tantivy::query::SimpleUnion;
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, SegmentReader, TERMINATED, Term};

/// A half-open range of token positions, `[start, end)`.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct Span {
    start: u32,
    end: u32,
}

impl Span {
    fn is_token(self) -> bool {
        self.end == self.start + 1
    }
}

/// A docset over the documents in which a clause matches, exposing the matching spans of the
/// current document.
///
/// `Union` and `Near` are built unpositioned: their first `seek` positions them, and their
/// parents always seek them before advancing them.
pub enum SpanSource {
    Terms {
        postings: SimpleUnion<Box<dyn Postings>>,
        positions: Vec<u32>,
        spans: Vec<Span>,
        spans_doc: DocId,
    },
    Union {
        sources: Vec<SpanSource>,
        positioned: bool,
        doc: DocId,
        spans: Vec<Span>,
        spans_doc: DocId,
    },
    Near {
        left: Box<SpanSource>,
        right: Box<SpanSource>,
        distance: ProximityDistance,
        /// Stop at the first span of each document, when only the document matters.
        first_only: bool,
        max_doc: u32,
        positioned: bool,
        doc: DocId,
        spans: Vec<Span>,
    },
}

impl SpanSource {
    /// Builds the source for `clause` on one segment. `first_only` applies to this source only:
    /// a nested clause always needs all of its spans.
    pub fn build(
        field: Field,
        reader: &SegmentReader,
        clause: &ProximityClause,
        first_only: bool,
    ) -> tantivy::Result<Self> {
        let build = |clause: &ProximityClause| Self::build(field, reader, clause, false);
        Ok(match clause {
            ProximityClause::Uninitialized => SpanSource::terms(Vec::new()),
            ProximityClause::Term(_) | ProximityClause::Regex { .. } => {
                let mut postings = Vec::new();
                read_leaf(field, reader, clause, &mut postings)?;
                SpanSource::terms(postings)
            }
            ProximityClause::Clauses(clauses) => {
                // Plain terms share a single union; nested clauses keep their own spans.
                let mut postings = Vec::new();
                let mut sources = Vec::new();
                for clause in clauses {
                    match clause {
                        ProximityClause::Term(_) | ProximityClause::Regex { .. } => {
                            read_leaf(field, reader, clause, &mut postings)?
                        }
                        _ => sources.push(build(clause)?),
                    }
                }
                if !postings.is_empty() || sources.is_empty() {
                    sources.push(SpanSource::terms(postings));
                }
                if sources.len() == 1 {
                    sources.pop().unwrap()
                } else {
                    SpanSource::Union {
                        sources,
                        positioned: false,
                        doc: TERMINATED,
                        spans: Vec::new(),
                        spans_doc: TERMINATED,
                    }
                }
            }
            ProximityClause::Proximity {
                left,
                distance,
                right,
            } => {
                let left = build(left)?;
                if left.is_exhausted() {
                    return Ok(left);
                }
                let right = build(right)?;
                if right.is_exhausted() {
                    return Ok(right);
                }
                SpanSource::Near {
                    left: Box::new(left),
                    right: Box::new(right),
                    distance: *distance,
                    first_only,
                    max_doc: reader.max_doc(),
                    positioned: false,
                    doc: TERMINATED,
                    spans: Vec::new(),
                }
            }
        })
    }

    fn terms(postings: Vec<Box<dyn Postings>>) -> Self {
        SpanSource::Terms {
            postings: SimpleUnion::build(postings),
            positions: Vec::new(),
            spans: Vec::new(),
            spans_doc: TERMINATED,
        }
    }

    /// Whether this source is known, without any reading, to match no document.
    fn is_exhausted(&self) -> bool {
        matches!(self, SpanSource::Terms { postings, .. } if postings.doc() == TERMINATED)
    }

    /// The spans matched in the current document, sorted and deduplicated.
    pub fn spans(&mut self) -> &[Span] {
        let doc = self.doc();
        match self {
            SpanSource::Terms {
                postings,
                positions,
                spans,
                spans_doc,
            } => {
                if *spans_doc != doc {
                    *spans_doc = doc;
                    spans.clear();
                    if doc != TERMINATED {
                        positions.clear();
                        postings.positions(positions);
                        spans.extend(positions.iter().map(|&p| Span {
                            start: p,
                            end: p + 1,
                        }));
                    }
                }
                spans
            }
            SpanSource::Union {
                sources,
                spans,
                spans_doc,
                ..
            } => {
                if *spans_doc != doc {
                    *spans_doc = doc;
                    spans.clear();
                    for source in sources.iter_mut().filter(|source| source.doc() == doc) {
                        spans.extend_from_slice(source.spans());
                    }
                    spans.sort_unstable();
                    spans.dedup();
                }
                spans
            }
            SpanSource::Near { spans, .. } => spans,
        }
    }

    /// Moves a `Near` forward to the first document, at or after the current ones of its
    /// children, that has at least one span.
    fn align(&mut self) -> DocId {
        let SpanSource::Near {
            left,
            right,
            distance,
            first_only,
            doc,
            spans,
            ..
        } = self
        else {
            return self.doc();
        };
        loop {
            let (l, r) = (left.doc(), right.doc());
            if l == TERMINATED || r == TERMINATED {
                *doc = TERMINATED;
                spans.clear();
                return TERMINATED;
            }
            match l.cmp(&r) {
                Ordering::Less => {
                    left.seek(r);
                }
                Ordering::Greater => {
                    right.seek(l);
                }
                Ordering::Equal => {
                    near_spans(left.spans(), right.spans(), *distance, *first_only, spans);
                    if !spans.is_empty() {
                        *doc = l;
                        return l;
                    }
                    left.advance();
                }
            }
        }
    }

    /// The fieldnorm of the current document, when the postings carry it.
    pub fn fieldnorm_id(&self) -> Option<u8> {
        match self {
            SpanSource::Terms { postings, .. } => postings.fieldnorm_id(),
            SpanSource::Union { sources, doc, .. } => sources
                .iter()
                .find(|source| source.doc() == *doc)
                .and_then(SpanSource::fieldnorm_id),
            SpanSource::Near { left, .. } => left.fieldnorm_id(),
        }
    }
}

impl DocSet for SpanSource {
    fn advance(&mut self) -> DocId {
        match self {
            SpanSource::Terms { postings, .. } => postings.advance(),
            SpanSource::Union {
                sources,
                positioned,
                doc,
                ..
            } => {
                debug_assert!(*positioned, "a span union is sought before it is advanced");
                let current = *doc;
                for source in sources.iter_mut().filter(|source| source.doc() == current) {
                    source.advance();
                }
                *doc = min_doc(sources);
                *doc
            }
            SpanSource::Near {
                left, positioned, ..
            } => {
                debug_assert!(*positioned, "a span near is sought before it is advanced");
                left.advance();
                self.align()
            }
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        match self {
            SpanSource::Terms { postings, .. } => postings.seek(target),
            SpanSource::Union {
                sources,
                positioned,
                doc,
                ..
            } => {
                if *positioned && *doc >= target {
                    return *doc;
                }
                *positioned = true;
                for source in sources.iter_mut() {
                    source.seek(target);
                }
                *doc = min_doc(sources);
                *doc
            }
            SpanSource::Near {
                left,
                right,
                positioned,
                doc,
                ..
            } => {
                if *positioned && *doc >= target {
                    return *doc;
                }
                if !*positioned {
                    *positioned = true;
                    right.seek(target);
                }
                left.seek(target);
                self.align()
            }
        }
    }

    fn doc(&self) -> DocId {
        match self {
            SpanSource::Terms { postings, .. } => postings.doc(),
            SpanSource::Union { doc, .. } | SpanSource::Near { doc, .. } => *doc,
        }
    }

    fn size_hint(&self) -> u32 {
        match self {
            SpanSource::Terms { postings, .. } => postings.size_hint(),
            SpanSource::Union { sources, .. } => {
                sources.iter().map(SpanSource::size_hint).max().unwrap_or(0)
            }
            SpanSource::Near {
                left,
                right,
                max_doc,
                ..
            } => estimate_intersection(left.size_hint(), right.size_hint(), *max_doc),
        }
    }
}

fn min_doc(sources: &[SpanSource]) -> DocId {
    sources
        .iter()
        .map(SpanSource::doc)
        .min()
        .unwrap_or(TERMINATED)
}

/// Tantivy's estimate for the intersection of two docsets, which its `size_hint` module keeps
/// private.
fn estimate_intersection(left: u32, right: u32, max_doc: u32) -> u32 {
    if max_doc == 0 {
        return 0;
    }
    // Terms tend to be not really randomly distributed.
    let co_loc_factor = 1.2;
    let estimate = left as f64 * (right as f64 / max_doc as f64) * co_loc_factor;
    (estimate.round() as u32).min(left).min(right)
}

/// Pairs the spans of `left` and `right` that lie at most `distance` tokens apart, and keeps the
/// shortest pairing starting at each position.
///
/// In order, `b` follows `a` when it starts at or after the end of `a`; two single tokens may
/// also share their position. In any order, two spans also pair when they overlap or one contains
/// the other, and their pairing covers both.
fn near_spans(
    left: &[Span],
    right: &[Span],
    distance: ProximityDistance,
    first_only: bool,
    out: &mut Vec<Span>,
) {
    out.clear();
    let gap = distance.distance();
    if distance.in_order() {
        pair(left, right, gap, true, first_only, out);
    } else {
        pair(left, right, gap, false, first_only, out);
        if !(first_only && !out.is_empty()) {
            pair(right, left, gap, false, first_only, out);
        }
    }
    if !first_only {
        // Sorted by start then end: the first span of each start is the shortest.
        out.sort_unstable();
        out.dedup_by_key(|span| span.start);
    }
}

/// For each span `a` of `first`, pushes its shortest pairing with a span `b` of `then`.
///
/// In order (`strict`), `b` starts in `[a.end, a.end + gap]`, or both are the same single token.
/// Otherwise `a` leads: `b` starts in `[a.start, a.end + gap]`, which includes every `b` it
/// overlaps or contains. Either way the shortest pairing is the one with the `b` that ends first.
fn pair(
    first: &[Span],
    then: &[Span],
    gap: u32,
    strict: bool,
    first_only: bool,
    out: &mut Vec<Span>,
) {
    if then.is_empty() {
        return;
    }
    let ends = MinEnds::new(then);
    for &a in first {
        let paired = if strict && a.is_token() && then.binary_search(&a).is_ok() {
            Some(a)
        } else {
            let lowest = if strict { a.end } else { a.start };
            let highest = a.end as u64 + gap as u64;
            let from = then.partition_point(|b| b.start < lowest);
            let to = then.partition_point(|b| b.start as u64 <= highest);
            ends.min(from, to).map(|end| Span {
                start: a.start,
                end: end.max(a.end),
            })
        };
        if let Some(span) = paired {
            out.push(span);
            if first_only {
                return;
            }
        }
    }
}

/// Range minimum of the ends of spans sorted by start.
///
/// When the ends are sorted too, as they are for single tokens, the minimum is the first end;
/// otherwise a sparse table answers each range in constant time.
struct MinEnds<'a> {
    spans: &'a [Span],
    /// `table[k][i]` is the smallest end of `spans[i..i + 2^k]`; empty when the ends are sorted.
    table: Vec<Vec<u32>>,
}

impl<'a> MinEnds<'a> {
    fn new(spans: &'a [Span]) -> Self {
        let mut table = Vec::new();
        if !spans.windows(2).all(|w| w[0].end <= w[1].end) {
            table.push(spans.iter().map(|span| span.end).collect::<Vec<_>>());
            let mut width = 1;
            while 2 * width <= spans.len() {
                let previous = table.last().unwrap();
                let next = (0..=spans.len() - 2 * width)
                    .map(|i| previous[i].min(previous[i + width]))
                    .collect();
                table.push(next);
                width *= 2;
            }
        }
        Self { spans, table }
    }

    /// The smallest end of `spans[from..to]`, if not empty.
    fn min(&self, from: usize, to: usize) -> Option<u32> {
        if from >= to {
            return None;
        }
        if self.table.is_empty() {
            return Some(self.spans[from].end);
        }
        let k = (to - from).ilog2() as usize;
        Some(self.table[k][from].min(self.table[k][to - (1 << k)]))
    }
}

/// Appends the postings of a `Term` or `Regex` clause.
fn read_leaf(
    field: Field,
    reader: &SegmentReader,
    clause: &ProximityClause,
    postings: &mut Vec<Box<dyn Postings>>,
) -> tantivy::Result<()> {
    let inverted_index = reader.inverted_index(field)?;
    for term in clause.terms(field, Some(reader))? {
        let term = Term::from_field_text(field, term.as_str());
        if let Some(segment_postings) =
            inverted_index.read_postings(&term, IndexRecordOption::WithFreqsAndPositions)?
        {
            postings.push(Box::new(segment_postings));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn spans(ranges: &[(u32, u32)]) -> Vec<Span> {
        let mut spans: Vec<Span> = ranges
            .iter()
            .map(|&(start, end)| Span { start, end })
            .collect();
        spans.sort_unstable();
        spans.dedup();
        spans
    }

    /// Every pairing under the rules of `near_spans`, then the shortest one per start.
    fn all_pairs(left: &[Span], right: &[Span], distance: ProximityDistance) -> Vec<Span> {
        let gap = distance.distance() as i64;
        let follows = |a: Span, b: Span| {
            (b.start >= a.end && b.start as i64 - a.end as i64 <= gap) || (a.is_token() && a == b)
        };
        let near = |a: Span, b: Span| a.start.max(b.start) as i64 - a.end.min(b.end) as i64 <= gap;
        let mut out = Vec::new();
        for &l in left {
            for &r in right {
                let pairs = if distance.in_order() {
                    follows(l, r)
                } else {
                    near(l, r)
                };
                if pairs {
                    out.push(Span {
                        start: l.start.min(r.start),
                        end: l.end.max(r.end),
                    });
                }
            }
        }
        out.sort_unstable();
        out.dedup_by_key(|span| span.start);
        out
    }

    fn check(left: &[Span], right: &[Span]) {
        for gap in 0..6 {
            for distance in [
                ProximityDistance::InOrder(gap),
                ProximityDistance::AnyOrder(gap),
            ] {
                let mut out = Vec::new();
                near_spans(left, right, distance, false, &mut out);
                assert_eq!(
                    out,
                    all_pairs(left, right, distance),
                    "{left:?} {right:?} {distance:?}"
                );
                let mut first = Vec::new();
                near_spans(left, right, distance, true, &mut first);
                assert_eq!(
                    first.len(),
                    out.len().min(1),
                    "{left:?} {right:?} {distance:?}"
                );
            }
        }
    }

    fn near(left: &[(u32, u32)], right: &[(u32, u32)], distance: ProximityDistance) -> Vec<Span> {
        let mut out = Vec::new();
        near_spans(&spans(left), &spans(right), distance, false, &mut out);
        out
    }

    #[test]
    fn near_spans_pairs_contained_and_overlapping_spans_in_any_order() {
        use ProximityDistance::*;
        // `('a' ##> 3 ##> 'b') ## 100 ## 'c'` on `a c b`
        assert_eq!(near(&[(0, 3)], &[(1, 2)], AnyOrder(100)), spans(&[(0, 3)]));
        assert_eq!(near(&[(1, 2)], &[(0, 3)], AnyOrder(0)), spans(&[(0, 3)]));
        // `('a' ##> 1 ##> 'c') ## 100 ## ('b' ##> 1 ##> 'd')` on `a b c d`
        assert_eq!(near(&[(0, 3)], &[(1, 4)], AnyOrder(100)), spans(&[(0, 4)]));
        // `('a' ##> 3 ##> 'b') ## 0 ## 'c'` on `a b x c d`: one token between
        assert_eq!(near(&[(0, 2)], &[(3, 4)], AnyOrder(0)), spans(&[]));
        // `'a' ## 0 ## 'a'` on `a`
        assert_eq!(near(&[(0, 1)], &[(0, 1)], AnyOrder(0)), spans(&[(0, 1)]));
        // `('a' ##> 5 ##> 'b') ## 0 ## 'c'` on `c a a x b`: `a(1) … b` touches `c`
        assert_eq!(
            near(&[(1, 5), (2, 5)], &[(0, 1)], AnyOrder(0)),
            spans(&[(0, 5)])
        );
    }

    #[test]
    fn near_spans_follows_the_end_in_order() {
        use ProximityDistance::*;
        // `'a' ##> 0 ##> 'a'` on `a`: two single tokens may share their position
        assert_eq!(near(&[(0, 1)], &[(0, 1)], InOrder(0)), spans(&[(0, 1)]));
        // `('a' ##> 1 ##> 'b') ##> 0 ##> 'c'` on `a c b`: `c` is inside, not after
        assert_eq!(near(&[(0, 3)], &[(1, 2)], InOrder(0)), spans(&[]));
        // `('a' ##> 0 ##> 'b') ##> 0 ##> 'b'` on `a b`: the last `b` is not reused
        assert_eq!(near(&[(0, 2)], &[(1, 2)], InOrder(0)), spans(&[]));
        assert_eq!(near(&[(0, 2)], &[(2, 3)], InOrder(0)), spans(&[(0, 3)]));
    }

    #[test]
    fn near_spans_keeps_the_shortest_pairing_per_start() {
        // `a b` repeated
        let a = spans(&[(0, 1), (2, 3), (4, 5), (6, 7)]);
        let b = spans(&[(1, 2), (3, 4), (5, 6), (7, 8)]);
        check(&a, &b);
        check(&b, &a);
        // same position, overlapping and nested spans, as a union can hold
        let nested = spans(&[(0, 1), (0, 3), (2, 3), (2, 6), (4, 5), (9, 10)]);
        let terms = spans(&[(0, 1), (1, 2), (3, 4), (5, 6), (8, 9), (12, 13)]);
        check(&nested, &terms);
        check(&terms, &nested);
        check(&nested, &nested);
        check(&a, &[]);
        check(&[], &a);
    }

    proptest! {
        #[test]
        fn near_spans_matches_every_pairing(
            left in prop::collection::vec((0u32..12, 1u32..5), 0..8),
            right in prop::collection::vec((0u32..12, 1u32..5), 0..8),
        ) {
            let to_spans = |ranges: Vec<(u32, u32)>| {
                spans(&ranges.into_iter().map(|(start, len)| (start, start + len)).collect::<Vec<_>>())
            };
            check(&to_spans(left), &to_spans(right));
        }
    }

    #[test]
    fn near_spans_bounds_the_pairings() {
        let n = 6000;
        let a = (0..n).map(|i| (2 * i, 2 * i + 1)).collect::<Vec<_>>();
        let b = (0..n).map(|i| (2 * i + 1, 2 * i + 2)).collect::<Vec<_>>();
        // every position but the last `b` leads one pairing
        let out = near(&a, &b, ProximityDistance::AnyOrder(2 * n));
        assert_eq!(out.len(), 2 * n as usize - 1);
    }

    #[test]
    fn near_spans_stays_fast_on_long_and_nested_spans() {
        // `n` tokens, a long span over all of them, and nested spans whose ends are not sorted
        let n = 40000;
        let tokens = (0..n).map(|i| (i, i + 1)).collect::<Vec<_>>();
        let mut nested = (0..n).map(|i| (i, i + 1 + (i % 7) * 3)).collect::<Vec<_>>();
        nested.push((0, n + 1));
        assert_eq!(
            near(&nested, &tokens, ProximityDistance::AnyOrder(n)).len(),
            n as usize
        );
        for distance in [
            ProximityDistance::AnyOrder(n),
            ProximityDistance::InOrder(n),
        ] {
            near(&nested, &tokens, distance);
            near(&tokens, &nested, distance);
        }
    }
}
