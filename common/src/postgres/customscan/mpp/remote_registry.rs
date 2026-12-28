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

//! Shared-memory registry of persistent per-database distributed TCP gRPC worker endpoints.
//!
//! Each persistent remote worker binds a TCP socket (ephemeral loopback `127.0.0.1:0` by default,
//! or `0.0.0.0:<base + idx>` when `paradedb.distributed_listen_port > 0`) and publishes its
//! `(db_oid, worker_idx, port, pid)` here. In `"local"` remote mode, coordinators on the same
//! PostgreSQL instance discover the live loopback worker ports directly from this registry.

use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, Ordering};

use pgrx::pg_sys;

pub const MAX_REMOTE_WORKER_SLOTS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DatabaseOid(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkerIndex(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkerPort(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorkerPid(pub i32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RegistrySlot(pub usize);

#[repr(C)]
struct WorkerSlotEntry {
    /// `0` = empty slot; non-zero = owning worker PID (claim guard via CAS).
    pid: AtomicI32,
    /// `1` once `db_oid`, `worker_idx`, and `port` have been written (`Release`/`Acquire`).
    ready: AtomicU32,
    db_oid: AtomicU32,
    worker_idx: AtomicU32,
    port: AtomicU32,
    active_tasks: AtomicU32,
}

#[repr(C)]
struct RemoteWorkerRegistryShmem {
    launcher_pid: AtomicI32,
    /// Most recently requested database OID (in loopback mode) so the launcher focuses its
    /// worker pool on the active database without exhausting `max_worker_processes`.
    requested_db: AtomicU32,
    /// Current target database chosen by the launcher in loopback mode (`0` = unset / all DBs).
    active_target_db: AtomicU32,
    slots: [WorkerSlotEntry; MAX_REMOTE_WORKER_SLOTS],
}

static REGISTRY: AtomicPtr<RemoteWorkerRegistryShmem> = AtomicPtr::new(std::ptr::null_mut());
static mut PREV_SHMEM_REQUEST_HOOK: pg_sys::shmem_request_hook_type = None;
static mut PREV_SHMEM_STARTUP_HOOK: pg_sys::shmem_startup_hook_type = None;

/// Install PostgreSQL shared-memory hooks for the remote worker registry.
///
/// Must be called from `_PG_init` during `process_shared_preload_libraries_in_progress`.
pub unsafe fn init() {
    if !pg_sys::process_shared_preload_libraries_in_progress {
        return;
    }

    PREV_SHMEM_REQUEST_HOOK = pg_sys::shmem_request_hook;
    pg_sys::shmem_request_hook = Some(shmem_request);

    PREV_SHMEM_STARTUP_HOOK = pg_sys::shmem_startup_hook;
    pg_sys::shmem_startup_hook = Some(shmem_startup);
}

unsafe extern "C-unwind" fn shmem_request() {
    if let Some(prev) = PREV_SHMEM_REQUEST_HOOK {
        prev();
    }
    pg_sys::RequestAddinShmemSpace(std::mem::size_of::<RemoteWorkerRegistryShmem>());
}

unsafe extern "C-unwind" fn shmem_startup() {
    if let Some(prev) = PREV_SHMEM_STARTUP_HOOK {
        prev();
    }

    let size = std::mem::size_of::<RemoteWorkerRegistryShmem>();
    let mut found = false;
    let ptr = pg_sys::ShmemInitStruct(
        c"pg_search_remote_worker_registry".as_ptr(),
        size,
        &mut found,
    ) as *mut RemoteWorkerRegistryShmem;
    if !found {
        std::ptr::write_bytes(ptr as *mut u8, 0, size);
    }
    REGISTRY.store(ptr, Ordering::Release);
}

fn shmem() -> Option<&'static RemoteWorkerRegistryShmem> {
    let ptr = REGISTRY.load(Ordering::Acquire);
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &*ptr })
    }
}

fn pid_is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    errno != libc::ESRCH
}

pub fn set_launcher_pid(pid: WorkerPid) {
    if let Some(reg) = shmem() {
        reg.launcher_pid.store(pid.0, Ordering::Release);
    }
}

/// Request persistent loopback workers for `db` and wake the launcher if it is sleeping.
pub fn request_db(db: DatabaseOid) {
    let Some(reg) = shmem() else {
        return;
    };
    reg.requested_db.store(db.0, Ordering::Release);
    let pid = reg.launcher_pid.load(Ordering::Acquire);
    if pid > 0 {
        unsafe {
            let proc = pg_sys::BackendPidGetProc(pid);
            if !proc.is_null() {
                pg_sys::SetLatch(&mut (*proc).procLatch);
            }
        }
    }
}

pub fn requested_db() -> Option<DatabaseOid> {
    let reg = shmem()?;
    let oid = reg.requested_db.load(Ordering::Acquire);
    (oid != 0).then_some(DatabaseOid(oid))
}

pub fn set_active_target_db(db: Option<DatabaseOid>) {
    if let Some(reg) = shmem() {
        reg.active_target_db
            .store(db.map_or(0, |d| d.0), Ordering::Release);
    }
}

pub fn active_target_db() -> Option<DatabaseOid> {
    let reg = shmem()?;
    let oid = reg.active_target_db.load(Ordering::Acquire);
    (oid != 0).then_some(DatabaseOid(oid))
}

/// Register a listening worker in shared memory, reclaiming any dead slot if needed.
/// Returns `None` if another live worker already registered the same `(db, idx)` or if all
/// slots are occupied.
pub fn register_worker(
    db: DatabaseOid,
    idx: WorkerIndex,
    port: WorkerPort,
    pid: WorkerPid,
) -> Option<RegistrySlot> {
    let reg = shmem()?;
    // Reject duplicate registration for an already-live `(db, idx)`.
    for slot in &reg.slots {
        if slot.ready.load(Ordering::Acquire) == 0 {
            continue;
        }
        let cur_pid = slot.pid.load(Ordering::Acquire);
        if cur_pid > 0
            && cur_pid != pid.0
            && pid_is_alive(cur_pid)
            && slot.db_oid.load(Ordering::Relaxed) == db.0
            && slot.worker_idx.load(Ordering::Relaxed) == idx.0
        {
            return None;
        }
    }
    for (slot_idx, slot) in reg.slots.iter().enumerate() {
        let cur_pid = slot.pid.load(Ordering::Acquire);
        let reclaimable = cur_pid == 0 || !pid_is_alive(cur_pid);
        if !reclaimable {
            continue;
        }
        if slot
            .pid
            .compare_exchange(cur_pid, pid.0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            slot.ready.store(0, Ordering::Relaxed);
            slot.db_oid.store(db.0, Ordering::Relaxed);
            slot.worker_idx.store(idx.0, Ordering::Relaxed);
            slot.port.store(u32::from(port.0), Ordering::Relaxed);
            slot.active_tasks.store(0, Ordering::Relaxed);
            slot.ready.store(1, Ordering::Release);
            return Some(RegistrySlot(slot_idx));
        }
    }
    None
}

/// Unregister a previously registered worker slot if still owned by `pid`.
pub fn unregister_worker(slot_id: RegistrySlot, pid: WorkerPid) {
    let Some(reg) = shmem() else {
        return;
    };
    let Some(slot) = reg.slots.get(slot_id.0) else {
        return;
    };
    if slot.pid.load(Ordering::Acquire) != pid.0 {
        return;
    }
    slot.ready.store(0, Ordering::Release);
    let _ = slot
        .pid
        .compare_exchange(pid.0, 0, Ordering::AcqRel, Ordering::Acquire);
}

pub fn adjust_active_tasks(slot_id: RegistrySlot, delta: i32) {
    let Some(reg) = shmem() else {
        return;
    };
    let Some(slot) = reg.slots.get(slot_id.0) else {
        return;
    };
    if delta >= 0 {
        slot.active_tasks.fetch_add(delta as u32, Ordering::AcqRel);
    } else {
        slot.active_tasks
            .fetch_sub(delta.unsigned_abs(), Ordering::AcqRel);
    }
}

/// Return all live, ready loopback workers for `db`, sorted by `WorkerIndex`.
pub fn local_workers_for_db(db: DatabaseOid) -> Vec<(WorkerIndex, WorkerPort)> {
    let Some(reg) = shmem() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for slot in &reg.slots {
        if slot.ready.load(Ordering::Acquire) == 0 {
            continue;
        }
        let pid = slot.pid.load(Ordering::Acquire);
        if pid <= 0 || !pid_is_alive(pid) {
            continue;
        }
        if slot.db_oid.load(Ordering::Relaxed) != db.0 {
            continue;
        }
        let port = slot.port.load(Ordering::Relaxed);
        if port == 0 || port > u32::from(u16::MAX) {
            continue;
        }
        let idx = slot.worker_idx.load(Ordering::Relaxed);
        out.push((WorkerIndex(idx), WorkerPort(port as u16)));
    }
    out.sort_unstable_by_key(|(idx, _)| *idx);
    out.dedup_by_key(|(idx, _)| *idx);
    out
}

/// Return the live `WorkerIndex`es currently registered for `db`.
pub fn live_worker_indices_for_db(db: DatabaseOid) -> Vec<WorkerIndex> {
    local_workers_for_db(db)
        .into_iter()
        .map(|(idx, _)| idx)
        .collect()
}
