// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Snapshot-local filtering for immutable segments with committed inserts.
//! Tantivy already excludes its physical deletes before delivering candidates.

use std::cell::OnceCell;
use std::sync::Arc;

use fleet::Visibility as SharedVisibility;
use fleet::engine::filter::{DeleteRanges, SegmentFilter as Filter, XminReader};
use pgrx::check_for_interrupts;
use pgrx::pg_sys::Snapshot;
use tantivy::{DocId, DocIdBitmap, SegmentOrdinal};

use crate::api::HashMap;
use crate::index::fast_fields_helper::{FFHelper, FFType};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::mvcc::Visibility;

#[derive(Default)]
pub(super) struct IndexVisibility {
    snapshot: OnceCell<Option<Arc<SharedVisibility>>>,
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
                Visibility::load(&index, snapshot).map(|view| view.share())
            })
            .as_ref()?;
        Some(self.segments.entry(ord).or_insert_with(|| {
            let segment = helper
                .immutable_segment_reader(ord)
                .expect("xmin on mutable segment");
            let xmin = XminReader::open(segment)
                .expect("failed to open segment xmin")
                .expect("segment metadata references a missing xmin file");
            let filter = Filter::new(segment, view.clone(), xmin, || {
                let FFType::U64(column) = helper.ctid(ord) else {
                    unreachable!("ctid is a u64 fast field");
                };
                Ok(column.clone())
            })
            .expect("invalid MVCC segment");
            SegmentFilter(filter)
        }))
    }
}

pub(super) struct SegmentFilter(Filter<Arc<SharedVisibility>>);

fn check() -> anyhow::Result<()> {
    check_for_interrupts();
    Ok(())
}

impl SegmentFilter {
    pub(super) fn all_visible(&self) -> bool {
        self.0.all_visible()
    }
    pub(super) fn prefers_page_filter(&self) -> bool {
        self.0.prefers_page_filter()
    }
    pub(super) fn delete_ranges(&self) -> Option<DeleteRanges> {
        self.0
            .delete_ranges(&check)
            .expect("reading delete ranges failed")
    }
    pub(super) fn visible(&self, doc: DocId) -> bool {
        self.0.visible(doc)
    }
    pub(super) fn prepare_batch(&mut self, count: usize) {
        self.0
            .prepare_batch(count, &check)
            .expect("building the visibility mask failed");
    }
    pub(super) fn visible_count(&self) -> u32 {
        self.0
            .visible_count(&check)
            .expect("counting visible documents failed")
    }
    pub(super) fn filter_bitmap(&self, base: DocId, bitmap: DocIdBitmap) -> Option<DocIdBitmap> {
        self.0.filter_bitmap(base, bitmap)
    }
}
