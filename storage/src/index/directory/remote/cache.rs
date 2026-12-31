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

use crate::postgres::customscan::mpp::run_on_main_thread;
use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting, pg_guard, pg_sys};
use std::ffi::CStr;
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

const KIB: usize = 1024;
const DEFAULT_SCRATCH_KB: i32 = 16 * 1024 * 1024;
const LOCK_NAME: &CStr = c"pg_search_s3";
static SCRATCH: GucSetting<i32> = GucSetting::<i32>::new(DEFAULT_SCRATCH_KB);
static SHARED: AtomicPtr<Header> = AtomicPtr::new(ptr::null_mut());
static mut PREV_REQUEST: pg_sys::shmem_request_hook_type = None;
static mut PREV_STARTUP: pg_sys::shmem_startup_hook_type = None;

pub(super) fn init() {
    GucRegistry::define_int_guc(
        c"paradedb.s3_scratch_size",
        c"Total S3 segment staging budget",
        c"Shared across all builds, inserts and merges.",
        &SCRATCH,
        1,
        i32::MAX,
        GucContext::Postmaster,
        GucFlags::UNIT_KB,
    );
    unsafe {
        if pg_sys::process_shared_preload_libraries_in_progress {
            PREV_REQUEST = pg_sys::shmem_request_hook;
            pg_sys::shmem_request_hook = Some(request);
            PREV_STARTUP = pg_sys::shmem_startup_hook;
            pg_sys::shmem_startup_hook = Some(startup);
        }
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn request() {
    unsafe {
        if let Some(prev) = PREV_REQUEST {
            prev()
        }
        pg_sys::RequestAddinShmemSpace(size_of::<Header>());
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn startup() {
    unsafe {
        if let Some(prev) = PREV_STARTUP {
            prev()
        }
        let mut found = false;
        let header = pg_sys::ShmemInitStruct(LOCK_NAME.as_ptr(), size_of::<Header>(), &mut found)
            .cast::<Header>();
        if !found {
            ptr::write_bytes(header.cast::<u8>(), 0, size_of::<Header>());
            (*header).limit = SCRATCH.get() as u64 * KIB as u64;
        }
        SHARED.store(header, Ordering::Release);
    }
}

#[repr(C)]
struct Header {
    scratch: AtomicU64,
    limit: u64,
}

fn header() -> Option<&'static Header> {
    unsafe { SHARED.load(Ordering::Acquire).as_ref() }
}

static EXIT_REGISTERED: AtomicBool = AtomicBool::new(false);
static BACKEND_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe extern "C-unwind" fn release_scratch(_code: i32, _arg: pg_sys::Datum) {
    if let Some(h) = header() {
        h.scratch
            .fetch_sub(BACKEND_BYTES.swap(0, Ordering::Relaxed), Ordering::Relaxed);
    }
}

pub struct Scratch(u64);
impl Default for Scratch {
    fn default() -> Self {
        if !EXIT_REGISTERED.load(Ordering::Relaxed) {
            run_on_main_thread(|_| unsafe {
                if !EXIT_REGISTERED.load(Ordering::Relaxed) {
                    pg_sys::on_shmem_exit(Some(release_scratch), pg_sys::Datum::from(0));
                    EXIT_REGISTERED.store(true, Ordering::Relaxed);
                }
            });
        }
        Self(0)
    }
}
impl Scratch {
    pub fn reserve(&mut self, len: usize) -> io::Result<()> {
        let h =
            header().ok_or_else(|| io::Error::other("S3 scratch requires pg_search preload"))?;
        let len = len as u64;
        h.scratch
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(len).filter(|v| *v <= h.limit)
            })
            .map_err(|_| io::Error::other("paradedb.s3_scratch_size exceeded"))?;
        BACKEND_BYTES.fetch_add(len, Ordering::Relaxed);
        self.0 += len;
        Ok(())
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because scratch accounting uses only atomics and must run during unwinding.
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(h) = header() {
            BACKEND_BYTES.fetch_sub(self.0, Ordering::Relaxed);
            h.scratch.fetch_sub(self.0, Ordering::Relaxed);
        }
    }
}
