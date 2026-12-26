// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use anyhow::{Context, Error, Result, anyhow, ensure};
use bytes::Bytes;
use fleet::{CHUNK_SIZE, File, Segment};
use futures::future::try_join_all;
use moka::future::Cache;
use object_store::path::Path;
use object_store::{Error as StoreError, ObjectStore, ObjectStoreExt, PutMode};
use tantivy::directory::OwnedBytes;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::disk::Disk;

const READ_CONCURRENCY: usize = 8;

/// A shared admission limit for cold reads, separate from the retained reader cache.
#[derive(Clone)]
pub struct Downloads {
    limit: u64,
    available: Arc<Semaphore>,
}

impl Downloads {
    pub fn new(bytes: u64) -> Self {
        let limit = bytes
            .min(u64::from(u32::MAX))
            .min(Semaphore::MAX_PERMITS as u64);
        Self {
            limit,
            available: Arc::new(Semaphore::new(limit as usize)),
        }
    }

    pub async fn reserve(&self, segment: &Segment) -> Result<OwnedSemaphorePermit> {
        // A batch of downloaded chunks can coexist with the assembled files.
        let mut assembled = 0_u64;
        let mut peak = 0;
        for batch in segment.files.chunks(READ_CONCURRENCY) {
            let mut incoming = 0_u64;
            for file in batch {
                let valid = if file.key.is_some() {
                    file.inline.is_empty() && file.len <= CHUNK_SIZE as u64
                } else {
                    file.inline.len() as u64 == file.len
                };
                ensure!(valid, "invalid segment chunk length");
                incoming = incoming
                    .checked_add(file.len)
                    .context("chunk size overflow")?;
            }
            assembled = assembled
                .checked_add(incoming)
                .context("segment size overflow")?;
            peak = peak.max(incoming);
        }
        let needed = assembled
            .checked_add(peak)
            .context("segment size overflow")?;
        ensure!(
            needed <= self.limit,
            "cold segment requires {needed} bytes, worker load budget is {} bytes",
            self.limit
        );
        Ok(self
            .available
            .clone()
            .acquire_many_owned(needed as u32)
            .await?)
    }
}

#[derive(Clone)]
pub struct Store {
    pub(crate) s3: Arc<dyn ObjectStore>,
    pub(crate) disk: Option<Arc<Disk>>,
    ranges: Cache<(Path, Range<u64>), Bytes>,
}

fn path(key: &str) -> Result<Path> {
    let name = key
        .strip_prefix("segments/")
        .context("expected a segment object")?;
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
        "invalid segment key"
    );
    Ok(Path::parse(key)?)
}

impl Store {
    pub fn new(s3: Arc<dyn ObjectStore>, budget: u64) -> Self {
        let ranges = Cache::builder()
            .max_capacity(budget)
            .weigher(|_, bytes: &Bytes| bytes.len().max(1) as u32)
            .build();
        Self {
            s3,
            ranges,
            disk: None,
        }
    }

    pub async fn put(&self, key: &str, bytes: Vec<u8>) -> Result<()> {
        ensure!(bytes.len() <= CHUNK_SIZE, "oversized segment chunk");
        let location = path(key)?;
        let data = Bytes::from(bytes);
        let result = self
            .s3
            .put_opts(&location, data.clone().into(), PutMode::Create.into())
            .await;
        match result {
            Ok(_) => {}
            Err(StoreError::AlreadyExists { .. }) => {
                // A committed PUT can lose its acknowledgement.
                let previous = self.s3.get(&location).await?;
                ensure!(
                    previous.meta.size == data.len() as u64 && previous.bytes().await? == data,
                    "immutable object conflict for {key}"
                );
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub async fn read(&self, key: &str, range: Range<u64>) -> Result<Vec<u8>> {
        ensure!(
            range.start <= range.end && range.end <= CHUNK_SIZE as u64,
            "invalid segment range"
        );
        let location = path(key)?;
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let bytes = self
            .ranges
            .try_get_with((location.clone(), range.clone()), async {
                let bytes = self.s3.get_range(&location, range.clone()).await?;
                ensure!(
                    bytes.len() as u64 == range.end - range.start,
                    "short read of {key}"
                );
                Ok::<_, Error>(bytes)
            })
            .await
            .map_err(|error| anyhow!("{error:#}"))?;
        Ok(bytes.to_vec())
    }

    async fn chunk(&self, file: &File) -> Result<(Bytes, u64)> {
        match &file.key {
            Some(key) => {
                ensure!(
                    file.inline.is_empty() && file.len <= CHUNK_SIZE as u64,
                    "invalid segment chunk"
                );
                let location = path(key)?;
                if let Some(disk) = &self.disk
                    && let Some(bytes) = disk.get(key, file.len).await
                {
                    return Ok((bytes, 0));
                }
                let data = self.s3.get(&location).await?;
                ensure!(
                    data.meta.size == file.len,
                    "object length changed for {key}"
                );
                let bytes = data.bytes().await?;
                ensure!(bytes.len() as u64 == file.len, "short read of {key}");
                if let Some(disk) = &self.disk {
                    disk.put(key, bytes.clone()).await;
                }
                Ok((bytes, file.len))
            }
            None => {
                ensure!(
                    file.inline.len() as u64 == file.len,
                    "invalid inline component length"
                );
                Ok((Bytes::copy_from_slice(&file.inline), 0))
            }
        }
    }

    pub async fn files(&self, segment: &Segment) -> Result<(Vec<(String, OwnedBytes)>, u64)> {
        // Fetch pieces concurrently while retaining publication order within each file.
        let mut downloaded = 0;
        let mut sizes = BTreeMap::new();
        for file in &segment.files {
            let size = sizes.entry(&file.name).or_insert(0_usize);
            *size = size
                .checked_add(usize::try_from(file.len)?)
                .context("component size overflow")?;
        }
        let mut files = BTreeMap::new();
        for (name, len) in sizes {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(len)?;
            files.insert(name, bytes);
        }
        for batch in segment.files.chunks(READ_CONCURRENCY) {
            let chunks = try_join_all(batch.iter().map(|file| self.chunk(file))).await?;
            for (file, (chunk, fetched)) in batch.iter().zip(chunks) {
                downloaded += fetched;
                files
                    .get_mut(&file.name)
                    .expect("allocated component")
                    .extend_from_slice(&chunk);
            }
        }
        let files = files
            .into_iter()
            .map(|(name, bytes)| (name.clone(), OwnedBytes::new(bytes)))
            .collect();
        Ok((files, downloaded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(lengths: &[u64]) -> Segment {
        Segment {
            id: [0; 16],
            max_doc: 1,
            num_deleted_docs: 0,
            files: lengths
                .iter()
                .enumerate()
                .map(|(part, &len)| File {
                    name: "x.fast".into(),
                    len,
                    key: Some(format!("segments/x.fast.{part}")),
                    inline: Vec::new(),
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn cold_load_admission_is_shared_and_released_on_drop() -> Result<()> {
        let chunk = CHUNK_SIZE as u64;
        let parts = READ_CONCURRENCY + 1;
        let needed = chunk * (parts + READ_CONCURRENCY) as u64;
        let request = segment(&vec![chunk; parts]);
        let downloads = Downloads::new(needed);
        let held = downloads.reserve(&request).await?;
        assert_eq!(downloads.available.available_permits(), 0);
        assert!(downloads.clone().available.try_acquire().is_err());
        drop(held);
        assert_eq!(downloads.available.available_permits(), needed as usize);
        assert!(Downloads::new(needed - 1).reserve(&request).await.is_err());
        assert!(downloads.reserve(&segment(&[u64::MAX])).await.is_err());
        Ok(())
    }
}
