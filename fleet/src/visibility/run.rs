// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Committed, blocks};
use anyhow::{Error, Result, bail, ensure};
use blake3::Hasher;
use serde::{Deserialize, Serialize, Serializer};
use serde_bytes::ByteBuf;
use std::ops::Range;
use std::panic::catch_unwind;
use std::sync::{Arc, OnceLock};
use tantivy::columnar::column_index::OptionalIndex;
use tantivy::columnar::column_values::VecColumn;
use tantivy::columnar::{
    Cardinality, CodecType, Column, ColumnIndex, ColumnType, ColumnarReader, ColumnarWriter,
    DynamicColumn,
};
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
pub type RunId = [u8; 32];

#[derive(Debug, Deserialize)]
#[serde(try_from = "ByteBuf")]
pub struct DeleteSegment {
    bytes: OnceLock<OwnedBytes>,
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

    pub fn append_summary(ctids: impl Iterator<Item = u64>, bytes: &mut Vec<u8>) -> Result<()> {
        blocks::append(ctids, bytes)
    }

    pub fn write(
        rows: impl ExactSizeIterator<Item = Committed> + Clone,
        output: &mut Vec<u8>,
    ) -> Result<()> {
        let count = rows.len();
        ensure!(
            (1..=Self::MAX_ROWS).contains(&count),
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
        let (columns, blocks) = blocks::split(bytes.clone())?;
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
        Ok(Self::new(
            column(Self::CTID)?,
            column(Self::XMAX)?,
            blocks,
            OnceLock::from(bytes),
        ))
    }

    fn new(
        ctids: Column<u64>,
        xmax: Column<u64>,
        blocks: Option<OptionalIndex>,
        bytes: OnceLock<OwnedBytes>,
    ) -> Self {
        Self {
            bytes,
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

    fn encoded(&self) -> &[u8] {
        self.bytes.get_or_init(|| {
            let rows = (0..self.ctids.num_docs()).map(|doc| self.row(doc));
            let mut bytes = Vec::new();
            Self::write(rows, &mut bytes).expect("encoding pending deletes");
            OwnedBytes::new(bytes)
        })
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

impl Serialize for DeleteSegment {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.encoded())
    }
}

impl TryFrom<ByteBuf> for DeleteSegment {
    type Error = Error;

    fn try_from(bytes: ByteBuf) -> Result<Self> {
        catch_unwind(|| {
            let segment = Self::open(OwnedBytes::new(bytes.into_vec()))?;
            if let Some(index) = &segment.blocks {
                let first = segment.samples[0] >> u16::BITS;
                let mut previous = None;
                let blocks = segment
                    .ctids
                    .values
                    .iter()
                    .map(|ctid| ctid >> u16::BITS)
                    .filter(|&block| previous.replace(block) != Some(block));
                ensure!(
                    blocks.eq(index
                        .iter_non_null_docs()
                        .map(|offset| first + u64::from(offset))),
                    "delete block summary disagrees with CTIDs"
                );
            }
            Ok(segment)
        })
        .map_err(|_| Error::msg("malformed delete segment"))?
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DeleteRun {
    segments: Vec<DeleteSegment>,
    #[serde(skip)]
    id: OnceLock<RunId>,
}

// Pending rows are already in memory. Only a remote search needs their serialized form.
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
                DeleteSegment::new(column(ctids), column(xmax), blocks, OnceLock::new())
            })
            .collect();
        Self::from(segments)
    }
}

impl DeleteRun {
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    pub(crate) fn row_upper_bound(&self) -> usize {
        self.segments.split_last().map_or(0, |(last, rest)| {
            rest.len() * SEGMENT_ROWS + last.ctids.num_docs() as usize
        })
    }

    pub fn encoded_bytes(&self) -> usize {
        self.segments.iter().map(|s| s.encoded().len()).sum()
    }

    pub fn cache_bytes(rows: usize, encoded: usize) -> usize {
        encoded
            + rows.div_ceil(SAMPLE_STRIDE) * size_of::<u64>()
            + rows.div_ceil(SEGMENT_ROWS)
                * (size_of::<DeleteSegment>() + READER_BYTES + blocks::METADATA_BYTES)
    }

    pub fn memory_usage(&self) -> usize {
        self.segments
            .iter()
            .map(|s| Self::cache_bytes(s.ctids.num_docs() as usize, s.encoded().len()))
            .sum()
    }

    pub fn is_sorted(&self) -> bool {
        self.segments
            .iter()
            .flat_map(|s| s.ctids.values.iter())
            .is_sorted_by(|a, b| a < b)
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
        Self {
            segments,
            id: OnceLock::new(),
        }
    }
}

impl PartialEq for DeleteRun {
    fn eq(&self, other: &Self) -> bool {
        self.segments
            .iter()
            .map(DeleteSegment::encoded)
            .eq(other.segments.iter().map(DeleteSegment::encoded))
    }
}

pub fn run_id(run: &Run) -> RunId {
    *run.id.get_or_init(|| {
        let mut hash = Hasher::new();
        for segment in &run.segments {
            let bytes = segment.encoded();
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        *hash.finalize().as_bytes()
    })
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
        assert!(original.segments.iter().all(|s| s.bytes.get().is_none()));
        let wire = postcard::to_allocvec(&original)?;
        assert!(wire.len() < size_of_val(rows.as_slice()));
        let run: Run = postcard::from_bytes(&wire)?;
        assert_eq!(run_id(&run), run_id(&original));
        assert!(run.is_sorted());
        assert_eq!(
            run.memory_usage(),
            DeleteRun::cache_bytes(rows.len(), run.encoded_bytes())
        );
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

    #[test]
    fn merged_segment_larger_than_a_pending_batch_round_trips() -> Result<()> {
        let count = SEGMENT_ROWS + 1;
        let rows = (0..count).map(|n| Committed {
            ctid: (n as u64) << u16::BITS,
            snapshot_xid: 7,
        });
        let mut bytes = Vec::new();
        DeleteSegment::write(rows.clone(), &mut bytes)?;
        let run = DeleteRun::from(vec![DeleteSegment::open(OwnedBytes::new(bytes))?]);
        let encoded = postcard::to_allocvec(&run)?;
        let decoded: DeleteRun = postcard::from_bytes(&encoded)?;
        assert!(decoded.range(0, u64::MAX).eq(rows));
        Ok(())
    }

    #[test]
    fn reject_invalid_or_misordered_deletes() -> Result<()> {
        let row = Committed {
            ctid: 3,
            snapshot_xid: 10,
        };
        let mut rows = vec![row; SEGMENT_ROWS + 1];
        for (n, row) in rows.iter_mut().enumerate() {
            row.ctid = n as u64;
        }
        rows[SEGMENT_ROWS].ctid = 0;
        assert!(!DeleteRun::from(rows.as_slice()).is_sorted());
        assert!(DeleteSegment::try_from(ByteBuf::from(vec![0u8; 1])).is_err());
        let mut bytes = Vec::new();
        DeleteSegment::write(rows[..1].iter().copied(), &mut bytes)?;
        let (columns, _) = blocks::split(OwnedBytes::new(bytes.clone()))?;
        let mut mismatched = columns.to_vec();
        blocks::append([1, 1 << u16::BITS].into_iter(), &mut mismatched)?;
        assert!(DeleteSegment::try_from(ByteBuf::from(mismatched)).is_err());
        bytes.pop();
        assert!(DeleteSegment::try_from(ByteBuf::from(bytes)).is_err());
        Ok(())
    }
}
