// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! An immutable column of committed insertion XIDs, in final document order.

use crate::api::{CTID_FIELD_NAME, HashSet};
use crate::index::mvcc::{MVCCDirectory, MvccSatisfies};
use crate::postgres::heap::HeapFetchState;
use crate::postgres::storage::block::{SegmentMetaEntryImmutable, XMIN_EXT};
use crate::postgres::storage::buffer::BorrowedBuffer;
use crate::postgres::storage::mvcc;
use crate::postgres::utils::u64_to_item_pointer;
use pgrx::pg_sys::{self, HTSV_Result};
use std::borrow::Cow;
use std::iter::Peekable;
use tantivy::columnar::column_index::SerializableColumnIndex;
use tantivy::columnar::{
    Cardinality, CodecType, Column, ColumnarReader, DynamicColumn, Version, open_column_u64,
    serialize_column_mappable_to_u64,
};
use tantivy::directory::error::OpenReadError;
use tantivy::directory::{FileSlice, ManagedDirectory, TerminatingWrite};
use tantivy::fastfield::{AliveBitSet, write_alive_bitset};
use tantivy::index::{SegmentComponent, SegmentId, SegmentReader};
use tantivy::{BitSet, Directory, DocId, IndexMeta, Order, SegmentMeta, TantivyError};

const COLUMN_VERSION: Version = Version::V2;
const CANCEL_INTERVAL: u32 = 8192;
pub const DEAD: u64 = u64::MAX;

fn component() -> SegmentComponent {
    SegmentComponent::Custom(XMIN_EXT.to_string())
}

#[derive(Clone, Debug)]
pub struct XminReader(Column<u64>);

impl XminReader {
    pub fn open(segment: &SegmentReader) -> anyhow::Result<Option<Self>> {
        let file = match segment.open_read(component()) {
            Ok(file) => file,
            Err(OpenReadError::FileDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        Ok(Some(Self::read(file, segment.max_doc())?))
    }

    fn read(file: FileSlice, max_doc: u32) -> tantivy::Result<Self> {
        let column = open_column_u64(file, COLUMN_VERSION)?;
        if column.get_cardinality() != Cardinality::Full || column.num_docs() != max_doc {
            return Err(TantivyError::SystemError(
                "invalid insertion visibility column".into(),
            ));
        }
        Ok(Self(column))
    }

    pub fn get(&self, doc: DocId) -> u64 {
        self.0.values.get_val(doc)
    }

    pub fn max_xmin(&self) -> u64 {
        self.0.max_value()
    }
}

/// Run before collecting the new files and before locking the segment list. A plain insert
/// remains heap-checked. A concurrent build must mark even its uncertified output for validation.
pub(super) fn prepare(
    directory: &MVCCDirectory,
    meta: &mut Cow<'_, IndexMeta>,
    previous: &IndexMeta,
    retained: &HashSet<SegmentId>,
    deferred: &mut Vec<u64>,
) -> tantivy::Result<bool> {
    let index = directory.indexrel();
    let merging = !index.is_create_index()
        && matches!(
            &*directory.mvcc_style,
            MvccSatisfies::Mergeable | MvccSatisfies::VacuumMerge { .. }
        )
        && previous
            .segments
            .iter()
            .any(|s| !retained.contains(&s.id()));
    if meta.segments.is_empty() || !(index.is_create_index() || merging) || !mvcc::enabled(index) {
        return Ok(false);
    }
    let provisional = index.is_create_index() && unsafe { !(*index.rd_index).indisready };
    let old: HashSet<_> = previous.segments.iter().map(SegmentMeta::id).collect();
    let files = ManagedDirectory::wrap(Box::new(directory.clone()))?;
    let mut inputs = Vec::new();
    if merging
        && meta
            .index_settings
            .sort_by_field
            .as_ref()
            .is_some_and(|sort| sort.field == CTID_FIELD_NAME && sort.order == Order::Asc)
    {
        for source in &previous.segments {
            if !retained.contains(&source.id()) && directory.has_xmin(&source.id()) {
                inputs.push(certified_input(&files, source)?);
            }
        }
    }
    let mut known = mvcc::merge_sorted(inputs.into_iter()).peekable();
    for position in 0..meta.segments.len() {
        let segment = &meta.segments[position];
        if !old.contains(&segment.id()) {
            let retry = certify(directory, &files, segment, &mut known, merging)?;
            if !retry.is_empty() {
                let updated = segment.clone().with_delete_meta(retry.len() as u32, 0);
                meta.to_mut().segments[position] = updated;
                deferred.extend(retry);
            }
        }
    }
    Ok(provisional)
}

fn ctids(files: &ManagedDirectory, segment: &SegmentMeta) -> tantivy::Result<Column<u64>> {
    let uuid = segment.id().uuid_string();
    let fast = SegmentMetaEntryImmutable::path(&uuid, SegmentComponent::FastFields);
    let fast = ColumnarReader::open(files.open_read(&fast)?)?;
    let handles = fast.read_columns(CTID_FIELD_NAME)?;
    if let [handle] = handles.as_slice()
        && let DynamicColumn::U64(ctids) = handle.open()?
        && ctids.num_docs() == segment.max_doc()
        && ctids.get_cardinality() == Cardinality::Full
    {
        return Ok(ctids);
    }
    Err(TantivyError::SystemError(format!(
        "invalid CTID column for {uuid}"
    )))
}

/// Reuse certified insertions in CTID order. Deleted slots must never supply the XID
/// for a new document that reuses the same heap address.
fn certified_input(
    files: &ManagedDirectory,
    segment: &SegmentMeta,
) -> tantivy::Result<impl Iterator<Item = (u64, u64)> + use<>> {
    let uuid = segment.id().uuid_string();
    let path = |part| SegmentMetaEntryImmutable::path(&uuid, part);
    let ctids = ctids(files, segment)?;
    let xmins = XminReader::read(files.open_read(&path(component()))?, segment.max_doc())?;
    let alive = if segment.num_deleted_docs() == 0 {
        None
    } else {
        let file = files.open_read(&path(SegmentComponent::Delete))?;
        Some(AliveBitSet::open(file.read_bytes()?))
    };
    Ok((0..segment.max_doc())
        .filter(move |&doc| alive.as_ref().is_none_or(|bits| bits.is_alive(doc)))
        .map(move |doc| (ctids.values.get_val(doc), xmins.get(doc))))
}

fn certify(
    directory: &MVCCDirectory,
    files: &ManagedDirectory,
    segment: &SegmentMeta,
    known: &mut Peekable<impl Iterator<Item = (u64, u64)>>,
    merging: bool,
) -> tantivy::Result<Vec<u64>> {
    let index = directory.indexrel();
    let uuid = segment.id().uuid_string();
    let ctids = ctids(files, segment)?;
    let mut fetch = None;
    let mut xmins = Vec::with_capacity(ctids.num_docs() as usize);
    let mut retired = Vec::new();
    let mut retry = Vec::new();
    let mut alive = None;
    for doc in 0..ctids.num_docs() {
        if doc.is_multiple_of(CANCEL_INTERVAL) && directory.wants_cancel() {
            return Err(TantivyError::Cancelled);
        }
        let ctid = ctids.values.get_val(doc);
        if let Some((_, xmin)) = known.next_if(|&(id, _)| id == ctid) {
            xmins.push(xmin);
            continue;
        }
        let heap = fetch.get_or_insert_with(|| {
            HeapFetchState::new(&index.heap_relation().expect("an index has a heap relation"))
        });
        match certify_root(heap, ctid) {
            Some(Insertion::Certified(xmin, xmax)) => {
                xmins.push(xmin);
                if let Some(xmax) = xmax {
                    retired.push((ctid, xmax));
                }
            }
            Some(Insertion::Pending) if merging => {
                retry.push(ctid);
                alive
                    .get_or_insert_with(|| BitSet::with_max_value_and_full(segment.max_doc()))
                    .remove(doc);
                xmins.push(0);
            }
            _ => return Ok(Vec::new()),
        }
    }
    drop(fetch);
    if retry.len() == xmins.len() {
        return Ok(Vec::new());
    }
    if let Some(alive) = alive {
        // Publish the mask and the retry CTIDs together in save_new_metas.
        let path = SegmentMetaEntryImmutable::path(&uuid, SegmentComponent::Delete);
        let mut output = files.open_write(&path)?;
        write_alive_bitset(&alive, &mut output)?;
        output.terminate()?;
    }
    if !retired.is_empty() {
        mvcc::retire_committed(index, &retired);
    }
    let path = SegmentMetaEntryImmutable::path(&uuid, component());
    let mut output = files.open_write(&path)?;
    serialize_column_mappable_to_u64(
        SerializableColumnIndex::Full,
        &xmins.as_slice(),
        &[CodecType::Bitpacked, CodecType::BlockwiseLinearV2],
        &mut output,
        COLUMN_VERSION,
    )?;
    output.terminate()?;
    Ok(retry)
}

enum Insertion {
    Certified(u64, Option<u64>),
    Pending,
}

/// The root supplies the insertion, the last committed HOT member supplies any deletion.
/// PostgreSQL follows redirects and checks the chain links for us. A pruned root was
/// already globally removable, so every remaining snapshot sees the original insertion.
fn certify_root(fetch: &HeapFetchState, ctid: u64) -> Option<Insertion> {
    let mut tid = pg_sys::ItemPointerData::default();
    u64_to_item_pointer(ctid, &mut tid);
    let root = tid.ip_posid;
    let mut call_again = false;
    let mut inserted = None;
    unsafe {
        loop {
            let mut all_dead = false;
            if !fetch.fetch_tuple(
                &mut tid,
                &raw mut pg_sys::SnapshotAnyData,
                &mut call_again,
                &mut all_dead,
            ) {
                return (all_dead && inserted.is_none())
                    .then_some(Insertion::Certified(DEAD, Some(0)));
            }
            let slot = fetch.buffer_heap_slot();
            let buffer = (*slot).buffer;
            let _lock = BorrowedBuffer::from_pg(buffer);
            let tuple = (*slot).base.tuple;
            let mut xmax = pg_sys::InvalidTransactionId;
            let status = pg_sys::HeapTupleSatisfiesVacuumHorizon(tuple, buffer, &mut xmax);
            match status {
                HTSV_Result::HEAPTUPLE_DEAD => return Some(Insertion::Certified(DEAD, Some(0))),
                HTSV_Result::HEAPTUPLE_INSERT_IN_PROGRESS
                    if inserted.is_none() && tid.ip_posid == root =>
                {
                    return Some(Insertion::Pending);
                }
                HTSV_Result::HEAPTUPLE_LIVE | HTSV_Result::HEAPTUPLE_RECENTLY_DEAD => {}
                _ => return None,
            }
            let header = (*tuple).t_data;
            let xmin = match inserted {
                Some(xmin) => xmin,
                None if tid.ip_posid != root
                    || u32::from((*header).t_infomask) & pg_sys::HEAP_XMIN_FROZEN
                        == pg_sys::HEAP_XMIN_FROZEN =>
                {
                    0
                }
                None => mvcc::committed_xid((*header).t_choice.t_heap.t_xmin)?,
            };
            if status == HTSV_Result::HEAPTUPLE_LIVE {
                return Some(Insertion::Certified(xmin, None));
            }
            if u32::from((*header).t_infomask2) & pg_sys::HEAP_HOT_UPDATED == 0 {
                return Some(Insertion::Certified(xmin, Some(mvcc::committed_xid(xmax)?)));
            }
            inserted = Some(xmin);
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::index::open_index;
    use crate::postgres::rel::PgSearchRelation;
    use pgrx::{Spi, pg_test};

    #[pg_test]
    fn mixed_merge_requeues_only_pending_inserts() {
        Spi::run(
            "CREATE TABLE mixed_roots(id int, body text) USING paradedb_heap;
             INSERT INTO mixed_roots VALUES (1, 'one'), (2, 'two');
             CREATE INDEX mixed_idx ON mixed_roots USING paradedb (id, body)
               WITH (target_segment_count = 1);",
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'mixed_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let relation = PgSearchRelation::open(oid);
        let directory = MvccSatisfies::Mergeable.directory(&relation);
        let index = open_index(directory.clone()).unwrap();
        let files = index.directory();
        let mut meta = index.load_metas().unwrap();
        let segment = meta.segments.pop().unwrap();
        assert_eq!(segment.max_doc(), 2);
        assert!(!directory.has_xmin(&segment.id()));
        let ctids = ctids(files, &segment).unwrap();
        let first = ctids.values.get_val(0);
        let second = ctids.values.get_val(1);

        // Both rows belong to this test's transaction. Supply an already certified
        // input for one, leaving the other to be checked against the live heap.
        let known = (first, u64::from(u32::MAX) + 1);
        let mut inputs = [known].into_iter().peekable();
        let retry = certify(&directory, files, &segment, &mut inputs, true).unwrap();
        assert_eq!(retry, [second]);
        let masked = segment.with_delete_meta(1, 0);
        let next = certified_input(files, &masked).unwrap().collect::<Vec<_>>();
        assert_eq!(next, [known]);
    }
}
