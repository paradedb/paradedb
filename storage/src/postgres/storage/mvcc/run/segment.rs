// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Committed, DeleteSegment, SEGMENT_ROWS};
use crate::index::writer::index::PendingSegment;
use anyhow::{Result, ensure};
use pgrx::check_for_interrupts;
use std::io::Write;
use std::num::NonZeroUsize;
use std::slice;
use tantivy::directory::{OwnedBytes, RamDirectory, TerminatingWrite};
use tantivy::fastfield::{AliveBitSet, write_alive_bitset};
use tantivy::index::SegmentComponent;
use tantivy::indexer::merger::IndexMerger;
use tantivy::schema::{FAST, Schema};
use tantivy::{
    BitSet, Directory, Index, IndexSettings, IndexSortByField, Order, Segment, SegmentReader, doc,
};

pub(super) fn create() -> Result<Index> {
    let mut schema = Schema::builder();
    schema.add_u64_field(DeleteSegment::CTID, FAST);
    schema.add_u64_field(DeleteSegment::XMAX, FAST);
    let settings = IndexSettings {
        sort_by_field: Some(IndexSortByField {
            field: DeleteSegment::CTID.into(),
            order: Order::Asc,
        }),
        docstore_compress_dedicated_thread: false,
        codec_types: DeleteSegment::CODECS.to_vec(),
        ..IndexSettings::default()
    };
    Ok(Index::create(
        RamDirectory::create(),
        schema.build(),
        settings,
    )?)
}

pub(super) fn build(index: &Index, rows: &[Committed]) -> Result<Segment> {
    let schema = index.schema();
    let ctid = schema.get_field(DeleteSegment::CTID)?;
    let xmax = schema.get_field(DeleteSegment::XMAX)?;
    let budget = NonZeroUsize::new(SEGMENT_ROWS * size_of::<Committed>()).unwrap();
    let mut pending = PendingSegment::new(index, budget)?;
    for row in rows {
        pending.add_document(doc!(ctid => row.ctid, xmax => row.snapshot_xid))?;
    }
    pending.finalize()
}

// Only .fast carries data in this schema. Reopen it directly, including old columnar frames.
pub(super) fn restore(index: &Index, bytes: OwnedBytes) -> Result<Segment> {
    let bytes = DeleteSegment::fast_fields(bytes)?;
    let segment = index.new_segment();
    let mut file = segment.open_write(SegmentComponent::FastFields)?;
    file.write_all(&bytes)?;
    file.terminate()?;
    let docs = SegmentReader::open(&segment)?
        .fast_fields()
        .u64(DeleteSegment::CTID)?
        .num_docs();
    ensure!(
        (1..=DeleteSegment::MAX_ROWS as u32).contains(&docs),
        "invalid deletion count"
    );
    Ok(segment.with_max_doc(docs))
}

pub(super) fn merge(
    index: &Index,
    inputs: &[Segment],
    alive: Vec<Option<AliveBitSet>>,
) -> Result<Segment> {
    check_for_interrupts();
    let output = index.new_segment();
    let directory = index.directory().clone();
    let merger = IndexMerger::open_with_custom_alive_set(
        index.schema(),
        index.settings().clone(),
        inputs,
        alive,
        Box::new(move || directory.wants_cancel()),
        true,
    )?;
    let count = merger.write(&output)?;
    Ok(output.with_max_doc(count))
}

// Keep the earliest retirement for an index entry, as in the snapshot reader.
pub(super) fn retain(
    segment: Segment,
    mut dead: impl FnMut(u64) -> bool,
) -> Result<Option<Segment>> {
    let reader = SegmentReader::open(&segment)?;
    let ctids = reader.fast_fields().u64(DeleteSegment::CTID)?;
    let xids = reader.fast_fields().u64(DeleteSegment::XMAX)?;
    let mut alive = None;
    let mut previous = None;
    for (doc, ctid) in ctids.values.iter().enumerate() {
        let doc = doc as u32;
        let remove = if dead(ctid) {
            doc
        } else if let Some((key, prior)) = previous
            && key == ctid
        {
            if xids.values.get_val(doc) < xids.values.get_val(prior) {
                previous = Some((ctid, doc));
                prior
            } else {
                doc
            }
        } else {
            previous = Some((ctid, doc));
            continue;
        };
        alive
            .get_or_insert_with(|| BitSet::with_max_value_and_full(reader.max_doc()))
            .remove(remove);
    }
    let Some(alive) = alive else {
        return Ok(Some(segment));
    };
    if alive.len() == 0 {
        return Ok(None);
    }
    let mut mask = Vec::new();
    write_alive_bitset(&alive, &mut mask)?;
    let alive = AliveBitSet::open(OwnedBytes::new(mask));
    Ok(Some(merge(
        segment.index(),
        slice::from_ref(&segment),
        vec![Some(alive)],
    )?))
}

pub(super) fn encode(segment: &Segment) -> Result<Vec<u8>> {
    let fields = segment
        .open_read(SegmentComponent::FastFields)?
        .read_bytes()?;
    let reader = SegmentReader::open(segment)?;
    let ctids = reader.fast_fields().u64(DeleteSegment::CTID)?;
    ensure!(
        ctids.num_docs() == reader.max_doc(),
        "incomplete CTID column"
    );
    let mut bytes = fields.to_vec();
    DeleteSegment::append_summary(ctids.values.iter(), &mut bytes)?;
    Ok(bytes)
}
