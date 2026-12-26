// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{Committed, DeleteRun, DeleteSegment, MAX_SEGMENT_BYTES, SEGMENT_ROWS};
use crate::index::mvcc::MVCCDirectory;
use crate::index::writer::index::PendingSegment;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::{
    CTID_MAP_EXT, SegmentMetaEntry, SegmentMetaEntryContent, SegmentMetaEntryImmutable,
};
use anyhow::{Result, ensure};
use pgrx::{check_for_interrupts, pg_sys};
use std::io::Write;
use std::num::NonZeroUsize;
use std::slice;
use tantivy::directory::{OwnedBytes, RamDirectory, TerminatingWrite};
use tantivy::fastfield::{AliveBitSet, write_alive_bitset};
use tantivy::index::{SegmentComponent, SegmentId};
use tantivy::indexer::merger::IndexMerger;
use tantivy::merge_policy::{LogMergePolicy, MergePolicy};
use tantivy::schema::{FAST, Schema};
use tantivy::{
    BitSet, Directory, Index, IndexMeta, IndexSettings, IndexSortByField, Order, Segment,
    SegmentReader, doc,
};

fn metadata() -> IndexMeta {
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
    IndexMeta {
        schema: schema.build(),
        index_settings: settings,
        persisted_custom_extensions: vec![CTID_MAP_EXT.to_owned()],
        segments: Vec::new(),
        opstamp: 0,
        payload: None,
    }
}

pub(super) struct XmaxIndex {
    pub(super) index: Index,
    directory: MVCCDirectory,
}

impl XmaxIndex {
    pub fn open(index: &PgSearchRelation, entries: &[SegmentMetaEntry]) -> Result<Self> {
        let directory = MVCCDirectory::auxiliary(index, entries, metadata());
        let index = Index::open(directory.clone())?;
        Ok(Self { index, directory })
    }

    fn staging(&self) -> Result<Index> {
        Ok(Index::create(
            RamDirectory::create(),
            self.index.schema(),
            self.index.settings().clone(),
        )?)
    }

    fn segment(&self, entry: &SegmentMetaEntry) -> Segment {
        self.index.segment(
            self.index
                .new_segment_meta(entry.segment_id(), entry.max_doc()),
        )
    }

    pub fn read(&self, entry: &SegmentMetaEntry) -> Result<DeleteSegment> {
        let segment = self.segment(entry);
        let mut bytes = segment
            .open_read(SegmentComponent::FastFields)?
            .read_bytes()?
            .to_vec();
        if matches!(entry.content, SegmentMetaEntryContent::Immutable(files) if files.ctid_map.is_some())
        {
            let summary = segment.open_read(SegmentComponent::Custom(CTID_MAP_EXT.into()))?;
            bytes.extend_from_slice(&summary.read_bytes()?);
        }
        DeleteSegment::open(OwnedBytes::new(bytes))
    }

    pub fn cache_bytes(entry: &SegmentMetaEntry) -> usize {
        let SegmentMetaEntryContent::Immutable(files) = entry.content else {
            unreachable!()
        };
        let bytes = files.file_entries().map(|(file, _)| file.total_bytes).sum();
        DeleteRun::cache_bytes(entry.max_doc() as usize, bytes)
    }

    fn persist(&self, staged: &Segment) -> Result<SegmentMetaEntry> {
        let target = self.index.new_segment_with_id(staged.id());
        let write = |component: SegmentComponent, bytes: &[u8]| -> Result<_> {
            let path = target.relative_path(component.clone());
            let mut file = target.open_write(component)?;
            file.write_all(bytes)?;
            file.terminate()?;
            Ok(self.directory.written_file(&path))
        };
        let fields = staged
            .open_read(SegmentComponent::FastFields)?
            .read_bytes()?;
        let reader = SegmentReader::open(staged)?;
        let ctids = reader.fast_fields().u64(DeleteSegment::CTID)?;
        ensure!(
            ctids.num_docs() == reader.max_doc(),
            "incomplete CTID column"
        );
        let mut summary = Vec::new();
        DeleteSegment::append_summary(ctids.values.iter(), &mut summary)?;
        ensure!(
            fields.len() + summary.len() <= MAX_SEGMENT_BYTES,
            "oversized xmax segment"
        );
        let fast_fields = Some(write(SegmentComponent::FastFields, &fields)?);
        let ctid_map = (!summary.is_empty())
            .then(|| write(SegmentComponent::Custom(CTID_MAP_EXT.into()), &summary))
            .transpose()?;
        Ok(SegmentMetaEntry::new_immutable(
            staged.id(),
            reader.max_doc(),
            pg_sys::InvalidTransactionId,
            SegmentMetaEntryImmutable {
                fast_fields,
                ctid_map,
                ..Default::default()
            },
        ))
    }

    pub fn insert(
        &self,
        rows: &[Committed],
        retired: &mut Vec<SegmentId>,
    ) -> Result<SegmentMetaEntry> {
        const MIN_INPUTS: usize = 2;
        let mut policy = LogMergePolicy::default();
        policy.set_min_num_segments(MIN_INPUTS);
        policy.set_min_layer_size(1);
        policy.set_max_docs_before_merge(DeleteSegment::MAX_ROWS / MIN_INPUTS);
        let staging = self.staging()?;
        let mut output = build(&staging, rows)?;
        let mut metas = self.index.searchable_segment_metas()?;
        loop {
            metas.push(output.meta().clone());
            let candidates = policy.compute_merge_candidates(Some(self.index.directory()), &metas);
            metas.pop();
            let Some(group) = candidates.into_iter().find(|c| c.0.contains(&output.id())) else {
                break;
            };
            let mut remaining = DeleteSegment::MAX_ROWS - output.meta().num_docs() as usize;
            let mut inputs = vec![output];
            metas.retain(|meta| {
                if !group.0.contains(&meta.id()) || meta.num_docs() as usize > remaining {
                    return true;
                }
                remaining -= meta.num_docs() as usize;
                inputs.push(self.index.segment(meta.clone()));
                retired.push(meta.id());
                false
            });
            ensure!(inputs.len() > 1, "empty xmax merge candidate");
            output = merge(&staging, &inputs, vec![None; inputs.len()])?;
        }
        let output = retain(&staging, output, |_| false)?.expect("nonempty deletion batch");
        self.persist(&output)
    }

    pub fn prune(
        &self,
        entry: &SegmentMetaEntry,
        dead: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Option<SegmentMetaEntry>> {
        let staging = self.staging()?;
        match retain(&staging, self.segment(entry), dead)? {
            Some(segment) if segment.id() == entry.segment_id() => Ok(Some(*entry)),
            Some(segment) => self.persist(&segment).map(Some),
            None => Ok(None),
        }
    }
}

fn build(index: &Index, rows: &[Committed]) -> Result<Segment> {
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

fn merge(index: &Index, inputs: &[Segment], alive: Vec<Option<AliveBitSet>>) -> Result<Segment> {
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
fn retain(
    staging: &Index,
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
        staging,
        slice::from_ref(&segment),
        vec![Some(alive)],
    )?))
}
