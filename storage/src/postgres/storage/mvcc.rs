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
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::{
    BM25PageSpecialData, LinkedList, block_number_is_valid, bm25_max_free_space,
};
use crate::postgres::storage::buffer::{Buffer, BufferManager};
use crate::postgres::storage::fsm::FreeSpaceManager;
use crate::postgres::storage::metadata::{CleanupAdmission, METAPAGE, MetaPage};
use crate::postgres::storage::{LinkedBytesList, XLOG_FPI_BATCH_SIZE};
use bytemuck::{Pod, Zeroable, bytes_of, cast_slice};
pub(crate) use itertools::kmerge as merge_sorted;
use pgrx::check_for_interrupts;
use pgrx::pg_sys::{self, BlockNumber, CommandId, FullTransactionId};
use std::iter;

mod blocks;
mod cache;
mod columnar;
mod run;
mod visibility;
use run::RunRef;
pub use visibility::{Outcome, Visibility, committed_xid, outcome};

const RUN_SLOTS: usize = BlockNumber::BITS as usize;
const PENDING_PER_PAGE: usize = bm25_max_free_space() / size_of::<Pending>();

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Chain {
    first: BlockNumber,
    pages: u32,
}

// A single WAL-logged root publishes all the chains. Only the active head
// accepts appends. Sealed work remains discoverable across a failed flush.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Root {
    active: Chain,
    waiting: Chain,
    draining: Chain,
    retry: Chain,
    runs: [RunRef; RUN_SLOTS],
}

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C, packed)]
struct Pending {
    ctid: u64,
    xmax: u64,         // zero for an already certified build/merge deletion
    snapshot_xid: u64, // top-level for DML, physical for a certified deletion
    cmax: CommandId,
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

pub fn enabled(index: &PgSearchRelation) -> bool {
    MetaPage::open(index).visibility_root().is_some()
}

/// Called once on a fresh index generation before admitting writers.
pub fn enable(index: &PgSearchRelation) {
    let mut meta = MetaPage::open(index);
    let mut bman = BufferManager::new(index);
    let mut root = bman.new_buffer();
    *root.init_page().contents_mut::<Root>() = Root::default();
    let block = root.number();
    drop(root);
    meta.set_visibility_root(block);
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
    let block = MetaPage::open(index)
        .visibility_root()
        .expect("missing delete directory");
    let mut bman = BufferManager::new(index);
    while entries.len() > 0 {
        let root = bman.get_buffer(block);
        let state = root.page().contents::<Root>();
        let head = state.active.first;
        if block_number_is_valid(head) {
            let mut buffer = bman.get_buffer_mut(head);
            let mut page = buffer.page_mut();
            while entries.len() > 0 && page.can_fit(size_of::<Pending>()) {
                assert!(page.append_bytes(bytes_of(&entries.next().unwrap())));
            }
            if entries.len() == 0 {
                return;
            }
        }
        drop(root);
        // Back off during a large, still-open transaction instead of repeatedly
        // rescanning its entire outstanding write set at every page boundary.
        if state.active.pages as usize >= XLOG_FPI_BATCH_SIZE
            && state.active.pages >= state.waiting.pages
            && !unsafe { pg_sys::IsInParallelMode() || pg_sys::ParallelWorkerNumber >= 0 }
        {
            compact(index, true, None);
        }
        let mut root = bman.get_buffer_mut(block);
        let state = root.page().contents::<Root>();
        if state.active.first != head {
            continue;
        }
        let mut new = bman.new_buffer();
        new.init_page()
            .special_mut::<BM25PageSpecialData>()
            .next_blockno = head;
        let first = new.number();
        drop(new);
        let pages = state.active.pages + 1;
        root.page_mut().contents_mut::<Root>().active = Chain { first, pages };
        drop(root);
    }
}

struct Directory<'a> {
    index: &'a PgSearchRelation,
    state: Root,
    _guard: CleanupAdmission,
}

impl<'a> Directory<'a> {
    fn read(index: &'a PgSearchRelation) -> Option<Self> {
        let meta = MetaPage::open(index);
        let block = meta.visibility_root()?;
        let guard = meta.page_lock(block, pg_sys::AccessShareLock as _, false)?;
        let state = BufferManager::new(index)
            .get_buffer(block)
            .page()
            .contents::<Root>();
        Some(Self {
            index,
            state,
            _guard: guard,
        })
    }

    fn pending(&self) -> impl Iterator<Item = Pending> + '_ {
        let Root {
            active,
            waiting,
            draining,
            retry,
            ..
        } = self.state;
        [active, waiting, draining, retry]
            .into_iter()
            .flat_map(|chain| records::<Pending>(self.index, chain.first))
    }

    fn runs(&self) -> impl Iterator<Item = impl Iterator<Item = Committed>> + '_ {
        self.state
            .segments(self.index)
            .into_iter()
            .map(|run| run.read(self.index))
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

pub fn flush(index: &PgSearchRelation) {
    compact(index, false, None);
}

/// After publishing permanent masks and draining readers, remove all retired
/// TIDs, including ones outside a partial index, before the heap reuses them.
pub fn vacuum(index: &PgSearchRelation, mut is_dead: impl FnMut(u64) -> bool) {
    compact(index, false, Some(&mut is_dead));
}

fn pages(index: &PgSearchRelation, mut block: BlockNumber) -> impl Iterator<Item = Buffer> + use<> {
    let bman = BufferManager::new(index);
    iter::from_fn(move || {
        if !block_number_is_valid(block) {
            return None;
        }
        check_for_interrupts();
        let buffer = bman.get_buffer(block);
        block = buffer.page().next_blockno();
        Some(buffer)
    })
}

fn records<T: Pod>(
    index: &PgSearchRelation,
    block: BlockNumber,
) -> impl Iterator<Item = T> + use<T> {
    let mut pages = pages(index, block);
    let mut page = Vec::with_capacity(bm25_max_free_space() / size_of::<T>());
    let mut offset = 0;
    iter::from_fn(move || {
        while offset == page.len() {
            let buffer = pages.next()?;
            page.clear();
            page.extend_from_slice(cast_slice(buffer.page().as_slice()));
            offset = 0;
        }
        offset += 1;
        Some(page[offset - 1])
    })
}

fn merge<I: Iterator<Item = Committed>>(
    inputs: impl Iterator<Item = I>,
) -> impl Iterator<Item = Committed> {
    let mut last = None;
    merge_sorted(inputs).filter(move |entry| last.replace(entry.ctid) != Some(entry.ctid))
}

struct Compaction<'a> {
    index: &'a PgSearchRelation,
    meta: MetaPage,
    block: BlockNumber,
    bman: BufferManager,
    state: Root,
    _writer: CleanupAdmission,
}

fn compact(
    index: &PgSearchRelation,
    opportunistic: bool,
    mut dead: Option<&mut dyn FnMut(u64) -> bool>,
) {
    let Some(mut job) = Compaction::acquire(index, opportunistic) else {
        return;
    };

    // Resume any interrupted batch before taking a new cut of the append list.
    let mut captured = false;
    loop {
        if job.state.draining.pages == 0 && job.state.retry.pages == 0 {
            if captured || !job.seal() {
                break;
            }
            captured = true;
        }
        job.flush_batch(&mut dead);
        if opportunistic {
            return;
        }
    }
    if let Some(dead) = dead {
        job.prune_runs(dead);
    }
}

impl<'a> Compaction<'a> {
    fn acquire(index: &'a PgSearchRelation, conditional: bool) -> Option<Self> {
        let meta = MetaPage::open(index);
        let block = meta.visibility_root()?;
        // Separate writer and publication locks so we never upgrade behind another writer.
        let writer = meta.page_lock(METAPAGE, pg_sys::ExclusiveLock as _, conditional)?;
        let bman = BufferManager::new(index);
        let state = bman.get_buffer(block).page().contents::<Root>();
        Some(Self {
            index,
            meta,
            block,
            bman,
            state,
            _writer: writer,
        })
    }

    fn seal(&mut self) -> bool {
        let mut root = self.bman.get_buffer_mut(self.block);
        let mut state = root.page().contents::<Root>();
        if state.active.pages == 0 && state.waiting.pages == 0 {
            return false;
        }
        state.draining = std::mem::take(&mut state.active);
        state.retry = std::mem::take(&mut state.waiting);
        *root.page_mut().contents_mut::<Root>() = state;
        self.state = state;
        true
    }

    fn flush_batch(&mut self, dead: &mut Option<&mut dyn FnMut(u64) -> bool>) {
        let mut pending = Vec::new();
        let mut recycled = Vec::new();
        for chain in [&mut self.state.draining, &mut self.state.retry] {
            while chain.pages > 0 && recycled.len() < XLOG_FPI_BATCH_SIZE {
                let buffer = self.bman.get_buffer(chain.first);
                let page = buffer.page();
                recycled.push(chain.first);
                pending.extend_from_slice(cast_slice::<u8, Pending>(page.as_slice()));
                chain.first = page.next_blockno();
                chain.pages -= 1;
            }
        }
        let mut outcomes = HashMap::default();
        let mut committed = Vec::new();
        pending.retain(|event| {
            let Pending {
                ctid, snapshot_xid, ..
            } = *event;
            if dead.as_mut().is_some_and(|is_dead| is_dead(ctid)) {
                return false;
            }
            match event.resolve(&mut outcomes) {
                Outcome::InProgress | Outcome::Unknown => true,
                Outcome::Aborted => false,
                Outcome::Committed => {
                    committed.push(Committed { ctid, snapshot_xid });
                    false
                }
            }
        });
        for batch in pending.chunks(PENDING_PER_PAGE) {
            let mut buffer = self.bman.new_buffer();
            let mut page = buffer.init_page();
            page.special_mut::<BM25PageSpecialData>().next_blockno = self.state.waiting.first;
            assert!(page.append_bytes(cast_slice(batch)));
            self.state.waiting.first = buffer.number();
            self.state.waiting.pages += 1;
        }
        let mut replaced = Vec::new();
        if !committed.is_empty() {
            replaced = self
                .state
                .insert(self.index, &committed)
                .expect("merging xmax segments");
        }
        self.publish(replaced);
        self.bman.fsm().extend(&mut self.bman, recycled.into_iter());
    }

    fn prune_runs(&mut self, dead: &mut dyn FnMut(u64) -> bool) {
        let replaced = self
            .state
            .prune(self.index, dead)
            .expect("pruning xmax segments");
        if !replaced.is_empty() {
            self.publish(replaced);
        }
    }

    fn publish(&mut self, replaced: Vec<BlockNumber>) {
        // New pages reach WAL before their root pointer. Drain only readers copying
        // data. Query execution already owns the bytes when we recycle the old pages.
        {
            let _publish = self
                .meta
                .page_lock(self.block, pg_sys::AccessExclusiveLock as _, false)
                .unwrap();
            let mut root = self.bman.get_buffer_mut(self.block);
            self.state.active = root.page().contents::<Root>().active;
            *root.page_mut().contents_mut::<Root>() = self.state;
        }
        for run in replaced {
            unsafe { LinkedBytesList::open(self.index, run).return_to_fsm() };
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::{
        Compaction, Directory, LinkedBytesList, Outcome, PENDING_PER_PAGE, Visibility,
        XLOG_FPI_BATCH_SIZE, dead_ctids, enable, enabled, flush, outcome, retire, retire_committed,
        vacuum, visibility::full_xid,
    };
    use crate::postgres::rel::PgSearchRelation;
    use pgrx::{Spi, pg_sys, pg_test, spi};
    use std::sync::Arc;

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
        retire_committed(&index, &deletes);
        flush(&index);
        assert_eq!(Directory::read(&index).unwrap().pending().count(), 0);
        let original = Visibility::load(&index, snapshot).unwrap();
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
        let catalog = dir.state.segments(&index);
        assert_eq!(catalog.len(), 1);
        let mut copy = dir.state;
        let spilled = vec![catalog[0]; copy.runs.len() + 1];
        assert!(copy.replace(&index, &spilled, vec![]).unwrap().is_empty());
        assert_eq!(copy.segments(&index), spilled);
        let replaced = copy.replace(&index, &catalog, vec![]).unwrap();
        assert_eq!(replaced.len(), 1);
        assert_eq!(copy.segments(&index), catalog);
        LinkedBytesList::open(&index, replaced[0]).return_to_fsm();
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
        retire(&index, 1, pg_sys::GetCurrentFullTransactionId(), 0);
        retire_committed(&index, &[(2, 0)]);
        flush(&index);
        let original = Directory::read(&index).unwrap().cached_runs();
        assert_eq!(original.len(), 1);
        if index.need_wal() {
            let warm = Directory::read(&index).unwrap().cached_runs();
            assert!(Arc::ptr_eq(&original[0], &warm[0]));
        }

        retire_committed(&index, &[(3, 0)]);
        // Simulate a cancelled flush between sealing the old chains and publishing its output.
        assert!(Compaction::acquire(&index, false).unwrap().seal());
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
