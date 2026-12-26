// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Map heap blocks and packed CTIDs to immutable segment document IDs.

use std::ops::{Range, RangeInclusive};

use anyhow::{Context, Result};
use fleet::engine::ctid::BlockMap;
use pgrx::check_for_interrupts;
use pgrx::pg_sys::BlockNumber;
use tantivy::DocId;
use tantivy::columnar::{Cardinality, Column};
use tantivy::index::SegmentReader;

use crate::api::CTID_FIELD_NAME;
use crate::index::stats::{EmpiricalStats, SegmentStats};
use crate::postgres::pdb_owned_value::PdbOwnedValue;

/// Returns the minimum and maximum heap block numbers represented in the segment.
pub fn block_bounds(segment: &SegmentReader) -> Result<Option<RangeInclusive<BlockNumber>>> {
    let field = segment.schema().get_field(CTID_FIELD_NAME)?;
    let stats = SegmentStats::of_reader(segment)?;
    let empirical = stats
        .map(|stats| stats.empirical(field))
        .transpose()?
        .flatten();
    let (min, max) = if let Some(EmpiricalStats {
        min: PdbOwnedValue::U64(min),
        max: PdbOwnedValue::U64(max),
        nullable: false,
    }) = empirical
    {
        (min, max)
    } else {
        let ctids = segment.fast_fields().u64(CTID_FIELD_NAME)?;
        if ctids.get_cardinality() != Cardinality::Full || ctids.num_docs() != segment.max_doc() {
            return Ok(None);
        }
        (ctids.min_value(), ctids.max_value())
    };
    let first =
        BlockNumber::try_from(min >> 16).context("heap block number exceeds BlockNumber")?;
    let last = BlockNumber::try_from(max >> 16).context("heap block number exceeds BlockNumber")?;
    Ok(Some(first..=last))
}

pub struct BlockToDocIdMap(BlockMap);

impl BlockToDocIdMap {
    pub fn open(segment: &SegmentReader) -> Result<Option<Self>> {
        Ok(BlockMap::open(segment, block_bounds)?.map(Self))
    }

    pub fn block_range(&self) -> Range<BlockNumber> {
        self.0.block_range()
    }

    pub fn doc_id_ranges_for_blocks(
        &mut self,
        blocks: &[Range<BlockNumber>],
    ) -> Result<Vec<Range<DocId>>> {
        self.0.doc_id_ranges_for_blocks(blocks)
    }

    pub fn visit_matching_docs(
        &mut self,
        segment: &SegmentReader,
        ctids: &Column<u64>,
        deletes: impl Iterator<Item = u64>,
        visit: impl FnMut(DocId),
    ) -> Result<()> {
        self.0.visit_matching_docs(
            |doc| segment.is_deleted(doc),
            ctids,
            deletes,
            visit,
            &|| {
                check_for_interrupts();
                Ok(())
            },
        )
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use std::slice;

    use crate::index::ctid_map::{COLUMN_VERSION, component, write};
    use fleet::engine::ctid::CTID_BATCH_SIZE;
    use pgrx::pg_sys::InvalidBlockNumber;
    use pgrx::pg_test;
    use tantivy::BitSet;
    use tantivy::columnar::column_values::CodecType;
    use tantivy::columnar::open_column_u64;
    use tantivy::columnar::{ColumnType, ColumnarWriter};
    use tantivy::directory::CompositeFile;
    use tantivy::directory::OwnedBytes;
    use tantivy::directory::{CompositeWrite, RamDirectory, TerminatingWrite};
    use tantivy::fastfield::{AliveBitSet, write_alive_bitset};
    use tantivy::index::{IndexSortByField, Order, SegmentComponent};
    use tantivy::schema::{FAST, Schema};
    use tantivy::{Index, IndexSettings};

    use super::*;

    #[pg_test]
    fn ctid_merge_live_docs() {
        let mut values: Vec<_> = (0..=CTID_BATCH_SIZE as u64)
            .flat_map(|i| {
                let base = (i * 2) << u16::BITS;
                [base + 1, base + 2, base + 2, base + 4]
            })
            .collect();
        let mut deletes: Vec<_> = values
            .iter()
            .copied()
            .filter(|ctid| ctid.is_multiple_of(2))
            .collect();
        deletes.insert(2, 3); // A missing CTID, offsetting batch boundaries.
        for order in [Order::Asc, Order::Desc] {
            if order == Order::Desc {
                values.reverse();
            }
            let mut schema = Schema::builder();
            schema.add_u64_field(CTID_FIELD_NAME, FAST);
            let index = Index::create(
                RamDirectory::create(),
                schema.build(),
                IndexSettings {
                    sort_by_field: Some(IndexSortByField {
                        field: CTID_FIELD_NAME.into(),
                        order,
                    }),
                    ..IndexSettings::default()
                },
            )
            .unwrap();
            let segment = index.new_segment().with_max_doc(values.len() as u32);
            let mut writer = ColumnarWriter::default();
            writer.record_column_type(CTID_FIELD_NAME, ColumnType::U64, false);
            for (doc, &ctid) in values.iter().enumerate() {
                writer.record_numerical(doc as DocId, CTID_FIELD_NAME, ctid);
            }
            let mut fast = segment.open_write(SegmentComponent::FastFields).unwrap();
            writer
                .serialize(
                    values.len() as DocId,
                    None,
                    &[CodecType::BlockwiseLinearV2],
                    &mut fast,
                )
                .unwrap();
            fast.terminate().unwrap();
            let mut output = CompositeWrite::wrap(segment.open_write(component()).unwrap());
            write(&segment, &mut output).unwrap();
            output.close().unwrap();
            let mut alive = BitSet::with_max_value_and_full(values.len() as u32);
            alive.remove(1);
            let mut bytes = Vec::new();
            write_alive_bitset(&alive, &mut bytes).unwrap();
            let reader = SegmentReader::open_with_custom_alive_set(
                &segment,
                Some(AliveBitSet::open(OwnedBytes::new(bytes))),
            )
            .unwrap();
            let mut map = BlockToDocIdMap::open(&reader).unwrap().unwrap();
            let ctids = reader.fast_fields().u64(CTID_FIELD_NAME).unwrap();
            let mut actual = Vec::new();
            map.visit_matching_docs(&reader, &ctids, deletes.iter().copied(), |doc| {
                actual.push(doc)
            })
            .unwrap();
            actual.sort_unstable();
            let expected: Vec<_> = reader
                .doc_ids_alive()
                .filter(|&doc| values[doc as usize].is_multiple_of(2))
                .collect();
            assert_eq!(actual, expected);
        }
    }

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
                let file = file.open_read(field).unwrap();
                let mut map = BlockMap::from_file(
                    file.clone(),
                    first_block..=last_block,
                    blocks.len() as DocId,
                )
                .unwrap();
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
                let column = open_column_u64::<u64>(file, COLUMN_VERSION).unwrap();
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
