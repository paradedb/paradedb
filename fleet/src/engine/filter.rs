// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Snapshot-local filtering for immutable segments with committed inserts.
//! Tantivy already excludes its physical deletes before delivering candidates.

use anyhow::{Result, ensure};
use std::ops::{Deref, Range};
use tantivy::columnar::{Cardinality, Column, Version, open_column_u64};
use tantivy::directory::{FileSlice, error::OpenReadError};
use tantivy::index::SegmentComponent;
use tantivy::{DocId, DocIdBitmap, SegmentReader, TantivyError};
use tantivy_common::{BitSet, TinySet};

use super::ctid::{BlockMap, CTID_BATCH_SIZE};
use crate::Visibility;

const COLUMN_VERSION: Version = Version::V2;
pub const DEAD: u64 = u64::MAX;

#[derive(Clone, Debug)]
pub struct XminReader(Column<u64>);

impl XminReader {
    pub fn open(segment: &SegmentReader) -> anyhow::Result<Option<Self>> {
        let file = match segment.open_read(SegmentComponent::Custom("xmin".to_owned())) {
            Ok(file) => file,
            Err(OpenReadError::FileDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Ok(Some(Self::read(file, segment.max_doc())?))
    }

    pub fn read(file: FileSlice, max_doc: u32) -> tantivy::Result<Self> {
        let column = open_column_u64(file, COLUMN_VERSION)?;
        if column.get_cardinality() != Cardinality::Full || column.num_docs() != max_doc {
            return Err(TantivyError::SystemError(
                "invalid insertion visibility column".into(),
            ));
        }
        Ok(Self(column))
    }

    pub fn get(&self, doc: DocId) -> u64 {
        self.0.values.get_val(doc)
    }

    pub fn max_xmin(&self) -> u64 {
        self.0.max_value()
    }
}

pub struct DeleteRanges {
    pub blocks: u64,
    pub docs: Vec<Range<DocId>>,
}

pub struct SegmentFilter<V> {
    segment: SegmentReader,
    view: V,
    xmin: Option<XminReader>,
    ctids: Option<Column<u64>>,
    candidates: usize,
    mapped_threshold: Option<usize>,
    hidden: Option<BitSet>,
}

impl<V: Deref<Target = Visibility>> SegmentFilter<V> {
    pub fn new(
        segment: &SegmentReader,
        view: V,
        xmin: XminReader,
        ctids: impl FnOnce() -> Result<Column<u64>>,
    ) -> Result<Self> {
        let max = xmin.max_xmin();
        let all_inserted = max != DEAD && view.all_inserts_visible_through(max);
        let ctids = if view.has_deletes() && segment.num_docs() > 0 {
            let column = ctids()?;
            ensure!(
                column.get_cardinality() == Cardinality::Full
                    && column.num_docs() == segment.max_doc(),
                "incomplete segment CTID column"
            );
            view.may_have_deletes(column.min_value(), column.max_value())
                .then_some(column)
        } else {
            None
        };
        // A sparse mask costs one word per 64 documents plus a pass over
        // the delete entries. Skip the page maps if a full scan is cheaper.
        let mapped_threshold = if all_inserted && ctids.is_some() {
            let words = segment.max_doc().div_ceil(u64::BITS) as usize;
            let deletes: usize = view.runs.iter().map(|run| run.row_upper_bound()).sum();
            let cost = words + deletes;
            (cost < Self::full_scan_threshold(segment.max_doc())).then_some(cost)
        } else {
            None
        };
        Ok(Self {
            segment: segment.clone(),
            view,
            xmin: (!all_inserted).then_some(xmin),
            ctids,
            candidates: 0,
            mapped_threshold,
            hidden: None,
        })
    }

    pub fn all_visible(&self) -> bool {
        self.xmin.is_none() && self.ctids.is_none()
    }

    fn full_scan_threshold(max_doc: DocId) -> usize {
        let docs = max_doc.max(1) as usize;
        docs.div_ceil(docs.ilog2().max(1) as usize)
    }

    pub fn prefers_page_filter(&self) -> bool {
        self.mapped_threshold.is_some() && self.hidden.is_none()
    }

    pub fn delete_ranges(&self, check: &dyn Fn() -> Result<()>) -> Result<Option<DeleteRanges>> {
        if !self.prefers_page_filter() {
            return Ok(None);
        }
        let Some(ctids) = &self.ctids else {
            return Ok(None);
        };
        let Some(mut map) = self.block_map(ctids)? else {
            return Ok(None);
        };
        let Some(blocks) = self.view.delete_blocks(map.block_range()) else {
            return Ok(None);
        };
        let mut docs = Vec::new();
        for batch in blocks.chunks(CTID_BATCH_SIZE) {
            check()?;
            docs.extend(map.doc_id_ranges_for_blocks(batch)?);
        }
        let end = self.segment.max_doc();
        if ctids.first(0) > ctids.first(end - 1) {
            for range in &mut docs {
                *range = end - range.end..end - range.start;
            }
            docs.reverse();
        }
        Ok(Some(DeleteRanges {
            blocks: blocks
                .iter()
                .map(|range| u64::from(range.end - range.start))
                .sum(),
            docs,
        }))
    }

    fn block_map(&self, ctids: &Column<u64>) -> Result<Option<BlockMap>> {
        BlockMap::open(&self.segment, |_| {
            let first = u32::try_from(ctids.min_value() >> u16::BITS)?;
            let last = u32::try_from(ctids.max_value() >> u16::BITS)?;
            Ok(Some(first..=last))
        })
    }

    pub fn visible(&self, doc: DocId) -> bool {
        if let Some(hidden) = &self.hidden {
            return !hidden.contains(doc);
        }
        self.insert_visible(doc)
            && self.ctids.as_ref().is_none_or(|ctids| {
                !self
                    .view
                    .is_deleted(ctids.first(doc).expect("missing ctid"))
            })
    }

    fn insert_visible(&self, doc: DocId) -> bool {
        self.xmin.as_ref().is_none_or(|column| {
            let xid = column.get(doc);
            xid != DEAD && self.view.sees_insert(xid)
        })
    }

    pub fn prepare_batch(&mut self, count: usize, check: &dyn Fn() -> Result<()>) -> Result<()> {
        if self.hidden.is_some() || self.ctids.is_none() {
            return Ok(());
        }
        // Switch from binary searches to a merge once their combined search
        // depth approaches the cost of a full pass over this segment.
        self.candidates = self.candidates.saturating_add(count);
        if self.candidates >= Self::full_scan_threshold(self.segment.max_doc()) {
            let mut hidden = BitSet::with_max_value(self.segment.max_doc());
            self.visit_hidden(check, |doc| {
                hidden.insert(doc);
            })?;
            self.hidden = Some(hidden);
        } else if self
            .mapped_threshold
            .is_some_and(|cost| self.candidates >= cost)
        {
            self.mapped_threshold = None;
            let mut hidden = BitSet::with_max_value(self.segment.max_doc());
            if self.visit_mapped_deletes(check, |doc| {
                hidden.insert(doc);
            })? {
                self.hidden = Some(hidden);
            }
        }
        Ok(())
    }

    pub fn visible_count(&self, check: &dyn Fn() -> Result<()>) -> Result<u32> {
        let mut count = self.segment.num_docs();
        if let Some(hidden) = &self.hidden {
            count -= hidden.len() as u32;
        } else if !self.all_visible() {
            self.visit_hidden(check, |_| count -= 1)?;
        }
        Ok(count)
    }

    pub fn visible_bitmap(&self, check: &dyn Fn() -> Result<()>) -> Result<BitSet> {
        let mut docs = BitSet::with_max_value_and_full(self.segment.max_doc());
        if let Some(alive) = self.segment.alive_bitset() {
            docs.intersect_update(alive.bitset());
        }
        if !self.all_visible() {
            self.visit_hidden(check, |doc| docs.remove(doc))?;
        }
        Ok(docs)
    }

    pub fn filter_bitmap(&self, base: DocId, mut bitmap: DocIdBitmap) -> Option<DocIdBitmap> {
        if self.all_visible() {
            return Some(bitmap);
        }
        let hidden = self.hidden.as_ref()?;
        if !base.is_multiple_of(u64::BITS) {
            return None;
        }
        for (i, word) in bitmap.iter_mut().enumerate() {
            let bucket = base / u64::BITS + i as u32;
            if bucket >= self.segment.max_doc().div_ceil(u64::BITS) {
                break;
            }
            let keep = !hidden.tinyset(bucket).into_u64();
            *word = word.intersect(TinySet::deserialize(keep.to_le_bytes()));
        }
        Some(bitmap)
    }

    fn visit_mapped_deletes(
        &self,
        check: &dyn Fn() -> Result<()>,
        mut visit: impl FnMut(DocId),
    ) -> Result<bool> {
        if let Some(ctids) = &self.ctids
            && let Some(mut map) = self.block_map(ctids)?
        {
            let deletes = self
                .view
                .deleted_ctids_in_range(ctids.min_value(), ctids.max_value());
            map.visit_matching_docs(
                |doc| self.segment.is_deleted(doc),
                ctids,
                deletes,
                |doc| {
                    // Invisible insertions are counted in the pass below.
                    if self.insert_visible(doc) {
                        visit(doc);
                    }
                },
                check,
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    fn visit_hidden(
        &self,
        check: &dyn Fn() -> Result<()>,
        mut visit: impl FnMut(DocId),
    ) -> Result<()> {
        let mapped = self.visit_mapped_deletes(check, &mut visit)?;
        if !mapped || self.xmin.is_some() {
            for (i, doc) in self.segment.doc_ids_alive().enumerate() {
                if i.is_multiple_of(CTID_BATCH_SIZE) {
                    check()?;
                }
                let visible = if mapped {
                    self.insert_visible(doc)
                } else {
                    self.visible(doc)
                };
                if !visible {
                    visit(doc);
                }
            }
        }
        Ok(())
    }
}
