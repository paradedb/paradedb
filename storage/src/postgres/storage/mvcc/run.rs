// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::Root;
use super::columnar::{DeleteRun, DeleteSegment, MAX_SEGMENT_BYTES, SEGMENT_ROWS};
use super::{
    BlockNumber, Committed, LinkedBytesList, LinkedList, PgSearchRelation, block_number_is_valid,
    bm25_max_free_space, records,
};
use anyhow::{Result, ensure};
use bytemuck::{Pod, Zeroable, cast_slice, pod_read_unaligned};
use pgrx::check_for_interrupts;
use std::io::Write;
use std::iter;
use tantivy::directory::OwnedBytes;
use tantivy::index::SegmentId;
use tantivy::merge_policy::{LogMergePolicy, MergePolicy};
use tantivy::{Index, Segment};

mod segment;

// The original root stored a row count at offset 8. Preserve the layout and
// tag byte lengths so that pre-upgrade runs can be merged incrementally.
const COLUMNAR: u64 = 1 << (u64::BITS - 1);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Pod, Zeroable)]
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

    fn frames(self, list: LinkedBytesList) -> impl Iterator<Item = OwnedBytes> {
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
            Some(owned)
        })
    }

    fn segments(self, list: LinkedBytesList) -> impl Iterator<Item = DeleteSegment> {
        self.frames(list)
            .map(|bytes| DeleteSegment::open(bytes).expect("reading delete segment"))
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

    fn stage(self, index: &PgSearchRelation, target: &Index) -> Result<Vec<Segment>> {
        if self.len & COLUMNAR == 0 {
            let mut rows = self.read(index);
            let mut segments = Vec::new();
            loop {
                let batch: Vec<_> = rows.by_ref().take(SEGMENT_ROWS).collect();
                if batch.is_empty() {
                    break;
                }
                segments.push(segment::build(target, &batch)?);
            }
            return Ok(segments);
        }
        self.frames(LinkedBytesList::open(index, self.block))
            .map(|bytes| segment::restore(target, bytes))
            .collect()
    }

    fn persist(index: &PgSearchRelation, segment: &Segment) -> Result<Self> {
        let bytes = segment::encode(segment)?;
        ensure!(bytes.len() <= MAX_SEGMENT_BYTES, "oversized xmax segment");
        let mut writer = LinkedBytesList::create_with_fsm(index).writer();
        let block = writer.header_blockno();
        let size = u32::try_from(bytes.len())?;
        writer.write_all(&size.to_le_bytes())?;
        writer.write_all(&bytes)?;
        writer.finalize_and_write()?;
        Ok(Self {
            block,
            rows: segment.meta().num_docs(),
            len: COLUMNAR | (size_of::<u32>() + bytes.len()) as u64,
        })
    }

    fn id(self) -> SegmentId {
        SegmentId::from_bytes(u128::from(self.block).to_le_bytes())
    }
}

// Older roots contain only inline descriptors. Spill a large catalog as one
// immutable list, published and reclaimed with the same root as the segments.
const CATALOG: u64 = u64::MAX;

impl Root {
    pub(super) fn segments(&self, index: &PgSearchRelation) -> Vec<RunRef> {
        let head = self.runs[0];
        if head.len == CATALOG {
            let bytes = unsafe { LinkedBytesList::open(index, head.block).read_all() };
            assert_eq!(bytes.len(), head.rows as usize * size_of::<RunRef>());
            return bytes
                .as_chunks::<{ size_of::<RunRef>() }>()
                .0
                .iter()
                .map(|bytes| pod_read_unaligned(bytes))
                .collect();
        }
        self.runs
            .iter()
            .copied()
            .filter(|s| block_number_is_valid(s.block))
            .collect()
    }

    pub(super) fn replace(
        &mut self,
        index: &PgSearchRelation,
        entries: &[RunRef],
        mut retired: Vec<BlockNumber>,
    ) -> Result<Vec<BlockNumber>> {
        if self.runs[0].len == CATALOG {
            retired.push(self.runs[0].block);
        }
        self.runs.fill(RunRef::default());
        if entries.len() <= self.runs.len() {
            self.runs[..entries.len()].copy_from_slice(entries);
        } else {
            let mut writer = LinkedBytesList::create_with_fsm(index).writer();
            let block = writer.header_blockno();
            writer.write_all(cast_slice(entries))?;
            writer.finalize_and_write()?;
            self.runs[0] = RunRef {
                block,
                rows: u32::try_from(entries.len())?,
                len: CATALOG,
            };
        }
        Ok(retired)
    }

    pub(super) fn insert(
        &mut self,
        index: &PgSearchRelation,
        rows: &[Committed],
    ) -> Result<Vec<BlockNumber>> {
        let target = segment::create()?;
        let incoming = segment::build(&target, rows)?;
        let mut entries = self.segments(index);
        let mut policy = LogMergePolicy::default();
        const MIN_INPUTS: usize = 2;
        policy.set_min_num_segments(MIN_INPUTS);
        policy.set_min_layer_size(1);
        policy.set_max_docs_before_merge(DeleteSegment::MAX_ROWS / MIN_INPUTS);

        // Plan cascading candidates before writing so each input is read once.
        let mut output = incoming.meta().clone();
        let mut inputs = vec![incoming];
        let mut retired = Vec::new();
        loop {
            let mut metas: Vec<_> = entries
                .iter()
                .map(|s| target.new_segment_meta(s.id(), s.rows()))
                .collect();
            metas.push(output.clone());
            let Some(group) = policy
                .compute_merge_candidates(None, &metas)
                .into_iter()
                .find(|c| c.0.contains(&output.id()))
            else {
                break;
            };
            let mut count = output.num_docs() as usize;
            for entry in &entries {
                if group.0.contains(&entry.id())
                    && count + entry.rows() as usize <= DeleteSegment::MAX_ROWS
                {
                    count += entry.rows() as usize;
                    inputs.extend(entry.stage(index, &target)?);
                    retired.push(entry.block);
                }
            }
            ensure!(
                count > output.num_docs() as usize,
                "empty xmax merge candidate"
            );
            entries.retain(|entry| !retired.contains(&entry.block));
            output = target.new_segment_meta(output.id(), count as u32);
        }
        let output = if inputs.len() == 1 {
            inputs.pop().unwrap()
        } else {
            segment::merge(&target, &inputs, vec![None; inputs.len()])?
        };
        if let Some(output) = segment::retain(output, |_| false)? {
            entries.push(RunRef::persist(index, &output)?);
        }
        self.replace(index, &entries, retired)
    }

    pub(super) fn prune(
        &mut self,
        index: &PgSearchRelation,
        dead: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Vec<BlockNumber>> {
        let mut retired = Vec::new();
        let mut entries = Vec::new();
        for entry in self.segments(index) {
            if !entry.read(index).any(|row| dead(row.ctid)) {
                entries.push(entry);
                continue;
            }
            let target = segment::create()?;
            for input in entry.stage(index, &target)? {
                if let Some(output) = segment::retain(input, &mut *dead)? {
                    entries.push(RunRef::persist(index, &output)?);
                }
            }
            retired.push(entry.block);
        }
        if retired.is_empty() {
            return Ok(retired);
        }
        self.replace(index, &entries, retired)
    }
}
