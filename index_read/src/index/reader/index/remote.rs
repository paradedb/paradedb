// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{
    MultiSegmentSearchResults, SearchIndexReader, SearchIndexScore, SegmentQueryKind, TopKLimit,
    TopKOffset, TopKSearch, TopKWindow, VectorRouting,
};
use crate::api::{HashMap, HashSet, OrderByFeature, OrderByInfo};
use crate::gucs::{self, WorkMem};
use crate::index::reader::scorer::{DeferredScorer, LazyWeight, ScorerIter};
use crate::postgres::customscan::mpp::interrupt::is_main_thread;
use crate::postgres::heap::VisibilityStats;
use crate::postgres::storage::mvcc::Visibility;
use crate::query::estimate::remote_query;
use anyhow::{Result, bail, ensure};
use fleet::Stats;
use fleet::engine::{Hit, Order, Statistics, open_bitmap};
use fleet::engine::{Operation, Reply};
use fleet::{MAX_FRAME, Request, SearchHandle, configured};
use pgrx::{check_for_interrupts, pg_sys};
use std::sync::Arc;
use tantivy::DocAddress;
use tantivy::index::SegmentId;
use tantivy::{SegmentOrdinal, SegmentReader};

/// Borrowing the reader keeps its segment generation and cleanup lock alive across retries.
pub struct RemoteScan<'a> {
    reader: &'a SearchIndexReader,
    ordinals: Vec<SegmentOrdinal>,
    handle: SearchHandle,
}

impl RemoteScan<'_> {
    pub fn ordinals(&self) -> &[SegmentOrdinal] {
        &self.ordinals
    }

    pub fn finish(
        self,
        stats: Option<&mut VisibilityStats>,
    ) -> Result<Vec<(SegmentOrdinal, Reply)>> {
        let (results, report) = self.handle.finish(check_for_interrupts)?;
        *self.reader.remote_stats.borrow_mut() += report.clone();
        if let Some(stats) = stats {
            let ids = self
                .ordinals
                .iter()
                .map(|&ord| self.reader.searcher.segment_reader(ord).segment_id());
            stats.record_remote(ids, report);
        }
        Ok(self.ordinals.into_iter().zip(results).collect())
    }
}

impl SearchIndexReader {
    pub fn start_remote<'a>(
        &'a self,
        candidates: impl Iterator<Item = (SegmentOrdinal, &'a SegmentReader)>,
        operation: Operation,
    ) -> Result<Option<RemoteScan<'a>>> {
        if !self.can_dispatch() {
            return Ok(None);
        }
        let Some(query) = remote_query(self.query.as_ref()) else {
            return Ok(None);
        };
        let mut ordinals = Vec::new();
        let mut segments = Vec::new();
        for (ordinal, reader) in candidates {
            if let Some(segment) = self.directory.remote_segment(
                reader.segment_id(),
                reader.max_doc(),
                reader.num_deleted_docs(),
            )? {
                ordinals.push(ordinal);
                segments.push(segment);
            }
        }
        if segments.is_empty() {
            return Ok(None);
        }
        let Some(view) =
            (unsafe { Visibility::load(&self.index_rel, pg_sys::GetActiveSnapshot()) })
        else {
            return Ok(None);
        };
        let request = Request {
            schema: serde_json::to_vec(self.searcher.schema())?,
            settings: serde_json::to_vec(self.searcher.index().settings())?,
            query,
            operation,
        };
        let handle = SearchHandle::start(request, segments, view.share(), check_for_interrupts)?;
        Ok(Some(RemoteScan {
            reader: self,
            ordinals,
            handle,
        }))
    }
}

impl SearchIndexReader {
    pub fn remote_stats(&self) -> Stats {
        self.remote_stats.borrow().clone()
    }

    pub(super) fn can_dispatch(&self) -> bool {
        configured() && is_main_thread() && gucs::enable_remote_scan()
    }

    pub(super) fn remote_order(&self, info: &OrderByInfo) -> Option<Order> {
        let direction = info.direction;
        match &info.feature {
            OrderByFeature::Score { .. } if !direction.is_asc() => {
                Statistics::capture(&self.searcher, self.query.as_ref())
                    .ok()
                    .map(Order::Score)
            }
            OrderByFeature::Field { name, .. } if !self.need_scores => Order::field(
                self.searcher.schema(),
                name.as_ref(),
                !direction.is_asc(),
                direction.is_nulls_first(),
            ),
            _ => None,
        }
    }

    pub(super) fn remote_top_k(
        &self,
        ids: &[SegmentId],
        order: Order,
        orderby: &[OrderByInfo],
        window: TopKWindow,
        routing: &VectorRouting,
    ) -> Result<Option<TopKSearch>> {
        let Some(k) = window.limit.0.checked_add(window.offset.0) else {
            return Ok(None);
        };
        let budget = WorkMem::Postgres.bytes();
        if k.saturating_mul(ids.len()).saturating_mul(size_of::<Hit>()) > budget.min(MAX_FRAME) {
            return Ok(None);
        }
        let operation = Operation::TopK {
            limit: u32::try_from(k)?,
            order: order.clone(),
        };
        let candidates = || self.segment_readers_in_segments(ids.iter().copied());
        let Some(remote) = self.start_remote(candidates(), operation)? else {
            return Ok(None);
        };
        let remote_set: HashSet<_> = remote.ordinals().iter().copied().collect();
        let mut local = candidates()
            .filter(|(ord, _)| !remote_set.contains(ord))
            .map(|(_, reader)| (reader.segment_id(), SegmentQueryKind::Unconstrained))
            .peekable();
        let mut ranked = Vec::new();
        if local.peek().is_some() {
            let local_results = self.search_top_k_in_segments_internal(
                local,
                None,
                orderby,
                TopKWindow {
                    limit: TopKLimit(k),
                    offset: TopKOffset(0),
                },
                None,
                None,
                routing,
            );
            let mut columns = HashMap::default();
            for (score, addr) in local_results.results {
                let key = if let Order::Field { name, .. } = &order {
                    let column = columns.entry(addr.segment_ord).or_insert_with(|| {
                        self.searcher
                            .segment_reader(addr.segment_ord)
                            .fast_fields()
                            .u64_lenient(name)
                    });
                    let Some((column, _)) = column.as_ref().ok().and_then(|c| c.as_ref()) else {
                        return Ok(None);
                    };
                    column.first(addr.doc_id)
                } else {
                    None
                };
                ranked.push((
                    addr,
                    Hit {
                        doc: addr.doc_id,
                        ctid: 0,
                        score: score.bm25,
                        key,
                    },
                ));
            }
        }
        for (ord, reply) in remote.finish(None)? {
            let Reply::Hits(hits) = reply else {
                bail!("unexpected top-k response")
            };
            ensure!(hits.len() <= k, "oversized top-k response");
            let max_doc = self.searcher.segment_reader(ord).max_doc();
            let mut seen = HashSet::default();
            for hit in hits {
                ensure!(
                    hit.doc < max_doc && seen.insert(hit.doc),
                    "invalid or duplicate top-k hit"
                );
                ensure!(
                    match order {
                        Order::Score(_) => hit.score.is_finite() && hit.key.is_none(),
                        Order::Field { .. } => hit.score == 0.0,
                    },
                    "invalid top-k sort value"
                );
                ranked.push((DocAddress::new(ord, hit.doc), hit));
            }
        }
        ranked.sort_unstable_by(|(a, x), (b, y)| order.compare(x, y).then_with(|| a.cmp(b)));
        let results = ranked
            .into_iter()
            .skip(window.offset.0)
            .take(window.limit.0)
            .map(|(addr, hit)| (SearchIndexScore::new(hit.score), addr))
            .collect();
        Ok(Some(TopKSearch::new(results, None)))
    }

    /// Only for callers that requested transaction visibility. Raw callers keep
    /// the original search so a hidden row is never removed from a raw result.
    pub fn search_visible(&self) -> Result<MultiSegmentSearchResults> {
        if self.need_scores || !self.can_dispatch() {
            return Ok(self.search());
        }
        let bytes: usize = self
            .candidate_segment_readers()
            .map(|(_, reader)| (reader.max_doc() as usize).div_ceil(8))
            .sum();
        // Both the encoded reply and the opened bitmaps can be live at once.
        if bytes.saturating_mul(2) > WorkMem::Postgres.bytes().min(MAX_FRAME) {
            return Ok(self.search());
        }
        let Some(remote) =
            self.start_remote(self.candidate_segment_readers(), Operation::Bitmap)?
        else {
            return Ok(self.search());
        };
        let mut masks = HashMap::default();
        for (ord, reply) in remote.finish(None)? {
            let Reply::Bitmap(bytes) = reply else {
                bail!("unexpected scan response")
            };
            let bitmap = open_bitmap(bytes, self.searcher.segment_reader(ord).max_doc())?;
            ensure!(
                masks.insert(ord, bitmap).is_none(),
                "duplicate remote segment"
            );
        }
        let weight = Arc::new(LazyWeight::new(self.query(), false, self.searcher.clone()));
        let iterators = self
            .candidate_segment_readers()
            .map(|(ord, reader)| {
                let mut scorer = DeferredScorer::new(Arc::clone(&weight), reader.clone());
                if let Some(mask) = masks.remove(&ord) {
                    scorer.set_matches(mask);
                }
                ScorerIter::new(scorer, ord, reader.clone())
            })
            .collect();
        Ok(MultiSegmentSearchResults {
            searcher: self.searcher.clone(),
            iterators,
            lazy_iterators: None,
            lazy_estimated_rows: None,
        })
    }
}
