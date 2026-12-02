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

use super::utils::{load_metas, save_new_metas, save_schema, save_settings};
use crate::api::{HashMap, HashSet};
use crate::index::reader::io_stats::Trace;
use crate::index::reader::segment_component::SegmentComponentReader;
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
    CTID_MAP_EXT, FileEntry, MVCCEntry, STATS_EXT, SegmentFileDetails, SegmentMetaEntry,
    SegmentMetaEntryContent, SegmentMetaEntryImmutable, SegmentMetaEntryMutable,
    bm25_max_free_space,
};
use crate::postgres::storage::buffer::{BufferManager, PinnedBuffer};
use crate::postgres::storage::metadata::MetaPage;
use crate::postgres::storage::mutable_cache::{self, MutableCacheKey};
use crate::postgres::utils::ActiveSnapshotGuard;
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
}

/// Describes how a `MVCCDirectory` should resolve segment visibility.  Note that
/// this enum is purposely non-cloneable.  Wrap it with an [`Arc`] if you need that.  Because of
/// the [`MvccSatisfies::ParallelWorker`] variant, cloning could be incredibly expensive when
/// an index has many (thousands!) of segments.
#[derive(Debug, PartialEq, Eq)]
pub enum MvccSatisfies {
    /// Replay exactly the given view; see [`SegmentView`].
    ParallelWorker(SegmentView),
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
        entry: SegmentMetaEntryImmutable,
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
            Self::Persisted { entry, .. } => entry.pintest_blockno(),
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
    pub fn segment_pins(&self) -> SegmentPins {
        SegmentPins {
            _pin_cushion: self.pin_cushion.clone(),
            _mutable_entries: self.all_entries.clone(),
        }
    }

    /// A short name for the visibility style, for diagnostics that must not print a whole
    /// [`SegmentView`].
    pub fn mvcc_style_name(&self) -> &'static str {
        match &*self.mvcc_style {
            MvccSatisfies::ParallelWorker(_) => "parallel-worker replay",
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
            LoadedSegmentMetaEntry::Persisted { entry, .. } => {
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
        let all_entries = self.all_entries.lock();
        let mut pin_cushion = self.pin_cushion.lock();
        let pin_cushion = pin_cushion
            .as_mut()
            .expect("pin_cushion should have been initialized by now");
        for segment_id in segment_ids {
            let entry = all_entries.get(segment_id).ok_or_else(|| {
                TantivyError::SystemError(format!("segment {segment_id} not found in pin cushion"))
            })?;
            pin_cushion.remove(entry.pintest_blockno());

            let (LoadedSegmentMetaEntry::Persisted { meta, .. }
            | LoadedSegmentMetaEntry::Memory { meta, .. }) = entry;
            for path in meta.get_component_paths() {
                readers.remove(&path);
            }
        }

        Ok(())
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
                LoadedSegmentMetaEntry::Persisted { meta, .. } => (*id, *meta),
                LoadedSegmentMetaEntry::Memory { meta, .. } => (*id, *meta),
            })
            .collect()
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

    /// Returns a segment writer that implements std::io::Write
    fn open_write_inner(&self, path: &Path) -> result::Result<InnerWritePtr, OpenWriteError> {
        let writer = unsafe { SegmentComponentWriter::new(&self.indexrel, path) };
        self.new_files.lock().insert(
            path.to_path_buf(),
            NewFile {
                entry: writer.file_entry(),
                total_bytes: writer.total_bytes(),
                checkpoint: writer.checkpointed(),
            },
        );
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

    /// Returns a list of all segment components to Tantivy,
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
        let payload = if let Some(payload) = payload.downcast_mut::<HashMap<PathBuf, FileEntry>>() {
            payload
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
            &mut file_entries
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
                        match entry.content {
                            SegmentMetaEntryContent::Immutable(content) => {
                                all_entries.insert(
                                    entry.segment_id(),
                                    LoadedSegmentMetaEntry::Persisted {
                                        meta: entry,
                                        entry: content,
                                    },
                                );
                                segment_metas.push(tantivy_meta.clone());
                            }
                            SegmentMetaEntryContent::Mutable(content) => {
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
                                            meta: entry,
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
                        MvccSatisfies::ParallelWorker(view) => {
                            loaded.meta.segments.sort_unstable_by_key(|meta| {
                                view.ordinal_of(&meta.id())
                                    .expect("load_metas: segment not in the parallel view")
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

#[derive(Default, Debug)]
#[repr(transparent)]
pub struct PinCushion(HashMap<pg_sys::BlockNumber, PinnedBuffer>);

/// Keeps one reader's pins on its segments alive after that reader is gone.
///
/// A merge marks the segments it consumed as deleted and leaves their blocks in place;
/// [`SegmentMetaEntry::recyclable`] then reports them recyclable as soon as nothing pins them, and
/// a [`MvccSatisfies::ParallelWorker`] replay skips a recyclable segment. So a scan that replaces
/// its reader while the shared work queue still hands out those segments holds this until the
/// replacement reader has taken its own pins. Dropping it releases them.
#[must_use]
pub struct SegmentPins {
    // Held for its `Drop`, never read: releasing the `PinnedBuffer`s is the whole point.
    _pin_cushion: Arc<Mutex<Option<PinCushion>>>,
    _mutable_entries: Arc<Mutex<HashMap<SegmentId, LoadedSegmentMetaEntry>>>,
}

impl PinCushion {
    pub fn push(&mut self, bman: &BufferManager, entry: &SegmentMetaEntry) {
        let blockno = entry.pintest_blockno();
        self.0.insert(blockno, bman.pinned_buffer(blockno));
    }

    pub fn remove(&mut self, blockno: pg_sys::BlockNumber) {
        self.0.remove(&blockno);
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
    use tantivy::postings::Postings;

    use crate::index::reader::index::SearchIndexReader;
    use crate::postgres::rel::PgSearchRelation;
    use crate::postgres::storage::block::SegmentMetaEntryContent;
    use crate::postgres::storage::mutable_cache::MAX_CHUNKS_PER_SEGMENT;
    use crate::postgres::test_support::parallel_state_for_view;

    use pgrx::prelude::*;

    #[pg_test]
    unsafe fn test_segment_view_replays_invalidated_toast_cache() {
        Spi::run(
            "CREATE EXTENSION IF NOT EXISTS dblink;
             SET paradedb.enable_mutable_segment_cache = on;
             SELECT dblink_connect('toast_replay', format('host=%L port=%s dbname=%L user=%L',
                 split_part(current_setting('unix_socket_directories'), ',', 1),
                 current_setting('port'), current_database(), current_user));
             SELECT dblink_exec('toast_replay', $$
                 SET paradedb.enable_mutable_segment_cache = on;
                 SET paradedb.global_mutable_segment_rows = -1;
                 DROP TABLE IF EXISTS toast_replay;
                 CREATE TABLE toast_replay(id int PRIMARY KEY, body text)
                     WITH (autovacuum_enabled=false, toast.autovacuum_enabled=false);
                 ALTER TABLE toast_replay ALTER COLUMN body SET STORAGE EXTERNAL;
                 CREATE INDEX toast_replay_idx ON toast_replay USING paradedb(id, body)
                     WITH (mutable_segment_rows=1000, layer_sizes='0', background_layer_sizes='0');
                 INSERT INTO toast_replay VALUES (1, repeat('alpha token ', 1000)),
                                                (2, repeat('zulu token ', 1000));
             $$);
             SELECT * FROM dblink('toast_replay',
                 $$SELECT count(*) FROM toast_replay WHERE body ||| 'token'$$) AS warmed(n bigint);
             SELECT dblink_exec('toast_replay', 'DELETE FROM toast_replay WHERE id=1');",
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>(
            "SELECT oid FROM dblink('toast_replay', 'SELECT ''toast_replay_idx''::regclass::oid') AS idx(oid oid)",
        ).unwrap().unwrap();
        pg_sys::PushActiveSnapshot(pg_sys::GetLatestSnapshot());
        let indexrel = PgSearchRelation::open(oid);
        let origin = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).unwrap();
        let segment = &origin.segment_readers()[0];
        let field = segment.schema().get_field("body").unwrap();
        let expected = segment
            .inverted_index(field)
            .unwrap()
            .terms()
            .term_ord(b"zulu")
            .unwrap();
        let view = origin.segment_view_for_parallel_workers();
        assert!(view.entries()[0].mutable_generation.is_some());
        let pins = origin.segment_pins();
        let shared = parallel_state_for_view(view.clone());
        assert_eq!((*shared).segment_view(), view);

        // Reproduce a merge invalidating the cache between the leader and worker opens.
        mutable_cache::invalidate_index(pg_sys::MyDatabaseId, oid);
        let replay = SearchIndexReader::empty(
            &indexrel,
            MvccSatisfies::ParallelWorker((*shared).segment_view()),
        )
        .unwrap();
        drop(origin);
        drop(pins);
        assert_eq!(
            replay.segment_readers()[0]
                .inverted_index(field)
                .unwrap()
                .terms()
                .term_ord(b"zulu")
                .unwrap(),
            expected
        );
        drop(replay);

        let fresh = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).unwrap();
        assert_ne!(
            fresh.segment_readers()[0]
                .inverted_index(field)
                .unwrap()
                .terms()
                .term_ord(b"zulu")
                .unwrap(),
            expected,
            "the cache miss must really produce a different dictionary"
        );
        drop((fresh, indexrel));
        pg_sys::PopActiveSnapshot();
        Spi::run(
            "SELECT dblink_exec('toast_replay', 'DROP TABLE toast_replay');
                  SELECT dblink_disconnect('toast_replay');",
        )
        .unwrap();
    }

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

    #[pg_test]
    fn bitmap_postings_counts_preserve_visibility() {
        Spi::run(
            "CREATE TABLE bitmap_counts (id bigint, data text);
            INSERT INTO bitmap_counts SELECT i,
                concat_ws(' ', CASE WHEN i % 2 = 0 THEN 'a' END,
                    CASE WHEN i % 3 = 0 THEN 'b' END, CASE WHEN i % 7 = 0 THEN 'c' END, 'all')
                FROM generate_series(0, 2302) i;
            CREATE INDEX bitmap_counts_idx ON bitmap_counts USING paradedb
                (id, (data::pdb.simple)) WITH (key_field='id');",
        )
        .unwrap();
        let index_oid = Spi::get_one::<pg_sys::Oid>("SELECT 'bitmap_counts_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let indexrel = PgSearchRelation::open(index_oid);
        let reader = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).unwrap();
        for segment in reader.segment_readers() {
            let field = segment.schema().get_field("data").unwrap();
            let inverted = segment.inverted_index(field).unwrap();
            let info = inverted
                .get_term_info(&tantivy::Term::from_field_text(field, "a"))
                .unwrap()
                .unwrap();
            assert!(info.bitmap_offset.is_some());
            assert!(
                inverted
                    .read_bitmap_from_terminfo(&info, segment.max_doc())
                    .unwrap()
                    .is_some()
            );
        }
        drop(reader);
        let verify = || {
            for enabled in [false, true] {
                Spi::run(if enabled {
                    "SET LOCAL paradedb.enable_bitmap_postings = on"
                } else {
                    "SET LOCAL paradedb.enable_bitmap_postings = off"
                })
                .unwrap();
                for (query, predicate) in [
                    ("a OR b", "data LIKE 'a %' OR data LIKE '%b%'"),
                    ("a AND b", "data LIKE 'a %' AND data LIKE '%b%'"),
                    (
                        "(a OR b) -c",
                        "(data LIKE 'a %' OR data LIKE '%b%') AND data NOT LIKE '%c%'",
                    ),
                ] {
                    let expected = Spi::get_one::<i64>(&format!("SELECT count(*) FROM bitmap_counts WHERE ({predicate}) AND id BETWEEN 100 AND 2100")).unwrap();
                    let actual = Spi::get_one::<i64>(&format!("SELECT count(*) FROM bitmap_counts WHERE data @@@ '{query}' AND id BETWEEN 100 AND 2100")).unwrap();
                    assert_eq!(actual, expected, "{query}, bitmap={enabled}");
                }
            }
        };
        verify();
        Spi::run(
            "DELETE FROM bitmap_counts WHERE id % 11 = 0;
            UPDATE bitmap_counts SET data = 'b all' WHERE id % 13 = 0;",
        )
        .unwrap();
        verify();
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
                    "SELECT free_blockno FROM paradedb.fsm_info('checkpointed_idx')",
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

    #[pg_test]
    unsafe fn test_list_meta_entries() {
        Spi::run("CREATE TABLE t (id SERIAL, data TEXT);").unwrap();
        Spi::run("INSERT INTO t (data) VALUES ('test');").unwrap();
        Spi::run(
            "CREATE INDEX t_idx ON t USING paradedb \
             (id, data, (data::pdb.simple('alias=with_pnorms', 'pnorms=true')))",
        )
        .unwrap();
        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);
        let linked_list = MetaPage::open(&indexrel).segment_metas();
        let mut listed_files = unsafe { linked_list.list(None) };
        assert_eq!(listed_files.len(), 1);
        let entry = listed_files.pop().unwrap();
        let SegmentMetaEntryContent::Immutable(entry) = entry.content else {
            todo!("test_list_meta_entries");
        };
        assert!(entry.field_norms.is_some());
        assert!(entry.posting_norms.is_some());
        assert!(entry.fast_fields.is_some());
        assert!(entry.postings.is_some());
        assert!(entry.positions.is_some());
        assert!(entry.terms.is_some());
        assert!(entry.delete.is_none());

        let reader = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).unwrap();
        for segment in reader.segment_readers() {
            let schema = segment.schema();
            let plain = schema.get_field("data").unwrap();
            let enabled = schema.get_field("with_pnorms").unwrap();
            for (field, pnorms) in [(plain, false), (enabled, true)] {
                let postings = segment
                    .inverted_index(field)
                    .unwrap()
                    .read_postings(
                        &tantivy::Term::from_field_text(field, "test"),
                        tantivy::schema::IndexRecordOption::WithFreqs,
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(postings.fieldnorm_id().is_some(), pnorms);
            }
            assert!(segment.get_fieldnorms_reader(enabled).is_ok());
        }
    }

    /// A reader replaying a [`SegmentView`] must expose the view's ordinal order and, for a
    /// mutable segment, the document set the view's origin materialized, even after the
    /// segment's log has grown. This is what keeps packed `DocAddress`es comparable across
    /// the readers a JoinScan opens in different processes.
    #[pg_test]
    unsafe fn test_segment_view_replays_origin_reader() {
        Spi::run("CREATE TABLE t (id SERIAL8, data TEXT);").unwrap();
        // Two immutable segments of unequal size, then a small batch that lands in the
        // mutable segment.
        Spi::run("SET paradedb.global_mutable_segment_rows = 0;").unwrap();
        Spi::run(
            "CREATE INDEX t_idx ON t USING paradedb (id, data) \
             WITH (layer_sizes = '0', background_layer_sizes = '0')",
        )
        .unwrap();
        Spi::run("INSERT INTO t (data) SELECT 'a' FROM generate_series(1, 30);").unwrap();
        Spi::run("INSERT INTO t (data) SELECT 'b' FROM generate_series(1, 10);").unwrap();
        Spi::run("RESET paradedb.global_mutable_segment_rows;").unwrap();
        Spi::run("INSERT INTO t (data) SELECT 'c' FROM generate_series(1, 5);").unwrap();

        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);

        let materialize = |reader: &SearchIndexReader| {
            for segment in reader.segment_readers() {
                let field = segment.schema().get_field("data").unwrap();
                segment.inverted_index(field).unwrap();
            }
        };
        let origin =
            SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).expect("open origin");
        materialize(&origin);
        let view = origin.segment_view_for_parallel_workers();
        assert_eq!(view.len(), 3);
        let mutable: Vec<_> = view
            .entries()
            .iter()
            .filter(|e| e.mutable_bound().is_some())
            .collect();
        assert_eq!(mutable.len(), 1, "one mutable segment expected");
        assert_eq!(mutable[0].max_doc(), 5);
        let origin_ids: Vec<_> = origin
            .segment_readers()
            .iter()
            .map(|r| r.segment_id())
            .collect();

        assert_eq!(
            Spi::get_one::<i64>("SELECT count(*) FROM t WHERE data ||| 'c'").unwrap(),
            Some(5)
        );

        // The mutable segment's log grows past the captured view.
        Spi::run("INSERT INTO t (data) SELECT 'd' FROM generate_series(1, 3);").unwrap();
        let fresh =
            SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).expect("open fresh");
        materialize(&fresh);
        let fresh_view = fresh.segment_view_for_parallel_workers();
        let fresh_mutable = fresh_view
            .entries()
            .iter()
            .filter(|entry| entry.source_id() == mutable[0].source_id())
            .collect::<Vec<_>>();
        assert_eq!(
            fresh_mutable
                .iter()
                .map(|entry| entry.max_doc())
                .sum::<u32>(),
            8,
            "a plain snapshot sees the new rows"
        );
        if crate::gucs::enable_mutable_segment_cache() {
            assert_eq!(fresh_mutable.len(), 2, "reuse the prefix and add a tail");
            let initial_chunks = fresh_mutable.len();
            let tail = fresh_mutable
                .into_iter()
                .find(|entry| {
                    matches!(entry.docs, SegmentViewDocs::MutableChunk(range)
                        if range.start == mutable[0].max_doc())
                })
                .expect("uncached tail")
                .clone();
            let tail = SegmentView::new(vec![tail]);
            let replay = SearchIndexReader::empty(&indexrel, MvccSatisfies::ParallelWorker(tail))
                .expect("replay a worker assigned only the uncached tail");
            assert_eq!(replay.segment_readers().len(), 1);
            assert_eq!(replay.segment_readers()[0].max_doc(), 3);

            const LARGE_BATCH: u32 = 10;
            for expected_chunks in initial_chunks + 1..=MAX_CHUNKS_PER_SEGMENT {
                Spi::run(&format!(
                    "INSERT INTO t (data) SELECT 'e' FROM generate_series(1, {LARGE_BATCH});"
                ))
                .unwrap();
                let reader = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot)
                    .expect("fill the chunk budget");
                materialize(&reader);
                assert_eq!(
                    reader
                        .segment_view()
                        .entries()
                        .iter()
                        .filter(|entry| entry.source_id() == mutable[0].source_id())
                        .count(),
                    expected_chunks,
                );
            }
            Spi::run(&format!(
                "INSERT INTO t (data) SELECT 'e' FROM generate_series(1, {LARGE_BATCH});"
            ))
            .unwrap();
            let combined = SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot)
                .expect("open combined");
            materialize(&combined);
            let combined_view = combined.segment_view_for_parallel_workers();
            let combined_mutable = combined_view
                .entries()
                .iter()
                .filter(|entry| entry.source_id() == mutable[0].source_id())
                .collect::<Vec<_>>();
            assert_eq!(
                combined_mutable.len(),
                MAX_CHUNKS_PER_SEGMENT,
                "coalesce only when exceeding the budget"
            );
            assert!(combined_mutable.iter().any(|entry| {
                matches!(entry.docs, SegmentViewDocs::MutableChunk(range)
                    if range == MutableChunkBounds { start: 0, end: 8 })
            }));
            assert_eq!(
                combined_mutable
                    .iter()
                    .map(|entry| entry.max_doc())
                    .sum::<u32>(),
                8 + (MAX_CHUNKS_PER_SEGMENT as u32 - 1) * LARGE_BATCH,
            );
            let replay =
                SearchIndexReader::empty(&indexrel, MvccSatisfies::ParallelWorker(combined_view))
                    .expect("replay the coalesced view");
            materialize(&replay);
            assert_eq!(replay.segment_ids(), combined.segment_ids());
            for (expected, actual) in combined
                .segment_readers()
                .iter()
                .zip(replay.segment_readers())
            {
                assert_eq!(actual.max_doc(), expected.max_doc());
            }
        }

        // A replaying reader sees what the origin saw.
        let replay = SearchIndexReader::empty(&indexrel, MvccSatisfies::ParallelWorker(view))
            .expect("open replay");
        materialize(&replay);
        let replay_ids: Vec<_> = replay
            .segment_readers()
            .iter()
            .map(|r| r.segment_id())
            .collect();
        assert_eq!(replay_ids, origin_ids, "ordinal order replays the origin");
        for (o, r) in origin
            .segment_readers()
            .iter()
            .zip(replay.segment_readers())
        {
            assert_eq!(
                o.max_doc(),
                r.max_doc(),
                "segment {} doc space",
                o.segment_id()
            );
        }
    }

    /// A parallel scan publishes its segment view before any participant reads from it, and a
    /// merge can retire those segments while the claims for them are still outstanding. Two
    /// things then keep a participant able to resolve its claims, and this test pins both: the
    /// replay itself, because a plain [`MvccSatisfies::Snapshot`] open lists only what is
    /// undeleted at that moment, and the origin reader's pins, because a retired segment reads
    /// as recyclable the moment nothing holds them.
    #[pg_test]
    unsafe fn test_segment_view_replays_retired_segments() {
        // `target_segment_count = 1` keeps the merge policy engaged and `layer_sizes` puts a
        // foreground layer in reach, so the merge below is synchronous with the insert that
        // triggers it. No background layers keeps the background merger out of it.
        Spi::run(
            "CREATE TABLE t (id BIGINT PRIMARY KEY, title TEXT NOT NULL);
             CREATE INDEX t_idx ON t USING paradedb (id, title)
             WITH (target_segment_count = 1, layer_sizes = '1kb', background_layer_sizes = '0');
             SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO t SELECT g, 'silver dragon ' || g FROM generate_series(1, 10) g;
             SET paradedb.global_mutable_segment_rows = 10000;
             INSERT INTO t SELECT g, 'mutable ' || g FROM generate_series(11, 15) g;
             RESET paradedb.global_mutable_segment_rows;",
        )
        .expect("fixture setup");
        pg_sys::CommandCounterIncrement();

        let relation_oid: pg_sys::Oid =
            Spi::get_one("SELECT oid FROM pg_class WHERE relname = 't_idx' AND relkind = 'i';")
                .expect("spi should succeed")
                .unwrap();
        let indexrel = PgSearchRelation::open(relation_oid);

        let origin =
            SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).expect("open origin");
        let view = origin.segment_view_for_parallel_workers();
        let published = view.ids().collect::<Vec<_>>();
        assert_eq!(published.len(), 2, "one sealed and one mutable segment");

        // What a scan keeps when it replaces its reader: the reader goes, its pins stay.
        let pins = origin.segment_pins();
        drop(origin);

        // A mutable segment is mergeable once the index stops collecting rows into one, and it
        // is then a merge candidate on its own. This insert creates a segment, so its cleanup
        // runs the foreground merge that retires the published ones.
        Spi::run(
            "SET paradedb.global_mutable_segment_rows = 0;
             INSERT INTO t SELECT g, 'quiet river ' || g FROM generate_series(16, 25) g;
             RESET paradedb.global_mutable_segment_rows;",
        )
        .expect("merge trigger");
        pg_sys::CommandCounterIncrement();

        let fresh =
            SearchIndexReader::empty(&indexrel, MvccSatisfies::Snapshot).expect("open fresh");
        let live = fresh.segment_ids();
        let retired = published
            .iter()
            .filter(|id| !live.contains(id))
            .collect::<Vec<_>>();
        assert!(
            !retired.is_empty(),
            "the merge must retire at least one published segment: published={published:?}, live={live:?}"
        );

        let replay = SearchIndexReader::empty(&indexrel, MvccSatisfies::ParallelWorker(view))
            .expect("open replay");
        assert_eq!(
            replay.segment_ids(),
            published,
            "the published view still resolves every segment it pinned"
        );
        drop(replay);

        // The pins are load-bearing, not belt and braces: with nothing holding them the same
        // entries report recyclable, and a replay drops a recyclable segment.
        assert_eq!(count_recyclable(&retired), 0, "held pins block recycling");
        drop(pins);
        assert_eq!(
            count_recyclable(&retired),
            retired.len() as i64,
            "released pins let every retired segment become recyclable"
        );
    }

    fn count_recyclable(segment_ids: &[&SegmentId]) -> i64 {
        let list = segment_ids
            .iter()
            .map(|id| format!("'{}'", id.short_uuid_string()))
            .collect::<Vec<_>>()
            .join(",");
        Spi::get_one(&format!(
            "SELECT count(*) FROM paradedb.index_info('t_idx', show_invisible => true) \
             WHERE recyclable AND segno IN ({list})"
        ))
        .expect("spi should succeed")
        .unwrap()
    }
}
