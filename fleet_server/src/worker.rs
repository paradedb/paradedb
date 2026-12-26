// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Error, Result, anyhow, ensure};
use blake3::Hasher;
use fleet::engine::{Prepared, Reply};
use fleet::{MAGIC, Request, Response, Run, RunId, Search, Segment, Stats, Visibility, run_id};
use futures::{StreamExt, stream};
use moka::future::Cache;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;

use crate::replies::Replies;
use crate::store::{Downloads, Store};

const RUN_CACHE_DIVISOR: u64 = 4;
const MIN_ENTRY_BYTES: u64 = 256;

fn weight(bytes: u64) -> u32 {
    bytes.clamp(MIN_ENTRY_BYTES, u64::from(u32::MAX)) as u32
}

#[derive(Clone)]
pub struct RunCache(Cache<RunId, Run>);

impl RunCache {
    pub fn new(budget: u64) -> Self {
        Self(
            Cache::builder()
                .max_capacity(budget)
                .weigher(|_, run: &Run| weight(run.memory_usage() as u64))
                .build(),
        )
    }

    /// Keep strong references until all retries finish, even if a run is evicted.
    pub async fn resolve(&self, search: &Search) -> Result<Result<Vec<Run>, Vec<RunId>>> {
        for (id, run) in &search.provided {
            ensure!(
                search.runs.contains(id) && *id == run_id(run) && run.is_sorted(),
                "invalid deletion run"
            );
            self.0.insert(*id, run.clone()).await;
        }
        let mut found = Vec::with_capacity(search.runs.len());
        let mut missing = Vec::new();
        for id in &search.runs {
            if let Some((_, run)) = search.provided.iter().find(|(sent, _)| sent == id) {
                found.push(run.clone());
            } else if let Some(run) = self.0.get(id).await {
                found.push(run);
            } else {
                missing.push(*id);
            }
        }
        Ok(if missing.is_empty() {
            Ok(found)
        } else {
            Err(missing)
        })
    }
}

pub fn received_bytes(search: &Search) -> u64 {
    search
        .provided
        .iter()
        .map(|(_, run)| run.encoded_bytes() as u64)
        .sum()
}

struct Cached {
    reader: Prepared,
    weight: u32,
}

#[derive(Clone)]
pub struct Worker {
    store: Store,
    downloads: Downloads,
    pub runs: RunCache,
    readers: Cache<blake3::Hash, Arc<Cached>>,
    slots: Arc<Semaphore>,
    parallelism: usize,
}

// spawn_blocking cannot be aborted. Signal cancellation on RPC timeout or disconnect.
#[derive(Default)]
struct Cancel(Arc<AtomicBool>);

// We intentionally do NOT use `impl_safe_drop!` here because the standalone worker only sets an atomic flag.
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Worker {
    pub fn new(store: Store, budget: u64, slots: NonZeroU32) -> Self {
        let run_budget = budget / RUN_CACHE_DIVISOR;
        let parallelism = slots.get() as usize;
        Self {
            store,
            runs: RunCache::new(run_budget),
            downloads: Downloads::new(budget - run_budget),
            readers: Cache::builder()
                .max_capacity(budget - run_budget)
                .weigher(|_, entry: &Arc<Cached>| entry.weight)
                .build(),
            slots: Arc::new(Semaphore::new(parallelism)),
            parallelism,
        }
    }

    pub async fn search(&self, search: Search) -> Result<Response> {
        let runs = match self.runs.resolve(&search).await? {
            Ok(runs) => runs,
            Err(missing) => return Ok(Response::Missing(missing)),
        };
        let mut ids = HashSet::new();
        ensure!(
            search.segments.iter().all(|s| ids.insert(s.id)),
            "duplicate worker segment"
        );
        let mut stats = Stats {
            segments: search.segments.len().try_into()?,
            run_bytes: received_bytes(&search),
            ..Stats::default()
        };
        let mut replies = Replies::new(&search)?;
        let view = Arc::new(Visibility {
            snapshot: search.snapshot,
            runs,
        });
        let request = Arc::new(search.request);
        let jobs = search
            .segments
            .into_iter()
            .map(|segment| self.execute(request.clone(), segment, view.clone()))
            .collect::<Vec<_>>();
        let mut answers = stream::iter(jobs).buffered(self.parallelism).enumerate();
        while let Some((index, answer)) = answers.next().await {
            let (reply, hit, bytes) = answer?;
            stats.cache_hits += u64::from(hit);
            stats.store_bytes += bytes;
            replies.insert(index, reply).await?;
        }
        replies.finish(stats).await
    }

    async fn execute(
        &self,
        request: Arc<Request>,
        segment: Segment,
        view: Arc<Visibility>,
    ) -> Result<(Reply, bool, u64)> {
        let slot = self.slots.clone().acquire_owned().await?;
        // Include deletion masks, physical keys and schema. No snapshot decisions are cached.
        let key = postcard::to_io(
            &(MAGIC, &request.schema, &request.settings, &segment),
            Hasher::new(),
        )?
        .finalize();
        let mut downloaded = 0;
        let entry = self
            .readers
            .entry(key)
            .or_try_insert_with(async {
                let reservation = self.downloads.reserve(&segment).await?;
                let (files, fetched) = self.store.files(&segment).await?;
                let weight = weight(files.iter().map(|(_, bytes)| bytes.len() as u64).sum());
                downloaded = fetched;
                let request = request.clone();
                let reader = spawn_blocking(move || {
                    let _reservation = reservation;
                    Prepared::open(&request, &segment, files)
                })
                .await??;
                Ok::<_, Error>(Arc::new(Cached { reader, weight }))
            })
            .await
            .map_err(|e| anyhow!("{e:#}"))?;
        let hit = !entry.is_fresh();
        let reader = entry.into_value();
        let cancel = Cancel::default();
        let flag = cancel.0.clone();
        let reply = spawn_blocking(move || {
            let _slot = slot;
            reader
                .reader
                .execute(&request, &view, || flag.load(Ordering::Relaxed))
        })
        .await??;
        Ok((reply, hit, downloaded))
    }
}
