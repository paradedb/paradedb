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

//! A cancelled VACUUM can leave a cleanup lock for another backend to drain.
//! A server restart clears both the shared routes and the lock holders.

use pgrx::{PgMemoryContexts, PgSharedMemoryInitialization, pg_shmem_init, pg_sys};
use std::cell::Cell;
use std::ffi::c_void;
use std::ptr::{addr_of_mut, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering};

/// One of the two PAGE locks reserved for an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Generation {
    Primary,
    Secondary,
}

impl Generation {
    /// The only generation VACUUM may drain while this one admits readers.
    pub(super) fn other(self) -> Self {
        match self {
            Self::Primary => Self::Secondary,
            Self::Secondary => Self::Primary,
        }
    }
}

/// Stored per-index state. An absent entry is ready on the primary lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C, u8)]
pub(super) enum Route {
    ReadySecondary,
    /// Deletions may be visible, but admission has not switched.
    Partial(Generation),
    /// New arrivals have switched. The other lock must drain before reuse.
    Draining(Generation),
}

/// The generation that admits both readers and mergers.
pub(super) fn active(route: Option<Route>) -> Generation {
    match route {
        None => Generation::Primary,
        Some(Route::ReadySecondary) => Generation::Secondary,
        Some(Route::Partial(g) | Route::Draining(g)) => g,
    }
}

fn next(route: Option<Route>) -> Option<Route> {
    match route {
        None | Some(Route::ReadySecondary) => Some(Route::Partial(active(route))),
        Some(Route::Partial(g)) => Some(Route::Draining(g.other())),
        Some(Route::Draining(Generation::Secondary)) => Some(Route::ReadySecondary),
        Some(Route::Draining(Generation::Primary)) => None,
    }
}

/// Check registry membership without reopening a dropped index.
#[cfg(any(test, feature = "pg_test"))]
pub fn has_route(db_id: pg_sys::Oid, rel_id: pg_sys::Oid) -> bool {
    route(&pg_sys::LockRelId {
        dbId: db_id,
        relId: rel_id,
    })
    .is_some()
}

// A relfilenumber change leaves the PAGE lock tags and any pending wait intact.
#[repr(C)]
struct Entry {
    key: pg_sys::LockRelId,
    route: Route,
}

#[repr(C)]
struct Control {
    handle: pg_sys::dshash_table_handle,
    tranche: i32,
}

const NAME: &std::ffi::CStr = c"pg_search_cleanup";
const INITIAL_SIZE: usize = 1024 * 1024;
struct Registry(AtomicPtr<Control>);
static REGISTRY: Registry = Registry(AtomicPtr::new(null_mut()));

// PostgreSQL calls these through C function pointers. The pgrx wrappers use the Rust ABI.
unsafe extern "C-unwind" {
    fn dsa_on_shmem_exit_release_in_place(code: i32, place: pg_sys::Datum);
    fn dshash_memcmp(a: *const c_void, b: *const c_void, size: usize, arg: *mut c_void) -> i32;
    fn dshash_memhash(key: *const c_void, size: usize, arg: *mut c_void) -> u32;
    #[cfg(not(any(feature = "pg15", feature = "pg16")))]
    fn dshash_memcpy(dest: *mut c_void, src: *const c_void, size: usize, arg: *mut c_void);
}

fn parameters(tranche_id: i32) -> pg_sys::dshash_parameters {
    pg_sys::dshash_parameters {
        key_size: size_of::<pg_sys::LockRelId>(),
        entry_size: size_of::<Entry>(),
        compare_function: Some(dshash_memcmp),
        hash_function: Some(dshash_memhash),
        #[cfg(not(any(feature = "pg15", feature = "pg16")))]
        copy_function: Some(dshash_memcpy),
        tranche_id,
    }
}

/// Install the postmaster hooks for per-index cleanup state.
///
/// # Safety
/// Call once during shared preload.
pub unsafe fn init() {
    pg_shmem_init!(REGISTRY);
}

impl PgSharedMemoryInitialization for Registry {
    type Value = ();

    unsafe fn on_shmem_request(&'static self) {
        // SAFETY: PostgreSQL permits this request only in the shared memory request hook.
        unsafe { pg_sys::RequestAddinShmemSpace(size_of::<Control>() + INITIAL_SIZE) };
    }

    unsafe fn on_shmem_startup(&'static self, (): ()) {
        let mut found = false;
        // SAFETY: the aligned allocation holds Control followed by the DSA for the server lifetime.
        let ctl = unsafe {
            pg_sys::ShmemInitStruct(
                NAME.as_ptr(),
                size_of::<Control>() + INITIAL_SIZE,
                &mut found,
            )
            .cast::<Control>()
        };
        if !found {
            // SAFETY: only the creator initializes the DSA, before any backend attaches.
            unsafe {
                let tranche = pgrx::lwlock::dsm::new_lwlock_tranche_id(NAME);
                let place = ctl.add(1).cast::<c_void>();
                #[cfg(any(feature = "pg15", feature = "pg16"))]
                let area = pg_sys::dsa_create_in_place(place, INITIAL_SIZE, tranche, null_mut());
                #[cfg(not(any(feature = "pg15", feature = "pg16")))]
                let area = pg_sys::dsa_create_in_place!(
                    place,
                    INITIAL_SIZE,
                    tranche,
                    null_mut::<pg_sys::dsm_segment>()
                )
                .get();
                pg_sys::dsa_pin(area);
                // The postmaster cannot allocate DSM segments here. See pgstat_shmem.c.
                pg_sys::dsa_set_size_limit(area, INITIAL_SIZE);
                let table = pg_sys::dshash_create(area, &parameters(tranche), null_mut());
                ctl.write(Control {
                    handle: pg_sys::dshash_get_hash_table_handle(table),
                    tranche,
                });
                pg_sys::dsa_set_size_limit(area, usize::MAX);
                pg_sys::dshash_detach(table);
                pg_sys::dsa_detach(area);
            }
        }
        #[cfg(not(feature = "pg19"))]
        // SAFETY: both startup paths supply an initialized Control.
        unsafe {
            pg_sys::LWLockRegisterTranche((*ctl).tranche, NAME.as_ptr())
        };
        self.0.store(ctl, Ordering::Release);
    }
}

fn table() -> *mut pg_sys::dshash_table {
    thread_local! {
        static TABLE: *mut pg_sys::dshash_table = {
            let ctl = REGISTRY.0.load(Ordering::Acquire);
            assert!(!ctl.is_null(), "pg_search cleanup shared memory is not initialized");
            // SAFETY: startup published Control and the adjacent DSA.
            // The mapping must survive transaction abort until the backend exits.
            unsafe {
                PgMemoryContexts::TopMemoryContext.switch_to(|_| {
                    let place = ctl.add(1).cast();
                    let area = pg_sys::dsa_attach_in_place(place, null_mut());
                    pg_sys::on_shmem_exit(
                        Some(dsa_on_shmem_exit_release_in_place),
                        pg_sys::Datum::from(place),
                    );
                    pg_sys::dsa_pin_mapping(area);
                    pg_sys::dshash_attach(area, &parameters((*ctl).tranche), (*ctl).handle, null_mut())
                })
            }
        };
    }
    TABLE.with(|&table| table)
}

/// An absent entry admits readers on the primary lock.
pub(super) fn route(key: &pg_sys::LockRelId) -> Option<Route> {
    let table = table();
    // SAFETY: a non-null entry stays valid only until the shared hash lock is released.
    unsafe {
        let ptr = pg_sys::dshash_find(table, std::ptr::from_ref(key).cast(), false).cast::<Entry>();
        if ptr.is_null() {
            return None;
        }
        let route = (*ptr).route;
        pg_sys::dshash_release_lock(table, ptr.cast());
        Some(route)
    }
}

/// VACUUM's table lock serializes transitions. Only the first transition
/// may allocate, before any deletions become visible.
pub(super) fn advance(key: &pg_sys::LockRelId, from: Option<Route>) {
    let to = next(from);
    let table = table();
    // SAFETY: both lookups take the exclusive hash lock. A new entry
    // has only its key initialized until we write the route.
    unsafe {
        let mut found = true;
        let key = std::ptr::from_ref(key).cast();
        let ptr = if from.is_none() {
            #[cfg(feature = "pg19")]
            let entry = pg_sys::dshash_find_or_insert_extended(table, key, &mut found, 0);
            #[cfg(not(feature = "pg19"))]
            let entry = pg_sys::dshash_find_or_insert(table, key, &mut found);
            entry
        } else {
            pg_sys::dshash_find(table, key, true)
        }
        .cast::<Entry>();
        assert!(!ptr.is_null(), "missing pending pg_search cleanup");
        if found && Some((*ptr).route) != from {
            pg_sys::dshash_release_lock(table, ptr.cast());
            panic!("unexpected pg_search cleanup route change");
        }
        match to {
            Some(route) => {
                addr_of_mut!((*ptr).route).write(route);
                pg_sys::dshash_release_lock(table, ptr.cast());
            }
            None => pg_sys::dshash_delete_entry(table, ptr.cast()),
        }
    }
}

// Each deferred DROP has one target. Its name may no longer resolve on return.
enum DropTarget {
    Index(pg_sys::LockRelId),
    Database(pg_sys::Oid),
}

thread_local! {
    static DROPPED: Cell<Option<DropTarget>> = const { Cell::new(None) };
}

/// Forget the target only after DROP succeeds. DROP INDEX CONCURRENTLY
/// can commit before its readers leave.
pub fn with_drop_cleanup(process: impl FnOnce()) {
    // We intentionally do NOT use `impl_safe_drop!` here because an error must also
    // restore the outer command's thread-local target. This calls no PostgreSQL functions.
    let _restore = std::mem::DropGuard::new(DROPPED.take(), |saved| DROPPED.set(saved));
    process();
    match DROPPED.take() {
        Some(DropTarget::Index(key)) => forget_index(key),
        Some(DropTarget::Database(db_id)) => forget_database(db_id),
        None => (),
    }
}

/// Defer cleanup because the drop hook runs before the check for active connections.
pub(super) fn dropping_database(db_id: pg_sys::Oid) {
    DROPPED.set(Some(DropTarget::Database(db_id)));
}

/// A concurrent drop reaches the object hook before it owns the exclusive index lock.
pub(super) fn dropping_index(key: pg_sys::LockRelId, concurrent: bool) {
    if concurrent {
        DROPPED.set(Some(DropTarget::Index(key)));
    } else {
        forget_index(key);
    }
}

fn forget_index(key: pg_sys::LockRelId) {
    // SAFETY: the exclusive relation lock excludes all users of this index route.
    unsafe {
        if pg_sys::CheckRelationOidLockedByMe(key.relId, pg_sys::AccessExclusiveLock as _, false) {
            pg_sys::dshash_delete_key(table(), std::ptr::from_ref(&key).cast());
        }
    }
}

fn forget_database(db_id: pg_sys::Oid) {
    // SAFETY: DROP still holds the database lock and has excluded all users.
    // The exclusive scan protects the current entry until it advances.
    let mut scan = pg_sys::dshash_seq_status::default();
    unsafe {
        pg_sys::dshash_seq_init(&mut scan, table(), true);
        loop {
            let entry = pg_sys::dshash_seq_next(&mut scan).cast::<Entry>();
            if entry.is_null() {
                break;
            }
            if (*entry).key.dbId == db_id {
                pg_sys::dshash_delete_current(&mut scan);
            }
        }
        pg_sys::dshash_seq_term(&mut scan);
    }
}
