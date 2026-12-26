// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Snapshot-local filtering for immutable segments with committed inserts.
//! Tantivy already excludes its physical deletes before delivering candidates.

use std::cell::OnceCell;
use std::sync::Arc;

use pgrx::check_for_interrupts;
use pgrx::pg_sys::Snapshot;
use storage::index::xmin::{DEAD, XminReader};
use tantivy::fastfield::Column;
use tantivy::{DocId, DocIdBitmap, SegmentOrdinal, SegmentReader};
use tantivy_common::{BitSet, TinySet};

use crate::aggregate::COLLECTOR_BATCH_SIZE;
use crate::api::HashMap;
use crate::index::ctid_map::BlockToDocIdMap;
use crate::index::fast_fields_helper::{FFHelper, FFType};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::mvcc::Visibility;

#[derive(Default)]
pub(super) struct IndexVisibility {
    snapshot: OnceCell<Option<Arc<Visibility>>>,
    segments: HashMap<SegmentOrdinal, SegmentFilter>,
}

impl Clone for IndexVisibility {
    fn clone(&self) -> Self {
        Self {
            snapshot: self.snapshot.clone(),
            segments: HashMap::default(),
        }
    }
}

impl IndexVisibility {
    pub(super) fn for_segment(
        &mut self,
        helper: &FFHelper,
        snapshot: Snapshot,
        ord: SegmentOrdinal,
    ) -> Option<&mut SegmentFilter> {
        if !helper.has_xmin(ord) || snapshot.is_null() {
            return None;
        }
        // The helper holds cleanup admission from before opening the segments.
        // A VACUUM cannot retire their xmax entries until this reader finishes.
        let view = self
            .snapshot
            .get_or_init(|| unsafe {
                let index = PgSearchRelation::open(helper.index_oid());
                Visibility::load(&index, snapshot).map(Arc::new)
            })
            .as_ref()?;
        Some(self.segments.entry(ord).or_insert_with(|| {
            let segment = helper
                .immutable_segment_reader(ord)
                .expect("xmin on mutable segment");
            SegmentFilter::new(segment, helper, ord, view.clone())
        }))
    }
}

pub(super) struct SegmentFilter {
    segment: SegmentReader,
    view: Arc<Visibility>,
    xmin: Option<XminReader>,
    ctids: Option<Column<u64>>,
    candidates: usize,
    hidden: Option<BitSet>,
}

impl SegmentFilter {
    fn new(
        segment: &SegmentReader,
        helper: &FFHelper,
        ord: SegmentOrdinal,
        view: Arc<Visibility>,
    ) -> Self {
        let xmin = XminReader::open(segment)
            .expect("failed to open segment xmin")
            .expect("segment metadata references a missing xmin file");
        let max = xmin.max_xmin();
        let all_inserted = max != DEAD && view.all_inserts_visible_through(max);
        let ctids = if view.has_deletes() && segment.num_docs() > 0 {
            let FFType::U64(column) = helper.ctid(ord) else {
                unreachable!("ctid is a u64 fast field");
            };
            view.may_have_deletes(column.min_value(), column.max_value())
                .then(|| column.clone())
        } else {
            None
        };
        Self {
            segment: segment.clone(),
            view,
            xmin: (!all_inserted).then_some(xmin),
            ctids,
            candidates: 0,
            hidden: None,
        }
    }

    pub(super) fn all_visible(&self) -> bool {
        self.xmin.is_none() && self.ctids.is_none()
    }

    pub(super) fn visible(&self, doc: DocId) -> bool {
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

    pub(super) fn prepare_batch(&mut self, count: usize) {
        if self.hidden.is_some() || self.ctids.is_none() {
            return;
        }
        // Switch from binary searches to a merge once their combined search
        // depth approaches the cost of a full pass over this segment.
        self.candidates = self.candidates.saturating_add(count);
        let docs = self.segment.max_doc() as usize;
        if self.candidates >= docs.div_ceil(docs.ilog2().max(1) as usize) {
            let mut hidden = BitSet::with_max_value(self.segment.max_doc());
            self.visit_hidden(|doc| {
                hidden.insert(doc);
            });
            self.hidden = Some(hidden);
        }
    }

    pub(super) fn visible_count(&self) -> u32 {
        let mut count = self.segment.num_docs();
        if let Some(hidden) = &self.hidden {
            count -= hidden.len() as u32;
        } else if !self.all_visible() {
            self.visit_hidden(|_| count -= 1);
        }
        count
    }

    pub(super) fn filter_bitmap(
        &self,
        base: DocId,
        mut bitmap: DocIdBitmap,
    ) -> Option<DocIdBitmap> {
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

    fn visit_hidden(&self, mut visit: impl FnMut(DocId)) {
        let mapped = if let Some(ctids) = &self.ctids
            && let Some(mut map) =
                BlockToDocIdMap::open(&self.segment).expect("unreadable CTID map")
        {
            let deletes = self
                .view
                .deleted_ctids_in_range(ctids.min_value(), ctids.max_value());
            map.visit_matching_docs(&self.segment, ctids, deletes, |doc| {
                // Invisible insertions are counted in the pass below.
                if self.insert_visible(doc) {
                    visit(doc);
                }
            })
            .expect("failed to resolve deleted CTIDs");
            true
        } else {
            false
        };
        if !mapped || self.xmin.is_some() {
            for (i, doc) in self.segment.doc_ids_alive().enumerate() {
                if i.is_multiple_of(COLLECTOR_BATCH_SIZE) {
                    check_for_interrupts();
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
    }
}
