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

//! Reads a sorted list of blocks through a Postgres read stream.

use std::ffi::c_void;
use std::marker::PhantomData;
use std::ptr::NonNull;

use pgrx::{pg_guard, pg_sys};

use super::buffer::Buffer;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::resowner::ResourceOwnerStamp;

/// Reads `blocks` of a relation in order, through a Postgres read stream.
///
/// The stream reads ahead up to the tablespace's `effective_io_concurrency` I/Os, combines
/// adjacent blocks into one I/O, and uses asynchronous I/O on Postgres 18.
pub struct BlockReadStream<'a> {
    /// Null for an empty list.
    stream: *mut pg_sys::ReadStream,
    // The stream's callback reads it until `read_stream_end`.
    _cursor: CursorPtr,
    owner: ResourceOwnerStamp,
    _rel: PhantomData<&'a PgSearchRelation>,
}

impl<'a> BlockReadStream<'a> {
    /// `blocks` must be sorted. Blocks at most `max_gap` apart are read with the blocks between
    /// them, because the stream combines only adjacent blocks into one I/O, and an IOPS limit
    /// counts I/Os.
    pub fn new(rel: &'a PgSearchRelation, blocks: &[pg_sys::BlockNumber], max_gap: u32) -> Self {
        let cursor = CursorPtr::new(BlockCursor::new(blocks, max_gap));
        let owner = ResourceOwnerStamp::current();
        #[cfg(feature = "pg17")]
        let flags = pg_sys::READ_STREAM_DEFAULT;
        // The callback only reads the cursor, so it can't wait for an I/O that a batch holds back.
        #[cfg(not(feature = "pg17"))]
        let flags = pg_sys::READ_STREAM_DEFAULT | pg_sys::READ_STREAM_USE_BATCHING;
        let stream = if blocks.is_empty() {
            std::ptr::null_mut()
        } else {
            unsafe {
                pg_sys::read_stream_begin_relation(
                    flags as _,
                    std::ptr::null_mut(),
                    rel.as_ptr(),
                    rel.fork_number(),
                    Some(next_block),
                    cursor.0.as_ptr().cast(),
                    size_of::<bool>(),
                )
            }
        };
        Self {
            stream,
            _cursor: cursor,
            owner,
            _rel: PhantomData,
        }
    }

    /// The next listed block, share locked.
    pub fn next_buffer(&mut self) -> Option<Buffer> {
        if self.stream.is_null() {
            return None;
        }
        unsafe {
            loop {
                let mut listed: *mut c_void = std::ptr::null_mut();
                let pg_buffer = pg_sys::read_stream_next_buffer(self.stream, &mut listed);
                if pg_buffer == pg_sys::InvalidBuffer as pg_sys::Buffer {
                    return None;
                }
                if *listed.cast::<bool>() {
                    return Some(Buffer::share_lock_pinned(pg_buffer));
                }
                pg_sys::ReleaseBuffer(pg_buffer);
            }
        }
    }
}

crate::impl_safe_drop!(['a] BlockReadStream<'a>, |self| {
    let stream = self.stream;
    if stream.is_null() {
        return;
    }
    self.owner.run_if_live(|| unsafe {
        pg_sys::read_stream_end(stream);
    });
});

/// Owns the cursor through a raw pointer. The stream keeps a copy of the pointer, and moving a
/// `Box` would make that copy invalid.
struct CursorPtr(NonNull<BlockCursor>);

impl CursorPtr {
    fn new(cursor: BlockCursor) -> Self {
        Self(NonNull::from(Box::leak(Box::new(cursor))))
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only frees the Rust `Box`
// and calls no Postgres function.
impl Drop for CursorPtr {
    fn drop(&mut self) {
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

struct BlockCursor {
    blocks: Vec<pg_sys::BlockNumber>,
    next: usize,
    gap_next: pg_sys::BlockNumber,
    max_gap: u32,
}

impl BlockCursor {
    fn new(blocks: &[pg_sys::BlockNumber], max_gap: u32) -> Self {
        Self {
            blocks: blocks.to_vec(),
            next: 0,
            gap_next: blocks.first().copied().unwrap_or_default(),
            max_gap,
        }
    }

    /// The next block to read, and whether it is listed or only fills a gap.
    fn next(&mut self) -> Option<(pg_sys::BlockNumber, bool)> {
        let block = *self.blocks.get(self.next)?;
        if self.gap_next < block {
            self.gap_next += 1;
            return Some((self.gap_next - 1, false));
        }
        self.next += 1;
        self.gap_next = match self.blocks.get(self.next) {
            Some(&following) if following <= block.saturating_add(self.max_gap) => block + 1,
            Some(&following) => following,
            None => block,
        };
        Some((block, true))
    }
}

#[pg_guard]
unsafe extern "C-unwind" fn next_block(
    _stream: *mut pg_sys::ReadStream,
    callback_private_data: *mut c_void,
    per_buffer_data: *mut c_void,
) -> pg_sys::BlockNumber {
    unsafe {
        let cursor = &mut *callback_private_data.cast::<BlockCursor>();
        match cursor.next() {
            Some((block, listed)) => {
                *per_buffer_data.cast::<bool>() = listed;
                block
            }
            None => pg_sys::InvalidBlockNumber,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BlockCursor;

    fn read(blocks: &[u32], max_gap: u32) -> Vec<(u32, bool)> {
        let mut cursor = BlockCursor::new(blocks, max_gap);
        std::iter::from_fn(|| cursor.next()).collect()
    }

    #[test]
    fn fills_only_small_gaps() {
        assert_eq!(
            read(&[3, 5, 6, 20], 4),
            vec![(3, true), (4, false), (5, true), (6, true), (20, true)]
        );
        assert_eq!(
            read(&[10, 14], 4),
            vec![
                (10, true),
                (11, false),
                (12, false),
                (13, false),
                (14, true)
            ]
        );
        assert_eq!(read(&[10, 15], 4), vec![(10, true), (15, true)]);
        assert_eq!(read(&[10, 12], 1), vec![(10, true), (12, true)]);
        assert_eq!(read(&[], 4), vec![]);
    }
}
