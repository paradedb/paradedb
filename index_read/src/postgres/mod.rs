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
#![allow(clippy::missing_safety_doc, rustdoc::private_intra_doc_links)]

pub use ::storage::postgres::*;

pub mod customscan;
pub mod heap;
pub mod parallel;
pub mod shared_threshold;

use std::alloc::Layout;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::gucs;
use crate::index::mvcc::{
    MutableChunkBounds, MutableSegmentVersion, SegmentView, SegmentViewDocs, SegmentViewEntry,
};
use crate::index::reader::vector::VectorRoutingResults;
use crate::postgres::condition_variable::ConditionVariable;
use crate::postgres::customscan::mpp::check_for_interrupts_or_cancel;
use crate::postgres::locks::Spinlock;
use crate::postgres::shared_threshold::ParallelScanThresholdState;
use crate::query::SearchQueryInput;
use crate::query::tid_bitmap_stream::SharedBitmapHandle;
use tantivy::vector::VectorSearchBudget;

use pgrx::{check_for_interrupts, pg_sys};
use tantivy::aggregation::intermediate_agg_result::IntermediateAggregationResults;
use tantivy::index::SegmentId;

#[repr(u16)] // b/c that's what [`pg_sys::StrategyNumber`] is
pub enum ScanStrategy {
    TextQuery = 1,
    SearchQueryInput = 2,
    // NB:  Any additions here **mut** update the `amroutine.amstrategies` down below in [`bm25_handler`]
}

impl TryFrom<pg_sys::StrategyNumber> for ScanStrategy {
    type Error = String;

    fn try_from(value: pg_sys::StrategyNumber) -> Result<Self, Self::Error> {
        if value == 1 {
            Ok(ScanStrategy::TextQuery)
        } else if value == 2 {
            Ok(ScanStrategy::SearchQueryInput)
        } else {
            Err(format!("`{value}` is an unknown `ScanStrategy` number"))
        }
    }
}

/// Outcome of looking up the usable `USING paradedb` search index on a relation.
#[derive(Debug)]
pub enum ParadeDbIndexLookup {
    Found {
        table: PgSearchRelation,
        index: PgSearchRelation,
    },
    /// The table has no valid `USING paradedb` search index.
    Missing,
    /// This backend runs on a hot standby, where ParadeDB Community serves no index.
    HotStandby,
    /// The index reached this server through replication before it was promoted.
    BlockedAfterPromotion(PgSearchRelation),
}

impl ParadeDbIndexLookup {
    /// Returns `(table, index)` when usable, or raises the error for this outcome (`missing`
    /// supplies the caller's message for [`ParadeDbIndexLookup::Missing`]).
    pub fn unwrap_or_report(
        self,
        missing: impl FnOnce() -> String,
    ) -> (PgSearchRelation, PgSearchRelation) {
        match self {
            Self::Found { table, index } => (table, index),
            Self::Missing => pgrx::error!("{}", missing()),
            Self::HotStandby => crate::postgres::utils::report_hot_standby(),
            Self::BlockedAfterPromotion(index) => index.report_blocked_after_promotion(),
        }
    }
}

/// Looks up the `USING paradedb` search index on `relid`, along with its heap relation.
/// [`PgSearchRelation::paradedb_index`] picks the index.
pub fn lookup_paradedb_index(relid: pg_sys::Oid) -> ParadeDbIndexLookup {
    if relid == pg_sys::Oid::INVALID {
        return ParadeDbIndexLookup::Missing;
    }
    if crate::postgres::utils::in_hot_standby() {
        return ParadeDbIndexLookup::HotStandby;
    }

    let table = PgSearchRelation::with_lock(relid, pg_sys::AccessShareLock as _);
    match table.paradedb_index() {
        Some(index) if index.blocked_after_promotion() => {
            ParadeDbIndexLookup::BlockedAfterPromotion(index)
        }
        Some(index) => ParadeDbIndexLookup::Found { table, index },
        None => ParadeDbIndexLookup::Missing,
    }
}

/// [`lookup_paradedb_index`] for callers that plan without the index when there is none.
pub fn rel_get_paradedb_index(
    relid: pg_sys::Oid,
) -> Option<(rel::PgSearchRelation, rel::PgSearchRelation)> {
    match lookup_paradedb_index(relid) {
        ParadeDbIndexLookup::Found { table, index } => Some((table, index)),
        _ => None,
    }
}

// 16 bytes for segment UUID
const SEGMENT_ID_SIZE: usize = 16;

const SEGMENT_CLAIM_UNCLAIMED: i32 = -2;

/// `all_docs_flags` value: `all_max_docs`/`all_deleted_docs` hold the mutable segment's bound.
const SEGMENT_FLAG_MUTABLE_WHOLE: u8 = 1;
const SEGMENT_FLAG_MUTABLE_CHUNK: u8 = 2;

/// The wire format of one [`SegmentViewDocs`] in the payload: a flag byte plus the two `u32`
/// count slots whose meaning the flag selects. `encode_docs` and `decode_docs` are the only
/// readers of this convention.
///
/// [`SegmentViewDocs::IdOnly`] has no encoding on purpose. A reader that replays a view has to
/// reproduce the origin's documents, and an id-only view carries nothing to reproduce them
/// from, so it must stay inside the process that built it.
fn encode_docs(docs: SegmentViewDocs) -> (u8, u32, u32) {
    match docs {
        SegmentViewDocs::Immutable {
            max_doc,
            num_deleted_docs,
        } => (0, max_doc, num_deleted_docs),
        SegmentViewDocs::MutableWhole(bound) => (
            SEGMENT_FLAG_MUTABLE_WHOLE,
            bound.max_doc,
            bound.num_deleted_docs,
        ),
        SegmentViewDocs::MutableChunk(range) => {
            (SEGMENT_FLAG_MUTABLE_CHUNK, range.end, range.start)
        }
        SegmentViewDocs::IdOnly => {
            panic!("an id-only segment view cannot be shared: it has no documents to replay")
        }
    }
}

/// Inverse of [`encode_docs`].
fn decode_docs(flag: u8, max_doc: u32, num_deleted_docs: u32) -> SegmentViewDocs {
    match flag {
        SEGMENT_FLAG_MUTABLE_WHOLE => SegmentViewDocs::MutableWhole(MutableSegmentVersion {
            max_doc,
            num_deleted_docs,
        }),
        SEGMENT_FLAG_MUTABLE_CHUNK => SegmentViewDocs::MutableChunk(MutableChunkBounds {
            start: num_deleted_docs,
            end: max_doc,
        }),
        _ => SegmentViewDocs::Immutable {
            max_doc,
            num_deleted_docs,
        },
    }
}

/// JSON bytes reserved per primary segment for EXPLAIN info in DSM.
const SEGMENT_INFO_BYTES_PER_SEGMENT: usize = 16 * 1024;

fn copy_segment_info(slot: &mut [u8], stored_len: &mut u32, bytes: &[u8]) -> bool {
    if bytes.len() > slot.len() {
        return false;
    }
    slot[..bytes.len()].copy_from_slice(bytes);
    *stored_len = bytes.len() as u32;
    true
}

#[derive(Copy, Clone, bytemuck::Zeroable, bytemuck::Pod)]
#[repr(C)]
struct AggregatesPayloadHeader {
    watermark: usize,
    received_count: usize,
    serialized_aggregations_len: usize,
}

#[derive(Debug)]
#[repr(C)]
struct ParallelScanPayloadLayout {
    /// One `u32` per source: its segment count, in ascending source-index order.
    all_counts: Range<usize>,
    /// Concatenated 16-byte segment UUIDs for all sources, in ascending source-index order.
    all_ids: Range<usize>,
    /// One `u32` per source: remaining unclaimed segments. Lets every source in a
    /// multi-source MPP plan be partitioned across workers, not just the planner-chosen
    /// partitioning source.
    remaining_by_source: Range<usize>,
    vector_work: Range<usize>,
    /// One `u32` per segment (all sources, `all_ids` order): the first count slot of the
    /// segment's [`SegmentViewDocs`]; see [`encode_docs`].
    all_max_docs: Range<usize>,
    /// One `u32` per segment (all sources, `all_ids` order): the second count slot.
    all_deleted_docs: Range<usize>,
    /// One `u8` per segment (all sources, `all_ids` order): which [`SegmentViewDocs`] variant
    /// the two count slots hold.
    all_docs_flags: Range<usize>,
    /// One `u64` per segment (all sources, `all_ids` order): the leader's pinned cache
    /// generation, so workers open the same mutable contents even after invalidation.
    /// Zero means no shared generation; mutable segments use the query snapshot instead.
    all_mutable_generations: Range<usize>,
    /// One `i32` per segment in the partitioning source: which worker claimed it.
    /// Sized to `primary_nsegments` (the first source), so subsequent sources
    /// have no slot here. Read by [`ParallelScanState::explain_data`] to populate the "Parallel
    /// Workers" section of `EXPLAIN ANALYZE`.
    claims: Range<usize>,
    /// One `u32` length per primary segment for EXPLAIN JSON info (0 = none). Empty unless the
    /// scan asked for segment info.
    segment_info_lens: Range<usize>,
    /// Fixed slots of [`SEGMENT_INFO_BYTES_PER_SEGMENT`] bytes per primary segment. Empty unless
    /// the scan asked for segment info.
    segment_info_data: Range<usize>,
    aggregates_header: Option<Range<usize>>,
    aggregates_data: Option<Range<usize>>,
    /// The padded size of the layout.
    total: Layout,
}

impl ParallelScanPayloadLayout {
    fn new(
        all_nsegments: &[usize],
        with_aggregates: bool,
        with_segment_info: bool,
    ) -> Result<Self, std::alloc::LayoutError> {
        let n_sources = all_nsegments.len();
        let total_segs: usize = all_nsegments.iter().sum();
        let primary_nsegments = all_nsegments
            .first()
            .copied()
            .expect("primary source empty");

        // Per-source segment counts: [u32; n_sources].
        let all_counts_layout = Layout::array::<u32>(n_sources)?;
        let (layout, all_counts_offset) = Layout::new::<()>().extend(all_counts_layout)?;
        let all_counts_range = all_counts_offset..(all_counts_offset + all_counts_layout.size());

        // All segment IDs concatenated: [[u8; 16]; total_segs].
        let all_ids_layout = Layout::from_size_align(total_segs * SEGMENT_ID_SIZE, 1)?;
        let (layout, all_ids_offset) = layout.extend(all_ids_layout)?;
        let all_ids_range = all_ids_offset..(all_ids_offset + all_ids_layout.size());

        let remaining_layout = Layout::array::<u32>(n_sources)?;
        let (layout, remaining_offset) = layout.extend(remaining_layout)?;
        let remaining_range = remaining_offset..(remaining_offset + remaining_layout.size());

        let work_layout = Layout::array::<tantivy::vector::AtomicVectorWork>(n_sources)?;
        let (layout, work_offset) = layout.extend(work_layout)?;
        let vector_work = work_offset..(work_offset + work_layout.size());

        // Per-segment view docs for every source: [u32; total_segs] x 2 and [u8; total_segs].
        let all_max_layout = Layout::array::<u32>(total_segs)?;
        let (layout, all_max_offset) = layout.extend(all_max_layout)?;
        let all_max_docs_range = all_max_offset..(all_max_offset + all_max_layout.size());

        let all_del_layout = Layout::array::<u32>(total_segs)?;
        let (layout, all_del_offset) = layout.extend(all_del_layout)?;
        let all_deleted_docs_range = all_del_offset..(all_del_offset + all_del_layout.size());

        let all_flags_layout = Layout::array::<u8>(total_segs)?;
        let (layout, all_flags_offset) = layout.extend(all_flags_layout)?;
        let all_docs_flags_range = all_flags_offset..(all_flags_offset + all_flags_layout.size());

        let generations_layout = Layout::array::<u64>(total_segs)?;
        let (layout, generations_offset) = layout.extend(generations_layout)?;
        let all_mutable_generations =
            generations_offset..(generations_offset + generations_layout.size());

        // Claims for the partitioning source only: [i32; primary_nsegments].
        let claims_layout = Layout::array::<i32>(primary_nsegments)?;
        let (layout, claims_offset) = layout.extend(claims_layout)?;
        let claims_range = claims_offset..(claims_offset + claims_layout.size());

        // Per-segment EXPLAIN JSON info, only for scans that publish it: at
        // `SEGMENT_INFO_BYTES_PER_SEGMENT` bytes per segment the slots would dominate every other
        // region, and `amestimateparallelscan` sizes for `u16::MAX` segments sight unseen.
        let info_nsegments = if with_segment_info {
            primary_nsegments
        } else {
            0
        };
        let info_lens_layout = Layout::array::<u32>(info_nsegments)?;
        let (layout, info_lens_offset) = layout.extend(info_lens_layout)?;
        let segment_info_lens = info_lens_offset..(info_lens_offset + info_lens_layout.size());

        let info_data_size = info_nsegments
            .checked_mul(SEGMENT_INFO_BYTES_PER_SEGMENT)
            .expect("segment info data size overflow");
        let info_data_layout = Layout::from_size_align(info_data_size, 1)?;
        let (mut layout, info_data_offset) = layout.extend(info_data_layout)?;
        let segment_info_data = info_data_offset..(info_data_offset + info_data_layout.size());

        let (aggregates_header, aggregates_data) = if with_aggregates {
            let (l, offset) = layout.extend(Layout::new::<AggregatesPayloadHeader>())?;
            layout = l;
            let header_range =
                Some(offset..offset + std::mem::size_of::<AggregatesPayloadHeader>());

            let data_size = gucs::max_window_aggregate_response_bytes();
            let (l, offset) = layout.extend(Layout::from_size_align(data_size, 1)?)?;
            layout = l;
            let data_range = Some(offset..offset + data_size);

            (header_range, data_range)
        } else {
            (None, None)
        };

        Ok(Self {
            all_counts: all_counts_range,
            all_ids: all_ids_range,
            remaining_by_source: remaining_range,
            vector_work,
            all_max_docs: all_max_docs_range,
            all_deleted_docs: all_deleted_docs_range,
            all_docs_flags: all_docs_flags_range,
            all_mutable_generations,
            claims: claims_range,
            segment_info_lens,
            segment_info_data,
            aggregates_header,
            aggregates_data,
            // Finalize the layout by padding it to its overall alignment.
            total: layout.pad_to_align(),
        })
    }
}

/// The portion of the ParallelScanState which is dynamically sized.
#[derive(Debug)]
#[repr(C)]
struct ParallelScanPayload {
    layout: ParallelScanPayloadLayout,
    // Dynamically sized, allocated after.
    // NOTE: When adjusting the size of this field, you must additionally
    // adjust `ParallelScanPayloadLayout`.
    data: [u8; 0],
}

impl ParallelScanPayload {
    fn init(
        &mut self,
        all_sources: &[SegmentView],
        with_aggregates: bool,
        with_segment_info: bool,
    ) {
        let all_nsegments: Vec<usize> = all_sources.iter().map(|s| s.len()).collect();
        // Compute and assign the execution-time layout from actual segment counts.
        self.layout =
            ParallelScanPayloadLayout::new(&all_nsegments, with_aggregates, with_segment_info)
                .expect("could not layout `ParallelScanPayload` for initialization");

        // Per-source segment counts.
        let counts_range = self.layout.all_counts.clone();
        let counts_slice: &mut [u32] =
            bytemuck::try_cast_slice_mut(&mut self.data_mut()[counts_range]).unwrap();
        for (source, target) in all_sources.iter().zip(counts_slice.iter_mut()) {
            *target = source.len() as u32;
        }

        for source in 0..all_sources.len() {
            unsafe {
                self.vector_work_ptr(source)
                    .write(tantivy::vector::AtomicVectorWork::default());
            }
        }

        // Every source's view, flattened in ascending source-index order. Each source keeps its
        // leader ordinal order so workers can replay it.
        let entries: Vec<&SegmentViewEntry> =
            all_sources.iter().flat_map(|s| s.entries()).collect();
        let ids_range = self.layout.all_ids.clone();
        let ids_slice: &mut [[u8; SEGMENT_ID_SIZE]] =
            bytemuck::try_cast_slice_mut(&mut self.data_mut()[ids_range]).unwrap();
        for (entry, target) in entries.iter().zip(ids_slice.iter_mut()) {
            target.copy_from_slice(entry.id.uuid_bytes());
        }
        let encoded: Vec<(u8, u32, u32)> = entries.iter().map(|e| encode_docs(e.docs)).collect();
        let max_range = self.layout.all_max_docs.clone();
        let max_slice: &mut [u32] =
            bytemuck::try_cast_slice_mut(&mut self.data_mut()[max_range]).unwrap();
        for ((_, max, _), target) in encoded.iter().zip(max_slice.iter_mut()) {
            *target = *max;
        }
        let del_range = self.layout.all_deleted_docs.clone();
        let del_slice: &mut [u32] =
            bytemuck::try_cast_slice_mut(&mut self.data_mut()[del_range]).unwrap();
        for ((_, _, del), target) in encoded.iter().zip(del_slice.iter_mut()) {
            *target = *del;
        }
        let flags_range = self.layout.all_docs_flags.clone();
        for ((flag, _, _), target) in encoded.iter().zip(self.data_mut()[flags_range].iter_mut()) {
            *target = *flag;
        }
        let generations_range = self.layout.all_mutable_generations.clone();
        let generations: &mut [u64] =
            bytemuck::try_cast_slice_mut(&mut self.data_mut()[generations_range]).unwrap();
        for (entry, generation) in entries.iter().zip(generations) {
            *generation = entry.mutable_generation.unwrap_or(0);
        }

        // Claims for the partitioning source only.
        let claims_range = self.layout.claims.clone();
        let claims_slice: &mut [i32] =
            bytemuck::try_cast_slice_mut(&mut self.data_mut()[claims_range]).unwrap();
        claims_slice.fill(SEGMENT_CLAIM_UNCLAIMED);

        // Per-segment EXPLAIN info lengths start at zero (none recorded yet).
        let info_lens_range = self.layout.segment_info_lens.clone();
        let info_lens_slice: &mut [u32] =
            bytemuck::try_cast_slice_mut(&mut self.data_mut()[info_lens_range]).unwrap();
        info_lens_slice.fill(0);

        // Remaining-by-source starts at each source's full count.
        let remaining_range = self.layout.remaining_by_source.clone();
        let remaining_slice: &mut [u32] =
            bytemuck::try_cast_slice_mut(&mut self.data_mut()[remaining_range]).unwrap();
        for (source, target) in all_sources.iter().zip(remaining_slice.iter_mut()) {
            *target = source.len() as u32;
        }
    }

    fn vector_work_ptr(&self, source: usize) -> *mut tantivy::vector::AtomicVectorWork {
        assert!(source < self.all_counts().len());
        unsafe {
            std::ptr::addr_of!(self.data)
                .cast::<u8>()
                .add(self.layout.vector_work.start)
                .cast::<tantivy::vector::AtomicVectorWork>()
                .add(source)
                .cast_mut()
        }
    }

    fn data(&self) -> &[u8] {
        unsafe {
            let data_ptr = std::ptr::addr_of!(self.data);
            std::slice::from_raw_parts(data_ptr.cast(), self.layout.total.size())
        }
    }

    fn data_mut(&mut self) -> &mut [u8] {
        unsafe {
            let data_ptr = std::ptr::addr_of_mut!(self.data);
            std::slice::from_raw_parts_mut(data_ptr.cast(), self.layout.total.size())
        }
    }

    fn all_counts(&self) -> &[u32] {
        bytemuck::try_cast_slice(&self.data()[self.layout.all_counts.clone()]).unwrap()
    }

    fn source_flat_offset(&self, source_idx: usize) -> usize {
        self.all_counts()[..source_idx]
            .iter()
            .map(|&c| c as usize)
            .sum()
    }

    fn source_ids(&self, source_idx: usize) -> &[[u8; SEGMENT_ID_SIZE]] {
        let offset = self.source_flat_offset(source_idx);
        let count = self.all_counts()[source_idx] as usize;
        let all: &[[u8; SEGMENT_ID_SIZE]] =
            bytemuck::try_cast_slice(&self.data()[self.layout.all_ids.clone()]).unwrap();
        &all[offset..offset + count]
    }

    /// A `[u32; total_segs]` array of the payload, sliced to `source_idx`.
    fn source_u32s(&self, range: Range<usize>, source_idx: usize) -> &[u32] {
        let offset = self.source_flat_offset(source_idx);
        let count = self.all_counts()[source_idx] as usize;
        let all: &[u32] = bytemuck::try_cast_slice(&self.data()[range]).unwrap();
        &all[offset..offset + count]
    }

    fn source_docs_flags(&self, source_idx: usize) -> &[u8] {
        let offset = self.source_flat_offset(source_idx);
        let count = self.all_counts()[source_idx] as usize;
        &self.data()[self.layout.all_docs_flags.clone()][offset..offset + count]
    }

    /// Rebuild the leader's [`SegmentView`] for `source_idx`.
    fn source_view(&self, source_idx: usize) -> SegmentView {
        let ids = self.source_ids(source_idx);
        let max_docs = self.source_u32s(self.layout.all_max_docs.clone(), source_idx);
        let deleted = self.source_u32s(self.layout.all_deleted_docs.clone(), source_idx);
        let flags = self.source_docs_flags(source_idx);
        let generations: &[u64] =
            bytemuck::try_cast_slice(&self.data()[self.layout.all_mutable_generations.clone()])
                .unwrap();
        let generations = &generations[self.source_flat_offset(source_idx)..];
        SegmentView::new(
            (0..ids.len())
                .map(|i| SegmentViewEntry {
                    id: SegmentId::from_bytes(ids[i]),
                    docs: decode_docs(flags[i], max_docs[i], deleted[i]),
                    mutable_generation: (generations[i] != 0).then_some(generations[i]),
                })
                .collect(),
        )
    }

    /// The [`SegmentViewDocs`] of one primary-source segment, for EXPLAIN's per-segment
    /// reader-level doc counts.
    fn primary_docs(&self, i: usize) -> SegmentViewDocs {
        decode_docs(
            self.source_docs_flags(0)[i],
            self.source_u32s(self.layout.all_max_docs.clone(), 0)[i],
            self.source_u32s(self.layout.all_deleted_docs.clone(), 0)[i],
        )
    }

    fn remaining_by_source_mut(&mut self) -> &mut [u32] {
        let range = self.layout.remaining_by_source.clone();
        bytemuck::try_cast_slice_mut(&mut self.data_mut()[range]).unwrap()
    }

    /// An array of `i32` parallel worker numbers (as returned by pg_sys::ParallelWorkerNumber)
    /// which indicates which worker has claimed each segment at the same idx in the partitioning
    /// source's segment list. Any value less than `-1` (the leader) indicates unclaimed.
    fn claims(&self) -> &[i32] {
        bytemuck::try_cast_slice::<u8, i32>(&self.data()[self.layout.claims.clone()]).unwrap()
    }

    /// See `claims`.
    fn claims_mut(&mut self) -> &mut [i32] {
        let claims_range = self.layout.claims.clone();
        bytemuck::try_cast_slice_mut(&mut self.data_mut()[claims_range]).unwrap()
    }

    fn segment_info_lens(&self) -> &[u32] {
        bytemuck::try_cast_slice(&self.data()[self.layout.segment_info_lens.clone()]).unwrap()
    }

    fn segment_info_lens_mut(&mut self) -> &mut [u32] {
        let range = self.layout.segment_info_lens.clone();
        bytemuck::try_cast_slice_mut(&mut self.data_mut()[range]).unwrap()
    }

    fn segment_info_slot_mut(&mut self, segment_idx: usize) -> &mut [u8] {
        let base =
            self.layout.segment_info_data.start + segment_idx * SEGMENT_INFO_BYTES_PER_SEGMENT;
        let end = base + SEGMENT_INFO_BYTES_PER_SEGMENT;
        &mut self.data_mut()[base..end]
    }

    fn segment_info_slot(&self, segment_idx: usize) -> &[u8] {
        let base =
            self.layout.segment_info_data.start + segment_idx * SEGMENT_INFO_BYTES_PER_SEGMENT;
        let end = base + SEGMENT_INFO_BYTES_PER_SEGMENT;
        &self.data()[base..end]
    }

    /// Whether this payload was laid out with the per-segment EXPLAIN info slots.
    fn has_segment_info(&self) -> bool {
        !self.layout.segment_info_data.is_empty()
    }

    /// Write JSON bytes for a primary-segment index (last-write-wins).
    fn set_segment_info(&mut self, segment_idx: usize, bytes: &[u8]) {
        if !self.has_segment_info() {
            return;
        }
        let mut stored_len = self.segment_info_lens()[segment_idx];
        if !copy_segment_info(
            self.segment_info_slot_mut(segment_idx),
            &mut stored_len,
            bytes,
        ) {
            pgrx::warning!(
                "segment explain info for segment {segment_idx} exceeds {} bytes; skipping",
                SEGMENT_INFO_BYTES_PER_SEGMENT
            );
            return;
        }
        self.segment_info_lens_mut()[segment_idx] = stored_len;
    }

    fn aggregates_header(&self) -> Option<&AggregatesPayloadHeader> {
        let range = self.layout.aggregates_header.clone()?;
        Some(bytemuck::from_bytes(&self.data()[range]))
    }

    fn aggregates_mut_parts(
        &mut self,
    ) -> (Option<&mut AggregatesPayloadHeader>, Option<&mut [u8]>) {
        if let (Some(header_range), Some(data_range)) = (
            self.layout.aggregates_header.clone(),
            self.layout.aggregates_data.clone(),
        ) {
            // This is safe because we know the layout of the parallel scan payload
            // ensures that the header and data ranges are disjoint.
            unsafe {
                let data_ptr = self.data_mut().as_mut_ptr();
                let header =
                    &mut *(data_ptr.add(header_range.start) as *mut AggregatesPayloadHeader);
                let data = std::slice::from_raw_parts_mut(
                    data_ptr.add(data_range.start),
                    data_range.len(),
                );
                (Some(header), Some(data))
            }
        } else {
            (None, None)
        }
    }

    fn aggregates_data(&self) -> Option<&[u8]> {
        let range = self.layout.aggregates_data.clone()?;
        Some(&self.data()[range])
    }
}

pub struct ParallelScanArgs {
    /// The leader's segment view of every source, in ascending source-index order. For basescan
    /// this is a single element. Workers replay each view, so all participants agree on the
    /// per-source segment ordinals and mutable-segment contents.
    pub all_sources: Vec<SegmentView>,
    pub with_aggregates: bool,
    /// Whether to allocate the per-segment EXPLAIN telemetry slots
    /// ([`SEGMENT_INFO_BYTES_PER_SEGMENT`] bytes each). Only basescan's Top-K workers publish them;
    /// every other scan leaves them out so the DSM stays small.
    pub with_segment_info: bool,
}

impl ParallelScanArgs {
    pub fn all_nsegments(&self) -> Vec<usize> {
        self.all_sources.iter().map(|s| s.len()).collect()
    }
}

// We do not know ahead of time how many workers there will be, so we preallocate fixed size
// arrays for metrics for up to a given number of parallel workers.
const WORKER_METRICS_MAX_COUNT: usize = 256;

/// Sentinel value indicating that the parallel state has not been initialized yet.
/// Workers must wait until this changes before reading segment data.
const PARALLEL_STATE_UNINITIALIZED: usize = usize::MAX;

#[repr(C)]
pub struct ParallelScanState {
    mutex: Spinlock,
    aggregation_cv: ConditionVariable,
    init_cv: ConditionVariable,
    nsegments: usize,
    queries_per_worker: [u16; WORKER_METRICS_MAX_COUNT],
    pub worker_buffer_hits: crate::index::reader::io_stats::SharedBufferHits,
    /// Top-K Shared Threshold Fields
    pub shared_threshold: ParallelScanThresholdState,

    bitmap_build_state: BitmapBuildState,
    bitmap_area_handle: pg_sys::dsa_handle,
    bitmap_table: pg_sys::dsa_pointer,
    pub bitmap_slots: u32,
    bitmap_cv: ConditionVariable,

    query: pg_sys::dsa_pointer,
    query_len: usize,
    pub vector_search_budget: Option<VectorSearchBudget>,
    vector_routing_plan: pg_sys::dsa_pointer,
    vector_routing_plan_len: usize,
    pub vector_routing_ready: bool,
    vector_routing_cv: ConditionVariable,

    spilled: AtomicU32,
    serial_fallback: bool,

    payload: ParallelScanPayload, // must be last field, b/c it allocates on the heap after this struct
}

#[derive(Clone, Copy, PartialEq)]
#[repr(u32)]
enum BitmapBuildState {
    NotBuilt = 0,
    Done = 1,
}

impl ParallelScanState {
    pub fn payload_capacity_of(
        all_nsegments: &[usize],
        with_aggregates: bool,
        with_segment_info: bool,
    ) -> usize {
        ParallelScanPayloadLayout::new(all_nsegments, with_aggregates, with_segment_info)
            .expect("could not compute DSM payload capacity")
            .total
            .size()
    }

    pub fn size_of(
        all_nsegments: &[usize],
        with_aggregates: bool,
        with_segment_info: bool,
    ) -> usize {
        std::mem::size_of::<Self>()
            + Self::payload_capacity_of(all_nsegments, with_aggregates, with_segment_info)
    }

    pub fn source_count(&self) -> usize {
        let range = self.payload.layout.all_counts.clone();
        range.len() / std::mem::size_of::<u32>()
    }

    /// Phase 1+2: Create the mutex and populate with actual data in one call.
    /// Used by Custom Scan which has all data available at initialization time.
    pub fn create_and_populate(&mut self, args: ParallelScanArgs) {
        self.mutex.init();
        self.aggregation_cv.init();
        self.init_cv.init();
        self.bitmap_cv.init();
        self.bitmap_build_state = BitmapBuildState::NotBuilt;
        self.bitmap_area_handle = 0;
        self.bitmap_table = 0;
        self.query = 0;
        self.query_len = 0;
        self.vector_search_budget = None;
        self.vector_routing_plan = 0;
        self.vector_routing_plan_len = 0;
        self.vector_routing_ready = false;
        self.vector_routing_cv.init();
        self.spilled.store(0, Ordering::Relaxed);
        self.shared_threshold.init();
        self.populate(
            &args.all_sources,
            args.with_aggregates,
            args.with_segment_info,
        );
    }

    pub fn mark_spilled(&self) {
        self.spilled.store(1, Ordering::Relaxed);
    }

    pub fn did_spill(&self) -> bool {
        self.spilled.load(Ordering::Relaxed) != 0
    }

    pub fn publish_bitmap_handle(&mut self, handle: Option<SharedBitmapHandle>) {
        {
            let _lock = self.mutex.acquire();
            self.bitmap_area_handle = handle.map(|h| h.area).unwrap_or(0);
            self.bitmap_table = handle.map(|h| h.table).unwrap_or(0);
            self.bitmap_build_state = BitmapBuildState::Done;
        }
        self.bitmap_cv.broadcast();
    }

    pub fn bitmap_wait_done(&mut self) -> Option<SharedBitmapHandle> {
        self.bitmap_cv.prepare_to_sleep();
        loop {
            {
                let _lock = self.mutex.acquire();
                if self.bitmap_build_state == BitmapBuildState::Done {
                    break;
                }
            }
            self.bitmap_cv.sleep();
        }
        ConditionVariable::cancel_sleep();
        let _lock = self.mutex.acquire();
        (self.bitmap_area_handle != 0).then_some(SharedBitmapHandle {
            area: self.bitmap_area_handle,
            table: self.bitmap_table,
        })
    }

    /// Phase 2: Populate with actual data (assumes mutex already created via `create`).
    /// Used by Index Scan where the leader initializes the segment pool.
    ///
    /// Caller must hold the mutex. After populating, broadcasts to wake any workers
    /// waiting in `wait_for_initialization()`.
    pub fn populate(
        &mut self,
        all_sources: &[SegmentView],
        with_aggregates: bool,
        with_segment_info: bool,
    ) {
        self.populate_inner(all_sources, with_aggregates, with_segment_info, false);
    }

    fn populate_inner(
        &mut self,
        all_sources: &[SegmentView],
        with_aggregates: bool,
        with_segment_info: bool,
        serial_fallback: bool,
    ) {
        self.serial_fallback = serial_fallback;
        self.payload
            .init(all_sources, with_aggregates, with_segment_info);
        self.queries_per_worker = [0; WORKER_METRICS_MAX_COUNT];
        self.worker_buffer_hits = Default::default();
        self.shared_threshold.reset();
        let primary_count = all_sources.first().expect("primary source empty").len();
        // Set nsegments LAST - this signals initialization is complete.
        // Remaining counts live in `payload.remaining_by_source` (initialized in
        // `ParallelScanPayload::init`); for the partitioning source the slot starts
        // at `primary_count`.
        self.nsegments = primary_count;

        // Wake up any workers waiting in `wait_for_initialization()`.
        self.init_cv.broadcast();
    }

    /// Phase 1: Create the mutex but mark state as uninitialized.
    /// This is called by `aminitparallelscan` before any participants are launched.
    /// The leader will call `populate` to set up the segment data; workers wait for that.
    pub fn create(&mut self) {
        self.mutex.init();
        self.aggregation_cv.init();
        self.init_cv.init();
        self.shared_threshold.init();
        // Mark as uninitialized so workers know to wait for the leader
        self.mark_uninitialized();
    }

    /// Mark the state as uninitialized to signal that a new scan is starting.
    /// Called by amparallelrescan before rescans.
    pub fn mark_uninitialized(&mut self) {
        self.nsegments = PARALLEL_STATE_UNINITIALIZED;
        self.serial_fallback = false;
    }

    /// Signal that initialization is complete with zero segments available.
    /// Used to trigger serial scan fallback when the DSM region is too small for the actual
    /// segment count. Initializes an empty payload so workers reading `segment_view` see zero
    /// segments instead of an uninitialized layout, and records serial fallback for the leader.
    pub fn mark_initialized_empty(&mut self) {
        self.populate_inner(&[SegmentView::default()], false, false, true);
    }

    /// Whether this round fell back to a leader-only serial scan.
    pub fn is_serial_fallback(&self) -> bool {
        self.serial_fallback
    }

    pub fn acquire_mutex(&mut self) -> impl Drop + use<> {
        self.mutex.acquire()
    }

    fn query_count(&mut self, parallel_worker_number: i32) -> Option<&mut u16> {
        let offset: usize = (parallel_worker_number + 1).try_into().unwrap();
        // We will not record metrics past WORKER_METRICS_MAX_COUNT workers.
        self.queries_per_worker.get_mut(offset)
    }

    /// Increment the count of queries executed by this worker.
    pub fn increment_query_count(&mut self) {
        let _mutex = self.acquire_mutex();
        let parallel_worker_number = unsafe { pg_sys::ParallelWorkerNumber };
        if let Some(query_count) = self.query_count(parallel_worker_number) {
            *query_count = query_count.saturating_add(1);
        }
    }

    /// Append intermediate aggregation results, including the number of segments that they
    /// represent.
    pub fn aggregation_append(
        &mut self,
        mut result: IntermediateAggregationResults,
        segment_count: usize,
    ) -> anyhow::Result<()> {
        let _lock = self.acquire_mutex();

        let (Some(agg_header), Some(agg_data)) = self.payload.aggregates_mut_parts() else {
            panic!("No aggregations expected!");
        };

        let serialized_result = postcard::to_allocvec(&result)?;
        let result_len = serialized_result.len();
        let watermark = agg_header.watermark;
        let max_response_bytes = gucs::max_window_aggregate_response_bytes();

        assert!(
            result_len < max_response_bytes,
            "Initial aggregate result is too large: {result_len:?} vs {max_response_bytes}. \
            Consider increasing the 'paradedb.max_window_aggregate_response_bytes' GUC."
        );

        let buffer_full = watermark + std::mem::size_of::<usize>() + result_len
            > (agg_data.len() - agg_header.serialized_aggregations_len);

        agg_header.received_count += segment_count;
        let all_received = agg_header.received_count == self.nsegments;

        // If there is a room in the buffer, and we have not received all of the requests,
        // serialize it.
        if !buffer_full && !all_received {
            let buffer = &mut agg_data[agg_header.serialized_aggregations_len..];
            // Write length prefix
            let len_bytes = result_len.to_le_bytes();
            buffer[watermark..watermark + len_bytes.len()].copy_from_slice(&len_bytes);
            // Write data
            let data_start = watermark + len_bytes.len();
            buffer[data_start..data_start + result_len].copy_from_slice(&serialized_result);
            // Update watermark
            agg_header.watermark += len_bytes.len() + result_len;

            return Ok(());
        }

        // The buffer is full, or we are receiving the final result value: aggregate them down to a single
        // result, in place.
        let mut current_offset = 0;
        let buffer = &agg_data[agg_header.serialized_aggregations_len..];
        let watermark = agg_header.watermark;

        while current_offset < watermark {
            let len_bytes_end = current_offset + std::mem::size_of::<usize>();
            let len_bytes: [u8; std::mem::size_of::<usize>()] = buffer
                [current_offset..len_bytes_end]
                .try_into()
                .expect("slice with incorrect length");
            let len = usize::from_le_bytes(len_bytes);

            let data_start = len_bytes_end;
            let data_end = data_start + len;
            let res: IntermediateAggregationResults =
                postcard::from_bytes(&buffer[data_start..data_end])?;
            result.merge_fruits(res)?;
            current_offset = data_end;
        }

        let serialized_merged = postcard::to_allocvec(&result)?;
        let merged_len = serialized_merged.len();
        let len_bytes = merged_len.to_le_bytes();

        assert!(
            merged_len < max_response_bytes,
            "Aggregate result is too large: {merged_len:?} vs {max_response_bytes}. \
            Consider increasing the 'paradedb.max_window_aggregate_response_bytes' GUC."
        );

        // Reset buffer and write single merged result
        agg_header.watermark = 0;
        let watermark = agg_header.watermark;
        let buffer = &mut agg_data[agg_header.serialized_aggregations_len..];
        buffer[watermark..watermark + len_bytes.len()].copy_from_slice(&len_bytes);
        let data_start = watermark + len_bytes.len();
        buffer[data_start..data_start + merged_len].copy_from_slice(&serialized_merged);
        agg_header.watermark += len_bytes.len() + merged_len;

        // Wake up any workers waiting in `aggregation_wait()` now that all results are in.
        if all_received {
            self.aggregation_cv.broadcast();
        }

        Ok(())
    }

    /// Wait for intermediate aggregation results to have been reported for all segments, and then
    /// return the single final result.
    pub fn aggregation_wait(&mut self) -> IntermediateAggregationResults {
        loop {
            check_for_interrupts();

            // Re-arm the condition variable on every iteration.
            // After ConditionVariableSleep returns (spurious wake, interrupt, or broadcast),
            // we're removed from the wait queue. We must re-prepare before sleeping again.
            self.aggregation_cv.prepare_to_sleep();

            // See whether the aggregations has been finalized: if not, keep waiting.
            let lock = self.acquire_mutex();
            let agg_header = self
                .payload
                .aggregates_header()
                .expect("cannot wait for aggregations without an aggregations payload");
            if agg_header.received_count != self.nsegments {
                std::mem::drop(lock);
                self.aggregation_cv.sleep();
                continue;
            }

            // Aggregation has been finalized: deserialize and return it.
            ConditionVariable::cancel_sleep();
            let agg_data = self.payload.aggregates_data().unwrap();
            let buffer = &agg_data[agg_header.serialized_aggregations_len..];
            assert!(
                agg_header.watermark > 0,
                "Expected a finalized aggregation result."
            );
            let len_bytes_end = std::mem::size_of::<usize>();
            let len_bytes: [u8; std::mem::size_of::<usize>()] = buffer[0..len_bytes_end]
                .try_into()
                .expect("slice with incorrect length");
            let len = usize::from_le_bytes(len_bytes);
            let data_start = len_bytes_end;
            let data_end = data_start + len;
            return postcard::from_bytes(&buffer[data_start..data_end])
                .expect("failed to deserialize aggregation result");
        }
    }

    /// Source-aware segment checkout. For the first source (index 0), also records the
    /// claim in the per-segment `claims` array (which is sized to that source's segment
    /// count, so subsequent sources have no slot to write).
    pub fn checkout_segment_for_source(&mut self, source_idx: usize) -> Option<SegmentId> {
        let parallel_worker_number = unsafe { pg_sys::ParallelWorkerNumber };
        self.wait_for_initialization();

        let total = *self.payload.all_counts().get(source_idx)? as usize;
        if total == 0 {
            return None;
        }
        let writes_claims = source_idx == 0;

        #[cfg(not(feature = "pg15"))]
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);

        loop {
            let _mutex = self.acquire_mutex();
            let remaining = *self.payload.remaining_by_source_mut().get(source_idx)? as usize;
            if remaining == 0 {
                return None;
            }

            // `debug_parallel_query` leader-defer applies only to the primary
            // source. With small datasets it gives workers a chance to start up
            // before the leader walks the whole pool, which improves the
            // reproducibility of parallel-worker issues; UNIONs under a Gather node
            // may run without workers at all, hence the deadline escape.
            #[cfg(not(feature = "pg15"))]
            if writes_claims
                && unsafe { pg_sys::debug_parallel_query } != 0
                && parallel_worker_number == -1
                && remaining == total
                && std::time::Instant::now() < deadline
            {
                continue;
            }

            // segments are claimed back-to-front; the per-source ids were organized
            // smallest-to-largest by num_docs in `ParallelScanPayload::init`, so
            // claiming back-to-front gives largest-first.
            let claimed_idx = {
                let slot = self.payload.remaining_by_source_mut().get_mut(source_idx)?;
                *slot -= 1;
                *slot as usize
            };
            if writes_claims {
                self.payload.claims_mut()[claimed_idx] = parallel_worker_number;
            }
            return Some(SegmentId::from_bytes(
                self.payload.source_ids(source_idx)[claimed_idx],
            ));
        }
    }

    /// The leader's segment view of the partitioning source.
    ///
    /// This method will wait (spin) until the leader has initialized the segment data.
    /// This is necessary for parallel index scans where workers may call this before
    /// the leader has finished initializing the parallel state.
    pub fn segment_view(&mut self) -> SegmentView {
        self.segment_view_for_source(0)
    }

    /// Wait for parallel state to be initialized by the leader.
    fn wait_for_initialization(&mut self) {
        loop {
            // Check for interrupts to allow query cancellation
            pgrx::check_for_interrupts();

            // Re-arm the condition variable on every iteration.
            // After ConditionVariableSleep returns (spurious wake, interrupt, or broadcast),
            // we're removed from the wait queue. We must re-prepare before sleeping again.
            self.init_cv.prepare_to_sleep();

            // See whether the state has been initialized: if not, keep waiting.
            {
                let _mutex = self.acquire_mutex();
                if self.nsegments != PARALLEL_STATE_UNINITIALIZED {
                    ConditionVariable::cancel_sleep();
                    return;
                }
            }

            self.init_cv.sleep();
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.nsegments != PARALLEL_STATE_UNINITIALIZED
    }

    /// Returns per-worker `ParallelExplainData`.
    pub fn explain_data(&mut self) -> ParallelExplainData {
        let _mutex = self.acquire_mutex();

        let mut workers: BTreeMap<i32, ParallelExplainWorkerData> = BTreeMap::default();
        for (i, &claiming_worker) in self.payload.claims().iter().enumerate().rev() {
            if claiming_worker <= SEGMENT_CLAIM_UNCLAIMED {
                // Segment is unclaimed.
                continue;
            }
            workers
                .entry(claiming_worker)
                .or_default()
                .claimed_segments
                .push(ClaimedSegmentData {
                    id: self.segment_id(i).short_uuid_string(),
                    deleted_docs: self.num_deleted_docs(i),
                    max_doc: self.segment_max_docs(i),
                });
        }
        let mut total_query_count: usize = 0;
        for (parallel_worker_number, worker) in workers.iter_mut() {
            let query_count = self.query_count(*parallel_worker_number).copied();
            total_query_count += query_count.map(|qc| qc as usize).unwrap_or(0);
            worker.query_count = query_count;
        }

        ParallelExplainData {
            total_query_count,
            workers,
        }
    }

    /// Publish per-segment JSON entries into DSM (keyed by primary segment index).
    /// Last-write-wins per segment. Called by parallel workers in
    /// `ShutdownCustomScan` -- not by the leader, which keeps its local map and
    /// merges worker entries at Shutdown. Not for the TopK collect hot path.
    /// Acquires the parallel mutex.
    pub fn publish_segment_info(&mut self, info: &BTreeMap<SegmentId, serde_json::Value>) {
        if info.is_empty() {
            return;
        }
        let _mutex = self.acquire_mutex();
        let primary_ids = self.payload.source_ids(0).to_vec();
        for (segment_id, value) in info {
            let Some(segment_idx) = primary_ids
                .iter()
                .position(|bytes| SegmentId::from_bytes(*bytes) == *segment_id)
            else {
                continue;
            };
            let Ok(bytes) = serde_json::to_vec(value) else {
                continue;
            };
            self.payload.set_segment_info(segment_idx, &bytes);
        }
    }

    /// Snapshot all DSM segment info into a map keyed by [`SegmentId`].
    /// Last-write-wins is already applied in the slots.
    pub fn take_segment_info(&mut self) -> BTreeMap<SegmentId, serde_json::Value> {
        let _mutex = self.acquire_mutex();
        let mut out = BTreeMap::new();
        if !self.payload.has_segment_info() {
            return out;
        }
        let nsegments = self.payload.source_ids(0).len();
        for i in 0..nsegments {
            let len = self.payload.segment_info_lens()[i] as usize;
            if len == 0 {
                continue;
            }
            let bytes = &self.payload.segment_info_slot(i)[..len];
            let Ok(value) = serde_json::from_slice(bytes) else {
                continue;
            };
            out.insert(self.segment_id(i), value);
        }
        out
    }

    fn segment_id(&self, i: usize) -> SegmentId {
        SegmentId::from_bytes(self.payload.source_ids(0)[i])
    }

    fn num_deleted_docs(&self, i: usize) -> u32 {
        self.payload.primary_docs(i).num_deleted_docs()
    }

    fn segment_max_docs(&self, i: usize) -> u32 {
        self.payload.primary_docs(i).max_doc()
    }

    /// Leader, before a round's workers launch: publish the solved query for them in the
    /// parallel query's DSA area, freeing the previous round's. The fixed DSM was sized once,
    /// at estimate time, and a query re-solved for a rescan can be longer than the first;
    /// `execParallel.c` ships its per-round `PARAM_EXEC` values the same way.
    pub unsafe fn publish_query(&mut self, area: *mut pg_sys::dsa_area, query: &[u8]) {
        unsafe {
            if self.query != 0 {
                pg_sys::dsa_free(area, self.query);
            }
            self.query = pg_sys::dsa_allocate_extended(area, query.len(), 0);
            std::ptr::copy_nonoverlapping(
                query.as_ptr(),
                pg_sys::dsa_get_address(area, self.query).cast::<u8>(),
                query.len(),
            );
        }
        self.query_len = query.len();
    }

    /// Leader-only publication; workers cannot probe until the plan is ready.
    pub unsafe fn publish_vector_routing_plan(
        &mut self,
        area: *mut pg_sys::dsa_area,
        plan: Option<&VectorRoutingResults>,
    ) -> anyhow::Result<()> {
        unsafe {
            if self.vector_routing_plan != 0 {
                pg_sys::dsa_free(area, self.vector_routing_plan);
            }
            self.vector_routing_plan = 0;
            self.vector_routing_plan_len = 0;
            if let Some(plan) = plan {
                let bytes = serde_cbor::to_vec(plan)?;
                self.vector_routing_plan = pg_sys::dsa_allocate_extended(area, bytes.len(), 0);
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    pg_sys::dsa_get_address(area, self.vector_routing_plan).cast::<u8>(),
                    bytes.len(),
                );
                self.vector_routing_plan_len = bytes.len();
            }
        }
        {
            let _lock = self.mutex.acquire();
            self.vector_routing_ready = true;
        }
        self.vector_routing_cv.broadcast();
        Ok(())
    }

    /// Workers wait here until the leader publishes the routing plan, then read it from shared memory.
    pub unsafe fn poll_vector_routing_plan(
        &mut self,
        area: *mut pg_sys::dsa_area,
    ) -> anyhow::Result<Option<VectorRoutingResults>> {
        loop {
            unsafe { pg_sys::ResetLatch(pg_sys::MyLatch) };
            if check_for_interrupts_or_cancel() {
                ConditionVariable::cancel_sleep();
                anyhow::bail!("vector routing interrupted");
            }
            self.vector_routing_cv.prepare_to_sleep();
            {
                let _lock = self.mutex.acquire();
                if self.vector_routing_ready {
                    break;
                }
            }
            // ConditionVariableSleep would swallow cancellation while Tokio holds interrupts.
            unsafe {
                pg_sys::WaitLatch(
                    pg_sys::MyLatch,
                    (pg_sys::WL_LATCH_SET | pg_sys::WL_EXIT_ON_PM_DEATH) as i32,
                    -1,
                    pg_sys::PG_WAIT_EXTENSION,
                );
            }
        }
        ConditionVariable::cancel_sleep();
        if self.vector_routing_plan == 0 {
            return Ok(None);
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(
                pg_sys::dsa_get_address(area, self.vector_routing_plan).cast::<u8>(),
                self.vector_routing_plan_len,
            )
        };
        Ok(Some(serde_cbor::from_slice(bytes)?))
    }

    /// Worker: the query the leader published for this round.
    pub unsafe fn query(&self, area: *mut pg_sys::dsa_area) -> anyhow::Result<SearchQueryInput> {
        anyhow::ensure!(self.query != 0, "no query was published for this scan");
        let query = unsafe {
            std::slice::from_raw_parts(
                pg_sys::dsa_get_address(area, self.query).cast::<u8>(),
                self.query_len,
            )
        };
        Ok(serde_json::from_slice(query)?)
    }

    /// Reset the bitmap-build coordination for a parallel rescan, freeing the previous
    /// execution's DSA allocation. Called only from `reinitialize_dsm_custom_scan`,
    /// which runs after the previous cycle's workers have exited and before new ones
    /// launch, so nothing can still be reading the freed bytes. Never called from the
    /// leader's per-scan `reset()`: wiping there would race a rebuild that already
    /// published, stranding CV waiters.
    pub fn bitmap_reset(&mut self) {
        self.bitmap_build_state = BitmapBuildState::NotBuilt;
        self.bitmap_area_handle = 0;
        self.bitmap_table = 0;
    }

    /// Restore the per-source remaining counts for a rescan. Called by amparallelrescan.
    pub fn reset(&mut self) {
        // Rescan re-partitions the same way as the initial scan, so reset every source's
        // remaining count back to its initial value.
        let counts: Vec<u32> = self.payload.all_counts().to_vec();
        for (slot, count) in self
            .payload
            .remaining_by_source_mut()
            .iter_mut()
            .zip(counts.iter())
        {
            *slot = *count;
        }
        for source in 0..counts.len() {
            unsafe {
                self.payload
                    .vector_work_ptr(source)
                    .write(tantivy::vector::AtomicVectorWork::default());
            }
        }
        // NOTE: We do not reset `queries_per_worker` here, so that it can be tracked across
        // rescans.
    }

    pub(crate) fn vector_work(&self, source: usize) -> &tantivy::vector::AtomicVectorWork {
        unsafe { &*self.payload.vector_work_ptr(source) }
    }

    /// Per-source frozen segment view for `MvccSatisfies::ParallelWorker(view)`. Lives
    /// in the shared payload so workers don't need a codec channel for it. Waits for
    /// leader init; otherwise a racing worker reads zero IDs.
    pub fn segment_view_for_source(&mut self, source_idx: usize) -> SegmentView {
        self.wait_for_initialization();
        self.segment_view_for_source_unlocked(source_idx)
    }

    /// Read-only sibling of [`Self::segment_view_for_source`] for callers that already
    /// know initialization is complete. No mutex acquire: only `populate` writes the payload,
    /// and a repopulate (a parallel rescan) happens after PostgreSQL has finished every
    /// worker, so no reader can overlap the rewrite.
    pub fn segment_view_for_source_unlocked(&self, source_idx: usize) -> SegmentView {
        self.payload.source_view(source_idx)
    }

    /// Return the total number of segments for a given source, waiting for initialization
    /// if called before the leader has populated the shared state.
    pub fn source_segment_count(&mut self, source_idx: usize) -> usize {
        self.wait_for_initialization();
        self.payload.source_ids(source_idx).len()
    }
}

unsafe extern "C" {
    pub fn IsLogicalWorker() -> bool;
}

/// The ParallelScanState is torn down after `shutdown_custom_scan`, but before
/// `explain_custom_scan` runs. This struct contains any per-worker state that should be captured
/// from the ParallelScanState for the purposes of EXPLAIN.
#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct ParallelExplainData {
    pub total_query_count: usize,
    pub workers: BTreeMap<i32, ParallelExplainWorkerData>,
}

#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct ParallelExplainWorkerData {
    pub query_count: Option<u16>,
    pub claimed_segments: Vec<ClaimedSegmentData>,
}

#[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct ClaimedSegmentData {
    pub id: String,
    pub deleted_docs: u32,
    pub max_doc: u32,
}

#[cfg(any(test, feature = "pg_test"))]
pub mod test_support {
    use super::*;

    /// A leader-populated parallel state with one source holding `view`, palloc'd in the
    /// current memory context, for tests that decode a dispatched scan as a worker would.
    pub fn parallel_state_for_view(view: SegmentView) -> *mut ParallelScanState {
        let args = ParallelScanArgs {
            all_sources: vec![view],
            with_aggregates: false,
            with_segment_info: false,
        };
        let size = ParallelScanState::size_of(&args.all_nsegments(), false, false);
        unsafe {
            let state = pg_sys::palloc0(size).cast::<ParallelScanState>();
            (*state).create_and_populate(args);
            state
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::index::mvcc::MvccSatisfies;
    use crate::index::reader::index::SearchIndexReader;
    use crate::index::reader::index::test_support::{range_query, segmented_index_fixture};
    use crate::index::segment_pruning::STATS_OPENS;
    use pgrx::prelude::*;
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;

    #[pg_test]
    fn vector_work_is_shared_per_source_and_reset_on_rescan() {
        use tantivy::vector::SharedVectorWork;
        let args = ParallelScanArgs {
            all_sources: vec![SegmentView::new(vec![]), SegmentView::new(vec![])],
            with_aggregates: false,
            with_segment_info: false,
        };
        let size = ParallelScanState::size_of(&args.all_nsegments(), false, false);
        unsafe {
            let state = pg_sys::palloc0(size).cast::<ParallelScanState>();
            (*state).create_and_populate(args);
            let first = crate::index::reader::vector::shared_vector_work(state, 0);
            let peer = crate::index::reader::vector::shared_vector_work(state, 0);
            let second = crate::index::reader::vector::shared_vector_work(state, 1);
            first.charge(3.25);
            peer.charge(1.75);
            second.charge(9.0);
            assert_eq!(first.charged(), 5.0);
            assert_eq!(peer.charged(), 5.0);
            assert_eq!(second.charged(), 9.0);
            drop((first, peer, second));
            (*state).reset();
            assert_eq!((*state).vector_work(0).charged(), 0.0);
            assert_eq!((*state).vector_work(1).charged(), 0.0);
        }
    }

    #[pg_test]
    fn mark_initialized_empty_supports_worker_view_and_rescan() {
        let size = ParallelScanState::size_of(&[0], false, false);
        unsafe {
            let state = pg_sys::palloc0(size).cast::<ParallelScanState>();
            (*state).create();
            assert!(!(*state).is_initialized());
            assert!(!(*state).is_serial_fallback());

            (*state).mark_initialized_empty();
            assert!((*state).is_initialized());
            assert!((*state).is_serial_fallback());
            assert!((*state).segment_view().is_empty());
            assert_eq!((*state).checkout_segment_for_source(0), None);
            assert!((*state).explain_data().workers.is_empty());

            (*state).reset();
            assert!((*state).segment_view().is_empty());

            (*state).mark_uninitialized();
            assert!(!(*state).is_initialized());
            assert!(!(*state).is_serial_fallback());
        }
    }

    /// A lazily checked-out scan decides each segment as it is claimed, so a participant never
    /// reads statistics for segments it does not own.
    #[pg_test]
    fn lazy_checkout_decides_only_claimed_segments() {
        let (index_rel, _heap) = segmented_index_fixture("lazy_claim_pruning", 4, false);
        let reader = SearchIndexReader::open(
            &index_rel,
            Arc::new(range_query("id", 11, 20)),
            false,
            MvccSatisfies::Snapshot,
        )
        .unwrap();
        let view = reader.segment_view_for_parallel_workers();
        assert_eq!(view.len(), 4);
        // Share only two of the four segments, so the other two are never claimed.
        let claimable_view = SegmentView::new(view.entries()[..2].to_vec());
        let claimable = claimable_view.ids().collect::<Vec<_>>();
        let state = test_support::parallel_state_for_view(claimable_view);

        STATS_OPENS.store(0, Relaxed);
        let hits = reader.search_lazy(state, None, 0).count();
        assert_eq!(
            STATS_OPENS.load(Relaxed),
            2,
            "only the two claimable segments are decided"
        );
        assert_eq!(
            hits,
            reader.search_segments(claimable.into_iter()).count(),
            "claimed candidates are searched exactly once"
        );
    }
}

#[cfg(test)]
mod segment_info_tests {
    use super::{SEGMENT_INFO_BYTES_PER_SEGMENT, copy_segment_info};
    use serde_json::{Map, Value};
    use tantivy::vector::{ProbeField, ProbeSummary, ProbeValue};

    fn insert_counter(fields: &mut Map<String, Value>, name: impl Into<String>) {
        fields.insert(name.into(), u64::MAX.into());
    }

    fn three_layer_vector_segment_info() -> Vec<u8> {
        let mut fields = Map::new();
        for name in [
            "candidates_scored",
            "layer0_eligible",
            "clusters_skipped_empty",
            "exact_rows",
            "scan_init_ns",
            "query_prep_ns",
            "routing_ns",
            "exact_scan_ns",
            "result_assembly_ns",
            "exact_fetch_ns",
            "exact_score_ns",
            "vectors_visited",
            "pruned_filter",
            "pruned_dead",
            "postings_row",
            "postings_skipped",
            "routing_visited_count",
            "routing_lists_scanned",
            "routing_approximate_scored",
            "routing_approximate_members_scored",
            "routing_approximate_pruned",
            "routing_exact_scored",
            "routing_exact_pruned",
            "routing_candidate_count",
            "segment_rows",
            "segment_clusters",
            "buffer_hits",
            "buffer_reads",
            "blocks_fetched",
            "exact_reads",
            "exact_bytes_read",
            "exact_storage_blocks",
            "located_matches",
            "located_absent",
            "located_clusters",
            "centroid_reads",
            "locate_ns",
            "locate_reads",
            "locate_bytes_read",
            "locate_storage_blocks",
            "centroid_ns",
            "centroid_bytes_read",
            "centroid_storage_blocks",
            "located_cap",
            "distinct_groups",
            "distinct_key_reads",
            "distinct_term_decodes",
            "distinct_key_read_ns",
        ] {
            insert_counter(&mut fields, name);
        }
        fields.insert(
            "access_path".to_string(),
            Value::String("Located".to_string()),
        );
        fields.insert(
            "routing_kind".to_string(),
            Value::String("quantized_stacked".to_string()),
        );
        fields.insert(
            "routing_mode".to_string(),
            Value::String("hierarchical".to_string()),
        );
        fields.insert("work_charged".to_string(), Value::from(f64::MAX));
        fields.insert(
            "termination".to_string(),
            Value::String("work_budget_exhausted".to_string()),
        );

        let mut stages = vec![
            "scan_init".to_string(),
            "query_prep".to_string(),
            "routing".to_string(),
            "exact_scan".to_string(),
            "exact_fetch".to_string(),
            "exact_score".to_string(),
            "locate".to_string(),
            "centroid".to_string(),
            "result_assembly".to_string(),
        ];
        for layer in 0..3 {
            insert_counter(&mut fields, format!("layer{layer}_scan_ns"));
            insert_counter(&mut fields, format!("layer{layer}_scored"));
            for suffix in [
                "reads",
                "bytes_read",
                "storage_blocks",
                "sign_word_fallbacks",
            ] {
                insert_counter(&mut fields, format!("layer{layer}_{suffix}"));
            }
            insert_counter(&mut fields, format!("layer{layer}_survivors"));
            for plan in [
                "sparse_clusters",
                "full_clusters",
                "exact_clusters",
                "exact_rows",
            ] {
                insert_counter(&mut fields, format!("layer{layer}_{plan}"));
            }
            insert_counter(&mut fields, format!("boundary{layer}_ns"));
            stages.push(format!("layer{layer}_scan"));
            stages.push(format!("boundary{layer}"));
        }
        for stage in stages {
            insert_counter(&mut fields, format!("{stage}_buffer_hits"));
            insert_counter(&mut fields, format!("{stage}_buffer_reads"));
        }

        for component in [
            "idx",
            "pos",
            "term",
            "store",
            "temp",
            "fast",
            "fieldnorm",
            "del",
            "vec",
            "centroids",
            "executor",
        ] {
            insert_counter(&mut fields, format!("io_{component}_buffer_hits"));
            insert_counter(&mut fields, format!("io_{component}_buffer_reads"));
            insert_counter(&mut fields, format!("scan_init_io_{component}_buffer_hits"));
            insert_counter(
                &mut fields,
                format!("scan_init_io_{component}_buffer_reads"),
            );
        }

        // A worker's slot carries the segment's JSON and its three-layer summary, with a distinct
        // search's fields.
        let mut summary = ProbeSummary::default();
        summary.ensure_layers(3);
        let distinct = [
            ("Time", "key_read", ProbeValue::Nanos(0)),
            ("Distinct", "groups", ProbeValue::Count(0)),
            ("Distinct", "key_reads", ProbeValue::Count(0)),
            ("Distinct", "term_decodes", ProbeValue::Count(0)),
        ]
        .map(|(group, name, value)| ProbeField {
            group,
            name: name.to_string(),
            value,
            detail: false,
        });
        let fields_of = summary.fields().into_iter().chain(distinct);
        let summary = ProbeSummary::from_fields(fields_of.map(|mut field| {
            field.value = match field.value {
                ProbeValue::Count(_) => ProbeValue::Count(u64::MAX),
                ProbeValue::Work(_) => ProbeValue::Work(f64::MAX),
                ProbeValue::Nanos(_) => ProbeValue::Nanos(u64::MAX),
            };
            field
        }));
        serde_json::to_vec(&serde_json::json!({
            "info": Value::Object(fields),
            "summary": summary,
        }))
        .unwrap()
    }

    #[test]
    fn segment_info_capacity_holds_three_layer_vector_telemetry() {
        let serialized = three_layer_vector_segment_info();
        assert!(serialized.len() > 1024, "fixture must cover the former cap");
        assert!(serialized.len() <= SEGMENT_INFO_BYTES_PER_SEGMENT);
    }

    #[test]
    fn segment_info_copy_rejects_oversize_without_mutating_the_slot() {
        let mut slot = vec![0xA5; SEGMENT_INFO_BYTES_PER_SEGMENT];
        let mut stored_len = 7;
        let exact = vec![0x3C; SEGMENT_INFO_BYTES_PER_SEGMENT];
        assert!(copy_segment_info(&mut slot, &mut stored_len, &exact));
        assert_eq!(stored_len as usize, SEGMENT_INFO_BYTES_PER_SEGMENT);
        assert_eq!(slot, exact);

        let before = slot.clone();
        let oversize = vec![0x7E; SEGMENT_INFO_BYTES_PER_SEGMENT + 1];
        assert!(!copy_segment_info(&mut slot, &mut stored_len, &oversize));
        assert_eq!(stored_len as usize, SEGMENT_INFO_BYTES_PER_SEGMENT);
        assert_eq!(slot, before);
    }
}

#[cfg(test)]
mod parallel_fallback_tests {
    use super::{ParallelScanPayload, ParallelScanState, SegmentView};

    fn zeroed_payload_storage(nsegments: usize) -> Vec<u128> {
        let size = std::mem::size_of::<ParallelScanPayload>()
            + ParallelScanState::payload_capacity_of(&[nsegments], false, false);
        assert!(std::mem::align_of::<ParallelScanPayload>() <= std::mem::align_of::<u128>());
        vec![0u128; size.div_ceil(std::mem::size_of::<u128>())]
    }

    fn as_payload(buf: &[u128]) -> &ParallelScanPayload {
        unsafe { &*buf.as_ptr().cast::<ParallelScanPayload>() }
    }

    fn as_payload_mut(buf: &mut [u128]) -> &mut ParallelScanPayload {
        unsafe { &mut *buf.as_mut_ptr().cast::<ParallelScanPayload>() }
    }

    #[test]
    fn empty_initialized_payload_yields_empty_segment_view_without_panicking() {
        let mut buf = zeroed_payload_storage(0);
        as_payload_mut(&mut buf).init(&[SegmentView::default()], false, false);
        assert!(as_payload(&buf).source_view(0).is_empty());
        assert!(as_payload(&buf).source_ids(0).is_empty());
        assert_eq!(as_payload(&buf).all_counts(), &[0]);
        assert!(as_payload(&buf).claims().is_empty());
        assert_eq!(as_payload_mut(&mut buf).remaining_by_source_mut(), &[0]);
    }

    #[test]
    fn empty_payload_fits_every_estimated_segment_budget() {
        let empty = ParallelScanState::size_of(&[0], false, false);
        for estimated in [0, 1, 256, u16::MAX as usize] {
            assert!(empty <= ParallelScanState::size_of(&[estimated], false, false));
        }
    }
}
