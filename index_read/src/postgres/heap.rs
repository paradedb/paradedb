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

use crate::api::{HashMap, HashSet};
use crate::gucs::enable_visibility_map_shortcuts;
use crate::index::ctid_map::BlockToDocIdMap;
use crate::index::fast_fields_helper::FFHelper;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::buffer::{BorrowedBuffer, BufferManager, PinnedBuffer};
use crate::postgres::utils;
use crate::scan::deferred_encode::DeferredCtid;
use parking_lot::{Mutex, RwLock};
use pgrx::check_for_interrupts;
use pgrx::cmacros::c::Pointer;
use pgrx::pg_sys::{self, BlockNumber};
use tantivy::SegmentReader;
use tantivy::index::SegmentId;
use tantivy::{DocAddress, DocId, Order, SegmentOrdinal};
use tantivy_common::TinySet;

pub use storage::postgres::heap::*;

// Prefer per-match CTID checks at this heap-block span per live document.
pub const BLOCKS_PER_DOC_FOR_LAZY_VISIBILITY: u64 = 256;

/// Maximum distinct dirty heap pages requested in a single `CoordinatorVisibilityService` RPC batch.
pub const REMOTE_VISIBILITY_RPC_BATCH_SIZE: usize = 2048;

/// Per-segment heap visibility map snapshot captured on the coordinator under the query's MVCC
/// snapshot before folding into a deduplicated table-level [`CoordinatorVisibilityMap`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SegmentVisibilityMap {
    /// Every heap block referenced by this segment was proven all-visible in Postgres's VM.
    AllVisible,
    /// Blocks in `scanned_start..scanned_end` were scanned in Postgres's VM; only blocks inside
    /// `dirty_ranges` (sorted, disjoint half-open `[start, end)` pairs) require heap checks.
    DirtyBlocks {
        scanned_start: BlockNumber,
        scanned_end: BlockNumber,
        dirty_ranges: Vec<(BlockNumber, BlockNumber)>,
    },
    /// VM shortcuts could not be applied (e.g. sparse segment or non-MVCC snapshot); every
    /// block must be verified via coordinator heap RPC.
    CheckAll,
}

impl SegmentVisibilityMap {
    pub fn is_all_visible(&self) -> bool {
        matches!(self, Self::AllVisible)
    }
}

/// Per-segment visibility coverage inside a table-level [`CoordinatorVisibilityMap`].
///
/// PostgreSQL's visibility map is per heap relation, not per Tantivy segment, so dirty block
/// intervals are stored once on [`CoordinatorVisibilityMap`] instead of duplicated across
/// overlapping segments.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SegmentVmCoverage {
    /// Every heap block referenced by this segment was proven all-visible in Postgres's VM.
    AllVisible,
    /// Blocks in `scanned` were scanned into the enclosing [`CoordinatorVisibilityMap`]'s
    /// shared `dirty_ranges`; any block in `scanned` absent from `dirty_ranges` is all-visible.
    TableVm { scanned: Range<BlockNumber> },
    /// VM shortcuts could not be applied for this segment; every block must be checked via RPC.
    CheckAll,
}

fn dirty_ranges_contain(dirty_ranges: &[(BlockNumber, BlockNumber)], blockno: BlockNumber) -> bool {
    let idx = dirty_ranges.partition_point(|&(_, end)| end <= blockno);
    idx < dirty_ranges.len() && dirty_ranges[idx].0 <= blockno
}

fn clip_dirty_ranges(
    dirty_ranges: &[(BlockNumber, BlockNumber)],
    range: Range<BlockNumber>,
) -> Vec<Range<BlockNumber>> {
    if range.is_empty() || dirty_ranges.is_empty() {
        return Vec::new();
    }
    let first = dirty_ranges.partition_point(|&(_, end)| end <= range.start);
    let mut out = Vec::new();
    for &(start, end) in &dirty_ranges[first..] {
        if start >= range.end {
            break;
        }
        let clipped_start = start.max(range.start);
        let clipped_end = end.min(range.end);
        if clipped_start < clipped_end {
            out.push(clipped_start..clipped_end);
        }
    }
    out
}

fn clip_dirty_range_slice(
    dirty_ranges: &[Range<BlockNumber>],
    range: Range<BlockNumber>,
) -> Vec<Range<BlockNumber>> {
    if range.is_empty() || dirty_ranges.is_empty() {
        return Vec::new();
    }
    let first = dirty_ranges.partition_point(|r| r.end <= range.start);
    let mut out = Vec::new();
    for r in &dirty_ranges[first..] {
        if r.start >= range.end {
            break;
        }
        let clipped_start = r.start.max(range.start);
        let clipped_end = r.end.min(range.end);
        if clipped_start < clipped_end {
            out.push(clipped_start..clipped_end);
        }
    }
    out
}

fn count_dirty_blocks_in_range(
    dirty_ranges: &[Range<BlockNumber>],
    range: Range<BlockNumber>,
) -> u64 {
    if range.is_empty() || dirty_ranges.is_empty() {
        return 0;
    }
    let first = dirty_ranges.partition_point(|r| r.end <= range.start);
    let mut count = 0u64;
    for r in &dirty_ranges[first..] {
        if r.start >= range.end {
            break;
        }
        let clipped_start = r.start.max(range.start);
        let clipped_end = r.end.min(range.end);
        if clipped_start < clipped_end {
            count += u64::from(clipped_end - clipped_start);
        }
    }
    count
}

fn normalize_dirty_ranges(
    mut ranges: Vec<(BlockNumber, BlockNumber)>,
) -> Vec<(BlockNumber, BlockNumber)> {
    ranges.retain(|&(s, e)| s < e);
    if ranges.len() <= 1 {
        return ranges;
    }
    ranges.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(BlockNumber, BlockNumber)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
        } else {
            merged.push((start, end));
        }
    }
    merged
}

mod compact_dirty_ranges {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use pgrx::pg_sys::BlockNumber;
    use serde::{Deserializer, Serializer, de};

    const TAG_DELTA_VARINT: u8 = 1;
    const TAG_BITSET: u8 = 2;
    /// Cap dense bitset allocation at 128M blocks (16 MiB raw) to reject corrupt wire payloads.
    const MAX_BITSET_BLOCKS: u64 = 128_000_000;

    fn push_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    fn varint_len(mut v: u64) -> usize {
        let mut n = 1;
        while v >= 0x80 {
            v >>= 7;
            n += 1;
        }
        n
    }

    fn read_varint(bytes: &[u8], pos: &mut usize) -> Result<u64, String> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let &b = bytes
                .get(*pos)
                .ok_or_else(|| "truncated varint in CoordinatorVisibilityMap".to_string())?;
            *pos += 1;
            if shift >= 64 || (shift == 63 && (b & 0x7f) > 1) {
                return Err("varint overflow in CoordinatorVisibilityMap".to_string());
            }
            out |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
            shift += 7;
        }
    }

    pub(super) fn encode(ranges: &[(BlockNumber, BlockNumber)]) -> Vec<u8> {
        if ranges.is_empty() {
            return Vec::new();
        }
        let mut delta = Vec::with_capacity(1 + ranges.len() * 3);
        delta.push(TAG_DELTA_VARINT);
        let mut prev_end: u32 = 0;
        for &(start, end) in ranges {
            debug_assert!(start >= prev_end && end > start);
            let gap = start - prev_end;
            let len = end - start;
            if len == 1 {
                push_varint(&mut delta, (u64::from(gap) << 1) | 1);
            } else {
                push_varint(&mut delta, u64::from(gap) << 1);
                push_varint(&mut delta, u64::from(len - 2));
            }
            prev_end = end;
        }

        let base = ranges[0].0;
        let max_end = ranges.last().unwrap().1;
        let bit_len = u64::from(max_end) - u64::from(base);
        if bit_len > 0 && bit_len <= MAX_BITSET_BLOCKS {
            let byte_len = (bit_len as usize).div_ceil(8);
            let bitset_total = 1 + varint_len(u64::from(base)) + varint_len(bit_len) + byte_len;
            if bitset_total < delta.len() {
                let mut bitset = Vec::with_capacity(bitset_total);
                bitset.push(TAG_BITSET);
                push_varint(&mut bitset, u64::from(base));
                push_varint(&mut bitset, bit_len);
                let header_len = bitset.len();
                bitset.resize(header_len + byte_len, 0);
                let bits = &mut bitset[header_len..];
                for &(start, end) in ranges {
                    let s = (start - base) as usize;
                    let e = (end - base) as usize;
                    for idx in s..e {
                        bits[idx / 8] |= 1u8 << (idx % 8);
                    }
                }
                return bitset;
            }
        }
        delta
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Vec<(BlockNumber, BlockNumber)>, String> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        let tag = bytes[0];
        let mut pos = 1usize;
        match tag {
            TAG_DELTA_VARINT => {
                let mut out = Vec::new();
                let mut prev_end: u64 = 0;
                while pos < bytes.len() {
                    let word = read_varint(bytes, &mut pos)?;
                    let is_single = (word & 1) != 0;
                    let gap = word >> 1;
                    let start = prev_end
                        .checked_add(gap)
                        .ok_or_else(|| "dirty range start overflow".to_string())?;
                    let len = if is_single {
                        1u64
                    } else {
                        read_varint(bytes, &mut pos)?
                            .checked_add(2)
                            .ok_or_else(|| "dirty range len overflow".to_string())?
                    };
                    let end = start
                        .checked_add(len)
                        .ok_or_else(|| "dirty range end overflow".to_string())?;
                    let start_u32 = BlockNumber::try_from(start)
                        .map_err(|_| "dirty range start out of BlockNumber range".to_string())?;
                    let end_u32 = BlockNumber::try_from(end)
                        .map_err(|_| "dirty range end out of BlockNumber range".to_string())?;
                    out.push((start_u32, end_u32));
                    prev_end = end;
                }
                Ok(out)
            }
            TAG_BITSET => {
                let base = read_varint(bytes, &mut pos)?;
                let bit_len = read_varint(bytes, &mut pos)?;
                if bit_len > MAX_BITSET_BLOCKS {
                    return Err(format!("dirty bitset too large: {bit_len} blocks"));
                }
                let base_u32 = BlockNumber::try_from(base)
                    .map_err(|_| "dirty bitset base out of BlockNumber range".to_string())?;
                let max_end = base
                    .checked_add(bit_len)
                    .and_then(|v| BlockNumber::try_from(v).ok())
                    .ok_or_else(|| "dirty bitset end overflow".to_string())?;
                let expected_bytes = (bit_len as usize).div_ceil(8);
                let data = &bytes[pos..];
                if data.len() != expected_bytes {
                    return Err(format!(
                        "dirty bitset length mismatch: expected {expected_bytes} bytes, got {}",
                        data.len()
                    ));
                }
                let mut out: Vec<(BlockNumber, BlockNumber)> = Vec::new();
                let mut run_start: Option<BlockNumber> = None;
                let total_bits = bit_len as usize;
                for (byte_idx, &byte) in data.iter().enumerate() {
                    let base_bit = byte_idx * 8;
                    let valid_bits = (total_bits - base_bit).min(8);
                    let mask = if valid_bits == 8 {
                        0xff
                    } else {
                        (1u8 << valid_bits) - 1
                    };
                    let masked = byte & mask;
                    if masked == 0 {
                        if let Some(s) = run_start.take() {
                            out.push((s, base_u32 + base_bit as BlockNumber));
                        }
                        continue;
                    }
                    if masked == 0xff && valid_bits == 8 {
                        if run_start.is_none() {
                            run_start = Some(base_u32 + base_bit as BlockNumber);
                        }
                        continue;
                    }
                    for bit in 0..valid_bits {
                        let is_set = (masked & (1u8 << bit)) != 0;
                        let blk = base_u32 + (base_bit + bit) as BlockNumber;
                        match (run_start, is_set) {
                            (None, true) => run_start = Some(blk),
                            (Some(s), false) => {
                                out.push((s, blk));
                                run_start = None;
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(s) = run_start {
                    out.push((s, max_end));
                }
                Ok(out)
            }
            other => Err(format!(
                "unsupported CoordinatorVisibilityMap dirty_ranges format tag {other}"
            )),
        }
    }

    pub fn serialize<S>(
        ranges: &[(BlockNumber, BlockNumber)],
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let encoded = encode(ranges);
        if serializer.is_human_readable() {
            let b64 = STANDARD.encode(&encoded);
            serializer.serialize_str(&b64)
        } else {
            serializer.serialize_bytes(&encoded)
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<(BlockNumber, BlockNumber)>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DirtyRangesVisitor;

        impl<'de> de::Visitor<'de> for DirtyRangesVisitor {
            type Value = Vec<(BlockNumber, BlockNumber)>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(
                    f,
                    "base64 string or raw bytes of compact dirty block ranges"
                )
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v.is_empty() {
                    return Ok(Vec::new());
                }
                let bytes = STANDARD
                    .decode(v)
                    .map_err(|e| E::custom(format!("invalid base64 dirty_ranges: {e}")))?;
                decode(&bytes).map_err(E::custom)
            }

            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                decode(v).map_err(E::custom)
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut bytes = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(b) = seq.next_element::<u8>()? {
                    bytes.push(b);
                }
                decode(&bytes).map_err(de::Error::custom)
            }
        }

        if deserializer.is_human_readable() {
            deserializer.deserialize_str(DirtyRangesVisitor)
        } else {
            deserializer.deserialize_bytes(DirtyRangesVisitor)
        }
    }
}

/// Result of capturing visibility metadata for a set of immutable segments in a single VM pass.
#[derive(Clone, Debug)]
pub struct CapturedTableVisibilityMap {
    pub coord_vm: CoordinatorVisibilityMap,
    /// Per-segment summary `(segment_ord, is_all_visible, dirty_fraction)`.
    pub segment_summaries: Vec<(SegmentOrdinal, bool, Option<f64>)>,
}

/// Compact coordinator-side VM summary shipped to remote workers alongside immutable segment
/// views. Stores the table's dirty heap-block intervals once (compactly delta-varint or bitset
/// encoded on the wire) alongside lightweight per-segment coverage metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CoordinatorVisibilityMap {
    pub nblocks: BlockNumber,
    /// Deduplicated, sorted, disjoint half-open `[start, end)` dirty heap-block intervals across
    /// all `TableVm`-covered segments of this relation.
    #[serde(with = "compact_dirty_ranges")]
    pub dirty_ranges: Vec<(BlockNumber, BlockNumber)>,
    pub segments: Vec<(SegmentId, SegmentVmCoverage)>,
}

impl CoordinatorVisibilityMap {
    /// Fold per-segment coordinator captures into a single deduplicated table-level visibility map.
    pub fn from_segments(
        nblocks: BlockNumber,
        seg_entries: Vec<(SegmentId, SegmentVisibilityMap)>,
    ) -> Self {
        let mut raw_dirty = Vec::new();
        let mut segments = Vec::with_capacity(seg_entries.len());
        for (seg_id, map) in seg_entries {
            let cov = match map {
                SegmentVisibilityMap::AllVisible => SegmentVmCoverage::AllVisible,
                SegmentVisibilityMap::CheckAll => SegmentVmCoverage::CheckAll,
                SegmentVisibilityMap::DirtyBlocks {
                    scanned_start,
                    scanned_end,
                    dirty_ranges,
                } => {
                    raw_dirty.extend(dirty_ranges);
                    SegmentVmCoverage::TableVm {
                        scanned: scanned_start..scanned_end,
                    }
                }
            };
            segments.push((seg_id, cov));
        }
        Self {
            nblocks,
            dirty_ranges: normalize_dirty_ranges(raw_dirty),
            segments,
        }
    }

    pub fn segment_coverage(&self, id: SegmentId) -> SegmentVmCoverage {
        self.segments
            .iter()
            .find_map(|(seg_id, cov)| (*seg_id == id).then(|| cov.clone()))
            .unwrap_or(SegmentVmCoverage::CheckAll)
    }

    pub fn is_segment_all_visible(&self, id: SegmentId) -> bool {
        matches!(self.segment_coverage(id), SegmentVmCoverage::AllVisible)
    }

    pub fn is_all_visible(&self) -> bool {
        !self.segments.is_empty()
            && self
                .segments
                .iter()
                .all(|(_, cov)| matches!(cov, SegmentVmCoverage::AllVisible))
    }

    /// True if `blockno` was proven all-visible in the coordinator's VM snapshot for `seg_id`.
    pub fn is_block_known_all_visible_in_segment(
        &self,
        seg_id: Option<SegmentId>,
        blockno: BlockNumber,
    ) -> bool {
        let cov = if let Some(id) = seg_id {
            self.segment_coverage(id)
        } else if self.segments.len() == 1 {
            self.segments[0].1.clone()
        } else {
            return false;
        };
        match cov {
            SegmentVmCoverage::AllVisible => true,
            SegmentVmCoverage::CheckAll => false,
            SegmentVmCoverage::TableVm { scanned } => {
                scanned.contains(&blockno) && !dirty_ranges_contain(&self.dirty_ranges, blockno)
            }
        }
    }

    /// Returns the dirty block ranges intersecting `range` for `id`, or `None` when VM pruning
    /// cannot be applied across `range`.
    pub fn dirty_ranges_intersecting_segment(
        &self,
        id: SegmentId,
        range: Range<BlockNumber>,
    ) -> Option<Vec<Range<BlockNumber>>> {
        match self.segment_coverage(id) {
            SegmentVmCoverage::AllVisible => Some(Vec::new()),
            SegmentVmCoverage::CheckAll => None,
            SegmentVmCoverage::TableVm { scanned } => {
                if range.start < scanned.start || range.end > scanned.end {
                    return None;
                }
                Some(clip_dirty_ranges(&self.dirty_ranges, range))
            }
        }
    }

    /// Returns a filtered copy retaining only segment entries present in `allowed`, clipping
    /// `dirty_ranges` to the union span of the retained `TableVm` segments.
    pub fn filter_segments(&self, allowed: &HashSet<SegmentId>) -> Self {
        let segments: Vec<(SegmentId, SegmentVmCoverage)> = self
            .segments
            .iter()
            .filter(|(id, _)| allowed.contains(id))
            .cloned()
            .collect();
        let mut union_start = BlockNumber::MAX;
        let mut union_end = 0u32;
        for (_, cov) in &segments {
            if let SegmentVmCoverage::TableVm { scanned } = cov
                && scanned.start < scanned.end
            {
                union_start = union_start.min(scanned.start);
                union_end = union_end.max(scanned.end);
            }
        }
        let dirty_ranges = if union_start < union_end {
            clip_dirty_ranges(&self.dirty_ranges, union_start..union_end)
                .into_iter()
                .map(|r| (r.start, r.end))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            nblocks: self.nblocks,
            dirty_ranges,
            segments,
        }
    }
}

/// Pack a boolean slice into a little-endian bitmap (`bits.len().div_ceil(8)` bytes).
pub fn pack_visibility_bitmap(bits: &[bool]) -> Vec<u8> {
    let mut out = vec![0u8; bits.len().div_ceil(8)];
    for (i, &visible) in bits.iter().enumerate() {
        if visible {
            out[i / 8] |= 1u8 << (i % 8);
        }
    }
    out
}

/// Unpack `count` booleans from a little-endian bitmap produced by [`pack_visibility_bitmap`].
pub fn unpack_visibility_bitmap(bytes: &[u8], count: usize) -> Result<Vec<bool>, String> {
    let needed = count.div_ceil(8);
    if bytes.len() < needed {
        return Err(format!(
            "visibility bitmap truncated: expected at least {needed} bytes for {count} ctids, got {}",
            bytes.len()
        ));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        out.push((bytes[i / 8] >> (i % 8)) & 1 != 0);
    }
    Ok(out)
}

/// Per-page MVCC visibility bitmap for all index-root line pointers (`1..=max_offset`) on a
/// single PostgreSQL heap block under a query's fixed MVCC snapshot.
///
/// Bit `i` (0-indexed) corresponds to `OffsetNumber` `i + 1`. Because HOT chains never cross heap
/// block boundaries and index CTIDs point only to root line pointers (`LP_NORMAL` / `LP_REDIRECT`),
/// caching visibility at page granularity amortizes a single `ReadBuffer` + `BUFFER_LOCK_SHARE`
/// across all matching tuples, segments, and remote workers touching that dirty block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageVisibilityBitmap {
    pub max_offset: u16,
    pub visible_bits: Arc<[u8]>,
}

impl PageVisibilityBitmap {
    /// Construct a validated [`PageVisibilityBitmap`] from raw little-endian bitmap bytes.
    pub fn from_bits(max_offset: u16, visible_bits: Vec<u8>) -> Result<Self, String> {
        let needed = usize::from(max_offset).div_ceil(8);
        if visible_bits.len() < needed {
            return Err(format!(
                "page visibility bitmap truncated: expected at least {needed} bytes for max_offset {max_offset}, got {}",
                visible_bits.len()
            ));
        }
        Ok(Self {
            max_offset,
            visible_bits: Arc::from(visible_bits),
        })
    }

    /// Returns `true` if `offnum` (1-indexed PostgreSQL `OffsetNumber`) is visible on this page.
    #[inline]
    pub fn is_offset_visible(&self, offnum: u16) -> bool {
        if offnum == 0 || offnum > self.max_offset {
            return false;
        }
        let idx = usize::from(offnum - 1);
        (self.visible_bits[idx / 8] >> (idx % 8)) & 1 != 0
    }
}

/// Execution counters accumulated by a remote [`VisibilityChecker`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoteVisibilityCounters {
    pub rpc_calls: usize,
    pub rpc_blocks: usize,
    pub rpc_ctids: usize,
    pub cache_hits: usize,
}

/// Pure-Rust transport callback used by [`VisibilityChecker::remote`] to resolve dirty-block
/// heap MVCC visibility on the coordinator without depending on gRPC crates in `index_read`.
pub trait RemoteHeapVisibilityCallback: Send + Sync + std::fmt::Debug {
    /// Checks MVCC visibility of all index-root line pointers on each heap page in `blocknos`
    /// of `heap_relid` against the coordinator's active snapshot, returning one
    /// [`PageVisibilityBitmap`] per input block in matching order.
    fn check_heap_pages_visibility(
        &self,
        heap_relid: u32,
        blocknos: &[BlockNumber],
    ) -> Result<Vec<PageVisibilityBitmap>, String>;
}

#[derive(Clone)]
struct RemoteVisibilityState {
    heap_relid: u32,
    coord_vm: CoordinatorVisibilityMap,
    callback: Arc<dyn RemoteHeapVisibilityCallback>,
    page_cache: Arc<RwLock<HashMap<BlockNumber, PageVisibilityBitmap>>>,
    counters: Arc<Mutex<RemoteVisibilityCounters>>,
    last_error: Arc<Mutex<Option<String>>>,
}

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
    blocks_requiring_checks: Option<u64>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct VisibilityStats {
    blocks_total: u64,
    segments: HashMap<SegmentId, SegmentVisibilityStats>,
}

impl VisibilityStats {
    pub fn merge(&mut self, other: Self) {
        self.blocks_total = self.blocks_total.max(other.blocks_total);
        self.segments.extend(other.segments);
    }

    pub fn record_segment(&mut self, segment: &SegmentReader, skipped: bool) {
        self.segments
            .entry(segment.segment_id())
            .and_modify(|stats| stats.skipped = skipped)
            .or_insert(SegmentVisibilityStats {
                skipped,
                blocks_requiring_checks: skipped.then_some(0),
            });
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

struct TableVmScanCache {
    scanned: Range<BlockNumber>,
    dirty_ranges: Arc<[Range<BlockNumber>]>,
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

    // we hold onto this b/c `scan` points to the relation this does.
    // `None` only in [`VisibilityChecker::disabled_no_heap`], where visibility checking is
    // disabled and no heap relation or buffer manager is opened.
    heaprel: Option<PgSearchRelation>,
    bman: Option<BufferManager>,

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
    raw_ctids_scratch: Vec<Option<u64>>,
    /// Cached table-level union VM scan reused across segments.
    table_vm_scan: Option<TableVmScanCache>,
    dirty_blocks: HashMap<SegmentId, Arc<[Range<BlockNumber>]>>,
    scanned_visibility: ScannedVisibilityProgress,
    /// Caches whether each segment has been proven all-visible under this checker's snapshot.
    segment_visibility: HashMap<SegmentOrdinal, bool>,
    segment_checks: HashMap<SegmentOrdinal, Option<Arc<[Range<DocId>]>>>,
    visibility_stats: Option<Arc<Mutex<VisibilityStats>>>,
    topk_retry_state: Option<TopKRetryState>,
    /// Present on remote TCP workers checking dirty immutable segments via coordinator VM maps
    /// and batched/cached heap MVCC RPCs (`VisibilityChecker::remote`).
    remote_state: Option<RemoteVisibilityState>,
}

// TODO: Use of clone results in new metrics in the clone. Should put them in `Rc<RefCell<usize>>`.
impl Clone for VisibilityChecker {
    fn clone(&self) -> Self {
        let mut checker = match (&self.heaprel, &self.remote_state) {
            (Some(heaprel), _) => Self::for_scan(heaprel, self.snapshot, self.rel_read_only),
            (None, Some(remote)) => Self::remote_from_state(remote.clone()),
            (None, None) => Self::disabled_no_heap(),
        };
        checker.check_visibility = self.check_visibility;
        checker.ffhelper = self.ffhelper.clone();
        checker.visibility_stats = self.visibility_stats.clone();
        checker.topk_retry_state = self.topk_retry_state.clone();
        checker
    }
}

struct VisibilityCheckerCleanupOnMainThread {
    vmbuff: pg_sys::Buffer,
    scan: usize,
    owner: crate::postgres::resowner::ResourceOwnerStamp,
    _heaprel: Option<PgSearchRelation>,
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
        if vmbuff == pg_sys::InvalidBuffer as pg_sys::Buffer && scan == 0 && self.heaprel.is_none()
        {
            return;
        }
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

    /// Construct a disabled [`VisibilityChecker`] without opening a heap relation or buffer
    /// manager. Used on remote workers for segments proven all-visible on the coordinator (or
    /// `visibility => 'raw'` scans), where no local heap access is permitted or needed.
    pub fn disabled_no_heap() -> Self {
        Self {
            scan: std::ptr::null_mut(),
            rel_read_only: true,
            snapshot: std::ptr::null_mut(),
            tid: pg_sys::ItemPointerData::default(),
            owner: crate::postgres::resowner::ResourceOwnerStamp::current(),
            heaprel: None,
            bman: None,
            vm_block_no: None,
            vmbuff: pg_sys::InvalidBuffer as pg_sys::Buffer,
            blockvis: (pg_sys::InvalidBlockNumber, false),
            nblocks: 0,
            cached_heap_block: pg_sys::InvalidBlockNumber,
            cached_heap_pin: None,
            prefetch_distance: 0,
            heap_tuple_check_count: 0,
            invisible_tuple_count: 0,
            check_visibility: false,
            ffhelper: None,
            raw_ctids_scratch: Vec::new(),
            table_vm_scan: None,
            dirty_blocks: HashMap::default(),
            scanned_visibility: ScannedVisibilityProgress::default(),
            segment_visibility: HashMap::default(),
            segment_checks: HashMap::default(),
            visibility_stats: None,
            topk_retry_state: None,
            remote_state: None,
        }
    }

    /// Construct a remote [`VisibilityChecker`] backed by a coordinator-captured
    /// [`CoordinatorVisibilityMap`] (for VM-only block/doc-range pruning) and a batched/cached
    /// [`RemoteHeapVisibilityCallback`] for dirty blocks. Opens no local heap relation or buffer
    /// manager.
    pub fn remote(
        heap_relid: u32,
        coord_vm: CoordinatorVisibilityMap,
        callback: Arc<dyn RemoteHeapVisibilityCallback>,
    ) -> Self {
        Self::remote_from_state(RemoteVisibilityState {
            heap_relid,
            coord_vm,
            callback,
            page_cache: Arc::new(RwLock::new(HashMap::default())),
            counters: Arc::new(Mutex::new(RemoteVisibilityCounters::default())),
            last_error: Arc::new(Mutex::new(None)),
        })
    }

    fn remote_from_state(remote: RemoteVisibilityState) -> Self {
        let nblocks = remote.coord_vm.nblocks;
        Self {
            scan: std::ptr::null_mut(),
            rel_read_only: true,
            snapshot: std::ptr::null_mut(),
            tid: pg_sys::ItemPointerData::default(),
            owner: crate::postgres::resowner::ResourceOwnerStamp::current(),
            heaprel: None,
            bman: None,
            vm_block_no: None,
            vmbuff: pg_sys::InvalidBuffer as pg_sys::Buffer,
            blockvis: (pg_sys::InvalidBlockNumber, false),
            nblocks,
            cached_heap_block: pg_sys::InvalidBlockNumber,
            cached_heap_pin: None,
            prefetch_distance: 0,
            heap_tuple_check_count: 0,
            invisible_tuple_count: 0,
            check_visibility: true,
            ffhelper: None,
            raw_ctids_scratch: Vec::new(),
            table_vm_scan: None,
            dirty_blocks: HashMap::default(),
            scanned_visibility: ScannedVisibilityProgress::default(),
            segment_visibility: HashMap::default(),
            segment_checks: HashMap::default(),
            visibility_stats: None,
            topk_retry_state: None,
            remote_state: Some(remote),
        }
    }

    pub fn nblocks(&self) -> BlockNumber {
        self.nblocks
    }

    /// True when this checker runs on a remote worker against a coordinator VM that has at least
    /// one non-all-visible segment (so dirty CTIDs may trigger `CoordinatorVisibilityService`
    /// RPCs). Used by `build_standard_stream` to batch dirty eager scans more aggressively.
    pub fn is_remote_with_dirty_blocks(&self) -> bool {
        self.remote_state
            .as_ref()
            .is_some_and(|r| !r.coord_vm.is_all_visible())
    }

    /// Snapshot of remote visibility RPC/cache counters (all zeroes for local checkers).
    pub fn remote_visibility_counters(&self) -> RemoteVisibilityCounters {
        self.remote_state
            .as_ref()
            .map(|r| *r.counters.lock())
            .unwrap_or_default()
    }

    /// Takes the first fatal RPC/cancellation error observed by a remote checker, if any.
    pub fn take_remote_error(&self) -> Option<String> {
        self.remote_state
            .as_ref()
            .and_then(|r| r.last_error.lock().take())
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
                heaprel: Some(Clone::clone(heaprel)),
                bman: Some(BufferManager::new(heaprel)),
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
                raw_ctids_scratch: Vec::new(),
                table_vm_scan: None,
                dirty_blocks: HashMap::default(),
                scanned_visibility: ScannedVisibilityProgress::default(),
                segment_visibility: HashMap::default(),
                segment_checks: HashMap::default(),
                visibility_stats: None,
                topk_retry_state: None,
                remote_state: None,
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
        self.segment_checks.clear();
        self.dirty_blocks.clear();
        self.scanned_visibility = ScannedVisibilityProgress::default();
        self.segment_visibility.clear();
        self.ffhelper = Some(ffhelper);
        self
    }

    pub fn set_ffhelper(&mut self, ffhelper: Arc<FFHelper>) {
        self.segment_checks.clear();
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
                self.heaprel
                    .as_ref()
                    .expect("fetch_tuple_direct requires a local heap relation")
                    .as_ptr(),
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
        let heaprel_ptr = self
            .heaprel
            .as_ref()
            .expect("is_block_all_visible requires a local heap relation")
            .as_ptr();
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
                util::visibilitymap_get_status(heaprel_ptr, blockno, &mut self.vmbuff)
            } else {
                // Slow path: either we have no pinned VM page yet, or `blockno` crossed a
                // VM-page boundary. The C function may release the old buffer and call
                // `vm_readbuf` (which can `ereport`), so we MUST go through the guarded
                // wrapper. This also (re)pins `vmbuff` to the correct mapBlock so the
                // fast path can be taken on subsequent calls.
                pg_sys::visibilitymap_get_status(heaprel_ptr, blockno, &mut self.vmbuff)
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
    /// The proof requires an MVCC snapshot, an immutable segment with non-zero documents, and either:
    /// 1. An empty set of missing ranges from heap-block presence maps, or
    /// 2. Heap block bounds confirmed all-visible in Postgres's visibility map.
    ///
    /// Results are cached per segment in `self.segment_visibility`.
    pub fn is_segment_all_visible(&mut self, segment_ord: SegmentOrdinal) -> tantivy::Result<bool> {
        if !self.check_visibility && self.heaprel.is_none() {
            return Ok(true);
        }
        if let Some(&visible) = self.segment_visibility.get(&segment_ord) {
            return Ok(visible);
        }
        let Some(ffhelper) = self.ffhelper.clone() else {
            return Ok(false);
        };
        let Some(segment) = ffhelper.immutable_segment_reader(segment_ord) else {
            return Ok(false);
        };
        if let Some(remote) = &self.remote_state {
            let visible = !self.check_visibility
                || remote.coord_vm.is_segment_all_visible(segment.segment_id());
            if visible {
                self.segment_checks
                    .entry(segment_ord)
                    .or_insert_with(|| Some(Arc::from([])));
            }
            self.segment_visibility.insert(segment_ord, visible);
            return Ok(visible);
        }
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

    /// Captures a deduplicated [`CoordinatorVisibilityMap`] and per-segment dirty fractions for
    /// all `immutable_segment_ords` in a single pass over Postgres's visibility map across their
    /// union heap-block span.
    pub fn capture_table_visibility_map(
        &mut self,
        immutable_segment_ords: &[SegmentOrdinal],
    ) -> tantivy::Result<CapturedTableVisibilityMap> {
        let Some(ffhelper) = self.ffhelper.clone() else {
            return Ok(CapturedTableVisibilityMap {
                coord_vm: CoordinatorVisibilityMap {
                    nblocks: self.nblocks,
                    dirty_ranges: Vec::new(),
                    segments: Vec::new(),
                },
                segment_summaries: immutable_segment_ords
                    .iter()
                    .map(|&ord| {
                        (
                            ord,
                            !self.check_visibility,
                            (!self.check_visibility).then_some(0.0),
                        )
                    })
                    .collect(),
            });
        };

        let vm_shortcuts_ok = self.check_visibility
            && enable_visibility_map_shortcuts()
            && !self.snapshot.is_null()
            && unsafe { (*self.snapshot).snapshot_type == pg_sys::SnapshotType::SNAPSHOT_MVCC };

        enum SegPrep {
            AllVisible {
                ord: SegmentOrdinal,
                id: SegmentId,
            },
            CheckAll {
                ord: SegmentOrdinal,
                id: SegmentId,
            },
            NeedsVm {
                ord: SegmentOrdinal,
                id: SegmentId,
                range: Range<BlockNumber>,
            },
        }

        let mut preps = Vec::with_capacity(immutable_segment_ords.len());
        let mut union_start = BlockNumber::MAX;
        let mut union_end = 0u32;

        for &seg_ord in immutable_segment_ords {
            let Some(segment) = ffhelper.immutable_segment_reader(seg_ord) else {
                continue;
            };
            let seg_id = segment.segment_id();
            if !self.check_visibility || segment.num_docs() == 0 {
                preps.push(SegPrep::AllVisible {
                    ord: seg_ord,
                    id: seg_id,
                });
                continue;
            }
            if !vm_shortcuts_ok {
                preps.push(SegPrep::CheckAll {
                    ord: seg_ord,
                    id: seg_id,
                });
                continue;
            }
            let Some(blocks) =
                SearchIndexReader::block_bounds(segment).map_err(io::Error::other)?
            else {
                preps.push(SegPrep::CheckAll {
                    ord: seg_ord,
                    id: seg_id,
                });
                continue;
            };
            let (first, last) = (*blocks.start(), *blocks.end());
            if first > last || last == pg_sys::InvalidBlockNumber {
                preps.push(SegPrep::CheckAll {
                    ord: seg_ord,
                    id: seg_id,
                });
                continue;
            }
            let end = last + 1;
            let span = u64::from(end) - u64::from(first);
            if span >= BLOCKS_PER_DOC_FOR_LAZY_VISIBILITY * u64::from(segment.num_docs()) {
                preps.push(SegPrep::CheckAll {
                    ord: seg_ord,
                    id: seg_id,
                });
                continue;
            }
            union_start = union_start.min(first);
            union_end = union_end.max(end);
            preps.push(SegPrep::NeedsVm {
                ord: seg_ord,
                id: seg_id,
                range: first..end,
            });
        }

        let table_dirty: Arc<[Range<BlockNumber>]> = if union_start < union_end {
            let union_range = union_start..union_end;
            let cached = self
                .table_vm_scan
                .as_ref()
                .filter(|c| {
                    union_range.start >= c.scanned.start && union_range.end <= c.scanned.end
                })
                .map(|c| Arc::clone(&c.dirty_ranges));
            if let Some(dirty) = cached {
                dirty
            } else {
                let (ranges, dirty_count) = self.scan_vm_range(union_range.clone());
                let span = u64::from(union_range.end).saturating_sub(u64::from(union_range.start));
                self.record_vm_scan_progress(dirty_count, span);
                let arc: Arc<[Range<BlockNumber>]> = ranges.into();
                self.table_vm_scan = Some(TableVmScanCache {
                    scanned: union_range,
                    dirty_ranges: Arc::clone(&arc),
                });
                arc
            }
        } else {
            Arc::from([])
        };

        let mut segments = Vec::with_capacity(preps.len());
        let mut segment_summaries = Vec::with_capacity(preps.len());
        let mut dirty_union_start = BlockNumber::MAX;
        let mut dirty_union_end = 0u32;

        for prep in preps {
            match prep {
                SegPrep::AllVisible { ord, id } => {
                    segments.push((id, SegmentVmCoverage::AllVisible));
                    segment_summaries.push((ord, true, Some(0.0)));
                }
                SegPrep::CheckAll { ord, id } => {
                    segments.push((id, SegmentVmCoverage::CheckAll));
                    segment_summaries.push((ord, false, None));
                }
                SegPrep::NeedsVm { ord, id, range } => {
                    let dirty_count = count_dirty_blocks_in_range(&table_dirty, range.clone());
                    if let Some(stats) = &self.visibility_stats {
                        stats
                            .lock()
                            .segments
                            .entry(id)
                            .or_default()
                            .blocks_requiring_checks = Some(dirty_count);
                    }
                    if dirty_count == 0 {
                        self.segment_visibility.insert(ord, true);
                        self.segment_checks
                            .entry(ord)
                            .or_insert_with(|| Some(Arc::from([])));
                        segments.push((id, SegmentVmCoverage::AllVisible));
                        segment_summaries.push((ord, true, Some(0.0)));
                    } else {
                        let span = u64::from(range.end).saturating_sub(u64::from(range.start));
                        let dirty_fraction =
                            (dirty_count as f64 / span.max(1) as f64).clamp(0.0, 1.0);
                        dirty_union_start = dirty_union_start.min(range.start);
                        dirty_union_end = dirty_union_end.max(range.end);
                        segments.push((id, SegmentVmCoverage::TableVm { scanned: range }));
                        segment_summaries.push((ord, false, Some(dirty_fraction)));
                    }
                }
            }
        }

        let dirty_ranges = if dirty_union_start < dirty_union_end {
            clip_dirty_range_slice(&table_dirty, dirty_union_start..dirty_union_end)
                .into_iter()
                .map(|r| (r.start, r.end))
                .collect()
        } else {
            Vec::new()
        };

        Ok(CapturedTableVisibilityMap {
            coord_vm: CoordinatorVisibilityMap {
                nblocks: self.nblocks,
                dirty_ranges,
                segments,
            },
            segment_summaries,
        })
    }

    /// Coordinator-side batch helper for `CoordinatorVisibilityService::CheckHeapPageVisibility`.
    /// Pins and share-locks each unique valid heap page in `blocknos` once (with OS prefetching)
    /// and evaluates MVCC visibility for every index-root line pointer (`LP_NORMAL` / `LP_REDIRECT`)
    /// on the page. Returns one [`PageVisibilityBitmap`] per input block in matching order.
    pub fn check_heap_pages_visibility(
        &mut self,
        blocknos: &[BlockNumber],
    ) -> Vec<PageVisibilityBitmap> {
        if blocknos.is_empty() {
            return Vec::new();
        }
        let mut results = vec![PageVisibilityBitmap::default(); blocknos.len()];
        let mut sorted_indices: Vec<(usize, BlockNumber)> = blocknos
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, blk)| blk < self.nblocks)
            .collect();
        if sorted_indices.is_empty() {
            return results;
        }
        sorted_indices.sort_unstable_by_key(|&(_, blk)| blk);

        let mut unique_blocks: Vec<BlockNumber> = Vec::with_capacity(sorted_indices.len());
        for &(_, blk) in &sorted_indices {
            if unique_blocks.last() != Some(&blk) {
                unique_blocks.push(blk);
            }
        }

        let heaprel_ref = self
            .heaprel
            .as_ref()
            .expect("check_heap_pages_visibility requires a local heap relation");
        let heaprel = heaprel_ref.as_ptr();
        let forknum = heaprel_ref.fork_number();
        let distance = self.prefetch_distance;
        let mut prefetched = 0usize;
        let mut prefetch_ahead_of = |reading: usize| {
            let end = unique_blocks.len().min(reading + 1 + distance);
            while prefetched < end {
                let first = unique_blocks[prefetched];
                let mut next = prefetched + 1;
                while let Some(&block) = unique_blocks.get(next)
                    && block <= unique_blocks[next - 1].saturating_add(PREFETCH_MAX_GAP)
                    && block < first.saturating_add(PREFETCH_MAX_BLOCKS)
                {
                    next += 1;
                }
                if prefetched > reading {
                    unsafe { prefetch_range(heaprel, forknum, &unique_blocks[prefetched..next]) };
                }
                prefetched = next;
            }
        };

        let mut cursor = 0usize;
        for (read_idx, &blockno) in unique_blocks.iter().enumerate() {
            check_for_interrupts();
            prefetch_ahead_of(read_idx);

            let bitmap = {
                let buffer = self
                    .bman
                    .as_mut()
                    .expect("check_heap_pages_visibility requires a local buffer manager")
                    .get_buffer(blockno);
                let pg_buffer = *buffer;
                unsafe {
                    let page = pgrx::BufferGetPage!(pg_buffer).get();
                    let maxoff: u16 = pgrx::PageGetMaxOffsetNumber!(Pointer::from(page)).get_as();
                    let mut bits = vec![0u8; usize::from(maxoff).div_ceil(8)];
                    let mut heap_tuple_data: pg_sys::HeapTupleData = std::mem::zeroed();
                    for offno in 1..=maxoff {
                        let lp = pgrx::PageGetItemId!(Pointer::from(page), offno).get();
                        let flags = (*lp).lp_flags();
                        if flags != pg_sys::LP_NORMAL && flags != pg_sys::LP_REDIRECT {
                            continue;
                        }
                        if flags == pg_sys::LP_NORMAL && (*lp).lp_len() == 0 {
                            continue;
                        }
                        self.heap_tuple_check_count += 1;
                        utils::u64_to_item_pointer(
                            (u64::from(blockno) << 16) | u64::from(offno),
                            &mut self.tid,
                        );
                        let found = pg_sys::heap_hot_search_buffer(
                            &mut self.tid,
                            heaprel,
                            pg_buffer,
                            self.snapshot,
                            &mut heap_tuple_data,
                            std::ptr::null_mut(),
                            true,
                        );
                        if found {
                            let idx = usize::from(offno - 1);
                            bits[idx / 8] |= 1u8 << (idx % 8);
                        }
                    }
                    PageVisibilityBitmap {
                        max_offset: maxoff,
                        visible_bits: Arc::from(bits),
                    }
                }
            };

            while cursor < sorted_indices.len() && sorted_indices[cursor].1 == blockno {
                results[sorted_indices[cursor].0] = bitmap.clone();
                cursor += 1;
            }
        }
        results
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
        if let Some(cache) = &self.table_vm_scan
            && blocks.start >= cache.scanned.start
            && blocks.end <= cache.scanned.end
        {
            let clipped = clip_dirty_range_slice(&cache.dirty_ranges, blocks);
            if let Some(stats) = &self.visibility_stats {
                let dirty_count: u64 = clipped
                    .iter()
                    .map(|r| u64::from(r.end).saturating_sub(u64::from(r.start)))
                    .sum();
                stats
                    .lock()
                    .segments
                    .entry(segment_id)
                    .or_default()
                    .blocks_requiring_checks = Some(dirty_count);
            }
            let ranges: Arc<[Range<BlockNumber>]> = clipped.into();
            self.dirty_blocks.insert(segment_id, ranges.clone());
            return Some(ranges);
        }
        Some(self.scan_dirty_blocks(segment_id, blocks))
    }

    fn scan_vm_range(&mut self, blocks: Range<BlockNumber>) -> (Vec<Range<BlockNumber>>, u64) {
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
        (ranges, dirty_count)
    }

    fn record_vm_scan_progress(&mut self, dirty_count: u64, span: u64) {
        self.scanned_visibility
            .record(DirtyBlockCount(dirty_count), BlockSpan(span));
        let num_segments = self.ffhelper.as_ref().map_or(1, |ff| ff.num_segments());
        if self.scanned_visibility.is_stale(
            self.nblocks,
            num_segments,
            crate::gucs::visibility_map_warning_threshold(),
        ) && let Some(heaprel) = &self.heaprel
        {
            crate::postgres::planner_warnings::warn_stale_visibility_map(heaprel.name());
        }
    }

    fn scan_dirty_blocks(
        &mut self,
        segment_id: SegmentId,
        blocks: Range<BlockNumber>,
    ) -> Arc<[Range<BlockNumber>]> {
        let (ranges, dirty_count) = self.scan_vm_range(blocks.clone());
        if let Some(stats) = &self.visibility_stats {
            stats
                .lock()
                .segments
                .entry(segment_id)
                .or_default()
                .blocks_requiring_checks = Some(dirty_count);
        }
        let span = u64::from(blocks.end).saturating_sub(u64::from(blocks.start));
        self.record_vm_scan_progress(dirty_count, span);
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
        if !enable_visibility_map_shortcuts() && self.remote_state.is_none() {
            return None;
        }
        if !self.segment_checks.contains_key(&segment_ord) {
            // Map dirty VM pages to document ranges once per snapshot.
            let ranges = (|| -> anyhow::Result<Option<Vec<Range<DocId>>>> {
                let Some(ffhelper) = self.ffhelper.clone() else {
                    return Ok(None);
                };
                let Some(segment) = ffhelper.immutable_segment_reader(segment_ord) else {
                    return Ok(None);
                };
                let descending = ffhelper
                    .sort_order()
                    .is_some_and(|sort| sort.order == Order::Desc);
                let block_ranges: Arc<[Range<BlockNumber>]> = if let Some(remote) =
                    &self.remote_state
                {
                    if remote.coord_vm.is_segment_all_visible(segment.segment_id()) {
                        return Ok(Some(Vec::new()));
                    }
                    let Some(map) = BlockToDocIdMap::open(segment)? else {
                        return Ok(None);
                    };
                    let Some(intersected) = remote
                        .coord_vm
                        .dirty_ranges_intersecting_segment(segment.segment_id(), map.block_range())
                    else {
                        return Ok(None);
                    };
                    drop(map);
                    Arc::from(intersected)
                } else {
                    if self.snapshot.is_null()
                        || unsafe {
                            (*self.snapshot).snapshot_type != pg_sys::SnapshotType::SNAPSHOT_MVCC
                        }
                    {
                        return Ok(None);
                    }
                    let Some(map) = BlockToDocIdMap::open(segment)? else {
                        return Ok(None);
                    };
                    // Reuse the VM scan from the segment proof, or scan once on first use.
                    let Some(block_ranges) =
                        self.dirty_blocks_for_segment(segment, map.block_range())
                    else {
                        return Ok(None);
                    };
                    block_ranges
                };
                let Some(mut map) = BlockToDocIdMap::open(segment)? else {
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
        let Some(ranges) = self.doc_id_ranges_needing_visibility_checks(segment_ord) else {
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
        if self.remote_state.is_some() {
            let seg_id = self
                .ffhelper
                .as_ref()
                .and_then(|ff| ff.immutable_segment_reader(segment_ord))
                .map(|s| s.segment_id());
            let mut result = [None];
            return self.check_raw_ctids_for_segment(seg_id, &[Some(ctid)], &mut result, false);
        }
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
        let seg_id = ffhelper
            .immutable_segment_reader(segment_ord)
            .map(|s| s.segment_id());
        let mut raw_ctids = std::mem::take(&mut self.raw_ctids_scratch);
        raw_ctids.clear();
        raw_ctids.resize(docs.len(), None);
        ffhelper.ctid(segment_ord).as_u64s(&docs, &mut raw_ctids);
        results.clear();
        results.resize(docs.len(), None);
        let all_visible = self.check_raw_ctids_for_segment(seg_id, &raw_ctids, results, false);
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

        if !self.check_visibility {
            for (i, &doc_id) in doc_ids.iter().enumerate() {
                results[i] = Some(DeferredCtid::from_doc_address(segment_ord, doc_id).as_u64());
            }
            return VisibilityCtids::All(results.as_slice());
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

        let ranges = self.doc_id_ranges_needing_visibility_checks(segment_ord);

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

        let seg_id = ffhelper
            .immutable_segment_reader(segment_ord)
            .map(|s| s.segment_id());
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
            self.check_raw_ctids_for_segment(seg_id, &dirty_ctids, &mut checked, false);
            for (pos, ctid) in spans.iter().flat_map(|span| span.clone()).zip(checked) {
                results[pos] = ctid;
            }
            results.iter().all(|r| r.is_some())
        } else {
            self.check_raw_ctids_for_segment(seg_id, &raw_ctids, results, resolve_hot)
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

    fn check_raw_ctids_for_segment(
        &mut self,
        segment_id: Option<SegmentId>,
        ctids: &[Option<u64>],
        results: &mut [Option<u64>],
        resolve_hot: bool,
    ) -> bool {
        if self.remote_state.is_some() {
            return self.check_raw_ctids_remote(segment_id, ctids, results, resolve_hot);
        }
        self.check_raw_ctids_impl(ctids, results, resolve_hot)
    }

    fn check_raw_ctids_remote(
        &mut self,
        segment_id: Option<SegmentId>,
        ctids: &[Option<u64>],
        results: &mut [Option<u64>],
        resolve_hot: bool,
    ) -> bool {
        assert!(
            !resolve_hot,
            "remote VisibilityChecker does not support resolve_hot"
        );
        if ctids.is_empty() {
            return true;
        }
        assert_eq!(ctids.len(), results.len());
        if !self.check_visibility {
            results.copy_from_slice(ctids);
            return results.iter().all(|r| r.is_some());
        }
        let remote = self
            .remote_state
            .as_ref()
            .expect("remote_state checked by caller")
            .clone();
        if remote.last_error.lock().is_some() {
            results.fill(None);
            return false;
        }

        let mut all_visible = true;
        let mut pending: Vec<(usize, u64)> = Vec::new();
        let mut unique_missing_blocks: Vec<BlockNumber> = Vec::new();
        let mut seen_missing_blocks: HashSet<BlockNumber> = HashSet::default();
        let mut cache_hits = 0usize;

        {
            let page_cache = remote.page_cache.read();
            for (i, maybe_ctid) in ctids.iter().enumerate() {
                let ctid = maybe_ctid.expect("doc in search index must have a ctid");
                let blockno = (ctid >> 16) as BlockNumber;
                let offnum = (ctid & 0xffff) as u16;
                if blockno >= self.nblocks {
                    self.invisible_tuple_count += 1;
                    results[i] = None;
                    all_visible = false;
                    continue;
                }
                if remote
                    .coord_vm
                    .is_block_known_all_visible_in_segment(segment_id, blockno)
                {
                    results[i] = Some(ctid);
                    continue;
                }
                if let Some(page) = page_cache.get(&blockno) {
                    cache_hits += 1;
                    if page.is_offset_visible(offnum) {
                        results[i] = Some(ctid);
                    } else {
                        self.invisible_tuple_count += 1;
                        results[i] = None;
                        all_visible = false;
                    }
                    continue;
                }
                pending.push((i, ctid));
                if seen_missing_blocks.insert(blockno) {
                    unique_missing_blocks.push(blockno);
                }
            }
        }

        if cache_hits > 0 {
            remote.counters.lock().cache_hits += cache_hits;
        }

        if !unique_missing_blocks.is_empty() {
            unique_missing_blocks.sort_unstable();
            for chunk in unique_missing_blocks.chunks(REMOTE_VISIBILITY_RPC_BATCH_SIZE) {
                match remote
                    .callback
                    .check_heap_pages_visibility(remote.heap_relid, chunk)
                {
                    Ok(pages) => {
                        if pages.len() != chunk.len() {
                            *remote.last_error.lock() = Some(format!(
                                "remote visibility callback returned {} pages for {} blocks",
                                pages.len(),
                                chunk.len()
                            ));
                            results.fill(None);
                            return false;
                        }
                        {
                            let mut counters = remote.counters.lock();
                            counters.rpc_calls += 1;
                            counters.rpc_blocks += chunk.len();
                        }
                        let mut page_cache = remote.page_cache.write();
                        for (&blockno, page) in chunk.iter().zip(pages) {
                            page_cache.insert(blockno, page);
                        }
                    }
                    Err(err) => {
                        let mut last_err = remote.last_error.lock();
                        if last_err.is_none() {
                            *last_err = Some(err);
                        }
                        results.fill(None);
                        return false;
                    }
                }
            }

            self.heap_tuple_check_count += pending.len();
            remote.counters.lock().rpc_ctids += pending.len();
            let page_cache = remote.page_cache.read();
            for (i, ctid) in pending {
                let blockno = (ctid >> 16) as BlockNumber;
                let offnum = (ctid & 0xffff) as u16;
                if page_cache
                    .get(&blockno)
                    .is_some_and(|page| page.is_offset_visible(offnum))
                {
                    results[i] = Some(ctid);
                } else {
                    self.invisible_tuple_count += 1;
                    results[i] = None;
                    all_visible = false;
                }
            }
        }

        debug_assert_eq!(all_visible, results.iter().all(|r| r.is_some()));
        all_visible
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
        let heaprel_ref = self
            .heaprel
            .as_ref()
            .expect("check_raw_ctids_impl requires a local heap relation");
        let heaprel = heaprel_ref.as_ptr();
        let forknum = heaprel_ref.fork_number();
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
                current_buffer = Some(
                    self.bman
                        .as_mut()
                        .expect("check_raw_ctids_impl requires a local buffer manager")
                        .get_buffer(blockno),
                );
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
                    self.cached_heap_pin = Some(
                        self.bman
                            .as_mut()
                            .expect("resolve_visible requires a local buffer manager")
                            .pinned_buffer(blockno),
                    );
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
                self.heaprel
                    .as_ref()
                    .expect("resolve_visible requires a local heap relation")
                    .as_ptr(),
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

    #[test]
    fn test_visibility_bitmap_pack_unpack_roundtrip() {
        for len in [0usize, 1, 7, 8, 9, 15, 16, 63, 64, 65, 1000] {
            let bits: Vec<bool> = (0..len).map(|i| (i * 7 + 3) % 5 < 2).collect();
            let packed = pack_visibility_bitmap(&bits);
            assert_eq!(packed.len(), len.div_ceil(8));
            let unpacked = unpack_visibility_bitmap(&packed, len).unwrap();
            assert_eq!(unpacked, bits);
        }
        assert!(unpack_visibility_bitmap(&[0u8; 1], 9).is_err());
    }

    #[test]
    fn test_segment_visibility_map_and_remote_checker_batching_caching_and_errors() {
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Debug)]
        struct MockRemoteCallback {
            fail: AtomicBool,
            calls: Mutex<Vec<(u32, Vec<BlockNumber>)>>,
        }

        impl RemoteHeapVisibilityCallback for MockRemoteCallback {
            fn check_heap_pages_visibility(
                &self,
                heap_relid: u32,
                blocknos: &[BlockNumber],
            ) -> Result<Vec<PageVisibilityBitmap>, String> {
                if self.fail.load(Ordering::Relaxed) {
                    return Err("query cancelled".into());
                }
                self.calls.lock().push((heap_relid, blocknos.to_vec()));
                // Odd offset numbers 1..=16 are visible, even offset numbers are invisible.
                let bits: Vec<bool> = (1..=16u16).map(|off| off % 2 == 1).collect();
                let packed = pack_visibility_bitmap(&bits);
                Ok(blocknos
                    .iter()
                    .map(|_| PageVisibilityBitmap::from_bits(16, packed.clone()).unwrap())
                    .collect())
            }
        }

        let seg_clean = SegmentId::from_bytes([1u8; 16]);
        let seg_dirty = SegmentId::from_bytes([2u8; 16]);
        let seg_missing = SegmentId::from_bytes([3u8; 16]);

        let dirty_map = SegmentVisibilityMap::DirtyBlocks {
            scanned_start: 10,
            scanned_end: 30,
            dirty_ranges: vec![(12, 15), (20, 22)],
        };
        let coord_vm = CoordinatorVisibilityMap::from_segments(
            25,
            vec![
                (seg_clean, SegmentVisibilityMap::AllVisible),
                (seg_dirty, dirty_map),
            ],
        );
        // Roundtrip through JSON (base64 compact encoding) and verify semantics.
        let json = serde_json::to_vec(&coord_vm).unwrap();
        let coord_vm: CoordinatorVisibilityMap = serde_json::from_slice(&json).unwrap();

        assert!(!coord_vm.is_all_visible());
        assert!(coord_vm.is_block_known_all_visible_in_segment(Some(seg_clean), 20));
        assert!(!coord_vm.is_block_known_all_visible_in_segment(Some(seg_missing), 20));
        assert!(coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 10));
        assert!(coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 11));
        assert!(!coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 12));
        assert!(!coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 14));
        assert!(coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 15));
        assert!(!coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 20));
        assert!(coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 22));
        assert!(!coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 9));
        assert!(!coord_vm.is_block_known_all_visible_in_segment(Some(seg_dirty), 30));
        assert_eq!(
            coord_vm.dirty_ranges_intersecting_segment(seg_dirty, 11..21),
            Some(vec![12..15, 20..21])
        );
        assert_eq!(
            coord_vm.dirty_ranges_intersecting_segment(seg_dirty, 5..21),
            None
        );

        let cb = Arc::new(MockRemoteCallback {
            fail: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
        });
        let mut checker = VisibilityChecker::remote(
            42,
            coord_vm,
            Arc::clone(&cb) as Arc<dyn RemoteHeapVisibilityCallback>,
        );

        let mk_ctid = |blk: u32, off: u16| (u64::from(blk) << 16) | u64::from(off);
        // Mix:
        // - block 25 >= nblocks -> invisible without RPC
        // - block 10 (clean in seg_dirty) -> visible without RPC
        // - block 12 off 1 (dirty, visible, duplicated twice) -> block 12 fetched once
        // - block 12 off 2 (dirty, invisible) -> resolved from same block 12 page bitmap
        // - block 20 off 3 (dirty, visible) -> block 20 fetched once
        let batch = vec![
            Some(mk_ctid(25, 1)),
            Some(mk_ctid(10, 2)),
            Some(mk_ctid(12, 1)),
            Some(mk_ctid(12, 2)),
            Some(mk_ctid(12, 1)),
            Some(mk_ctid(20, 3)),
        ];
        let mut results = vec![None; batch.len()];
        let all_vis =
            checker.check_raw_ctids_for_segment(Some(seg_dirty), &batch, &mut results, false);
        assert!(!all_vis);
        assert_eq!(
            results,
            vec![
                None,
                Some(mk_ctid(10, 2)),
                Some(mk_ctid(12, 1)),
                None,
                Some(mk_ctid(12, 1)),
                Some(mk_ctid(20, 3)),
            ]
        );
        assert_eq!(cb.calls.lock().len(), 1);
        assert_eq!(cb.calls.lock()[0], (42, vec![12, 20]));

        // Checking DIFFERENT offsets on already-cached blocks (12 off 5, 20 off 7) on a clone hits
        // the shared page cache with 0 new RPCs!
        let mut clone = checker.clone();
        let mut results2 = vec![None; 3];
        let all_vis2 = clone.check_raw_ctids_for_segment(
            Some(seg_dirty),
            &[
                Some(mk_ctid(12, 5)),
                Some(mk_ctid(20, 7)),
                Some(mk_ctid(12, 6)),
            ],
            &mut results2,
            false,
        );
        assert!(!all_vis2);
        assert_eq!(
            results2,
            vec![Some(mk_ctid(12, 5)), Some(mk_ctid(20, 7)), None]
        );
        assert_eq!(cb.calls.lock().len(), 1);
        let counters = checker.remote_visibility_counters();
        assert_eq!(counters.rpc_calls, 1);
        assert_eq!(counters.rpc_blocks, 2);
        assert_eq!(counters.rpc_ctids, 4);
        assert_eq!(counters.cache_hits, 3);

        // Batch with more distinct dirty blocks than REMOTE_VISIBILITY_RPC_BATCH_SIZE chunks cleanly.
        let big_coord_vm = CoordinatorVisibilityMap::from_segments(
            (REMOTE_VISIBILITY_RPC_BATCH_SIZE as u32) + 100,
            vec![(seg_dirty, SegmentVisibilityMap::CheckAll)],
        );
        let mut big_checker = VisibilityChecker::remote(
            42,
            big_coord_vm,
            Arc::clone(&cb) as Arc<dyn RemoteHeapVisibilityCallback>,
        );
        let big: Vec<Option<u64>> = (0..=(REMOTE_VISIBILITY_RPC_BATCH_SIZE as u32 + 5))
            .map(|blk| Some(mk_ctid(blk, 1)))
            .collect();
        let mut big_res = vec![None; big.len()];
        let _ = big_checker.check_raw_ctids_for_segment(Some(seg_dirty), &big, &mut big_res, false);
        assert_eq!(big_checker.remote_visibility_counters().rpc_calls, 2);

        // RPC error is latched and suppresses subsequent RPCs until taken.
        cb.fail.store(true, Ordering::Relaxed);
        let mut err_res = vec![None; 1];
        assert!(!checker.check_raw_ctids_for_segment(
            Some(seg_dirty),
            &[Some(mk_ctid(14, 1))],
            &mut err_res,
            false,
        ));
        assert_eq!(err_res, vec![None]);
        assert_eq!(
            checker.take_remote_error().as_deref(),
            Some("query cancelled")
        );
        assert!(checker.take_remote_error().is_none());
    }

    #[test]
    fn test_coordinator_visibility_map_compact_encoding_and_dedup() {
        // 1. Sparse 0.5% dirty blocks (1 per 200 blocks across 200,000 blocks) duplicated across
        // 32 overlapping segments must deduplicate into one table-level delta-varint payload.
        let sparse_dirty: Vec<(BlockNumber, BlockNumber)> =
            (0..200_000u32).step_by(200).map(|b| (b, b + 1)).collect();
        let segs: Vec<(SegmentId, SegmentVisibilityMap)> = (0..32u8)
            .map(|i| {
                (
                    SegmentId::from_bytes([i + 1; 16]),
                    SegmentVisibilityMap::DirtyBlocks {
                        scanned_start: 0,
                        scanned_end: 200_000,
                        dirty_ranges: sparse_dirty.clone(),
                    },
                )
            })
            .collect();
        let map = CoordinatorVisibilityMap::from_segments(200_000, segs);
        assert_eq!(map.dirty_ranges, sparse_dirty);

        let json = serde_json::to_vec(&map).unwrap();
        // 1,000 dirty blocks * ~2.67 B base64 + 32 tiny segment entries << 8 KiB (vs ~576 KiB before).
        assert!(
            json.len() < 8 * 1024,
            "sparse CoordinatorVisibilityMap JSON unexpectedly large: {} bytes",
            json.len()
        );
        let decoded: CoordinatorVisibilityMap = serde_json::from_slice(&json).unwrap();
        assert_eq!(decoded, map);

        let bin = postcard::to_allocvec(&map).unwrap();
        let decoded_bin: CoordinatorVisibilityMap = postcard::from_bytes(&bin).unwrap();
        assert_eq!(decoded_bin, map);

        // 2. Dense dirty blocks (every 2nd block dirty across 10,000 blocks) switches to bitset
        // encoding and roundtrips identically across JSON and postcard.
        let dense_dirty: Vec<(BlockNumber, BlockNumber)> =
            (1_000..11_000u32).step_by(2).map(|b| (b, b + 1)).collect();
        let dense_map = CoordinatorVisibilityMap::from_segments(
            12_000,
            vec![(
                SegmentId::from_bytes([99; 16]),
                SegmentVisibilityMap::DirtyBlocks {
                    scanned_start: 1_000,
                    scanned_end: 11_000,
                    dirty_ranges: dense_dirty.clone(),
                },
            )],
        );
        let dense_encoded = compact_dirty_ranges::encode(&dense_map.dirty_ranges);
        assert_eq!(dense_encoded[0], 2, "expected dense bitset format tag 2");
        let dense_json = serde_json::to_vec(&dense_map).unwrap();
        let dense_decoded: CoordinatorVisibilityMap = serde_json::from_slice(&dense_json).unwrap();
        assert_eq!(dense_decoded, dense_map);

        // 3. Multi-block ranges, empty ranges, and filter_segments clipping.
        let seg_a = SegmentId::from_bytes([10; 16]);
        let seg_b = SegmentId::from_bytes([11; 16]);
        let seg_c = SegmentId::from_bytes([12; 16]);
        let mixed = CoordinatorVisibilityMap::from_segments(
            1000,
            vec![
                (seg_a, SegmentVisibilityMap::AllVisible),
                (
                    seg_b,
                    SegmentVisibilityMap::DirtyBlocks {
                        scanned_start: 100,
                        scanned_end: 200,
                        dirty_ranges: vec![(110, 115), (150, 151)],
                    },
                ),
                (
                    seg_c,
                    SegmentVisibilityMap::DirtyBlocks {
                        scanned_start: 150,
                        scanned_end: 500,
                        dirty_ranges: vec![(150, 152), (400, 410)],
                    },
                ),
            ],
        );
        assert_eq!(mixed.dirty_ranges, vec![(110, 115), (150, 152), (400, 410)]);
        let only_a: HashSet<SegmentId> = [seg_a].into_iter().collect();
        let filtered_a = mixed.filter_segments(&only_a);
        assert!(filtered_a.is_all_visible());
        assert!(filtered_a.dirty_ranges.is_empty());

        let only_b: HashSet<SegmentId> = [seg_b].into_iter().collect();
        let filtered_b = mixed.filter_segments(&only_b);
        assert_eq!(filtered_b.dirty_ranges, vec![(110, 115), (150, 152)]);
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
