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

use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::buffer::BufferMut;
use pgrx::pg_sys;
use std::ptr::NonNull;

pub(crate) const XLOG_FPI_BATCH_SIZE: usize = pg_sys::XLR_MAX_BLOCK_ID as usize;

#[derive(Debug, Copy, Clone, Default)]
#[repr(i32)]
pub enum XlogFlag {
    #[default]
    ExistingBuffer = 0,
    NewBuffer = pg_sys::GENERIC_XLOG_FULL_IMAGE as i32,
}

impl XlogFlag {
    pub fn into_style(self, rel: &PgSearchRelation) -> XlogStyle {
        if rel.need_wal() {
            match self {
                XlogFlag::ExistingBuffer => unsafe {
                    XlogStyle::GenericXlog(GenericXlogState::Uninitialized {
                        rel: NonNull::new_unchecked(rel.as_ptr()),
                        flag: self,
                    })
                },
                XlogFlag::NewBuffer => XlogStyle::FullPageImage,
            }
        } else {
            XlogStyle::Unlogged
        }
    }
}

#[derive(Debug)]
pub enum GenericXlogState {
    Uninitialized {
        rel: NonNull<pg_sys::RelationData>,
        flag: XlogFlag,
    },
    Modified {
        pg_state: NonNull<pg_sys::GenericXLogState>,
        pg_page: pg_sys::Page,
    },
}

#[derive(Debug)]
pub enum XlogStyle {
    Unlogged,
    Redo(pg_sys::XLogRecPtr),
    GenericXlog(GenericXlogState),
    FullPageImage,
}

impl XlogStyle {
    pub fn get_page(&self, buffer: pg_sys::Buffer) -> pg_sys::Page {
        unsafe {
            match self {
                XlogStyle::GenericXlog(GenericXlogState::Modified { pg_page, .. }) => *pg_page,
                _ => pgrx::BufferGetPage!(buffer).get(),
            }
        }
    }

    pub fn get_page_mut(&mut self, buffer: pg_sys::Buffer) -> pg_sys::Page {
        unsafe {
            match self {
                XlogStyle::Unlogged | XlogStyle::Redo(_) | XlogStyle::FullPageImage => {
                    pgrx::BufferGetPage!(buffer).get()
                }
                XlogStyle::GenericXlog(GenericXlogState::Uninitialized { rel, flag }) => {
                    let pg_state = pg_sys::GenericXLogStart(rel.as_ptr());
                    let pg_page = pg_sys::GenericXLogRegisterBuffer(pg_state, buffer, *flag as _);
                    let state = GenericXlogState::Modified {
                        pg_state: NonNull::new_unchecked(pg_state),
                        pg_page,
                    };
                    *self = XlogStyle::GenericXlog(state);
                    pg_page
                }
                XlogStyle::GenericXlog(GenericXlogState::Modified { pg_page, .. }) => *pg_page,
            }
        }
    }
}

pub unsafe fn finish_xlog(buffer: &mut BufferMut) {
    if buffer.dirty {
        match buffer.style {
            XlogStyle::Unlogged => {
                pg_sys::MarkBufferDirty(buffer.pg_buffer);
            }

            XlogStyle::Redo(lsn) => {
                buffer.page_mut().set_lsn(lsn);
                pg_sys::MarkBufferDirty(buffer.pg_buffer);
            }

            XlogStyle::FullPageImage => {
                pg_sys::CritSectionCount += 1;
                pg_sys::MarkBufferDirty(buffer.pg_buffer);
                pg_sys::log_newpage_buffer(buffer.pg_buffer, true);
                pg_sys::CritSectionCount -= 1;
            }

            XlogStyle::GenericXlog(GenericXlogState::Uninitialized { .. }) => {
                // noop
            }

            XlogStyle::GenericXlog(GenericXlogState::Modified { pg_state, .. }) => {
                pg_sys::GenericXLogFinish(pg_state.as_ptr());
            }
        }
    } else {
        match buffer.style {
            XlogStyle::GenericXlog(GenericXlogState::Modified { pg_state, .. }) => {
                pg_sys::GenericXLogAbort(pg_state.as_ptr());
            }
            _ => {
                // noop
            }
        }
    }
}

#[inline]
unsafe fn page_set_lsn(pg_page: pg_sys::Page, lsn: pg_sys::XLogRecPtr) {
    #[cfg(feature = "pg15")]
    {
        let header = &mut *(pg_page as *mut pg_sys::PageHeaderData);
        header.pd_lsn = pg_sys::PageXLogRecPtr {
            xlogid: (lsn >> 32) as u32,
            xrecoff: lsn as u32,
        };
    }
    #[cfg(not(feature = "pg15"))]
    {
        pg_sys::PageSetLSN(pg_page, lsn);
    }
}

/// Pre-allocates PostgreSQL's WAL registration scratch space for up to `max_buffers` buffers
/// (capped at [`XLOG_FPI_BATCH_SIZE`]) in a single `XLOG_FPI` record.
///
/// Must be called before modifying any page that will later be logged with
/// [`log_newpage_buffers`], because `XLogEnsureRecordSpace` can allocate and `ERROR` when
/// registering more than `XLR_NORMAL_MAX_BLOCK_ID + 1` (5) buffers.
pub(crate) unsafe fn ensure_newpage_wal_space(rel: &PgSearchRelation, max_buffers: usize) {
    if rel.need_wal() && max_buffers > 0 {
        pg_sys::XLogEnsureRecordSpace((max_buffers.min(XLOG_FPI_BATCH_SIZE) - 1) as _, 0);
    }
}

/// WAL-logs all `buffers` as batched `XLOG_FPI` full-page images and releases them.
///
/// Callers must have called [`ensure_newpage_wal_space`] before mutating any page when
/// `buffers.len() > XLR_NORMAL_MAX_BLOCK_ID + 1` (5).
pub(crate) unsafe fn log_newpage_buffers(rel: &PgSearchRelation, buffers: &mut Vec<BufferMut>) {
    if buffers.is_empty() {
        return;
    }

    if rel.need_wal() {
        debug_assert!(
            pg_sys::XLogInsertAllowed(),
            "log_newpage_buffers: xlog insert is not allowed"
        );
        for buf in buffers.iter() {
            debug_assert!(
                matches!(buf.style, XlogStyle::Unlogged),
                "log_newpage_buffers requires XlogStyle::Unlogged buffers"
            );
        }
        #[cfg(debug_assertions)]
        for i in 0..buffers.len() {
            for j in (i + 1)..buffers.len() {
                debug_assert_ne!(
                    buffers[i].inner.pg_buffer, buffers[j].inner.pg_buffer,
                    "log_newpage_buffers: duplicate buffer in batch"
                );
            }
        }
        let flags = (pg_sys::REGBUF_FORCE_IMAGE | pg_sys::REGBUF_STANDARD) as u8;
        // Log chunks and buffers in reverse order so xlog_redo restores newer/tail
        // pages before earlier pages whose `next_blockno` points to them (#5090).
        for chunk in buffers.rchunks_mut(XLOG_FPI_BATCH_SIZE) {
            pg_sys::CritSectionCount += 1;
            pg_sys::XLogBeginInsert();
            for (i, buf) in chunk.iter().rev().enumerate() {
                pg_sys::MarkBufferDirty(buf.inner.pg_buffer);
                pg_sys::XLogRegisterBuffer(i as u8, buf.inner.pg_buffer, flags);
            }
            let recptr = pg_sys::XLogInsert(
                pg_sys::RmgrIds::RM_XLOG_ID as pg_sys::RmgrId,
                pg_sys::XLOG_FPI as u8,
            );
            for buf in chunk.iter_mut() {
                let pg_page = pgrx::BufferGetPage!(buf.inner.pg_buffer).get();
                page_set_lsn(pg_page, recptr);
                buf.dirty = false;
            }
            pg_sys::CritSectionCount -= 1;
        }
    }

    buffers.clear();
}

/// Log a snapshot conflict before publishing index contents that omit dead heap versions.
///
/// # Safety
/// Must run in a PostgreSQL backend with an open index relation. The horizon must come from
/// dead heap versions omitted by the replacement being published.
pub unsafe fn log_snapshot_conflict(indexrel: &PgSearchRelation, horizon: pg_sys::TransactionId) {
    let xid = horizon;
    if xid == pg_sys::InvalidTransactionId
        || !indexrel.need_wal()
        || pg_sys::wal_level < pg_sys::WalLevel::WAL_LEVEL_REPLICA as i32
    {
        return;
    }
    #[cfg(not(feature = "pg15"))]
    let heaprel = indexrel
        .heap_relation()
        .expect("Should have a heap relation.");
    let next_xid = pg_sys::ReadNextFullTransactionId();
    // The removed XID is in this epoch or the preceding one. Mirror
    // FullTransactionIdFromAllowableAt, also supporting PostgreSQL 15/16.
    let mut epoch = (next_xid.value >> 32) as u32;
    if xid.into_inner() > next_xid.value as u32 {
        epoch -= 1;
    }
    let full_xid = pg_sys::FullTransactionIdFromEpochAndXid(epoch, xid);
    // TODO: Add a dedicated snapshot-conflict record in custom_rmgr.rs that calls
    // ResolveRecoveryConflictWithSnapshot directly, without FullTransactionId epoch
    // conversion or the gist_private.h dependency.
    // GiST's PAGE_REUSE record only resolves snapshot conflicts during redo.
    // It registers no buffer and does not read or modify any index page.
    #[cfg(feature = "pg15")]
    pg_sys::gistXLogPageReuse(indexrel.as_ptr(), pg_sys::InvalidBlockNumber, full_xid);
    #[cfg(not(feature = "pg15"))]
    pg_sys::gistXLogPageReuse(
        indexrel.as_ptr(),
        heaprel.as_ptr(),
        pg_sys::InvalidBlockNumber,
        full_xid,
    );
}
