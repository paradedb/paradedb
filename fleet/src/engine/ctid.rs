// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Map heap blocks and packed CTIDs to immutable segment document IDs.

use std::ops::{Range, RangeInclusive};

use anyhow::{Context, Result, bail};
use tantivy::DocId;
use tantivy::columnar::column_index::Set;
use tantivy::columnar::{Cardinality, Column, ColumnIndex, Version, open_column_u64};
use tantivy::directory::error::OpenReadError;
use tantivy::directory::{CompositeFile, FileSlice};
use tantivy::index::{SegmentComponent, SegmentReader};

use super::CTID_FIELD_NAME;

pub const CTID_BATCH_SIZE: usize = 2048;
const COLUMN_VERSION: Version = Version::V2;

pub struct BlockMap {
    first_block: u32,
    last_block: u32,
    num_docs: u32,
    file: FileSlice,
    values: Option<Column<u64>>,
}

impl BlockMap {
    /// Opens the optional component, reusing CTID statistics for its block bounds.
    pub fn open(
        segment: &SegmentReader,
        block_bounds: impl FnOnce(&SegmentReader) -> Result<Option<RangeInclusive<u32>>>,
    ) -> Result<Option<Self>> {
        let slice = match segment.open_read(SegmentComponent::Custom("ctid_map".to_string())) {
            Ok(slice) => slice,
            Err(OpenReadError::FileDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let file = CompositeFile::open(&slice)?;
        let field = segment.schema().get_field(CTID_FIELD_NAME)?;
        let Some(file) = file.open_read(field) else {
            return Ok(None);
        };
        let Some(blocks) = block_bounds(segment)? else {
            return Ok(None);
        };
        Ok(Some(Self::from_file(file, blocks, segment.max_doc())?))
    }

    pub fn from_file(file: FileSlice, blocks: RangeInclusive<u32>, num_docs: u32) -> Result<Self> {
        let first_block = *blocks.start();
        let last_block = *blocks.end();
        if num_docs == 0 || first_block > last_block || last_block == u32::MAX {
            bail!("invalid heap-block boundaries");
        }
        Ok(Self {
            first_block,
            last_block,
            num_docs,
            file,
            values: None,
        })
    }

    /// Returns the heap-block span covered by the boundary column.
    pub fn block_range(&self) -> Range<u32> {
        self.first_block..self.last_block + 1
    }

    /// Merge ascending packed CTIDs with either physical sort order. Visit each
    /// matching live document once, even if the input contains repeated CTIDs.
    pub fn visit_matching_docs(
        &mut self,
        is_deleted: impl Fn(DocId) -> bool,
        ctids: &Column<u64>,
        deletes: impl Iterator<Item = u64>,
        mut visit: impl FnMut(DocId),
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let last = self.num_docs - 1;
        let descending = ctids.first(0) > ctids.first(last);
        let mut previous = None;
        let mut deletes = deletes.filter(|&ctid| previous.replace(ctid) != Some(ctid));
        let mut batch = Vec::with_capacity(CTID_BATCH_SIZE);
        let mut blocks = Vec::with_capacity(CTID_BATCH_SIZE);
        loop {
            batch.clear();
            batch.extend(deletes.by_ref().take(CTID_BATCH_SIZE));
            if batch.is_empty() {
                return Ok(());
            }
            check()?;
            debug_assert!(batch.is_sorted());
            blocks.clear();
            for &ctid in &batch {
                let block = u32::try_from(ctid >> u16::BITS).context("invalid heap block")?;
                if self.block_range().contains(&block) {
                    blocks.push(block..block + 1);
                }
            }
            blocks.dedup();
            let mut pending = batch.as_slice();
            for range in self.doc_id_ranges_for_blocks(&blocks)? {
                for position in range {
                    let doc = if descending {
                        last - position
                    } else {
                        position
                    };
                    let ctid = ctids.first(doc).context("missing ctid")?;
                    while pending.first().is_some_and(|&next| next < ctid) {
                        pending = &pending[1..];
                    }
                    if pending.first() == Some(&ctid) && !is_deleted(doc) {
                        visit(doc);
                    }
                }
            }
        }
    }

    /// Given ranges of dirty heap blocks, returns the document ID ranges they map to.
    pub fn doc_id_ranges_for_blocks(
        &mut self,
        block_ranges: &[Range<u32>],
    ) -> Result<Vec<Range<DocId>>> {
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
    pub fn boundaries(&mut self, blocks: &[u32]) -> Result<Vec<DocId>> {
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
