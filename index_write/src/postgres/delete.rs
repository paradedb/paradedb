// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.
#![allow(unsafe_op_in_unsafe_fn)]

//! VACUUM's bulk-delete callback coordinates with mergers before selecting segments, then
//! publishes an exclusion list so other segments can still merge while deletion proceeds.
//! After publishing deletes and flushing frozen mutable segments, it takes exclusive cleanup
//! admission when cleanup is needed. This drains readers and mergers holding shared admission
//! before heap cleanup can proceed. New readers queue behind VACUUM; the separate merge-page
//! pin protects the initial segment-selection phase.

use crate::api::{CTID_FIELD_NAME, HashMap};
use crate::index::RemoteCtids;
use crate::index::ctid_map::BlockToDocIdMap;
use crate::index::mvcc::{MVCCDirectory, MvccSatisfies};
use crate::index::writer::index::{Mergeable, SearchIndexMerger};
use crate::postgres::locks::AdvisoryLock;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::SegmentMetaEntry;
use crate::postgres::storage::metadata::MetaPage;
use crate::postgres::storage::mvcc;
use crate::postgres::utils::vacuum_delay_point;
use common::dst;

use anyhow::Result;
use pgrx::pg_sys;
use pgrx::pg_sys::submodules::ffi::pg_guard_ffi_boundary;
use pgrx::{IntoDatum, PgTryBuilder, direct_function_call, pg_sys::ItemPointerData, *};
use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::rc::Rc;
use tantivy::directory::TerminatingWrite;
use tantivy::fastfield::{AliveBitSet, write_alive_bitset};
use tantivy::index::SegmentComponent;
use tantivy::indexer::delete_queue::DeleteQueue;
use tantivy::indexer::{DeleteOperation, SegmentEntry, advance_deletes};
use tantivy::{
    BitSet, Directory, DocId, Index, IndexMeta, Opstamp, Segment, SegmentMeta, SegmentReader,
};

// random key, ensures that this advisory lock key doesn't conflict
// with other Postgres advisory locks
const VACUUM_SIGNAL_KEY_BASE: u32 = 0x50475641; // "PGVA"
const VACUUM_DELAY_INTERVAL: usize = 100;

/// Vacuum signal lock for cooperative cancellation of background merge workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VacuumSignal {
    index_oid: pg_sys::Oid,
}

impl VacuumSignal {
    pub fn new(index_oid: pg_sys::Oid) -> Self {
        Self { index_oid }
    }

    fn key(&self) -> i64 {
        ((VACUUM_SIGNAL_KEY_BASE as i64) << 32) | (u32::from(self.index_oid) as i64)
    }

    fn lock(&self) -> AdvisoryLock {
        AdvisoryLock::lock_session(self.key())
    }

    /// Check if vacuum wants background merge workers to cancel.
    ///
    /// Returns `true` if VACUUM holds the exclusive signal lock.
    pub fn wants_cancel(&self) -> bool {
        let key = self.key();
        let acquired = unsafe {
            direct_function_call::<bool>(
                pg_sys::pg_try_advisory_lock_shared_int8,
                &[key.into_datum()],
            )
        }
        .unwrap_or(false);

        if acquired {
            unsafe {
                direct_function_call::<bool>(
                    pg_sys::pg_advisory_unlock_shared_int8,
                    &[key.into_datum()],
                );
            }
        }
        !acquired
    }
}

#[pg_guard]
pub unsafe extern "C-unwind" fn ambulkdelete(
    info: *mut pg_sys::IndexVacuumInfo,
    stats: *mut pg_sys::IndexBulkDeleteResult,
    callback: pg_sys::IndexBulkDeleteCallback,
    callback_state: *mut ::std::os::raw::c_void,
) -> *mut pg_sys::IndexBulkDeleteResult {
    let info = PgBox::from_pg(info);
    let mut stats = PgBox::<pg_sys::IndexBulkDeleteResult>::from_pg(stats.cast());
    let index_relation = PgSearchRelation::from_pg(info.index);
    let callback =
        callback.expect("the ambulkdelete() callback should be a valid function pointer");
    let callback = move |ctid_val: u64| {
        let mut ctid = ItemPointerData::default();
        crate::postgres::utils::u64_to_item_pointer(ctid_val, &mut ctid);
        pg_guard_ffi_boundary(|| callback(&mut ctid, callback_state))
    };

    // Signal background merge workers via an advisory lock so they yield between candidates.
    // Open metadata before taking the signal to keep the lock window small.
    let mut metadata = MetaPage::open(&index_relation);
    let signal = Rc::new(RefCell::new(Some(
        VacuumSignal::new(index_relation.oid()).lock(),
    )));
    let signal_finally = signal.clone();

    // AdvisoryLock's Drop skips the unlock while an ERROR unwinds, so release the signal here.
    let merge_lock = PgTryBuilder::new(AssertUnwindSafe(|| {
        let merge_lock = metadata.acquire_merge_lock_for_cleanup();

        // Workers have exited - release signal
        if let Some(lock) = signal.borrow_mut().take() {
            drop(lock);
        }

        merge_lock
    }))
    .finally(move || {
        // Release signal if error occurred before we released it
        if let Some(lock) = signal_finally.borrow_mut().take() {
            drop(lock);
        }
    })
    .execute();

    // garbage_collect reclaims stale entries (owning backend exited or transaction ended) left
    // behind by a cancelled or crashed merge.
    //
    // We don't assert the list is empty afterwards. A merge that errored between writing its
    // MergeEntry and removing it leaves a not-yet-recyclable entry (backend alive, xmin in
    // progress) that survives garbage_collect. Such an entry is a harmless leftover, not a
    // concurrent merge: the cleanup acquisition above waited out admitted mergers and MergeLock
    // blocks new selection. A later garbage_collect reclaims it.
    merge_lock
        .merge_list()
        .garbage_collect(pg_sys::ReadNextFullTransactionId());

    let mutable_segments = metadata.freeze_mutable_segments();

    #[cfg(feature = "pg_test")]
    crate::postgres::storage::coordination_test::vacuum_setup_pause();

    let cleanup_lock = metadata.cleanup_lock_for_reader();
    let directory = MvccSatisfies::Vacuum.directory(&index_relation);
    let index = crate::index::open_index(directory.clone())
        .expect("ambulkdelete: should be able to open index for reading");
    let metas = index.searchable_segment_metas().unwrap();
    let writer_segment_ids: Vec<_> = metas.iter().map(SegmentMeta::id).collect();

    // Write out the list of segment ids we're about to operate on
    // Then acquire a `vacuum_sentinel` to notify concurrent backends that a vacuum is happening
    // The segment ids written here will be excluded from possible future concurrent merges, until `vacuum_sentinel` is dropped
    metadata.vacuum_list().write_list(writer_segment_ids.iter());
    let vacuum_sentinel = metadata.pin_ambulkdelete_sentinel();
    // It's important to drop the merge lock after the `vacuum_sentinel` is pinned
    drop(merge_lock);

    #[cfg(feature = "pg_test")]
    crate::postgres::storage::coordination_test::vacuum_pause();

    // Concurrent validation uses the same AM callback to enumerate every indexed TID.
    // Only VACUUM (including its parallel workers) supplies a dead-TID predicate.
    let vacuum = u32::from((*pg_sys::MyProc).statusFlags) & pg_sys::PROC_IN_VACUUM != 0;
    let independent = vacuum && mvcc::enabled(&index_relation);
    let dead = independent
        .then(|| mvcc::dead_ctids(&index_relation, callback))
        .flatten();

    let mut deletes = Deletes::default();
    for meta in &metas {
        if directory.is_mutable(&meta.id()) {
            continue;
        }
        let candidates = dead.as_deref().filter(|_| directory.has_xmin(&meta.id()));
        deletes
            .collect(&index, &directory, meta, candidates, &callback)
            .expect("ambulkdelete: could not mask dead documents");
    }
    // Release our shared admission before requesting exclusive cleanup admission.
    drop(cleanup_lock);

    if stats.is_null() {
        stats = unsafe {
            PgBox::from_pg(
                pg_sys::palloc0(std::mem::size_of::<pg_sys::IndexBulkDeleteResult>()).cast(),
            )
        };
        stats.pages_deleted = 0;
    }

    let did_delete = !deletes.old.is_empty() || !mutable_segments.is_empty();
    deletes
        .publish(&index)
        .expect("ambulkdelete: could not publish delete masks");

    drop(index);
    drop(directory);

    flush_mutable_segments(&index_relation, &mutable_segments, &callback)
        .expect("ambulkdelete: should be able to flush mutable segments");

    // Retry must drain readers even when a cancelled pass already published its masks.
    // No reader of an old segment generation may lose a retirement or see a reused TID.
    if did_delete || independent {
        let _exclusive = metadata.cleanup_lock_for_vacuum();
        metadata.increment_ambulkdelete_epoch();
    }
    if independent {
        // New readers see the permanent masks. The heap cannot recycle TIDs
        // until we return, so run compaction need not block their scans.
        mvcc::vacuum(&index_relation, &callback);
    }

    // we're done, no need to hold onto the sentinel any longer
    drop(vacuum_sentinel);

    stats.into_pg()
}

fn flush_mutable_segments(
    indexrel: &PgSearchRelation,
    segments: &[SegmentMetaEntry],
    callback: &impl Fn(u64) -> bool,
) -> Result<()> {
    for batch in segments.chunks(2) {
        let mut live_ctids = HashMap::default();
        let mut segment_ids = Vec::with_capacity(batch.len());
        for segment in batch {
            let ctids = segment
                .mutable_snapshot(indexrel)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            let ctids = ctids
                .into_iter()
                .enumerate()
                .filter_map(|(i, ctid)| {
                    if i.is_multiple_of(VACUUM_DELAY_INTERVAL) {
                        vacuum_delay_point();
                    }
                    // Dead tuples may already have lost their TOAST values. Never fetch them.
                    (!callback(ctid)).then_some(ctid)
                })
                .collect();
            let segment_id = segment.segment_id();
            segment_ids.push(segment_id);
            live_ctids.insert(segment_id, ctids);
        }
        let mut merger =
            SearchIndexMerger::open(indexrel, MvccSatisfies::VacuumMerge { live_ctids })?;
        if let Err(error) = merger.merge_segments(&segment_ids) {
            // `merge_segments` returns `Err` on cancellation so `merge_index` can clean up its
            // `MergeEntry` before unwinding (see https://github.com/paradedb/paradedb/issues/6962).
            // Check for interrupts here before `ambulkdelete`'s `.expect()` turns a cancellation
            // into an internal error panic.
            pgrx::check_for_interrupts();
            return Err(error);
        }
        for segment_id in segment_ids {
            crate::postgres::storage::mutable_cache::invalidate_segment(
                unsafe { pg_sys::MyDatabaseId },
                indexrel.oid(),
                segment_id.uuid_bytes(),
            );
        }
    }
    Ok(())
}

/// Concurrent inserts can already be visible in the index. Only the initial
/// build is reconciled against the validation snapshot.
pub fn finish_validation(indexrel: &PgSearchRelation, missing: impl Fn(u64) -> bool) -> Result<()> {
    let metadata = MetaPage::open(indexrel);
    let _admission = metadata.cleanup_lock_for_reader();
    let directory = MvccSatisfies::Vacuum.directory(indexrel);
    let index = crate::index::open_index(directory.clone())?;
    let metas = index.searchable_segment_metas()?;
    let entries = directory.all_entries();
    let mut deletes = Deletes::default();
    for meta in &metas {
        if entries[&meta.id()].is_provisional() {
            deletes.collect(&index, &directory, meta, None, &missing)?;
        }
    }
    deletes.publish(&index)
}

#[derive(Default)]
struct Deletes {
    old: Vec<SegmentMeta>,
    new: Vec<SegmentMeta>,
}

impl Deletes {
    fn collect(
        &mut self,
        index: &Index,
        directory: &MVCCDirectory,
        meta: &SegmentMeta,
        candidates: Option<&[u64]>,
        should_delete: &impl Fn(u64) -> bool,
    ) -> Result<()> {
        if candidates.is_some_and(<[u64]>::is_empty) {
            return Ok(());
        }
        let segment = index.segment(meta.clone());
        if let Some(projection) = directory.remote_ctids(&segment)? {
            return self.collect_remote(segment, projection, candidates, should_delete);
        }
        let reader = SegmentReader::open(&segment)?;
        let ctids = reader.fast_fields().u64(CTID_FIELD_NAME)?;
        let mut deleter = SegmentDeleter::open(meta);
        let mut count = 0;
        let mut delete = |doc| {
            count += 1;
            deleter.delete(doc);
        };
        if let Some(dead) = candidates
            && let Some(mut map) = BlockToDocIdMap::open(&reader)?
        {
            let start = dead.partition_point(|&ctid| ctid < ctids.min_value());
            let end = dead.partition_point(|&ctid| ctid <= ctids.max_value());
            map.visit_matching_docs(
                &reader,
                &ctids,
                dead[start..end].iter().copied(),
                &mut delete,
            )?;
        } else {
            for (i, doc) in reader.doc_ids_alive().enumerate() {
                if i.is_multiple_of(VACUUM_DELAY_INTERVAL) {
                    vacuum_delay_point();
                }
                if should_delete(ctids.first(doc).expect("missing ctid")) {
                    delete(doc);
                }
            }
        }
        if count == reader.num_docs() {
            self.old.push(meta.clone());
        } else if count > 0 {
            let (old, new) = deleter.commit(index)?;
            self.old.push(old);
            self.new.push(new);
        }
        Ok(())
    }

    // Tantivy's advance_deletes opens the whole segment. Use the local projection
    // and previous mask so VACUUM can safely recycle heap slots even during an outage.
    fn collect_remote(
        &mut self,
        segment: Segment,
        projection: RemoteCtids,
        candidates: Option<&[u64]>,
        should_delete: &impl Fn(u64) -> bool,
    ) -> Result<()> {
        let meta = segment.meta();
        let RemoteCtids { column, map } = projection;
        let dead = candidates.map(|dead| {
            let start = dead.partition_point(|&ctid| ctid < column.min_value());
            let end = dead.partition_point(|&ctid| ctid <= column.max_value());
            &dead[start..end]
        });
        if dead.is_some_and(<[u64]>::is_empty) {
            return Ok(());
        }
        let mut alive = BitSet::with_max_value_and_full(meta.max_doc());
        if meta.has_deletes() {
            let file = segment.open_read(SegmentComponent::Delete)?;
            let previous = AliveBitSet::open(file.read_bytes()?);
            alive.intersect_update(previous.bitset());
        }
        if let (Some(dead), Some(mut map)) = (dead, map) {
            // Removal is idempotent, including for documents masked by an earlier vacuum.
            map.visit_matching_docs(
                |_| false,
                &column,
                dead.iter().copied(),
                |doc| alive.remove(doc),
                &|| {
                    vacuum_delay_point();
                    Ok(())
                },
            )?;
        } else {
            for doc in 0..meta.max_doc() {
                if (doc as usize).is_multiple_of(VACUUM_DELAY_INTERVAL) {
                    vacuum_delay_point();
                }
                if alive.contains(doc) && should_delete(column.values.get_val(doc)) {
                    alive.remove(doc);
                }
            }
        }
        let remaining = u32::try_from(alive.len())?;
        if remaining < meta.num_docs() {
            self.old.push(meta.clone());
            if remaining > 0 {
                let deleted = meta.max_doc() - remaining;
                let updated = segment.with_delete_meta(deleted, 0);
                let mut output = updated.open_write(SegmentComponent::Delete)?;
                write_alive_bitset(&alive, &mut output)?;
                output.terminate()?;
                self.new.push(updated.meta().clone());
            }
        }
        Ok(())
    }

    fn publish(self, index: &Index) -> Result<()> {
        if !self.old.is_empty() {
            save_delete_metas(index, self.old, self.new)?;
        }
        Ok(())
    }
}

struct SegmentDeleter {
    delete_queue: DeleteQueue,
    segment_entry: SegmentEntry,
    opstamp: Opstamp,
}

impl SegmentDeleter {
    fn open(segment_meta: &SegmentMeta) -> Self {
        let delete_queue = DeleteQueue::default();
        let delete_cursor = delete_queue.cursor();
        let opstamp = segment_meta.delete_opstamp().unwrap_or_default();
        let segment_entry = SegmentEntry::new(segment_meta.clone(), delete_cursor, None);
        Self {
            delete_queue,
            segment_entry,
            opstamp,
        }
    }

    fn delete(&mut self, doc_id: DocId) {
        self.opstamp += 1;
        self.delete_queue.push(DeleteOperation::ByAddress {
            opstamp: self.opstamp,
            segment_id: self.segment_entry.meta().id(),
            doc_id,
        });
    }

    fn commit(mut self, index: &Index) -> Result<(SegmentMeta, SegmentMeta)> {
        let old_meta = self.segment_entry.meta().clone();
        let segment = index.segment(self.segment_entry.meta().clone());
        advance_deletes(segment, &mut self.segment_entry, self.opstamp + 1)?;
        let new_meta = self.segment_entry.meta().clone();
        // [dst correctness] VACUUM delete is monotonic and same-segment: applying this
        // VACUUM's tombstones to an immutable segment must (a) keep the same segment id and
        // physical max_doc (advance_deletes never rewrites the segment's docs, only its .del
        // file), and (b) never resurrect a deleted doc -- num_deleted only grows and live docs
        // only shrink. A violation means the atomic swap would pair mismatched segments or
        // un-delete already-dead rows (wrong results / resurrected tuples).
        // Partial immutable-segment deletes need not occur in every run: VACUUM may
        // delete nothing, remove whole segments, or only flush mutable segments.
        dst::observe!(|| {
            let old_segment_id = old_meta.id();
            let new_segment_id = new_meta.id();
            let old_max_doc = old_meta.max_doc();
            let new_max_doc = new_meta.max_doc();
            let old_num_deleted_docs = old_meta.num_deleted_docs();
            let new_num_deleted_docs = new_meta.num_deleted_docs();
            let old_num_docs = old_meta.num_docs();
            let new_num_docs = new_meta.num_docs();
            dst::assert_always_or_unreachable!(
                new_segment_id == old_segment_id
                    && new_max_doc == old_max_doc
                    && new_num_deleted_docs >= old_num_deleted_docs
                    && new_num_docs <= old_num_docs,
                "pg_search: ambulkdelete immutable delete counts are monotonic and same-segment",
                &::serde_json::json!({
                    "old_segment_id": old_segment_id.to_string(),
                    "new_segment_id": new_segment_id.to_string(),
                    "old_max_doc": old_max_doc,
                    "new_max_doc": new_max_doc,
                    "old_num_deleted_docs": old_num_deleted_docs,
                    "new_num_deleted_docs": new_num_deleted_docs,
                    "old_num_docs": old_num_docs,
                    "new_num_docs": new_num_docs,
                })
            );
        });
        Ok((old_meta, new_meta))
    }
}

fn save_delete_metas(
    index: &Index,
    old_metas: Vec<SegmentMeta>,
    new_metas: Vec<SegmentMeta>,
) -> Result<()> {
    let current_metas = index.load_metas()?;
    let old_index_meta = IndexMeta {
        segments: old_metas,
        ..current_metas.clone()
    };
    let new_index_meta = IndexMeta {
        segments: new_metas.clone(),
        ..current_metas.clone()
    };
    index
        .directory()
        .save_metas(&new_index_meta, &old_index_meta, &mut ())?;
    Ok(())
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::postgres::storage::block::{MutableSegmentEntry, SegmentMetaEntryMutable};
    use tantivy::index::SegmentId;

    #[pg_test(error = "canceling statement due to user request")]
    unsafe fn test_vacuum_flush_preserves_query_cancellation() {
        Spi::run(
            "CREATE TABLE vacuum_cancel (id INT, message TEXT);
             CREATE INDEX vacuum_cancel_idx ON vacuum_cancel USING paradedb (id, message)
             WITH (mutable_segment_rows = 100, layer_sizes = '0', background_layer_sizes = '0');
             INSERT INTO vacuum_cancel VALUES (1, 'hello');",
        )
        .unwrap();
        let indexrel = PgSearchRelation::open(
            Spi::get_one::<pg_sys::Oid>("SELECT 'vacuum_cancel_idx'::regclass::oid")
                .unwrap()
                .unwrap(),
        );
        let metadata = MetaPage::open(&indexrel);
        let segments = metadata.freeze_mutable_segments();
        assert_eq!(segments.len(), 1);

        flush_mutable_segments(&indexrel, &segments, &|_ctid| {
            // Arm cancellation after `vacuum_delay_point()` so Tantivy's foreground merge
            // observes `QueryCancelPending` via `MVCCDirectory::wants_cancel()`.
            unsafe {
                pg_sys::QueryCancelPending = 1;
                pg_sys::InterruptPending = 1;
            }
            false
        })
        .unwrap();
    }

    #[pg_test]
    unsafe fn test_vacuum_flushes_mutable_batches() {
        Spi::run(
            "CREATE TABLE vacuum_batches (id INT, message TEXT);
             CREATE INDEX vacuum_batches_idx ON vacuum_batches USING paradedb (id, message)
             WITH (mutable_segment_rows = 100, layer_sizes = '0', background_layer_sizes = '0');
             INSERT INTO vacuum_batches SELECT i, 'hello' FROM generate_series(1, 10) i;",
        )
        .unwrap();
        let indexrel = PgSearchRelation::open(
            Spi::get_one::<pg_sys::Oid>("SELECT 'vacuum_batches_idx'::regclass::oid")
                .unwrap()
                .unwrap(),
        );
        let metadata = MetaPage::open(&indexrel);
        let mut metas = metadata.segment_metas();
        let original = metas.list(None)[0];
        let mut ctids = original.mutable_snapshot(&indexrel).unwrap();
        ctids.sort_unstable();
        assert_eq!(ctids.len(), 10);
        metas
            .update_item(
                |entry| entry.segment_id() == original.segment_id(),
                |entry| entry.set_xmax(pg_sys::FrozenTransactionId),
            )
            .unwrap();
        for ctids in ctids.chunks(2) {
            let (content, mut items) = SegmentMetaEntryMutable::create(&indexrel);
            items.add_items(
                &ctids
                    .iter()
                    .copied()
                    .map(MutableSegmentEntry::Add)
                    .collect::<Vec<_>>(),
                None,
            );
            metas.add_items(
                &[SegmentMetaEntry::new_mutable(
                    SegmentId::generate_random(),
                    ctids.len() as u32,
                    pg_sys::InvalidTransactionId,
                    content,
                )],
                None,
            );
        }
        let segments = metadata.freeze_mutable_segments();
        assert_eq!(segments.len(), 5);
        flush_mutable_segments(&indexrel, &segments, &|ctid| ctids[4..8].contains(&ctid)).unwrap();
        let entries = metas
            .list(None)
            .into_iter()
            .filter(|entry| !entry.is_deleted())
            .collect::<Vec<_>>();
        assert!(entries.iter().all(|entry| !entry.is_mutable()));
        let mut counts = entries
            .iter()
            .map(|entry| entry.max_doc())
            .collect::<Vec<_>>();
        counts.sort_unstable();
        assert_eq!(counts, [2, 4]);
        assert_eq!(
            Spi::get_one::<i64>("SELECT count(*) FROM vacuum_batches WHERE message @@@ 'hello'")
                .unwrap(),
            Some(6),
        );
    }
}
