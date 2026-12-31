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
#![allow(unsafe_op_in_unsafe_fn)]

use crate::api::HashMap;
use crate::postgres::index::is_partitioned_index;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::{
    LinkedList, MVCCEntry, MutableSegmentEntry, SegmentMetaEntry, SegmentMetaEntryContent,
    bm25_max_free_space,
};
use crate::postgres::storage::metadata::MetaPage;
use crate::{DEFAULT_STARTUP_COST, UNKNOWN_SELECTIVITY};
use pgrx::*;
use std::cell::RefCell;
use std::mem::DropGuard;

thread_local! {
    static INDEX_PAGES: RefCell<Option<HashMap<pg_sys::Oid, u32>>> = const { RefCell::new(None) };
}

pub fn planning_index_pages() -> impl Drop {
    let previous = INDEX_PAGES.replace(Some(HashMap::default()));
    // Do not use impl_safe_drop here. Nested planning must restore the outer estimates on error.
    DropGuard::new(previous, |previous| INDEX_PAGES.set(previous))
}

/// Count visible components during selectivity estimation when possible.
/// PostgreSQL uses this size for heap fetch costs and parallel worker selection.
pub(crate) struct IndexPages(usize);

const LIST_HEADER: usize = 1;
const FIRST_DATA_PAGE: usize = 1;
const FIRST_MAPPING_PAGE: usize = 1;

impl IndexPages {
    fn new(header: pg_sys::BlockNumber) -> Self {
        // MetaPage::init reserves through the segment list. The first atomic
        // publication allocates a copy of its header and initial data page.
        let list_pages = LIST_HEADER + FIRST_DATA_PAGE;
        Self(header as usize + list_pages + list_pages)
    }

    pub(crate) fn for_reader(oid: pg_sys::Oid, header: pg_sys::BlockNumber) -> Option<Self> {
        INDEX_PAGES
            .with_borrow(|cache| (!cache.as_ref()?.contains_key(&oid)).then(|| Self::new(header)))
    }

    pub(crate) fn add(&mut self, entry: &SegmentMetaEntry) {
        match &entry.content {
            SegmentMetaEntryContent::Immutable(files) => {
                for (file, _) in files.file_entries() {
                    let data = file.total_bytes.div_ceil(bm25_max_free_space());
                    self.0 += LIST_HEADER
                        + data.max(FIRST_DATA_PAGE)
                        + usize::from(data > 0) * FIRST_MAPPING_PAGE;
                }
            }
            SegmentMetaEntryContent::Mutable(mutable) => {
                let item_bytes = pg_sys::maxalign(size_of::<MutableSegmentEntry>())
                    + size_of::<pg_sys::ItemIdData>();
                let items = entry.max_doc() as usize + mutable.num_deleted_docs as usize;
                self.0 += LIST_HEADER
                    + items
                        .div_ceil(bm25_max_free_space() / item_bytes)
                        .max(FIRST_DATA_PAGE);
            }
        }
    }

    pub(crate) fn finish(self, oid: pg_sys::Oid) -> u32 {
        let count = u32::try_from(self.0).unwrap_or(u32::MAX);
        INDEX_PAGES.with_borrow_mut(|cache| {
            if let Some(cache) = cache {
                cache.insert(oid, count);
            }
        });
        count
    }

    unsafe fn estimate(index: &PgSearchRelation) -> u32 {
        let oid = index.oid();
        if let Some(pages) = INDEX_PAGES.with_borrow(|cache| cache.as_ref()?.get(&oid).copied()) {
            return pages;
        }
        let mut segments = MetaPage::open(index).segment_metas();
        let mut pages = Self::new(segments.get_header_blockno());
        segments.for_each(|_, entry| {
            if entry.visible() {
                pages.add(&entry);
            }
        });
        pages.finish(oid)
    }
}

#[allow(clippy::too_many_arguments)]
#[pg_guard(immutable, parallel_safe)]
pub unsafe extern "C-unwind" fn amcostestimate(
    _root: *mut pg_sys::PlannerInfo,
    path: *mut pg_sys::IndexPath,
    _loop_count: f64,
    index_startup_cost: *mut pg_sys::Cost,
    index_total_cost: *mut pg_sys::Cost,
    index_selectivity: *mut pg_sys::Selectivity,
    index_correlation: *mut f64,
    index_pages: *mut f64,
) {
    assert!(!path.is_null());
    assert!(!(*path).indexinfo.is_null());

    let indexrel = unsafe {
        PgRelation::with_lock(
            (*(*path).indexinfo).indexoid,
            pg_sys::AccessShareLock as pg_sys::LOCKMODE,
        )
    };
    let index_clauses = PgList::<pg_sys::IndexClause>::from_pg((*path).indexclauses);
    // TODO: Convert to use RowEstimate.
    let reltuples = indexrel
        .heap_relation()
        .expect("index relation must have a valid corresponding heap relation")
        .reltuples()
        .unwrap_or(1.0) as f64;
    let search_index = PgSearchRelation::from_pg(indexrel.as_ptr());
    let unusable_scan_cost = search_index.unusable_scan_cost();
    let info = &mut *(*path).indexinfo;
    if unusable_scan_cost.is_none() && !info.hypothetical && !is_partitioned_index(info.indexoid) {
        info.pages = IndexPages::estimate(&search_index);
    }
    let page_estimate = info.pages;
    drop(search_index);
    drop(indexrel);

    if let Some(cost) = unusable_scan_cost {
        #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
        {
            (*path).path.disabled_nodes += 1;
        }
        *index_startup_cost = cost;
        *index_total_cost = cost;
        *index_selectivity = 1.0;
        *index_correlation = 0.0;
        *index_pages = 0.0;
        return;
    }

    // start these at zero
    *index_selectivity = 0.0;
    *index_pages = 0.0;
    *index_total_cost = 0.0;

    // we output rows in random order relative to the heap's ctid ordering
    *index_correlation = 0.0;

    // it does cost a little bit for us to startup, which is spawning the tantivy query
    *index_startup_cost = DEFAULT_STARTUP_COST;

    // choose the smallest selectivity from the RestrictInfo clauses that have already done their estimations
    *index_selectivity = if index_clauses.is_empty() {
        1.0
    } else {
        index_clauses
            .iter_ptr()
            .map(|clause| (*(*clause).rinfo).norm_selec)
            .filter(|norm| *norm > 0.0)
            .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Greater))
            .unwrap_or(UNKNOWN_SELECTIVITY)
    };

    // use the selectivity to further estimate how many postgres pages we'd read,
    // if in fact we were based on Postgres' block storage
    *index_pages = *index_selectivity * page_estimate as f64;

    // total cost is just a hardcoded value of the cost to read a tuple from an index times the
    // estimated number of rows we expect to return
    *index_total_cost =
        *index_startup_cost + *index_selectivity * reltuples * pg_sys::cpu_index_tuple_cost;
}
