// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::columnar::{DeleteRun, DeleteSegment, MAX_SEGMENT_BYTES, SEGMENT_ROWS};
use super::{
    BlockNumber, Committed, LinkedBytesList, LinkedList, PgSearchRelation, block_number_is_valid,
    bm25_max_free_space, records,
};
use pgrx::check_for_interrupts;
use std::io::Write;
use std::iter;
use tantivy::directory::OwnedBytes;
use tantivy::index::{SegmentId, SegmentMetaInventory};
use tantivy::merge_policy::{LogMergePolicy, MergePolicy};

// The original root stored a row count at offset 8. Preserve the layout and
// tag byte lengths so that pre-upgrade runs can be merged incrementally.
const COLUMNAR: u64 = 1 << (u64::BITS - 1);

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct RunRef {
    pub block: BlockNumber,
    rows: u32,
    len: u64,
}

impl RunRef {
    pub fn cache_bytes(self) -> usize {
        DeleteRun::cache_bytes(self.rows() as usize, self.bytes())
    }

    fn bytes(self) -> usize {
        if self.len & COLUMNAR == 0 {
            self.len as usize * size_of::<Committed>()
        } else {
            (self.len & !COLUMNAR) as usize
        }
    }

    fn rows(self) -> u32 {
        if self.len & COLUMNAR == 0 {
            u32::try_from(self.len).unwrap_or(u32::MAX)
        } else {
            self.rows
        }
    }

    fn segments(self, list: LinkedBytesList) -> impl Iterator<Item = DeleteSegment> {
        let end = self.bytes();
        let list = list.with_length(end);
        let mut offset = 0;
        iter::from_fn(move || {
            if offset == end {
                return None;
            }
            check_for_interrupts();
            let start = offset + size_of::<u32>();
            assert!(start <= end, "truncated delete segment header");
            let len = unsafe { list.get_bytes_range(offset..start) }.read_u32() as usize;
            offset = start + len;
            assert!(
                (1..=MAX_SEGMENT_BYTES).contains(&len) && offset <= end,
                "invalid delete segment length"
            );
            let bytes = unsafe { list.get_bytes_range(start..offset) };
            // A single-page slice may point directly into shared buffers.
            let owned = if len <= bm25_max_free_space() {
                OwnedBytes::new(bytes.to_vec())
            } else {
                bytes
            };
            Some(DeleteSegment::open(owned).expect("reading delete segment"))
        })
    }

    pub fn load(self, index: &PgSearchRelation, list: LinkedBytesList) -> DeleteRun {
        if self.len & COLUMNAR == 0 {
            let (first, _header) = list.get_start_blockno();
            let entries: Vec<_> = records::<Committed>(index, first).collect();
            return DeleteRun::from(entries.as_slice());
        }
        DeleteRun::from(self.segments(list).collect::<Vec<_>>())
    }

    pub fn read(self, index: &PgSearchRelation) -> Box<dyn Iterator<Item = Committed>> {
        let list = LinkedBytesList::open(index, self.block);
        if self.len & COLUMNAR == 0 {
            let (first, _header) = list.get_start_blockno();
            return Box::new(records(index, first));
        }
        Box::new(self.segments(list).flat_map(DeleteSegment::into_rows))
    }

    pub fn write(index: &PgSearchRelation, mut entries: impl Iterator<Item = Committed>) -> Self {
        let mut batch = Vec::with_capacity(SEGMENT_ROWS);
        batch.extend(entries.by_ref().take(SEGMENT_ROWS));
        if batch.is_empty() {
            return Self::default();
        }
        let mut writer = LinkedBytesList::create_with_fsm(index).writer();
        let block = writer.header_blockno();
        let mut rows = 0u32;
        const HEADER: usize = size_of::<u32>();
        let mut frame = Vec::new();
        let mut len = COLUMNAR;
        while !batch.is_empty() {
            check_for_interrupts();
            frame.clear();
            frame.resize(HEADER, 0);
            DeleteSegment::write(batch.iter().copied(), &mut frame)
                .expect("encoding delete segment");
            let size = u32::try_from(frame.len() - HEADER).unwrap();
            frame[..HEADER].copy_from_slice(&size.to_le_bytes());
            writer.write_all(&frame).expect("writing delete segment");
            len += frame.len() as u64;
            rows = rows.saturating_add(batch.len() as u32);
            batch.clear();
            batch.extend(entries.by_ref().take(SEGMENT_ROWS));
        }
        writer
            .finalize_and_write()
            .expect("publishing committed deletes");
        Self { block, rows, len }
    }
}

fn segment_id(block: BlockNumber) -> SegmentId {
    SegmentId::from_bytes(u128::from(block).to_le_bytes())
}

// Plan all levels before writing, so even a cascading merge writes its output once.
pub(super) fn merge_inputs(slots: &mut [RunRef], mut rows: u32) -> Vec<RunRef> {
    const MIN_MERGE_INPUTS: usize = 2;
    let inventory = SegmentMetaInventory::default();
    let incoming = segment_id(0);
    let mut policy = LogMergePolicy::default();
    policy.set_min_num_segments(MIN_MERGE_INPUTS);
    policy.set_min_layer_size(1);
    policy.set_max_docs_before_merge(usize::MAX);
    let mut inputs = Vec::new();
    loop {
        let mut segments: Vec<_> = slots
            .iter()
            .filter(|s| block_number_is_valid(s.block))
            .map(|s| inventory.new_segment_meta(segment_id(s.block), s.rows()))
            .collect();
        segments.push(inventory.new_segment_meta(incoming, rows));
        let candidate = policy
            .compute_merge_candidates(None, &segments)
            .into_iter()
            .find(|group| group.0.contains(&incoming));
        let Some(group) = candidate else {
            if segments.len() > slots.len() {
                let smallest = slots.iter_mut().min_by_key(|s| s.rows()).unwrap();
                inputs.push(std::mem::take(smallest));
            }
            return inputs;
        };
        for slot in slots
            .iter_mut()
            .filter(|s| block_number_is_valid(s.block) && group.0.contains(&segment_id(s.block)))
        {
            rows = rows.saturating_add(slot.rows());
            inputs.push(std::mem::take(slot));
        }
    }
}
