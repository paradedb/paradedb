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
/// current document. Like any tantivy docset, it is built on its first document.
pub enum SpanSource {
    Terms {
        postings: SimpleUnion<Box<dyn Postings>>,
        positions: Vec<u32>,
        spans: Vec<Span>,
        spans_doc: DocId,
    },
    Union {
        sources: Vec<SpanSource>,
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
        doc: DocId,
        spans: Vec<Span>,
        /// Scratch space of [`near_spans`].
        ends: MinEnds,
    },
    /// The spans of `include` that no span of `exclude` reaches: see [`not_spans`].
    Not {
        include: Box<SpanSource>,
        /// Only sought on the documents of `include`.
        exclude: Box<SpanSource>,
        pre: i64,
        post: i64,
        first_only: bool,
        doc: DocId,
        spans: Vec<Span>,
        /// Scratch space of [`not_spans`].
        reach: Vec<(u32, u32)>,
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
                        doc: min_doc(&sources),
                        sources,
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
                if left.doc() == TERMINATED {
                    return Ok(left);
                }
                let right = build(right)?;
                if right.doc() == TERMINATED {
                    return Ok(right);
                }
                let mut near = SpanSource::Near {
                    left: Box::new(left),
                    right: Box::new(right),
                    distance: *distance,
                    first_only,
                    max_doc: reader.max_doc(),
                    doc: TERMINATED,
                    spans: Vec::new(),
                    ends: MinEnds::default(),
                };
                near.align();
                near
            }
            ProximityClause::Not {
                include,
                exclude,
                pre_distance,
                post_distance,
            } => {
                // `exclude` is only read on a segment where `include` matches.
                let mut include = build(include)?;
                if include.doc() == TERMINATED {
                    return Ok(include);
                }
                let exclude = build(exclude)?;
                if exclude.doc() == TERMINATED {
                    include.set_first_only(first_only);
                    return Ok(include);
                }
                let mut not = SpanSource::Not {
                    include: Box::new(include),
                    exclude: Box::new(exclude),
                    pre: window(*pre_distance),
                    post: window(*post_distance),
                    first_only,
                    doc: TERMINATED,
                    spans: Vec::new(),
                    reach: Vec::new(),
                };
                not.align();
                not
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

    /// Lets a `Near` or a `Not` that stands in for its parent stop at its first span.
    fn set_first_only(&mut self, value: bool) {
        if let SpanSource::Near { first_only, .. } | SpanSource::Not { first_only, .. } = self {
            *first_only = value;
        }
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
            SpanSource::Near { spans, .. } | SpanSource::Not { spans, .. } => spans,
        }
    }

    /// Moves a `Near` or a `Not` forward to the first document, at or after the current ones of
    /// its children, that has at least one span.
    fn align(&mut self) -> DocId {
        match self {
            SpanSource::Near {
                left,
                right,
                distance,
                first_only,
                doc,
                spans,
                ends,
                ..
            } => loop {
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
                        near_spans(
                            left.spans(),
                            right.spans(),
                            *distance,
                            *first_only,
                            ends,
                            spans,
                        );
                        if !spans.is_empty() {
                            *doc = l;
                            return l;
                        }
                        left.advance();
                    }
                }
            },
            SpanSource::Not {
                include,
                exclude,
                pre,
                post,
                first_only,
                doc,
                spans,
                reach,
                ..
            } => loop {
                let current = include.doc();
                if current == TERMINATED {
                    *doc = TERMINATED;
                    spans.clear();
                    return TERMINATED;
                }
                // Seeking keeps `exclude` where it is when it is already past.
                let excluded: &[Span] = if exclude.seek(current) == current {
                    exclude.spans()
                } else {
                    &[]
                };
                not_spans(
                    include.spans(),
                    excluded,
                    *pre,
                    *post,
                    *first_only,
                    reach,
                    spans,
                );
                if !spans.is_empty() {
                    *doc = current;
                    return current;
                }
                include.advance();
            },
            _ => self.doc(),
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
            SpanSource::Not { include, .. } => include.fieldnorm_id(),
        }
    }
}

impl DocSet for SpanSource {
    fn advance(&mut self) -> DocId {
        match self {
            SpanSource::Terms { postings, .. } => postings.advance(),
            SpanSource::Union { sources, doc, .. } => {
                let current = *doc;
                for source in sources.iter_mut().filter(|source| source.doc() == current) {
                    source.advance();
                }
                *doc = min_doc(sources);
                *doc
            }
            SpanSource::Near { left: lead, .. } | SpanSource::Not { include: lead, .. } => {
                lead.advance();
                self.align()
            }
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc() >= target {
            return self.doc();
        }
        match self {
            SpanSource::Terms { postings, .. } => postings.seek(target),
            SpanSource::Union { sources, doc, .. } => {
                for source in sources.iter_mut() {
                    source.seek(target);
                }
                *doc = min_doc(sources);
                *doc
            }
            SpanSource::Near { left: lead, .. } | SpanSource::Not { include: lead, .. } => {
                lead.seek(target);
                self.align()
            }
        }
    }

    fn doc(&self) -> DocId {
        match self {
            SpanSource::Terms { postings, .. } => postings.doc(),
            SpanSource::Union { doc, .. }
            | SpanSource::Near { doc, .. }
            | SpanSource::Not { doc, .. } => *doc,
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
            SpanSource::Not { include, .. } => include.size_hint(),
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
    ends: &mut MinEnds,
    out: &mut Vec<Span>,
) {
    out.clear();
    let (gap, strict) = (distance.distance(), distance.in_order());
    pair(left, right, gap, strict, first_only, ends, out);
    if !strict && !(first_only && !out.is_empty()) {
        pair(right, left, gap, false, first_only, ends, out);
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
    ends: &mut MinEnds,
    out: &mut Vec<Span>,
) {
    if then.is_empty() {
        return;
    }
    ends.build(then);
    for &a in first {
        let paired = if strict && a.is_token() && then.binary_search(&a).is_ok() {
            Some(a)
        } else {
            let lowest = if strict { a.end } else { a.start };
            let highest = a.end as u64 + gap as u64;
            let from = then.partition_point(|b| b.start < lowest);
            let to = then.partition_point(|b| b.start as u64 <= highest);
            ends.min(then, from, to).map(|end| Span {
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

/// The tokens an exclusion may leave between itself and a match: `-1` when it must overlap.
fn window(distance: Option<u32>) -> i64 {
    distance.map_or(-1, i64::from)
}

/// Keeps the spans of `include` that no span of `exclude` reaches: an exclusion reaches a span
/// when it ends at most `pre` tokens before it and starts at most `post` tokens after it.
///
/// `reach` holds each exclusion start with the furthest end of the exclusions up to it, so the
/// exclusions starting early enough are a prefix whose furthest end decides.
fn not_spans(
    include: &[Span],
    exclude: &[Span],
    pre: i64,
    post: i64,
    first_only: bool,
    reach: &mut Vec<(u32, u32)>,
    out: &mut Vec<Span>,
) {
    out.clear();
    reach.clear();
    let mut end = 0;
    reach.extend(exclude.iter().map(|exclusion| {
        end = end.max(exclusion.end);
        (exclusion.start, end)
    }));
    let survives = |span: &Span| {
        let starting = reach.partition_point(|&(start, _)| start as i64 <= span.end as i64 + post);
        starting == 0 || (reach[starting - 1].1 as i64) < span.start as i64 - pre
    };
    if first_only {
        out.extend(include.iter().copied().find(survives));
    } else {
        out.extend(include.iter().copied().filter(survives));
    }
}

/// Range minimum of the ends of spans sorted by start.
///
/// When the ends are sorted too, as they are for single tokens, the minimum is the first end;
/// otherwise a sparse table answers each range in constant time. Its buffers are kept from one
/// document to the next.
#[derive(Default)]
pub struct MinEnds {
    /// `table[k][i]` is the smallest end of `spans[i..i + 2^k]`, for `k < levels`.
    table: Vec<Vec<u32>>,
    /// The levels built for the current spans; `0` when their ends are sorted.
    levels: usize,
}

impl MinEnds {
    fn build(&mut self, spans: &[Span]) {
        self.levels = 0;
        if spans.windows(2).all(|w| w[0].end <= w[1].end) {
            return;
        }
        let mut width = 1;
        loop {
            if self.table.len() == self.levels {
                self.table.push(Vec::new());
            }
            let (built, rest) = self.table.split_at_mut(self.levels);
            let next = &mut rest[0];
            next.clear();
            match built.last() {
                None => next.extend(spans.iter().map(|span| span.end)),
                Some(previous) => {
                    next.extend(
                        (0..=spans.len() - width).map(|i| previous[i].min(previous[i + width / 2])),
                    );
                }
            }
            self.levels += 1;
            if 2 * width > spans.len() {
                return;
            }
            width *= 2;
        }
    }

    /// The smallest end of `spans[from..to]`, if not empty, for the spans last built.
    fn min(&self, spans: &[Span], from: usize, to: usize) -> Option<u32> {
        if from >= to {
            return None;
        }
        if self.levels == 0 {
            return Some(spans[from].end);
        }
        let k = (to - from).ilog2() as usize;
        Some(self.table[k][from].min(self.table[k][to - (1 << k)]))
    }
}

/// A clause evaluated on a single document whose tokens are in memory: the spans of each node,
/// as a [`SpanSource`] finds them on the index.
pub struct SpanTree<'a> {
    clause: &'a ProximityClause,
    spans: Vec<Span>,
    /// One tree per operand: `left` then `right`, every clause of a union, `include` then
    /// `exclude`. Empty for a leaf, and for an operand left unevaluated because the clause
    /// cannot match.
    operands: Vec<SpanTree<'a>>,
}

impl<'a> SpanTree<'a> {
    /// Evaluates `clause`, with `positions` giving the sorted positions a `Term` or `Regex` leaf
    /// matches.
    pub fn evaluate(
        clause: &'a ProximityClause,
        positions: &mut dyn FnMut(&ProximityClause) -> Vec<u32>,
    ) -> Self {
        let mut operands = Vec::new();
        let spans = match clause {
            ProximityClause::Uninitialized => Vec::new(),
            ProximityClause::Term(_) | ProximityClause::Regex { .. } => positions(clause)
                .into_iter()
                .map(|p| Span {
                    start: p,
                    end: p + 1,
                })
                .collect(),
            ProximityClause::Clauses(clauses) => {
                operands.extend(clauses.iter().map(|c| Self::evaluate(c, positions)));
                let mut spans: Vec<Span> = operands
                    .iter()
                    .flat_map(|operand| operand.spans.iter().copied())
                    .collect();
                spans.sort_unstable();
                spans.dedup();
                spans
            }
            ProximityClause::Proximity {
                left,
                distance,
                right,
            } => {
                let left = Self::evaluate(left, positions);
                let mut spans = Vec::new();
                if !left.spans.is_empty() {
                    let right = Self::evaluate(right, positions);
                    near_spans(
                        &left.spans,
                        &right.spans,
                        *distance,
                        false,
                        &mut MinEnds::default(),
                        &mut spans,
                    );
                    operands.extend([left, right]);
                }
                spans
            }
            ProximityClause::Not {
                include,
                exclude,
                pre_distance,
                post_distance,
            } => {
                let include = Self::evaluate(include, positions);
                let mut spans = Vec::new();
                if !include.spans.is_empty() {
                    let exclude = Self::evaluate(exclude, positions);
                    not_spans(
                        &include.spans,
                        &exclude.spans,
                        window(*pre_distance),
                        window(*post_distance),
                        false,
                        &mut Vec::new(),
                        &mut spans,
                    );
                    operands.extend([include, exclude]);
                }
                spans
            }
        };
        Self {
            clause,
            spans,
            operands,
        }
    }

    /// The spans of the clause, sorted and deduplicated.
    #[cfg(test)]
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// Adds to `out` the position of each leaf token that takes part in a match of the clause,
    /// with the `Term` or `Regex` leaf that matched it: n-grams of other leaves share positions.
    pub fn matched_leaves(&self, out: &mut Vec<(&'a ProximityClause, u32)>) {
        self.collect(&self.spans, out);
    }

    /// Adds the leaf tokens that take part in the spans `kept` of this node, a sorted subset of
    /// its own. A span of a union or a `Not` is a span of one of its operands; a span of a
    /// `Near` is the envelope of the pairs that make it.
    fn collect(&self, kept: &[Span], out: &mut Vec<(&'a ProximityClause, u32)>) {
        if kept.is_empty() {
            return;
        }
        match self.clause {
            ProximityClause::Uninitialized => {}
            ProximityClause::Term(_) | ProximityClause::Regex { .. } => {
                out.extend(kept.iter().map(|span| (self.clause, span.start)))
            }
            ProximityClause::Clauses(_) => {
                for operand in &self.operands {
                    operand.collect(&intersect(&operand.spans, kept), out);
                }
            }
            ProximityClause::Not { .. } => {
                // the exclusion takes no part in a match
                if let Some(include) = self.operands.first() {
                    include.collect(kept, out);
                }
            }
            ProximityClause::Proximity { distance, .. } => {
                if let [left, right] = &self.operands[..] {
                    let (left_kept, right_kept) =
                        pairs_of(&left.spans, &right.spans, *distance, kept);
                    left.collect(&left_kept, out);
                    right.collect(&right_kept, out);
                }
            }
        }
    }
}

/// The spans present in both sorted lists.
fn intersect(spans: &[Span], kept: &[Span]) -> Vec<Span> {
    spans
        .iter()
        .copied()
        .filter(|span| kept.binary_search(span).is_ok())
        .collect()
}

/// The spans of `left` and of `right` that pair under `distance` into one of the spans `kept`,
/// sorted. Each kept span is one that `near_spans` found from `left` and `right`.
///
/// A pairing covers both of its spans, so one of them, the lead, starts where the kept span
/// starts, and the other lies inside it and ends where it ends, unless the lead does. In order,
/// the right span never leads, as it starts at or after the end of the left one, or is the same
/// single token. The partners of a lead are gathered as ranges by [`Partners`], so that a span
/// shared by many kept spans is not visited once per kept span.
fn pairs_of(
    left: &[Span],
    right: &[Span],
    distance: ProximityDistance,
    kept: &[Span],
) -> (Vec<Span>, Vec<Span>) {
    let any_order = !distance.in_order();
    let gap = distance.distance();
    let mut rights = Partners::new(right, any_order);
    let mut lefts = any_order.then(|| Partners::new(left, true));
    let (mut left_kept, mut right_kept) = (Vec::new(), Vec::new());
    for &k in kept {
        for &a in starting_at(left, k.start) {
            // in order, the right span starts at or after the end of the left one
            let from = if any_order { k.start } else { a.end };
            if rights.add(a, k, from, gap) {
                left_kept.push(a);
            } else if !any_order && a == k && a.is_token() && right.binary_search(&a).is_ok() {
                // two single tokens that share their position
                left_kept.push(a);
                right_kept.push(a);
            }
        }
        if let Some(lefts) = &mut lefts {
            for &b in starting_at(right, k.start) {
                if lefts.add(b, k, k.start, gap) {
                    right_kept.push(b);
                }
            }
        }
    }
    left_kept.extend(lefts.map(Partners::kept).unwrap_or_default());
    right_kept.extend(rights.kept());
    for spans in [&mut left_kept, &mut right_kept] {
        spans.sort_unstable();
        spans.dedup();
    }
    (left_kept, right_kept)
}

/// The spans, sorted by start, that start at `start`.
fn starting_at(spans: &[Span], start: u32) -> &[Span] {
    let from = spans.partition_point(|span| span.start < start);
    let to = spans.partition_point(|span| span.start <= start);
    &spans[from..to]
}

/// The spans of one operand of a `Near` that pair with a lead of the other operand, recorded
/// lead by lead and resolved at once.
///
/// A partner ends where the kept span ends, unless the lead does: those partners are a range
/// of the spans sorted by end. When the lead fills the kept span, in any order, every span
/// inside it pairs, as they overlap: the kept span is recorded as a container. It holds one,
/// the other operand of the pairing that made it.
struct Partners<'s> {
    by_start: &'s [Span],
    by_end: Vec<Span>,
    /// `+1` where a range of `by_end` starts, `-1` where it ends.
    ranges: Vec<i32>,
    /// Sorted by start.
    containers: Vec<Span>,
    /// Whether a lead that fills its kept span pairs with the spans inside it.
    contained: bool,
}

impl<'s> Partners<'s> {
    fn new(by_start: &'s [Span], contained: bool) -> Self {
        let mut by_end = by_start.to_vec();
        by_end.sort_unstable_by_key(|span| (span.end, span.start));
        Self {
            by_start,
            ranges: vec![0; by_end.len() + 1],
            by_end,
            containers: Vec::new(),
            contained,
        }
    }

    /// Records the partners of `lead`, which starts where `k` starts, into `k`: the spans
    /// ending where `k` ends that start in `[from, lead.end + gap]`, or every span inside `k`
    /// when `lead` fills it. Whether there is one.
    fn add(&mut self, lead: Span, k: Span, from: u32, gap: u32) -> bool {
        if lead.end > k.end {
            return false;
        }
        if lead.end == k.end {
            if self.contained && self.containers.last() != Some(&k) {
                self.containers.push(k);
            }
            return self.contained;
        }
        let until = lead.end as u64 + gap as u64;
        let first = self
            .by_end
            .partition_point(|span| (span.end, span.start) < (k.end, from));
        let last = self.by_end.partition_point(|span| {
            span.end < k.end || (span.end == k.end && span.start as u64 <= until)
        });
        if first >= last {
            return false;
        }
        self.ranges[first] += 1;
        self.ranges[last] -= 1;
        true
    }

    /// Every span recorded as a partner, in no order.
    fn kept(self) -> Vec<Span> {
        let mut depth = 0;
        let mut kept: Vec<Span> = self
            .by_end
            .iter()
            .zip(&self.ranges)
            .filter_map(|(&span, &delta)| {
                depth += delta;
                (depth > 0).then_some(span)
            })
            .collect();
        // each container with the furthest end of the containers up to it
        let mut end = 0;
        let reach: Vec<(u32, u32)> = self
            .containers
            .iter()
            .map(|container| {
                end = end.max(container.end);
                (container.start, end)
            })
            .collect();
        kept.extend(self.by_start.iter().copied().filter(|span| {
            let before = reach.partition_point(|&(start, _)| start <= span.start);
            before > 0 && reach[before - 1].1 >= span.end
        }));
        kept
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
        let term = Term::from_field_text(field, &term);
        if let Some(segment_postings) =
            inverted_index.read_postings(&term, IndexRecordOption::WithFreqsAndPositions)?
        {
            postings.push(Box::new(segment_postings));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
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

    /// Whether `a` and `b` pair under the rules of `near_spans`.
    fn pairs(a: Span, b: Span, distance: ProximityDistance) -> bool {
        let gap = distance.distance() as i64;
        if distance.in_order() {
            (b.start >= a.end && b.start as i64 - a.end as i64 <= gap) || (a.is_token() && a == b)
        } else {
            a.start.max(b.start) as i64 - a.end.min(b.end) as i64 <= gap
        }
    }

    fn envelope(a: Span, b: Span) -> Span {
        Span {
            start: a.start.min(b.start),
            end: a.end.max(b.end),
        }
    }

    /// Every pairing, then the shortest one per start.
    fn all_pairs(left: &[Span], right: &[Span], distance: ProximityDistance) -> Vec<Span> {
        let mut out = Vec::new();
        for &a in left {
            for &b in right {
                if pairs(a, b, distance) {
                    out.push(envelope(a, b));
                }
            }
        }
        out.sort_unstable();
        out.dedup_by_key(|span| span.start);
        out
    }

    /// The spans of `left` and `right` of every pairing whose envelope is one of `kept`.
    fn all_pairs_of(
        left: &[Span],
        right: &[Span],
        distance: ProximityDistance,
        kept: &[Span],
    ) -> (Vec<Span>, Vec<Span>) {
        let (mut left_kept, mut right_kept) = (Vec::new(), Vec::new());
        for &a in left {
            for &b in right {
                if pairs(a, b, distance) && kept.binary_search(&envelope(a, b)).is_ok() {
                    left_kept.push(a);
                    right_kept.push(b);
                }
            }
        }
        for spans in [&mut left_kept, &mut right_kept] {
            spans.sort_unstable();
            spans.dedup();
        }
        (left_kept, right_kept)
    }

    /// Checks `near_spans`, and `pairs_of` on all of its spans and on two halves of them, as an
    /// outer clause keeps some.
    fn check(left: &[Span], right: &[Span]) {
        // one scratch space for every call, as a source keeps it from one document to the next
        let mut ends = MinEnds::default();
        for gap in 0..6 {
            for distance in [
                ProximityDistance::InOrder(gap),
                ProximityDistance::AnyOrder(gap),
            ] {
                let mut out = Vec::new();
                near_spans(left, right, distance, false, &mut ends, &mut out);
                assert_eq!(
                    out,
                    all_pairs(left, right, distance),
                    "{left:?} {right:?} {distance:?}"
                );
                let mut first = Vec::new();
                near_spans(left, right, distance, true, &mut ends, &mut first);
                assert_eq!(
                    first.len(),
                    out.len().min(1),
                    "{left:?} {right:?} {distance:?}"
                );
                let even = out.iter().copied().step_by(2).collect();
                let odd = out.iter().copied().skip(1).step_by(2).collect();
                for kept in [out, even, odd] {
                    assert_eq!(
                        pairs_of(left, right, distance, &kept),
                        all_pairs_of(left, right, distance, &kept),
                        "{left:?} {right:?} {distance:?} {kept:?}"
                    );
                }
            }
        }
    }

    fn near(left: &[(u32, u32)], right: &[(u32, u32)], distance: ProximityDistance) -> Vec<Span> {
        let mut out = Vec::new();
        near_spans(
            &spans(left),
            &spans(right),
            distance,
            false,
            &mut MinEnds::default(),
            &mut out,
        );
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

    /// Up to 8 sorted spans of 1 to 4 tokens, starting before 12.
    fn arbitrary_spans() -> impl Strategy<Value = Vec<Span>> {
        prop::collection::vec((0u32..12, 1u32..5), 0..8).prop_map(|ranges| {
            spans(
                &ranges
                    .into_iter()
                    .map(|(start, len)| (start, start + len))
                    .collect::<Vec<_>>(),
            )
        })
    }

    proptest! {
        #[test]
        fn near_spans_matches_every_pairing(
            left in arbitrary_spans(),
            right in arbitrary_spans(),
        ) {
            check(&left, &right);
        }
    }

    /// The spans of `include` that no exclusion reaches, checking every exclusion.
    fn all_survivors(include: &[Span], exclude: &[Span], pre: i64, post: i64) -> Vec<Span> {
        include
            .iter()
            .copied()
            .filter(|s| {
                !exclude.iter().any(|e| {
                    e.start as i64 <= s.end as i64 + post && e.end as i64 >= s.start as i64 - pre
                })
            })
            .collect()
    }

    fn not(include: &[(u32, u32)], exclude: &[(u32, u32)], pre: i64, post: i64) -> Vec<Span> {
        let mut out = Vec::new();
        not_spans(
            &spans(include),
            &spans(exclude),
            pre,
            post,
            false,
            &mut Vec::new(),
            &mut out,
        );
        out
    }

    fn check_not(include: &[Span], exclude: &[Span]) {
        for pre in -1..4 {
            for post in -1..4 {
                let (mut out, mut first) = (Vec::new(), Vec::new());
                not_spans(
                    include,
                    exclude,
                    pre,
                    post,
                    false,
                    &mut Vec::new(),
                    &mut out,
                );
                assert_eq!(
                    out,
                    all_survivors(include, exclude, pre, post),
                    "{include:?} {exclude:?} {pre} {post}"
                );
                not_spans(
                    include,
                    exclude,
                    pre,
                    post,
                    true,
                    &mut Vec::new(),
                    &mut first,
                );
                assert_eq!(first, out.first().copied().into_iter().collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn not_spans_measures_the_windows_from_the_ends() {
        // `timeout` after `no more`: overlap only, then adjacent, then one token between
        assert_eq!(not(&[(2, 3)], &[(0, 2)], -1, -1), spans(&[(2, 3)]));
        assert_eq!(not(&[(2, 3)], &[(0, 2)], 0, -1), spans(&[]));
        assert_eq!(not(&[(3, 4)], &[(0, 2)], 0, -1), spans(&[(3, 4)]));
        assert_eq!(not(&[(3, 4)], &[(0, 2)], 1, -1), spans(&[]));
        // `pre` only looks back, `post` only ahead
        assert_eq!(not(&[(0, 1)], &[(1, 2)], 5, -1), spans(&[(0, 1)]));
        assert_eq!(not(&[(0, 1)], &[(1, 2)], -1, 0), spans(&[]));
        // an exclusion containing the match removes it
        assert_eq!(not(&[(4, 5)], &[(0, 9)], -1, -1), spans(&[]));
        // `red ## 1 ## shoes` on `shoes not red shoes`: `not` removes one pairing only
        assert_eq!(not(&[(0, 3), (2, 4)], &[(1, 2)], -1, -1), spans(&[(2, 4)]));
    }

    #[test]
    fn not_spans_matches_every_exclusion() {
        let nested = spans(&[(0, 1), (0, 3), (2, 3), (2, 6), (4, 5), (9, 10)]);
        let terms = spans(&[(0, 1), (1, 2), (3, 4), (5, 6), (8, 9), (12, 13)]);
        check_not(&nested, &terms);
        check_not(&terms, &nested);
        check_not(&terms, &[]);
        check_not(&[], &terms);
    }

    proptest! {
        #[test]
        fn not_spans_matches_a_scan_of_every_exclusion(
            include in arbitrary_spans(),
            exclude in arbitrary_spans(),
        ) {
            check_not(&include, &exclude);
        }
    }

    pub(in crate::query::proximity) const WORDS: [&str; 4] = ["a", "b", "c", "d"];

    /// Clauses over `WORDS`, nested up to 3 levels, with a regex capped to one expansion.
    pub(in crate::query::proximity) fn arbitrary_clause() -> impl Strategy<Value = ProximityClause>
    {
        let leaf = prop_oneof![
            4 => (0..WORDS.len()).prop_map(|i| ProximityClause::Term(WORDS[i].to_string())),
            1 => Just(ProximityClause::Regex {
                pattern: crate::api::Regex::new("[cd]").unwrap(),
                max_expansions: 1,
            }),
        ];
        leaf.prop_recursive(3, 12, 3, |inner| {
            prop_oneof![
                (inner.clone(), any::<bool>(), 0u32..4, inner.clone()).prop_map(
                    |(left, in_order, gap, right)| ProximityClause::Proximity {
                        left: Box::new(left),
                        distance: if in_order {
                            ProximityDistance::InOrder(gap)
                        } else {
                            ProximityDistance::AnyOrder(gap)
                        },
                        right: Box::new(right),
                    }
                ),
                prop::collection::vec(inner.clone(), 1..3).prop_map(ProximityClause::Clauses),
                (
                    inner.clone(),
                    inner,
                    prop::option::of(0u32..3),
                    prop::option::of(0u32..3)
                )
                    .prop_map(|(include, exclude, pre, post)| {
                        ProximityClause::Not {
                            include: Box::new(include),
                            exclude: Box::new(exclude),
                            pre_distance: pre,
                            post_distance: post,
                        }
                    }),
            ]
        })
    }

    /// Up to 8 documents of 1 to 12 words of `WORDS`.
    fn arbitrary_documents() -> impl Strategy<Value = Vec<Vec<&'static str>>> {
        prop::collection::vec(
            prop::collection::vec(prop::sample::select(&WORDS[..]), 1..12),
            1..8,
        )
    }

    /// A one-segment index in RAM of a text field, tokenized by `analyzer` or as `TEXT`: one
    /// document per row, one value per string.
    pub(in crate::query::proximity) fn ram_index(
        rows: &[Vec<String>],
        analyzer: Option<tantivy::tokenizer::TextAnalyzer>,
    ) -> (tantivy::Index, Field) {
        use tantivy::schema::{IndexRecordOption, Schema, TEXT, TextFieldIndexing, TextOptions};
        use tantivy::{Index, TantivyDocument};

        let mut schema = Schema::builder();
        let options = match analyzer {
            Some(_) => TextOptions::default().set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer("custom")
                    .set_index_option(IndexRecordOption::WithFreqsAndPositions),
            ),
            None => TEXT,
        };
        let field = schema.add_text_field("body", options);
        let index = Index::create_in_ram(schema.build());
        if let Some(analyzer) = analyzer {
            index.tokenizers().register("custom", analyzer);
        }
        let mut writer = index
            .writer_with_num_threads::<TantivyDocument>(1, 50_000_000)
            .unwrap();
        for values in rows {
            let mut document = TantivyDocument::new();
            for value in values {
                document.add_text(field, value);
            }
            writer.add_document(document).unwrap();
        }
        writer.commit().unwrap();
        (index, field)
    }

    /// Checks that a [`SpanTree`] finds the spans a [`SpanSource`] finds on the index, document
    /// by document, and that the tokens it keeps are leaf tokens of a matching document.
    fn check_tree(clause: &ProximityClause, documents: &[Vec<&str>]) {
        let rows: Vec<Vec<String>> = documents.iter().map(|w| vec![w.join(" ")]).collect();
        let (index, field) = ram_index(&rows, None);
        let searcher = index.reader().unwrap().searcher();
        let segment = searcher.segment_reader(0);

        let mut source = SpanSource::build(field, segment, clause, false).unwrap();
        for (doc, words) in documents.iter().enumerate() {
            let doc = doc as DocId;
            let indexed = if source.seek(doc) == doc {
                source.spans().to_vec()
            } else {
                Vec::new()
            };
            let terms = |leaf: &ProximityClause| -> Vec<String> {
                leaf.terms(field, Some(segment))
                    .unwrap()
                    .map(|term| term.into_owned())
                    .collect()
            };
            let tree = SpanTree::evaluate(clause, &mut |leaf| {
                let terms = terms(leaf);
                (0..words.len() as u32)
                    .filter(|&p| terms.iter().any(|term| term == words[p as usize]))
                    .collect()
            });
            assert_eq!(tree.spans(), &indexed[..], "{clause:?} on {words:?}");

            let mut matched = Vec::new();
            tree.matched_leaves(&mut matched);
            assert_eq!(
                matched.is_empty(),
                indexed.is_empty(),
                "{clause:?} on {words:?}"
            );
            for (leaf, position) in matched {
                assert!(
                    terms(leaf)
                        .iter()
                        .any(|term| term == words[position as usize]),
                    "{leaf:?} at {position} in {clause:?} on {words:?}"
                );
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]
        #[test]
        fn a_span_tree_matches_as_a_span_source(
            clause in arbitrary_clause(),
            documents in arbitrary_documents(),
        ) {
            check_tree(&clause, &documents);
        }
    }

    /// The leaf positions a [`SpanTree`] keeps for `clause` on `text`, one word per position.
    fn kept(clause: &ProximityClause, text: &str) -> Vec<u32> {
        let words: Vec<&str> = text.split(' ').collect();
        let tree = SpanTree::evaluate(clause, &mut |leaf| match leaf {
            ProximityClause::Term(term) => (0..words.len() as u32)
                .filter(|&p| words[p as usize] == term)
                .collect(),
            _ => Vec::new(),
        });
        let mut matched = Vec::new();
        tree.matched_leaves(&mut matched);
        let mut matched: Vec<u32> = matched.into_iter().map(|(_, position)| position).collect();
        matched.sort_unstable();
        matched.dedup();
        matched
    }

    fn term(text: &str) -> ProximityClause {
        ProximityClause::Term(text.to_string())
    }

    fn proximity(
        left: ProximityClause,
        distance: ProximityDistance,
        right: ProximityClause,
    ) -> ProximityClause {
        ProximityClause::Proximity {
            left: Box::new(left),
            distance,
            right: Box::new(right),
        }
    }

    #[test]
    fn a_span_tree_keeps_the_tokens_of_a_pairing_only() {
        use ProximityDistance::*;
        // `('a' ##>3##> 'b') ##>0##> 'c'` on `a c x b c`: the first `c` follows nothing
        let clause = proximity(
            proximity(term("a"), InOrder(3), term("b")),
            InOrder(0),
            term("c"),
        );
        assert_eq!(kept(&clause, "a c x b c"), [0, 3, 4]);
        // `pdb.prox_array(('a' ##>2##> 'd'), ('b' ##>0##> 'c')) ##>0##> 'e'` on `a b c d e`
        let clause = proximity(
            ProximityClause::Clauses(vec![
                proximity(term("a"), InOrder(2), term("d")),
                proximity(term("b"), InOrder(0), term("c")),
            ]),
            InOrder(0),
            term("e"),
        );
        assert_eq!(kept(&clause, "a b c d e"), [0, 3, 4]);
        // in any order, the right operand may lead
        let clause = proximity(term("b"), AnyOrder(0), term("a"));
        assert_eq!(kept(&clause, "a b x b"), [0, 1]);
        // a `Not` keeps its `include` only
        let clause = ProximityClause::Not {
            include: Box::new(term("a")),
            exclude: Box::new(term("b")),
            pre_distance: Some(0),
            post_distance: None,
        };
        assert_eq!(kept(&clause, "b a x a"), [3]);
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
            for (left, right) in [(&nested, &tokens), (&tokens, &nested)] {
                let kept = near(left, right, distance);
                pairs_of(&spans(left), &spans(right), distance, &kept);
            }
        }
        // `'a' ##n## 'b'` on `n` times `a` then `b`: every `a` leads a span that ends at `b`
        let b = [(n, n + 1)];
        let kept = near(&tokens, &b, ProximityDistance::AnyOrder(n));
        assert_eq!(kept.len(), n as usize);
        let (left_kept, right_kept) = pairs_of(
            &spans(&tokens),
            &spans(&b),
            ProximityDistance::AnyOrder(n),
            &kept,
        );
        assert_eq!((left_kept.len(), right_kept.len()), (n as usize, 1));
        // `('a' ##>…##> 'z') ##0## 'x'` on `m` times `a`, `m` times `x`, then `z`: each `a … z`
        // span is kept and holds every `x`
        let m = n / 2;
        let a = &tokens[..m as usize];
        let x = (m..2 * m).map(|i| (i, i + 1)).collect::<Vec<_>>();
        let z = [(2 * m, 2 * m + 1)];
        let inner = near(a, &z, ProximityDistance::InOrder(n));
        let inner = inner.iter().map(|s| (s.start, s.end)).collect::<Vec<_>>();
        let kept = near(&inner, &x, ProximityDistance::AnyOrder(0));
        assert_eq!(kept.len(), m as usize);
        let (left_kept, right_kept) = pairs_of(
            &spans(&inner),
            &spans(&x),
            ProximityDistance::AnyOrder(0),
            &kept,
        );
        assert_eq!(
            (left_kept.len(), right_kept.len()),
            (m as usize, m as usize)
        );
    }
}
