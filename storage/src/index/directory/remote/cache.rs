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

use super::read_cancel_pending;
use crate::index::reader::io_stats::ExplainIo;
use crate::postgres::customscan::mpp::run_on_main_thread;
use anyhow::{Context, Result, ensure};
use paradedb_s3::{BLOCK_BYTES, DigestBytes, RequestCancelled};
use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting, pg_guard, pg_sys};
use rustix::fs::OFlags;
use std::cell::UnsafeCell;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, OpenOptions, read_dir};
use std::io;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::ptr;
use std::slice;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

const KIB: usize = 1024;
const DEFAULT_SCRATCH_KB: i32 = 16 * 1024 * 1024;
const LOCK_NAME: &CStr = c"pg_search_s3";
const USAGE_LIMIT: u8 = 3;
const RECHECK: Duration = Duration::from_millis(2);

static DIR: GucSetting<Option<CString>> = GucSetting::<Option<CString>>::new(None);
static SIZE: GucSetting<i32> = GucSetting::<i32>::new(0);
static SCRATCH: GucSetting<i32> = GucSetting::<i32>::new(DEFAULT_SCRATCH_KB);
static FILE: OnceLock<File> = OnceLock::new();
static SHARED: AtomicPtr<Header> = AtomicPtr::new(ptr::null_mut());
static mut PREV_REQUEST: pg_sys::shmem_request_hook_type = None;
static mut PREV_STARTUP: pg_sys::shmem_startup_hook_type = None;

pub(super) fn init() {
    GucRegistry::define_string_guc(
        c"paradedb.s3_cache_dir",
        c"Directory for cached S3 blocks",
        c"Private directory outside PGDATA and tablespaces.",
        &DIR,
        GucContext::Postmaster,
        GucFlags::SUPERUSER_ONLY,
    );
    GucRegistry::define_int_guc(
        c"paradedb.s3_cache_size",
        c"Size of the instance S3 read cache",
        c"Zero disables disk caching.",
        &SIZE,
        0,
        i32::MAX,
        GucContext::Postmaster,
        GucFlags::UNIT_KB,
    );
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

fn slots() -> usize {
    SIZE.get() as usize * KIB / BLOCK_BYTES
}
fn bytes() -> usize {
    size_of::<Header>() + slots() * size_of::<Slot>()
}

#[pg_guard]
unsafe extern "C-unwind" fn request() {
    unsafe {
        if let Some(prev) = PREV_REQUEST {
            prev()
        }
        pg_sys::RequestAddinShmemSpace(bytes());
        ExplainIo::request_shmem();
    }
}

fn private_file() -> Result<File> {
    let configured = DIR.get().context("s3_cache_dir is required")?;
    let path = Path::new(OsStr::from_bytes(configured.to_bytes()));
    ensure!(path.is_absolute(), "s3_cache_dir must be absolute");
    let path = path.canonicalize()?;
    let data = unsafe { CStr::from_ptr(pg_sys::DataDir) };
    let data = Path::new(OsStr::from_bytes(data.to_bytes())).canonicalize()?;
    ensure!(!path.starts_with(&data), "s3_cache_dir is inside PGDATA");
    for entry in read_dir(data.join("pg_tblspc"))? {
        ensure!(
            !path.starts_with(entry?.path().canonicalize()?),
            "s3_cache_dir is inside a tablespace"
        );
    }
    let dir = path.metadata()?;
    ensure!(
        dir.is_dir() && dir.mode() & 0o077 == 0,
        "s3_cache_dir must be private"
    );
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path.join("pg_search_s3.cache"))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1
            && metadata.uid() == dir.uid(),
        "unsafe S3 cache file"
    );
    file.try_lock()?;
    file.set_len(0)?;
    file.set_len((slots() * BLOCK_BYTES) as u64)?;
    Ok(file)
}

#[pg_guard]
unsafe extern "C-unwind" fn startup() {
    unsafe {
        if let Some(prev) = PREV_STARTUP {
            prev()
        }
        ExplainIo::init_shmem();
        let mut found = false;
        let header =
            pg_sys::ShmemInitStruct(LOCK_NAME.as_ptr(), bytes(), &mut found).cast::<Header>();
        if !found {
            ptr::write_bytes(header.cast::<u8>(), 0, bytes());
            (*header).limit = SCRATCH.get() as u64 * KIB as u64;
            (*header).count = slots();
        }
        if slots() > 0 && FILE.get().is_none() {
            match private_file() {
                Ok(file) => {
                    let _ = FILE.set(file);
                }
                Err(e) => pgrx::warning!("S3 read cache disabled: {e}"),
            }
        }
        SHARED.store(header, Ordering::Release);
    }
}

#[repr(C)]
struct Header {
    scratch: AtomicU64,
    limit: u64,
    count: usize,
    hand: UnsafeCell<usize>,
    locked: AtomicBool,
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

// One-based chains use the head field independently of the slot's own contents.
#[repr(C)]
struct Slot {
    key: DigestBytes,
    head: u32,
    next: u32,
    pins: u32,
    filling: bool,
    usage: u8,
    valid: bool,
}

struct Unlock<'a>(&'a AtomicBool);

// We intentionally do NOT use `impl_safe_drop!` here because the atomic lock must be released even during unwinding.
impl Drop for Unlock<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Header {
    fn locked<T>(&self, op: impl FnOnce(&mut [Slot], &mut usize) -> T) -> T {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            thread::yield_now();
        }
        let _guard = Unlock(&self.locked);
        // Only the holder borrows the slot array and sweep hand. No PostgreSQL calls or I/O here.
        unsafe {
            let slots = slice::from_raw_parts_mut(
                ptr::from_ref(self).add(1).cast_mut().cast::<Slot>(),
                self.count,
            );
            op(slots, &mut *self.hand.get())
        }
    }
}

fn bucket(key: &DigestBytes, count: usize) -> usize {
    u32::from_le_bytes(key[..size_of::<u32>()].try_into().unwrap()) as usize % count
}

pub(super) enum Probe {
    Hit(Pin),
    Fill(Pin),
    Busy,
    Bypass,
}

pub(super) struct Pin {
    index: usize,
    filling: bool,
}

impl Pin {
    pub fn read(&self, range: Range<usize>) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; range.len()];
        FILE.get()
            .unwrap()
            .read_exact_at(&mut bytes, (self.index * BLOCK_BYTES + range.start) as u64)?;
        Ok(bytes)
    }

    pub fn invalidate(&self) {
        header()
            .unwrap()
            .locked(|slots, _| slots[self.index].valid = false);
    }

    pub fn publish(mut self, bytes: &[u8]) {
        if FILE
            .get()
            .unwrap()
            .write_all_at(bytes, (self.index * BLOCK_BYTES) as u64)
            .is_ok()
        {
            header().unwrap().locked(|slots, _| {
                let slot = &mut slots[self.index];
                slot.valid = true;
                slot.filling = false;
                slot.usage = 1;
            });
            self.filling = false;
        }
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because a failed read must release its slot without calling Postgres.
impl Drop for Pin {
    fn drop(&mut self) {
        header().unwrap().locked(|slots, _| {
            let slot = &mut slots[self.index];
            slot.pins -= 1;
            if self.filling {
                slot.filling = false;
            }
        });
    }
}

pub(super) fn probe(key: DigestBytes, admit: bool) -> Probe {
    let Some(h) = header().filter(|h| h.count > 0 && FILE.get().is_some()) else {
        return Probe::Bypass;
    };
    h.locked(|slots, hand| {
        let hash = bucket(&key, slots.len());
        let mut link = slots[hash].head;
        while link != 0 {
            let index = link as usize - 1;
            let slot = &mut slots[index];
            if slot.key == key {
                if slot.filling {
                    return Probe::Busy;
                }
                if slot.valid {
                    slot.pins += 1;
                    if admit {
                        slot.usage = (slot.usage + 1).min(USAGE_LIMIT);
                    }
                    return Probe::Hit(Pin {
                        index,
                        filling: false,
                    });
                }
            }
            link = slot.next;
        }
        if !admit {
            return Probe::Bypass;
        }
        for _ in 0..slots.len() * (usize::from(USAGE_LIMIT) + 1) {
            let index = *hand;
            *hand = (*hand + 1) % slots.len();
            let slot = &mut slots[index];
            if slot.pins != 0 {
                continue;
            }
            if slot.usage > 0 && slot.valid {
                slot.usage -= 1;
                continue;
            }
            let old = slot.key;
            let next = slot.next;
            let previous = bucket(&old, slots.len());
            let id = index as u32 + 1;
            let mut prior = slots[previous].head;
            if prior == id {
                slots[previous].head = next;
            } else {
                while prior != 0 {
                    let prev = &mut slots[prior as usize - 1];
                    if prev.next == id {
                        prev.next = next;
                        break;
                    }
                    prior = prev.next;
                }
            }
            let next = slots[hash].head;
            slots[hash].head = id;
            slots[index] = Slot {
                key,
                head: slots[index].head,
                next,
                pins: 1,
                filling: true,
                usage: 0,
                valid: false,
            };
            return Probe::Fill(Pin {
                index,
                filling: true,
            });
        }
        Probe::Bypass
    })
}

pub(super) fn wait() -> Result<()> {
    ensure!(!read_cancel_pending(), RequestCancelled);
    thread::sleep(RECHECK);
    Ok(())
}
