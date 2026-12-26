// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::cell::RefCell;

use crate::postgres::delete::finish_validation;
use crate::postgres::heap::HeapFetchState;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::u64_to_item_pointer;
use pgrx::itemptr::item_pointer_get_both;
use pgrx::pg_sys::{self, ItemPointer, ItemPointerData, Relation, Snapshot};
use pgrx::{PgXactCallbackEvent, pg_guard, register_xact_callback};

const BITS: usize = u64::BITS as usize;
const WORDS: usize = (pg_sys::MaxHeapTuplesPerPage as usize).div_ceil(BITS);
type Offsets = [u64; WORDS];

// The validation scan visits heap blocks in order, but HOT roots on a page can
// arrive in any order. Bound the scratch space independently of the table size.
struct VisibleRoots {
    pages: Vec<Offsets>,
    limit: usize,
}

impl VisibleRoots {
    fn new() -> Self {
        const BYTES_PER_KB: usize = 1024;
        let bytes = unsafe { pg_sys::maintenance_work_mem as usize }.saturating_mul(BYTES_PER_KB);
        Self {
            pages: Vec::new(),
            limit: bytes / size_of::<Offsets>(),
        }
    }

    fn position(tid: ItemPointerData) -> (usize, usize, u64) {
        let (block, offset) = item_pointer_get_both(tid);
        let bit = usize::from(offset - pg_sys::FirstOffsetNumber);
        (block as usize, bit / BITS, 1 << (bit % BITS))
    }

    fn record(&mut self, tid: ItemPointerData) {
        let (block, word, mask) = Self::position(tid);
        if block >= self.limit {
            return;
        }
        if block >= self.pages.len() {
            if block >= self.pages.capacity() {
                let capacity = (block + 1).next_power_of_two().min(self.limit);
                self.pages.reserve_exact(capacity - self.pages.len());
            }
            self.pages.resize(block + 1, [0; WORDS]);
        }
        self.pages[block][word] |= mask;
    }

    unsafe fn visible(&self, fetch: &HeapFetchState, snapshot: Snapshot, ctid: u64) -> bool {
        let mut tid = ItemPointerData::default();
        u64_to_item_pointer(ctid, &mut tid);
        let (block, word, mask) = Self::position(tid);
        if block >= self.limit {
            // The initial document already satisfied the predicate. A HOT
            // successor cannot change any of the indexed or predicate fields.
            return fetch.fetch_tuple(&mut tid, snapshot, &mut false, &mut false);
        }
        self.pages
            .get(block)
            .is_some_and(|page| page[word] & mask != 0)
    }
}

thread_local! {
    static VALIDATION: RefCell<Option<VisibleRoots>> = const { RefCell::new(None) };
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn paradedb_validate_root(
    _index: Relation,
    root: ItemPointer,
    _snapshot: Snapshot,
    missing: bool,
) {
    #[cfg(any(test, feature = "pg_test"))]
    super::tests::validate(_index, root, _snapshot, missing);
    if !missing {
        VALIDATION.with_borrow_mut(|state| {
            state
                .get_or_insert_with(|| {
                    register_xact_callback(PgXactCallbackEvent::Abort, || {
                        VALIDATION.take();
                    });
                    VisibleRoots::new()
                })
                .record(*root);
        });
    }
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn paradedb_validation_complete(index: Relation, snapshot: Snapshot) {
    #[cfg(any(test, feature = "pg_test"))]
    super::tests::validation_complete(index, snapshot);
    let roots = VALIDATION.take().unwrap_or_else(VisibleRoots::new);
    let index = PgSearchRelation::from_pg(index);
    let heap = index
        .heap_relation()
        .expect("concurrent build requires a heap");
    let fetch = HeapFetchState::new(&heap);
    finish_validation(&index, |ctid| !roots.visible(&fetch, snapshot, ctid))
        .expect("could not reconcile concurrent index build");
}
