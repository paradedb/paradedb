// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs::{self, Permissions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Error, Result, bail, ensure};
use fleet::engine::Reply;
use fleet::{Command, MAGIC, MAX_FRAME, Response, Run, Search, Segment, Stats};
use futures::{StreamExt, TryStreamExt, stream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tonic::async_trait;

use crate::replies::Replies;
use crate::rpc::{Peer, Target, Tls};
use crate::store::Store;
use crate::worker::{Worker, received_bytes};
use crate::{MAX_CONNECTIONS, Options, REQUEST_TIMEOUT};

const RANGE_CACHE_DIVISOR: u64 = 4;
// Independent budgets avoid holding incoming capacity while waiting for the same permits on fanout.
static PG_FRAMES: Semaphore = Semaphore::const_new(MAX_FRAME);
static IN_FLIGHT_RUNS: Semaphore = Semaphore::const_new(MAX_FRAME);

struct Pool {
    tls: Option<Tls>,
    file: Option<PathBuf>,
    peers: Mutex<Vec<Arc<Peer>>>,
}

impl Pool {
    fn new(options: &Options, addresses: &[SocketAddr], file: Option<PathBuf>) -> Result<Self> {
        let pool = Self {
            tls: options.tls()?,
            file,
            peers: Mutex::default(),
        };
        pool.set(addresses)?;
        pool.snapshot()?;
        Ok(pool)
    }

    fn healthy(&self, group: Option<(SocketAddr, NonZeroUsize)>) -> Result<Vec<Arc<Peer>>> {
        let mut peers = self.snapshot()?;
        if let Some((local, limit)) = group {
            // Partition before filtering failures so retries cannot expand the group.
            peers = peers
                .chunks(limit.get())
                .find(|chunk| chunk.iter().any(|peer| peer.address == local))
                .context("coordinator listen address missing from worker list")?
                .to_vec();
        }
        if peers.iter().any(|peer| peer.available()) {
            peers.retain(|peer| peer.available());
        }
        Ok(peers)
    }

    fn set(&self, addresses: &[SocketAddr]) -> Result<Vec<Arc<Peer>>> {
        let mut peers = self.peers.lock().expect("worker pool lock poisoned");
        if !peers
            .iter()
            .map(|p| p.address)
            .eq(addresses.iter().copied())
        {
            let mut unique = HashSet::new();
            let mut next = Vec::with_capacity(addresses.len());
            for address in addresses {
                ensure!(
                    unique.insert(*address),
                    "duplicate worker address {address}"
                );
                next.push(match peers.iter().find(|p| p.address == *address) {
                    Some(peer) => peer.clone(),
                    None => Arc::new(Peer::new(*address, self.tls.as_ref())?),
                });
            }
            *peers = next;
        }
        Ok(peers.clone())
    }

    fn snapshot(&self) -> Result<Vec<Arc<Peer>>> {
        let Some(path) = &self.file else {
            return Ok(self
                .peers
                .lock()
                .expect("worker pool lock poisoned")
                .clone());
        };
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let addresses = text
            .split([',', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::parse)
            .collect::<Result<Vec<_>, _>>()?;
        self.set(&addresses)
    }
}

#[async_trait]
pub trait Placement: Send + Sync {
    async fn assign(&self, segments: &[Segment], peers: &[Arc<Peer>]) -> Result<Vec<usize>>;
}

pub struct Coordinator {
    pool: Pool,
    placement: Box<dyn Placement>,
    group: Option<(SocketAddr, NonZeroUsize)>,
}

impl Coordinator {
    pub fn new(
        options: &Options,
        file: PathBuf,
        placement: impl Placement + 'static,
        group: Option<(SocketAddr, NonZeroUsize)>,
    ) -> Result<Self> {
        Ok(Self {
            pool: Pool::new(options, &[], Some(file))?,
            placement: Box::new(placement),
            group,
        })
    }

    pub(crate) async fn search(&self, worker: &Worker, search: Search) -> Result<Response> {
        let runs = match worker.runs.resolve(&search).await? {
            Ok(runs) => runs,
            Err(missing) => return Ok(Response::Missing(missing)),
        };
        let peers = self.pool.healthy(self.group)?;
        ensure!(!peers.is_empty(), "no search workers configured");
        validate_segments(&search.segments)?;
        let assignment = self.placement.assign(&search.segments, &peers).await?;
        distribute(search, &runs, &peers, assignment).await
    }
}

pub struct Root {
    store: Store,
    local: Worker,
    pool: Pool,
    next_coordinator: Option<AtomicUsize>,
}

impl Root {
    pub fn new(
        options: &Options,
        addresses: &[SocketAddr],
        file: Option<PathBuf>,
        coordinators: Option<PathBuf>,
    ) -> Result<Self> {
        ensure!(
            coordinators.is_none() || (addresses.is_empty() && file.is_none()),
            "cannot mix worker and coordinator endpoints"
        );
        let next_coordinator = coordinators.as_ref().map(|_| AtomicUsize::default());
        let pool = Pool::new(options, addresses, coordinators.or(file))?;
        let range_budget = options.cache_bytes() / RANGE_CACHE_DIVISOR;
        let store = options.store(range_budget)?;
        let local = Worker::new(
            store.clone(),
            options.cache_bytes() - range_budget,
            options.slots,
        );
        Ok(Self {
            store,
            local,
            pool,
            next_coordinator,
        })
    }

    pub async fn serve(self, path: &Path) -> Result<()> {
        let listener = bind(path).await?;
        let owner = fs::metadata(path)?.uid();
        let coordinator = Arc::new(self);
        let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let permit = connections.clone().acquire_owned().await?;
            let (stream, _) = listener.accept().await?;
            if !stream.peer_cred().is_ok_and(|cred| cred.uid() == owner) {
                continue;
            }
            let root = coordinator.clone();
            tokio::spawn(async move {
                let _permit = permit;
                if let Ok(Err(error)) = timeout(REQUEST_TIMEOUT, root.connection(stream)).await {
                    eprintln!("coordinator connection failed: {error:#}");
                }
            });
        }
    }

    async fn connection(&self, mut stream: UnixStream) -> Result<()> {
        let mut magic = [0; MAGIC.len()];
        stream.read_exact(&mut magic).await?;
        ensure!(magic == MAGIC, "incompatible coordinator protocol");
        let len = usize::try_from(stream.read_u64().await?)?;
        ensure!(len <= MAX_FRAME, "oversized coordinator request");
        let frame = PG_FRAMES.acquire_many(len as u32).await?;
        let mut bytes = vec![0; len];
        stream.read_exact(&mut bytes).await?;
        let command = postcard::from_bytes(&bytes);
        drop(bytes);
        drop(frame);
        let response = match command {
            Ok(command) => tokio::select! {
                _ = stream.read_u8() => return Ok(()),
                result = self.dispatch(command) => result.map_err(|e| format!("{e:#}")),
            },
            Err(error) => Err(format!("invalid coordinator request: {error}")),
        };
        let mut data = postcard::to_allocvec(&response)?;
        if data.len() > MAX_FRAME {
            data = postcard::to_allocvec(&Result::<Response, _>::Err(
                "oversized coordinator response",
            ))?;
        }
        stream.write_all(&MAGIC).await?;
        stream.write_u64(data.len() as u64).await?;
        stream.write_all(&data).await?;
        Ok(())
    }

    async fn dispatch(&self, command: Command) -> Result<Response> {
        match command {
            Command::Get { key, start, end } => {
                Ok(Response::Data(self.store.read(&key, start..end).await?))
            }
            Command::Put { key, bytes } => {
                self.store.put(&key, bytes).await?;
                Ok(Response::Stored)
            }
            Command::Search(search) => {
                let peers = self.pool.healthy(None)?;
                if peers.is_empty() {
                    ensure!(
                        self.next_coordinator.is_none(),
                        "no coordinators configured"
                    );
                    return self.local.search(*search).await;
                }
                let runs = match self.local.runs.resolve(&search).await? {
                    Ok(runs) => runs,
                    Err(missing) => return Ok(Response::Missing(missing)),
                };
                if let Some(next) = &self.next_coordinator {
                    let start = next.fetch_add(1, Ordering::Relaxed) % peers.len();
                    let preferred = (0..peers.len())
                        .map(|i| (i + start) % peers.len())
                        .min_by_key(|&i| peers[i].outstanding())
                        .context("no coordinators configured")?;
                    let ingress = received_bytes(&search);
                    let (_, replies, mut stats) =
                        dispatch_job(&peers, preferred, *search, &runs, Target::Coordinator)
                            .await?;
                    stats.run_bytes += ingress;
                    return Ok(Response::Results { replies, stats });
                }
                let assignment = assign(&search.segments, &peers)?;
                distribute(*search, &runs, &peers, assignment).await
            }
        }
    }
}

async fn bind(path: &Path) -> Result<UnixListener> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
        && UnixStream::connect(path)
            .await
            .is_err_and(|error| error.kind() == ErrorKind::ConnectionRefused)
    {
        fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub(crate) fn documents(segments: &[Segment]) -> u64 {
    segments.iter().map(|s| u64::from(s.max_doc.max(1))).sum()
}

fn validate_segments(segments: &[Segment]) -> Result<()> {
    let mut ids = HashSet::new();
    ensure!(
        segments.iter().all(|s| ids.insert(s.id)),
        "duplicate search segment"
    );
    Ok(())
}

// Longest jobs first. Tolerate one query's normal variation to preserve cache affinity.
fn assign(segments: &[Segment], workers: &[Arc<Peer>]) -> Result<Vec<usize>> {
    ensure!(!workers.is_empty(), "empty worker fleet");
    validate_segments(segments)?;
    if workers.len() == 1 {
        return Ok(vec![0; segments.len()]);
    }
    let mut jobs = (0..segments.len()).collect::<Vec<_>>();
    jobs.sort_unstable_by_key(|&i| (Reverse(segments[i].max_doc), segments[i].id));
    let mut loads: Vec<_> = workers.iter().map(|peer| peer.outstanding()).collect();
    let largest = jobs.first().map_or(0, |i| u64::from(segments[*i].max_doc));
    let baseline = loads.iter().copied().min().unwrap()
        + documents(segments).div_ceil(workers.len() as u64)
        + largest;
    for load in &mut loads {
        *load = load.saturating_sub(baseline);
    }
    let mut assignments = vec![0; segments.len()];
    for i in jobs {
        let least = *loads.iter().min().unwrap();
        let chosen = (0..workers.len())
            .filter(|&w| loads[w] == least)
            .max_by_key(|&w| {
                let mut hash = DefaultHasher::new();
                (segments[i].id, workers[w].address).hash(&mut hash);
                hash.finish()
            })
            .expect("at least one least-loaded worker");
        assignments[i] = chosen;
        loads[chosen] += u64::from(segments[i].max_doc.max(1));
    }
    Ok(assignments)
}

async fn distribute(
    mut search: Search,
    runs: &[Run],
    workers: &[Arc<Peer>],
    assignment: Vec<usize>,
) -> Result<Response> {
    let mut stats = Stats {
        run_bytes: received_bytes(&search),
        ..Stats::default()
    };
    let mut replies = Replies::new(&search)?;
    ensure!(
        assignment.len() == search.segments.len() && assignment.iter().all(|&i| i < workers.len()),
        "invalid segment assignment"
    );
    let mut groups = vec![(Vec::new(), Vec::new()); workers.len()];
    for (i, (worker, segment)) in assignment
        .iter()
        .copied()
        .zip(search.segments.drain(..))
        .enumerate()
    {
        groups[worker].0.push(i);
        groups[worker].1.push(segment);
    }
    search.provided.clear();
    let mut served = HashSet::new();
    let jobs = groups
        .into_iter()
        .enumerate()
        .filter(|(_, (_, segments))| !segments.is_empty())
        .map(|(index, (order, segments))| {
            let job = Search {
                segments,
                ..search.clone()
            };
            async move {
                let (peer, partial, metrics) =
                    dispatch_job(workers, index, job, runs, Target::Leaf).await?;
                Ok::<_, Error>((peer, order, partial, metrics))
            }
        });
    let mut answers = stream::iter(jobs).buffered(workers.len());
    while let Some((peer, order, partial, metrics)) = answers.try_next().await? {
        served.insert(peer);
        stats += metrics;
        for (i, reply) in order.into_iter().zip(partial) {
            replies.insert(i, reply).await?;
        }
    }
    stats.workers = served.len().try_into()?;
    replies.finish(stats).await
}

async fn dispatch_job(
    workers: &[Arc<Peer>],
    preferred: usize,
    mut job: Search,
    runs: &[Run],
    target: Target,
) -> Result<(SocketAddr, Vec<Reply>, Stats)> {
    let mut bytes = 0;
    let docs = documents(&job.segments);
    let mut tried = Vec::new();
    let mut peer = &workers[preferred];
    loop {
        let _reservation = peer.reserve(docs);
        job.provided.clear();
        loop {
            let payload = received_bytes(&job);
            ensure!(
                payload <= MAX_FRAME as u64,
                "deletion runs exceed worker transfer budget"
            );
            let _transfer = IN_FLIGHT_RUNS.acquire_many(payload as u32).await?;
            match peer.search(&job, target).await {
                Ok(Response::Results { replies, mut stats }) => {
                    ensure!(
                        replies.len() == job.segments.len()
                            && stats.segments as usize == replies.len(),
                        "incomplete reply from {}",
                        peer.address
                    );
                    stats.run_bytes += bytes;
                    return Ok((peer.address, replies, stats));
                }
                Ok(Response::Missing(ids)) => {
                    bytes += payload;
                    let all = !job.provided.is_empty();
                    ensure!(
                        job.provided.len() < job.runs.len(),
                        "worker rejected provided runs"
                    );
                    job.provided = job
                        .runs
                        .iter()
                        .copied()
                        .zip(runs.iter().cloned())
                        .filter(|(id, _)| all || ids.contains(id))
                        .collect();
                    ensure!(!job.provided.is_empty(), "invalid run request");
                }
                Ok(_) => bail!("invalid worker response"),
                Err(error) => {
                    bytes += payload;
                    tried.push(peer.address);
                    if !peer.retry(&error) || tried.len() == workers.len() {
                        return Err(error)
                            .with_context(|| format!("worker {} failed", peer.address));
                    }
                    eprintln!("worker {} failed, retrying: {error:#}", peer.address);
                    peer = workers
                        .iter()
                        .filter(|candidate| !tried.contains(&candidate.address))
                        .min_by_key(|candidate| candidate.outstanding())
                        .context("no available worker")?;
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
