// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, ensure};
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::footer::FOOTER_LEN;
use tantivy::directory::{
    DirectoryLock, FileHandle, InnerWritePtr, Lock, OwnedBytes, WatchCallback, WatchHandle,
};
use tantivy::index::{SegmentId, SegmentMetaInventory};
use tantivy::schema::Schema;
use tantivy::{Directory, Index, IndexMeta, IndexSettings, ReloadPolicy, Searcher};

use super::bitmap_len;
use crate::{Request, Segment};

/// A pinned generation of one segment. Clones share the worker's cached bytes.
#[derive(Clone, Debug)]
struct Files {
    schema: Schema,
    settings: IndexSettings,
    id: SegmentId,
    max_doc: u32,
    num_deleted_docs: u32,
    objects: HashMap<PathBuf, Arc<OwnedBytes>>,
}

pub(super) fn open(
    request: &Request,
    segment: &Segment,
    files: Vec<(String, OwnedBytes)>,
) -> Result<Searcher> {
    ensure!(
        segment.num_deleted_docs <= segment.max_doc,
        "invalid segment document counts"
    );
    let mut objects = HashMap::with_capacity(files.len());
    for (path, bytes) in files {
        ensure!(
            bytes.len() >= FOOTER_LEN,
            "truncated segment component {path}"
        );
        ensure!(
            objects
                .insert(PathBuf::from(path), Arc::new(bytes))
                .is_none(),
            "duplicate segment component"
        );
    }
    let id = SegmentId::from_bytes(segment.id);
    let uuid = id.uuid_string();
    ensure!(
        objects.contains_key(&PathBuf::from(format!("{uuid}.fast"))),
        "missing fast fields"
    );
    let mask = objects.get(&PathBuf::from(format!("{uuid}.0.del")));
    ensure!(
        mask.is_some() == (segment.num_deleted_docs > 0),
        "incorrect deletion generation"
    );
    if let Some(mask) = mask {
        ensure!(
            mask.len() == bitmap_len(segment.max_doc) + FOOTER_LEN
                && mask.starts_with(&segment.max_doc.to_le_bytes()),
            "inconsistent deletion mask size"
        );
    }
    let paths: Vec<_> = objects.keys().cloned().collect();
    let index = Index::open(Files {
        schema: serde_json::from_slice(&request.schema)?,
        settings: serde_json::from_slice(&request.settings)?,
        id,
        max_doc: segment.max_doc,
        num_deleted_docs: segment.num_deleted_docs,
        objects,
    })?;
    for path in paths {
        ensure!(
            index.directory().validate_checksum(&path)?,
            "invalid checksum on {}",
            path.display()
        );
    }
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    let searcher = reader.searcher();
    ensure!(
        searcher.num_docs() == u64::from(segment.max_doc - segment.num_deleted_docs),
        "inconsistent segment deletion mask"
    );
    Ok(searcher)
}

fn read_only() -> io::Error {
    io::Error::from(io::ErrorKind::ReadOnlyFilesystem)
}

impl Directory for Files {
    fn load_metas(&self, inventory: &SegmentMetaInventory) -> tantivy::Result<IndexMeta> {
        let mut meta = inventory.new_segment_meta(self.id, self.max_doc);
        if self.num_deleted_docs > 0 {
            meta = meta.with_delete_meta(self.num_deleted_docs, 0);
        }
        Ok(IndexMeta {
            index_settings: self.settings.clone(),
            persisted_custom_extensions: Vec::new(),
            schema: self.schema.clone(),
            segments: vec![meta],
            opstamp: 0,
            payload: None,
        })
    }

    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let bytes = self
            .objects
            .get(path)
            .ok_or_else(|| OpenReadError::FileDoesNotExist(path.into()))?;
        Ok(bytes.clone())
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        Ok(self.objects.contains_key(path))
    }

    fn acquire_lock(&self, _: &Lock) -> Result<DirectoryLock, LockError> {
        Ok(DirectoryLock::from(Box::new(())))
    }

    fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> {
        Ok(WatchHandle::empty())
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.objects
            .get(path)
            .map(|bytes| bytes.to_vec())
            .ok_or_else(|| OpenReadError::FileDoesNotExist(path.into()))
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        Err(DeleteError::IoError {
            io_error: read_only().into(),
            filepath: path.into(),
        })
    }

    fn open_write_inner(&self, path: &Path) -> Result<InnerWritePtr, OpenWriteError> {
        Err(OpenWriteError::wrap_io_error(read_only(), path.into()))
    }

    fn atomic_write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        Err(read_only())
    }

    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }
}
