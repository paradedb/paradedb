// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Search one immutable segment. A prepared reader contains no query or snapshot state.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use tantivy::aggregation::{
    AggContextParams, AggregationLimitsGuard, DistributedAggregationCollector,
};
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::Column;
use tantivy::directory::OwnedBytes;
use tantivy::fastfield::{AliveBitSet, write_alive_bitset};
use tantivy::query::EnableScoring;
use tantivy::{BitSet, COLLECT_BLOCK_BUFFER_LEN, DocId, Searcher};

use crate::{Request, Segment, Visibility};
use filter::{SegmentFilter, XminReader};
pub use query::{Clause, QueryPlan};

pub mod ctid;
mod directory;
pub mod filter;
#[cfg(any(test, feature = "fixtures"))]
pub mod fixtures;
mod query;
mod top_k;
pub use top_k::{Hit, Order, Statistics};

const CTID_FIELD_NAME: &str = "ctid";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Operation {
    Count,
    TopK {
        limit: u32,
        order: Order,
    },
    Scan {
        after: Option<DocId>,
        limit: u32,
    },
    Aggregate {
        #[serde(with = "serde_bytes")]
        aggregations: Vec<u8>,
        memory_limit: u64,
        bucket_limit: u32,
    },
    Bitmap,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Reply {
    Count(u64),
    Hits(Vec<Hit>),
    Aggregate(#[serde(with = "serde_bytes")] Vec<u8>),
    Bitmap(#[serde(with = "serde_bytes")] Vec<u8>),
}

fn bitmap_len(max_doc: u32) -> usize {
    size_of::<u32>() + max_doc.div_ceil(u64::BITS) as usize * size_of::<u64>()
}

/// Validate the document space and padding before exposing any IDs to an index reader.
pub fn open_bitmap(bytes: Vec<u8>, max_doc: u32) -> Result<AliveBitSet> {
    ensure!(
        bytes.len() == bitmap_len(max_doc) && bytes.starts_with(&max_doc.to_le_bytes()),
        "remote bitmap has the wrong segment length"
    );
    let bitmap = AliveBitSet::open(OwnedBytes::new(bytes));
    let tail = max_doc % u64::BITS;
    if tail != 0 {
        ensure!(
            bitmap.bitset().tinyset(max_doc / u64::BITS).into_u64() >> tail == 0,
            "invalid document ID in remote bitmap"
        );
    }
    Ok(bitmap)
}

pub struct Prepared {
    searcher: Searcher,
    reader: Mutex<ScanReader>,
}

struct ScanReader {
    searcher: Searcher,
    xmin: XminReader,
    ctids: Column<u64>,
}

impl Prepared {
    pub fn open(
        request: &Request,
        segment: &Segment,
        files: Vec<(String, OwnedBytes)>,
    ) -> Result<Self> {
        let searcher = directory::open(request, segment, files)?;
        let reader = Mutex::new(ScanReader::open(searcher.clone())?);
        Ok(Self { searcher, reader })
    }

    pub fn execute(
        &self,
        request: &Request,
        visibility: &Visibility,
        cancelled: impl Fn() -> bool,
    ) -> Result<Reply> {
        // BlockwiseLinearV2 caches the last decoded block per reader.
        if let Ok(reader) = self.reader.try_lock() {
            return reader.execute(request, visibility, cancelled);
        }
        ScanReader::open(self.searcher.clone())?.execute(request, visibility, cancelled)
    }
}

impl ScanReader {
    fn open(searcher: Searcher) -> Result<Self> {
        let reader = searcher.segment_reader(0);
        let xmin = XminReader::open(reader)?.context("remote segment missing xmin")?;
        let ctids = reader.fast_fields().u64(CTID_FIELD_NAME)?;
        Ok(Self {
            searcher,
            xmin,
            ctids,
        })
    }

    fn execute(
        &self,
        request: &Request,
        visibility: &Visibility,
        cancelled: impl Fn() -> bool,
    ) -> Result<Reply> {
        let check = || {
            ensure!(!cancelled(), "cancelled remote scan");
            Ok(())
        };
        check()?;
        let reader = self.searcher.segment_reader(0);
        let mut filter = SegmentFilter::new(reader, visibility, self.xmin.clone(), || {
            Ok(self.ctids.clone())
        })?;
        match &request.operation {
            Operation::TopK { limit, order } => Ok(Reply::Hits(self.hits(
                &request.query,
                &mut filter,
                *limit,
                Some(order),
                None,
                &check,
            )?)),
            Operation::Scan { after, limit } => Ok(Reply::Hits(self.hits(
                &request.query,
                &mut filter,
                *limit,
                None,
                *after,
                &check,
            )?)),
            Operation::Bitmap => {
                let bitmap = if request.query.matches_all() {
                    filter.visible_bitmap(&check)?
                } else {
                    let mut bitmap = BitSet::with_max_value(reader.max_doc());
                    self.scan(&request.query, &mut filter, &check, None, |docs| {
                        for &doc in docs {
                            bitmap.insert(doc);
                        }
                        true
                    })?;
                    bitmap
                };
                let mut bytes = Vec::with_capacity(bitmap_len(reader.max_doc()));
                write_alive_bitset(&bitmap, &mut bytes)?;
                Ok(Reply::Bitmap(bytes))
            }
            Operation::Count if request.query.matches_all() => {
                Ok(Reply::Count(u64::from(filter.visible_count(&check)?)))
            }
            Operation::Count => {
                let mut count = 0;
                self.scan(&request.query, &mut filter, &check, None, |docs| {
                    count += docs.len() as u64;
                    true
                })?;
                Ok(Reply::Count(count))
            }
            Operation::Aggregate {
                aggregations,
                memory_limit,
                bucket_limit,
            } => {
                let limits = AggregationLimitsGuard::new(Some(*memory_limit), Some(*bucket_limit));
                let params =
                    AggContextParams::new(limits, self.searcher.index().tokenizers().clone());
                let collector = DistributedAggregationCollector::from_aggs(
                    serde_json::from_slice(aggregations)?,
                    params,
                );
                let mut segment = collector.for_segment(0, reader)?;
                self.scan(&request.query, &mut filter, &check, None, |docs| {
                    segment.collect_block(docs);
                    true
                })?;
                Ok(Reply::Aggregate(postcard::to_allocvec(
                    &segment.harvest()?,
                )?))
            }
        }
    }

    fn scan(
        &self,
        query: &QueryPlan,
        filter: &mut SegmentFilter<&Visibility>,
        check: &dyn Fn() -> Result<()>,
        after: Option<DocId>,
        mut collect: impl FnMut(&[DocId]) -> bool,
    ) -> Result<()> {
        let reader = self.searcher.segment_reader(0);
        let weight = query
            .query()
            .weight(EnableScoring::disabled_from_searcher(&self.searcher))?;
        let mut scorer = weight.scorer(reader, 1.0)?;
        if let Some(doc) = after
            && doc >= scorer.doc()
        {
            scorer.seek(doc.saturating_add(1));
        }
        let mut docs = [0; COLLECT_BLOCK_BUFFER_LEN];
        let mut ranges = None;
        let mut next_range = 0;
        let mut first_batch = true;
        loop {
            check()?;
            let n = scorer.fill_buffer(&mut docs);
            if n == 0 {
                return Ok(());
            }
            if first_batch && n == docs.len() {
                ranges = filter.delete_ranges(check)?;
            }
            first_batch = false;
            if ranges.is_none() {
                filter.prepare_batch(n, check)?;
            }
            if filter.all_visible() && reader.alive_bitset().is_none() {
                if !collect(&docs[..n]) {
                    return Ok(());
                }
                continue;
            }
            let mut kept = 0;
            let mut checked = 0;
            for i in 0..n {
                let doc = docs[i];
                let needs_check = ranges.as_ref().is_none_or(|ranges| {
                    while ranges.docs.get(next_range).is_some_and(|r| r.end <= doc) {
                        next_range += 1;
                    }
                    ranges.docs.get(next_range).is_some_and(|r| r.start <= doc)
                });
                checked += usize::from(needs_check);
                if !reader.is_deleted(doc) && (!needs_check || filter.visible(doc)) {
                    docs[kept] = doc;
                    kept += 1;
                }
            }
            if ranges.is_some() && checked > 0 {
                filter.prepare_batch(checked, check)?;
                if !filter.prefers_page_filter() {
                    ranges = None;
                }
            }
            if kept > 0 && !collect(&docs[..kept]) {
                return Ok(());
            }
        }
    }
}

pub fn execute(
    request: &Request,
    segment: &Segment,
    files: Vec<(String, OwnedBytes)>,
    visibility: &Visibility,
) -> Result<Reply> {
    Prepared::open(request, segment, files)?.execute(request, visibility, || false)
}

#[cfg(test)]
mod tests;
