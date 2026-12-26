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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

use crate::api::HashMap;
use crate::index::directory::utils::SegmentUpdate;
use crate::index::mvcc::{IndexKind, MVCCDirectory};
use crate::postgres::rel::{AmCache, PgSearchRelation};
use crate::postgres::storage::LinkedItemList;
use crate::postgres::storage::block::block_number_is_valid;
use crate::postgres::storage::block::{
    LinkedList, PgItem, SegmentMetaEntry, SegmentMetaEntryContent, bm25_max_free_space,
};
use crate::postgres::storage::metadata::{CleanupAdmission, METAPAGE, MetaPage};
use bytemuck::{Pod, Zeroable, pod_read_unaligned};
use columnar::{DeleteRun, DeleteSegment, MAX_SEGMENT_BYTES, SEGMENT_ROWS};
pub(crate) use itertools::kmerge as merge_sorted;
use pgrx::pg_sys::{self, BlockNumber, CommandId, FullTransactionId};
use pgrx::{PgMemoryContexts, check_for_interrupts};
use segment::XmaxIndex;
pub(crate) use segment::xmax_metadata;
use std::cell::OnceCell;
use std::iter;
use std::slice;
use tantivy::index::SegmentId;

mod blocks;
mod cache;
mod columnar;
mod segment;
mod visibility;
pub use visibility::{Outcome, Visibility, committed_xid, outcome};

const PENDING_PER_PAGE: usize = bm25_max_free_space() / size_of::<Pending>();
// An append can overshoot the freeze threshold by one batch.
const MUTABLE_ROWS: usize = SEGMENT_ROWS - PENDING_PER_PAGE;

#[derive(Clone, Copy, Debug, Pod, Zeroable)]
#[repr(C, packed)]
struct Pending {
    ctid: u64,
    xmax: u64,         // zero for an already certified build/merge deletion
    snapshot_xid: u64, // top-level for DML, physical for a certified deletion
    cmax: CommandId,
}

impl From<Pending> for PgItem {
    fn from(mut event: Pending) -> Self {
        let size = size_of::<Pending>();
        let ptr = unsafe { PgMemoryContexts::CurrentMemoryContext.copy_ptr_into(&mut event, size) };
        Self(ptr.cast(), size)
    }
}

impl From<PgItem> for Pending {
    fn from(PgItem(ptr, size): PgItem) -> Self {
        assert_eq!(size, size_of::<Self>());
        pod_read_unaligned(unsafe { slice::from_raw_parts(ptr.cast(), size) })
    }
}

impl Pending {
    fn resolve(self, outcomes: &mut HashMap<u64, Outcome>) -> Outcome {
        if self.xmax == 0 {
            return Outcome::Committed;
        }
        let mut lookup = |xid| {
            *outcomes
                .entry(xid)
                .or_insert_with(|| unsafe { outcome(xid) })
        };
        match lookup(self.xmax) {
            Outcome::Committed if self.snapshot_xid != self.xmax => lookup(self.snapshot_xid),
            status => status,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Pod, Zeroable)]
#[repr(C)]
struct Committed {
    ctid: u64,
    snapshot_xid: u64,
}

fn visibility_root(index: &PgSearchRelation) -> Option<BlockNumber> {
    let cached = unsafe { (*AmCache::get(index.as_ptr())).visibility_root };
    if block_number_is_valid(cached) {
        return Some(cached);
    }
    let block = MetaPage::open(index).visibility_root()?;
    unsafe { (*AmCache::get(index.as_ptr())).visibility_root = block };
    Some(block)
}

pub fn enabled(index: &PgSearchRelation) -> bool {
    visibility_root(index).is_some()
}

/// Called once on a fresh index generation before admitting writers.
pub fn enable(index: &PgSearchRelation) {
    let segments = LinkedItemList::<SegmentMetaEntry>::create_with_fsm(index);
    MetaPage::open(index).set_visibility_root(segments.get_header_blockno());
}

pub fn retire(index: &PgSearchRelation, ctid: u64, xid: FullTransactionId, cid: CommandId) {
    let snapshot_xid = unsafe { pg_sys::GetTopFullTransactionId().value };
    append(
        index,
        iter::once(Pending {
            ctid,
            xmax: xid.value,
            snapshot_xid,
            cmax: cid,
        }),
    );
}

pub fn retire_committed(index: &PgSearchRelation, deletes: &[(u64, u64)]) {
    append(
        index,
        deletes.iter().map(|&(ctid, snapshot_xid)| Pending {
            ctid,
            xmax: 0,
            snapshot_xid,
            cmax: 0,
        }),
    );
}

fn append(index: &PgSearchRelation, mut entries: impl ExactSizeIterator<Item = Pending>) {
    if entries.len() == 0 {
        return;
    }
    let block = visibility_root(index).expect("missing xmax catalog");
    let mut metas = LinkedItemList::open(index, block);
    while entries.len() > 0 {
        let batch: Vec<_> = entries.by_ref().take(PENDING_PER_PAGE).collect();
        let appended = unsafe { metas.append_mutable(index, &batch, MUTABLE_ROWS) };
        if appended.frozen
            && !unsafe { pg_sys::IsInParallelMode() || pg_sys::ParallelWorkerNumber >= 0 }
        {
            maintain(index, Flush::Foreground, None);
        }
    }
}

fn events(index: &PgSearchRelation, entry: &SegmentMetaEntry) -> Vec<Pending> {
    let SegmentMetaEntryContent::Mutable(log) = entry.content else {
        unreachable!()
    };
    let list = LinkedItemList::open(index, log.header_block);
    let count = entry.max_doc() as usize;
    let events = unsafe { list.list(Some(count)) };
    assert_eq!(events.len(), count, "truncated xmax log");
    events
}

struct Directory<'a> {
    index: &'a PgSearchRelation,
    entries: Vec<SegmentMetaEntry>,
    committed: OnceCell<XmaxIndex>,
    _guard: CleanupAdmission,
}

impl<'a> Directory<'a> {
    fn read(index: &'a PgSearchRelation) -> Option<Self> {
        let meta = MetaPage::open(index);
        let block = meta.visibility_root()?;
        let guard = meta.page_lock(block, pg_sys::AccessShareLock as _, false)?;
        let entries = unsafe { LinkedItemList::open(index, block).list(None) };
        Some(Self {
            index,
            entries,
            committed: OnceCell::new(),
            _guard: guard,
        })
    }

    fn pending(&self) -> impl Iterator<Item = Pending> + '_ {
        self.entries
            .iter()
            .filter(|e| e.is_mutable())
            .flat_map(|e| events(self.index, e))
    }

    fn segments(&self) -> impl Iterator<Item = &SegmentMetaEntry> {
        self.entries.iter().filter(|e| !e.is_mutable())
    }

    fn load(&self, entry: &SegmentMetaEntry) -> DeleteSegment {
        self.committed
            .get_or_init(|| {
                XmaxIndex::open(MVCCDirectory::open(self.index, IndexKind::Xmax))
                    .expect("opening xmax index")
            })
            .read(entry)
            .expect("reading xmax segment")
    }

    fn runs(&self) -> impl Iterator<Item = impl Iterator<Item = Committed>> + '_ {
        self.segments().map(|entry| self.load(entry).into_rows())
    }
}

/// A compressed TidStore can hold more TIDs than fit unpacked. In that
/// case VACUUM falls back to testing live documents against the store.
pub fn dead_ctids(index: &PgSearchRelation, is_dead: impl Fn(u64) -> bool) -> Option<Vec<u64>> {
    const BYTES_PER_KB: usize = 1024;
    let budget = (unsafe { pg_sys::maintenance_work_mem } as usize).saturating_mul(BYTES_PER_KB);
    let limit = budget / size_of::<u64>();
    let dir = Directory::read(index)?;
    let pending = dir.pending().map(|entry| entry.ctid);
    let committed = dir.runs().flatten().map(|entry| entry.ctid);
    let mut dead = Vec::new();
    for ctid in pending.chain(committed).filter(|&ctid| is_dead(ctid)) {
        if dead.len() == limit {
            return None;
        }
        if dead.len() == dead.capacity() {
            let capacity = (dead.len() + 1).next_power_of_two().min(limit);
            dead.reserve_exact(capacity - dead.len());
        }
        dead.push(ctid);
    }
    drop(dir);
    dead.sort_unstable();
    dead.dedup();
    Some(dead)
}

enum Flush<'a> {
    Foreground,
    Idle(&'a HashMap<SegmentId, usize>),
    All,
}

pub fn sweep(index: &PgSearchRelation, idle: &HashMap<SegmentId, usize>) {
    maintain(index, Flush::Idle(idle), None);
}

pub fn flush(index: &PgSearchRelation) {
    maintain(index, Flush::All, None);
}

/// After publishing permanent masks and draining readers, remove all retired
/// TIDs, including ones outside a partial index, before the heap reuses them.
pub fn vacuum(index: &PgSearchRelation, mut is_dead: impl FnMut(u64) -> bool) {
    maintain(index, Flush::All, Some(&mut is_dead));
}

fn merge<I: Iterator<Item = Committed>>(
    inputs: impl Iterator<Item = I>,
) -> impl Iterator<Item = Committed> {
    let mut last = None;
    merge_sorted(inputs).filter(move |entry| last.replace(entry.ctid) != Some(entry.ctid))
}

fn maintain(
    index: &PgSearchRelation,
    mode: Flush<'_>,
    mut dead: Option<&mut dyn FnMut(u64) -> bool>,
) {
    let meta = MetaPage::open(index);
    let Some(block) = meta.visibility_root() else {
        return;
    };
    let Some(_writer) = meta.page_lock(
        METAPAGE,
        pg_sys::ExclusiveLock as _,
        !matches!(mode, Flush::All),
    ) else {
        return;
    };
    let mut metas = LinkedItemList::<SegmentMetaEntry>::open(index, block);
    let frozen = unsafe {
        metas.freeze_mutable_segments_matching(|entry| match mode {
            Flush::Foreground => {
                matches!(entry.content, SegmentMetaEntryContent::Mutable(m) if m.frozen)
            }
            Flush::Idle(idle) => idle.get(&entry.segment_id()) == Some(&entry.num_docs()),
            Flush::All => true,
        })
    };
    // A long transaction can fill many segments. Bound work on the writing backend.
    let limit = if matches!(mode, Flush::Foreground) {
        1
    } else {
        frozen.len()
    };
    for entry in frozen.into_iter().take(limit) {
        check_for_interrupts();
        let mut outcomes = HashMap::default();
        let mut pending = events(index, &entry);
        let mut committed = Vec::new();
        pending.retain(|event| {
            if dead.as_mut().is_some_and(|test| test(event.ctid)) {
                return false;
            }
            match event.resolve(&mut outcomes) {
                Outcome::InProgress | Outcome::Unknown => true,
                Outcome::Aborted => false,
                Outcome::Committed => {
                    committed.push(Committed {
                        ctid: event.ctid,
                        snapshot_xid: event.snapshot_xid,
                    });
                    false
                }
            }
        });
        if pending.len() == entry.max_doc() as usize {
            continue;
        }

        let directory = MVCCDirectory::open(index, IndexKind::Xmax);
        let mut update = SegmentUpdate::default();
        update.previous_ids.insert(entry.segment_id());
        let segment = if committed.is_empty() {
            None
        } else {
            let xmax = XmaxIndex::open(directory.clone()).expect("opening xmax index");
            Some(
                xmax.insert(&committed, &mut update.previous_ids)
                    .expect("writing xmax segment"),
            )
        };
        update.segments = segment.as_slice();
        if !pending.is_empty() {
            update
                .mutable
                .push(unsafe { SegmentMetaEntry::from_items(index, &pending, true) });
        }
        directory
            .publish(update, None)
            .expect("publishing xmax segment");
    }
    if let Some(dead) = dead {
        let directory = MVCCDirectory::open(index, IndexKind::Xmax);
        let xmax = XmaxIndex::open(directory.clone()).expect("opening xmax index");
        let mut update = SegmentUpdate::default();
        let mut segments = Vec::new();
        for entry in directory.all_entries().values() {
            check_for_interrupts();
            let output = xmax.prune(entry, dead).expect("vacuuming xmax segment");
            if output
                .as_ref()
                .is_some_and(|new| new.id() == entry.segment_id())
            {
                continue;
            }
            update.previous_ids.insert(entry.segment_id());
            segments.extend(output);
        }
        if !update.previous_ids.is_empty() {
            update.segments = &segments;
            directory
                .publish(update, None)
                .expect("publishing vacuumed xmax segments");
        }
    }
}

pub(crate) fn lock_xmax_catalog(
    page: &MetaPage,
    catalog: &LinkedItemList<SegmentMetaEntry>,
) -> CleanupAdmission {
    page.page_lock(
        catalog.get_header_blockno(),
        pg_sys::AccessExclusiveLock as _,
        false,
    )
    .unwrap()
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::{
        Directory, Outcome, PENDING_PER_PAGE, Visibility, dead_ctids, enable, enabled, flush,
        outcome, retire, retire_committed, vacuum, visibility::full_xid,
    };
    use super::{Pending, sweep};
    use crate::api::HashMap;
    use crate::index::mvcc::{IndexKind, MVCCDirectory};
    use crate::postgres::rel::PgSearchRelation;
    use crate::postgres::storage::block::SegmentMetaEntryContent;
    use crate::postgres::storage::metadata::MetaPage;
    use crate::postgres::storage::{LinkedItemList, XLOG_FPI_BATCH_SIZE};
    use pgrx::{Spi, pg_sys, pg_test, spi};
    use std::sync::Arc;
    use tantivy::{Directory as _, Index};

    #[pg_test]
    unsafe fn directory_rollover_and_reuse() -> spi::Result<()> {
        Spi::run(
            "CREATE TABLE mvcc_queue (id bigint PRIMARY KEY, body text) USING heap;
             CREATE INDEX mvcc_queue_idx ON mvcc_queue USING paradedb (id, body)",
        )?;
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'mvcc_queue_idx'::regclass::oid")?.unwrap();
        let index = PgSearchRelation::with_lock(oid, pg_sys::RowExclusiveLock as _);
        assert!(!enabled(&index));
        enable(&index);
        let snapshot = pg_sys::GetActiveSnapshot();
        let count = (PENDING_PER_PAGE * XLOG_FPI_BATCH_SIZE * 2 + 1) as u64;
        let deletes: Vec<_> = (1..=count).rev().map(|i| ((i << 16) | 1, 0)).collect();
        let (batch, remaining) = deletes.split_at(PENDING_PER_PAGE * XLOG_FPI_BATCH_SIZE);
        retire_committed(&index, batch);
        Spi::run("SET LOCAL work_mem = '64kB'")?;
        assert!(Visibility::load(&index, snapshot).is_none());
        retire_committed(&index, remaining);
        flush(&index);
        assert_eq!(Directory::read(&index).unwrap().pending().count(), 0);
        let original = Visibility::load(&index, snapshot).expect("compressed deletes fit work_mem");
        Spi::run("RESET work_mem")?;
        assert!(
            original
                .deleted_ctids()
                .eq(deletes.iter().rev().map(|&(ctid, _)| ctid))
        );

        let first = deletes[0].0;
        retire_committed(&index, &[(first, 0)]);
        vacuum(&index, |ctid| ctid == first);
        let retained = dead_ctids(&index, |_| true).unwrap();
        assert_eq!(retained.len(), count as usize - 1);
        assert!(!retained.contains(&first));
        assert!(original.is_deleted(first));
        assert!(
            Visibility::load(&index, snapshot)
                .unwrap()
                .is_visible(first, 0)
        );

        let mut command = *snapshot;
        let xid = pg_sys::GetCurrentFullTransactionId();
        retire(&index, first, xid, command.curcid);
        flush(&index);
        assert_eq!(Directory::read(&index).unwrap().pending().count(), 1);
        assert!(
            !Visibility::load(&index, &mut command)
                .unwrap()
                .is_deleted(first)
        );
        command.curcid += 1;
        assert!(
            Visibility::load(&index, &mut command)
                .unwrap()
                .is_deleted(first)
        );
        vacuum(&index, |_| true);
        assert!(!Visibility::load(&index, snapshot).unwrap().has_deletes());
        Ok(())
    }

    #[pg_test]
    unsafe fn directory_merges_interleaved_deletes() -> spi::Result<()> {
        Spi::run(
            "CREATE TABLE mvcc_merge (id bigint PRIMARY KEY, body text) USING heap;
             INSERT INTO mvcc_merge VALUES (1, 'apple');
             CREATE INDEX mvcc_merge_idx ON mvcc_merge USING paradedb (id, body)",
        )?;
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'mvcc_merge_idx'::regclass::oid")?.unwrap();
        let index = PgSearchRelation::with_lock(oid, pg_sys::RowExclusiveLock as _);
        enable(&index);
        let snapshot = pg_sys::GetActiveSnapshot();
        const BATCHES: u64 = 8;
        const ROWS: u64 = 4096;
        for batch in 1..=BATCHES {
            let deletes: Vec<_> = (0..ROWS)
                .rev()
                .map(|row| (row * BATCHES + batch, 0))
                .collect();
            retire_committed(&index, &deletes);
            flush(&index);
        }
        let dir = Directory::read(&index).unwrap();
        assert_eq!(dir.segments().count(), 1);
        {
            let xmax = MVCCDirectory::open(&index, IndexKind::Xmax);
            let search = MVCCDirectory::open(&index, IndexKind::Search);
            let deletes = Index::open(xmax.clone()).unwrap();
            let docs = Index::open(search.clone()).unwrap();
            assert!(deletes.schema().get_field("xmax").is_ok());
            assert!(deletes.schema().get_field("body").is_err());
            assert!(docs.schema().get_field("body").is_ok());
            assert!(docs.schema().get_field("xmax").is_err());
            let metas = deletes.searchable_segment_metas().unwrap();
            let indexed = docs.searchable_segment_metas().unwrap();
            assert_eq!(metas.len(), 1);
            assert_eq!(metas[0].max_doc(), (ROWS * BATCHES) as u32);
            assert_eq!(indexed.len(), 1);
            assert_eq!(indexed[0].max_doc(), 1);
            assert_ne!(indexed[0].id(), metas[0].id());
            let files = xmax.list_managed_files().unwrap();
            let search_files = search.list_managed_files().unwrap();
            assert!(!files.is_empty() && !search_files.is_empty());
            assert!(files.is_disjoint(&search_files));
        }
        assert!(
            dir.runs()
                .flatten()
                .map(|row| row.ctid)
                .eq(1..=ROWS * BATCHES)
        );
        drop(dir);
        let before = Visibility::load(&index, snapshot).unwrap();
        retire_committed(&index, &[(3, 0), (3, 0), (1, 0)]);
        flush(&index);
        vacuum(&index, |id| id % 2 == 0);
        let after = Visibility::load(&index, snapshot).unwrap();
        assert!(before.deleted_ctids().eq(1..=ROWS * BATCHES));
        assert!(after.deleted_ctids().eq((1..=ROWS * BATCHES).step_by(2)));
        Ok(())
    }

    #[pg_test]
    unsafe fn directory_resume_sealed_batches() -> spi::Result<()> {
        Spi::run(
            "CREATE TABLE mvcc_sealed (id bigint PRIMARY KEY, body text) USING heap;
             CREATE INDEX mvcc_sealed_idx ON mvcc_sealed USING paradedb (id, body)",
        )?;
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'mvcc_sealed_idx'::regclass::oid")?.unwrap();
        let index = PgSearchRelation::with_lock(oid, pg_sys::RowExclusiveLock as _);
        enable(&index);
        let mut command = *pg_sys::GetActiveSnapshot();
        command.curcid = 1;
        retire_committed(&index, &[(2, 0)]);
        let pending = Visibility::load(&index, &mut command).unwrap();
        assert!(pending.deleted_ctids().eq([2]));
        if index.need_wal() {
            let warm = Visibility::load(&index, &mut command).unwrap();
            assert!(Arc::ptr_eq(&pending.runs[0], &warm.runs[0]));
        }
        retire(&index, 1, pg_sys::GetCurrentFullTransactionId(), 0);
        let local = Visibility::load(&index, &mut command).unwrap();
        assert!(local.deleted_ctids().eq([1, 2]));
        command.curcid = 0;
        assert!(
            Visibility::load(&index, &mut command)
                .unwrap()
                .deleted_ctids()
                .eq([2])
        );
        command.curcid = 1;
        flush(&index);
        let original = Visibility::load(&index, &mut command).unwrap();
        assert_eq!(original.runs.len(), 2);
        if index.need_wal() {
            let warm = Visibility::load(&index, &mut command).unwrap();
            assert!(Arc::ptr_eq(&original.runs[1], &warm.runs[1]));
        }

        retire_committed(&index, &[(3, 0)]);
        // Simulate a cancelled flush after freezing, before publication.
        let block = MetaPage::open(&index).visibility_root().unwrap();
        let mut metas = LinkedItemList::open(&index, block);
        assert!(!metas.freeze_mutable_segments_matching(|_| true).is_empty());
        retire_committed(&index, &[(4, 0)]);
        let before = Visibility::load(&index, &mut command).unwrap();
        assert!(before.deleted_ctids().eq(1..=4));
        flush(&index);
        let after = Visibility::load(&index, &mut command).unwrap();
        assert!(after.deleted_ctids().eq(before.deleted_ctids()));
        assert_eq!(Directory::read(&index).unwrap().pending().count(), 1);
        vacuum(&index, |id| id == 2 || id == 3);
        let latest = Visibility::load(&index, &mut command).unwrap();
        assert!(latest.deleted_ctids().eq([1, 4]));
        assert!(before.deleted_ctids().eq(1..=4));
        Ok(())
    }

    #[pg_test]
    unsafe fn directory_sweep_respects_published_prefix() -> spi::Result<()> {
        Spi::run(
            "CREATE TABLE mvcc_idle (id int PRIMARY KEY, body text) USING heap;
             CREATE INDEX mvcc_idle_idx ON mvcc_idle USING paradedb (id, body)",
        )?;
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'mvcc_idle_idx'::regclass::oid")?.unwrap();
        let index = PgSearchRelation::with_lock(oid, pg_sys::RowExclusiveLock as _);
        enable(&index);
        retire_committed(&index, &[(1, 0)]);
        let metas = MetaPage::open(&index).xmax_segment_metas().unwrap();
        let entry = metas.list(None)[0];
        let SegmentMetaEntryContent::Mutable(log) = entry.content else {
            panic!("missing pending log")
        };
        let mut idle = HashMap::default();
        idle.insert(entry.segment_id(), entry.num_docs());

        // An interrupted append wrote the item but never published its new bound.
        LinkedItemList::open(&index, log.header_block).add_items(
            &[Pending {
                ctid: 99,
                xmax: 0,
                snapshot_xid: 0,
                cmax: 0,
            }],
            None,
        );
        let old = Directory::read(&index).unwrap();
        retire_committed(&index, &[(2, 0)]);
        assert!(old.pending().map(|e| e.ctid).eq([1]));
        drop(old);
        sweep(&index, &idle);
        let latest = Directory::read(&index).unwrap();
        assert!(latest.pending().map(|e| e.ctid).eq([1, 2]));
        assert_eq!(latest.segments().count(), 0);
        drop(latest);

        idle.insert(entry.segment_id(), 2);
        sweep(&index, &idle);
        let latest = Directory::read(&index).unwrap();
        assert_eq!(latest.pending().count(), 0);
        assert!(latest.runs().flatten().map(|e| e.ctid).eq([1, 2]));
        Ok(())
    }

    #[pg_test]
    unsafe fn directory_aborted_child() -> spi::Result<()> {
        Spi::run(
            "CREATE TABLE mvcc_child (id bigint PRIMARY KEY, body text) USING heap;
             CREATE INDEX mvcc_child_idx ON mvcc_child USING paradedb (id, body);
             DO $$
             DECLARE child bigint;
             BEGIN
               BEGIN
                 INSERT INTO mvcc_child(id) VALUES (1) RETURNING xmin::text::bigint INTO child;
                 RAISE EXCEPTION 'rollback';
               EXCEPTION WHEN raise_exception THEN
                 INSERT INTO mvcc_child(id) VALUES (child);
               END;
             END $$",
        )?;
        let child = Spi::get_one::<i64>("SELECT id FROM mvcc_child")?.unwrap();
        let xid = pg_sys::FullTransactionId {
            value: full_xid(
                u32::try_from(child).unwrap().into(),
                pg_sys::ReadNextFullTransactionId().value,
            ),
        };
        assert_eq!(outcome(xid.value), Outcome::Aborted);
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'mvcc_child_idx'::regclass::oid")?.unwrap();
        let index = PgSearchRelation::with_lock(oid, pg_sys::RowExclusiveLock as _);
        enable(&index);
        retire(&index, 1, xid, 0);
        let mut command = *pg_sys::GetActiveSnapshot();
        command.curcid = 1;
        assert!(
            Visibility::load(&index, &mut command)
                .unwrap()
                .is_visible(1, 0)
        );
        flush(&index);
        assert_eq!(Directory::read(&index).unwrap().pending().count(), 0);
        Ok(())
    }
}
