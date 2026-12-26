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
    rustdoc::private_intra_doc_links,
    unsafe_op_in_unsafe_fn
)]

use std::io;
use std::ops::{Deref, Range};
use std::sync::Arc;

use crate::aggregate::COLLECTOR_BATCH_SIZE;
use crate::api::{HashMap, HashSet};
use crate::gucs::enable_visibility_map_shortcuts;
use crate::index::ctid_map::BlockToDocIdMap;
use crate::index::fast_fields_helper::FFHelper;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::buffer::{BorrowedBuffer, BufferManager, PinnedBuffer};
use crate::postgres::utils;
use crate::scan::deferred_encode::DeferredCtid;
use fleet::Stats as RemoteStats;
use parking_lot::Mutex;
use pgrx::check_for_interrupts;
use pgrx::pg_sys::{self, BlockNumber};
use tantivy::SegmentReader;
use tantivy::index::SegmentId;
use tantivy::{DocAddress, DocId, Order, SegmentOrdinal};
use tantivy_common::TinySet;

pub use storage::postgres::heap::*;

mod index_visibility;
use index_visibility::{IndexVisibility, SegmentFilter};

// Prefer per-match CTID checks at this heap-block span per live document.
pub const BLOCKS_PER_DOC_FOR_LAZY_VISIBILITY: u64 = 256;

/// Heap blocks at most this far apart share one prefetch request. Reading the few blocks between
/// them costs less than a separate request, and the volume's IOPS limit counts requests.
const PREFETCH_MAX_GAP: BlockNumber = 4;

/// The most blocks one prefetch request covers. This is the default `io_combine_limit`.
const PREFETCH_MAX_BLOCKS: BlockNumber = 16;

/// Prefetches `blocks`, which are sorted and fewer than [`PREFETCH_MAX_BLOCKS`] apart, with one
/// request from the first to the last.
#[cfg(not(any(feature = "pg15", feature = "pg16")))]
unsafe fn prefetch_range(
    heaprel: pg_sys::Relation,
    forknum: pg_sys::ForkNumber::Type,
    blocks: &[BlockNumber],
) {
    unsafe {
        let first = blocks[0];
        let result = pg_sys::PrefetchBuffer(heaprel, forknum, first);
        // A first block in shared buffers means the range was likely read recently, so the
        // rest of it is not worth a system call.
        if result.initiated_io && blocks.len() > 1 {
            let last = blocks[blocks.len() - 1];
            pg_sys::smgrprefetch(
                pg_sys::RelationGetSmgr(heaprel),
                forknum,
                first + 1,
                (last - first) as std::ffi::c_int,
            );
        }
    }
}

/// Prefetches `blocks` only when it is one block. Advice for a block of a range leaves it in the
/// page cache, and the kernel then reads the rest of the range as random reads.
#[cfg(any(feature = "pg15", feature = "pg16"))]
unsafe fn prefetch_range(
    heaprel: pg_sys::Relation,
    forknum: pg_sys::ForkNumber::Type,
    blocks: &[BlockNumber],
) {
    if let [block] = blocks {
        unsafe { pg_sys::PrefetchBuffer(heaprel, forknum, *block) };
    }
}

/// The look-ahead of a Postgres 18 read stream. One request covers up to
/// [`PREFETCH_MAX_BLOCKS`] blocks, so a look-ahead of `io_concurrency` blocks would keep fewer
/// requests in flight than `io_concurrency`. Unlike a stream, nothing limits the requests in
/// flight, so even `io_concurrency = 1` keeps up to 32 isolated blocks in flight.
#[cfg(not(any(feature = "pg15", feature = "pg16")))]
fn prefetch_distance(io_concurrency: usize) -> usize {
    match io_concurrency {
        0 => 0,
        n => (n + 1) * PREFETCH_MAX_BLOCKS as usize,
    }
}

/// The look-ahead of a bitmap heap scan on these versions, which advise one block per request.
#[cfg(any(feature = "pg15", feature = "pg16"))]
fn prefetch_distance(io_concurrency: usize) -> usize {
    io_concurrency
}

#[derive(Clone, Copy, Debug, Default)]
struct DirtyBlockCount(u64);

#[derive(Clone, Copy, Debug, Default)]
struct BlockSpan(u64);

#[derive(Clone, Copy, Debug, Default)]
struct ScannedVisibilityProgress {
    dirty: DirtyBlockCount,
    span: BlockSpan,
}

impl ScannedVisibilityProgress {
    fn record(&mut self, dirty: DirtyBlockCount, span: BlockSpan) {
        self.dirty.0 += dirty.0;
        self.span.0 += span.0;
    }

    /// Extrapolates the dirty fraction observed across scanned segments to the relation's
    /// total `nblocks`, returning true once a representative sample (`>= 1 / num_segments`
    /// of `nblocks`) is at least 50% dirty and extrapolates to `>= threshold` dirty blocks.
    fn is_stale(&self, nblocks: BlockNumber, num_segments: usize, threshold: u64) -> bool {
        if threshold == 0 {
            return false;
        }
        let nblocks = u64::from(nblocks);
        let num_segments = num_segments.max(1) as u64;
        let dirty = self.dirty.0;
        let span = self.span.0;
        span > 0
            && span.saturating_mul(num_segments) >= nblocks
            && dirty.saturating_mul(2) >= span
            && u128::from(nblocks) * u128::from(dirty) >= u128::from(threshold) * u128::from(span)
    }
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct SegmentVisibilityStats {
    skipped: bool,
    index_mvcc: bool,
    blocks_requiring_checks: Option<u64>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct VisibilityStats {
    pub remote: RemoteStats,
    blocks_total: u64,
    segments: HashMap<SegmentId, SegmentVisibilityStats>,
}

impl VisibilityStats {
    pub fn merge(&mut self, other: Self) {
        self.blocks_total = self.blocks_total.max(other.blocks_total);
        self.segments.extend(other.segments);
        self.remote += other.remote;
    }

    pub fn record_remote(&mut self, ids: impl Iterator<Item = SegmentId>, report: RemoteStats) {
        self.remote += report;
        for id in ids {
            self.segments.insert(
                id,
                SegmentVisibilityStats {
                    skipped: false,
                    index_mvcc: true,
                    blocks_requiring_checks: Some(0),
                },
            );
        }
    }

    pub fn record_segment(&mut self, segment: &SegmentReader, skipped: bool) {
        self.segments
            .entry(segment.segment_id())
            .and_modify(|stats| stats.skipped = skipped)
            .or_insert(SegmentVisibilityStats {
                skipped,
                index_mvcc: false,
                blocks_requiring_checks: skipped.then_some(0),
            });
    }

    pub fn index_mvcc_segments(&self) -> u64 {
        self.segments.values().filter(|s| s.index_mvcc).count() as u64
    }

    /// Total counts heap blocks once; dirty counts come directly from each segment's VM scan.
    pub fn totals(&self) -> [u64; 4] {
        let mut totals = [0, 0, self.blocks_total, 0];
        for stats in self.segments.values() {
            totals[if stats.skipped { 0 } else { 1 }] += 1;
            totals[3] += stats.blocks_requiring_checks.unwrap_or_default();
        }
        // Without a VM scan, conservatively report the heap as requiring checks.
        if self
            .segments
            .values()
            .any(|stats| stats.blocks_requiring_checks.is_none())
        {
            totals[3] = self.blocks_total;
        }
        totals
    }
}

/// Stores the addresses of rows that failed visibility checks so Tantivy can skip them on retry.
///
/// MaxSim picks the best chunk for each document. If a rejected chunk wins again on retry,
/// it can keep a visible chunk from the same document out of the results.
/// Eventually, store these addresses in the [retry paging state](https://github.com/paradedb/paradedb/issues/7243).
#[derive(Clone, Default)]
pub struct TopKRetryState(Arc<Mutex<HashSet<DocAddress>>>);

impl TopKRetryState {
    pub fn record_invisible(&self, doc_address: DocAddress) {
        self.0.lock().insert(doc_address);
    }

    pub fn ignore_list_if_changed(&self, known: usize) -> Option<HashSet<DocAddress>> {
        let docs = self.0.lock();
        (docs.len() != known).then(|| docs.clone())
    }

    fn record_invisible_docs(
        &self,
        segment_ord: SegmentOrdinal,
        doc_ids: &[DocId],
        ctids: &[Option<u64>],
    ) {
        self.0.lock().extend(
            doc_ids
                .iter()
                .zip(ctids)
                .filter(|(_, ctid)| ctid.is_none())
                .map(|(&doc_id, _)| DocAddress::new(segment_ord, doc_id)),
        );
    }
}

/// Helper to validate that a "ctid" is currently visible to a snapshot.
///
/// When querying ParadeDB indexes, individual ctid entries may be stale. After an UPDATE,
/// the old tuple is marked dead and a new tuple is created at a new ctid, but the
/// index still has the old ctid until VACUUM runs.
///
/// The visibility checker supports four operational modes for batches and one for point lookups:
/// 1. Mask-only visibility checking ([`VisibilityChecker::check_segment_docs_mask`]):
///    Checks the PostgreSQL visibility map first and returns a [`VisibilityMask`].
/// 2. Fast-path visibility confirmation ([`VisibilityChecker::check_segment_docs`]):
///    Checks the PostgreSQL visibility map first and returns [`VisibilityCtids`]. On all-visible
///    blocks, visibility is guaranteed for all active snapshots, so heap page access is bypassed
///    entirely. The returned CTID is the raw index CTID, which may be an index root pointing to
///    a HOT redirect (`LP_REDIRECT`). This is safe and optimal for execution plan nodes
///    like `BatchScanner` whose downstream tuple fetcher (e.g. `BaseScan`) uses
///    `table_index_fetch_tuple` to resolve the HOT redirect to the physical tuple at final output time.
/// 3. Lazy deferred CTID checking ([`VisibilityChecker::check_segment_docs_lazy`]):
///    Defers fast-field CTID lookups for all-visible blocks, emitting [`DeferredCtid::from_doc_address`]
///    without reading the `ctid` fast field. For dirty blocks, reads the fast-field CTID and checks
///    heap MVCC visibility, emitting the raw CTID for visible rows. Used by
///    `VisibilityFilterExec` in `JoinScan`, where remaining doc-addresses are resolved in batch at the
///    top of the plan.
/// 4. Full physical HOT resolution ([`VisibilityChecker::resolve_segment_docs`]):
///    Forces a heap check for every tuple, bypassing the visibility map all-visible check,
///    and resolves the CTID to the exact current physical heap location of the tuple visible
///    under this snapshot, returning [`VisibilityCtids`]. This is required only when the caller
///    cannot resolve HOT chains later (e.g. in `collect_ctidset` for bitmap index scans).
/// 5. Point document visibility checking ([`VisibilityChecker::check_doc`]):
///    Checks visibility for a single document, consulting segment proof ranges and
///    resolving the CTID only when necessary (e.g. in cardinality aggregations).
pub struct VisibilityChecker {
    scan: *mut pg_sys::IndexFetchTableData,
    rel_read_only: bool,
    snapshot: pg_sys::Snapshot,
    tid: pg_sys::ItemPointerData,
    owner: crate::postgres::resowner::ResourceOwnerStamp,

    // we hold onto this b/c `scan` points to the relation this does
    heaprel: PgSearchRelation,
    bman: BufferManager,

    vm_block_no: Option<BlockNumber>,
    vmbuff: pg_sys::Buffer,
    // tracks our previous block visibility so we can elide checking again
    blockvis: (BlockNumber, bool),

    /// Cached relation size (in blocks) at scan start. Used to cheaply skip
    /// stale ctids pointing to pages truncated by a previous VACUUM.
    nblocks: BlockNumber,

    /// Pin on the heap block last checked by `resolve_visible`, held across
    /// calls since consecutive checks tend to hit the same block.
    cached_heap_block: BlockNumber,
    cached_heap_pin: Option<PinnedBuffer>,

    /// How many heap blocks a batch check prefetches ahead of the block it reads, from the
    /// tablespace's `effective_io_concurrency`.
    prefetch_distance: usize,

    pub heap_tuple_check_count: usize,
    pub invisible_tuple_count: usize,

    /// False for a `visibility => 'raw'` aggregate, which trades snapshot
    /// accuracy for skipping the heap: every ctid then passes as-is.
    check_visibility: bool,

    // TODO: Make this non-optional in the future once all call sites provide an FFHelper.
    ffhelper: Option<Arc<FFHelper>>,
    index_visibility: IndexVisibility,
    raw_ctids_scratch: Vec<Option<u64>>,
    dirty_blocks: HashMap<SegmentId, Arc<[Range<BlockNumber>]>>,
    scanned_visibility: ScannedVisibilityProgress,
    /// Caches whether each segment has been proven all-visible under this checker's snapshot.
    segment_visibility: HashMap<SegmentOrdinal, bool>,
    segment_checks: HashMap<SegmentOrdinal, Option<Arc<[Range<DocId>]>>>,
    delete_checks: HashMap<SegmentOrdinal, Option<Arc<[Range<DocId>]>>>,
    visibility_stats: Option<Arc<Mutex<VisibilityStats>>>,
    topk_retry_state: Option<TopKRetryState>,
}

// TODO: Use of clone results in new metrics in the clone. Should put them in `Rc<RefCell<usize>>`.
impl Clone for VisibilityChecker {
    fn clone(&self) -> Self {
        let mut checker = Self::for_scan(&self.heaprel, self.snapshot, self.rel_read_only);
        checker.check_visibility = self.check_visibility;
        checker.ffhelper = self.ffhelper.clone();
        checker.index_visibility = self.index_visibility.clone();
        checker.visibility_stats = self.visibility_stats.clone();
        checker.topk_retry_state = self.topk_retry_state.clone();
        checker
    }
}

struct VisibilityCheckerCleanupOnMainThread {
    vmbuff: pg_sys::Buffer,
    scan: usize,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
    _heaprel: PgSearchRelation,
}

crate::impl_safe_drop!(VisibilityCheckerCleanupOnMainThread, |self| {
    let vmbuff = self.vmbuff;
    let scan = self.scan;
    self.owner.run_if_live(|| unsafe {
        if vmbuff != pg_sys::InvalidBuffer as pg_sys::Buffer {
            pg_sys::ReleaseBuffer(vmbuff);
        }
        if scan != 0 {
            pg_sys::table_index_fetch_end(scan as *mut pg_sys::IndexFetchTableData);
        }
    });
});

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only forwards the cleanup
// payload to `drop_on_main_thread`, where `VisibilityCheckerCleanupOnMainThread` uses
// `impl_safe_drop!`.
impl Drop for VisibilityChecker {
    fn drop(&mut self) {
        let vmbuff = std::mem::replace(&mut self.vmbuff, pg_sys::InvalidBuffer as pg_sys::Buffer);
        let scan = std::mem::replace(&mut self.scan, std::ptr::null_mut()) as usize;
        crate::postgres::customscan::mpp::drop_on_main_thread(
            VisibilityCheckerCleanupOnMainThread {
                vmbuff,
                scan,
                owner: self.owner,
                _heaprel: self.heaprel.clone(),
            },
        );
    }
}

/// The result of checking document visibility without materializing CTIDs.
///
/// In the common case where all documents are visible under the snapshot, returns [`Self::All`]
/// and avoids mutating or allocating the scratch buffer. When invisible documents are encountered,
/// returns [`Self::Some`] containing the boolean visibility mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibilityMask<'a> {
    /// All documents in the batch are visible under the snapshot.
    All { count: usize },
    /// Some documents in the batch are invisible. Each element indicates whether the document at
    /// that position is visible.
    Some(&'a [bool]),
}

impl<'a> VisibilityMask<'a> {
    /// Returns the number of visible documents in the batch.
    #[inline]
    pub fn count_visible(&self) -> usize {
        match self {
            Self::All { count } => *count,
            Self::Some(mask) => mask.iter().filter(|&&v| v).count(),
        }
    }

    /// Invokes `f` with the index of each visible document in the batch.
    #[inline]
    pub fn for_each_visible<F: FnMut(usize)>(&self, mut f: F) {
        match self {
            Self::All { count } => {
                for i in 0..*count {
                    f(i);
                }
            }
            Self::Some(mask) => {
                for (i, &is_vis) in mask.iter().enumerate() {
                    if is_vis {
                        f(i);
                    }
                }
            }
        }
    }
}

/// The result of checking visibility and resolving CTIDs for a batch of documents.
///
/// In the common case where all documents are visible under the snapshot, returns [`Self::All`].
/// When invisible documents are encountered, returns [`Self::Some`] wrapping the
/// `Option<u64>` slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibilityCtids<'a> {
    /// All documents in the batch are visible under the snapshot.
    All(&'a [Option<u64>]),
    /// Some documents in the batch are invisible. Each element is `Some(ctid)` if visible, or `None`
    /// if invisible.
    Some(&'a [Option<u64>]),
}

impl<'a> VisibilityCtids<'a> {
    /// Returns the underlying slice of `Option<u64>` CTIDs.
    #[inline]
    pub fn as_slice(&self) -> &'a [Option<u64>] {
        match self {
            Self::All(s) | Self::Some(s) => s,
        }
    }

    /// Invokes `f` with the document index and CTID of each visible document in the batch.
    #[inline]
    pub fn for_each_visible<F: FnMut(usize, u64)>(&self, mut f: F) {
        match self {
            Self::All(s) => {
                for (i, ctid) in s.iter().enumerate() {
                    f(i, ctid.expect("ctid must be present for all-visible doc"));
                }
            }
            Self::Some(s) => {
                for (i, maybe_ctid) in s.iter().enumerate() {
                    if let Some(ctid) = maybe_ctid {
                        f(i, *ctid);
                    }
                }
            }
        }
    }

    /// Iterates over all visible CTIDs as `u64`.
    #[inline]
    pub fn iter_visible(&self) -> impl Iterator<Item = u64> + 'a {
        self.as_slice().iter().copied().flatten()
    }
}

impl VisibilityChecker {
    /// Construct a new [`VisibilityChecker`] that can validate ctid visibility against the specified
    /// `relation` and `snapshot`
    pub fn with_rel_and_snap(heaprel: &PgSearchRelation, snapshot: pg_sys::Snapshot) -> Self {
        Self::for_scan(heaprel, snapshot, false)
    }

    /// As [`Self::with_rel_and_snap`], for a scan node that knows whether its query modifies
    /// `heaprel`. See [`utils::table_index_fetch_begin`] for `rel_read_only`.
    pub fn for_scan(
        heaprel: &PgSearchRelation,
        snapshot: pg_sys::Snapshot,
        rel_read_only: bool,
    ) -> Self {
        let owner = crate::postgres::resowner::ResourceOwnerStamp::current();
        unsafe {
            let nblocks =
                pg_sys::RelationGetNumberOfBlocksInFork(heaprel.as_ptr(), heaprel.fork_number());
            Self {
                scan: utils::table_index_fetch_begin(heaprel.as_ptr(), rel_read_only),
                rel_read_only,
                snapshot,
                tid: pg_sys::ItemPointerData::default(),
                owner,
                heaprel: Clone::clone(heaprel),
                bman: BufferManager::new(heaprel),
                vm_block_no: None,
                vmbuff: pg_sys::InvalidBuffer as pg_sys::Buffer,
                blockvis: (pg_sys::InvalidBlockNumber, false),
                nblocks,
                cached_heap_block: pg_sys::InvalidBlockNumber,
                cached_heap_pin: None,
                prefetch_distance: prefetch_distance(
                    pg_sys::get_tablespace_io_concurrency((*heaprel.rd_rel).reltablespace).max(0)
                        as usize,
                ),
                heap_tuple_check_count: 0,
                invisible_tuple_count: 0,
                check_visibility: true,
                ffhelper: None,
                index_visibility: IndexVisibility::default(),
                raw_ctids_scratch: Vec::new(),
                dirty_blocks: HashMap::default(),
                scanned_visibility: ScannedVisibilityProgress::default(),
                segment_visibility: HashMap::default(),
                segment_checks: HashMap::default(),
                delete_checks: HashMap::default(),
                visibility_stats: None,
                topk_retry_state: None,
            }
        }
    }

    pub fn with_visibility_stats(mut self, stats: Option<Arc<Mutex<VisibilityStats>>>) -> Self {
        if let Some(stats) = &stats {
            stats.lock().blocks_total = u64::from(self.nblocks);
        }
        self.visibility_stats = stats;
        self
    }

    pub fn set_topk_retry_state(&mut self, retry_state: Option<TopKRetryState>) {
        self.topk_retry_state = retry_state;
    }

    /// Attaches an [`FFHelper`] for resolving segment `DocId`s to ctids directly.
    pub fn with_ffhelper(mut self, ffhelper: Arc<FFHelper>) -> Self {
        self.set_ffhelper(ffhelper);
        self
    }

    pub fn set_ffhelper(&mut self, ffhelper: Arc<FFHelper>) {
        self.index_visibility = IndexVisibility::default();
        self.segment_checks.clear();
        self.delete_checks.clear();
        self.dirty_blocks.clear();
        self.scanned_visibility = ScannedVisibilityProgress::default();
        self.segment_visibility.clear();
        self.ffhelper = Some(ffhelper);
    }

    pub fn ffhelper(&self) -> Option<&Arc<FFHelper>> {
        self.ffhelper.as_ref()
    }

    /// Whether the heap is checked at all, the `solve_mvcc` decision of the
    /// Tantivy backend. The single- and batch-checking methods honor a `false`;
    /// the tuple-fetching helpers always check.
    pub fn with_check_visibility(mut self, check_visibility: bool) -> Self {
        self.check_visibility = check_visibility;
        self
    }

    pub fn checks_visibility(&self) -> bool {
        self.check_visibility
    }

    pub fn index_mvcc_segments(&self) -> u64 {
        self.visibility_stats
            .as_ref()
            .map_or(0, |stats| stats.lock().index_mvcc_segments())
    }

    fn index_filter(&mut self, ord: SegmentOrdinal) -> Option<&mut SegmentFilter> {
        if !self.check_visibility {
            return None;
        }
        let helper = self.ffhelper.as_ref()?;
        let filter = self
            .index_visibility
            .for_segment(helper, self.snapshot, ord)?;
        if let Some(stats) = &self.visibility_stats
            && self
                .segment_visibility
                .insert(ord, filter.all_visible())
                .is_none()
        {
            let segment = helper.immutable_segment_reader(ord)?;
            stats.lock().segments.insert(
                segment.segment_id(),
                SegmentVisibilityStats {
                    skipped: filter.all_visible(),
                    index_mvcc: true,
                    blocks_requiring_checks: Some(0),
                },
            );
        }
        Some(filter)
    }

    /// Exact count of Tantivy-live documents visible in an independent segment.
    pub fn index_visible_count(&mut self, ord: SegmentOrdinal) -> Option<u32> {
        self.index_filter(ord).map(|filter| filter.visible_count())
    }

    fn index_delete_ranges(&mut self, ord: SegmentOrdinal) -> Option<Arc<[Range<DocId>]>> {
        if !self.delete_checks.contains_key(&ord) {
            let ranges = self.index_filter(ord)?.delete_ranges();
            if let Some(ranges) = &ranges
                && let Some(stats) = &self.visibility_stats
                && let Some(segment) = self.ffhelper.as_ref()?.immutable_segment_reader(ord)
            {
                stats
                    .lock()
                    .segments
                    .entry(segment.segment_id())
                    .or_default()
                    .blocks_requiring_checks = Some(ranges.blocks);
            }
            self.delete_checks
                .insert(ord, ranges.map(|r| Arc::from(r.docs)));
        }
        self.delete_checks[&ord].clone()
    }

    fn filter_index_docs(
        &mut self,
        ord: SegmentOrdinal,
        docs: &[DocId],
        mut reject: impl FnMut(usize),
    ) -> Option<bool> {
        let retry = self.topk_retry_state.clone();
        let use_ranges =
            docs.len() >= COLLECTOR_BATCH_SIZE || self.delete_checks.contains_key(&ord);
        let filter = self.index_filter(ord)?;
        if filter.all_visible() {
            return Some(true);
        }
        let (filter, ranges) = if use_ranges && filter.prefers_page_filter() && docs.is_sorted() {
            let ranges = self.index_delete_ranges(ord);
            (self.index_filter(ord)?, ranges)
        } else {
            (filter, None)
        };
        let mut all = true;
        let mut check = |start: usize, end: usize| {
            filter.prepare_batch(end - start);
            for (offset, &doc) in docs[start..end].iter().enumerate() {
                if !filter.visible(doc) {
                    all = false;
                    reject(start + offset);
                    if let Some(state) = &retry {
                        state.record_invisible(DocAddress::new(ord, doc));
                    }
                }
            }
        };
        if let Some(ranges) = ranges {
            Self::for_each_dirty_doc_range(&ranges, docs, check);
        } else {
            check(0, docs.len());
        }
        Some(all)
    }

    /// If the specified `ctid` is visible in the heap, run the provided closure and return its
    /// result as `Some(T)`.  If it's not visible, return `None` without running the provided closure.
    ///
    /// This uses table_index_fetch_tuple which is designed for ctids from an INDEX scan.
    /// For ctids from a sequential scan, use `fetch_tuple_direct` instead.
    ///
    /// NOTE: Does _not_ check the visibility map first: is for use in contexts which have already
    /// applied visibility checking if needed.
    pub fn exec_if_visible<T, F: FnMut(pg_sys::Relation) -> T>(
        &mut self,
        ctid: u64,
        slot: *mut pg_sys::TupleTableSlot,
        mut func: F,
    ) -> Option<T> {
        let blockno = (ctid >> 16) as BlockNumber;
        if blockno >= self.nblocks {
            self.invisible_tuple_count += 1;
            return None;
        }
        self.heap_tuple_check_count += 1;

        utils::u64_to_item_pointer(ctid, &mut self.tid);

        let mut call_again = false;
        let mut all_dead = false;
        let found = unsafe {
            pg_sys::table_index_fetch_tuple(
                self.scan,
                &mut self.tid,
                self.snapshot,
                slot,
                &mut call_again,
                &mut all_dead,
            )
        };

        if found {
            Some(func(unsafe { (*self.scan).rel }))
        } else {
            self.invisible_tuple_count += 1;
            None
        }
    }

    /// Fetch a tuple directly by ctid, without going through the index fetch machinery.
    ///
    /// This is the correct method to use when the ctid was obtained from a sequential scan
    /// (e.g., from building a hash table). Unlike exec_if_visible which uses table_index_fetch_tuple
    /// and handles HOT chains from index ctids, this uses table_tuple_fetch_row_version which
    /// directly fetches the tuple at the given ctid.
    ///
    /// Returns true if the tuple was found and visible, false otherwise.
    pub fn fetch_tuple_direct(&self, ctid: u64, slot: *mut pg_sys::TupleTableSlot) -> bool {
        unsafe {
            let blockno = (ctid >> 16) as BlockNumber;
            if blockno >= self.nblocks {
                return false;
            }

            let mut tid = pg_sys::ItemPointerData::default();
            utils::u64_to_item_pointer(ctid, &mut tid);

            pg_sys::table_tuple_fetch_row_version(
                self.heaprel.as_ptr(),
                &mut tid,
                self.snapshot,
                slot,
            )
        }
    }

    /// Returns true if the block is all visible.
    fn is_block_all_visible(&mut self, blockno: BlockNumber) -> bool {
        if blockno == self.blockvis.0 {
            return self.blockvis.1;
        }
        self.blockvis.0 = blockno;

        let vm_block_no = blockno / util::HEAPBLOCKS_PER_PAGE;
        unsafe {
            let status = if Some(vm_block_no) == self.vm_block_no
                && self.vmbuff != pg_sys::InvalidBuffer as pg_sys::Buffer
            {
                debug_assert_eq!(
                    pg_sys::BufferGetBlockNumber(self.vmbuff),
                    vm_block_no,
                    "pinned vmbuff does not cover the expected VM mapBlock"
                );
                // Fast path: we already hold a pinned, valid `vmbuff` for exactly this
                // mapBlock, so the C function is guaranteed to take its bit-math branch
                // and will NOT call `vm_readbuf`. That makes it safe to skip the pgrx
                // `pg_guard` wrapper and avoid its per-call overhead.
                // See `raw::visibilitymap_get_status` for the safety contract.
                util::visibilitymap_get_status(self.heaprel.as_ptr(), blockno, &mut self.vmbuff)
            } else {
                // Slow path: either we have no pinned VM page yet, or `blockno` crossed a
                // VM-page boundary. The C function may release the old buffer and call
                // `vm_readbuf` (which can `ereport`), so we MUST go through the guarded
                // wrapper. This also (re)pins `vmbuff` to the correct mapBlock so the
                // fast path can be taken on subsequent calls.
                pg_sys::visibilitymap_get_status(self.heaprel.as_ptr(), blockno, &mut self.vmbuff)
            };

            self.vm_block_no = Some(vm_block_no);
            self.blockvis.1 = status != 0;
        }
        self.blockvis.1
    }

    /// Convenience helper for callers holding an `Arc<Mutex<VisibilityChecker>>`.
    ///
    /// Returns `Some(checker.clone())` if the segment requires visibility checking, or `None` if
    /// the segment is proven all-visible.
    pub fn for_segment_arc(
        checker: &Arc<Mutex<Self>>,
        segment_ord: SegmentOrdinal,
    ) -> tantivy::Result<Option<Arc<Mutex<Self>>>> {
        Ok((!checker.lock().is_segment_all_visible(segment_ord)?).then(|| checker.clone()))
    }

    /// Checks whether all documents in the segment are guaranteed to be visible under this checker's snapshot.
    ///
    /// Independent segments check their insertion bound and deletion directory.
    /// Other immutable segments use the heap visibility map.
    ///
    /// Results are cached per segment in `self.segment_visibility`.
    pub fn is_segment_all_visible(&mut self, segment_ord: SegmentOrdinal) -> tantivy::Result<bool> {
        if let Some(&visible) = self.segment_visibility.get(&segment_ord) {
            return Ok(visible);
        }
        if let Some(filter) = self.index_filter(segment_ord) {
            let visible = filter.all_visible();
            self.segment_visibility.insert(segment_ord, visible);
            return Ok(visible);
        }
        let Some(ffhelper) = self.ffhelper.clone() else {
            return Ok(false);
        };
        let Some(segment) = ffhelper.immutable_segment_reader(segment_ord) else {
            return Ok(false);
        };
        // Disabled shortcuts still record the segment as requiring visibility checks.
        let visible = 'proof: {
            if !enable_visibility_map_shortcuts()
                || self.snapshot.is_null()
                || unsafe { (*self.snapshot).snapshot_type != pg_sys::SnapshotType::SNAPSHOT_MVCC }
                || segment.num_docs() == 0
            {
                break 'proof false;
            }
            if self
                .segment_checks
                .get(&segment_ord)
                .and_then(|ranges| ranges.as_ref())
                .is_some_and(|ranges| ranges.is_empty())
            {
                break 'proof true;
            }
            let Some(blocks) =
                SearchIndexReader::block_bounds(segment).map_err(io::Error::other)?
            else {
                break 'proof false;
            };
            let (first, last) = (*blocks.start(), *blocks.end());
            // Read CTID bounds before fresh VM bits; FFHelper retains shared cleanup admission.
            if first > last || last == pg_sys::InvalidBlockNumber {
                break 'proof false;
            }
            self.dirty_blocks_for_segment(segment, first..last + 1)
                .is_some_and(|blocks| blocks.is_empty())
        };
        if visible {
            self.segment_checks
                .entry(segment_ord)
                .or_insert_with(|| Some(Arc::from([])));
        }
        if let Some(stats) = &self.visibility_stats {
            stats.lock().record_segment(segment, visible);
        }
        self.segment_visibility.insert(segment_ord, visible);
        Ok(visible)
    }

    /// Retains dirty ranges from one VM scan, or returns None to check sparse segments lazily.
    fn dirty_blocks_for_segment(
        &mut self,
        segment: &SegmentReader,
        blocks: Range<BlockNumber>,
    ) -> Option<Arc<[Range<BlockNumber>]>> {
        let span = u64::from(blocks.end) - u64::from(blocks.start);
        if span >= BLOCKS_PER_DOC_FOR_LAZY_VISIBILITY * u64::from(segment.num_docs()) {
            return None;
        }
        let segment_id = segment.segment_id();
        if let Some(ranges) = self.dirty_blocks.get(&segment_id) {
            return Some(ranges.clone());
        }
        Some(self.scan_dirty_blocks(segment_id, blocks))
    }

    fn scan_dirty_blocks(
        &mut self,
        segment_id: SegmentId,
        blocks: Range<BlockNumber>,
    ) -> Arc<[Range<BlockNumber>]> {
        self.blockvis = (pg_sys::InvalidBlockNumber, false);
        let mut block = blocks.start / 32 * 32;
        let mut scratch = vec![TinySet::range_lower(32); util::HEAPBLOCKS_PER_PAGE as usize / 32];
        let mut ranges: Vec<Range<BlockNumber>> = Vec::new();
        let mut dirty_count = 0u64;
        while block < blocks.end {
            check_for_interrupts();
            let span = util::HEAPBLOCKS_PER_PAGE - block % util::HEAPBLOCKS_PER_PAGE;
            let words = (blocks.end - block).min(span).div_ceil(32) as usize;
            let missing = &mut scratch[..words];
            missing.fill(TinySet::range_lower(32));
            self.retain_invisible_blocks(block, missing);
            for (word, &bits) in missing.iter().enumerate() {
                let mut bits = u64::from_le_bytes(bits.into_bytes());
                while bits != 0 {
                    let bit = bits.trailing_zeros();
                    let len = (bits >> bit).trailing_ones();
                    bits &= !((u64::MAX >> (64 - len)) << bit);
                    let start = block + word as BlockNumber * 32 + bit;
                    let range = start.max(blocks.start)..start.saturating_add(len).min(blocks.end);
                    if range.is_empty() {
                        continue;
                    }
                    dirty_count += u64::from(range.end - range.start);
                    if let Some(last) = ranges.last_mut().filter(|last| last.end == range.start) {
                        last.end = range.end;
                    } else {
                        ranges.push(range);
                    }
                }
            }
            block = block.saturating_add(words as BlockNumber * 32);
        }
        if let Some(stats) = &self.visibility_stats {
            stats
                .lock()
                .segments
                .entry(segment_id)
                .or_default()
                .blocks_requiring_checks = Some(dirty_count);
        }
        let span = u64::from(blocks.end).saturating_sub(u64::from(blocks.start));
        self.scanned_visibility
            .record(DirtyBlockCount(dirty_count), BlockSpan(span));
        let num_segments = self.ffhelper.as_ref().map_or(1, |ff| ff.num_segments());
        if self.scanned_visibility.is_stale(
            self.nblocks,
            num_segments,
            crate::gucs::visibility_map_warning_threshold(),
        ) {
            crate::postgres::planner_warnings::warn_stale_visibility_map(self.heaprel.name());
        }
        let ranges: Arc<[Range<BlockNumber>]> = ranges.into();
        self.dirty_blocks.insert(segment_id, ranges.clone());
        ranges
    }

    /// Clears all-visible heap blocks from the candidate bitmap, pinning each VM page once.
    fn retain_invisible_blocks(&mut self, first_block: BlockNumber, mut blocks: &mut [TinySet]) {
        const ALL_VISIBLE_BITS: u64 = 0x5555_5555_5555_5555;
        const LOW_PAIR_PER_NIBBLE: u64 = 0x3333_3333_3333_3333;
        const LOW_NIBBLE_PER_BYTE: u64 = 0x0f0f_0f0f_0f0f_0f0f;
        const LOW_BYTE_PER_U16: u64 = 0x00ff_00ff_00ff_00ff;
        const LOW_U16_PER_U32: u64 = 0x0000_ffff_0000_ffff;

        assert!(first_block.is_multiple_of(32));
        let mut block = u64::from(first_block);
        while !blocks.is_empty() && block < u64::from(self.nblocks) {
            pgrx::check_for_interrupts();
            let blockno = block as u32;
            let page_offset = blockno % util::HEAPBLOCKS_PER_PAGE;
            let words = blocks
                .len()
                .min(((util::HEAPBLOCKS_PER_PAGE - page_offset) / 32) as usize);
            let (page_blocks, remaining) = blocks.split_at_mut(words);
            let valid = (self.nblocks - blockno).min(words as u32 * 32);
            let valid_words = valid.div_ceil(32) as usize;
            let last = page_blocks[valid_words - 1];
            self.is_block_all_visible(blockno);
            if self.vmbuff != pg_sys::InvalidBuffer as pg_sys::Buffer {
                let map = unsafe {
                    pgrx::PageGetContents!(pgrx::BufferGetPage!(self.vmbuff))
                        .get()
                        .cast::<u8>()
                        .add((page_offset / util::HEAPBLOCKS_PER_BYTE) as usize)
                };
                // The VM alternates all-visible and all-frozen bits. Keep only all-visible bits,
                // then pack them into a u32 by doubling the occupied group size at each step.
                for (word, blocks) in page_blocks[..valid_words].iter_mut().enumerate() {
                    if blocks.is_empty() {
                        continue;
                    }
                    // The pin keeps the page allocated, but other backends can change its bits.
                    // Read an owned, byte-aligned value without borrowing the shared page.
                    let bytes = unsafe { map.add(word * 8).cast::<[u8; 8]>().read_volatile() };
                    let mut visible = u64::from_le_bytes(bytes) & ALL_VISIBLE_BITS;
                    if visible == ALL_VISIBLE_BITS {
                        blocks.clear();
                        continue;
                    }
                    visible = (visible | (visible >> 1)) & LOW_PAIR_PER_NIBBLE;
                    visible = (visible | (visible >> 2)) & LOW_NIBBLE_PER_BYTE;
                    visible = (visible | (visible >> 4)) & LOW_BYTE_PER_U16;
                    visible = (visible | (visible >> 8)) & LOW_U16_PER_U32;
                    visible = (visible | (visible >> 16)) & u64::from(u32::MAX);
                    *blocks = blocks.intersect(TinySet::deserialize((!visible).to_le_bytes()));
                }
                if !valid.is_multiple_of(32) {
                    page_blocks[valid_words - 1] = page_blocks[valid_words - 1]
                        .union(last.intersect(TinySet::range_greater_or_equal(valid % 32)));
                }
            }
            block += words as u64 * 32;
            blocks = remaining;
        }
    }

    /// Caches the document ranges needing visibility checks for this segment and snapshot.
    fn doc_id_ranges_needing_visibility_checks(
        &mut self,
        segment_ord: SegmentOrdinal,
    ) -> Option<Arc<[Range<DocId>]>> {
        if !enable_visibility_map_shortcuts() {
            return None;
        }
        if !self.segment_checks.contains_key(&segment_ord) {
            // Map dirty VM pages to document ranges once per snapshot.
            let ranges = (|| -> anyhow::Result<Option<Vec<Range<DocId>>>> {
                if self.snapshot.is_null()
                    || unsafe {
                        (*self.snapshot).snapshot_type != pg_sys::SnapshotType::SNAPSHOT_MVCC
                    }
                {
                    return Ok(None);
                }
                let Some(ffhelper) = self.ffhelper.clone() else {
                    return Ok(None);
                };
                let Some(segment) = ffhelper.immutable_segment_reader(segment_ord) else {
                    return Ok(None);
                };
                let descending = ffhelper
                    .sort_order()
                    .is_some_and(|sort| sort.order == Order::Desc);
                let Some(mut map) = BlockToDocIdMap::open(segment)? else {
                    return Ok(None);
                };
                // Reuse the VM scan from the segment proof, or scan once on first use.
                let Some(block_ranges) = self.dirty_blocks_for_segment(segment, map.block_range())
                else {
                    return Ok(None);
                };
                const RANGES_PER_BATCH: usize = 128;
                let mut ranges = Vec::new();
                for blocks in block_ranges.chunks(RANGES_PER_BATCH) {
                    ranges.extend(map.doc_id_ranges_for_blocks(blocks)?);
                }
                // Coalesce adjacent document ranges across batch boundaries.
                ranges.dedup_by(|next, previous| {
                    if previous.end == next.start {
                        previous.end = next.end;
                        true
                    } else {
                        false
                    }
                });
                if descending {
                    for range in &mut ranges {
                        *range = segment.max_doc() - range.end..segment.max_doc() - range.start;
                    }
                    ranges.reverse();
                }
                Ok(Some(ranges))
            })()
            .expect("failed to read heap-block visibility metadata")
            .map(Arc::from);
            self.segment_checks.insert(segment_ord, ranges);
        }
        self.segment_checks[&segment_ord].clone()
    }

    /// Splits matching bits into (proven visible, needs visibility checks) without
    /// enumerating document IDs. Only matches inside dirty document ranges need checks.
    /// For example, if a window has 500 matches and a dirty range covers 10 document
    /// IDs, but only 3 of those IDs match, 497 matches stay on the bitmap fast path
    /// and only 3 need checking. A dirty range with no matches adds no checks.
    /// If visibility proof is unavailable, all matches need checking.
    pub fn partition_bitmap_visibility(
        &mut self,
        segment_ord: SegmentOrdinal,
        base: DocId,
        mask: &tantivy::DocIdBitmap,
    ) -> (tantivy::DocIdBitmap, tantivy::DocIdBitmap) {
        let mut visible = *mask;
        let mut dirty = [TinySet::EMPTY; 16];
        if !self.check_visibility {
            return (visible, dirty);
        }
        let ranges = if let Some(filter) = self.index_filter(segment_ord) {
            if let Some(filtered) = filter.filter_bitmap(base, visible) {
                return (filtered, dirty);
            }
            if !filter.prefers_page_filter() {
                return (dirty, visible);
            }
            self.index_delete_ranges(segment_ord)
        } else {
            self.doc_id_ranges_needing_visibility_checks(segment_ord)
        };
        let Some(ranges) = ranges else {
            return (dirty, visible);
        };
        let end = base.saturating_add(mask.len() as u32 * 64);
        let first = ranges.partition_point(|range| range.end <= base);
        for range in ranges[first..].iter().take_while(|range| range.start < end) {
            let start = range.start.max(base) - base;
            let end = range.end.min(end) - base;
            for word in start as usize / 64..(end as usize).div_ceil(64) {
                let lower = start.saturating_sub(word as u32 * 64);
                let upper = (end - word as u32 * 64).min(64);
                let bits = TinySet::range_greater_or_equal(lower).intersect(TinySet::deserialize(
                    (u64::MAX >> (64 - upper)).to_le_bytes(),
                ));
                dirty[word] = dirty[word].union(mask[word].intersect(bits));
                visible[word] =
                    visible[word].intersect(TinySet::deserialize((!bits.into_u64()).to_le_bytes()));
            }
        }
        (visible, dirty)
    }

    /// Checks if a single document is visible under this checker's snapshot.
    pub fn check_doc(&mut self, segment_ord: SegmentOrdinal, doc_id: DocId) -> bool {
        if !self.check_visibility {
            return true;
        }
        if let Some(filter) = self.index_filter(segment_ord) {
            return filter.visible(doc_id);
        }
        if let Some(ranges) = self.doc_id_ranges_needing_visibility_checks(segment_ord) {
            if ranges.is_empty() {
                return true;
            }
            let idx = ranges.partition_point(|range| range.end <= doc_id);
            if idx == ranges.len() || ranges[idx].start > doc_id {
                return true;
            }
        }
        let Some(ctid) = self
            .ffhelper
            .as_ref()
            .and_then(|ff| ff.ctid(segment_ord).as_u64(doc_id))
        else {
            return false;
        };
        self.resolve_visible(ctid, None, false).is_some()
    }

    /// Checks visibility of documents within a segment and populates a boolean visibility mask.
    ///
    /// If all documents are confirmed visible, returns [`VisibilityMask::All`] and avoids
    /// modifying `mask`. Otherwise, populates `mask` and returns [`VisibilityMask::Some`].
    ///
    /// # Preconditions
    ///
    /// `doc_ids` must be sorted in ascending order:
    /// `doc_ids.windows(2).all(|w| w[0] <= w[1])`.
    ///
    /// Walks sorted `doc_ids` against dirty `ranges`, invoking `f(start, end)` for each
    /// non-empty chunk of `doc_ids[start..end]` that intersects a dirty range.
    fn for_each_dirty_doc_range<F>(ranges: &[Range<DocId>], doc_ids: &[DocId], mut f: F)
    where
        F: FnMut(usize, usize),
    {
        if ranges.is_empty() || doc_ids.is_empty() {
            return;
        }
        let mut start = 0;
        let first_range = ranges.partition_point(|range| range.end <= doc_ids[0]);
        let mut remaining_ranges = &ranges[first_range..];
        while let Some((range, rest)) = remaining_ranges.split_first() {
            remaining_ranges = rest;
            start += doc_ids[start..].partition_point(|&doc| doc < range.start);
            if start == doc_ids.len() {
                break;
            }
            let end = start + doc_ids[start..].partition_point(|&doc| doc < range.end);
            if start == end {
                // Jump over ranges that end before the next query match.
                let skip = remaining_ranges.partition_point(|range| range.end <= doc_ids[start]);
                remaining_ranges = &remaining_ranges[skip..];
                continue;
            }
            f(start, end);
            start = end;
        }
    }

    /// Spans of `doc_ids` that need heap checks. Every doc needs one when the segment's dirty
    /// doc ranges are unknown.
    fn spans_needing_checks(
        ranges: Option<&[Range<DocId>]>,
        doc_ids: &[DocId],
    ) -> Vec<Range<usize>> {
        let Some(ranges) = ranges else {
            return std::iter::once(0..doc_ids.len()).collect();
        };
        let mut spans = Vec::new();
        Self::for_each_dirty_doc_range(ranges, doc_ids, |start, end| spans.push(start..end));
        spans
    }

    /// Checks all `spans` in one heap pass, so the prefetch also reads blocks of later spans.
    /// `results` gets one visible ctid or `None` per checked doc, in span order.
    fn check_doc_spans(
        &mut self,
        segment_ord: SegmentOrdinal,
        doc_ids: &[DocId],
        spans: &[Range<usize>],
        results: &mut Vec<Option<u64>>,
    ) -> bool {
        let docs: Vec<DocId> = spans
            .iter()
            .flat_map(|span| doc_ids[span.clone()].iter().copied())
            .collect();
        let ffhelper = self
            .ffhelper
            .clone()
            .expect("FFHelper must be configured to check segment doc visibility");
        let mut raw_ctids = std::mem::take(&mut self.raw_ctids_scratch);
        raw_ctids.clear();
        raw_ctids.resize(docs.len(), None);
        ffhelper.ctid(segment_ord).as_u64s(&docs, &mut raw_ctids);
        results.clear();
        results.resize(docs.len(), None);
        let all_visible = self.check_raw_ctids_impl(&raw_ctids, results, false);
        self.raw_ctids_scratch = raw_ctids;
        if !all_visible && let Some(retry_state) = &self.topk_retry_state {
            retry_state.record_invisible_docs(segment_ord, &docs, results);
        }
        all_visible
    }

    /// Checks if a slice of `DocId`s within a segment are visible and sets bits in `mask`.
    ///
    /// `doc_ids` must be sorted in ascending order:
    /// `doc_ids.windows(2).all(|w| w[0] <= w[1])`.
    ///
    /// For all-visible blocks, visibility is confirmed via the visibility map fast-path without
    /// reading heap buffers.
    pub fn check_segment_docs_mask<'a>(
        &mut self,
        segment_ord: SegmentOrdinal,
        doc_ids: &[DocId],
        mask: &'a mut Vec<bool>,
    ) -> VisibilityMask<'a> {
        if doc_ids.is_empty() || !self.check_visibility {
            return VisibilityMask::All {
                count: doc_ids.len(),
            };
        }
        assert!(
            doc_ids.is_sorted(),
            "visibility batches must be in doc ID order"
        );
        let mut initialized = false;
        if let Some(all) = self.filter_index_docs(segment_ord, doc_ids, |i| {
            if !initialized {
                mask.clear();
                mask.resize(doc_ids.len(), true);
                initialized = true;
            }
            mask[i] = false;
        }) {
            return if all {
                VisibilityMask::All {
                    count: doc_ids.len(),
                }
            } else {
                VisibilityMask::Some(mask.as_slice())
            };
        }
        let ranges = self.doc_id_ranges_needing_visibility_checks(segment_ord);
        // Fast path: if all blocks in the segment are confirmed all-visible, exit immediately.
        if ranges.as_ref().is_some_and(|r| r.is_empty()) {
            return VisibilityMask::All {
                count: doc_ids.len(),
            };
        }

        mask.clear();
        mask.resize(doc_ids.len(), true);

        let spans = Self::spans_needing_checks(ranges.as_deref(), doc_ids);
        let mut ctids = Vec::new();
        let all_visible = self.check_doc_spans(segment_ord, doc_ids, &spans, &mut ctids);
        for (pos, ctid) in spans.iter().flat_map(|span| span.clone()).zip(&ctids) {
            if ctid.is_none() {
                mask[pos] = false;
            }
        }
        debug_assert_eq!(all_visible, mask.iter().all(|&v| v));
        if all_visible {
            VisibilityMask::All {
                count: doc_ids.len(),
            }
        } else {
            VisibilityMask::Some(mask.as_slice())
        }
    }

    /// Checks if a slice of `DocId`s within a segment are visible, fetching ctids directly from
    /// the configured [`FFHelper`].
    ///
    /// If all documents are confirmed visible, returns [`VisibilityCtids::All`].
    /// Otherwise, populates `results` and returns [`VisibilityCtids::Some`].
    ///
    /// For all-visible blocks, visibility is confirmed via the visibility map fast-path without
    /// reading heap buffers. The returned CTID for an all-visible block is the raw index CTID,
    /// which may be an index root pointing to a HOT redirect (`LP_REDIRECT`).
    ///
    /// This is safe and optimal when callers (such as `VisibilityFilterExec` or `BatchScanner`)
    /// pass the CTID to a downstream tuple fetcher (such as `JoinScanState::build_result_tuple`
    /// or `BaseScan::check_visibility`) that follows HOT redirects via `table_index_fetch_tuple`
    /// (`exec_if_visible`) for the final surviving rows, avoiding heap page reads for candidate
    /// rows discarded during query execution.
    pub fn check_segment_docs<'a>(
        &mut self,
        segment_ord: SegmentOrdinal,
        doc_ids: &[DocId],
        results: &'a mut Vec<Option<u64>>,
    ) -> VisibilityCtids<'a> {
        self.check_segment_docs_impl(segment_ord, doc_ids, results, false)
    }

    /// Checks visibility of documents within a segment, deferring fast-field CTID lookups for
    /// all-visible blocks.
    ///
    /// For all-visible blocks (determined via the visibility map and `.ctid_map`), emits
    /// [`DeferredCtid::from_doc_address`] without reading the `ctid` fast field.
    ///
    /// For dirty blocks, reads the fast-field CTID and checks heap MVCC visibility via
    /// [`Self::check_raw_ctids_impl`], emitting the raw CTID for visible rows
    /// and `None` for invisible rows.
    ///
    /// If all documents in the batch are confirmed visible, returns [`VisibilityCtids::All`].
    /// Otherwise, populates `results` and returns [`VisibilityCtids::Some`].
    pub fn check_segment_docs_lazy<'a>(
        &mut self,
        segment_ord: SegmentOrdinal,
        doc_ids: &[DocId],
        results: &'a mut Vec<Option<u64>>,
    ) -> VisibilityCtids<'a> {
        results.clear();
        results.resize(doc_ids.len(), None);

        if doc_ids.is_empty() {
            return VisibilityCtids::All(results.as_slice());
        }

        assert!(
            doc_ids.is_sorted(),
            "visibility batches must be in doc ID order"
        );

        if !self.check_visibility
            || self
                .ffhelper
                .as_ref()
                .is_some_and(|h| h.has_xmin(segment_ord))
        {
            for (i, &doc_id) in doc_ids.iter().enumerate() {
                results[i] = Some(DeferredCtid::from_doc_address(segment_ord, doc_id).as_u64());
            }
            if !self.check_visibility {
                return VisibilityCtids::All(results.as_slice());
            }
            if let Some(all) = self.filter_index_docs(segment_ord, doc_ids, |i| results[i] = None) {
                return if all {
                    VisibilityCtids::All(results.as_slice())
                } else {
                    VisibilityCtids::Some(results.as_slice())
                };
            }
        }

        let ranges = self.doc_id_ranges_needing_visibility_checks(segment_ord);

        // Fast path: if all blocks in the segment are confirmed all-visible under MVCC snapshot,
        // all documents are deferred without fast-field reads.
        if ranges.as_ref().is_some_and(|r| r.is_empty()) {
            for (i, &doc_id) in doc_ids.iter().enumerate() {
                results[i] = Some(DeferredCtid::from_doc_address(segment_ord, doc_id).as_u64());
            }
            return VisibilityCtids::All(results.as_slice());
        }

        if ranges.is_some() {
            for (i, &doc_id) in doc_ids.iter().enumerate() {
                results[i] = Some(DeferredCtid::from_doc_address(segment_ord, doc_id).as_u64());
            }
        }
        let spans = Self::spans_needing_checks(ranges.as_deref(), doc_ids);
        let mut ctids = Vec::new();
        let all_visible = self.check_doc_spans(segment_ord, doc_ids, &spans, &mut ctids);
        for (pos, ctid) in spans.iter().flat_map(|span| span.clone()).zip(ctids) {
            results[pos] = ctid;
        }
        debug_assert_eq!(all_visible, results.iter().all(|r| r.is_some()));
        if all_visible {
            VisibilityCtids::All(results.as_slice())
        } else {
            VisibilityCtids::Some(results.as_slice())
        }
    }

    /// Checks if a slice of `DocId`s within a segment are visible and resolves each CTID to the
    /// physical HOT member visible under this checker's snapshot, fetching ctids directly from
    /// the configured [`FFHelper`].
    ///
    /// If all documents are confirmed visible, returns [`VisibilityCtids::All`].
    /// Otherwise, populates `results` and returns [`VisibilityCtids::Some`].
    ///
    /// Unlike [`Self::check_segment_docs`], this forces a heap buffer read and executes `heap_hot_search_buffer`
    /// for every tuple even on all-visible blocks, guaranteeing that the returned CTID is the exact
    /// physical heap location of the visible tuple (never an index root redirect).
    ///
    /// NOTE: This touches shared buffers for every block and is significantly more expensive than
    /// [`Self::check_segment_docs`]. Use this only when the caller requires the physical heap CTID directly
    /// and will not perform an index-based heap fetch (e.g. in `SearchIndexReader::collect_ctidset`).
    pub fn resolve_segment_docs<'a>(
        &mut self,
        segment_ord: SegmentOrdinal,
        doc_ids: &[DocId],
        results: &'a mut Vec<Option<u64>>,
    ) -> VisibilityCtids<'a> {
        self.check_segment_docs_impl(segment_ord, doc_ids, results, true)
    }

    fn check_segment_docs_impl<'a>(
        &mut self,
        segment_ord: SegmentOrdinal,
        doc_ids: &[DocId],
        results: &'a mut Vec<Option<u64>>,
        resolve_hot: bool,
    ) -> VisibilityCtids<'a> {
        results.clear();
        results.resize(doc_ids.len(), None);

        if doc_ids.is_empty() {
            return VisibilityCtids::All(results.as_slice());
        }

        let ffhelper = self
            .ffhelper
            .clone()
            .expect("FFHelper must be configured to check segment doc visibility");

        let mut raw_ctids = std::mem::take(&mut self.raw_ctids_scratch);
        raw_ctids.resize(doc_ids.len(), None);
        ffhelper.ctid(segment_ord).as_u64s(doc_ids, &mut raw_ctids);

        if !resolve_hot && self.check_visibility && ffhelper.has_xmin(segment_ord) {
            results.copy_from_slice(&raw_ctids);
            if let Some(all) = self.filter_index_docs(segment_ord, doc_ids, |i| results[i] = None) {
                self.raw_ctids_scratch = raw_ctids;
                return if all {
                    VisibilityCtids::All(results.as_slice())
                } else {
                    VisibilityCtids::Some(results.as_slice())
                };
            }
        }

        if !self.check_visibility {
            results.copy_from_slice(&raw_ctids);
            let all_visible = results.iter().all(|r| r.is_some());
            self.raw_ctids_scratch = raw_ctids;
            return if all_visible {
                VisibilityCtids::All(results.as_slice())
            } else {
                VisibilityCtids::Some(results.as_slice())
            };
        }

        let ranges = if resolve_hot {
            None
        } else {
            self.doc_id_ranges_needing_visibility_checks(segment_ord)
        };

        // Fast path: if all blocks in the segment are confirmed all-visible under MVCC snapshot
        // and resolve_hot is false, all CTIDs in results are already valid without heap reads.
        if !resolve_hot && ranges.as_ref().is_some_and(|r| r.is_empty()) {
            results.copy_from_slice(&raw_ctids);
            let all_visible = results.iter().all(|r| r.is_some());
            self.raw_ctids_scratch = raw_ctids;
            return if all_visible {
                VisibilityCtids::All(results.as_slice())
            } else {
                VisibilityCtids::Some(results.as_slice())
            };
        }

        let all_visible = if !resolve_hot
            && doc_ids.is_sorted()
            && let Some(ranges) = &ranges
        {
            results.copy_from_slice(&raw_ctids);
            let spans = Self::spans_needing_checks(Some(ranges), doc_ids);
            let dirty_ctids: Vec<Option<u64>> = spans
                .iter()
                .flat_map(|span| raw_ctids[span.clone()].iter().copied())
                .collect();
            let mut checked = vec![None; dirty_ctids.len()];
            self.check_raw_ctids_impl(&dirty_ctids, &mut checked, false);
            for (pos, ctid) in spans.iter().flat_map(|span| span.clone()).zip(checked) {
                results[pos] = ctid;
            }
            results.iter().all(|r| r.is_some())
        } else {
            self.check_raw_ctids_impl(&raw_ctids, results, resolve_hot)
        };

        self.raw_ctids_scratch = raw_ctids;
        debug_assert_eq!(all_visible, results.iter().all(|r| r.is_some()));
        if !all_visible && let Some(retry_state) = &self.topk_retry_state {
            retry_state.record_invisible_docs(segment_ord, doc_ids, results);
        }
        if all_visible {
            VisibilityCtids::All(results.as_slice())
        } else {
            VisibilityCtids::Some(results.as_slice())
        }
    }

    fn check_raw_ctids_impl(
        &mut self,
        ctids: &[Option<u64>],
        results: &mut [Option<u64>],
        resolve_hot: bool,
    ) -> bool {
        if ctids.is_empty() {
            return true;
        }
        assert_eq!(ctids.len(), results.len());
        if !self.check_visibility {
            results.copy_from_slice(ctids);
            return results.iter().all(|r| r.is_some());
        }

        let mut all_visible = true;
        let mut sorted_indices: Vec<(usize, u64)> = Vec::with_capacity(ctids.len());
        for (i, maybe_ctid) in ctids.iter().enumerate() {
            let ctid = maybe_ctid.expect("doc in search index must have a ctid");
            sorted_indices.push((i, ctid));
        }
        sorted_indices.sort_unstable_by_key(|(_, ctid)| *ctid);

        // Listing the heap blocks to read up front lets each read overlap with the ones after it.
        let mut heap_blocks: Vec<BlockNumber> = Vec::new();
        for &(_, ctid) in &sorted_indices {
            let blockno = (ctid >> 16) as BlockNumber;
            if heap_blocks.last() != Some(&blockno)
                && blockno < self.nblocks
                && (resolve_hot || !self.is_block_all_visible(blockno))
            {
                heap_blocks.push(blockno);
            }
        }
        let heaprel = self.heaprel.as_ptr();
        let forknum = self.heaprel.fork_number();
        let distance = self.prefetch_distance;
        let mut prefetched = 0;
        let mut prefetch_ahead_of = |reading: usize| {
            let end = heap_blocks.len().min(reading + 1 + distance);
            while prefetched < end {
                let first = heap_blocks[prefetched];
                let mut next = prefetched + 1;
                while let Some(&block) = heap_blocks.get(next)
                    && block <= heap_blocks[next - 1].saturating_add(PREFETCH_MAX_GAP)
                    && block < first.saturating_add(PREFETCH_MAX_BLOCKS)
                {
                    next += 1;
                }
                // The kernel already reads ahead in a range that the reads have reached, and
                // advice there only splits its requests.
                if prefetched > reading {
                    unsafe { prefetch_range(heaprel, forknum, &heap_blocks[prefetched..next]) };
                }
                prefetched = next;
            }
        };

        let mut current_buffer: Option<crate::postgres::storage::buffer::Buffer> = None;
        let mut current_block = pg_sys::InvalidBlockNumber;
        let mut next_read = 0;

        for (idx, ctid) in sorted_indices {
            let blockno = (ctid >> 16) as BlockNumber;
            // acquire the block's buffer once per run of same-block ctids and
            // hold its lock across the run
            if blockno != current_block && heap_blocks.get(next_read) == Some(&blockno) {
                drop(current_buffer.take());
                prefetch_ahead_of(next_read);
                next_read += 1;
                current_buffer = Some(self.bman.get_buffer(blockno));
                current_block = blockno;
            }
            let locked_buffer = current_buffer
                .as_ref()
                .filter(|_| blockno == current_block)
                .map(|buffer| *buffer.deref());
            let vis = self.resolve_visible(ctid, locked_buffer, resolve_hot);
            if vis.is_none() {
                all_visible = false;
            }
            results[idx] = vis;
        }

        debug_assert_eq!(all_visible, results.iter().all(|r| r.is_some()));
        all_visible
    }

    /// Resolves a ctid to its visible ctid under the checker's snapshot,
    /// following any HOT chain; `None` if invisible or stale. A caller
    /// already holding a pin and share lock on the ctid's block passes the
    /// buffer; otherwise the tuple is checked under a short share lock,
    /// reusing a cached pin on the heap block across calls since consecutive
    /// checks tend to hit the same block.
    fn resolve_visible(
        &mut self,
        ctid: u64,
        locked_buffer: Option<pg_sys::Buffer>,
        resolve_hot: bool,
    ) -> Option<u64> {
        let blockno = (ctid >> 16) as BlockNumber;
        if blockno >= self.nblocks {
            self.invisible_tuple_count += 1;
            return None;
        }
        if !resolve_hot && self.is_block_all_visible(blockno) {
            return Some(ctid);
        }
        self.heap_tuple_check_count += 1;
        let (buffer, _lock) = match locked_buffer {
            Some(buffer) => (buffer, None),
            None => {
                if self.cached_heap_block != blockno {
                    drop(self.cached_heap_pin.take());
                    self.cached_heap_pin = Some(self.bman.pinned_buffer(blockno));
                    self.cached_heap_block = blockno;
                }
                let pg_buffer = self.cached_heap_pin.as_ref().unwrap().pg_buffer();
                (
                    pg_buffer,
                    Some(unsafe { BorrowedBuffer::from_pg(pg_buffer) }),
                )
            }
        };

        unsafe {
            utils::u64_to_item_pointer(ctid, &mut self.tid);

            let mut heap_tuple_data: pg_sys::HeapTupleData = std::mem::zeroed();
            let mut all_dead = false;

            let found = pg_sys::heap_hot_search_buffer(
                &mut self.tid,
                self.heaprel.as_ptr(),
                buffer,
                self.snapshot,
                &mut heap_tuple_data,
                &mut all_dead,
                true, // first_call
            );

            if found {
                Some(utils::item_pointer_to_u64(self.tid))
            } else {
                self.invisible_tuple_count += 1;
                None
            }
        }
    }
}

/// Direct `extern "C"` bindings for Postgres functions that bypass the pgrx `pg_guard` wrapper.
///
/// Functions declared here MUST only be called when the caller has independently established
/// that the underlying C function will not `ereport`. The `pg_guard` wrapper exists to translate
/// Postgres `longjmp` into a Rust panic so destructors run; bypassing it on a code path that
/// could elog risks leaking pinned buffers, locks, and other RAII-tracked resources.
///
/// See `heap::VisibilityChecker::is_block_all_visible` for an example of a caller that
/// speculatively checks the C function's fast-path precondition before bypassing the wrapper.
mod util {
    use pgrx::pg_sys::{self, BlockNumber, Buffer, Relation};

    /// Mirrors `#define HEAPBLOCKS_PER_BYTE` from `src/backend/access/heap/visibilitymap.c`:
    /// `BITS_PER_BYTE / BITS_PER_HEAPBLOCK`. Number of heap blocks represented in one byte.
    pub const HEAPBLOCKS_PER_BYTE: u32 = 8 / pg_sys::BITS_PER_HEAPBLOCK;

    /// Number of usable bitmap bytes on a VM page, mirroring `#define MAPSIZE` from
    /// `src/backend/access/heap/visibilitymap.c`: `BLCKSZ - MAXALIGN(SizeOfPageHeaderData)`.
    /// The page header is NOT available for the bitmap, so this is smaller than `BLCKSZ`.
    const MAPSIZE: u32 = {
        // SizeOfPageHeaderData == offsetof(PageHeaderData, pd_linp); see pgrx `SizeOfPageHeaderData`.
        let header = pg_sys::maxalign(std::mem::offset_of!(pg_sys::PageHeaderData, pd_linp));
        pg_sys::BLCKSZ - header as u32
    };

    /// Mirrors `#define HEAPBLOCKS_PER_PAGE` from `src/backend/access/heap/visibilitymap.c`:
    /// `MAPSIZE * HEAPBLOCKS_PER_BYTE`. Number of heap blocks covered by one VM page
    /// (~32672 for a standard 8KB build).
    ///
    /// This MUST equal Postgres's value: it is the divisor for the VM-buffer cache slot index in
    /// [`crate::postgres::heap::VisibilityChecker::is_block_all_visible`]. If it disagrees with
    /// Postgres's internal `HEAPBLK_TO_MAPBLOCK`, our slot index points at the wrong VM page near
    /// every page boundary, and the unguarded fast path forces a `vm_readbuf` (a safety-contract
    /// violation that also thrashes the VM cache).
    pub const HEAPBLOCKS_PER_PAGE: u32 = MAPSIZE * HEAPBLOCKS_PER_BYTE;

    unsafe extern "C" {
        /// Raw binding to Postgres `visibilitymap_get_status`. Safe to call without the
        /// pgrx wrapper ONLY when the caller has confirmed `*buf` is valid and already
        /// holds the correct mapBlock for `heapBlk` — i.e. the C function will take its
        /// fast bit-math branch and will not invoke `vm_readbuf`.
        pub fn visibilitymap_get_status(
            rel: Relation,
            heapBlk: BlockNumber,
            buf: *mut Buffer,
        ) -> u8;
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn test_visibility_mask_all() {
        let mask = VisibilityMask::All { count: 5 };
        assert_eq!(mask.count_visible(), 5);

        let mut indices = Vec::new();
        mask.for_each_visible(|i| indices.push(i));
        assert_eq!(indices, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn test_visibility_mask_some() {
        let raw = vec![true, false, true, false, true];
        let mask = VisibilityMask::Some(&raw);
        assert_eq!(mask.count_visible(), 3);

        let mut indices = Vec::new();
        mask.for_each_visible(|i| indices.push(i));
        assert_eq!(indices, vec![0, 2, 4]);
    }

    #[test]
    fn test_visibility_ctids_all() {
        let ctids = vec![Some(10), Some(20), Some(30)];
        let vis = VisibilityCtids::All(&ctids);

        let mut collected = Vec::new();
        vis.for_each_visible(|i, c| collected.push((i, c)));
        assert_eq!(collected, vec![(0, 10), (1, 20), (2, 30)]);

        assert_eq!(vis.iter_visible().collect::<Vec<_>>(), vec![10, 20, 30]);
    }

    #[test]
    fn test_visibility_ctids_some() {
        let ctids = vec![Some(10), None, Some(30), None];
        let vis = VisibilityCtids::Some(&ctids);

        let mut collected = Vec::new();
        vis.for_each_visible(|i, c| collected.push((i, c)));
        assert_eq!(collected, vec![(0, 10), (2, 30)]);

        assert_eq!(vis.iter_visible().collect::<Vec<_>>(), vec![10, 30]);
    }

    #[test]
    fn test_scanned_visibility_progress_extrapolation() {
        // 16,000-block table across 16 ctid-sorted segments (1,000 blocks/segment).
        // Scanning 1 dirty segment extrapolates to 16,000 dirty blocks >= 10,000 threshold.
        let mut progress = ScannedVisibilityProgress::default();
        progress.record(DirtyBlockCount(1_000), BlockSpan(1_000));
        assert!(progress.is_stale(16_000, 16, 10_000));
        assert!(!progress.is_stale(16_000, 16, 0));

        // Tiny 1-block tail segment on a 20,000-block table with 10 segments must not
        // extrapolate to the whole table on its own.
        let mut tail_only = ScannedVisibilityProgress::default();
        tail_only.record(DirtyBlockCount(1), BlockSpan(1));
        assert!(!tail_only.is_stale(20_000, 10, 10_000));
        // Once a full clean segment (2,000 blocks, 0 dirty) is also scanned, the sample is
        // representative and overall staleness is 1 / 2001 (< 50%), so it does not warn.
        tail_only.record(DirtyBlockCount(0), BlockSpan(2_000));
        assert!(!tail_only.is_stale(20_000, 10, 10_000));

        // Below 50% dirty fraction does not warn even if dirty count exceeds threshold.
        let mut mostly_clean = ScannedVisibilityProgress::default();
        mostly_clean.record(DirtyBlockCount(12_000), BlockSpan(30_000));
        assert!(!mostly_clean.is_stale(30_000, 1, 10_000));

        // Overlapping unsorted segments (each spanning all 5,000 blocks of a 5,000-block table)
        // must not double-count to exceed a 10,000-block threshold.
        let mut overlapping = ScannedVisibilityProgress::default();
        for _ in 0..4 {
            overlapping.record(DirtyBlockCount(5_000), BlockSpan(5_000));
        }
        assert!(!overlapping.is_stale(5_000, 4, 10_000));
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::prelude::*;

    #[pg_test]
    fn bitmap_window_visibility_partition() {
        Spi::run("CREATE TABLE bitmap_visibility_windows (id int)").unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'bitmap_visibility_windows'::regclass::oid")
            .unwrap()
            .unwrap();
        let relation = PgSearchRelation::open(oid);
        let mut checker =
            VisibilityChecker::with_rel_and_snap(&relation, unsafe { pg_sys::GetActiveSnapshot() });
        let ranges = [10..20, 63..65, 1023..1025, 2048..3072, 4096..4100];
        checker
            .segment_checks
            .insert(0, Some(Arc::from(ranges.clone())));
        for base in [0, 1, 63, 64, 1024, 2048, 3072, 4096, 8192] {
            for stride in [1, 3, 67, 1025] {
                let mut mask = [TinySet::EMPTY; 16];
                for bit in (0..1024).step_by(stride) {
                    mask[bit / 64].insert_mut((bit % 64) as u32);
                }
                let (visible, dirty) = checker.partition_bitmap_visibility(0, base, &mask);
                for bit in 0..1024 {
                    let doc = base + bit as u32;
                    let matches = bit % stride == 0;
                    let needs_check = ranges.iter().any(|range| range.contains(&doc));
                    let test_bit = 1 << (bit % 64);
                    assert_eq!(
                        visible[bit / 64].into_u64() & test_bit != 0,
                        matches && !needs_check
                    );
                    assert_eq!(
                        dirty[bit / 64].into_u64() & test_bit != 0,
                        matches && needs_check
                    );
                }
            }
        }
        let empty = [TinySet::EMPTY; 16];
        let full = [TinySet::range_greater_or_equal(0); 16];
        assert_eq!(
            checker.partition_bitmap_visibility(0, 0, &empty),
            (empty, empty)
        );
        checker.segment_checks.insert(1, None);
        assert_eq!(
            checker.partition_bitmap_visibility(1, 0, &full),
            (empty, full)
        );
        checker.segment_checks.insert(2, Some(Arc::from([])));
        assert_eq!(
            checker.partition_bitmap_visibility(2, 0, &full),
            (full, empty)
        );
        Spi::run("SET LOCAL paradedb.enable_visibility_map_shortcuts = off").unwrap();
        assert_eq!(
            checker.partition_bitmap_visibility(0, 0, &full),
            (empty, full)
        );
        checker.check_visibility = false;
        assert_eq!(
            checker.partition_bitmap_visibility(0, 0, &full),
            (full, empty)
        );
    }
}
