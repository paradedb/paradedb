// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Query-time reader for the `.ctid_map` component written by `storage::index::ctid_map`.

use std::ops::Range;

use anyhow::{Context, bail};
use pgrx::pg_sys::{BlockNumber, InvalidBlockNumber};
use tantivy::DocId;
use tantivy::columnar::column_index::Set;
use tantivy::columnar::{Cardinality, Column, ColumnIndex, open_column_u64};
use tantivy::directory::error::OpenReadError;
use tantivy::directory::{CompositeFile, FileSlice};
use tantivy::index::SegmentReader;

use crate::api::CTID_FIELD_NAME;
use crate::index::reader::index::SearchIndexReader;

pub use storage::index::ctid_map::{COLUMN_VERSION, component, register, write};

pub struct BlockToDocIdMap {
    first_block: BlockNumber,
    last_block: BlockNumber,
    num_docs: u32,
    file: FileSlice,
    values: Option<Column<u64>>,
}

impl BlockToDocIdMap {
    /// Opens the optional component, reusing CTID statistics for its block bounds.
    pub fn open(segment: &SegmentReader) -> anyhow::Result<Option<Self>> {
        let slice = match segment.open_read(component()) {
            Ok(slice) => slice,
            Err(OpenReadError::FileDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let file = CompositeFile::open(&slice)?;
        let field = segment.schema().get_field(CTID_FIELD_NAME)?;
        let Some(file) = file.open_read(field) else {
            return Ok(None);
        };
        let Some(blocks) = SearchIndexReader::block_bounds(segment)? else {
            return Ok(None);
        };
        let first_block = *blocks.start();
        let last_block = *blocks.end();
        let num_docs = segment.max_doc();
        if num_docs == 0 || first_block > last_block || last_block == InvalidBlockNumber {
            bail!("invalid heap-block boundaries");
        }
        Ok(Some(Self {
            first_block,
            last_block,
            num_docs,
            file,
            values: None,
        }))
    }

    /// Returns the heap-block span covered by the boundary column.
    pub fn block_range(&self) -> Range<BlockNumber> {
        self.first_block..self.last_block + 1
    }

    /// Given ranges of dirty heap blocks, returns the document ID ranges they map to.
    pub fn doc_id_ranges_for_blocks(
        &mut self,
        block_ranges: &[Range<BlockNumber>],
    ) -> anyhow::Result<Vec<Range<DocId>>> {
        let mut ranges: Vec<Range<DocId>> = Vec::with_capacity(block_ranges.len());
        let blocks: Vec<_> = block_ranges
            .iter()
            .flat_map(|blocks| [blocks.start, blocks.end])
            .collect();
        let boundaries = self.boundaries(&blocks)?;
        for pair in boundaries.as_chunks::<2>().0 {
            let [start, end] = [pair[0], pair[1]];
            if start > end || end > self.num_docs {
                bail!("invalid heap-block boundaries");
            }
            if start == end {
                continue;
            }
            if let Some(last) = ranges.last_mut().filter(|last| last.end == start) {
                last.end = end;
            } else {
                ranges.push(start..end);
            }
        }
        Ok(ranges)
    }

    /// Given sorted block numbers, returns the starting doc ID of each block.
    fn boundaries(&mut self, blocks: &[BlockNumber]) -> anyhow::Result<Vec<DocId>> {
        debug_assert!(blocks.is_sorted());
        if blocks.is_empty() {
            return Ok(Vec::new());
        }
        if self.values.is_none() {
            let values = open_column_u64(self.file.clone(), COLUMN_VERSION)?;
            let count = u64::from(self.last_block) - u64::from(self.first_block) + 2;
            if values.get_cardinality() == Cardinality::Multivalued
                || u64::from(values.num_docs()) != count
                || !values.index.has_value(values.num_docs() - 1)
                || values.max_value() > u64::from(self.num_docs)
            {
                bail!("invalid heap-block boundaries");
            }
            self.values = Some(values);
        }
        let values = self.values.as_ref().unwrap();
        blocks
            .iter()
            .map(|&block| {
                let row = block
                    .checked_sub(self.first_block)
                    .context("block precedes the segment block range")?;
                if row >= values.num_docs() {
                    bail!("invalid heap-block boundaries");
                }
                let rank = match &values.index {
                    ColumnIndex::Optional(index) => index.rank(row),
                    _ => row,
                };
                Ok(values.values.get_val(rank) as DocId)
            })
            .collect()
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::slice;

    use pgrx::pg_test;
    use tantivy::columnar::column_values::CodecType;
    use tantivy::columnar::{ColumnType, ColumnarWriter};
    use tantivy::directory::{CompositeWrite, RamDirectory, TerminatingWrite};
    use tantivy::index::{IndexSortByField, Order, SegmentComponent};
    use tantivy::schema::{FAST, Schema};
    use tantivy::{Index, IndexSettings};

    use super::*;

    #[pg_test]
    fn nullable_ctid_map_boundaries() {
        let block_size = 65_536;
        for blocks in [
            vec![10, 10, 10],
            vec![10, 10, 11, 11, 12],
            (10..1035).collect(),
            vec![10, 10, 11, 11, 11, 15, 15],
            vec![
                10,
                10 + block_size - 1,
                10 + block_size,
                10 + block_size * 3 + 2,
            ],
            vec![10, 10 + block_size - 2],
            (10..10 + block_size + 4)
                .filter(|block| block % 101 != 0)
                .collect(),
            vec![InvalidBlockNumber - 2, InvalidBlockNumber - 1],
            vec![0, InvalidBlockNumber - 1],
        ] {
            for descending in [false, true] {
                let mut schema = Schema::builder();
                let field = schema.add_u64_field(CTID_FIELD_NAME, FAST);
                let index = Index::create(
                    RamDirectory::create(),
                    schema.build(),
                    IndexSettings {
                        sort_by_field: Some(IndexSortByField {
                            field: CTID_FIELD_NAME.into(),
                            order: if descending { Order::Desc } else { Order::Asc },
                        }),
                        ..IndexSettings::default()
                    },
                )
                .unwrap();
                let segment = index.new_segment();
                let mut writer = ColumnarWriter::default();
                writer.record_column_type(CTID_FIELD_NAME, ColumnType::U64, false);
                for doc in 0..blocks.len() {
                    let block = blocks[if descending {
                        blocks.len() - doc - 1
                    } else {
                        doc
                    }];
                    writer.record_numerical(
                        doc as DocId,
                        CTID_FIELD_NAME,
                        (u64::from(block) << 16) | 1,
                    );
                }
                let mut fast = segment.open_write(SegmentComponent::FastFields).unwrap();
                writer
                    .serialize(
                        blocks.len() as DocId,
                        None,
                        &[CodecType::BlockwiseLinearV2],
                        &mut fast,
                    )
                    .unwrap();
                fast.terminate().unwrap();
                let first_block = blocks[0];
                let last_block = *blocks.last().unwrap();
                let mut output = CompositeWrite::wrap(segment.open_write(component()).unwrap());
                write(&segment, &mut output).unwrap();
                output.close().unwrap();
                let file = CompositeFile::open(&segment.open_read(component()).unwrap()).unwrap();
                if u64::from(last_block) - u64::from(first_block) + 2 > u64::from(u32::MAX) {
                    assert!(file.open_read(field).is_none());
                    continue;
                }
                let mut map = BlockToDocIdMap {
                    first_block,
                    last_block,
                    num_docs: blocks.len() as DocId,
                    file: file.open_read(field).unwrap(),
                    values: None,
                };
                let requested: Vec<_> = (first_block..=last_block + 1).collect();
                let expected: Vec<_> = requested
                    .iter()
                    .map(|block| blocks.partition_point(|present| present < block) as DocId)
                    .collect();
                assert_eq!(map.boundaries(&requested).unwrap(), expected);
                // Exercise cache reuse and lookups in reverse order.
                for &block in requested.iter().rev() {
                    let start = blocks.partition_point(|&present| present < block) as DocId;
                    assert_eq!(map.boundaries(&[block]).unwrap(), [start]);
                }
                assert_eq!(
                    map.doc_id_ranges_for_blocks(slice::from_ref(&(first_block..last_block + 1)))
                        .unwrap()
                        .as_slice(),
                    slice::from_ref(&(0..blocks.len() as DocId))
                );
                let column = map.values.as_ref().unwrap();
                let distinct = blocks.windows(2).filter(|pair| pair[0] != pair[1]).count() + 1;
                assert_eq!(
                    column.get_cardinality(),
                    if distinct == (last_block - first_block + 1) as usize {
                        Cardinality::Full
                    } else {
                        Cardinality::Optional
                    }
                );
                for row in 0..column.num_docs() - 1 {
                    let block = first_block + row;
                    assert_eq!(
                        column.index.has_value(row),
                        blocks.binary_search(&block).is_ok()
                    );
                }
            }
        }
    }
}
