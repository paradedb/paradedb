// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A CTID-sorted segment can map heap blocks directly to document ranges:
//!
//! ```text
//! doc ID:       0  1  2  3  4  5  6
//! heap block:  10 10 10 11 11 15 15
//!
//! heap block:  10 11 12 13 14 15 end
//! boundary:     0  3  -  -  -  5  7
//! ```
//!
//! Absent blocks are null. Tantivy's nullable column index maps a block to its boundary,
//! or the next present boundary if it is absent. Dirty block 11 therefore gives docs
//! [3, 5), while block 12 gives [5, 5): it has no documents. Consecutive dirty blocks need
//! only the two outer boundaries. All-visible blocks need no boundary reads.
//!
//! Boundaries are one nullable Tantivy column in `.ctid_map`. Restartable iterators scan
//! and deduplicate the final CTIDs without buffering the column. BlockwiseLinearV2
//! compresses values in 512-value blocks and reads them lazily; the nullable index is
//! loaded on the first boundary lookup. A final boundary marks the end of the documents.

use std::iter;

use anyhow::{Context, bail};
use pgrx::pg_sys::{BlockNumber, InvalidBlockNumber};
use tantivy::columnar::column_index::{SerializableColumnIndex, SerializableOptionalIndex};
use tantivy::columnar::column_values::CodecType;
use tantivy::columnar::{
    Cardinality, ColumnarReader, DynamicColumn, Iterable, Version, serialize_column_mappable_to_u64,
};
use tantivy::directory::CompositeWrite;
use tantivy::index::{Segment, SegmentComponent};

use crate::api::CTID_FIELD_NAME;

mod plugin;
pub use plugin::{component, register};

/// The ctid map is one column, not a columnar file, so it has no version footer and keeps the
/// v2 layout. Its column index covers heap blocks, so the index length always fits `u32`.
pub const COLUMN_VERSION: Version = Version::V2;

struct Replayable<I>(I);

impl<T, I> Iterable<T> for Replayable<I>
where
    I: Iterator<Item = T> + Clone,
{
    /// Restarts the scan for Tantivy's statistics and serialization passes.
    fn boxed_iter(&self) -> Box<dyn Iterator<Item = T> + '_> {
        Box::new(self.0.clone())
    }
}

/// Writes the `.ctid_map` component for a finished segment.
pub fn write_segment(segment: &Segment) -> tantivy::Result<()> {
    let mut output = CompositeWrite::wrap(segment.open_write(component())?);
    write(segment, &mut output).map_err(std::io::Error::other)?;
    output.close()?;
    Ok(())
}

/// Builds the boundary column from the final live CTIDs at flush or merge.
pub fn write(segment: &Segment, out: &mut CompositeWrite) -> anyhow::Result<()> {
    if !segment
        .index()
        .settings()
        .sort_by_field
        .as_ref()
        .is_some_and(|sort| sort.field == CTID_FIELD_NAME)
    {
        return Ok(());
    }
    let schema = segment.schema();
    let Ok(field) = schema.get_field(CTID_FIELD_NAME) else {
        return Ok(());
    };
    let fast = ColumnarReader::open(segment.open_read(SegmentComponent::FastFields)?)?;
    let handles = fast.read_columns(CTID_FIELD_NAME)?;
    let [handle] = handles.as_slice() else {
        return Ok(());
    };
    let DynamicColumn::U64(column) = handle.open()? else {
        return Ok(());
    };
    let docs = column.num_docs();
    if docs == 0 || column.get_cardinality() != Cardinality::Full {
        return Ok(());
    }
    let descending = column.values.get_val(0) > column.values.get_val(docs - 1);
    let first_block =
        u32::try_from(column.values.get_val(if descending { docs - 1 } else { 0 }) >> 16)
            .context("heap block number exceeds BlockNumber")?;
    let last_block =
        u32::try_from(column.values.get_val(if descending { 0 } else { docs - 1 }) >> 16)
            .context("heap block number exceeds BlockNumber")?;
    if first_block > last_block || last_block == InvalidBlockNumber {
        bail!("invalid heap-block boundaries");
    }
    // Tantivy column row IDs cannot represent the entire BlockNumber address space.
    let Ok(count) = u32::try_from(u64::from(last_block) - u64::from(first_block) + 2) else {
        return Ok(());
    };
    let column = &column;
    let boundaries = || {
        let mut previous = None;
        (0..docs)
            .filter_map(move |doc| {
                if doc.is_multiple_of(8192) {
                    pgrx::check_for_interrupts();
                }
                let source_doc = if descending { docs - doc - 1 } else { doc };
                let block = (column.values.get_val(source_doc) >> 16) as BlockNumber;
                let boundary = (previous != Some(block)).then_some((block, doc));
                previous = Some(block);
                boundary
            })
            .chain(iter::once((last_block + 1, docs)))
    };
    let mut previous = None;
    let mut present = 0;
    for (block, _) in boundaries() {
        if previous.is_some_and(|last| block <= last) {
            bail!("invalid heap-block boundaries");
        }
        previous = Some(block);
        present += 1;
    }
    let index = if present == count {
        SerializableColumnIndex::Full
    } else {
        SerializableColumnIndex::Optional(SerializableOptionalIndex {
            non_null_row_ids: Box::new(Replayable(
                boundaries().map(|(block, _)| block - first_block),
            )),
            num_rows: count,
        })
    };
    serialize_column_mappable_to_u64(
        index,
        &Replayable(boundaries().map(|(_, doc)| u64::from(doc))),
        &[CodecType::BlockwiseLinearV2],
        out.for_field(field),
        COLUMN_VERSION,
    )?;
    Ok(())
}
