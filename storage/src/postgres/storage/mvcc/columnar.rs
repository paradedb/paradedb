// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Committed, blocks};
use anyhow::{Result, bail, ensure};
use std::ops::Range;
use std::sync::Arc;
use tantivy::columnar::column_index::OptionalIndex;
use tantivy::columnar::column_values::VecColumn;
use tantivy::columnar::{
    Cardinality, CodecType, Column, ColumnIndex, ColumnarReader, DynamicColumn,
};
#[cfg(test)]
use tantivy::columnar::{ColumnType, ColumnarWriter};
use tantivy::directory::{FileSlice, OwnedBytes};

// Keep pending batches small. Bound the document remapping table for sorted merges separately.
const BATCH_BYTES: usize = 256 * 1024;
pub const SEGMENT_ROWS: usize = BATCH_BYTES / size_of::<Committed>();
const MERGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SEGMENT_BYTES: usize = MERGE_BYTES * 2;

// One uncompressed key per 32 CTIDs limits point lookups to five compressed probes.
const SAMPLE_STRIDE: usize = 32;
const READER_BYTES: usize = 1024;

pub type Run = Arc<DeleteRun>;
#[derive(Debug)]
pub struct DeleteSegment {
    blocks: Option<OptionalIndex>,
    samples: Box<[u64]>,
    last: u64,
    ctids: Column<u64>,
    xmax: Column<u64>,
}

impl DeleteSegment {
    pub const MAX_ROWS: usize = MERGE_BYTES / size_of::<Committed>();
    pub const CTID: &str = "ctid";
    pub const XMAX: &str = "xmax";
    // Worker threads share readers. BlockwiseLinearV2 has a thread-locality requirement.
    pub const CODECS: &[CodecType] = &[CodecType::Bitpacked, CodecType::Linear];

    pub fn fast_fields(bytes: OwnedBytes) -> Result<OwnedBytes> {
        Ok(blocks::split(bytes)?.0)
    }

    pub fn append_summary(ctids: impl Iterator<Item = u64>, bytes: &mut Vec<u8>) -> Result<()> {
        blocks::append(ctids, bytes)
    }

    #[cfg(test)]
    pub fn write(
        rows: impl ExactSizeIterator<Item = Committed> + Clone,
        output: &mut Vec<u8>,
    ) -> Result<()> {
        let count = rows.len();
        ensure!(
            (1..=SEGMENT_ROWS).contains(&count),
            "invalid delete batch size"
        );
        let mut writer = ColumnarWriter::default();
        writer.record_column_type(Self::CTID, ColumnType::U64, false);
        writer.record_column_type(Self::XMAX, ColumnType::U64, false);
        for (doc, row) in rows.clone().enumerate() {
            writer.record_numerical(doc as u32, Self::CTID, row.ctid);
            writer.record_numerical(doc as u32, Self::XMAX, row.snapshot_xid);
        }
        writer.serialize(count as u32, None, Self::CODECS, &mut *output)?;
        blocks::append(rows.map(|row| row.ctid), output)
    }

    pub fn open(bytes: OwnedBytes) -> Result<Self> {
        ensure!(bytes.len() <= MAX_SEGMENT_BYTES, "oversized delete segment");
        let (columns, blocks) = blocks::split(bytes)?;
        let reader = ColumnarReader::open(FileSlice::new(Arc::new(columns)))?;
        ensure!(
            (1..=Self::MAX_ROWS as u32).contains(&reader.num_docs()),
            "invalid delete segment size"
        );
        let column = |name: &str| -> Result<Column<u64>> {
            if let [handle] = reader.read_columns(name)?.as_slice()
                && let [cardinality, codec, ..] = handle.file_slice().read_bytes()?.as_slice()
                && *cardinality == Cardinality::Full as u8
                && Self::CODECS.iter().any(|c| c.to_code() == *codec)
                && let DynamicColumn::U64(col) = handle.open()?
                && col.get_cardinality() == Cardinality::Full
                && col.num_docs() == reader.num_docs()
            {
                return Ok(col);
            }
            bail!("invalid delete segment column {name}")
        };
        Ok(Self::new(column(Self::CTID)?, column(Self::XMAX)?, blocks))
    }

    fn new(ctids: Column<u64>, xmax: Column<u64>, blocks: Option<OptionalIndex>) -> Self {
        Self {
            blocks,
            samples: (0..ctids.num_docs())
                .step_by(SAMPLE_STRIDE)
                .map(|doc| ctids.values.get_val(doc))
                .collect(),
            last: ctids.values.get_val(ctids.num_docs() - 1),
            ctids,
            xmax,
        }
    }

    fn lower_bound(&self, ctid: u64) -> u32 {
        let end = self.samples.partition_point(|&v| v < ctid) * SAMPLE_STRIDE;
        let mut lo = end.saturating_sub(SAMPLE_STRIDE) as u32;
        let mut hi = (end as u32).min(self.ctids.num_docs());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.ctids.values.get_val(mid) < ctid {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn row(&self, doc: u32) -> Committed {
        Committed {
            ctid: self.ctids.values.get_val(doc),
            snapshot_xid: self.xmax.values.get_val(doc),
        }
    }

    pub fn into_rows(self) -> impl Iterator<Item = Committed> {
        (0..self.ctids.num_docs()).map(move |doc| self.row(doc))
    }
}

#[derive(Debug, Default)]
pub struct DeleteRun {
    segments: Vec<DeleteSegment>,
}

impl From<&[Committed]> for DeleteRun {
    fn from(rows: &[Committed]) -> Self {
        let column = |values: Vec<u64>| Column {
            index: ColumnIndex::Full,
            values: Arc::new(VecColumn::from(values)),
        };
        let segments: Vec<_> = rows
            .chunks(SEGMENT_ROWS)
            .map(|batch| {
                let (ctids, xmax) = batch.iter().map(|r| (r.ctid, r.snapshot_xid)).unzip();
                let mut bytes = Vec::new();
                blocks::encode(batch.iter().map(|r| r.ctid), &mut bytes)
                    .expect("encoding pending block summary");
                let blocks =
                    blocks::open(OwnedBytes::new(bytes)).expect("opening pending block summary");
                DeleteSegment::new(column(ctids), column(xmax), blocks)
            })
            .collect();
        Self::from(segments)
    }
}

impl DeleteRun {
    pub fn cache_bytes(rows: usize, encoded: usize) -> usize {
        encoded
            + rows.div_ceil(SAMPLE_STRIDE) * size_of::<u64>()
            + rows.div_ceil(SEGMENT_ROWS)
                * (size_of::<DeleteSegment>() + READER_BYTES + blocks::METADATA_BYTES)
    }

    fn segments_from(&self, ctid: u64) -> &[DeleteSegment] {
        let start = self.segments.partition_point(|s| s.last < ctid);
        &self.segments[start..]
    }

    pub(super) fn blocks(&self, span: Range<u32>) -> Option<impl Iterator<Item = u32> + '_> {
        let segments = self.segments_from(u64::from(span.start) << u16::BITS);
        let end = segments.partition_point(|s| s.samples[0] >> u16::BITS < u64::from(span.end));
        let segments = &segments[..end];
        if segments.iter().any(|s| s.blocks.is_none()) {
            return None;
        }
        Some(
            segments
                .iter()
                .flat_map(|s| {
                    let first = (s.samples[0] >> u16::BITS) as u32;
                    s.blocks
                        .iter()
                        .flat_map(|index| index.iter_non_null_docs())
                        .map(move |offset| first + offset)
                })
                .skip_while(move |&block| block < span.start)
                .take_while(move |&block| block < span.end),
        )
    }

    pub(super) fn lookup(&self, ctid: u64) -> Option<u64> {
        let segment = self.segments_from(ctid).first()?;
        if ctid < segment.samples[0] {
            return None;
        }
        let doc = segment.lower_bound(ctid);
        (segment.ctids.values.get_val(doc) == ctid).then(|| segment.xmax.values.get_val(doc))
    }

    pub(super) fn range(&self, first: u64, last: u64) -> impl Iterator<Item = Committed> + '_ {
        self.segments_from(first)
            .iter()
            .take_while(move |s| s.samples[0] <= last)
            .flat_map(move |s| {
                let start = if first <= s.samples[0] {
                    0
                } else {
                    s.lower_bound(first)
                };
                (start..s.ctids.num_docs()).map(|doc| s.row(doc))
            })
            .take_while(move |row| row.ctid <= last)
    }
}

impl From<Vec<DeleteSegment>> for DeleteRun {
    fn from(segments: Vec<DeleteSegment>) -> Self {
        Self { segments }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of_val;

    #[test]
    fn block_summary_round_trips_sparse_and_dense_blocks() -> Result<()> {
        let first = u32::MAX - 2 * (1 << u16::BITS);
        let last = first + (1 << u16::BITS);
        let rows: Vec<_> = (first..first + 8192)
            .chain([last, last])
            .enumerate()
            .map(|(i, block)| Committed {
                ctid: (u64::from(block) << u16::BITS) | (1 + (i % 2) as u64),
                snapshot_xid: 7,
            })
            .collect();
        let mut bytes = Vec::new();
        DeleteSegment::write(rows.iter().copied(), &mut bytes)?;
        let bytes = OwnedBytes::new(bytes);
        let (legacy, _) = blocks::split(bytes.clone())?;
        let stored = DeleteRun::from(vec![DeleteSegment::open(bytes)?]);
        for run in [stored, DeleteRun::from(rows.as_slice())] {
            assert!(run.blocks(first..last).unwrap().eq(first..first + 8192));
            assert!(run.blocks(last..u32::MAX).unwrap().eq([last]));
        }
        let run = DeleteRun::from(vec![DeleteSegment::open(legacy)?]);
        assert!(run.blocks(first..last).is_none());
        assert!(run.blocks(0..first).unwrap().next().is_none());
        assert_eq!(run.lookup(rows[0].ctid), Some(7));
        Ok(())
    }

    #[test]
    fn widely_scattered_deletes_fall_back_to_exact_lookups() -> Result<()> {
        let rows = [1, u64::from(u32::MAX - 1) << u16::BITS].map(|ctid| Committed {
            ctid,
            snapshot_xid: 7,
        });
        let mut bytes = Vec::new();
        DeleteSegment::write(rows.iter().copied(), &mut bytes)?;
        let run = DeleteRun::from(vec![DeleteSegment::open(OwnedBytes::new(bytes))?]);
        assert!(run.blocks(0..u32::MAX).is_none());
        assert_eq!(run.lookup(rows[1].ctid), Some(7));
        Ok(())
    }

    #[test]
    fn compressed_segments_round_trip_and_seek_across_boundaries() -> Result<()> {
        let mut rows: Vec<_> = (0..SEGMENT_ROWS * 2)
            .map(|n| Committed {
                ctid: n as u64 * 3,
                snapshot_xid: (1 << u32::BITS) + (n % 7) as u64,
            })
            .collect();
        rows.push(Committed {
            ctid: u64::MAX,
            snapshot_xid: u64::MAX,
        });
        let original: Run = DeleteRun::from(rows.as_slice()).into();
        assert!(original.range(0, u64::MAX).eq(rows.iter().copied()));
        assert_eq!(
            original.lookup(rows[SEGMENT_ROWS].ctid),
            Some(rows[SEGMENT_ROWS].snapshot_xid)
        );
        let mut segments = Vec::new();
        let mut size = 0;
        for batch in rows.chunks(SEGMENT_ROWS) {
            let mut bytes = Vec::new();
            DeleteSegment::write(batch.iter().copied(), &mut bytes)?;
            size += bytes.len();
            segments.push(DeleteSegment::open(OwnedBytes::new(bytes))?);
        }
        assert!(size < size_of_val(rows.as_slice()));
        let run = DeleteRun::from(segments);
        assert!(run.range(0, u64::MAX).eq(rows.iter().copied()));
        for row in &rows {
            assert_eq!(run.lookup(row.ctid), Some(row.snapshot_xid));
            if row.ctid > 0 {
                assert_eq!(run.lookup(row.ctid - 1), None);
            }
        }
        let first = rows[SEGMENT_ROWS - 1].ctid;
        let last = rows[SEGMENT_ROWS].ctid;
        assert!(
            run.range(first, last)
                .eq(rows[SEGMENT_ROWS - 1..=SEGMENT_ROWS].iter().copied())
        );
        assert!(run.range(first + 1, last - 1).next().is_none());
        assert!(run.range(last, first).next().is_none());
        assert!(run.range(u64::MAX, u64::MAX).eq(rows.last().copied()));
        Ok(())
    }
}
