// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Optional local cache of immutable S3 chunks. A failed disk read is a cache miss.

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use blake3::Hash;
use bytes::Bytes;
use lru::LruCache;
use tempfile::{Builder, NamedTempFile};
use tokio::task::spawn_blocking;

const DIR: &str = "paradedb-chunks-v1";
const TEMP_PREFIX: &str = "upload-";
const SUFFIX: &str = ".chunk";

pub struct Disk {
    root: PathBuf,
    namespace: Hash,
    budget: u64,
    entries: Mutex<Entries>,
    _lock: File,
}

struct Entries {
    lru: LruCache<Hash, u64>,
    size: u64,
}

impl Disk {
    pub fn open(dir: &Path, namespace: Hash, budget: u64) -> Result<Self> {
        let root = dir.join(DIR);
        fs::create_dir_all(&root)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("lock"))?;
        lock.try_lock()
            .context("use a separate --cache-dir for each worker")?;
        let cache = Self {
            root,
            namespace,
            budget,
            entries: Mutex::new(Entries {
                lru: LruCache::unbounded(),
                size: 0,
            }),
            _lock: lock,
        };
        let mut chunks = Vec::new();
        for item in fs::read_dir(&cache.root)? {
            let item = item?;
            if !item.file_type()?.is_file() {
                continue;
            }
            let name = item.file_name();
            let name = name.to_string_lossy();
            if let Some(id) = name
                .strip_suffix(SUFFIX)
                .and_then(|s| Hash::from_hex(s).ok())
            {
                let meta = item.metadata()?;
                chunks.push((meta.modified()?, id, meta.len()));
            } else if name.starts_with(TEMP_PREFIX) {
                fs::remove_file(item.path())?;
            }
        }
        chunks.sort_unstable_by_key(|(time, _, _)| *time);
        for (_, id, size) in chunks {
            cache.track(id, size, None)?;
        }
        Ok(cache)
    }

    fn id(&self, key: &str) -> Hash {
        blake3::keyed_hash(self.namespace.as_bytes(), key.as_bytes())
    }

    fn path(&self, id: Hash) -> PathBuf {
        self.root.join(format!("{id}{SUFFIX}"))
    }

    fn track(&self, id: Hash, size: u64, temporary: Option<NamedTempFile>) -> Result<()> {
        let mut entries = self.entries.lock().expect("disk cache lock poisoned");
        if let Some(file) = temporary {
            file.persist(self.path(id))?;
        }
        let old = entries.lru.put(id, size).unwrap_or_default();
        entries.size = entries.size - old + size;
        while entries.size > self.budget {
            let (&victim, &size) = entries.lru.peek_lru().context("invalid cache accounting")?;
            if let Err(error) = fs::remove_file(self.path(victim))
                && error.kind() != ErrorKind::NotFound
            {
                return Err(error.into());
            }
            entries.lru.pop_lru();
            entries.size -= size;
        }
        Ok(())
    }

    fn read(&self, id: Hash, len: u64) -> Option<Bytes> {
        let size = len.checked_add(blake3::OUT_LEN as u64)?;
        let file = {
            let mut entries = self.entries.lock().ok()?;
            if *entries.lru.get(&id)? != size {
                return None;
            }
            File::open(self.path(id)).ok()?
        };
        let mut bytes = Vec::with_capacity(size as usize);
        if file.take(size + 1).read_to_end(&mut bytes).ok()? as u64 != size {
            return None;
        }
        let (contents, digest) = bytes.split_at(len as usize);
        if digest != blake3::keyed_hash(id.as_bytes(), contents).as_bytes() {
            return None;
        }
        bytes.truncate(len as usize);
        Some(bytes.into())
    }

    fn write(&self, id: Hash, bytes: &[u8]) -> Result<()> {
        let size = (bytes.len() + blake3::OUT_LEN) as u64;
        if size <= self.budget {
            let mut temporary = Builder::new().prefix(TEMP_PREFIX).tempfile_in(&self.root)?;
            temporary.write_all(bytes)?;
            temporary.write_all(blake3::keyed_hash(id.as_bytes(), bytes).as_bytes())?;
            self.track(id, size, Some(temporary))?;
        }
        Ok(())
    }

    pub async fn get(self: &Arc<Self>, key: &str, len: u64) -> Option<Bytes> {
        let id = self.id(key);
        let cache = self.clone();
        spawn_blocking(move || cache.read(id, len))
            .await
            .ok()
            .flatten()
    }

    pub async fn put(self: &Arc<Self>, key: &str, data: Bytes) {
        let id = self.id(key);
        let cache = self.clone();
        if let Ok(Err(error)) = spawn_blocking(move || cache.write(id, &data)).await {
            eprintln!("disk cache write failed: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn checksums_capacity_restart_and_isolation() -> Result<()> {
        let dir = tempdir()?;
        let namespace = blake3::hash(b"first");
        let bytes = b"sample";
        let size = (blake3::OUT_LEN + bytes.len()) as u64;
        let cache = Disk::open(dir.path(), namespace, size)?;
        assert!(Disk::open(dir.path(), namespace, size).is_err());
        cache.write(cache.id("a"), bytes)?;
        let id = cache.id("b");
        cache.write(id, bytes)?;
        assert!(cache.read(cache.id("a"), bytes.len() as u64).is_none());
        drop(cache);
        let restarted = Disk::open(dir.path(), namespace, size)?;
        assert_eq!(
            restarted.read(id, bytes.len() as u64).unwrap().as_ref(),
            bytes
        );
        fs::write(restarted.path(id), vec![0; size as usize])?;
        assert!(restarted.read(id, bytes.len() as u64).is_none());
        restarted.write(id, bytes)?;
        drop(restarted);
        let other = Disk::open(dir.path(), blake3::hash(b"second"), size)?;
        assert!(other.read(other.id("b"), bytes.len() as u64).is_none());
        Ok(())
    }
}
