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
#![allow(
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    unsafe_op_in_unsafe_fn
)]

use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::{BM25PageSpecialData, PgItem};
use crate::postgres::storage::fsm::FreeSpaceManager;
use crate::postgres::storage::fsm::v2::V2FSM;
use crate::postgres::storage::metadata::MetaPage;
use crate::postgres::storage::utils::{BM25Page, RelationBufferAccess};
use crate::postgres::storage::xlog::{XlogFlag, XlogStyle, finish_xlog};
use pgrx::cmacros::c::Pointer;
use pgrx::pg_sys;
use stable_deref_trait::StableDeref;
use std::mem::size_of;
use std::ops::Deref;
use std::time::{Duration, Instant};

/// A module to help with tracking when/where blocks are acquired and released.
///
/// This has quite a bit of runtime overhead so it is only active when the `block_tracker`
/// feature flag is enabled.
#[cfg(feature = "block_tracker")]
mod block_tracker {
    use crate::api::HashMap;
    use parking_lot::Mutex;
    use pgrx::pg_sys;
    use std::hash::{Hash, Hasher};
    use std::sync::OnceLock;

    #[derive(Debug, Copy, Clone)]
    pub(super) enum TrackedBlock {
        Pinned(pg_sys::BlockNumber),
        Read(pg_sys::BlockNumber),
        Write(pg_sys::BlockNumber),
        Conditional(pg_sys::BlockNumber),
        ConditionalCleanup(pg_sys::BlockNumber),
        Cleanup(pg_sys::BlockNumber),

        // used when a block is being dropped and removed from the tracker
        Drop(pg_sys::BlockNumber),
    }

    impl TrackedBlock {
        #[inline(always)]
        fn number(&self) -> pg_sys::BlockNumber {
            match self {
                TrackedBlock::Pinned(blockno)
                | TrackedBlock::Read(blockno)
                | TrackedBlock::Write(blockno)
                | TrackedBlock::Conditional(blockno)
                | TrackedBlock::ConditionalCleanup(blockno)
                | TrackedBlock::Cleanup(blockno)
                | TrackedBlock::Drop(blockno) => *blockno,
            }
        }
    }

    impl Eq for TrackedBlock {}
    impl PartialEq for TrackedBlock {
        #[inline(always)]
        fn eq(&self, other: &Self) -> bool {
            self.number() == other.number()
        }
    }

    impl Hash for TrackedBlock {
        #[inline(always)]
        fn hash<H: Hasher>(&self, state: &mut H) {
            state.write_u32(self.number());
        }
    }

    pub(super) static BLOCK_TRACKER: OnceLock<
        Mutex<HashMap<TrackedBlock, Option<std::backtrace::Backtrace>>>,
    > = OnceLock::new();

    macro_rules! track {
        // `{{ }}` makes the body a block: without it the tracker's lock guard would stay held
        // until the end of the caller's scope.
        ($style:ident, $blockno:expr) => {{
            use std::collections::hash_map::Entry;

            let blockno = block_tracker::TrackedBlock::$style($blockno);
            assert!(!matches!(blockno, block_tracker::TrackedBlock::Drop(_)), "invalid block style: Drop not allowed");

            let map = block_tracker::BLOCK_TRACKER.get_or_init(|| Default::default());
            let mut lock = map.lock();
            match lock.entry(blockno) {
                Entry::Occupied(existing) => {
                    // having an existing block is okay if the new block follows Postgres' rules for acquiring and releasing buffers
                    let existing_okay = match existing.key() {
                        block_tracker::TrackedBlock::Pinned(_) => {
                            matches!(blockno, block_tracker::TrackedBlock::Pinned(_))
                                || matches!(blockno, block_tracker::TrackedBlock::Read(_))
                                || matches!(blockno, block_tracker::TrackedBlock::Write(_))
                                || matches!(blockno, block_tracker::TrackedBlock::Conditional(_))
                                // Allow ConditionalCleanup/Cleanup from Pinned because:
                                // 1. Multiple segments can share the same pintest_blockno
                                // 2. After one segment pins the block, another segment's recyclable()
                                //    check may try to get a conditional cleanup lock on the same block
                                || matches!(blockno, block_tracker::TrackedBlock::ConditionalCleanup(_))
                                || matches!(blockno, block_tracker::TrackedBlock::Cleanup(_))
                        }
                        block_tracker::TrackedBlock::Read(_) => {
                            matches!(blockno, block_tracker::TrackedBlock::Pinned(_))
                        }
                        block_tracker::TrackedBlock::Write(_) => {
                            matches!(blockno, block_tracker::TrackedBlock::Pinned(_))
                        }
                        block_tracker::TrackedBlock::Conditional(_) => {
                            matches!(blockno, block_tracker::TrackedBlock::Pinned(_))
                        }
                        block_tracker::TrackedBlock::ConditionalCleanup(_) => {
                            matches!(blockno, block_tracker::TrackedBlock::Pinned(_))
                        }
                        block_tracker::TrackedBlock::Cleanup(_) => {
                            matches!(blockno, block_tracker::TrackedBlock::Pinned(_))
                        }
                        block_tracker::TrackedBlock::Drop(_) => panic!("invalid existing block style"),
                    };

                    if !existing_okay {
                        // any other combination is illegal within this process and we'll either WARN or panic
                        // depending on if we're already panicking or not
                        if std::thread::panicking() {
                            pgrx::warning!(
                                "blockno {:?} already opened at {:#?}.\ntried to open {blockno:?} again at {:#?}",
                                existing.key(),
                                existing.get(),
                                std::backtrace::Backtrace::force_capture()
                            )

                        } else {
                            panic!(
                                "blockno {:?} already opened at {:#?}.\ntried to open {blockno:?} again at {:#?}",
                                existing.key(),
                                existing.get(),
                                std::backtrace::Backtrace::force_capture()
                            )
                        }
                    }
                }
                Entry::Vacant(slot) => {
                    slot.insert(Some(std::backtrace::Backtrace::force_capture()));
                }
            }
        }};
    }

    macro_rules! forget {
        ($blockno:expr) => {{
            let map = block_tracker::BLOCK_TRACKER.get_or_init(|| Default::default());
            let mut lock = map.lock();
            lock.remove(&block_tracker::TrackedBlock::Drop($blockno));
        }};
    }

    pub(super) use forget;
    pub(super) use track;
}

/// A noop version of the above `block_tracker` module which is used when the feature flag is not enabled.
///
/// This has zero overhead as it doesn't do anything other than allow the code to compile
#[cfg(not(feature = "block_tracker"))]
mod block_tracker {
    macro_rules! track {
        ($style:ident, $blockno:expr) => {};
    }

    macro_rules! forget {
        ($blockno:expr) => {};
    }

    pub(super) use forget;
    pub(super) use track;
}

#[derive(Debug)]
pub struct Buffer {
    pub(super) pg_buffer: pg_sys::Buffer,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
    /// Read while the buffer is pinned, so `Drop` never asks Postgres for it: after an abort
    /// releases the pin, `BufferGetBlockNumber` fails `Assert(BufferIsPinned)`.
    #[cfg(feature = "block_tracker")]
    blockno: pg_sys::BlockNumber,
}

struct UnlockReleaseBufferOnMainThread {
    pg_buffer: pg_sys::Buffer,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
}

crate::impl_safe_drop!(UnlockReleaseBufferOnMainThread, |self| {
    let pg_buffer = self.pg_buffer;
    self.owner.run_if_live_or_recovery(|| unsafe {
        // Shared buffers (`> 0`) acquire a content LWLock in `LockBuffer`, keeping
        // `InterruptHoldoffCount > 0` until released or cleared by `(Sub)TransactionAbort`. Local
        // `TEMP` buffers (`< 0`) take no LWLock in `LockBuffer`, so when `SearchIndexManifest` or
        // `FFHelper` drops at `EndCustomScan` (outside `HeldInterrupts`), `InterruptHoldoffCount`
        // is `0`; check `LocalRefCount` directly so local `TEMP` buffer pins do not leak.
        let still_held = if pg_buffer < 0 {
            let bufid = (-pg_buffer - 1) as isize;
            !pg_sys::LocalRefCount.is_null()
                && (bufid as i32) < pg_sys::NLocBuffer
                && *pg_sys::LocalRefCount.offset(bufid) > 0
        } else {
            pg_sys::InterruptHoldoffCount > 0
        };
        if still_held {
            pg_sys::UnlockReleaseBuffer(pg_buffer);
        }
    });
});

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because `block_tracker::forget!`
// must run unconditionally (even during panic) for correct bookkeeping. The macro would
// skip the entire body during panic, but we only want to skip the PostgreSQL API call.
impl Drop for Buffer {
    fn drop(&mut self) {
        if self.pg_buffer != pg_sys::InvalidBuffer as pg_sys::Buffer {
            // block_tracker bookkeeping must run unconditionally
            block_tracker::forget!(self.blockno);

            // Skip PostgreSQL cleanup during main-thread panic unwinding to prevent double-panics.
            if (crate::postgres::customscan::mpp::interrupt::is_main_thread()
                && std::thread::panicking())
                || crate::postgres::utils::proc_exit_in_progress()
            {
                return;
            }
            crate::postgres::customscan::mpp::drop_on_main_thread(
                UnlockReleaseBufferOnMainThread {
                    pg_buffer: self.pg_buffer,
                    owner: self.owner,
                },
            );
        }
    }
}

impl Deref for Buffer {
    type Target = pg_sys::Buffer;
    fn deref(&self) -> &Self::Target {
        &self.pg_buffer
    }
}

impl Buffer {
    fn new(pg_buffer: pg_sys::Buffer) -> Self {
        // The unguarded extern, not `pg_sys::IsTransactionState()`: this assert
        // runs on every buffer acquisition, and the pgrx binding's sigsetjmp
        // guard buys nothing for a function that cannot ERROR (see
        // `crate::postgres::utils::IsTransactionState`).
        assert!(
            unsafe { crate::postgres::utils::IsTransactionState() || pg_sys::InRecovery },
            "buffer cannot be allocated outside of a transaction or WAL recovery"
        );
        assert!(pg_buffer != pg_sys::InvalidBuffer as pg_sys::Buffer);
        Self {
            pg_buffer,
            owner: crate::postgres::resowner::ResourceOwnerStamp::current(),
            #[cfg(feature = "block_tracker")]
            blockno: unsafe { pg_sys::BufferGetBlockNumber(pg_buffer) },
        }
    }

    pub fn page(&self) -> Page<'_> {
        let pg_page = unsafe { pgrx::BufferGetPage!(self.pg_buffer).get() };
        Page {
            pg_page,
            _buffer: Some(self),
        }
    }

    /// Converts this Buffer into an ImmutablePage, which is UNLOCKED but still pinned.
    ///
    /// SAFETY: Must only be used with Buffers representing immutable data, which will not be
    /// changed until all pins are dropped and/or a transaction horizon has passed (as enforced by
    /// the FSM, for example).
    pub unsafe fn into_immutable_page(mut self) -> ImmutablePage {
        let (ptr, len) = {
            let page = self.page();
            let slice = page.as_slice();
            (slice.as_ptr(), slice.len())
        };
        // Unlock the buffer, but preserve our pin.
        pg_sys::LockBuffer(self.pg_buffer, pg_sys::BUFFER_LOCK_UNLOCK as _);
        let pg_buffer =
            std::mem::replace(&mut self.pg_buffer, pg_sys::InvalidBuffer as pg_sys::Buffer);
        let owner = self.owner;
        block_tracker::forget!(self.blockno);
        ImmutablePage {
            _pinned_buffer: PinnedBuffer::with_owner(pg_buffer, owner),
            ptr,
            len,
        }
    }

    pub fn number(&self) -> pg_sys::BlockNumber {
        unsafe { pg_sys::BufferGetBlockNumber(self.pg_buffer) }
    }

    pub fn page_size(&self) -> pg_sys::Size {
        pgrx::BufferGetPageSize!(self.pg_buffer).get_usize()
    }

    pub fn upgrade(self, bman: &mut BufferManager) -> BufferMut {
        let blockno = self.number();
        drop(self);

        let style = XlogFlag::ExistingBuffer.into_style(bman.rbufacc.rel());
        let pg_buffer = bman
            .rbufacc
            .get_buffer(blockno, Some(pg_sys::BUFFER_LOCK_EXCLUSIVE));
        block_tracker::track!(Write, blockno);
        BufferMut {
            style,
            dirty: false,
            inner: Buffer::new(pg_buffer),
        }
    }

    pub fn upgrade_conditional(self, bman: &mut BufferManager) -> Option<BufferMut> {
        let blockno = self.number();
        drop(self);

        let style = XlogFlag::ExistingBuffer.into_style(bman.rbufacc.rel());
        let pg_buffer = bman.rbufacc.get_buffer_conditional(blockno)?;
        block_tracker::track!(Write, blockno);
        Some(BufferMut {
            style,
            dirty: false,
            inner: Buffer::new(pg_buffer),
        })
    }

    /// Like [`Buffer::upgrade`] but bounded by `timeout`. Polls
    /// `ConditionalLockBuffer` instead of doing an unbounded `LWLockAcquire`.
    /// Raises a PG error on timeout. Use for contended paths where waiting
    /// forever is worse than failing the query.
    pub fn upgrade_with_timeout(self, bman: &mut BufferManager, timeout: Duration) -> BufferMut {
        let blockno = self.number();
        drop(self);
        bman.get_buffer_mut_with_timeout(blockno, timeout)
    }
}

#[derive(Debug)]
pub struct BufferMut {
    pub(super) style: XlogStyle,
    pub(super) dirty: bool,
    pub(super) inner: Buffer,
}

impl Deref for BufferMut {
    type Target = Buffer;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[cfg(feature = "pg15")]
pub(crate) type IndexLocator = pg_sys::RelFileNode;
#[cfg(not(feature = "pg15"))]
pub(crate) type IndexLocator = pg_sys::RelFileLocator;

crate::impl_safe_drop!(BufferMut, |self| {
    let owner = self.inner.owner;
    owner.run_if_live_or_recovery(|| unsafe {
        // it's safe to either mark buffers dirty or finish the xlog record
        finish_xlog(self)
    });
});

impl BufferMut {
    /// Pins and exclusively locks an existing main-fork block for WAL redo, returning `None` when
    /// the block does not exist (`RBM_NORMAL_NO_LOG`, matching `XLogReadBufferForRedo`).
    pub(crate) unsafe fn read_for_redo(
        locator: IndexLocator,
        blockno: pg_sys::BlockNumber,
        lsn: pg_sys::XLogRecPtr,
    ) -> Option<Self> {
        assert!(pg_sys::InRecovery, "read_for_redo requires WAL recovery");
        if !crate::postgres::storage::block::block_number_is_valid(blockno) {
            return None;
        }
        let pg_buffer = pg_sys::XLogReadBufferExtended(
            locator,
            pg_sys::ForkNumber::MAIN_FORKNUM,
            blockno,
            pg_sys::ReadBufferMode::RBM_NORMAL_NO_LOG,
            pg_sys::InvalidBuffer as pg_sys::Buffer,
        );
        if pg_buffer == pg_sys::InvalidBuffer as pg_sys::Buffer {
            return None;
        }
        pg_sys::LockBuffer(pg_buffer, pg_sys::BUFFER_LOCK_EXCLUSIVE as _);
        block_tracker::track!(Write, blockno);
        Some(Self {
            style: XlogStyle::Redo(lsn),
            dirty: false,
            inner: Buffer::new(pg_buffer),
        })
    }
    pub fn init_page(&mut self) -> PageMut<'_> {
        self.assert_mutable();
        let page_size = self.page_size();
        let page = self.page_mut();
        page.buffer.dirty = true;
        unsafe {
            pg_sys::PageInit(page.pg_page, page_size, size_of::<BM25PageSpecialData>());

            let special = pgrx::PageGetSpecialPointer!(Pointer::from(page.pg_page))
                .get()
                .cast::<BM25PageSpecialData>();
            (*special).next_blockno = pg_sys::InvalidBlockNumber;
            (*special).xmax = pg_sys::InvalidTransactionId;
        }
        page
    }

    pub fn page(&self) -> Page<'_> {
        let pg_page = self.style.get_page(self.inner.pg_buffer);
        Page {
            pg_page,
            _buffer: Some(&self.inner),
        }
    }

    pub fn page_mut(&mut self) -> PageMut<'_> {
        let pg_page = self.style.get_page_mut(self.inner.pg_buffer);
        PageMut {
            buffer: self,
            pg_page,
        }
    }

    pub fn set_dirty(&mut self, is_dirty: bool) {
        self.dirty = is_dirty
    }

    pub fn number(&self) -> pg_sys::BlockNumber {
        self.inner.number()
    }

    pub fn page_size(&self) -> pg_sys::Size {
        self.inner.page_size()
    }

    pub fn into_immutable_page(mut self) -> ImmutablePage {
        assert!(
            !self.dirty,
            "BufferMut::into_immutable_page called on a dirty page"
        );

        let inner = std::mem::replace(
            &mut self.inner,
            Buffer {
                pg_buffer: pg_sys::InvalidBuffer as pg_sys::Buffer,
                owner: crate::postgres::resowner::ResourceOwnerStamp::untracked(),
                #[cfg(feature = "block_tracker")]
                blockno: pg_sys::InvalidBlockNumber,
            },
        );
        unsafe { inner.into_immutable_page() }
    }

    /// Return this [`BufferMut`] instance back to our' Free Space Map, making
    /// it available for future reuse as a new buffer.
    pub fn return_to_fsm_with_when_recyclable(
        self,
        bman: &mut BufferManager,
        when_recyclable: pg_sys::FullTransactionId,
    ) {
        let blockno = self.number();
        drop(self);

        bman.fsm()
            .extend_with_when_recyclable(bman, when_recyclable, std::iter::once(blockno));
    }

    #[track_caller]
    #[inline(always)]
    fn assert_mutable(&self) {
        #[cfg(debug_assertions)]
        {
            match self.style {
                XlogStyle::Unlogged => {}
                XlogStyle::Redo(_) => {
                    assert!(
                        unsafe { pg_sys::InRecovery },
                        "{}: redo buffer mutated outside WAL recovery",
                        std::panic::Location::caller()
                    );
                }
                XlogStyle::FullPageImage | XlogStyle::GenericXlog(_) => {
                    assert!(
                        unsafe { pg_sys::XLogInsertAllowed() },
                        "{}: xlog insert is not allowed",
                        std::panic::Location::caller()
                    );
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct PinnedBuffer {
    pg_buffer: pg_sys::Buffer,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
    /// See [`Buffer`]'s field of the same name.
    #[cfg(feature = "block_tracker")]
    blockno: pg_sys::BlockNumber,
}

struct ReleaseBufferOnMainThread {
    pg_buffer: pg_sys::Buffer,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
}

crate::impl_safe_drop!(ReleaseBufferOnMainThread, |self| {
    let pg_buffer = self.pg_buffer;
    self.owner.run_if_live(|| unsafe {
        pg_sys::ReleaseBuffer(pg_buffer);
    });
});

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because `block_tracker::forget!`
// must run unconditionally (even during panic) for correct bookkeeping. The macro would
// skip the entire body during panic, but we only want to skip the PostgreSQL API call.
impl Drop for PinnedBuffer {
    fn drop(&mut self) {
        // block_tracker bookkeeping must run unconditionally
        block_tracker::forget!(self.blockno);

        // Skip PostgreSQL cleanup during main-thread panic unwinding to prevent double-panics
        if (crate::postgres::customscan::mpp::interrupt::is_main_thread()
            && std::thread::panicking())
            || crate::postgres::utils::proc_exit_in_progress()
        {
            return;
        }
        crate::postgres::customscan::mpp::drop_on_main_thread(ReleaseBufferOnMainThread {
            pg_buffer: self.pg_buffer,
            owner: self.owner,
        });
    }
}

impl PinnedBuffer {
    pub fn new(pg_buffer: pg_sys::Buffer) -> Self {
        Self::with_owner(
            pg_buffer,
            crate::postgres::resowner::ResourceOwnerStamp::current(),
        )
    }

    fn with_owner(
        pg_buffer: pg_sys::Buffer,
        owner: crate::postgres::resowner::ResourceOwnerStamp,
    ) -> Self {
        assert!(pg_buffer != pg_sys::InvalidBuffer as pg_sys::Buffer);
        Self {
            pg_buffer,
            owner,
            #[cfg(feature = "block_tracker")]
            blockno: unsafe { pg_sys::BufferGetBlockNumber(pg_buffer) },
        }
    }

    pub fn number(self) -> pg_sys::BlockNumber {
        unsafe { pg_sys::BufferGetBlockNumber(self.pg_buffer) }
    }

    pub fn pg_buffer(&self) -> pg_sys::Buffer {
        self.pg_buffer
    }
}

/// Borrows a pinned Buffer owned by another struct (rather than acquiring one from the
/// BufferManager), and locks it as BUFFER_LOCK_SHARE for the lifetime of the guard.
#[derive(Debug)]
pub struct BorrowedBuffer {
    pg_buffer: pg_sys::Buffer,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
}

impl BorrowedBuffer {
    /// # Safety
    /// The caller must ensure the underlying `pg_buffer` is valid and pinned for the lifetime of this struct.
    /// This will acquire a share lock on the buffer, and release it on Drop.
    pub unsafe fn from_pg(pg_buffer: pg_sys::Buffer) -> Self {
        assert!(pg_buffer != pg_sys::InvalidBuffer as pg_sys::Buffer);
        let owner = crate::postgres::resowner::ResourceOwnerStamp::current();
        pg_sys::LockBuffer(pg_buffer, pg_sys::BUFFER_LOCK_SHARE as _);
        Self { pg_buffer, owner }
    }
}

crate::impl_safe_drop!(BorrowedBuffer, |self| {
    let pg_buffer = self.pg_buffer;
    self.owner.run_if_live(|| unsafe {
        // Only unlock, don't release
        pg_sys::LockBuffer(pg_buffer, pg_sys::BUFFER_LOCK_UNLOCK as _);
    });
});

pub struct Page<'a> {
    pg_page: pg_sys::Page,

    // we never use this directly, but we hold onto it so that its Drop impl
    // won't run while we're live
    _buffer: Option<&'a Buffer>,
}

impl<'a> Page<'a> {
    #[allow(dead_code)]
    pub fn free_space(&self) -> usize {
        unsafe { pg_sys::PageGetFreeSpace(self.pg_page) }
    }

    pub fn is_empty(&self) -> bool {
        unsafe { pgrx::PageIsEmpty!(Pointer::from(self.pg_page)) }
    }

    pub fn max_offset_number(&self) -> pg_sys::OffsetNumber {
        unsafe { pgrx::PageGetMaxOffsetNumber!(Pointer::from(self.pg_page)).get_as() }
    }

    pub fn deserialize_item<T: From<PgItem>>(
        &self,
        offno: pg_sys::OffsetNumber,
    ) -> Option<(T, pg_sys::Size)> {
        unsafe { self.pg_page.deserialize_item(offno) }
    }

    pub fn read_item(&self, offno: pg_sys::OffsetNumber) -> Option<PgItem> {
        unsafe { self.pg_page.read_item(offno) }
    }

    pub fn header(&self) -> &pg_sys::PageHeaderData {
        unsafe { &*(self.pg_page as *const pg_sys::PageHeaderData) }
    }

    // `PageGetLSN` and `PageSetLSN` are macros on PostgreSQL 15, with no binding; from 16 they
    // are functions.
    pub fn lsn(&self) -> pg_sys::XLogRecPtr {
        #[cfg(feature = "pg15")]
        {
            let lsn = self.header().pd_lsn;
            ((lsn.xlogid as u64) << 32) | lsn.xrecoff as u64
        }
        #[cfg(not(feature = "pg15"))]
        unsafe {
            pg_sys::PageGetLSN(self.pg_page)
        }
    }

    pub fn special<T>(&self) -> &T {
        unsafe {
            &*pgrx::PageGetSpecialPointer!(Pointer::from(self.pg_page))
                .get()
                .cast::<T>()
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        let header_size = std::mem::offset_of!(pg_sys::PageHeaderData, pd_linp);
        let slice_len = self.header().pd_lower as usize - header_size;
        unsafe {
            std::slice::from_raw_parts((self.pg_page as *const u8).add(header_size), slice_len)
        }
    }

    pub fn as_slice_range(&self, offset: usize, len: usize) -> &[u8] {
        let header_size = std::mem::offset_of!(pg_sys::PageHeaderData, pd_linp);
        unsafe {
            std::slice::from_raw_parts((self.pg_page as *const u8).add(header_size + offset), len)
        }
    }

    pub fn contents<T: Copy>(&self) -> T {
        unsafe {
            pgrx::PageGetContents!(Pointer::from(self.pg_page))
                .get()
                .cast::<T>()
                .read_unaligned()
        }
    }

    pub fn contents_ref<T>(&self) -> &'a T {
        unsafe {
            &*pgrx::PageGetContents!(Pointer::from(self.pg_page))
                .get()
                .cast::<T>()
        }
    }

    pub fn next_blockno(&self) -> pg_sys::BlockNumber {
        unsafe {
            let special = pgrx::PageGetSpecialPointer!(Pointer::from(self.pg_page))
                .get()
                .cast::<BM25PageSpecialData>();
            (*special).next_blockno
        }
    }
}

pub struct PageMut<'a> {
    buffer: &'a mut BufferMut,
    pg_page: pg_sys::Page,
}

/// The item pointer `PageAddItemExtended` takes. PG19 removed the `Item` typedef.
#[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18"))]
pub type Item = pg_sys::Item;
/// The item pointer accepted by `PageAddItemExtended`.
#[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
pub type Item = *const std::ffi::c_void;

impl<'a> PageMut<'a> {
    pub fn max_offset_number(&self) -> pg_sys::OffsetNumber {
        unsafe { pgrx::PageGetMaxOffsetNumber!(Pointer::from(self.pg_page)).get_as() }
    }

    pub fn item_is_dead(&self, offno: pg_sys::OffsetNumber) -> bool {
        unsafe {
            let item_id = pgrx::PageGetItemId!(Pointer::from(self.pg_page), offno).get();
            (*item_id).lp_flags() == pg_sys::LP_DEAD
        }
    }

    pub fn mark_item_dead(&mut self, offno: pg_sys::OffsetNumber) {
        self.buffer.assert_mutable();
        let item_id =
            unsafe { &mut *pgrx::PageGetItemId!(Pointer::from(self.pg_page), offno).get() };
        debug_assert!(
            item_id.lp_flags() != pg_sys::LP_DEAD,
            "item is already dead"
        );
        item_id.set_lp_flags(pg_sys::LP_DEAD);
        self.buffer.dirty = true;
    }

    pub fn deserialize_item<T: From<PgItem>>(
        &self,
        offno: pg_sys::OffsetNumber,
    ) -> Option<(T, pg_sys::Size)> {
        unsafe { self.pg_page.deserialize_item(offno) }
    }

    pub fn find_item<T: From<PgItem>, F: Fn(T) -> bool>(
        &self,
        cmp: F,
    ) -> Option<pg_sys::OffsetNumber> {
        let max = self.max_offset_number();
        for offno in pg_sys::FirstOffsetNumber as pg_sys::OffsetNumber..=max {
            let (item, _) = self.deserialize_item::<T>(offno)?;
            if cmp(item) {
                return Some(offno);
            }
        }
        None
    }

    #[must_use]
    #[track_caller]
    pub fn append_item(
        &mut self,
        item: Item,
        size: pg_sys::Size,
        flags: i32,
    ) -> pg_sys::OffsetNumber {
        self.buffer.assert_mutable();
        let offno = unsafe {
            pg_sys::PageAddItemExtended(
                self.pg_page,
                item,
                size,
                pg_sys::InvalidOffsetNumber,
                flags,
            )
        };
        if offno != pg_sys::InvalidOffsetNumber {
            self.buffer.dirty = true;
        }
        offno
    }

    #[must_use]
    pub fn replace_item(
        &mut self,
        offno: pg_sys::OffsetNumber,
        item: Item,
        size: pg_sys::Size,
    ) -> bool {
        self.buffer.assert_mutable();
        assert!(offno != pg_sys::InvalidOffsetNumber);
        let did_replace =
            unsafe { pg_sys::PageIndexTupleOverwrite(self.pg_page, offno, item, size) };
        if did_replace {
            self.buffer.dirty = true;
        }
        did_replace
    }

    pub fn delete_items(&mut self, item_offsets: &mut [pg_sys::OffsetNumber]) {
        self.buffer.assert_mutable();
        // assert the list of item offsets is sorted.  Thanks, stack overflow -- it's too late for me to come up with this on my own
        debug_assert!(item_offsets.windows(2).all(|w| w[0] <= w[1]));
        unsafe {
            pg_sys::PageIndexMultiDelete(
                self.pg_page,
                item_offsets.as_mut_ptr(),
                item_offsets.len() as i32,
            );
            self.buffer.dirty = true;
        }
    }

    pub fn delete_item(&mut self, offno: pg_sys::OffsetNumber) {
        self.buffer.assert_mutable();
        unsafe {
            pg_sys::PageIndexTupleDelete(self.pg_page, offno);
        }
        self.buffer.dirty = true;
    }

    pub fn header(&self) -> &pg_sys::PageHeaderData {
        unsafe { &*(self.pg_page as *const pg_sys::PageHeaderData) }
    }

    pub fn header_mut(&mut self) -> &mut pg_sys::PageHeaderData {
        self.buffer.assert_mutable();
        let header = unsafe { &mut *(self.pg_page as *mut pg_sys::PageHeaderData) };
        self.buffer.dirty = true;
        header
    }

    pub fn set_lsn(&mut self, lsn: pg_sys::XLogRecPtr) {
        self.buffer.assert_mutable();
        #[cfg(feature = "pg15")]
        {
            self.header_mut().pd_lsn = pg_sys::PageXLogRecPtr {
                xlogid: (lsn >> 32) as u32,
                xrecoff: lsn as u32,
            };
        }
        #[cfg(not(feature = "pg15"))]
        unsafe {
            pg_sys::PageSetLSN(self.pg_page, lsn);
        }
        self.buffer.dirty = true;
    }

    pub fn special_mut<T>(&mut self) -> &mut T {
        self.buffer.assert_mutable();
        let special = unsafe {
            &mut *pgrx::PageGetSpecialPointer!(Pointer::from(self.pg_page))
                .get()
                .cast::<T>()
        };
        self.buffer.dirty = true;
        special
    }

    pub fn can_fit(&mut self, len: usize) -> bool {
        let len: u16 = len.try_into().expect("bytes length too large for a page");
        let start = self.header().pd_lower;
        let end = self.header().pd_upper;
        if start + len > end {
            // bytes won't fit here
            return false;
        }
        true
    }

    pub fn free_space_slice_mut(&mut self, len: usize) -> Option<&mut [u8]> {
        self.buffer.assert_mutable();
        let len: u16 = len.try_into().expect("bytes length too large for a page");
        let start = self.header().pd_lower;
        let end = self.header().pd_upper;
        if start + len > end {
            // bytes won't fit here
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        let slice = unsafe {
            std::slice::from_raw_parts_mut(
                (self.pg_page as *mut u8).add(start as usize),
                len as usize,
            )
        };
        self.buffer.dirty = true;
        Some(slice)
    }

    pub fn append_bytes(&mut self, bytes: &[u8]) -> bool {
        self.buffer.assert_mutable();
        let len: u16 = bytes
            .len()
            .try_into()
            .expect("bytes length too large for a page");
        let start = self.header().pd_lower;
        let end = self.header().pd_upper;
        if start + len > end {
            // bytes won't fit here
            return false;
        }
        #[allow(clippy::unnecessary_cast)]
        let slice = unsafe {
            std::slice::from_raw_parts_mut(
                (self.pg_page as *mut u8).add(start as usize),
                len as usize,
            )
        };
        slice.copy_from_slice(bytes);
        self.header_mut().pd_lower += len;
        self.buffer.dirty = true;
        true
    }

    pub fn contents_mut<T>(&mut self) -> &'a mut T {
        const {
            assert!(
                std::mem::size_of::<T>() + std::mem::size_of::<pg_sys::PageHeaderData>()
                    <= u16::MAX as usize
            )
        }
        self.buffer.assert_mutable();
        let contents = unsafe {
            let contents = pgrx::PageGetContents!(Pointer::from(self.pg_page))
                .get()
                .cast::<T>();

            // adjust pd_lower so full-page images include `T` instead of dropping it as the hole
            let header = self.pg_page.cast::<pg_sys::PageHeaderData>();
            (*header).pd_lower = (contents.add(1) as usize - header as usize) as u16;

            &mut *contents
        };
        self.buffer.dirty = true;
        contents
    }

    pub fn next_blockno(&self) -> pg_sys::BlockNumber {
        unsafe {
            let special = pgrx::PageGetSpecialPointer!(Pointer::from(self.pg_page))
                .get()
                .cast::<BM25PageSpecialData>();
            (*special).next_blockno
        }
    }
}

pub trait PageHeaderMethods {
    fn free_space(&self) -> usize;
}

impl PageHeaderMethods for pg_sys::PageHeaderData {
    fn free_space(&self) -> usize {
        self.pd_upper as usize - self.pd_lower as usize
    }
}

#[derive(Clone, Debug)]
pub struct BufferManager {
    rbufacc: RelationBufferAccess,
    fsm_blockno: Option<pg_sys::BlockNumber>,
}

impl BufferManager {
    pub fn set_io_stats(&mut self, stats: Option<crate::index::reader::io_stats::ComponentStats>) {
        self.rbufacc.io_stats = stats;
    }

    /// Makes this manager's reads of existing blocks go through the backend's bulk-read strategy.
    pub fn set_bulk_read(&mut self) {
        self.rbufacc.bulk_read = true;
    }

    pub fn new(rel: &PgSearchRelation) -> Self {
        Self {
            rbufacc: RelationBufferAccess::open(rel),
            fsm_blockno: None,
        }
    }

    pub fn fsm(&mut self) -> impl FreeSpaceManager + use<> {
        let fsm_blockno = *self
            .fsm_blockno
            .get_or_insert_with(|| MetaPage::open(self.rbufacc.rel()).fsm());
        V2FSM::open(fsm_blockno)
    }

    pub fn buffer_access(&self) -> &RelationBufferAccess {
        &self.rbufacc
    }

    #[must_use]
    pub fn new_buffer(&mut self) -> BufferMut {
        let pg_buffer = self
            .fsm()
            .pop(self)
            .map(|blockno| {
                block_tracker::track!(Write, blockno);
                self.rbufacc.get_buffer_extended(
                    blockno,
                    std::ptr::null_mut(),
                    pg_sys::ReadBufferMode::RBM_ZERO_AND_LOCK,
                    None,
                )
            })
            .unwrap_or_else(|| {
                #[allow(clippy::let_and_return)]
                let pg_buffer = self.rbufacc.new_buffer();
                block_tracker::track!(Write, unsafe { pg_sys::BufferGetBlockNumber(pg_buffer) });
                pg_buffer
            });

        BufferMut {
            style: XlogFlag::NewBuffer.into_style(self.rbufacc.rel()),
            dirty: false,
            inner: Buffer::new(pg_buffer),
        }
    }

    /// Like `new_buffer`, but returns an iterator of buffers instead.
    /// This is better than calling `new_buffer` multiple times because it avoids potentially
    /// locking the relation for every new buffer.
    pub fn new_buffers(&mut self, npages: usize) -> Box<dyn Iterator<Item = BufferMut>> {
        if npages == 0 {
            return Box::new(std::iter::empty());
        } else if npages == 1 {
            return Box::new(std::iter::once(self.new_buffer()));
        }

        let buffer_access = self.buffer_access().clone();
        let rel = buffer_access.rel().clone();

        let mut fsm_blocknos = self.fsm().drain(self, npages).map(move |blockno| {
            block_tracker::track!(Write, blockno);
            let pg_buffer = buffer_access.get_buffer_extended(
                blockno,
                std::ptr::null_mut(),
                pg_sys::ReadBufferMode::RBM_ZERO_AND_LOCK,
                None,
            );
            BufferMut {
                // one might think that XlogFlag::ExistingBuffer would be the right style here.
                // However, it's really not.
                //
                // ExistingBuffer asks Postgres to generate diffs for the page but since we're
                // returning this existing buffer from the FSM in response to the caller asking for
                // "new buffers", they're most likely going to change every byte on the page anyway,
                // so we avoid the diff calculation by using NewBuffer
                style: XlogFlag::NewBuffer.into_style(&rel),
                dirty: false,
                inner: Buffer::new(pg_buffer),
            }
        });

        let bman = self.clone();
        let mut remaining_from_fsm = npages;
        let mut new_buffers = None;
        let buffers = std::iter::from_fn(move || {
            if remaining_from_fsm == 0 {
                // got all we wanted from the fsm
                return None;
            }

            if let Some(from_fsm) = fsm_blocknos.next() {
                remaining_from_fsm -= 1;
                return Some(from_fsm);
            }

            if new_buffers.is_none() {
                // the fsm didn't give us all the buffers we asked for, so we need to get the rest
                // by extending the relation with brand new buffers
                let rel = bman.buffer_access().rel().clone();
                new_buffers = Some(bman.buffer_access().new_buffers(remaining_from_fsm).map(
                    move |pg_buffer| {
                        block_tracker::track!(Write, unsafe {
                            pg_sys::BufferGetBlockNumber(pg_buffer)
                        });
                        BufferMut {
                            style: XlogFlag::NewBuffer.into_style(&rel),
                            dirty: false,
                            inner: Buffer::new(pg_buffer),
                        }
                    },
                ));
            }

            new_buffers.as_mut().unwrap().next()
        });

        Box::new(buffers)
    }

    pub fn pinned_buffer(&self, blockno: pg_sys::BlockNumber) -> PinnedBuffer {
        let pg_buffer = self.rbufacc.get_buffer(blockno, None);
        block_tracker::track!(Pinned, blockno);
        PinnedBuffer::new(pg_buffer)
    }

    pub fn get_buffer(&self, blockno: pg_sys::BlockNumber) -> Buffer {
        let pg_buffer = self
            .rbufacc
            .get_buffer(blockno, Some(pg_sys::BUFFER_LOCK_SHARE));

        block_tracker::track!(Read, blockno);
        Buffer::new(pg_buffer)
    }

    ///
    /// A convenience wrapper around `get_buffer` to handle acquiring a lock on the Buffer for the
    /// given blockno before releasing the lock on the given Buffer.
    ///
    /// Useful for hand-over-hand locking.
    ///
    pub fn get_buffer_exchange(&self, blockno: pg_sys::BlockNumber, old_buffer: Buffer) -> Buffer {
        let buffer = self.get_buffer(blockno);
        std::mem::drop(old_buffer);
        buffer
    }

    pub fn get_buffer_mut(&mut self, blockno: pg_sys::BlockNumber) -> BufferMut {
        let pg_buffer = self
            .rbufacc
            .get_buffer(blockno, Some(pg_sys::BUFFER_LOCK_EXCLUSIVE));

        block_tracker::track!(Write, blockno);
        BufferMut {
            style: XlogFlag::ExistingBuffer.into_style(self.rbufacc.rel()),
            dirty: false,
            inner: Buffer::new(pg_buffer),
        }
    }

    pub(crate) fn get_buffer_mut_unlogged(&mut self, blockno: pg_sys::BlockNumber) -> BufferMut {
        let pg_buffer = self
            .rbufacc
            .get_buffer(blockno, Some(pg_sys::BUFFER_LOCK_EXCLUSIVE));

        block_tracker::track!(Write, blockno);
        BufferMut {
            style: XlogStyle::Unlogged,
            dirty: false,
            inner: Buffer::new(pg_buffer),
        }
    }

    /// Pins up to `XLOG_FPI_BATCH_SIZE` fresh buffers (from the FSM and/or bulk relation
    /// extension) without holding any buffer content locks across FSM lookups, `ReadBuffer`,
    /// or relation extension. Callers acquire locks only via [`UnloggedBufferBatch::next`] and
    /// must WAL-log every mutated buffer with [`crate::postgres::storage::xlog::log_newpage_buffers`]
    /// before releasing it.
    pub(crate) fn new_buffers_unlogged(&mut self, npages: usize) -> UnloggedBufferBatch {
        const MAX_BATCH: usize = crate::postgres::storage::xlog::XLOG_FPI_BATCH_SIZE;
        assert!(
            npages <= MAX_BATCH,
            "new_buffers_unlogged: npages={npages} exceeds XLOG_FPI_BATCH_SIZE ({MAX_BATCH})"
        );
        let fsm_vec: Vec<pg_sys::BlockNumber> = if npages == 0 {
            Vec::new()
        } else {
            self.fsm().drain(self, npages).collect()
        };
        let mut batch = UnloggedBufferBatch {
            buffers: [pg_sys::InvalidBuffer as pg_sys::Buffer; MAX_BATCH],
            pos: 0,
            len: 0,
            owner: crate::postgres::resowner::ResourceOwnerStamp::current(),
        };
        for blockno in fsm_vec {
            let pg_buffer = self.rbufacc.get_buffer_extended(
                blockno,
                std::ptr::null_mut(),
                pg_sys::ReadBufferMode::RBM_ZERO_AND_LOCK,
                None,
            );
            // Release the content lock immediately while keeping the pin so no
            // buffer locks are held across subsequent ReadBuffer / extension calls.
            unsafe {
                pg_sys::LockBuffer(pg_buffer, pg_sys::BUFFER_LOCK_UNLOCK as _);
            }
            batch.buffers[batch.len] = pg_buffer;
            batch.len += 1;
        }
        let extend_count = npages - batch.len;
        if extend_count > 0 {
            let (extended, extended_len) = self.rbufacc.bulk_extend_pinned(extend_count);
            batch.buffers[batch.len..batch.len + extended_len]
                .copy_from_slice(&extended[..extended_len]);
            batch.len += extended_len;
        }
        batch
    }

    /// Like [`Self::get_buffer_mut`] but bounded by `timeout`. Pins the buffer
    /// and then polls `ConditionalLockBuffer` until either the EXCLUSIVE lock
    /// is granted or the deadline passes. On timeout the pin is released and
    /// `pgrx::error!` is raised so the query fails instead of hanging.
    ///
    /// Use for paths where an unbounded wait would mask a leaked lock holder
    /// (e.g. the FSM root during parallel index work).
    pub fn get_buffer_mut_with_timeout(
        &mut self,
        blockno: pg_sys::BlockNumber,
        timeout: Duration,
    ) -> BufferMut {
        let pg_buffer = self.rbufacc.get_buffer(blockno, None);
        let start = Instant::now();
        let warn_after = Duration::from_secs(5);
        let mut warned = false;
        let poll_us: std::os::raw::c_long = 1_000;

        loop {
            if unsafe { pg_sys::ConditionalLockBuffer(pg_buffer) } {
                block_tracker::track!(Write, blockno);
                return BufferMut {
                    style: XlogFlag::ExistingBuffer.into_style(self.rbufacc.rel()),
                    dirty: false,
                    inner: Buffer::new(pg_buffer),
                };
            }

            let elapsed = start.elapsed();
            if elapsed >= timeout {
                unsafe { pg_sys::ReleaseBuffer(pg_buffer) };
                pgrx::error!(
                    "pg_search: could not acquire EXCLUSIVE lock on blockno {} within {}s. \
                     This usually means another backend leaked a SHARE lock on this page. \
                     Failing the query so the system can recover instead of deadlocking.",
                    blockno,
                    timeout.as_secs()
                );
            }

            if !warned && elapsed >= warn_after {
                pgrx::warning!(
                    "pg_search: still waiting for EXCLUSIVE lock on blockno {} after {}ms",
                    blockno,
                    elapsed.as_millis()
                );
                warned = true;
            }

            unsafe {
                pgrx::check_for_interrupts();
                pg_sys::pg_usleep(poll_us);
            }
        }
    }

    ///
    /// See `get_buffer_exchange`.
    ///
    pub fn get_buffer_exchange_mut(
        &mut self,
        blockno: pg_sys::BlockNumber,
        old_buffer: BufferMut,
    ) -> BufferMut {
        let buffer = self.get_buffer_mut(blockno);
        std::mem::drop(old_buffer);
        buffer
    }

    #[allow(dead_code)]
    pub fn get_buffer_conditional(&mut self, blockno: pg_sys::BlockNumber) -> Option<BufferMut> {
        unsafe {
            let pg_buffer = self.rbufacc.get_buffer(blockno, None);
            if pg_sys::ConditionalLockBuffer(pg_buffer) {
                block_tracker::track!(Conditional, blockno);
                Some(BufferMut {
                    style: XlogFlag::ExistingBuffer.into_style(self.rbufacc.rel()),
                    dirty: false,
                    inner: Buffer::new(pg_buffer),
                })
            } else {
                pg_sys::ReleaseBuffer(pg_buffer);
                None
            }
        }
    }

    pub fn get_buffer_for_cleanup(&mut self, blockno: pg_sys::BlockNumber) -> BufferMut {
        unsafe {
            let pg_buffer = self.rbufacc.get_buffer(blockno, None);
            block_tracker::track!(Cleanup, blockno);
            // Forgets a block tracked before `LockBufferForCleanup` if that call errors out: pgrx
            // runs `Drop` handlers when a function it wraps raises an ERROR.
            // NOTE: We intentionally do NOT use `impl_safe_drop!` here because the guard exists to
            // run while an ERROR unwinds, and its body is only tracker bookkeeping.
            let guard = std::mem::DropGuard::new((), |()| {
                block_tracker::forget!(blockno);
            });

            pg_sys::LockBufferForCleanup(pg_buffer);

            // Hand over tracking responsibility to BufferMut's Drop
            std::mem::DropGuard::dismiss(guard);

            BufferMut {
                style: XlogFlag::ExistingBuffer.into_style(self.rbufacc.rel()),
                dirty: false,
                inner: Buffer::new(pg_buffer),
            }
        }
    }

    pub fn get_buffer_for_cleanup_conditional(
        &mut self,
        blockno: pg_sys::BlockNumber,
    ) -> Option<BufferMut> {
        unsafe {
            let pg_buffer = self.rbufacc.get_buffer(blockno, None);
            if pg_sys::ConditionalLockBufferForCleanup(pg_buffer) {
                block_tracker::track!(ConditionalCleanup, blockno);
                Some(BufferMut {
                    style: XlogFlag::ExistingBuffer.into_style(self.rbufacc.rel()),
                    dirty: false,
                    inner: Buffer::new(pg_buffer),
                })
            } else {
                pg_sys::ReleaseBuffer(pg_buffer);
                None
            }
        }
    }

    pub fn page_is_empty(&self, blockno: pg_sys::BlockNumber) -> bool {
        self.get_buffer(blockno).page().is_empty()
    }

    pub fn is_create_index(&self) -> bool {
        self.rbufacc.rel().is_create_index()
    }
}

pub(crate) struct UnloggedBufferBatch {
    buffers: [pg_sys::Buffer; crate::postgres::storage::xlog::XLOG_FPI_BATCH_SIZE],
    pos: usize,
    len: usize,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
}

crate::impl_safe_drop!(UnloggedBufferBatch, |self| {
    let owner = self.owner;
    owner.run_if_live(|| unsafe {
        for &pg_buffer in &self.buffers[self.pos..self.len] {
            pg_sys::ReleaseBuffer(pg_buffer);
        }
    });
});

impl Iterator for UnloggedBufferBatch {
    type Item = BufferMut;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos < self.len {
            let pg_buffer = self.buffers[self.pos];
            self.pos += 1;
            unsafe {
                pg_sys::LockBuffer(pg_buffer, pg_sys::BUFFER_LOCK_EXCLUSIVE as _);
            }
            block_tracker::track!(Write, unsafe { pg_sys::BufferGetBlockNumber(pg_buffer) });
            return Some(BufferMut {
                style: XlogStyle::Unlogged,
                dirty: false,
                inner: Buffer::new(pg_buffer),
            });
        }

        None
    }
}

/// Directly create a new buffer in the specified relation via extension, bypassing the Free Space Map,
/// and initialize it as a new page.
pub fn init_new_buffer(rel: &PgSearchRelation) -> BufferMut {
    let rbacc = RelationBufferAccess::open(rel);
    let pg_buffer = rbacc.new_buffer();

    let mut buffer = BufferMut {
        style: XlogFlag::NewBuffer.into_style(rel),
        dirty: false,
        inner: Buffer::new(pg_buffer),
    };
    let mut page = buffer.init_page();
    let special = page.special_mut::<BM25PageSpecialData>();
    special.next_blockno = pg_sys::InvalidBlockNumber;
    special.xmax = pg_sys::InvalidTransactionId;
    buffer
}

#[derive(Debug)]
pub struct ImmutablePage {
    _pinned_buffer: PinnedBuffer,
    ptr: *const u8,
    len: usize,
}

impl Deref for ImmutablePage {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        // It's safe to form this slice because `self` owns `_pinned_buffer`,
        // which keeps the underlying page data alive and pinned in memory.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

unsafe impl StableDeref for ImmutablePage {}
unsafe impl Send for ImmutablePage {}
unsafe impl Sync for ImmutablePage {}
