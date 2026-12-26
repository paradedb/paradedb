// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! A remote generation owns immutable chunks under its segment UUID. Postgres owns
//! the CTID column, the current delete mask and the atomic list of live generations.

use super::build::BuildDirectory;
use super::mvcc::{LoadedSegmentMetaEntry, MVCCDirectory, MvccSatisfies};
use crate::api::{CTID_FIELD_NAME, HashMap, HashSet};
use crate::index::ctid_map;
use crate::index::segment_component::SegmentComponentReader;
use crate::index::writer::segment_component::SegmentComponentWriter;
use crate::postgres::customscan::mpp::interrupt::{cancel_pending, check_for_interrupts_or_cancel};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::{FileEntry, SegmentMetaEntryImmutable, XMIN_EXT};
use anyhow::{Context, Result, ensure};
use fleet::engine::ctid::BlockMap;
use fleet::{CHUNK_SIZE, File, Segment as RemoteSegment, get, put};
use parking_lot::Mutex;
use pgrx::pg_sys;
use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use tantivy::columnar::{Cardinality, Column, ColumnarReader, Version, open_column_u64};
use tantivy::directory::{
    CompositeFile, FileHandle, FileSlice, ManagedDirectory, OwnedBytes, TerminatingWrite,
};
use tantivy::index::{SegmentComponent, SegmentId};
use tantivy::{Directory, HasLen, IndexMeta, Segment, SegmentMeta, TantivyError};

thread_local! {
    // Only the PostgreSQL thread loads metadata. File reads may also run on auxiliary threads.
    pub(super) static BACKEND: Cell<bool> = const { Cell::new(false) };
}

fn check_interrupt(merging: bool) -> Result<()> {
    if BACKEND.get() {
        // A merge must remove its reservation before raising the PostgreSQL error.
        let pending = if merging {
            cancel_pending()
        } else {
            check_for_interrupts_or_cancel()
        };
        ensure!(!pending, "remote storage request cancelled");
    }
    Ok(())
}

// Chunk boundaries and object names are part of the persistent format.
fn key(name: &str, chunk: usize) -> String {
    format!("segments/{name}.{chunk}")
}

fn chunks(len: usize) -> impl Iterator<Item = Range<usize>> {
    (0..len)
        .step_by(CHUNK_SIZE)
        .map(move |start| start..(start + CHUNK_SIZE).min(len))
}

fn write_local(
    index: &PgSearchRelation,
    path: &Path,
    bytes: &FileSlice,
) -> tantivy::Result<FileEntry> {
    let mut writer = unsafe { SegmentComponentWriter::new(index, path) };
    for chunk in bytes.stream_file_chunks() {
        writer.write_all(&chunk?)?;
    }
    let entry = writer.file_entry();
    writer.terminate()?;
    Ok(entry)
}

// Keep only the compressed CTID column of .fast for VACUUM and concurrent validation.
// Both V3 and V4 use the V3 wire format for full u64 columns.
fn ctids(staging: &BuildDirectory, segment: &SegmentMeta) -> tantivy::Result<FileSlice> {
    let files = ManagedDirectory::wrap(Box::new(staging.clone()))?;
    let fast = segment.relative_path(SegmentComponent::FastFields);
    let fields = ColumnarReader::open(files.open_read(&fast)?)?;
    let columns = fields.read_columns(CTID_FIELD_NAME)?;
    let [column] = columns.as_slice() else {
        return Err(TantivyError::SystemError("missing CTID column".into()));
    };
    let file = column.file_slice();
    checked_ctids(file.clone(), segment.max_doc())?;
    Ok(file.clone())
}

fn checked_ctids(file: FileSlice, max_doc: u32) -> io::Result<Column<u64>> {
    let column = open_column_u64(file, Version::V3)?;
    if column.get_cardinality() != Cardinality::Full || column.num_docs() != max_doc {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid remote CTID projection",
        ));
    }
    Ok(column)
}

/// All remote writes complete before save_new_metas takes the metadata lock.
/// A failed upload cannot retire existing segments or publish a partial generation.
pub(super) fn publish(
    directory: &MVCCDirectory,
    staging: &BuildDirectory,
    meta: &IndexMeta,
    previous: &IndexMeta,
    files: &mut HashMap<PathBuf, FileEntry>,
    projections: &mut HashMap<SegmentId, FileEntry>,
) -> tantivy::Result<()> {
    let merging = matches!(*directory.mvcc_style, MvccSatisfies::Mergeable);
    let previous: HashSet<_> = previous.segments.iter().map(SegmentMeta::id).collect();
    for segment in &meta.segments {
        let id = segment.id();
        if previous.contains(&id) {
            continue;
        }
        let paths = staging.segment_files([id]);
        let xmin = segment.relative_path(SegmentComponent::Custom(XMIN_EXT.to_owned()));
        let remote = paths.contains(&xmin);
        if remote {
            for path in &paths {
                let file = staging.open_read(path)?;
                let name = path.to_str().expect("component paths are UTF-8");
                for (part, range) in chunks(file.len()).enumerate() {
                    if directory.wants_cancel() {
                        return Err(TantivyError::Cancelled);
                    }
                    let object = key(name, part);
                    put(&object, &file.read_bytes_slice(range)?, || {
                        check_interrupt(merging)
                    })
                    .with_context(|| format!("upload {object}"))
                    .map_err(|error| TantivyError::SystemError(format!("{error:#}")))?;
                }
            }
        }
        let block_map = segment.relative_path(ctid_map::component());
        for path in &paths {
            let file = staging.open_read(path)?;
            let entry = if remote && *path != block_map {
                FileEntry {
                    starting_block: pg_sys::InvalidBlockNumber,
                    total_bytes: file.len(),
                }
            } else {
                write_local(directory.indexrel(), path, &file)?
            };
            files.insert(path.clone(), entry);
        }
        if remote {
            let fast = segment.relative_path(SegmentComponent::FastFields);
            let projection = write_local(directory.indexrel(), &fast, &ctids(staging, segment)?)?;
            projections.insert(id, projection);
        }
        for path in paths {
            staging
                .delete(&path)
                .map_err(|error| TantivyError::SystemError(error.to_string()))?;
        }
    }
    Ok(())
}

/// A remote segment's exact CTIDs in document order and its optional block lookup.
pub struct RemoteCtids {
    pub column: Column<u64>,
    pub map: Option<BlockMap>,
}

impl MVCCDirectory {
    fn remote_entry(&self, id: SegmentId) -> Option<(u32, SegmentMetaEntryImmutable)> {
        let entries = self.all_entries.lock();
        match entries.get(&id)? {
            LoadedSegmentMetaEntry::Persisted { entry, meta } if entry.remote_ctids.is_some() => {
                Some((meta.max_doc(), *entry))
            }
            _ => None,
        }
    }

    pub fn remote_ctids(&self, segment: &Segment) -> Result<Option<RemoteCtids>> {
        let Some((docs, entry)) = self.remote_entry(segment.id()) else {
            return Ok(None);
        };
        let file = entry
            .remote_ctids
            .expect("remote segments have a CTID projection");
        let reader = unsafe { SegmentComponentReader::new(self.indexrel(), file, None) };
        let column = checked_ctids(FileSlice::new(Arc::new(reader)), docs)?;
        let map = if entry.ctid_map.is_some() {
            let map = CompositeFile::open(&segment.open_read(ctid_map::component())?)?;
            let field = segment.schema().get_field(CTID_FIELD_NAME)?;
            if let Some(slice) = map.open_read(field) {
                let first = u32::try_from(column.min_value() >> u16::BITS)?;
                let last = u32::try_from(column.max_value() >> u16::BITS)?;
                Some(BlockMap::from_file(slice, first..=last, docs)?)
            } else {
                None
            }
        } else {
            None
        };
        Ok(Some(RemoteCtids { column, map }))
    }

    /// Capture the mask from the same pinned generation as the immutable inputs.
    /// Chunks of one component have the same name and occur in byte order.
    pub fn remote_segment(
        &self,
        id: SegmentId,
        max_doc: u32,
        num_deleted_docs: u32,
    ) -> Result<Option<RemoteSegment>> {
        let Some((docs, entry)) = self.remote_entry(id) else {
            return Ok(None);
        };
        ensure!(
            entry.xmin.is_some() && docs == max_doc && num_deleted_docs <= docs,
            "mismatched remote segment {id}"
        );
        ensure!(
            entry.delete.map_or(0, |d| d.num_deleted_docs) == num_deleted_docs,
            "mismatched deletion generation for segment {id}"
        );
        let mut files = Vec::new();
        let uuid = id.uuid_string();
        for (file, component) in entry.file_entries() {
            let path = SegmentMetaEntryImmutable::path(&uuid, component.clone());
            let name = path.to_str().expect("component paths are UTF-8");
            if component == SegmentComponent::Delete {
                files.push(File {
                    name: name.to_owned(),
                    len: file.total_bytes as u64,
                    inline: self.open_read(&path)?.read_bytes()?.to_vec(),
                    key: None,
                });
            } else {
                files.extend(
                    chunks(file.total_bytes)
                        .enumerate()
                        .map(|(part, range)| File {
                            name: name.to_owned(),
                            len: range.len() as u64,
                            key: Some(key(name, part)),
                            inline: Vec::new(),
                        }),
                );
            }
        }
        Ok(Some(RemoteSegment {
            id: *id.uuid_bytes(),
            max_doc,
            num_deleted_docs,
            files,
        }))
    }
}

// Backend-wide cache for immutable metadata only. The current .del is always local.
const METADATA_BUDGET: usize = 32 * 1024 * 1024;
type Window = (Arc<str>, usize);

#[derive(Default)]
struct MetadataCache {
    data: HashMap<Window, OwnedBytes>,
    order: VecDeque<Window>,
}

static METADATA: LazyLock<Mutex<MetadataCache>> = LazyLock::new(Default::default);

/// PostgreSQL reads remote files for merges and queries that require local execution.
/// Cache one aligned window per open component for Tantivy's single-byte reads.
#[derive(Debug)]
pub(super) struct RemoteFile {
    name: Arc<str>,
    len: usize,
    merging: bool,
    window: Mutex<Option<(usize, OwnedBytes)>>,
}

impl RemoteFile {
    const READ_AHEAD: usize = 64 * 1024;

    pub(super) fn new(name: &str, len: usize, merging: bool) -> Self {
        Self {
            name: Arc::from(name),
            len,
            merging,
            window: Mutex::default(),
        }
    }

    fn cached_window(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        if range.start != 0 && range.end != self.len {
            return self.fetch(range);
        }
        let key = (self.name.clone(), range.start);
        if let Some(data) = METADATA.lock().data.get(&key) {
            return Ok(data.clone());
        }
        let data = self.fetch(range)?;
        let mut cache = METADATA.lock();
        if cache.data.insert(key.clone(), data.clone()).is_none() {
            cache.order.push_back(key);
            if cache.order.len() > METADATA_BUDGET / Self::READ_AHEAD {
                let oldest = cache.order.pop_front().unwrap();
                cache.data.remove(&oldest);
            }
        }
        Ok(data)
    }

    fn fetch(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        let mut result = Vec::new();
        let mut offset = range.start;
        while offset < range.end {
            let part = offset / CHUNK_SIZE;
            let start = offset % CHUNK_SIZE;
            let size = (range.end - offset).min(CHUNK_SIZE - start);
            let object = key(&self.name, part);
            let bytes = get(&object, start as u64..(start + size) as u64, || {
                check_interrupt(self.merging)
            })
            .with_context(|| format!("read {object}"))
            .map_err(io::Error::other)?;
            if size == range.len() {
                return Ok(OwnedBytes::new(bytes));
            }
            if result.is_empty() {
                result.reserve_exact(range.len());
            }
            result.extend_from_slice(&bytes);
            offset += size;
        }
        Ok(OwnedBytes::new(result))
    }
}

impl HasLen for RemoteFile {
    fn len(&self) -> usize {
        self.len
    }
}

impl FileHandle for RemoteFile {
    fn read_bytes(&self, range: Range<usize>) -> io::Result<OwnedBytes> {
        let range = range.start..range.end.min(self.len);
        if range.start > range.end {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if range.is_empty() {
            return Ok(OwnedBytes::empty());
        }
        let tail = self.len.saturating_sub(Self::READ_AHEAD);
        let base = if range.start >= tail {
            tail
        } else {
            range.start / Self::READ_AHEAD * Self::READ_AHEAD
        };
        let end = (base + Self::READ_AHEAD).min(self.len);
        if range.end > end {
            return self.fetch(range);
        }
        let mut window = self.window.lock();
        if window.as_ref().is_none_or(|(pos, _)| *pos != base) {
            *window = Some((base, self.cached_window(base..end)?));
        }
        let (_, bytes) = window.as_ref().unwrap();
        Ok(bytes.slice(range.start - base..range.end - base))
    }

    fn storage_block_len(&self) -> Option<usize> {
        Some(Self::READ_AHEAD)
    }
}
