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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

use std::cmp::min;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::io::Write;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use super::block::{BM25PageSpecialData, LinkedList, LinkedListData, bm25_max_free_space};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::blocklist;
use crate::postgres::storage::buffer::{BufferManager, PageHeaderMethods, init_new_buffer};
use crate::postgres::storage::fsm::FreeSpaceManager;
use crate::postgres::storage::xlog::{XLOG_FPI_BATCH_SIZE, log_newpage_buffers};

use std::cell::UnsafeCell;

use anyhow::Result;
use parking_lot::Mutex;
use pgrx::{check_for_interrupts, pg_sys};
use tantivy::directory::OwnedBytes;

const BLOCK_CACHE_SIZE: usize = 16;

/// Unified cache entry: stores OwnedBytes which wraps an Arc'd ImmutablePage.
/// get_byte indexes directly into the pre-resolved &[u8] slice (no vtable dispatch).
/// get_bytes_range_block clones the Arc on cache hit and promotes the entry
/// to the back (LRU); get_byte skips promotion to keep its hot path minimal.
struct CacheEntry {
    block_ord: usize,
    block_bytes: OwnedBytes,
}

/// `UnsafeCell`-based cache.
///
/// SAFETY: All Tantivy segment reads (including DataFusion operators, which enter
/// `run_on_main_thread` at the batch boundary) execute exclusively on the single Postgres main
/// thread, and `PinnedBuffer::drop` routes buffer unpinning through `drop_on_main_thread` if a
/// reader is ever dropped from a background thread.
struct UnsafeCache<T>(UnsafeCell<VecDeque<T>>);
unsafe impl<T> Send for UnsafeCache<T> {}
unsafe impl<T> Sync for UnsafeCache<T> {}

impl<T> std::fmt::Debug for UnsafeCache<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UnsafeCache(..)")
    }
}

impl<T> UnsafeCache<T> {
    fn new() -> Self {
        Self(UnsafeCell::new(VecDeque::with_capacity(BLOCK_CACHE_SIZE)))
    }

    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    unsafe fn get(&self) -> &mut VecDeque<T> {
        debug_assert!(
            crate::postgres::customscan::mpp::interrupt::is_main_thread(),
            "LinkedBytesList cache must only be accessed on the Postgres main thread"
        );
        unsafe { self.0.as_mut_unchecked() }
    }
}

// ---------------------------------------------------------------
// Linked list implementation over block storage,
// where each node is a page filled with bm25_max_free_space()
// bytes (with the possible exception of the last page)
// ---------------------------------------------------------------

// +-------------------------------------------------------------+
// |                       Header Buffer                         |
// +-------------------------------------------------------------+
// | LinkedListData                                              |
// | Optional block-map directory                                |
// +-------------------------------------------------------------+
// | LP_SPECIAL                                                  |
// | [next_blockno: BlockNumber, xmax: TransactionId]            |
// +-------------------------------------------------------------+

// +-------------------------------------------------------------+
// |                        Start Buffer                         |
// +-------------------------------------------------------------+
// | Vec<u8>                                                     |
// +-------------------------------------------------------------+
// | LP_SPECIAL                                                  |
// | [next_blockno: BlockNumber, xmax: TransactionId]            |
// +-------------------------------------------------------------+

// ... repeat until the last block

// +-------------------------------------------------------------+
// |                        Last Buffer                          |
// +-------------------------------------------------------------+
// | Vec<u8>                                                     |
// +-------------------------------------------------------------+
// | LP_SPECIAL                                                  |
// | [next_blockno: BlockNumber, xmax: TransactionId]            |
// +-------------------------------------------------------------+

#[derive(Debug)]
struct ComponentMetadata {
    list: LinkedListData,
    directory: Option<blocklist::Directory>,
}

#[derive(Debug)]
pub struct LinkedBytesList {
    bman: BufferManager,
    pub header_blockno: pg_sys::BlockNumber,
    metadata: OnceLock<ComponentMetadata>,
    last_block_ord: Option<usize>,
    blocklist_reader: OnceLock<Mutex<blocklist::reader::BlockList>>,
    /// The data blocks of a list that is still being written, in file order. Reads resolve
    /// through them, since the header publishes no block map until the writer finishes.
    unfinished_blocks: Option<Arc<Vec<pg_sys::BlockNumber>>>,
    cache: UnsafeCache<CacheEntry>,
}

pub struct LinkedBytesListWriter {
    list: Option<LinkedBytesList>,
    blocklist_builder: blocklist::builder::BlockList,
    last_blockno: pg_sys::BlockNumber,
}

impl LinkedBytesListWriter {
    #[inline]
    fn list(&self) -> &LinkedBytesList {
        self.list
            .as_ref()
            .expect("LinkedBytesListWriter already finalized")
    }

    #[inline]
    fn list_mut(&mut self) -> &mut LinkedBytesList {
        self.list
            .as_mut()
            .expect("LinkedBytesListWriter already finalized")
    }

    pub unsafe fn write(&mut self, mut bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let rel = self.list().bman.buffer_access().rel().clone();
        let mut pending_wal = Vec::with_capacity(XLOG_FPI_BATCH_SIZE);
        // Reserve one slot in each XLOG_FPI batch for `cur_buf` (the existing tail block)
        // so the entire chunk — including the final tail page — is WAL-logged in a single
        // atomic batch with no unlogged dirty tail pages and at most 32 pinned buffers.
        let max_new_per_chunk = XLOG_FPI_BATCH_SIZE - 1;

        while !bytes.is_empty() {
            check_for_interrupts();

            let first_free = {
                let buffer = self.list().bman.get_buffer(self.last_blockno);
                let free = buffer.page().header().free_space();
                assert!(free <= bm25_max_free_space());
                free
            };

            let max_chunk_bytes = first_free + max_new_per_chunk * bm25_max_free_space();
            let chunk_len = bytes.len().min(max_chunk_bytes);
            let (mut chunk, rest) = bytes.split_at(chunk_len);
            bytes = rest;

            let new_buffers_needed = chunk_len
                .saturating_sub(first_free)
                .div_ceil(bm25_max_free_space());
            let mut new_buffers = self
                .list_mut()
                .bman
                .new_buffers_unlogged(new_buffers_needed);

            let last_blockno = self.last_blockno;
            let mut cur_buf = self.list_mut().bman.get_buffer_mut_unlogged(last_blockno);
            self.blocklist_builder.push(last_blockno);

            while !chunk.is_empty() {
                let free_space = cur_buf.page().header().free_space();
                assert!(free_space <= bm25_max_free_space());

                let bytes_to_write = min(free_space, chunk.len());
                if bytes_to_write == 0 {
                    let mut new_buf = new_buffers.next().unwrap_or_else(|| {
                        panic!("{new_buffers_needed} buffers was not enough for {chunk_len} bytes")
                    });

                    let new_blockno = new_buf.number();
                    cur_buf
                        .page_mut()
                        .special_mut::<BM25PageSpecialData>()
                        .next_blockno = new_blockno;

                    new_buf.init_page();

                    pending_wal.push(cur_buf);

                    cur_buf = new_buf;
                    self.last_blockno = new_blockno;
                    self.blocklist_builder.push(self.last_blockno);
                    continue;
                }

                let mut page = cur_buf.page_mut();
                let page_slice = page
                    .free_space_slice_mut(bytes_to_write)
                    .expect("page is full");
                page_slice.copy_from_slice(&chunk[..bytes_to_write]);
                page.header_mut().pd_lower += bytes_to_write as u16;
                chunk = &chunk[bytes_to_write..];
            }

            pending_wal.push(cur_buf);
            debug_assert!(pending_wal.len() <= XLOG_FPI_BATCH_SIZE);
            log_newpage_buffers(&rel, &mut pending_wal);
        }

        Ok(())
    }

    /// The data blocks written so far, in file order: block `i` holds the bytes from
    /// `i * bm25_max_free_space()`.
    pub fn blocks(&self) -> Vec<pg_sys::BlockNumber> {
        self.blocklist_builder.blocks()
    }

    /// The header block of the list being written.
    pub fn header_blockno(&self) -> pg_sys::BlockNumber {
        self.list().header_blockno
    }

    /// Write the pending `BlockList` data to disk.  This must be called once, as soon as the caller
    /// is positive this [`LinkedBytesListWriter`] is itself complete and fully written to disk.
    pub fn finalize_and_write(mut self) -> std::io::Result<LinkedBytesList> {
        let mut list = self
            .list
            .take()
            .expect("LinkedBytesListWriter already finalized");
        let rel = list.bman.buffer_access().rel().clone();

        let blocklist = self.blocklist_builder.finish(&mut list.bman);

        let header_blockno = list.get_header_blockno();
        let mut header_buffer = list.bman.get_buffer_mut_unlogged(header_blockno);
        let mut header_page = header_buffer.page_mut();
        let metadata = header_page.contents_mut::<LinkedListData>();
        metadata.last_blockno = self.last_blockno;

        if let Some((blockno, directory, overflow)) = blocklist {
            metadata.blocklist_start = blockno;
            assert!(header_page.append_bytes(directory.encode()));
            header_page
                .special_mut::<BM25PageSpecialData>()
                .next_blockno = overflow;
        }
        let mut header_batch = vec![header_buffer];
        unsafe {
            log_newpage_buffers(&rel, &mut header_batch);
        }
        Ok(list)
    }
}

impl Write for LinkedBytesListWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        unsafe {
            self.write(buf).map_err(std::io::Error::other)?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LinkedList for LinkedBytesList {
    fn get_header_blockno(&self) -> pg_sys::BlockNumber {
        self.header_blockno
    }

    fn bman(&self) -> &BufferManager {
        &self.bman
    }

    fn bman_mut(&mut self) -> &mut BufferManager {
        &mut self.bman
    }

    fn block_for_ord(&self, ord: usize) -> Option<pg_sys::BlockNumber> {
        if let Some(blocks) = &self.unfinished_blocks {
            return blocks.get(ord).copied();
        }
        let metadata = self.metadata.get_or_init(|| {
            let buffer = self.bman.get_buffer(self.header_blockno);
            let page = buffer.page();
            let list = page.contents::<LinkedListData>();
            // The directory is published only after the component is finalized.
            let bytes = OwnedBytes::new(unsafe { buffer.into_immutable_page() });
            let directory = blocklist::Directory::read(bytes, list.blocklist_start);
            ComponentMetadata { list, directory }
        });
        if let Some(last_ord) = self.last_block_ord {
            if ord > last_ord {
                return None;
            }
            if ord == 0 {
                return Some(metadata.list.start_blockno);
            }
            if ord == last_ord {
                return Some(metadata.list.last_blockno);
            }
        }
        self.blocklist_reader
            .get_or_init(|| {
                Mutex::new(
                    blocklist::reader::BlockList::new(metadata.list.blocklist_start)
                        .with_directory(
                            metadata.directory.clone(),
                            self.last_block_ord.map(|last| last + 1),
                        ),
                )
            })
            .lock()
            .get(&self.bman, ord)
    }
}

impl LinkedBytesList {
    pub fn open(rel: &PgSearchRelation, header_blockno: pg_sys::BlockNumber) -> Self {
        Self {
            bman: BufferManager::new(rel),
            header_blockno,
            metadata: Default::default(),
            last_block_ord: None,
            blocklist_reader: Default::default(),
            unfinished_blocks: None,
            cache: UnsafeCache::new(),
        }
    }

    /// Opens a list that is still being written, for reads within its first `blocks.len()` data
    /// blocks: `blocks` is [`LinkedBytesListWriter::blocks`] at some point of the write.
    ///
    /// The list caches the pages it reads as immutable, so it is dropped before the writer
    /// writes again. Its reads use the bulk-read buffer strategy: a pass over a file its writer
    /// just filled recycles a ring of buffers and leaves the rest of shared buffers in place.
    pub fn open_unfinished(
        rel: &PgSearchRelation,
        header_blockno: pg_sys::BlockNumber,
        blocks: Arc<Vec<pg_sys::BlockNumber>>,
    ) -> Self {
        let mut list = Self {
            unfinished_blocks: Some(blocks),
            ..Self::open(rel, header_blockno)
        };
        list.bman.set_bulk_read();
        list
    }

    /// The list must be finalized and `total_bytes` must be its complete file length.
    pub fn with_length(mut self, total_bytes: usize) -> Self {
        self.last_block_ord = total_bytes
            .checked_sub(1)
            .map(|last| last / bm25_max_free_space());
        self
    }

    /// Create a new [`LinkedBytesList`] in the specified `indexrel`'s block storage.  This method
    /// creates the necessary initial block structure without trying to use recycled pages from
    /// the [`FreeSpaceManager`].
    ///
    /// This is required if this object is created during `CREATE INDEX`/`REINDEX` as part of the
    /// initial index structure and the FSM hasn't been initialized yet.
    pub unsafe fn create_without_fsm(rel: &PgSearchRelation) -> pg_sys::BlockNumber {
        let (mut header_buffer, start_buffer) = (init_new_buffer(rel), init_new_buffer(rel));
        let header_blockno = header_buffer.number();
        let start_blockno = start_buffer.number();

        let mut header_page = header_buffer.page_mut();
        let metadata = header_page.contents_mut::<LinkedListData>();
        metadata.start_blockno = start_blockno;
        metadata.last_blockno = start_blockno;
        metadata.blocklist_start = pg_sys::InvalidBlockNumber;

        header_blockno
    }

    /// Create a new [`LinkedBytesList`] in the specified `indexrel`'s block storage.  This method
    /// will attempt to create the initial block structure using recycled blocks from the [`FreeSpaceManager`].
    pub fn create_with_fsm(rel: &PgSearchRelation) -> Self {
        let mut bman = BufferManager::new(rel);
        let mut buffers = bman.new_buffers(2);

        let mut header_buffer = buffers.next().unwrap();
        let header_blockno = header_buffer.number();
        let mut start_buffer = buffers.next().unwrap();
        let start_blockno = start_buffer.number();

        let mut header_page = header_buffer.init_page();
        start_buffer.init_page();

        let metadata = header_page.contents_mut::<LinkedListData>();
        metadata.start_blockno = start_blockno;
        metadata.last_blockno = start_blockno;
        metadata.blocklist_start = pg_sys::InvalidBlockNumber;

        Self {
            bman,
            header_blockno,
            metadata: Default::default(),
            last_block_ord: None,
            blocklist_reader: Default::default(),
            unfinished_blocks: None,
            cache: UnsafeCache::new(),
        }
    }

    pub fn writer(self) -> LinkedBytesListWriter {
        let last_blockno = self.get_last_blockno();
        LinkedBytesListWriter {
            list: Some(self),
            blocklist_builder: Default::default(),
            last_blockno,
        }
    }

    pub unsafe fn read_all(&self) -> Vec<u8> {
        let (mut blockno, mut buffer) = self.get_start_blockno();
        let mut bytes: Vec<u8> = vec![];

        while blockno != pg_sys::InvalidBlockNumber {
            buffer = self.bman.get_buffer_exchange(blockno, buffer);
            let page = buffer.page();
            let special = page.special::<BM25PageSpecialData>();
            let slice = page.as_slice();

            bytes.extend_from_slice(slice);
            blockno = special.next_blockno;
        }

        bytes
    }

    /// Returns a lazily-evaluated iterator of all the [`pg_sys::BlockNumber`]s used by this [`LinkedBytesList`].
    ///
    /// There's no locking per-se that happens while the returned Iterator emits block numbers.  It's
    /// possible the place where block numbers are found happen to themselves live on a block and in
    /// reading that block it will be locked with a share lock, but none of this provides any sort of
    /// consistency guarantees around this [`LinkedBytesList`]'s physical representation in the face
    /// of concurrency.
    ///
    /// [`LinkedBytesList`]s are immutable, up until the point where they're being reclaimed
    /// as free space and added to the [`FreeSpaceManager`].
    ///
    /// Which is the only time this function should be called.  That is, when it's otherwise known that
    /// no other concurrent Postgres backend would have open any block that will be returned from
    /// this function.
    ///
    /// We take care of this, elsewhere, through our constructs like the `PinCushion`, the `MergeLock`,
    /// and atomically managing the segment entries list through an atomic copy-on-write approach.
    pub fn freeable_blocks(mut self) -> impl Iterator<Item = pg_sys::BlockNumber> {
        // in addition to the list itself, we also have a secondary list of linked blocks (which
        // contain the blocknumbers of this list) that needs to be marked deleted too

        let mut blocklist_blockno = self.get_linked_list_data().blocklist_start;
        let mut header_blockno = self.header_blockno;
        let header_bman = self.bman.clone();
        // iterate the BlockList contents -- this is every block used by this LinkedBytesList
        self.blocklist_reader
            .take()
            .map(Mutex::into_inner)
            .unwrap_or_else(|| blocklist::reader::BlockList::new(blocklist_blockno))
            .into_blocks(&self.bman)
            .chain(std::iter::from_fn(move || {
                if header_blockno == pg_sys::InvalidBlockNumber {
                    return None;
                }
                let blockno = header_blockno;
                header_blockno = header_bman.get_buffer(blockno).page().next_blockno();
                Some(blockno)
            }))
            // the BlockList itself consumes one or more blocks -- make sure to include them too
            .chain(std::iter::from_fn(move || {
                if blocklist_blockno == pg_sys::InvalidBlockNumber {
                    return None;
                }
                let blockno = blocklist_blockno;
                let buffer = self.bman.get_buffer(blockno);
                blocklist_blockno = buffer.page().next_blockno();
                Some(blockno)
            }))
    }

    /// Return all the allocated blocks used by this [`LinkedBytesList`] back to the
    /// Free Space Map behind this index.
    pub unsafe fn return_to_fsm(self) {
        let mut bman = self.bman().clone();
        let mut fsm = bman.fsm();
        fsm.extend(&mut bman, self.freeable_blocks());
    }

    pub fn is_empty(&self) -> bool {
        self.bman.page_is_empty(self.get_start_blockno().0)
    }

    /// Reads a single byte from the block list.
    /// Uses the unified block cache — indexes directly into OwnedBytes' pre-resolved slice.
    pub unsafe fn get_byte(&self, offset: usize) -> u8 {
        const ITEM_SIZE: usize = bm25_max_free_space();
        let block_ord = offset / ITEM_SIZE;
        let local_offset = offset % ITEM_SIZE;

        // SAFETY: All Tantivy segment reads run on the single Postgres main thread.
        let cache = self.cache.get();
        // Redundant with rposition below, but ~0.2ms faster under saturation
        // because it avoids the closure + iterator overhead on the hot path.
        if let Some(last) = cache.back()
            && last.block_ord == block_ord
        {
            return last.block_bytes[local_offset];
        }
        if let Some(pos) = cache.iter().rposition(|e| e.block_ord == block_ord) {
            return cache[pos].block_bytes[local_offset];
        }

        // Cache miss: read the block, cache it, return the byte.
        let blockno = self.block_for_ord(block_ord).expect("block not found");
        let buffer = self.bman.get_buffer(blockno);
        let block_bytes = OwnedBytes::new(buffer.into_immutable_page());
        let byte = block_bytes[local_offset];

        if cache.len() >= BLOCK_CACHE_SIZE {
            cache.pop_front();
        }
        cache.push_back(CacheEntry {
            block_ord,
            block_bytes,
        });

        byte
    }

    pub unsafe fn get_bytes_range(&self, range: Range<usize>) -> OwnedBytes {
        if range.is_empty() {
            return OwnedBytes::empty();
        }

        const ITEM_SIZE: usize = bm25_max_free_space();

        let start_block_ord = range.start / ITEM_SIZE;
        // range.end is exclusive, so the last byte is at range.end - 1
        let end_block_ord = (range.end - 1) / ITEM_SIZE;

        if start_block_ord == end_block_ord {
            // Single block read
            let block_bytes = self.get_bytes_range_block(start_block_ord);
            let slice_start = range.start % ITEM_SIZE;
            let slice_end = slice_start + range.len();
            return block_bytes.slice(slice_start..slice_end);
        }

        // Multi-page read: must copy, but each page is served through the block
        // cache so blocks shared with adjacent reads (torn items on a page
        // boundary, consecutive spans) skip the buffer manager round trip.
        let mut data = Vec::with_capacity(range.len());
        let mut remaining = range.len();

        for block_ord in start_block_ord..=end_block_ord {
            let block_bytes = self.get_bytes_range_block(block_ord);
            let slice_start = if block_ord == start_block_ord {
                range.start % ITEM_SIZE
            } else {
                0
            };
            let slice_len = (ITEM_SIZE - slice_start).min(remaining);
            data.extend_from_slice(&block_bytes[slice_start..slice_start + slice_len]);
            remaining -= slice_len;
        }

        OwnedBytes::new(data)
    }

    unsafe fn get_bytes_range_block(&self, start_block_ord: usize) -> OwnedBytes {
        // SAFETY: All Tantivy segment reads run on the single Postgres main thread.
        let cache = self.cache.get();
        if let Some(pos) = cache.iter().rposition(|e| e.block_ord == start_block_ord) {
            // Cache hit: Arc clone, and promote to the back (LRU).
            let entry = cache.remove(pos).unwrap();
            let block_bytes = entry.block_bytes.clone();
            cache.push_back(entry);
            return block_bytes;
        }

        // Cache miss: read the block.
        let blockno = self
            .block_for_ord(start_block_ord)
            .expect("block not found");
        let buffer = self.bman.get_buffer(blockno);
        let block_bytes = OwnedBytes::new(buffer.into_immutable_page());

        if cache.len() >= BLOCK_CACHE_SIZE {
            cache.pop_front();
        }
        cache.push_back(CacheEntry {
            block_ord: start_block_ord,
            block_bytes: block_bytes.clone(),
        });

        block_bytes
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::postgres::rel::PgSearchRelation;
    use crate::postgres::storage::block::BM25PageSpecialData;
    use crate::postgres::storage::utils::RelationBufferAccess;
    use pgrx::cmacros::c::Pointer;
    use pgrx::prelude::*;

    #[pg_test]
    unsafe fn test_linked_bytes_endpoint_maps() {
        Spi::run("CREATE TABLE t (id SERIAL, data TEXT)").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING paradedb (id, data)").unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 't_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);
        let bytes: Vec<u8> = (1..=255).cycle().take(4 * bm25_max_free_space()).collect();
        let mut writer = LinkedBytesList::create_with_fsm(&indexrel).writer();
        writer.write(&bytes).unwrap();
        let list = writer
            .finalize_and_write()
            .unwrap()
            .with_length(bytes.len());
        assert_eq!(list.get_byte(bytes.len() - 1), bytes[bytes.len() - 1]);
        assert_eq!(list.get_byte(0), bytes[0]);
        assert!(list.blocklist_reader.get().is_none());
        assert_eq!(
            list.get_byte(bm25_max_free_space()),
            bytes[bm25_max_free_space()]
        );
        assert!(list.blocklist_reader.get().is_some());
        assert_eq!(list.block_for_ord(4), None);

        let mut list = LinkedBytesList::create_with_fsm(&indexrel);
        let blocks: Vec<u32> = (1u32..10_074)
            .map(|i| i.wrapping_mul(2_654_435_761))
            .collect();
        let mut builder = blocklist::builder::BlockList::default();
        for &block in &blocks {
            builder.push(block);
        }
        let (start, directory, overflow) = builder.finish(&mut list.bman).unwrap();
        {
            let mut header = list.bman.get_buffer_mut(list.header_blockno);
            header
                .page_mut()
                .contents_mut::<LinkedListData>()
                .blocklist_start = start;
        }
        let mut expected = blocks.clone();
        expected.push(list.header_blockno);
        let mut block = start;
        while block != pg_sys::InvalidBlockNumber {
            expected.push(block);
            block = list.bman.get_buffer(block).page().next_blockno();
        }
        assert!(expected.len() > blocks.len() + 2);
        assert_eq!(list.block_for_ord(0), Some(blocks[0]));
        let header_blockno = list.header_blockno;
        assert_eq!(list.freeable_blocks().collect::<Vec<_>>(), expected);

        let list = LinkedBytesList::open(&indexrel, header_blockno);
        assert_eq!(overflow, pg_sys::InvalidBlockNumber);
        {
            let mut bman = list.bman.clone();
            let mut header = bman.get_buffer_mut(header_blockno);
            let mut page = header.page_mut();
            assert!(page.append_bytes(directory.encode()));
            page.special_mut::<BM25PageSpecialData>().next_blockno = overflow;
        }
        assert_eq!(list.block_for_ord(blocks.len() - 1), blocks.last().copied());
        assert_eq!(list.freeable_blocks().collect::<Vec<_>>(), expected);
    }

    #[pg_test]
    unsafe fn test_linked_bytes_directory_compatibility() {
        Spi::run("CREATE TABLE directory_compat (id SERIAL, data TEXT)").unwrap();
        Spi::run("CREATE INDEX directory_compat_idx ON directory_compat USING paradedb (id, data)")
            .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'directory_compat_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let rel = PgSearchRelation::open(oid);
        let page_size = bm25_max_free_space();
        let bytes: Vec<u8> = (0..300 * page_size + 17)
            .map(|i| ((i / page_size * 37 + i) % 251) as u8)
            .collect();
        let mut writer = LinkedBytesList::create_with_fsm(&rel).writer();
        writer.write_all(&bytes).unwrap();
        let list = writer
            .finalize_and_write()
            .unwrap()
            .with_length(bytes.len());
        let header = list.header_blockno;
        let buffer = list.bman.get_buffer(header);
        let page = buffer.page();
        let metadata = page.contents::<LinkedListData>();
        assert!(
            blocklist::Directory::read(
                OwnedBytes::new(page.as_slice().to_vec()),
                metadata.blocklist_start
            )
            .is_some()
        );
        drop(buffer);
        for mode in 0..3 {
            if mode > 0 {
                let mut bman = BufferManager::new(&rel);
                let mut buffer = bman.get_buffer_mut(header);
                let mut page = buffer.page_mut();
                page.contents_mut::<LinkedListData>();
                if mode == 1 {
                    assert!(
                        page.append_bytes(b"BDIR\xff\xff\xff\xff\x00\x00\x00\x00\x00\x00\x00\x00")
                    );
                }
            }
            let reopened = LinkedBytesList::open(&rel, header).with_length(bytes.len());
            for offset in [0, page_size - 4, page_size * 299, 47, bytes.len() - 17] {
                assert_eq!(
                    reopened.get_bytes_range(offset..offset + 17).as_ref(),
                    &bytes[offset..offset + 17]
                );
            }
            assert_eq!(reopened.read_all(), bytes);
            assert_eq!(
                reopened
                    .blocklist_reader
                    .get()
                    .unwrap()
                    .lock()
                    .get(&reopened.bman, 0),
                Some(metadata.start_blockno)
            );
        }
        drop(list);
        LinkedBytesList::open(&rel, header).return_to_fsm();
    }

    #[pg_test]
    unsafe fn test_linked_bytes_read_write() {
        Spi::run("CREATE TABLE t (id SERIAL, data TEXT);").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING paradedb (id, data)").unwrap();
        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);

        // Test read/write from newly created linked list
        let bytes: Vec<u8> = (1..=255).cycle().take(100_000).collect();
        let start_blockno = {
            let linked_list = LinkedBytesList::create_with_fsm(&indexrel);
            let mut writer = linked_list.writer();
            writer.write(&bytes).unwrap();
            let linked_list = writer.finalize_and_write().unwrap();
            let read_bytes = linked_list.read_all();
            assert_eq!(bytes, read_bytes);

            linked_list.header_blockno
        };

        // Test read from already created linked list
        let linked_list = LinkedBytesList::open(&indexrel, start_blockno);
        let read_bytes = linked_list.read_all();
        assert_eq!(bytes, read_bytes);
    }

    #[pg_test]
    unsafe fn test_linked_bytes_is_empty() {
        Spi::run("CREATE TABLE t (id SERIAL, data TEXT);").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING paradedb (id, data)").unwrap();
        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);

        let linked_list = LinkedBytesList::create_with_fsm(&indexrel);
        assert!(linked_list.is_empty());

        let bytes: Vec<u8> = (1..=255).cycle().take(100_000).collect();
        let mut writer = linked_list.writer();
        writer.write(&bytes).unwrap();
        let linked_list = writer.finalize_and_write().unwrap();
        assert!(!linked_list.is_empty());
    }

    #[pg_test]
    unsafe fn test_linked_bytes_mark_deleted() {
        Spi::run("CREATE TABLE t (id SERIAL, data TEXT);").unwrap();
        Spi::run("CREATE INDEX t_idx ON t USING paradedb (id, data)").unwrap();
        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);

        let linked_list = LinkedBytesList::create_with_fsm(&indexrel);
        let bytes: Vec<u8> = (1..=255).cycle().take(100_000).collect();
        let mut writer = linked_list.writer();
        writer.write(&bytes).unwrap();
        let linked_list = writer.finalize_and_write().unwrap();
        let (mut blockno, _) = linked_list.get_start_blockno();
        linked_list.return_to_fsm();

        while blockno != pg_sys::InvalidBlockNumber {
            let buffer = RelationBufferAccess::open(&indexrel)
                .get_buffer(blockno, Some(pg_sys::BUFFER_LOCK_SHARE));
            let page = pgrx::BufferGetPage!(buffer).get();
            let special = pgrx::PageGetSpecialPointer!(Pointer::from(page))
                .get()
                .cast::<BM25PageSpecialData>();

            // NB:  There was a time when the call to `linked_list.returm_to_fsm()` above would
            // update every page in the list, setting the `xmax` in the special data to the transaction id
            // of the transaction that deleted it.
            //
            // Our custom FSM does not do this, and so now we assert that the xmax value is still invalid
            // it's actually no longer used anywhere.
            assert!((*special).xmax == pg_sys::InvalidTransactionId);
            blockno = (*special).next_blockno;
            pg_sys::UnlockReleaseBuffer(buffer);
        }
    }

    #[pg_test]
    unsafe fn test_linked_bytes_batched_wal() {
        Spi::run(
            "CREATE TABLE wal_batch_test (id SERIAL, data TEXT);
             INSERT INTO wal_batch_test (data)
             SELECT 'document ' || i || ' quick brown fox jumps over lazy dog'
             FROM generate_series(1, 2000) i;
             CREATE INDEX wal_batch_test_idx ON wal_batch_test USING paradedb (id, data);",
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'wal_batch_test_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);

        if indexrel.need_wal() {
            let nblocks = pg_sys::RelationGetNumberOfBlocksInFork(
                indexrel.as_ptr(),
                pg_sys::ForkNumber::MAIN_FORKNUM,
            );
            let bman = BufferManager::new(&indexrel);
            for blkno in 0..nblocks {
                let buf = bman.get_buffer(blkno);
                assert_ne!(
                    buf.page().lsn(),
                    0,
                    "block {blkno} of freshly built index has zero LSN"
                );
            }
        }

        let page = bm25_max_free_space();
        let chunk_size = (XLOG_FPI_BATCH_SIZE - 1) * page;
        let total = 4 * chunk_size + 2 * page + 137;
        let bytes: Vec<u8> = (0..total)
            .map(|i| ((i * 31 + i / page) % 251) as u8)
            .collect();

        // Verify a partial write WAL-logs the tail block immediately (no unlogged dirty tail).
        let partial_writer_list = LinkedBytesList::create_with_fsm(&indexrel);
        let partial_start = partial_writer_list.get_start_blockno().0;
        let initial_lsn = BufferManager::new(&indexrel)
            .get_buffer(partial_start)
            .page()
            .lsn();
        let mut partial_writer = partial_writer_list.writer();
        partial_writer.write_all(b"partial-tail-wal-check").unwrap();
        if indexrel.need_wal() {
            let after_lsn = BufferManager::new(&indexrel)
                .get_buffer(partial_start)
                .page()
                .lsn();
            assert!(
                after_lsn > initial_lsn,
                "partial write did not advance tail block LSN ({initial_lsn} -> {after_lsn})"
            );
        }
        let partial_list = partial_writer.finalize_and_write().unwrap();
        assert_eq!(partial_list.read_all(), b"partial-tail-wal-check");

        let wal_before = pg_sys::pgWalUsage.wal_records;
        let mut writer = LinkedBytesList::create_with_fsm(&indexrel).writer();
        for chunk in bytes.chunks(chunk_size) {
            writer.write_all(chunk).unwrap();
        }
        let list = writer.finalize_and_write().unwrap();
        let wal_records = pg_sys::pgWalUsage.wal_records - wal_before;

        assert_eq!(list.read_all(), bytes);

        if indexrel.need_wal() {
            assert!(
                wal_records <= 20,
                "expected batched WAL records for ~126 pages, got {wal_records}"
            );
            let bman = BufferManager::new(&indexrel);
            for blkno in list.freeable_blocks() {
                let buf = bman.get_buffer(blkno);
                assert_ne!(
                    buf.page().lsn(),
                    0,
                    "block {blkno} of batched LinkedBytesList has zero LSN"
                );
            }
        }
    }
}
