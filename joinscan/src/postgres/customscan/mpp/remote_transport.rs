// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

//! TCP gRPC transport, URL resolution, query header propagation, and coordinator-pinned
//! `RouteTaskHandler` for distributed queries over persistent remote workers.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use datafusion::common::{DataFusionError, Result};
use datafusion::physical_plan::ExecutionPlan;
use datafusion_distributed::grpc::{BoxCloneSyncChannel, EndpointExt, create_worker_client};
use datafusion_distributed::{
    ChannelResolver, RouteTaskEvent, RouteTaskEventResponse, RouteTaskHandler, WorkerChannel,
    WorkerResolver,
};
use futures::future::{BoxFuture, Shared};
use futures::{FutureExt, Stream};
use hyper_util::rt::TokioIo;
use pgrx::pg_sys;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::codegen::http::{HeaderMap, HeaderName, HeaderValue, Uri};
use tonic::transport::Endpoint;
use tonic::transport::server::{Connected, TcpConnectInfo};
use tower::ServiceExt;
use url::Url;

use crate::api::{HashMap, HashSet};
use crate::postgres::customscan::mpp::glue::{BgWorkerCount, LeaderParticipation, MppBudget};
use crate::postgres::customscan::mpp::remote_registry::{self, DatabaseOid};
use crate::postgres::customscan::mpp::worker::HTTP2_STREAM_WINDOW_SIZE;
pub use crate::scan::execution_plan::{
    stage_task_index_requires_coordinator, stage_task_requires_coordinator,
};

/// Passthrough HTTP/2 header carrying compact query validation and memory metadata.
/// Intentionally avoids `datafusion-distributed`'s reserved `x-datafusion-distributed-config-`
/// prefix and keeps variable-sized segment views in protobuf node payloads instead of headers.
pub const REMOTE_QUERY_HEADER_NAME: &str = "x-paradedb-remote-query";

/// Compact metadata forwarded from coordinator to every remote worker in `WorkerQueryContext`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RemoteQueryHeader {
    pub query_id: u64,
    pub system_identifier: u64,
    pub db_oid: u32,
    pub pg_search_version: String,
    pub coordinator_url: String,
    pub work_mem_bytes: usize,
    pub hash_mem_multiplier: f64,
    #[serde(default)]
    pub spill_to_disk: bool,
}

impl RemoteQueryHeader {
    /// Capture validation and memory metadata from the current coordinator backend.
    pub fn from_current_backend(coordinator_url: &Url, query_id: u64) -> Self {
        Self {
            query_id,
            system_identifier: unsafe { pg_sys::GetSystemIdentifier() },
            db_oid: unsafe { pg_sys::MyDatabaseId.to_u32() },
            pg_search_version: env!("CARGO_PKG_VERSION").to_string(),
            coordinator_url: coordinator_url.to_string(),
            work_mem_bytes: unsafe { (pg_sys::work_mem as usize).saturating_mul(1024) },
            hash_mem_multiplier: unsafe { pg_sys::hash_mem_multiplier },
            spill_to_disk: crate::gucs::spill_to_disk(),
        }
    }

    pub fn to_header_map(&self) -> Result<HeaderMap> {
        let json = serde_json::to_string(self).map_err(|e| {
            DataFusionError::Internal(format!("remote query header serialize failed: {e}"))
        })?;
        let value = HeaderValue::from_str(&json).map_err(|e| {
            DataFusionError::Internal(format!("remote query header invalid ASCII: {e}"))
        })?;
        let mut map = HeaderMap::new();
        map.insert(HeaderName::from_static(REMOTE_QUERY_HEADER_NAME), value);
        Ok(map)
    }

    pub fn from_header_map(headers: &HeaderMap) -> Result<Self> {
        let raw = headers
            .get(REMOTE_QUERY_HEADER_NAME)
            .ok_or_else(|| {
                DataFusionError::Execution(format!(
                    "remote worker missing required header '{REMOTE_QUERY_HEADER_NAME}'"
                ))
            })?
            .to_str()
            .map_err(|e| {
                DataFusionError::Execution(format!(
                    "remote worker header '{REMOTE_QUERY_HEADER_NAME}' is not valid UTF-8: {e}"
                ))
            })?;
        serde_json::from_str(raw).map_err(|e| {
            DataFusionError::Execution(format!(
                "remote worker failed to parse '{REMOTE_QUERY_HEADER_NAME}': {e}"
            ))
        })
    }
}

/// Resolved remote worker endpoints for a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteWorkerTarget {
    /// Local loopback pool (`paradedb.distributed_worker_urls = 'local'`), capped by the
    /// query's `MppBudget` for apples-to-apples comparison against local DSM MPP.
    LocalLoopback(Vec<Url>),
    /// Explicit static cluster endpoints (`http://host:port,...`).
    StaticCluster(Vec<Url>),
}

impl RemoteWorkerTarget {
    pub fn urls(&self) -> &[Url] {
        match self {
            Self::LocalLoopback(urls) | Self::StaticCluster(urls) => urls,
        }
    }

    pub fn is_loopback(&self) -> bool {
        match self {
            Self::LocalLoopback(_) => true,
            Self::StaticCluster(urls) => urls.iter().all(url_is_loopback),
        }
    }

    /// Derive the effective [`MppBudget`] for planning and routing under this remote target.
    /// Returns `None` if fewer workers are available than `leader.min_mpp_bg_workers()`.
    pub fn effective_budget(&self, base_budget: MppBudget) -> Option<(MppBudget, Vec<Url>)> {
        let urls: Vec<Url> = match self {
            Self::LocalLoopback(urls) => urls
                .iter()
                .take(base_budget.bg_workers.get() as usize)
                .cloned()
                .collect(),
            Self::StaticCluster(urls) => urls.clone(),
        };
        let count = BgWorkerCount::new(urls.len() as u32);
        if count < base_budget.leader.min_mpp_bg_workers() {
            return None;
        }
        Some((MppBudget::new(count, base_budget.leader), urls))
    }
}

fn url_is_loopback(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
    )
}

/// Parse an explicit comma-separated list of worker URLs from `paradedb.distributed_worker_urls`.
pub fn parse_static_worker_urls(raw: &str) -> std::result::Result<Vec<Url>, String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::default();
    for token in raw.split(',') {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = Url::parse(trimmed)
            .map_err(|e| format!("invalid distributed worker URL '{trimmed}': {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!(
                "distributed worker URL '{trimmed}' must use http:// or https://"
            ));
        }
        if parsed.host_str().is_none() || parsed.port_or_known_default().is_none() {
            return Err(format!(
                "distributed worker URL '{trimmed}' must include host and port"
            ));
        }
        if seen.insert(parsed.as_str().to_string()) {
            urls.push(parsed);
        }
    }
    Ok(urls)
}

/// Resolve configured remote workers for the current database from
/// `paradedb.distributed_worker_urls`. Returns `None` when remote mode is disabled (`""`) or
/// when `"local"` has no ready workers yet (triggering an on-demand request to the launcher and
/// clean fallback to local DSM MPP).
pub fn resolve_remote_workers_for_current_db() -> Option<RemoteWorkerTarget> {
    let raw = crate::gucs::distributed_worker_urls();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("local") {
        let db = DatabaseOid(unsafe { pg_sys::MyDatabaseId.to_u32() });
        let workers = remote_registry::local_workers_for_db(db);
        if workers.is_empty() {
            remote_registry::request_db(db);
            return None;
        }
        let urls = workers
            .into_iter()
            .filter_map(|(_, port)| Url::parse(&format!("http://127.0.0.1:{}", port.0)).ok())
            .collect::<Vec<_>>();
        if urls.is_empty() {
            return None;
        }
        return Some(RemoteWorkerTarget::LocalLoopback(urls));
    }

    match parse_static_worker_urls(trimmed) {
        Ok(urls) if !urls.is_empty() => Some(RemoteWorkerTarget::StaticCluster(urls)),
        Ok(_) => None,
        Err(err) => {
            pgrx::warning!("paradedb.distributed_worker_urls ignored: {err}");
            None
        }
    }
}

/// `WorkerResolver` listing the remote worker URLs plus (when `LeaderParticipation::Participating`)
/// the coordinator's own URL.
#[derive(Clone, Debug)]
pub struct StaticWorkerResolver {
    urls: Vec<Url>,
}

impl StaticWorkerResolver {
    pub fn new(
        coordinator_url: Url,
        remote_urls: Vec<Url>,
        leader_participation: LeaderParticipation,
    ) -> Self {
        let mut urls = remote_urls;
        if leader_participation.is_participating() {
            urls.push(coordinator_url);
        }
        Self { urls }
    }

    /// Placeholder URLs for plan-time distributed planning before the coordinator's ephemeral
    /// TCP port is bound.
    pub fn for_planning(budget: MppBudget, remote_urls: &[Url]) -> Self {
        let placeholder = Url::parse("http://127.0.0.1:1").expect("valid placeholder URL");
        Self::new(placeholder, remote_urls.to_vec(), budget.leader)
    }
}

impl WorkerResolver for StaticWorkerResolver {
    fn get_urls(&self) -> Result<Vec<Url>> {
        Ok(self.urls.clone())
    }
}

/// Broadcast shutdown signal shared across every coordinator-owned TCP stream (both inbound
/// connections accepted by the ephemeral coordinator server and outbound client connections to
/// remote workers). Calling [`Self::close`] wakes every parked socket task and causes it to drop
/// its `TcpStream` and return `ConnectionReset`, ensuring Tonic/hyper per-connection tasks exit
/// immediately instead of stalling `PgTokioRuntime::quiesce_tasks()`.
#[derive(Default)]
pub struct TcpShutdownSignal {
    closed: AtomicBool,
    next_id: AtomicU64,
    wakers: parking_lot::Mutex<HashMap<u64, Waker>>,
}

impl TcpShutdownSignal {
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn register(&self, id: u64, waker: &Waker) {
        let mut map = self.wakers.lock();
        if self.closed.load(Ordering::Acquire) {
            drop(map);
            waker.wake_by_ref();
            return;
        }
        match map.get_mut(&id) {
            Some(existing) => existing.clone_from(waker),
            None => {
                map.insert(id, waker.clone());
            }
        }
    }

    fn unregister(&self, id: u64) {
        self.wakers.lock().remove(&id);
    }

    /// Close all streams sharing this signal and wake every parked reader/writer task.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let wakers: Vec<Waker> = self.wakers.lock().drain().map(|(_, w)| w).collect();
        for waker in wakers {
            waker.wake();
        }
    }
}

/// `TcpStream` wrapper that always enables `TCP_NODELAY` directly on the OS socket (Tonic's
/// `Server::serve_with_incoming_shutdown` ignores `Server::tcp_nodelay`) and immediately tears
/// down the socket when [`TcpShutdownSignal::close`] fires.
pub struct ShutdownAwareTcpStream {
    inner: Option<TcpStream>,
    read_id: u64,
    write_id: u64,
    shutdown: Arc<TcpShutdownSignal>,
    connect_info: TcpConnectInfo,
}

impl ShutdownAwareTcpStream {
    pub fn new(stream: TcpStream, shutdown: Arc<TcpShutdownSignal>) -> Self {
        let _ = stream.set_nodelay(true);
        let connect_info = stream.connect_info();
        let read_id = shutdown.alloc_id();
        let write_id = shutdown.alloc_id();
        let inner = (!shutdown.is_closed()).then_some(stream);
        Self {
            inner,
            read_id,
            write_id,
            shutdown,
            connect_info,
        }
    }

    fn closed_err(&mut self) -> io::Error {
        self.inner = None;
        io::Error::new(
            io::ErrorKind::ConnectionReset,
            "remote mpp transport shut down",
        )
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because this only unregisters pure-Rust
// `Waker` slots from `TcpShutdownSignal` without touching Postgres FFI, and must run on unwind.
impl Drop for ShutdownAwareTcpStream {
    fn drop(&mut self) {
        self.shutdown.unregister(self.read_id);
        self.shutdown.unregister(self.write_id);
    }
}

impl Connected for ShutdownAwareTcpStream {
    type ConnectInfo = TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.connect_info.clone()
    }
}

impl AsyncRead for ShutdownAwareTcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.shutdown.is_closed() {
            return Poll::Ready(Err(this.closed_err()));
        }
        let Some(stream) = this.inner.as_mut() else {
            return Poll::Ready(Err(this.closed_err()));
        };
        match Pin::new(stream).poll_read(cx, buf) {
            Poll::Pending => {
                this.shutdown.register(this.read_id, cx.waker());
                if this.shutdown.is_closed() {
                    return Poll::Ready(Err(this.closed_err()));
                }
                Poll::Pending
            }
            ready => ready,
        }
    }
}

impl AsyncWrite for ShutdownAwareTcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.shutdown.is_closed() {
            return Poll::Ready(Err(this.closed_err()));
        }
        let Some(stream) = this.inner.as_mut() else {
            return Poll::Ready(Err(this.closed_err()));
        };
        match Pin::new(stream).poll_write(cx, buf) {
            Poll::Pending => {
                this.shutdown.register(this.write_id, cx.waker());
                if this.shutdown.is_closed() {
                    return Poll::Ready(Err(this.closed_err()));
                }
                Poll::Pending
            }
            ready => ready,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.shutdown.is_closed() {
            return Poll::Ready(Err(this.closed_err()));
        }
        let Some(stream) = this.inner.as_mut() else {
            return Poll::Ready(Err(this.closed_err()));
        };
        match Pin::new(stream).poll_flush(cx) {
            Poll::Pending => {
                this.shutdown.register(this.write_id, cx.waker());
                if this.shutdown.is_closed() {
                    return Poll::Ready(Err(this.closed_err()));
                }
                Poll::Pending
            }
            ready => ready,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.shutdown.is_closed() {
            this.inner = None;
            return Poll::Ready(Ok(()));
        }
        let Some(stream) = this.inner.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        match Pin::new(stream).poll_shutdown(cx) {
            Poll::Pending => {
                this.shutdown.register(this.write_id, cx.waker());
                if this.shutdown.is_closed() {
                    this.inner = None;
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending
            }
            ready => ready,
        }
    }
}

/// Incoming stream wrapping accepted `TcpStream`s in [`ShutdownAwareTcpStream`] so every
/// coordinator server socket has `TCP_NODELAY = true` and tears down immediately on shutdown.
pub struct ShutdownAwareTcpIncoming {
    inner: TcpListenerStream,
    shutdown: Arc<TcpShutdownSignal>,
}

impl ShutdownAwareTcpIncoming {
    pub fn new(inner: TcpListenerStream, shutdown: Arc<TcpShutdownSignal>) -> Self {
        Self { inner, shutdown }
    }
}

impl Stream for ShutdownAwareTcpIncoming {
    type Item = io::Result<ShutdownAwareTcpStream>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.shutdown.is_closed() {
            return Poll::Ready(None);
        }
        match Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(stream))) => Poll::Ready(Some(Ok(ShutdownAwareTcpStream::new(
                stream,
                Arc::clone(&this.shutdown),
            )))),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

type SharedChannelFuture =
    Shared<BoxFuture<'static, std::result::Result<BoxCloneSyncChannel, String>>>;

/// Cached HTTP/2 TCP channel pool that always enables `TCP_NODELAY` and a `4 MiB` per-stream
/// HTTP/2 window (`HTTP2_STREAM_WINDOW_SIZE`), and optionally binds every outbound socket to a
/// [`TcpShutdownSignal`] for deterministic coordinator teardown.
pub struct TcpChannelPool {
    cache: parking_lot::Mutex<HashMap<Url, SharedChannelFuture>>,
    shutdown: Option<Arc<TcpShutdownSignal>>,
}

impl Default for TcpChannelPool {
    fn default() -> Self {
        Self::new(None)
    }
}

impl TcpChannelPool {
    pub fn new(shutdown: Option<Arc<TcpShutdownSignal>>) -> Self {
        Self {
            cache: parking_lot::Mutex::new(HashMap::default()),
            shutdown,
        }
    }

    pub async fn get_channel(&self, url: &Url) -> Result<BoxCloneSyncChannel> {
        let fut = {
            let mut cache = self.cache.lock();
            if let Some(existing) = cache.get(url) {
                existing.clone()
            } else {
                let url_str = url.to_string();
                let shutdown = self.shutdown.clone();
                let built: SharedChannelFuture = async move {
                    let endpoint = Endpoint::from_shared(url_str.clone())
                        .map_err(|err| format!("Invalid worker URL '{url_str}': {err}"))?
                        .tcp_nodelay(true)
                        .initial_stream_window_size(HTTP2_STREAM_WINDOW_SIZE)
                        .with_distributed_datafusion_defaults();
                    let mut channel = if let Some(sig) = shutdown {
                        let connector = tower::service_fn(move |uri: Uri| {
                            let sig = Arc::clone(&sig);
                            async move {
                                if sig.is_closed() {
                                    return Err(io::Error::new(
                                        io::ErrorKind::ConnectionReset,
                                        "remote mpp coordinator shut down",
                                    ));
                                }
                                let host = uri
                                    .host()
                                    .map(|h| h.trim_start_matches('[').trim_end_matches(']'))
                                    .ok_or_else(|| {
                                        io::Error::new(
                                            io::ErrorKind::InvalidInput,
                                            format!("worker URI missing host: {uri}"),
                                        )
                                    })?;
                                let port = uri.port_u16().unwrap_or(80);
                                let stream = TcpStream::connect((host, port)).await?;
                                Ok(TokioIo::new(ShutdownAwareTcpStream::new(stream, sig)))
                            }
                        });
                        endpoint
                            .connect_with_connector(connector)
                            .await
                            .map_err(|err| {
                                format!(
                                    "Error connecting to Distributed DataFusion worker on '{url_str}': {err}"
                                )
                            })?
                    } else {
                        endpoint.connect().await.map_err(|err| {
                            format!(
                                "Error connecting to Distributed DataFusion worker on '{url_str}': {err}"
                            )
                        })?
                    };
                    channel.ready().await.map_err(|err| {
                        format!(
                            "Error waiting for Distributed DataFusion channel to be ready on '{url_str}': {err}"
                        )
                    })?;
                    Ok(BoxCloneSyncChannel::new(channel))
                }
                .boxed()
                .shared();
                cache.insert(url.clone(), built.clone());
                built
            }
        };

        fut.await.map_err(|err| {
            self.cache.lock().remove(url);
            DataFusionError::Execution(err)
        })
    }
}

#[async_trait]
impl ChannelResolver for TcpChannelPool {
    async fn get_worker_client_for_url(&self, url: &Url) -> Result<Box<dyn WorkerChannel>> {
        self.get_channel(url).await.map(create_worker_client)
    }
}

/// Cached HTTP/2 TCP `ChannelResolver` backed by [`TcpChannelPool`], with explicit `close_all()`
/// and a shared [`TcpShutdownSignal`] so coordinator teardown drops all channels and forcibly
/// closes any lingering TCP sockets before `PgTokioRuntime::quiesce_tasks()`.
#[derive(Clone)]
pub struct RemoteTcpChannelResolver {
    inner: Arc<parking_lot::Mutex<Option<Arc<TcpChannelPool>>>>,
}

impl RemoteTcpChannelResolver {
    pub fn new(shutdown: Arc<TcpShutdownSignal>) -> Self {
        Self {
            inner: Arc::new(parking_lot::Mutex::new(Some(Arc::new(
                TcpChannelPool::new(Some(shutdown)),
            )))),
        }
    }

    /// Drop the underlying [`TcpChannelPool`] and all cached HTTP/2 TCP channels.
    pub fn close_all(&self) {
        self.inner.lock().take();
    }
}

#[async_trait]
impl ChannelResolver for RemoteTcpChannelResolver {
    async fn get_worker_client_for_url(&self, url: &Url) -> Result<Box<dyn WorkerChannel>> {
        let resolver = self.inner.lock().clone().ok_or_else(|| {
            DataFusionError::Execution("remote mpp channel resolver has been shut down".to_string())
        })?;
        resolver.get_worker_client_for_url(url).await
    }
}

/// Worker-side `ChannelResolver` that reuses persistent `TCP_NODELAY` HTTP/2 channels for
/// long-lived sibling workers while isolating ephemeral per-query coordinator URLs in a
/// task-scoped pool so closed coordinator ports are never cached across queries.
pub struct WorkerPeerChannelResolver {
    persistent_peers: Arc<TcpChannelPool>,
    coordinator_url: Option<Url>,
    ephemeral_coordinator: TcpChannelPool,
}

impl WorkerPeerChannelResolver {
    pub fn new(persistent_peers: Arc<TcpChannelPool>, coordinator_url: Option<Url>) -> Self {
        Self {
            persistent_peers,
            coordinator_url,
            ephemeral_coordinator: TcpChannelPool::default(),
        }
    }
}

#[async_trait]
impl ChannelResolver for WorkerPeerChannelResolver {
    async fn get_worker_client_for_url(&self, url: &Url) -> Result<Box<dyn WorkerChannel>> {
        if self.coordinator_url.as_ref() == Some(url) {
            self.ephemeral_coordinator
                .get_worker_client_for_url(url)
                .await
        } else {
            self.persistent_peers.get_worker_client_for_url(url).await
        }
    }
}

/// Routes each distributed task to either the coordinator (`LocalWorkerContext` in-process) or
/// a remote TCP worker, with automatic failover to the coordinator on remote dial/admission errors.
pub struct PgSearchRouteTaskHandler {
    coordinator_url: Url,
    remote_urls: Vec<Url>,
    candidates: Vec<Url>,
    mutable_source_indices: HashSet<usize>,
}

impl PgSearchRouteTaskHandler {
    pub fn new(
        coordinator_url: Url,
        remote_urls: Vec<Url>,
        leader_participation: LeaderParticipation,
        mutable_source_indices: HashSet<usize>,
    ) -> Self {
        let mut candidates = remote_urls.clone();
        if leader_participation.is_participating() {
            candidates.push(coordinator_url.clone());
        }
        if candidates.is_empty() {
            candidates.push(coordinator_url.clone());
        }
        Self {
            coordinator_url,
            remote_urls,
            candidates,
            mutable_source_indices,
        }
    }

    fn select_primary_url(
        &self,
        stage_plan: &Arc<dyn ExecutionPlan>,
        task_specialized_plan: &Arc<dyn ExecutionPlan>,
        task_number: usize,
        task_count: usize,
    ) -> Url {
        if stage_task_requires_coordinator(task_specialized_plan, &self.mutable_source_indices) {
            return self.coordinator_url.clone();
        }
        // Deterministically inspect all tasks in this stage so that when any task (e.g. `t0`
        // holding mutable segments) is already pinned to the coordinator, remote-eligible tasks
        // spread across `remote_urls` starting at `remote_0` rather than leaving `remote_0` idle
        // and piling `t8` onto the coordinator's single main thread alongside visibility RPCs.
        let mut stage_has_coord_pinned = false;
        let mut remote_rank = 0usize;
        for t in 0..task_count {
            let pinned = stage_task_index_requires_coordinator(
                stage_plan,
                Some(t),
                &self.mutable_source_indices,
            );
            if pinned {
                stage_has_coord_pinned = true;
            } else if t < task_number {
                remote_rank += 1;
            }
        }
        let pool = if stage_has_coord_pinned && !self.remote_urls.is_empty() {
            &self.remote_urls
        } else {
            &self.candidates
        };
        pool[remote_rank % pool.len()].clone()
    }
}

#[async_trait]
impl RouteTaskHandler for PgSearchRouteTaskHandler {
    async fn handle(&self, ev: RouteTaskEvent<'_>) -> Option<Result<RouteTaskEventResponse>> {
        let primary = self.select_primary_url(
            ev.stage_plan,
            ev.task_specialized_plan,
            ev.task_key.task_number,
            ev.task_count,
        );
        match ev.dialer.dial(primary.clone()).await {
            Ok(resp) => Some(Ok(resp)),
            Err(err) if primary != self.coordinator_url => {
                // Synchronous dial / admission failure (e.g. standby restarting, version mismatch):
                // fail over cleanly to the coordinator's in-process worker.
                match ev.dialer.dial(self.coordinator_url.clone()).await {
                    Ok(resp) => Some(Ok(resp)),
                    Err(_) => Some(Err(err)),
                }
            }
            Err(err) => Some(Err(err)),
        }
    }
}

/// Convert `paradedb.distributed_compression` to `datafusion-distributed`'s compression setting.
pub fn configured_distributed_compression() -> Option<datafusion_distributed::CompressionType> {
    match crate::gucs::distributed_compression() {
        crate::gucs::DistributedCompression::Off => None,
        crate::gucs::DistributedCompression::Lz4 => {
            Some(datafusion_distributed::CompressionType::LZ4_FRAME)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_static_urls_handles_valid_dedup_and_errors() {
        let parsed = parse_static_worker_urls(
            " http://10.0.0.2:15432 , http://10.0.0.3:15432, http://10.0.0.2:15432 , ",
        )
        .unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].as_str(), "http://10.0.0.2:15432/");
        assert_eq!(parsed[1].as_str(), "http://10.0.0.3:15432/");

        assert!(parse_static_worker_urls("ftp://10.0.0.2:15432").is_err());
        assert!(parse_static_worker_urls("not a url").is_err());
        assert_eq!(parse_static_worker_urls("  , , ").unwrap().len(), 0);
    }

    #[test]
    fn remote_query_header_roundtrip() {
        let header = RemoteQueryHeader {
            query_id: 42,
            system_identifier: 7_123_456_789_012_345,
            db_oid: 16384,
            pg_search_version: "0.28.2".to_string(),
            coordinator_url: "http://127.0.0.1:54321/".to_string(),
            work_mem_bytes: 64 * 1024 * 1024,
            hash_mem_multiplier: 2.0,
            spill_to_disk: true,
        };
        let map = header.to_header_map().unwrap();
        assert!(!map.contains_key("x-datafusion-distributed-config-test"));
        let decoded = RemoteQueryHeader::from_header_map(&map).unwrap();
        assert_eq!(decoded, header);
    }

    #[test]
    fn shutdown_aware_tcp_stream_enables_nodelay_and_aborts_blocked_reads() {
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let shutdown = Arc::new(TcpShutdownSignal::default());

            let accept_sig = Arc::clone(&shutdown);
            let server = tokio::spawn(async move {
                let (raw, _) = listener.accept().await.unwrap();
                let mut wrapped = ShutdownAwareTcpStream::new(raw, accept_sig);
                assert!(wrapped.inner.as_ref().unwrap().nodelay().unwrap());
                let mut buf = [0u8; 16];
                wrapped.read(&mut buf).await
            });

            let client_raw = TcpStream::connect(addr).await.unwrap();
            let mut client = ShutdownAwareTcpStream::new(client_raw, Arc::clone(&shutdown));
            assert!(client.inner.as_ref().unwrap().nodelay().unwrap());

            // Give the server task time to park in `poll_read`.
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let start = std::time::Instant::now();
            shutdown.close();

            let server_res = tokio::time::timeout(std::time::Duration::from_millis(200), server)
                .await
                .expect("server read must wake immediately on shutdown")
                .unwrap();
            assert_eq!(
                server_res.unwrap_err().kind(),
                io::ErrorKind::ConnectionReset
            );
            let mut buf = [0u8; 16];
            let client_err = client.read(&mut buf).await.unwrap_err();
            assert_eq!(client_err.kind(), io::ErrorKind::ConnectionReset);
            assert!(start.elapsed() < std::time::Duration::from_millis(100));
        });
    }

    #[test]
    fn route_task_handler_avoids_double_loading_coordinator_when_t0_is_pinned() {
        use crate::query::SearchQueryInput;
        use crate::scan::execution_plan::{
            PgSearchScanPlan, RemotePlacement, RemoteScanVisibility,
        };
        use datafusion::arrow::datatypes::Schema;
        use datafusion_distributed::DistributedLeafExec;

        let coord = Url::parse("http://127.0.0.1:40000/").unwrap();
        let remotes: Vec<Url> = (0..4)
            .map(|i| Url::parse(&format!("http://127.0.0.1:{}/", 40001 + i)).unwrap())
            .collect();
        let handler = PgSearchRouteTaskHandler::new(
            coord.clone(),
            remotes.clone(),
            LeaderParticipation::Participating,
            HashSet::default(),
        );

        let mk_scan = |placement: RemotePlacement| -> Arc<dyn ExecutionPlan> {
            Arc::new(
                PgSearchScanPlan::new(
                    None,
                    Arc::new(Schema::empty()),
                    Arc::new(SearchQueryInput::All),
                    Vec::new(),
                    None,
                    0,
                    None,
                    1,
                    None,
                    None,
                )
                .with_remote_placement(placement),
            )
        };
        let remote_place = || RemotePlacement::RemoteEligible {
            segment_view: Vec::new(),
            visibility: RemoteScanVisibility::Skip,
        };

        // Case 1 (clean): all 5 variants remote-eligible -> t0..t3 on remotes 0..3, t4 on coord.
        let clean_variants: Vec<Arc<dyn ExecutionPlan>> =
            (0..5).map(|_| mk_scan(remote_place())).collect();
        let clean_stage: Arc<dyn ExecutionPlan> = Arc::new(
            DistributedLeafExec::try_new(mk_scan(RemotePlacement::Unset), clean_variants.clone())
                .unwrap(),
        );
        let clean_targets: Vec<Url> = (0..5)
            .map(|t| handler.select_primary_url(&clean_stage, &clean_variants[t], t, 5))
            .collect();
        assert_eq!(
            clean_targets,
            vec![
                remotes[0].clone(),
                remotes[1].clone(),
                remotes[2].clone(),
                remotes[3].clone(),
                coord.clone(),
            ]
        );

        // Case 2 (dirty/mutable t0): t0 pinned to coord, t1..t4 remote-eligible -> t0 on coord,
        // t1..t4 spread evenly across remotes 0..3 (no idle remote_0, no double-loaded coord!).
        let mut dirty_variants: Vec<Arc<dyn ExecutionPlan>> =
            vec![mk_scan(RemotePlacement::CoordinatorOnly)];
        dirty_variants.extend((1..5).map(|_| mk_scan(remote_place())));
        let dirty_stage: Arc<dyn ExecutionPlan> = Arc::new(
            DistributedLeafExec::try_new(mk_scan(RemotePlacement::Unset), dirty_variants.clone())
                .unwrap(),
        );
        let dirty_targets: Vec<Url> = (0..5)
            .map(|t| handler.select_primary_url(&dirty_stage, &dirty_variants[t], t, 5))
            .collect();
        assert_eq!(
            dirty_targets,
            vec![
                coord,
                remotes[0].clone(),
                remotes[1].clone(),
                remotes[2].clone(),
                remotes[3].clone(),
            ]
        );

        // Case 3 (co-partitioned sibling blocking): side A has RemoteEligible variants while
        // side B has all CoordinatorOnly variants -> every task in the stage requires coordinator.
        let blocked_variants: Vec<Arc<dyn ExecutionPlan>> = (0..5)
            .map(|_| mk_scan(RemotePlacement::CoordinatorOnly))
            .collect();
        let blocked_leaf: Arc<dyn ExecutionPlan> = Arc::new(
            DistributedLeafExec::try_new(mk_scan(RemotePlacement::Unset), blocked_variants)
                .unwrap(),
        );
        let co_stage: Arc<dyn ExecutionPlan> =
            datafusion::physical_plan::union::UnionExec::try_new(vec![clean_stage, blocked_leaf])
                .unwrap();
        for t in 0..5 {
            assert!(stage_task_index_requires_coordinator(
                &co_stage,
                Some(t),
                &HashSet::default()
            ));
        }
    }
}
