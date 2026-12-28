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

use super::utils::{
    ResolvedVacuumReplacement, VacuumDeleteReplacement, load_metas, save_new_metas, save_schema,
    save_settings, save_vacuum_deletes,
};
use crate::api::{HashMap, HashSet};
use crate::index::reader::io_stats::Trace;
use crate::index::segment_component::SegmentComponentReader;
use crate::index::writer::index::SerialIndexWriter;
use crate::index::writer::segment_component::{SegmentComponentWriter, SharedCheckpoint};
use crate::postgres::buffile::{self, TempFileOwner};
use crate::postgres::customscan::mpp::run_on_main_thread;
use crate::postgres::heap::{
    ExpressionState, HeapDocFetcher, HeapFetchState, RecentlyDeadExternalToast,
};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::MAX_BUFFERS_TO_EXTEND_BY;
use crate::postgres::storage::block::{
    CTID_MAP_EXT, DeleteEntry, FileEntry, MVCCEntry, STATS_EXT, SegmentFileDetails,
    SegmentMetaEntry, SegmentMetaEntryContent, SegmentMetaEntryMutable, bm25_max_free_space,
};
use crate::postgres::storage::buffer::{BufferManager, PinnedBuffer};
use crate::postgres::storage::metadata::{CleanupAdmission, MetaPage};
use crate::postgres::storage::mutable_cache::{self, MutableCacheKey};
use crate::postgres::utils::ActiveSnapshotGuard;
use common::dst;
use parking_lot::Mutex;
use pgrx::{PgTupleDesc, pg_sys};
use std::any::Any;
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::error::Error;
use std::fmt::{Debug, Display};
use std::io::{Read, Seek, SeekFrom, Write};
use std::panic::panic_any;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::{io, result};
use tantivy::directory::error::{
    DeleteError, LockError, OpenDirectoryError, OpenReadError, OpenWriteError,
};
use tantivy::directory::{
    DirectoryLock, DirectoryPanicHandler, FileHandle, FileSlice, InnerWritePtr, Lock, RamDirectory,
    TempFilePtr, WatchCallback, WatchHandle,
};
use tantivy::index::{SegmentId, SegmentMetaInventory};
use tantivy::{Directory, IndexMeta, SegmentMeta, TantivyError};

/// By default Tantivy writes 8192 bytes at a time (the `BufWriter` default).
/// We want to write more at a time so we can allocate chunks of blocks all at once,
/// which creates less lock contention than allocating one block at a time.
pub const BUFWRITER_CAPACITY: usize = bm25_max_free_space() * MAX_BUFFERS_TO_EXTEND_BY;

/// PostgreSQL-owned spill file for Tantivy merge-local temporary payloads.
///
/// `BufFileCreateTemp(false)` registers the file with PostgreSQL's resource
/// owner and temporary-file accounting, so it is removed on normal close,
/// transaction abort, backend exit, or process failure. It never enters the
/// immutable segment-component map.
pub(super) struct PgTempFile {
    file: TempFileOwner<*mut pg_sys::BufFile>,
}

impl PgTempFile {
    pub(super) fn create() -> Self {
        let file = unsafe { buffile::create_temp_buffile() };
        Self {
            file: TempFileOwner::new(file),
        }
    }
}

impl Read for PgTempFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file
            .with(|file| Ok(unsafe { buffile::buffile_read(file, buf) }))
    }
}

impl Write for PgTempFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.with(|file| {
            unsafe { buffile::buffile_write(file, buf) };
            Ok(buf.len())
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for PgTempFile {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        if position != SeekFrom::Start(0) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "PostgreSQL quantization spill files support rewind only",
            ));
        }
        self.file.with(|file| {
            unsafe { buffile::buffile_seek(file, 0, 0, 0) }.map_err(io::Error::other)?;
            Ok(0)
        })
    }
}

pub use crate::postgres::storage::block::{MutableChunkBounds, MutableSegmentVersion};

/// One segment of a [`SegmentView`], in the origin reader's ordinal position.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SegmentViewEntry {
    pub id: SegmentId,
    pub docs: SegmentViewDocs,
    /// Once prepared for parallel workers: `Some` pins a cache generation; `None` uses the query snapshot.
    pub mutable_generation: Option<u64>,
}

/// What the origin reader knew about the segment's documents. Mirrors the
/// [`SegmentMetaEntryContent`] split: immutable content is fixed on disk, mutable content is
/// materialized per open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SegmentViewDocs {
    /// Fixed on disk, so a replaying reader gets the same documents from the segment id alone.
    /// The counts ride along only because `EXPLAIN ANALYZE` renders per-segment doc counts out
    /// of the shared state rather than out of a reader.
    Immutable { max_doc: u32, num_deleted_docs: u32 },
    /// The whole mutable segment at the captured log version; every replaying reader
    /// must use the same version.
    MutableWhole(MutableSegmentVersion),
    /// One independently materialized chunk of an append-only mutable segment.
    MutableChunk(MutableChunkBounds),
    /// Nothing known: the view only pins the segment set. See
    /// [`SegmentView::from_unordered_ids`].
    IdOnly,
}

impl SegmentViewDocs {
    /// What `SegmentReader::max_doc()` reports for this segment under this view.
    pub fn max_doc(self) -> u32 {
        match self {
            SegmentViewDocs::Immutable { max_doc, .. } => max_doc,
            SegmentViewDocs::MutableWhole(bound) => bound.live_docs(),
            SegmentViewDocs::MutableChunk(range) => range.num_docs(),
            SegmentViewDocs::IdOnly => 0,
        }
    }

    /// What `SegmentReader::num_deleted_docs()` reports for this segment under this view.
    /// Zero for a mutable segment: materialization skips removed ctids instead of carrying
    /// a delete bitset.
    pub fn num_deleted_docs(self) -> u32 {
        match self {
            SegmentViewDocs::Immutable {
                num_deleted_docs, ..
            } => num_deleted_docs,
            SegmentViewDocs::MutableWhole(_)
            | SegmentViewDocs::MutableChunk(_)
            | SegmentViewDocs::IdOnly => 0,
        }
    }

    pub fn mutable_bound(self) -> Option<MutableSegmentVersion> {
        match self {
            SegmentViewDocs::MutableWhole(bound) => Some(bound),
            SegmentViewDocs::MutableChunk(range) => Some(MutableSegmentVersion {
                max_doc: range.end,
                num_deleted_docs: 0,
            }),
            _ => None,
        }
    }
}

impl SegmentViewEntry {
    pub fn source_id(&self) -> SegmentId {
        match self.docs {
            SegmentViewDocs::MutableChunk(range) => range.map_segment_id(self.id),
            _ => self.id,
        }
    }

    pub fn max_doc(&self) -> u32 {
        self.docs.max_doc()
    }

    pub fn num_deleted_docs(&self) -> u32 {
        self.docs.num_deleted_docs()
    }

    pub fn mutable_bound(&self) -> Option<MutableSegmentVersion> {
        self.docs.mutable_bound()
    }
}

/// A reader's segment order and document bounds. [`Self::for_parallel_workers`] also freezes the
/// mutable representation so other readers of the same index can replay it.
///
/// Packed `(segment_ord, doc_id)` addresses and per-segment term ordinals travel between
/// readers opened in different processes (a JoinScan leader, its MPP workers, the readers a
/// worker rebuilds for a scan that sits behind a network boundary). Those addresses are only
/// meaningful against the reader that produced them, so every reader of one source in one query
/// must expose the same ordinal order and, for mutable segments, materialize the same document
/// set. Opening with [`MvccSatisfies::ParallelWorker`] over this view gives that: the listed
/// segments in the listed order, mutable segments bounded by the origin's view.
///
/// The data sits behind an `Arc`, so clones are cheap even at thousands of segments.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SegmentView {
    inner: Arc<SegmentViewInner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct SegmentViewInner {
    entries: Vec<SegmentViewEntry>,
    ordinals: HashMap<SegmentId, usize>,
}

impl SegmentView {
    pub fn new(entries: Vec<SegmentViewEntry>) -> Self {
        let ordinals = entries
            .iter()
            .enumerate()
            .map(|(ord, e)| (e.id, ord))
            .collect();
        Self {
            inner: Arc::new(SegmentViewInner { entries, ordinals }),
        }
    }

    /// Capture the view of `segment_readers` (in ordinal order), taking mutable bounds from
    /// `directory`. Both must come from the same open.
    pub fn capture(segment_readers: &[tantivy::SegmentReader], directory: &MVCCDirectory) -> Self {
        let mutable = directory.mutable_views();
        Self::new(
            segment_readers
                .iter()
                .map(|reader| {
                    let id = reader.segment_id();
                    let docs = match mutable.get(&id) {
                        Some(docs) => *docs,
                        None => SegmentViewDocs::Immutable {
                            max_doc: reader.max_doc(),
                            num_deleted_docs: reader.num_deleted_docs(),
                        },
                    };
                    SegmentViewEntry {
                        id,
                        docs,
                        mutable_generation: None,
                    }
                })
                .collect(),
        )
    }

    /// Freeze mutable representations for parallel workers, using the directory that supplied this view.
    pub fn for_parallel_workers(mut self, directory: &MVCCDirectory) -> Self {
        for entry in &mut Arc::make_mut(&mut self.inner).entries {
            if entry.mutable_bound().is_some() {
                entry.mutable_generation = directory.mutable_replay_generation(&entry.id);
            }
        }
        self
    }

    /// A view that only pins the segment set. Ordinal order is the iterator's (arbitrary for a
    /// set), and it carries no replay data, so it is only for readers whose addresses never
    /// leave the process (an aggregation worker).
    pub fn from_unordered_ids(ids: impl IntoIterator<Item = SegmentId>) -> Self {
        Self::new(
            ids.into_iter()
                .map(|id| SegmentViewEntry {
                    id,
                    docs: SegmentViewDocs::IdOnly,
                    mutable_generation: None,
                })
                .collect(),
        )
    }

    pub fn entries(&self) -> &[SegmentViewEntry] {
        &self.inner.entries
    }

    pub fn len(&self) -> usize {
        self.inner.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.entries.is_empty()
    }

    pub fn contains(&self, id: &SegmentId) -> bool {
        self.inner.ordinals.contains_key(id)
    }

    pub fn ids(&self) -> impl Iterator<Item = SegmentId> + '_ {
        self.inner.entries.iter().map(|e| e.id)
    }

    /// The origin reader's ordinal for `id`.
    pub fn ordinal_of(&self, id: &SegmentId) -> Option<usize> {
        self.inner.ordinals.get(id).copied()
    }

    pub fn mutable_bound(&self, id: &SegmentId) -> Option<MutableSegmentVersion> {
        self.entries()
            .iter()
            .filter(|entry| entry.source_id() == *id)
            .filter_map(SegmentViewEntry::mutable_bound)
            .max_by_key(|bound| (bound.max_doc, bound.num_deleted_docs))
    }

    pub fn source_ids(&self) -> HashSet<SegmentId> {
        self.entries()
            .iter()
            .map(SegmentViewEntry::source_id)
            .collect()
    }

    /// Returns the leading immutable-only prefix of this view.
    ///
    /// `MVCCDirectory::load_metas` sorts all immutable segments before mutable segments, so
    /// retaining only the leading immutable prefix preserves canonical `SegmentOrdinal`s `0..k`
    /// on remote workers that cannot materialize mutable segments from a remote heap.
    pub fn immutable_prefix(&self) -> Self {
        let mut seen_non_immutable = false;
        let mut entries = Vec::new();
        for entry in self.entries() {
            if matches!(entry.docs, SegmentViewDocs::Immutable { .. }) {
                debug_assert!(
                    !seen_non_immutable,
                    "SegmentView::immutable_prefix: immutable segment appeared after mutable segment"
                );
                if seen_non_immutable {
                    break;
                }
                entries.push(entry.clone());
            } else {
                seen_non_immutable = true;
            }
        }
        Self::new(entries)
    }
}

/// Describes how a `MVCCDirectory` should resolve segment visibility.  Note that
/// this enum is purposely non-cloneable.  Wrap it with an [`Arc`] if you need that.  Because of
/// the [`MvccSatisfies::ParallelWorker`] variant, cloning could be incredibly expensive when
/// an index has many (thousands!) of segments.
#[derive(Debug, PartialEq, Eq)]
pub enum MvccSatisfies {
    /// Replay exactly the given view; see [`SegmentView`]. The publisher must keep its cleanup
    /// lock until replay ends because a worker can open on the other lock.
    ParallelWorker(SegmentView),
    /// Replay immutable segments from the given view on a remote worker without relying on
    /// leader-side shared-buffer pins. Accepts only live, non-deleted, immutable segments and
    /// returns an error instead of panicking if any segment is missing or retired.
    RemoteWorker(SegmentView),
    /// Read only the largest segment visible to the active snapshot (preferring non-empty
    /// persisted segments over mutable segments), for estimates.
    ///
    /// TODO: <https://github.com/paradedb/paradedb/issues/6976> will maintain index-wide summary
    /// statistics for query estimation, replacing single-segment sampling.
    LargestSegment,
    /// Read all segments visible to the active snapshot.
    Snapshot,
    /// Read all non-retired segments, regardless of snapshot visibility,
    /// so VACUUM can find dead CTIDs.
    Vacuum,
    /// Materialize and merge frozen mutable segments using only the CTIDs that
    /// survived VACUUM's deletion callback, without fetching dead heap tuples.
    VacuumMerge {
        live_ctids: HashMap<SegmentId, Vec<u64>>,
    },
    /// Read non-retired segments eligible for merging. Mutable segments must be
    /// frozen unless mutable segments have been disabled on the index.
    Mergeable,
}

impl MvccSatisfies {
    pub fn directory(self, index_relation: &PgSearchRelation) -> MVCCDirectory {
        MVCCDirectory::with_mvcc_style(index_relation, self)
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum LoadedSegmentMetaEntry {
    Persisted {
        meta: SegmentMetaEntry,
    },
    Memory {
        meta: SegmentMetaEntry,
        tantivy_meta: SegmentMeta,
        range: Option<MutableChunkBounds>,
        entry: SegmentMetaEntryMutable,
        // Resolved lazily on first read: loaded from the shared-memory mutable segment cache if
        // present, or indexed by whichever process touches it first and published to shared memory.
        directory: Arc<OnceLock<MaterializedMutableSegment>>,
        // Once captured, replay uses this cache generation or the query snapshot.
        replay_generation: Arc<OnceLock<Option<u64>>>,
    },
}

/// An in-memory index built from a mutable segment's heap rows, with metadata
/// for parallel readers to replay it and for merges to safely replace the original.
#[derive(Debug)]
pub(crate) struct MaterializedMutableSegment<D = Arc<dyn Directory>> {
    directory: D,
    cache_generation: Option<u64>,
    /// Newest transaction ID from dead heap versions omitted while indexing.
    /// Logged in WAL on replacement to cancel standby snapshots that could still
    /// see those versions. InvalidTransactionId means no conflict was found.
    snapshot_conflict_horizon: pg_sys::TransactionId,
    /// Heap CTIDs skipped because recently dead external TOAST values are unsafe
    /// to read. A merge preserves them in bounded frozen mutable segments to retry later.
    pub(crate) deferred_ctids: Vec<u64>,
}

impl LoadedSegmentMetaEntry {
    fn pintest_blockno(&self) -> pg_sys::BlockNumber {
        match self {
            Self::Persisted { meta, .. } => meta.pintest_blockno(),
            Self::Memory { entry, .. } => entry.pintest_blockno(),
        }
    }
}

/// Combine only materialized segments being retired, using PostgreSQL's wraparound order.
fn retired_snapshot_conflict_horizon(
    horizons: impl IntoIterator<Item = (SegmentId, pg_sys::TransactionId)>,
    retained_ids: &HashSet<SegmentId>,
) -> pg_sys::TransactionId {
    let mut latest = pg_sys::InvalidTransactionId;
    for (id, horizon) in horizons {
        if !retained_ids.contains(&id)
            && horizon != pg_sys::InvalidTransactionId
            && (latest == pg_sys::InvalidTransactionId
                || unsafe { pg_sys::TransactionIdFollows(horizon, latest) })
        {
            latest = horizon;
        }
    }
    latest
}

/// A component this directory opened for writing: where it starts, its length as it grows, and
/// its checkpoint once the writer made one.
#[derive(Debug)]
struct NewFile {
    entry: FileEntry,
    total_bytes: Arc<AtomicUsize>,
    checkpoint: SharedCheckpoint,
}
/// Tantivy Directory trait implementation over block storage
/// This Directory implementation respects Postgres MVCC visibility rules
/// and should back all Tantivy Indexes used in insert and scan operations
#[derive(Debug, Clone)]
pub struct MVCCDirectory {
    pub io_stats: Option<Trace>,
    //
    // NB:  Directories get cloned, **A LOT**, by tantivy.  As such, it should be cheap, especially
    // in terms of memory usage, to clone this struct.
    //
    indexrel: PgSearchRelation,
    pub(crate) mvcc_style: Arc<MvccSatisfies>,

    // keep a cache of readers behind an Arc<Mutex<_>> so that if/when this MVCCDirectory is
    // cloned, we don't lose all the work we did originally creating the FileHandler impls.  And
    // it's cloned a lot!
    readers: Arc<Mutex<HashMap<PathBuf, Arc<dyn FileHandle>>>>,
    new_files: Arc<Mutex<HashMap<PathBuf, NewFile>>>,

    // a lazily loaded [`IndexMeta`], which is only created once per MVCCDirectory instance
    // we cannot tolerate tantivy calling `load_metas()` multiple times and giving it a different
    // answer
    loaded_metas: Arc<OnceLock<tantivy::Result<IndexMeta>>>,
    pub(crate) all_entries: Arc<Mutex<HashMap<SegmentId, LoadedSegmentMetaEntry>>>,
    pin_cushion: Arc<Mutex<Option<PinCushion>>>,
    total_segment_count: Arc<AtomicUsize>,
    total_docs: Arc<AtomicUsize>,
    heap_fetch_state: Arc<OnceLock<HeapFetchState>>,
    expression_state: Arc<OnceLock<ExpressionState>>,
}

unsafe impl Send for MVCCDirectory {}
unsafe impl Sync for MVCCDirectory {}

impl MVCCDirectory {
    pub fn parallel_worker(index_relation: &PgSearchRelation, view: SegmentView) -> Self {
        Self::with_mvcc_style(index_relation, MvccSatisfies::ParallelWorker(view))
    }

    pub fn remote_worker(index_relation: &PgSearchRelation, view: SegmentView) -> Self {
        Self::with_mvcc_style(index_relation, MvccSatisfies::RemoteWorker(view))
    }

    pub fn indexrel(&self) -> &PgSearchRelation {
        &self.indexrel
    }

    pub fn with_mvcc_style(index_relation: &PgSearchRelation, mvcc_style: MvccSatisfies) -> Self {
        Self {
            io_stats: None,
            indexrel: Clone::clone(index_relation),
            mvcc_style: Arc::new(mvcc_style),

            readers: Default::default(),
            new_files: Default::default(),
            loaded_metas: Default::default(),
            pin_cushion: Default::default(),
            all_entries: Default::default(),
            total_segment_count: Default::default(),
            total_docs: Default::default(),
            heap_fetch_state: Default::default(),
            expression_state: Default::default(),
        }
    }

    /// Take over this directory's pins on the segments it loaded. See [`SegmentPins`].
    pub fn segment_pins(&self, cleanup_admission: Arc<CleanupAdmission>) -> SegmentPins {
        SegmentPins {
            _pin_cushion: self.pin_cushion.clone(),
            _mutable_entries: self.all_entries.clone(),
            _cleanup_admission: cleanup_admission,
        }
    }

    /// A short name for the visibility style, for diagnostics that must not print a whole
    /// [`SegmentView`].
    pub fn mvcc_style_name(&self) -> &'static str {
        match &*self.mvcc_style {
            MvccSatisfies::ParallelWorker(_) => "parallel-worker replay",
            MvccSatisfies::RemoteWorker(_) => "remote-worker replay",
            MvccSatisfies::LargestSegment => "largest segment",
            MvccSatisfies::Snapshot => "snapshot",
            MvccSatisfies::Vacuum => "vacuum",
            MvccSatisfies::VacuumMerge { .. } => "vacuum merge",
            MvccSatisfies::Mergeable => "mergeable",
        }
    }

    /// The bound each loaded mutable segment was materialized from.
    pub fn mutable_bounds(&self) -> HashMap<SegmentId, MutableSegmentVersion> {
        self.mutable_views()
            .into_iter()
            .filter_map(|(id, docs)| docs.mutable_bound().map(|bound| (id, bound)))
            .collect()
    }

    fn mutable_views(&self) -> HashMap<SegmentId, SegmentViewDocs> {
        self.all_entries
            .lock()
            .iter()
            .filter_map(|(id, lsme)| match lsme {
                LoadedSegmentMetaEntry::Persisted { .. } => None,
                LoadedSegmentMetaEntry::Memory { meta, range, .. } => Some((
                    *id,
                    match range {
                        Some(range) => SegmentViewDocs::MutableChunk(*range),
                        None => SegmentViewDocs::MutableWhole(meta.mutable_bound().unwrap()),
                    },
                )),
            })
            .collect()
    }

    fn mutable_replay_generation(&self, segment_id: &SegmentId) -> Option<u64> {
        run_on_main_thread(|_| {
            let Some(LoadedSegmentMetaEntry::Memory {
                meta,
                range,
                directory,
                replay_generation,
                ..
            }) = self.all_entries.lock().get(segment_id).cloned()
            else {
                return None;
            };
            *replay_generation.get_or_init(|| {
                if let Some(materialized) = directory.get() {
                    return materialized.cache_generation;
                }
                if crate::gucs::enable_mutable_segment_cache() {
                    let mut key = MutableCacheKey::for_segment(&self.indexrel, &meta).unwrap();
                    if let Some(range) = range {
                        key.start_doc = range.start;
                        key.bound = MutableSegmentVersion {
                            max_doc: range.end,
                            num_deleted_docs: 0,
                        };
                    }
                    if let Some((cached, generation)) = mutable_cache::get(&key, None) {
                        let _ = directory.set(MaterializedMutableSegment {
                            directory: cached,
                            cache_generation: Some(generation),
                            snapshot_conflict_horizon: pg_sys::InvalidTransactionId,
                            deferred_ctids: Vec::new(),
                        });
                        return Some(generation);
                    }
                }
                None
            })
        })
    }

    /// If the given SegmentId is a mutable segment, return true.
    pub fn is_mutable(&self, segment_id: &SegmentId) -> bool {
        self.all_entries
            .lock()
            .get(segment_id)
            .map(|lsme| match lsme {
                LoadedSegmentMetaEntry::Persisted { .. } => false,
                LoadedSegmentMetaEntry::Memory { .. } => true,
            })
            .unwrap_or(false)
    }

    /// Whether a mutable segment's in-memory index has been built. `None` for a persisted
    /// segment or an unknown id.
    #[cfg(any(test, feature = "pg_test"))]
    pub fn mutable_segment_materialized(&self, segment_id: &SegmentId) -> Option<bool> {
        self.all_entries
            .lock()
            .get(segment_id)
            .and_then(|entry| match entry {
                LoadedSegmentMetaEntry::Memory { directory, .. } => Some(directory.get().is_some()),
                LoadedSegmentMetaEntry::Persisted { .. } => None,
            })
    }

    #[cfg(any(test, feature = "pg_test"))]
    pub fn cached_reader_count_for_segment(&self, segment_id: &SegmentId) -> usize {
        self.readers
            .lock()
            .keys()
            .filter(|path| path.segment_id() == Some(*segment_id))
            .count()
    }

    pub(crate) fn memory_directory(
        &self,
        segment_id: &SegmentId,
    ) -> anyhow::Result<Option<Arc<dyn Directory>>> {
        let entry = self.all_entries.lock().get(segment_id).cloned();
        let Some(LoadedSegmentMetaEntry::Memory {
            meta,
            tantivy_meta,
            range,
            directory,
            replay_generation,
            ..
        }) = entry
        else {
            return Ok(None);
        };
        if directory.get().is_none() {
            run_on_main_thread(|_| {
                if directory.get().is_some() {
                    return Ok(());
                }
                let build = |query_visible| {
                    let _snapshot_guard = ActiveSnapshotGuard::ensure();
                    index_memory_segment(self, &tantivy_meta, &meta, range, query_visible)
                };
                let mut key = MutableCacheKey::for_segment(&self.indexrel, &meta).expect(
                    "LoadedSegmentMetaEntry::Memory should have a mutable SegmentMetaEntry",
                );
                if let Some(range) = range {
                    key.start_doc = range.start;
                    key.bound = MutableSegmentVersion {
                        max_doc: range.end,
                        num_deleted_docs: 0,
                    };
                }
                let materialized = if matches!(
                    &*self.mvcc_style,
                    MvccSatisfies::Snapshot
                        | MvccSatisfies::ParallelWorker(_)
                        | MvccSatisfies::LargestSegment
                ) {
                    let cached = match replay_generation.get() {
                        Some(Some(generation)) => {
                            let (directory, generation) =
                                mutable_cache::get(&key, Some(*generation)).ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "mutable segment cache generation is no longer pinned"
                                    )
                                })?;
                            Some((directory, Some(generation)))
                        }
                        Some(None) => None,
                        None => match mutable_cache::get_or_build(&key, || {
                            build(!crate::gucs::enable_mutable_segment_cache())
                                .map(|materialized| materialized.directory)
                        }) {
                            Ok(cached) => Some(cached),
                            Err(error) if error.is::<RecentlyDeadExternalToast>() => None,
                            Err(error) => return Err(error),
                        },
                    };
                    let (directory, cache_generation) = match cached {
                        Some((directory, generation @ Some(_))) => (directory, generation),
                        Some((directory, None)) if !crate::gucs::enable_mutable_segment_cache() => {
                            (directory, None)
                        }
                        _ => (Arc::new(build(true)?.directory) as Arc<dyn Directory>, None),
                    };
                    MaterializedMutableSegment {
                        directory,
                        cache_generation,
                        snapshot_conflict_horizon: pg_sys::InvalidTransactionId,
                        deferred_ctids: Vec::new(),
                    }
                } else {
                    // Maintenance must recheck heap visibility instead of retaining cached dead rows.
                    let materialized = build(false)?;
                    MaterializedMutableSegment {
                        directory: Arc::new(materialized.directory) as Arc<dyn Directory>,
                        cache_generation: None,
                        snapshot_conflict_horizon: materialized.snapshot_conflict_horizon,
                        deferred_ctids: materialized.deferred_ctids,
                    }
                };
                let _ = directory.set(materialized);
                Ok(())
            })?;
        }
        Ok(directory
            .get()
            .map(|materialized| materialized.directory.clone()))
    }

    fn file_entry(&self, path: &Path) -> tantivy::Result<Arc<dyn FileHandle>> {
        let file_name = path
            .file_name()
            .expect("path should have a filename")
            .to_str()
            .expect("path should be valid UTF8");
        let uuid_string = &file_name[..file_name.find('.').unwrap_or(file_name.len())];
        let segment_id = SegmentId::from_uuid_string(uuid_string)
            .map_err(|e| TantivyError::InvalidArgument(e.to_string()))?;

        let Some(meta_entry) = self.all_entries.lock().get(&segment_id).cloned() else {
            return Err(TantivyError::OpenDirectoryError(
                OpenDirectoryError::DoesNotExist(path.to_path_buf()),
            ));
        };

        match meta_entry {
            LoadedSegmentMetaEntry::Persisted { meta } => {
                let SegmentMetaEntryContent::Immutable(entry) = &meta.content else {
                    unreachable!(
                        "LoadedSegmentMetaEntry::Persisted should have an immutable SegmentMetaEntry"
                    );
                };
                let Some(file_entry) = entry.file_entry(uuid_string, path) else {
                    return Err(TantivyError::OpenDirectoryError(
                        OpenDirectoryError::DoesNotExist(path.to_path_buf()),
                    ));
                };
                Ok(Arc::new(unsafe {
                    SegmentComponentReader::new(
                        &self.indexrel,
                        file_entry,
                        self.io_stats.as_ref().and_then(|stats| {
                            path.component_type()
                                .map(|component| stats.component(&component))
                        }),
                    )
                }))
            }
            LoadedSegmentMetaEntry::Memory { .. } => {
                // Mutable segments have neither plugin component; avoid materializing them for a probe.
                if matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some(STATS_EXT | CTID_MAP_EXT)
                ) {
                    return Err(TantivyError::OpenDirectoryError(
                        OpenDirectoryError::DoesNotExist(path.to_path_buf()),
                    ));
                }
                let dir = self
                    .memory_directory(&segment_id)
                    .map_err(|error| TantivyError::SystemError(error.to_string()))?
                    .expect("mutable segment should have a memory directory");
                let file_handle = dir.get_file_handle(path).map_err(|err| match err {
                    OpenReadError::FileDoesNotExist(missing) => {
                        TantivyError::OpenDirectoryError(OpenDirectoryError::DoesNotExist(missing))
                    }
                    other => other.into(),
                })?;
                Ok(file_handle)
            }
        }
    }

    /// Drop the pins that are held on the specified [`SegmentId`]s.
    ///
    /// This includes the pages that the cached readers of their files keep pinned.
    ///
    /// # Safety
    ///
    /// This does not remove the segments themselves from being accessible by Tantivy, which means
    /// that attempts to use these segments after dropping their pins will likely lead to incorrect
    /// behavior.  It is the callers responsibility to ensure this does not happen.
    pub unsafe fn drop_pins(&mut self, segment_ids: &[SegmentId]) -> tantivy::Result<()> {
        // Lock `readers` first, as `get_file_handle` does.
        let mut readers = self.readers.lock();
        let mut all_entries = self.all_entries.lock();
        let mut pin_cushion = self.pin_cushion.lock();
        let pin_cushion = pin_cushion
            .as_mut()
            .expect("pin_cushion should have been initialized by now");
        let mut dropped_mutable_ids = HashSet::default();
        for segment_id in segment_ids {
            let entry = all_entries.remove(segment_id).ok_or_else(|| {
                TantivyError::SystemError(format!("segment {segment_id} not found in pin cushion"))
            })?;
            pin_cushion.remove(entry.pintest_blockno());

            match entry {
                LoadedSegmentMetaEntry::Persisted { meta, .. } => {
                    for path in meta.get_component_paths() {
                        readers.remove(&path);
                    }
                }
                LoadedSegmentMetaEntry::Memory { .. } => {
                    dropped_mutable_ids.insert(*segment_id);
                }
            }
        }
        if !dropped_mutable_ids.is_empty() {
            readers.retain(|path, _| {
                !path
                    .segment_id()
                    .is_some_and(|id| dropped_mutable_ids.contains(&id))
            });
        }

        Ok(())
    }

    /// Release materialized in-memory directories and cached file handles for skipped mutable
    /// segments while keeping their buffer pins intact.
    pub fn drop_materialized(&mut self, segment_ids: &[SegmentId]) {
        let mut readers = self.readers.lock();
        let mut all_entries = self.all_entries.lock();
        let mut evicted_ids = HashSet::default();
        for segment_id in segment_ids {
            if let Some(LoadedSegmentMetaEntry::Memory { directory, .. }) =
                all_entries.get_mut(segment_id)
            {
                *directory = Arc::new(OnceLock::new());
                evicted_ids.insert(*segment_id);
            }
        }
        if !evicted_ids.is_empty() {
            readers.retain(|path, _| {
                !path
                    .segment_id()
                    .is_some_and(|id| evicted_ids.contains(&id))
            });
        }
    }

    pub unsafe fn drop_pin(&mut self, segment_id: &SegmentId) -> Option<()> {
        let all_entries = self.all_entries.lock();

        let pintest_blockno = all_entries.get(segment_id)?.pintest_blockno();
        let mut pin_cushion = self.pin_cushion.lock();
        let pin_cushion = pin_cushion.as_mut()?;

        pin_cushion.remove(pintest_blockno);
        Some(())
    }

    pub fn all_entries(&self) -> HashMap<SegmentId, SegmentMetaEntry> {
        self.all_entries
            .lock()
            .iter()
            .map(|(id, entry)| match entry {
                LoadedSegmentMetaEntry::Persisted { meta, .. } => (*id, meta.clone()),
                LoadedSegmentMetaEntry::Memory { meta, .. } => (*id, meta.clone()),
            })
            .collect()
    }

    /// Atomically publish immutable segment retirements and copy-on-write `.del` replacements
    /// produced by `ambulkdelete`.
    pub fn commit_vacuum_deletes(
        &self,
        fully_deleted_ids: &[SegmentId],
        replacements: &[VacuumDeleteReplacement],
    ) -> tantivy::Result<()> {
        if fully_deleted_ids.is_empty() && replacements.is_empty() {
            return Ok(());
        }

        let resolved = {
            let mut new_files = self.new_files.lock();
            replacements
                .iter()
                .map(|rep| {
                    let file = new_files.remove(&rep.delete_path).ok_or_else(|| {
                        TantivyError::InternalError(format!(
                            "missing newly written delete file `{}` for segment `{}`",
                            rep.delete_path.display(),
                            rep.retired_segment_id
                        ))
                    })?;
                    Ok(ResolvedVacuumReplacement {
                        retired_segment_id: rep.retired_segment_id,
                        delete_entry: DeleteEntry {
                            file_entry: FileEntry {
                                starting_block: file.entry.starting_block,
                                total_bytes: file.total_bytes.load(Ordering::Relaxed),
                            },
                            num_deleted_docs: rep.num_deleted_docs,
                        },
                        replacement_segment_id: rep.replacement_segment_id,
                    })
                })
                .collect::<tantivy::Result<Vec<_>>>()?
        };

        unsafe {
            save_vacuum_deletes(&self.indexrel, fully_deleted_ids, &resolved)
                .map_err(|err| TantivyError::InternalError(err.to_string()))?;
        }
        Ok(())
    }

    /// Return the live document count in this directory's materialized view.
    pub fn segment_num_docs(&self, segment_id: &SegmentId) -> Option<usize> {
        self.all_entries
            .lock()
            .get(segment_id)
            .map(|entry| match entry {
                LoadedSegmentMetaEntry::Persisted { meta, .. } => meta.num_docs(),
                LoadedSegmentMetaEntry::Memory {
                    tantivy_meta,
                    directory,
                    ..
                } => {
                    tantivy_meta.num_docs() as usize
                        - directory
                            .get()
                            .map_or(0, |materialized| materialized.deferred_ctids.len())
                }
            })
    }

    /// Returns the [`AtomicUsize`] where the number of segments that survive [`load_metas()`]'
    /// visibility checking gets stored once [`load_metas()`] has actually been called.
    ///
    /// An implementation detail behind the value calculation is that there's special casing for
    /// [`MvccSatisfies::LargestSegment`] in that it will use the count of **all** "Snapshot"-visible
    /// segments rather than `1` (one).
    pub fn total_segment_count(&self) -> Arc<AtomicUsize> {
        self.total_segment_count.clone()
    }

    pub fn total_docs(&self) -> Arc<AtomicUsize> {
        self.total_docs.clone()
    }
}

impl Directory for MVCCDirectory {
    /// Returns a segment reader that implements std::io::Read
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let reader: Result<Arc<dyn FileHandle>, OpenReadError> =
            match self.readers.lock().entry(path.to_path_buf()) {
                Entry::Occupied(reader) => Ok(reader.get().clone()),
                Entry::Vacant(vacant) => match self.file_entry(path) {
                    Ok(file_handle) => Ok(vacant.insert(file_handle).clone()),
                    Err(err) => {
                        let file_entry = if let Some(file) = self.new_files.lock().get(path) {
                            FileEntry {
                                starting_block: file.entry.starting_block,
                                total_bytes: file.total_bytes.load(Ordering::Relaxed),
                            }
                        } else if let TantivyError::OpenDirectoryError(
                            OpenDirectoryError::DoesNotExist(missing),
                        ) = err
                        {
                            // Not in the catalog and not an uncommitted write:
                            // surface tantivy's missing-file variant so probing
                            // readers (see `file_entry`) can take their absent
                            // path instead of failing on an opaque IoError.
                            return Err(OpenReadError::FileDoesNotExist(missing));
                        } else {
                            return Err(OpenReadError::IoError {
                                io_error: io::Error::other(err.to_string()).into(),
                                filepath: PathBuf::from(path),
                            });
                        };
                        Ok(vacant
                            .insert(Arc::new(unsafe {
                                SegmentComponentReader::new_uncommitted(
                                    &self.indexrel,
                                    file_entry,
                                    self.io_stats.as_ref().and_then(|stats| {
                                        path.component_type()
                                            .map(|component| stats.component(&component))
                                    }),
                                )
                            }))
                            .clone())
                    }
                },
            };
        reader
    }
    /// The reader resolves blocks through the checkpoint the writer shared, and is not cached: a
    /// read of `path` after its writer terminates opens the finished component.
    ///
    /// No read overlaps a write. The writer refuses a write while the reader is open, and no
    /// reader opens once bytes follow the checkpoint: the writer buffers, so those bytes could
    /// reach the prefix's last page under it.
    fn open_unfinished(&self, path: &Path, len: usize) -> Result<FileSlice, OpenReadError> {
        let refused = |reason: String| {
            OpenReadError::wrap_io_error(
                io::Error::new(io::ErrorKind::InvalidInput, reason),
                path.to_path_buf(),
            )
        };
        let (starting_block, blocks) = {
            let new_files = self.new_files.lock();
            let file = new_files
                .get(path)
                .ok_or_else(|| refused("file is not open for writing".to_string()))?;
            let checkpoint = file
                .checkpoint
                .get()
                .ok_or_else(|| refused("file is not checkpointed".to_string()))?;
            if len > checkpoint.len {
                return Err(refused(format!(
                    "{len} bytes requested of a file checkpointed at {} bytes",
                    checkpoint.len
                )));
            }
            if file.total_bytes.load(Ordering::Relaxed) != checkpoint.len {
                return Err(refused("file was written after its checkpoint".to_string()));
            }
            (file.entry.starting_block, checkpoint.blocks.clone())
        };
        let reader = unsafe {
            SegmentComponentReader::new_unfinished(
                &self.indexrel,
                FileEntry {
                    starting_block,
                    total_bytes: len,
                },
                blocks,
                self.io_stats.as_ref().and_then(|stats| {
                    path.component_type()
                        .map(|component| stats.component(&component))
                }),
            )
        };
        Ok(FileSlice::new(Arc::new(reader)))
    }

    /// delete is called by Tantivy's garbage collection
    /// We handle this ourselves in amvacuumcleanup
    fn delete(&self, _path: &Path) -> result::Result<(), DeleteError> {
        Ok(())
    }

    // Internally, Tantivy only uses this for meta.json, which should always exist
    fn exists(&self, _path: &Path) -> Result<bool, OpenReadError> {
        Ok(true)
    }

    /// Returns a segment writer that implements std::io::Write.
    ///
    /// Rejects duplicate opens of an already-staged path so component files remain write-once.
    fn open_write_inner(&self, path: &Path) -> result::Result<InnerWritePtr, OpenWriteError> {
        if self.new_files.lock().contains_key(path) {
            return Err(OpenWriteError::FileAlreadyExists(path.to_path_buf()));
        }
        let writer = unsafe { SegmentComponentWriter::new(&self.indexrel, path) };
        match self.new_files.lock().entry(path.to_path_buf()) {
            Entry::Occupied(_) => {
                return Err(OpenWriteError::FileAlreadyExists(path.to_path_buf()));
            }
            Entry::Vacant(vacant) => {
                vacant.insert(NewFile {
                    entry: writer.file_entry(),
                    total_bytes: writer.total_bytes(),
                    checkpoint: writer.checkpointed(),
                });
            }
        }
        Ok(Box::new(writer))
    }

    fn open_temp_file(&self) -> io::Result<TempFilePtr> {
        Ok(Box::new(PgTempFile::create()))
    }

    /// atomic_read is used by Tantivy to read from managed.json and meta.json
    /// This function should never be called by our Tantivy fork because we read from them ourselves
    fn atomic_read(&self, _path: &Path) -> result::Result<Vec<u8>, OpenReadError> {
        unimplemented!("atomic_read should not be called");
    }

    /// atomic_write is used by Tantivy to write to managed.json, meta.json, and create .lock files
    /// This function should never be called by our Tantivy fork because we write to managed.json and meta.json ourselves
    fn atomic_write(&self, _path: &Path, _data: &[u8]) -> io::Result<()> {
        unimplemented!("atomic_write should not be called");
    }

    /// Postgres block storage handles flushing to disk for us
    /// We do not need to and should not implement this ourselves
    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }

    // We have done the work to ensure that Tantivy locks are not needed, only Postgres locks
    // This is a no-op, returning a lock doesn't actually lock anything
    fn acquire_lock(&self, lock: &Lock) -> result::Result<DirectoryLock, LockError> {
        Ok(DirectoryLock::from(Box::new(Lock {
            filepath: lock.filepath.clone(),
            is_blocking: true,
        })))
    }

    // Tantivy only uses this API to detect new commits to implement the
    // `OnCommitWithDelay` `ReloadPolicy`. We do not want this reload policy in Postgres.
    fn watch(&self, _watch_callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        unimplemented!("OnCommitWithDelay ReloadPolicy not supported");
    }

    /// Returns a list of all visible segment components to Tantivy,
    /// identified by `<uuid>.<ext>` PathBufs
    fn list_managed_files(&self) -> tantivy::Result<std::collections::HashSet<PathBuf>> {
        let _io = self
            .io_stats
            .as_ref()
            .map(|stats| stats.external("Metadata"));
        unsafe {
            Ok(MetaPage::open(&self.indexrel)
                .segment_metas()
                .list(None)
                .iter()
                .filter(|entry| entry.visible())
                .flat_map(|entry| entry.get_component_paths())
                .collect())
        }
    }

    // This is intentionally a no-op
    // This function is called by Tantivy in two places: during garbage collection and when a new segment is created
    // In the garbage collection case, we want to handle this ourselves because we need to do transaction visibility checks
    // In the new segment case, we want to handle this ourselves because we also store the segment's byte length and
    // block numbers alongside the path
    fn register_files_as_managed(
        &self,
        _files: Vec<PathBuf>,
        _overwrite: bool,
    ) -> tantivy::Result<()> {
        Ok(())
    }

    /// Saves a Tantivy IndexMeta to block storage
    fn save_metas(
        &self,
        meta: &IndexMeta,
        previous_meta: &IndexMeta,
        payload: &mut (dyn Any + '_),
    ) -> tantivy::Result<()> {
        let mut file_entries = HashMap::default();
        let (payload, from_new_files) =
            if let Some(payload) = payload.downcast_mut::<HashMap<PathBuf, FileEntry>>() {
                (payload, false)
            } else {
                for (path, file) in self.new_files.lock().iter() {
                    file_entries.insert(
                        path.clone(),
                        FileEntry {
                            starting_block: file.entry.starting_block,
                            total_bytes: file.total_bytes.load(Ordering::Relaxed),
                        },
                    );
                }
                (&mut file_entries, true)
            };

        // Save Schema and IndexSettings if this is the first time
        save_schema(&self.indexrel, &meta.schema)
            .map_err(|err| tantivy::TantivyError::SchemaError(err.to_string()))?;

        save_settings(&self.indexrel, &meta.index_settings)
            .map_err(|err| tantivy::TantivyError::InternalError(err.to_string()))?;

        // An empty replacement still needs to retire the previous segments.
        if meta.segments.is_empty() && previous_meta.segments.is_empty() {
            return Ok(());
        }

        // Only publication retires indexed content. Lazy reads and abandoned merges must
        // not cancel standby snapshots, and a multi-segment merge needs just one record.
        let retained_ids: HashSet<_> = meta.segments.iter().map(|segment| segment.id()).collect();
        let (horizon, deferred_ctids) = {
            let entries = self.all_entries.lock();
            let materialized = previous_meta
                .segments
                .iter()
                .filter_map(|segment| {
                    if retained_ids.contains(&segment.id()) {
                        return None;
                    }
                    let LoadedSegmentMetaEntry::Memory { directory, .. } =
                        entries.get(&segment.id())?
                    else {
                        return None;
                    };
                    directory
                        .get()
                        .map(|materialized| (segment.id(), materialized))
                })
                .collect::<Vec<_>>();
            let horizon = retired_snapshot_conflict_horizon(
                materialized
                    .iter()
                    .map(|(id, materialized)| (*id, materialized.snapshot_conflict_horizon)),
                &retained_ids,
            );
            let deferred_ctids = materialized
                .iter()
                .flat_map(|(_, materialized)| materialized.deferred_ctids.iter().copied())
                .collect::<Vec<_>>();
            (horizon, deferred_ctids)
        };
        unsafe {
            crate::postgres::storage::log_snapshot_conflict(&self.indexrel, horizon);
            save_new_metas(
                &self.indexrel,
                meta,
                previous_meta,
                payload,
                &deferred_ctids,
            )
            .map_err(|err| tantivy::TantivyError::InternalError(err.to_string()))?;
        }

        if from_new_files {
            // Drop paths consumed by `save_new_metas`, keeping any staged files for segments not
            // yet published so subsequent commits on this directory never see stale files for
            // already-committed segments.
            self.new_files
                .lock()
                .retain(|path, _| payload.contains_key(path));
        }

        Ok(())
    }

    fn load_metas(&self, inventory: &SegmentMetaInventory) -> tantivy::Result<IndexMeta> {
        let _io = self
            .io_stats
            .as_ref()
            .map(|stats| stats.external("Metadata"));
        let loaded_metas = self.loaded_metas.get_or_init(|| unsafe {
            match load_metas(
                &self.indexrel,
                inventory,
                &self.mvcc_style,
                self.indexrel
                    .schema()
                    .unwrap_or_else(|e| panic!("{e}"))
                    .tantivy_schema(),
            ) {
                Err(e) => Err(e),
                Ok(mut loaded) => {
                    // [dst correctness] the visible segment set contains no duplicate
                    // SegmentId. A duplicate would make a segment double-counted/double-read for
                    // this snapshot (wrong result counts) and corrupt the parallel-worker claim
                    // accounting.
                    dst::observe!(|| {
                        let loaded_entry_count = loaded.entries.len();
                        let unique_segment_count = loaded
                            .entries
                            .iter()
                            .map(|entry| entry.segment_id())
                            .collect::<HashSet<_>>()
                            .len();
                        dst::assert_always!(
                            unique_segment_count == loaded_entry_count,
                            "pg_search: load_metas visible segment set has unique segment ids",
                            &::serde_json::json!({
                                "loaded_entry_count": loaded_entry_count,
                                "unique_segment_count": unique_segment_count,
                            })
                        );
                    });

                    let mut all_entries = HashMap::default();
                    let mut segment_metas = Vec::new();
                    for (entry, tantivy_meta) in
                        loaded.entries.into_iter().zip(&loaded.meta.segments)
                    {
                        match &entry.content {
                            SegmentMetaEntryContent::Immutable(_) => {
                                all_entries.insert(
                                    entry.segment_id(),
                                    LoadedSegmentMetaEntry::Persisted { meta: entry },
                                );
                                segment_metas.push(tantivy_meta.clone());
                            }
                            SegmentMetaEntryContent::Mutable(content) => {
                                let content = *content;
                                let mut chunks = Vec::new();
                                match &*self.mvcc_style {
                                    MvccSatisfies::ParallelWorker(view) => {
                                        for captured in view.entries().iter().filter(|captured| {
                                            captured.source_id() == entry.segment_id()
                                        }) {
                                            let range = match captured.docs {
                                                SegmentViewDocs::MutableChunk(range) => Some(range),
                                                _ => None,
                                            };
                                            chunks.push(range);
                                        }
                                    }
                                    MvccSatisfies::Snapshot | MvccSatisfies::LargestSegment
                                        if entry.num_deleted_docs() == 0
                                            && crate::gucs::enable_mutable_segment_cache() =>
                                    {
                                        let key =
                                            MutableCacheKey::for_segment(&self.indexrel, &entry)
                                                .unwrap();
                                        chunks.extend(
                                            mutable_cache::plan_chunks(&key).into_iter().map(Some),
                                        );
                                    }
                                    _ => chunks.push(None),
                                }
                                for range in chunks {
                                    let chunk_meta = match range {
                                        Some(range) => inventory.new_segment_meta(
                                            range.map_segment_id(entry.segment_id()),
                                            range.num_docs(),
                                        ),
                                        None => tantivy_meta.clone(),
                                    };
                                    all_entries.insert(
                                        chunk_meta.id(),
                                        LoadedSegmentMetaEntry::Memory {
                                            meta: entry.clone(),
                                            tantivy_meta: chunk_meta.clone(),
                                            range,
                                            entry: content,
                                            directory: Arc::new(OnceLock::new()),
                                            replay_generation: Arc::new(match &*self.mvcc_style {
                                                MvccSatisfies::ParallelWorker(view) => {
                                                    OnceLock::from(
                                                        view.entries()
                                                            .iter()
                                                            .find(|captured| {
                                                                captured.id == chunk_meta.id()
                                                            })
                                                            .unwrap()
                                                            .mutable_generation,
                                                    )
                                                }
                                                _ => OnceLock::new(),
                                            }),
                                        },
                                    );
                                    segment_metas.push(chunk_meta);
                                }
                            }
                        }
                    }
                    loaded.total_segments += segment_metas
                        .len()
                        .saturating_sub(loaded.meta.segments.len());
                    loaded.meta.segments = segment_metas;

                    match &*self.mvcc_style {
                        // The view came from a reader that already ordered these segments, and
                        // the addresses in flight were packed against that order. Replay it: a
                        // doc-count sort would break ties in list order, and both the list order
                        // and the counts can have moved since the view was captured.
                        MvccSatisfies::ParallelWorker(view) | MvccSatisfies::RemoteWorker(view) => {
                            loaded.meta.segments.sort_unstable_by_key(|meta| {
                                view.ordinal_of(&meta.id())
                                    .expect("load_metas: segment not in the worker view")
                            });
                        }
                        // Sort the segments in ascending order by how long we think they'll
                        // take to query.
                        // * for immutable, smallest to largest by document count
                        // * followed by mutable/in-memory, since they're indexed at read time,
                        //   so their doc count is not comparable.
                        //
                        // When segments are claimed by workers they're claimed from
                        // back-to-front and our goal is to have the most expensive segments
                        // claimed first to reduce stragglers.
                        //
                        // TODO: I don't love doing this here, but it's the last place where we
                        // can (easily) determine which segments are memory segments. If we found
                        // a better way to identify a `SegmentReader` as being in-memory, then we
                        // could put it back in parallel worker initialization.
                        _ => {
                            loaded.meta.segments.sort_unstable_by_key(|meta| {
                                match all_entries.get(&meta.id()).unwrap() {
                                    LoadedSegmentMetaEntry::Persisted { meta, .. } => {
                                        meta.num_docs()
                                    }
                                    LoadedSegmentMetaEntry::Memory { tantivy_meta, .. } => {
                                        (u32::MAX as usize) + tantivy_meta.num_docs() as usize
                                    }
                                }
                            });
                        }
                    }

                    *self.all_entries.lock() = all_entries;
                    if let MvccSatisfies::ParallelWorker(view) = &*self.mvcc_style {
                        for entry in view
                            .entries()
                            .iter()
                            .filter(|entry| entry.mutable_generation.is_some())
                        {
                            self.memory_directory(&entry.id)
                                .map_err(|error| TantivyError::InternalError(error.to_string()))?;
                        }
                    }

                    *self.pin_cushion.lock() = Some(loaded.pin_cushion);
                    self.total_segment_count
                        .store(loaded.total_segments, Ordering::Relaxed);
                    self.total_docs.store(loaded.total_docs, Ordering::Relaxed);
                    Ok(loaded.meta)
                }
            }
        });

        let mut meta = Clone::clone(loaded_metas)?;
        if !matches!(
            &*self.mvcc_style,
            MvccSatisfies::Mergeable | MvccSatisfies::VacuumMerge { .. }
        ) {
            return Ok(meta);
        }
        let entries = self.all_entries.lock();
        for segment in &mut meta.segments {
            if let Some(LoadedSegmentMetaEntry::Memory { directory, .. }) =
                entries.get(&segment.id())
                && let Some(materialized) = directory.get()
                && !materialized.deferred_ctids.is_empty()
            {
                *segment = inventory.new_segment_meta(
                    segment.id(),
                    segment.max_doc() - materialized.deferred_ctids.len() as u32,
                );
            }
        }
        Ok(meta)
    }

    fn supports_garbage_collection(&self) -> bool {
        false
    }

    fn panic_handler(&self) -> Option<DirectoryPanicHandler> {
        let panic_handler = move |any: Box<dyn Any + Send>| {
            fn downcast_to_panic(any: Box<dyn Any + Send>, depth: usize) {
                // NB:  the `any` error could be other types too, but lord knows what they might be

                if let Some(message) = any.downcast_ref::<String>() {
                    pgrx::warning!("{message}");
                } else if let Some(message) = any.downcast_ref::<&str>() {
                    pgrx::warning!("{message}");
                } else if let Some(message) = any.downcast_ref::<tantivy::TantivyError>() {
                    pgrx::warning!("{message:?}");
                } else if let Some(message) = any.downcast_ref::<&dyn Display>() {
                    pgrx::warning!("{message}");
                } else if let Some(message) = any.downcast_ref::<&dyn Debug>() {
                    pgrx::warning!("{message:?}")
                } else if let Some(message) = any.downcast_ref::<&dyn Error>() {
                    pgrx::warning!("{message}");
                } else {
                    if depth >= 10 {
                        // just to avoid recursing forever if we always end up downcasting to another
                        // `[Box<dyn Any + Send>]`
                        panic_any(any);
                    }
                    match any.downcast::<Box<dyn Any + Send>>() {
                        // The actual error might be hidden behind another Box<dyn Any + Send>
                        // so recurse with this boxed version
                        Ok(any) => downcast_to_panic(*any, depth + 1),

                        // this will likely just panic with a message that says:  Any { .. }
                        // completely unhelpful, but it is better than also having Postgres crash
                        Err(unknown) => panic_any(unknown),
                    }
                }
            }

            downcast_to_panic(any, 0);
        };
        Some(Arc::new(panic_handler))
    }

    fn wants_cancel(&self) -> bool {
        // The merger's SIGTERM handler sets `ProcDiePending`, so a fast shutdown has to stop
        // the loops that poll here too, not only a query cancel.
        unsafe {
            pg_sys::QueryCancelPending != 0
                || pg_sys::ProcDiePending != 0
                || !pg_sys::IsTransactionState()
                || pg_sys::IsAbortedTransactionBlockState()
        }
    }

    fn log(&self, message: &str) {
        pgrx::debug1!("{message}");
    }

    fn bufwriter_capacity(&self) -> usize {
        BUFWRITER_CAPACITY
    }
}

#[derive(Debug)]
struct PinnedEntry {
    _buffer: PinnedBuffer,
    count: usize,
}

/// Reference-counted buffer pins keyed by `pintest_blockno`.
///
/// Reference counting prevents premature unpinning when multiple loaded entries share a
/// `pintest_blockno` (e.g., copy-on-write fallbacks when no new component was written).
#[derive(Default, Debug)]
#[repr(transparent)]
pub struct PinCushion(HashMap<pg_sys::BlockNumber, PinnedEntry>);

/// Keeps one reader's pins on its segments alive after that reader is gone.
///
/// A merge or VACUUM marks the segments it retired as deleted and leaves their blocks in place;
/// [`SegmentMetaEntry::recyclable`] then reports them recyclable as soon as nothing pins them, and
/// a [`MvccSatisfies::ParallelWorker`] replay skips a recyclable segment. So a scan that replaces
/// its reader keeps these pins and the original cleanup admission until the last replay ends.
#[must_use]
pub struct SegmentPins {
    // Held for its `Drop`, never read: releasing the `PinnedBuffer`s is the whole point.
    _pin_cushion: Arc<Mutex<Option<PinCushion>>>,
    _mutable_entries: Arc<Mutex<HashMap<SegmentId, LoadedSegmentMetaEntry>>>,
    _cleanup_admission: Arc<CleanupAdmission>,
}

impl PinCushion {
    pub fn push(&mut self, bman: &BufferManager, entry: &SegmentMetaEntry) {
        let blockno = entry.pintest_blockno();
        self.0
            .entry(blockno)
            .and_modify(|pinned| pinned.count += 1)
            .or_insert_with(|| PinnedEntry {
                _buffer: bman.pinned_buffer(blockno),
                count: 1,
            });
    }

    pub fn remove(&mut self, blockno: pg_sys::BlockNumber) {
        if let Entry::Occupied(mut entry) = self.0.entry(blockno) {
            entry.get_mut().count -= 1;
            if entry.get().count == 0 {
                entry.remove();
            }
        }
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Index the mutable segment to create a RamDirectory with contents corresponding to the given
/// SegmentMeta entry.
///
/// Note that between `prepare` and `index`, additional documents may have been added. We limit the
/// number of contained docs to the `max_doc` value and ignore trailing values.
/// Maintenance also collects CTIDs that must remain mutable when this segment is replaced.
fn index_memory_segment(
    mvcc: &MVCCDirectory,
    segment_meta: &SegmentMeta,
    segment: &SegmentMetaEntry,
    range: Option<MutableChunkBounds>,
    query_visible: bool,
) -> anyhow::Result<MaterializedMutableSegment<RamDirectory>> {
    let indexrel = &mvcc.indexrel;
    let mvcc_style = &*mvcc.mvcc_style;
    let directory = RamDirectory::create();
    let ctids = match (mvcc_style, range) {
        (MvccSatisfies::VacuumMerge { live_ctids }, _) => {
            Cow::Borrowed(live_ctids[&segment.segment_id()].as_slice())
        }
        (_, Some(range)) => Cow::Owned(
            segment
                .mutable_range(indexrel, range)
                .map_err(|e| anyhow::anyhow!("Could not read mutable range: {e}"))?,
        ),
        _ => Cow::Owned(
            segment
                .mutable_snapshot(indexrel)
                .map_err(|e| anyhow::anyhow!("Could not snapshot mutable segment: {e}"))?,
        ),
    };

    let mut writer = SerialIndexWriter::in_memory(
        indexrel,
        segment_meta.id(),
        directory.clone(),
        // TODO: Remove argument.
        1337,
    )?;

    let heaprel = indexrel
        .heap_relation()
        .expect("Should have a heap relation.");
    let heaptupdesc = unsafe { PgTupleDesc::from_pg_unchecked(heaprel.rd_att) };
    let search_schema = indexrel.schema()?;
    let categorized_fields = search_schema.categorized_fields();
    let created_by_version = indexrel.created_by_version();

    let heap_fetch_state = mvcc
        .heap_fetch_state
        .get_or_init(|| HeapFetchState::new(&heaprel));
    let expression_state = mvcc
        .expression_state
        .get_or_init(|| ExpressionState::new(indexrel));
    let mut fetcher = HeapDocFetcher::new(
        heap_fetch_state,
        expression_state,
        &heaprel,
        &heaptupdesc,
        categorized_fields.as_slice(),
        created_by_version,
        query_visible,
    );

    let mut deferred_ctids = Vec::new();
    let mut per_row_context = pgrx::PgMemoryContexts::new("pg_search mutable materialization");
    for (i, &ctid) in ctids.iter().enumerate() {
        if i % 100 == 0 && matches!(mvcc_style, MvccSatisfies::VacuumMerge { .. }) {
            crate::postgres::utils::vacuum_delay_point();
        }
        // Missing rows retain empty document slots; unsafe TOAST is deferred only for merges.
        unsafe {
            per_row_context.switch_to(|context| -> anyhow::Result<()> {
                let doc = match fetcher.fetch_doc(ctid) {
                    Ok(doc) => doc.unwrap_or_default(),
                    Err(RecentlyDeadExternalToast)
                        if matches!(
                            mvcc_style,
                            MvccSatisfies::Mergeable | MvccSatisfies::VacuumMerge { .. }
                        ) =>
                    {
                        deferred_ctids.push(ctid);
                        context.reset();
                        return Ok(());
                    }
                    Err(error) => return Err(error.into()),
                };
                writer.insert(doc, ctid, || {
                    unreachable!("No limits configured: should not finalize.")
                })?;
                context.reset();
                Ok(())
            })?;
        }
    }

    writer.finalize_nocommit()?;

    Ok(MaterializedMutableSegment {
        directory,
        cache_generation: None,
        snapshot_conflict_horizon: fetcher.snapshot_conflict_horizon(),
        deferred_ctids,
    })
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::postgres::rel::PgSearchRelation;
    use pgrx::prelude::*;

    #[pg_test]
    fn snapshot_conflict_horizon_only_includes_retired_segments() {
        let retired = SegmentId::generate_random();
        let other_retired = SegmentId::generate_random();
        let retained = SegmentId::generate_random();
        let retained_ids = [retained].into_iter().collect();
        assert_eq!(
            retired_snapshot_conflict_horizon(
                [
                    (retired, 100.into()),
                    (other_retired, 110.into()),
                    (retained, 120.into())
                ],
                &retained_ids,
            ),
            110.into(),
        );
        assert_eq!(
            retired_snapshot_conflict_horizon(
                [
                    (retained, 120.into()),
                    (retired, pg_sys::InvalidTransactionId)
                ],
                &retained_ids,
            ),
            pg_sys::InvalidTransactionId,
        );
        assert_eq!(
            retired_snapshot_conflict_horizon([], &retained_ids),
            pg_sys::InvalidTransactionId,
        );
    }

    #[pg_test]
    fn snapshot_conflict_horizon_handles_xid_wraparound() {
        let before_wrap = SegmentId::generate_random();
        let after_wrap = SegmentId::generate_random();
        let horizons = [
            (before_wrap, (u32::MAX - 10).into()),
            (after_wrap, 10.into()),
        ];
        assert_eq!(
            retired_snapshot_conflict_horizon(horizons, &HashSet::default()),
            10.into(),
        );
        assert_eq!(
            retired_snapshot_conflict_horizon(horizons.into_iter().rev(), &HashSet::default()),
            10.into(),
        );
    }

    #[pg_test]
    #[should_panic(expected = "temporary file size exceeds")]
    fn test_temp_file_drop_preserves_write_error() {
        Spi::run("SET LOCAL temp_file_limit = '1kB'").unwrap();
        let mut file = PgTempFile::create();
        file.write_all(&[0u8; pg_sys::BLCKSZ as usize * 2]).unwrap();
    }

    /// A checkpointed component reads back while its writer is still open. A write is refused
    /// while that reader is open, and changes nothing. The bytes written once it is dropped join
    /// the file at terminate, and every page the file took sits in its finished chain or in the
    /// FSM.
    #[pg_test]
    unsafe fn test_checkpointed_component_reads_before_terminate() {
        use crate::postgres::storage::LinkedBytesList;
        use crate::postgres::storage::block::bm25_max_free_space;
        use tantivy::HasLen;
        use tantivy::directory::TerminatingWrite;

        Spi::run("CREATE TABLE checkpointed (id SERIAL, data TEXT);").unwrap();
        Spi::run("CREATE INDEX checkpointed_idx ON checkpointed USING paradedb (id, data)")
            .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'checkpointed_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(oid);
        let nblocks = || unsafe {
            pg_sys::RelationGetNumberOfBlocksInFork(indexrel.as_ptr(), indexrel.fork_number())
        };
        let first_new_block = nblocks();

        // The writer's block map packs 128 data pages to a chunk: the checkpoint lands several
        // chunks in, partway through a page, and the file ends several chunks later.
        let page = bm25_max_free_space();
        let checkpointed = 5 * 128 * page + page / 3;
        let total = checkpointed + 3 * 128 * page + 17;
        let bytes: Vec<u8> = (0..total)
            .map(|i| ((i / page * 37 + i) % 251) as u8)
            .collect();

        let directory = MvccSatisfies::Snapshot.directory(&indexrel);
        let path = PathBuf::from(format!(
            "{}.vec",
            SegmentId::generate_random().uuid_string()
        ));
        let mut writer = directory.open_write(&path).unwrap();
        writer.write_all(&bytes[..checkpointed]).unwrap();
        assert!(directory.open_unfinished(&path, 0).is_err());
        writer.checkpoint().unwrap();
        assert!(directory.open_unfinished(&path, checkpointed + 1).is_err());

        let prefix = directory.open_unfinished(&path, checkpointed).unwrap();
        assert_eq!(prefix.len(), checkpointed);
        let ranges = [
            0..1,
            page - 1..page + 1,
            127 * page..129 * page + 5,
            3 * 128 * page - 7..3 * 128 * page + 7,
            checkpointed - page / 3 - 1..checkpointed,
            checkpointed - 1..checkpointed,
        ];
        for range in &ranges {
            let read = prefix.read_bytes_slice(range.clone()).unwrap();
            assert_eq!(read.as_slice(), &bytes[range.clone()], "{range:?}");
        }

        // The refused write is larger than the writers' buffers, so it would have reached pages.
        let written = || {
            directory.new_files.lock()[&path]
                .total_bytes
                .load(Ordering::Relaxed)
        };
        let blocks = nblocks();
        let refused = writer.write_all(&bytes[checkpointed..]).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(written(), checkpointed);
        assert_eq!(nblocks(), blocks);
        drop(prefix);

        writer.write_all(&bytes[checkpointed..]).unwrap();
        assert_eq!(written(), total);
        assert!(directory.open_unfinished(&path, checkpointed).is_err());
        assert!(writer.checkpoint().is_err());
        writer.terminate().unwrap();

        let finished = directory.open_read(&path).unwrap();
        assert_eq!(finished.len(), total);
        assert!(finished.read_bytes().unwrap().as_slice() == bytes.as_slice());

        let header = directory.new_files.lock()[&path].entry.starting_block;
        let chain: HashSet<pg_sys::BlockNumber> = LinkedBytesList::open(&indexrel, header)
            .freeable_blocks()
            .collect();
        assert!(chain.len() > total.div_ceil(page));
        let free: HashSet<pg_sys::BlockNumber> = Spi::connect(|client| {
            client
                .select(
                    "SELECT free_blockno FROM pdb.fsm_info('checkpointed_idx')",
                    None,
                    &[],
                )
                .unwrap()
                .map(|row| row.get::<i64>(1).unwrap().unwrap() as pg_sys::BlockNumber)
                .collect()
        });
        for block in first_new_block..nblocks() {
            assert!(
                chain.contains(&block) || free.contains(&block),
                "page {block} is neither in the file nor free"
            );
        }
    }
}

#[cfg(test)]
mod remote_view_unit_tests {
    use super::*;

    #[test]
    fn segment_view_immutable_prefix_preserves_ordinals() {
        let s0 = SegmentId::from_bytes([1; 16]);
        let s1 = SegmentId::from_bytes([2; 16]);
        let s2 = SegmentId::from_bytes([3; 16]);
        let full = SegmentView::new(vec![
            SegmentViewEntry {
                id: s0,
                docs: SegmentViewDocs::Immutable {
                    max_doc: 10,
                    num_deleted_docs: 0,
                },
                mutable_generation: None,
            },
            SegmentViewEntry {
                id: s1,
                docs: SegmentViewDocs::Immutable {
                    max_doc: 20,
                    num_deleted_docs: 1,
                },
                mutable_generation: None,
            },
            SegmentViewEntry {
                id: s2,
                docs: SegmentViewDocs::MutableWhole(MutableSegmentVersion {
                    max_doc: 5,
                    num_deleted_docs: 0,
                }),
                mutable_generation: Some(42),
            },
        ]);

        let prefix = full.immutable_prefix();
        assert_eq!(prefix.len(), 2);
        assert_eq!(prefix.ordinal_of(&s0), Some(0));
        assert_eq!(prefix.ordinal_of(&s1), Some(1));
        assert_eq!(prefix.ordinal_of(&s2), None);
    }
}
