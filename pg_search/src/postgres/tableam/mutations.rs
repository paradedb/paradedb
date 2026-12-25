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

use std::ffi::c_int;
use std::slice;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(any(test, feature = "pg_test"))]
use super::tests::DISCOVERIES;
use super::{HOOKS, VisibilityHooks, heap};
use crate::postgres::catalog::OidExt;
use crate::postgres::heap::HeapBufferPin;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::buffer::BorrowedBuffer;
use pgrx::cmacros::c::Pointer;
use pgrx::itemptr::item_pointer_get_both;
use pgrx::pg_sys::submodules::{ffi::pg_guard_ffi_boundary, panic::pgrx_extern_c_guard};
use pgrx::pg_sys::{
    self, BufferAccessStrategy, BulkInsertState, CommandId, Datum, HeapTupleHeader, ItemPointer,
    ItemPointerData, LockTupleMode, OffsetNumber, Oid, Page, Relation, Snapshot, TM_FailureData,
    TM_Result, TableAmRoutine, TupleTableSlot, VacuumParams,
};
use pgrx::{PgList, PgSqlErrorCode, check_for_interrupts, ereport, error, pg_guard};

#[cfg(feature = "pg19")]
type InsertOptions = u32;
#[cfg(not(feature = "pg19"))]
type InsertOptions = c_int;
#[cfg(feature = "pg19")]
type VacuumOptions = *const VacuumParams;
#[cfg(not(feature = "pg19"))]
type VacuumOptions = *mut VacuumParams;
#[cfg(feature = "pg15")]
type UpdateIndexes = bool;
#[cfg(feature = "pg15")]
const UPDATE_ALL: UpdateIndexes = true;
#[cfg(not(feature = "pg15"))]
use pg_sys::TU_UpdateIndexes::{TU_All as UPDATE_ALL, Type as UpdateIndexes};

unsafe extern "C" {
    #[link_name = "paradedb_mutation_dispatch"]
    static DISPATCH: TableAmRoutine;
}

static RELCACHE_EPOCH: AtomicU64 = AtomicU64::new(0);

// Changing indisready can invalidate just the index, leaving the table's cache intact.
unsafe extern "C-unwind" fn invalidate(_arg: Datum, _relid: Oid) {
    RELCACHE_EPOCH.fetch_add(1, Ordering::Relaxed);
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn paradedb_dispatch(rel: Relation) -> *const TableAmRoutine {
    static TRACKED: OnceLock<TableAmRoutine> = OnceLock::new();
    let class = (*rel).rd_rel;
    let cached = (*rel).rd_amcache.cast::<u64>();
    if (*class).relhasindex
        && (*class).relpersistence as u8 == pg_sys::RELPERSISTENCE_PERMANENT
        && (cached.is_null() || *cached != RELCACHE_EPOCH.load(Ordering::Relaxed))
    {
        TRACKED.get_or_init(|| TableAmRoutine {
            tuple_insert: Some(tuple_insert),
            multi_insert: Some(multi_insert),
            tuple_insert_speculative: Some(tuple_insert_speculative),
            tuple_complete_speculative: Some(tuple_complete_speculative),
            tuple_delete: Some(tuple_delete),
            tuple_update: Some(tuple_update),
            relation_vacuum: Some(relation_vacuum),
            ..*heap()
        })
    } else {
        heap()
    }
}

pub(super) unsafe fn install(am: &mut TableAmRoutine) {
    am.tuple_insert = DISPATCH.tuple_insert;
    am.multi_insert = DISPATCH.multi_insert;
    am.tuple_insert_speculative = DISPATCH.tuple_insert_speculative;
    am.tuple_complete_speculative = DISPATCH.tuple_complete_speculative;
    am.tuple_delete = DISPATCH.tuple_delete;
    am.tuple_update = DISPATCH.tuple_update;
    am.relation_vacuum = DISPATCH.relation_vacuum;
    pg_sys::CacheRegisterRelcacheCallback(Some(invalidate), Datum::null());
}

struct Index(Relation);

crate::impl_safe_drop!(Index, |self| {
    unsafe { pg_sys::index_close(self.0, pg_sys::RowExclusiveLock as _) }
});

struct Participants {
    hooks: &'static VisibilityHooks,
    indexes: Vec<Index>,
}

impl Participants {
    unsafe fn open(rel: Relation) -> Option<Self> {
        #[cfg(any(test, feature = "pg_test"))]
        DISCOVERIES.with(|count| count.set(count.get() + 1));
        let hooks = HOOKS?;
        loop {
            let epoch = RELCACHE_EPOCH.load(Ordering::Relaxed);
            let mut indexes = Vec::new();
            let oids = PgList::<Oid>::from_pg(pg_sys::RelationGetIndexList(rel));
            for oid in oids.iter_oid() {
                let am = pg_sys::GetSysCacheOid(
                    pg_sys::SysCacheIdentifier::RELOID as _,
                    pg_sys::Anum_pg_class_relam as _,
                    Datum::from(oid),
                    Datum::null(),
                    Datum::null(),
                    Datum::null(),
                );
                if !am.is_paradedb_am() {
                    continue;
                }
                let index = pg_sys::try_index_open(oid, pg_sys::RowExclusiveLock as _);
                if !index.is_null() {
                    let index = Index(index);
                    if hooks.tracks(index.0) {
                        indexes.push(index);
                    }
                }
            }
            pg_sys::list_free(oids.into_pg());
            if epoch != RELCACHE_EPOCH.load(Ordering::Relaxed) {
                check_for_interrupts();
                continue;
            }
            if !indexes.is_empty() {
                return Some(Self { hooks, indexes });
            }
            if (*rel).rd_amcache.is_null() {
                (*rel).rd_amcache =
                    pg_sys::MemoryContextAlloc(pg_sys::CacheMemoryContext, size_of::<u64>());
            }
            (*rel).rd_amcache.cast::<u64>().write(epoch);
            return None;
        }
    }

    unsafe fn for_insert(rel: Relation, options: InsertOptions) -> Option<Self> {
        let indexes = Self::open(rel)?;
        if options & pg_sys::TABLE_INSERT_FROZEN as InsertOptions != 0 {
            ereport!(
                ERROR,
                PgSqlErrorCode::ERRCODE_FEATURE_NOT_SUPPORTED,
                "COPY FREEZE is unsupported with independent index visibility"
            );
        }
        Some(indexes)
    }

    unsafe fn inserted(&self, slots: &[*mut TupleTableSlot], cid: CommandId, token: u32) {
        let xid = pg_sys::GetCurrentFullTransactionId();
        for index in &self.indexes {
            for &slot in slots {
                (self.hooks.inserted)(index.0, &raw mut (*slot).tts_tid, xid, cid, token);
            }
        }
    }

    unsafe fn retire(&self, mut root: ItemPointerData, cid: CommandId) {
        if root.ip_posid == pg_sys::InvalidOffsetNumber {
            error!("could not resolve HOT root for index visibility");
        }
        let xid = pg_sys::GetCurrentFullTransactionId();
        for index in &self.indexes {
            (self.hooks.retired)(index.0, &mut root, xid, cid);
        }
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn tuple_insert(
    rel: Relation,
    slot: *mut TupleTableSlot,
    cid: CommandId,
    options: InsertOptions,
    state: BulkInsertState,
) {
    let indexes = Participants::for_insert(rel, options);
    let insert = heap().tuple_insert.unwrap();
    pg_guard_ffi_boundary(|| insert(rel, slot, cid, options, state));
    if let Some(indexes) = indexes {
        indexes.inserted(&[slot], cid, 0);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn multi_insert(
    rel: Relation,
    slots: *mut *mut TupleTableSlot,
    count: c_int,
    cid: CommandId,
    options: InsertOptions,
    state: BulkInsertState,
) {
    let indexes = Participants::for_insert(rel, options);
    let insert = heap().multi_insert.unwrap();
    pg_guard_ffi_boundary(|| insert(rel, slots, count, cid, options, state));
    if let Some(indexes) = indexes {
        indexes.inserted(slice::from_raw_parts(slots, count as usize), cid, 0);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn tuple_insert_speculative(
    rel: Relation,
    slot: *mut TupleTableSlot,
    cid: CommandId,
    options: InsertOptions,
    state: BulkInsertState,
    token: u32,
) {
    let indexes = Participants::for_insert(rel, options);
    let insert = heap().tuple_insert_speculative.unwrap();
    pg_guard_ffi_boundary(|| insert(rel, slot, cid, options, state, token));
    if let Some(indexes) = indexes {
        indexes.inserted(&[slot], cid, token);
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn tuple_complete_speculative(
    rel: Relation,
    slot: *mut TupleTableSlot,
    token: u32,
    succeeded: bool,
) {
    let indexes = Participants::open(rel);
    let complete = heap().tuple_complete_speculative.unwrap();
    pg_guard_ffi_boundary(|| complete(rel, slot, token, succeeded));
    if let Some(indexes) = indexes {
        let xid = pg_sys::GetCurrentFullTransactionId();
        for index in &indexes.indexes {
            (indexes.hooks.completed)(index.0, &raw mut (*slot).tts_tid, xid, token, succeeded);
        }
    }
}

unsafe fn root_offset(page: Page, off: OffsetNumber) -> OffsetNumber {
    let max = pgrx::PageGetMaxOffsetNumber!(Pointer::from(page)).get_as();
    if !(pg_sys::FirstOffsetNumber..=max).contains(&off) {
        return pg_sys::InvalidOffsetNumber;
    }
    let item = pgrx::PageGetItemId!(Pointer::from(page), off).get();
    if (*item).lp_flags() != pg_sys::LP_NORMAL {
        return pg_sys::InvalidOffsetNumber;
    }
    let tuple: HeapTupleHeader = pgrx::PageGetItem!(Pointer::from(page), item).get().cast();
    if !pgrx::HeapTupleHeaderIsHeapOnly!(tuple) {
        return off;
    }
    let mut roots = [pg_sys::InvalidOffsetNumber; pg_sys::MaxHeapTuplesPerPage as usize];
    pg_sys::heap_get_root_tuples(page, roots.as_mut_ptr());
    roots[usize::from(off - 1)]
}

// Keep the pin through the write, but release the content lock before calling heap.
unsafe fn pin_root(
    rel: Relation,
    tid: ItemPointer,
) -> Option<(Participants, HeapBufferPin, ItemPointerData)> {
    let indexes = Participants::open(rel)?;
    let (block, off) = item_pointer_get_both(*tid);
    let pin = HeapBufferPin::read(&PgSearchRelation::from_pg(rel), block);
    let _lock = BorrowedBuffer::from_pg(pin.buffer());
    let mut root = *tid;
    root.ip_posid = root_offset(pgrx::BufferGetPage!(pin.buffer()).get(), off);
    Some((indexes, pin, root))
}

// Use pg_guard's entry guard explicitly for the version-dependent argument lists.
unsafe extern "C-unwind" fn tuple_delete(
    rel: Relation,
    tid: ItemPointer,
    cid: CommandId,
    #[cfg(feature = "pg19")] options: u32,
    snapshot: Snapshot,
    crosscheck: Snapshot,
    wait: bool,
    failure: *mut TM_FailureData,
    #[cfg(not(feature = "pg19"))] changing_partition: bool,
) -> TM_Result::Type {
    pgrx_extern_c_guard(|| {
        let target = pin_root(rel, tid);
        let delete = heap().tuple_delete.unwrap();
        let result = pg_guard_ffi_boundary(|| {
            delete(
                rel,
                tid,
                cid,
                #[cfg(feature = "pg19")]
                options,
                snapshot,
                crosscheck,
                wait,
                failure,
                #[cfg(not(feature = "pg19"))]
                changing_partition,
            )
        });
        if result == TM_Result::TM_Ok
            && let Some((indexes, _pin, root)) = target
        {
            indexes.retire(root, cid);
        }
        result
    })
}

unsafe extern "C-unwind" fn tuple_update(
    rel: Relation,
    tid: ItemPointer,
    slot: *mut TupleTableSlot,
    cid: CommandId,
    #[cfg(feature = "pg19")] options: u32,
    snapshot: Snapshot,
    crosscheck: Snapshot,
    wait: bool,
    failure: *mut TM_FailureData,
    lockmode: *mut LockTupleMode::Type,
    update_indexes: *mut UpdateIndexes,
) -> TM_Result::Type {
    pgrx_extern_c_guard(|| {
        let target = pin_root(rel, tid);
        let update = heap().tuple_update.unwrap();
        let result = pg_guard_ffi_boundary(|| {
            update(
                rel,
                tid,
                slot,
                cid,
                #[cfg(feature = "pg19")]
                options,
                snapshot,
                crosscheck,
                wait,
                failure,
                lockmode,
                update_indexes,
            )
        });
        if result == TM_Result::TM_Ok
            && *update_indexes == UPDATE_ALL
            && let Some((indexes, _pin, root)) = target
        {
            indexes.retire(root, cid);
            indexes.inserted(&[slot], cid, 0);
        }
        result
    })
}

#[pg_guard]
unsafe extern "C-unwind" fn relation_vacuum(
    rel: Relation,
    params: VacuumOptions,
    strategy: BufferAccessStrategy,
) {
    let indexes = Participants::open(rel);
    let vacuum = heap().relation_vacuum.unwrap();
    let notify = |before| {
        if let Some(active) = &indexes {
            for index in &active.indexes {
                (active.hooks.vacuum)(index.0, rel, before);
            }
        }
    };
    notify(true);
    pg_guard_ffi_boundary(|| vacuum(rel, params, strategy));
    notify(false);
}
