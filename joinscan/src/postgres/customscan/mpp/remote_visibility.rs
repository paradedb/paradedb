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
#![allow(unsafe_op_in_unsafe_fn)]

//! Coordinator-side `CoordinatorVisibilityService` gRPC server and remote worker-side
//! `RemoteVisibilityClient` implementing [`RemoteHeapVisibilityCallback`] for Mode B distributed
//! MVCC heap visibility checks and remote spill notifications.

use std::convert::Infallible;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use datafusion::common::{DataFusionError, Result};
use pgrx::pg_sys;
use tonic::Status;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::codegen::{Body, BoxFuture, StdError, http};
use url::Url;

use crate::api::HashMap;
#[cfg(not(test))]
use crate::postgres::customscan::mpp::interrupt::cancel_pending;
use crate::postgres::customscan::mpp::{MainThread, try_run_on_main_thread};
use crate::postgres::heap::{
    PageVisibilityBitmap, RemoteHeapVisibilityCallback, RemoteVisibilityCounters, VisibilityChecker,
};
use crate::postgres::rel::PgSearchRelation;

/// gRPC service name registered alongside `worker.WorkerService` on the coordinator's ephemeral
/// TCP server.
pub const SERVICE_NAME: &str = "paradedb.distributed.CoordinatorVisibilityService";
const PATH_CHECK_HEAP_PAGES_VISIBILITY: &str =
    "/paradedb.distributed.CoordinatorVisibilityService/CheckHeapPagesVisibility";
const PATH_REPORT_SPILL: &str = "/paradedb.distributed.CoordinatorVisibilityService/ReportSpill";
const RPC_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);

static NEXT_QUERY_ID: AtomicU64 = AtomicU64::new(1);

/// Monotonic per-coordinator query identifier used to fence visibility/spill RPCs to the exact
/// active query instance on the coordinator's ephemeral TCP port.
pub fn next_query_id() -> u64 {
    NEXT_QUERY_ID.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Hand-defined prost messages & minimal Tonic ProstCodec (zero extra crates)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message)]
pub struct CheckHeapPagesVisibilityRequest {
    #[prost(uint64, tag = "1")]
    pub query_id: u64,
    #[prost(uint32, tag = "2")]
    pub heap_oid: u32,
    #[prost(uint32, repeated, tag = "3")]
    pub blocknos: Vec<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HeapPageVisibility {
    #[prost(uint32, tag = "1")]
    pub max_offset: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub visible_bits: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CheckHeapPagesVisibilityResponse {
    #[prost(message, repeated, tag = "1")]
    pub pages: Vec<HeapPageVisibility>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ReportSpillRequest {
    #[prost(uint64, tag = "1")]
    pub query_id: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ReportSpillResponse {}

#[derive(Debug)]
struct ProstCodec<T, U>(PhantomData<(T, U)>);

impl<T, U> Default for ProstCodec<T, U> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<T, U> Clone for ProstCodec<T, U> {
    fn clone(&self) -> Self {
        Self(PhantomData)
    }
}

struct ProstEncoder<T>(PhantomData<T>);
struct ProstDecoder<U>(PhantomData<U>);

impl<T: prost::Message> Encoder for ProstEncoder<T> {
    type Item = T;
    type Error = Status;

    fn encode(
        &mut self,
        item: Self::Item,
        dst: &mut EncodeBuf<'_>,
    ) -> std::result::Result<(), Status> {
        item.encode(dst)
            .map_err(|e| Status::internal(format!("prost encode error: {e}")))
    }
}

impl<U: prost::Message + Default> Decoder for ProstDecoder<U> {
    type Item = U;
    type Error = Status;

    fn decode(
        &mut self,
        src: &mut DecodeBuf<'_>,
    ) -> std::result::Result<Option<Self::Item>, Status> {
        U::decode(src)
            .map(Some)
            .map_err(|e| Status::internal(format!("prost decode error: {e}")))
    }
}

impl<T, U> Codec for ProstCodec<T, U>
where
    T: prost::Message + Send + 'static,
    U: prost::Message + Default + Send + 'static,
{
    type Encode = T;
    type Decode = U;
    type Encoder = ProstEncoder<T>;
    type Decoder = ProstDecoder<U>;

    fn encoder(&mut self) -> Self::Encoder {
        ProstEncoder(PhantomData)
    }

    fn decoder(&mut self) -> Self::Decoder {
        ProstDecoder(PhantomData)
    }
}

// ---------------------------------------------------------------------------
// Coordinator-side visibility & spill server
// ---------------------------------------------------------------------------

type SharedChecker = Arc<parking_lot::Mutex<MainThread<VisibilityChecker>>>;
type PageCacheKey = (u32, u32);
type InFlightMap = HashMap<PageCacheKey, tokio::sync::watch::Receiver<bool>>;

#[cfg(test)]
type TestVisibilityHandler = Arc<dyn Fn(u32, &[u32]) -> Vec<PageVisibilityBitmap> + Send + Sync>;

struct InFlightCleanup<'a> {
    in_flight: &'a parking_lot::Mutex<InFlightMap>,
    heap_oid: u32,
    blocks: Vec<u32>,
    senders: Vec<tokio::sync::watch::Sender<bool>>,
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this guard only clears pure
// Rust singleflight entries and wakes Tokio watch channels without calling into Postgres FFI.
impl Drop for InFlightCleanup<'_> {
    fn drop(&mut self) {
        if !self.blocks.is_empty() {
            let mut map = self.in_flight.lock();
            for &blk in &self.blocks {
                map.remove(&(self.heap_oid, blk));
            }
        }
        for tx in self.senders.drain(..) {
            let _ = tx.send(true);
        }
    }
}

/// Per-query coordinator state shared between `RemoteMppLeaderState` (which closes it on teardown
/// or abort) and [`CoordinatorVisibilityServer`] (mounted on the coordinator's ephemeral TCP
/// server).
///
/// Lock order invariant: whenever both locks are acquired, `in_flight` MUST be locked before
/// `page_cache`. Fast-path reads acquire `page_cache` alone.
pub struct CoordinatorVisibilityState {
    query_id: u64,
    closed: AtomicBool,
    spilled: Arc<AtomicBool>,
    checkers: parking_lot::Mutex<HashMap<u32, SharedChecker>>,
    /// Query-scoped per-page MVCC visibility cache served directly off Tokio threads.
    page_cache: parking_lot::RwLock<HashMap<PageCacheKey, PageVisibilityBitmap>>,
    /// Singleflight coordination so each dirty heap block is pinned at most once per query even
    /// when multiple remote workers request it concurrently.
    in_flight: parking_lot::Mutex<InFlightMap>,
    /// Test-only hook bypassing Postgres heap access for pure-Rust loopback RPC tests.
    #[cfg(test)]
    test_handler: Option<TestVisibilityHandler>,
}

impl CoordinatorVisibilityState {
    /// Open read-only `VisibilityChecker`s on the coordinator's active snapshot for each distinct
    /// `heap_oid` that may receive remote Mode B visibility RPCs during this query.
    pub fn new(query_id: u64, heap_oids: &[u32], spilled: Arc<AtomicBool>) -> Result<Self> {
        let checkers = if heap_oids.is_empty() {
            HashMap::default()
        } else {
            try_run_on_main_thread(|_| -> Result<HashMap<u32, SharedChecker>> {
                let snapshot = unsafe { pg_sys::GetActiveSnapshot() };
                if snapshot.is_null() {
                    return Err(DataFusionError::Execution(
                        "CoordinatorVisibilityService requires an active Postgres snapshot".into(),
                    ));
                }
                let mut map = HashMap::default();
                for &heap_oid in heap_oids {
                    if heap_oid == 0 || map.contains_key(&heap_oid) {
                        continue;
                    }
                    let heap_rel = PgSearchRelation::open(pg_sys::Oid::from(heap_oid));
                    let checker = VisibilityChecker::for_scan(&heap_rel, snapshot, true);
                    map.insert(
                        heap_oid,
                        Arc::new(parking_lot::Mutex::new(MainThread::new(checker))),
                    );
                }
                Ok(map)
            })?
        };
        Ok(Self {
            query_id,
            closed: AtomicBool::new(false),
            spilled,
            checkers: parking_lot::Mutex::new(checkers),
            page_cache: parking_lot::RwLock::new(HashMap::default()),
            in_flight: parking_lot::Mutex::new(HashMap::default()),
            #[cfg(test)]
            test_handler: None,
        })
    }

    pub fn query_id(&self) -> u64 {
        self.query_id
    }

    /// Reject subsequent RPCs and drop all coordinator `VisibilityChecker` handles so they drain
    /// before `EndCustomScan` / transaction cleanup.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let old = std::mem::take(&mut *self.checkers.lock());
        drop(old);
        self.page_cache.write().clear();
    }

    fn build_pages_from_cache(
        &self,
        heap_oid: u32,
        blocknos: &[u32],
    ) -> Option<Vec<HeapPageVisibility>> {
        let cache = self.page_cache.read();
        let mut pages = Vec::with_capacity(blocknos.len());
        for &blk in blocknos {
            let entry = cache.get(&(heap_oid, blk))?;
            pages.push(HeapPageVisibility {
                max_offset: u32::from(entry.max_offset),
                visible_bits: entry.visible_bits.to_vec(),
            });
        }
        Some(pages)
    }

    fn fetch_pages_on_main_thread(
        &self,
        heap_oid: u32,
        blocknos: &[u32],
    ) -> std::result::Result<Vec<PageVisibilityBitmap>, Status> {
        #[cfg(test)]
        if let Some(handler) = &self.test_handler {
            return Ok(handler(heap_oid, blocknos));
        }
        let checker_arc = self
            .checkers
            .lock()
            .get(&heap_oid)
            .cloned()
            .ok_or_else(|| {
                Status::not_found(format!(
                    "coordinator visibility checker not registered for heap oid {heap_oid}"
                ))
            })?;
        let closed = &self.closed;
        try_run_on_main_thread(|token| -> Result<Vec<PageVisibilityBitmap>> {
            if closed.load(Ordering::Acquire) {
                return Err(DataFusionError::Execution(
                    "query finished or cancelled".into(),
                ));
            }
            let mut guard = checker_arc.lock();
            Ok(guard.get_mut(token).check_heap_pages_visibility(blocknos))
        })
        .map_err(|e| Status::cancelled(e.to_string()))
    }

    async fn handle_check_pages(
        &self,
        req: CheckHeapPagesVisibilityRequest,
    ) -> std::result::Result<CheckHeapPagesVisibilityResponse, Status> {
        if self.closed.load(Ordering::Acquire) || req.query_id != self.query_id {
            return Err(Status::cancelled("query finished or cancelled"));
        }
        if req.blocknos.is_empty() {
            return Ok(CheckHeapPagesVisibilityResponse { pages: Vec::new() });
        }

        // Fast path: every requested dirty page is already cached in RAM -> zero main-thread hop.
        if let Some(pages) = self.build_pages_from_cache(req.heap_oid, &req.blocknos) {
            return Ok(CheckHeapPagesVisibilityResponse { pages });
        }

        // Slow path: singleflight missing blocks so each unique dirty heap page is pinned at most
        // once across all concurrent remote workers.
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(Status::cancelled("query finished or cancelled"));
            }

            let mut to_fetch: Vec<u32> = Vec::new();
            let mut senders: Vec<tokio::sync::watch::Sender<bool>> = Vec::new();
            let mut to_wait: Vec<tokio::sync::watch::Receiver<bool>> = Vec::new();

            {
                let mut in_flight = self.in_flight.lock();
                let cache = self.page_cache.read();
                let mut seen = crate::api::HashSet::default();
                for &blk in &req.blocknos {
                    if !seen.insert(blk) || cache.contains_key(&(req.heap_oid, blk)) {
                        continue;
                    }
                    if let Some(rx) = in_flight.get(&(req.heap_oid, blk)) {
                        to_wait.push(rx.clone());
                    } else {
                        let (tx, rx) = tokio::sync::watch::channel(false);
                        in_flight.insert((req.heap_oid, blk), rx);
                        to_fetch.push(blk);
                        senders.push(tx);
                    }
                }
            }

            if !to_fetch.is_empty() {
                let mut cleanup = InFlightCleanup {
                    in_flight: &self.in_flight,
                    heap_oid: req.heap_oid,
                    blocks: to_fetch.clone(),
                    senders,
                };
                let fetched = self.fetch_pages_on_main_thread(req.heap_oid, &to_fetch)?;
                {
                    let mut in_flight = self.in_flight.lock();
                    {
                        let mut cache = self.page_cache.write();
                        for (&blk, bitmap) in to_fetch.iter().zip(fetched) {
                            cache.insert((req.heap_oid, blk), bitmap);
                        }
                    }
                    for &blk in &to_fetch {
                        in_flight.remove(&(req.heap_oid, blk));
                    }
                }
                cleanup.blocks.clear();
                // Dropping `cleanup` sends `true` on all watch channels to wake any waiters.
                drop(cleanup);
            }

            for mut rx in to_wait {
                let _ = rx.wait_for(|&done| done).await;
            }

            if self.closed.load(Ordering::Acquire) {
                return Err(Status::cancelled("query finished or cancelled"));
            }
            if let Some(pages) = self.build_pages_from_cache(req.heap_oid, &req.blocknos) {
                return Ok(CheckHeapPagesVisibilityResponse { pages });
            }
        }
    }

    fn handle_report_spill(
        &self,
        req: ReportSpillRequest,
    ) -> std::result::Result<ReportSpillResponse, Status> {
        if !self.closed.load(Ordering::Acquire) && req.query_id == self.query_id {
            self.spilled.store(true, Ordering::Relaxed);
        }
        Ok(ReportSpillResponse {})
    }
}

/// Manual Tonic gRPC service serving `CoordinatorVisibilityService` unary RPCs without generated
/// boilerplate or `tonic-prost`.
#[derive(Clone)]
pub struct CoordinatorVisibilityServer {
    state: Arc<CoordinatorVisibilityState>,
}

impl CoordinatorVisibilityServer {
    pub fn new(state: Arc<CoordinatorVisibilityState>) -> Self {
        Self { state }
    }
}

impl tonic::server::NamedService for CoordinatorVisibilityServer {
    const NAME: &'static str = SERVICE_NAME;
}

impl<B> tower::Service<http::Request<B>> for CoordinatorVisibilityServer
where
    B: Body + Send + 'static,
    B::Error: Into<StdError> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<std::result::Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let state = Arc::clone(&self.state);
        match req.uri().path() {
            PATH_CHECK_HEAP_PAGES_VISIBILITY => {
                struct CheckSvc(Arc<CoordinatorVisibilityState>);
                impl tonic::server::UnaryService<CheckHeapPagesVisibilityRequest> for CheckSvc {
                    type Response = CheckHeapPagesVisibilityResponse;
                    type Future = BoxFuture<tonic::Response<Self::Response>, Status>;

                    fn call(
                        &mut self,
                        request: tonic::Request<CheckHeapPagesVisibilityRequest>,
                    ) -> Self::Future {
                        let state = Arc::clone(&self.0);
                        Box::pin(async move {
                            let resp = state.handle_check_pages(request.into_inner()).await?;
                            Ok(tonic::Response::new(resp))
                        })
                    }
                }
                Box::pin(async move {
                    let mut grpc = tonic::server::Grpc::new(ProstCodec::<
                        CheckHeapPagesVisibilityResponse,
                        CheckHeapPagesVisibilityRequest,
                    >::default());
                    Ok(grpc.unary(CheckSvc(state), req).await)
                })
            }
            PATH_REPORT_SPILL => {
                struct SpillSvc(Arc<CoordinatorVisibilityState>);
                impl tonic::server::UnaryService<ReportSpillRequest> for SpillSvc {
                    type Response = ReportSpillResponse;
                    type Future = BoxFuture<tonic::Response<Self::Response>, Status>;

                    fn call(
                        &mut self,
                        request: tonic::Request<ReportSpillRequest>,
                    ) -> Self::Future {
                        let state = Arc::clone(&self.0);
                        Box::pin(async move {
                            let resp = state.handle_report_spill(request.into_inner())?;
                            Ok(tonic::Response::new(resp))
                        })
                    }
                }
                Box::pin(async move {
                    let mut grpc = tonic::server::Grpc::new(ProstCodec::<
                        ReportSpillResponse,
                        ReportSpillRequest,
                    >::default());
                    Ok(grpc.unary(SpillSvc(state), req).await)
                })
            }
            _ => Box::pin(async move {
                let mut response = http::Response::new(tonic::body::Body::default());
                let headers = response.headers_mut();
                headers.insert(
                    Status::GRPC_STATUS,
                    (tonic::Code::Unimplemented as i32).into(),
                );
                headers.insert(
                    http::header::CONTENT_TYPE,
                    tonic::metadata::GRPC_CONTENT_TYPE,
                );
                Ok(response)
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Remote worker-side visibility & spill RPC client
// ---------------------------------------------------------------------------

/// Task-scoped HTTP/2 client on a remote worker that resolves dirty-block heap visibility against
/// the coordinator's [`CoordinatorVisibilityServer`] at page granularity and notifies the
/// coordinator on remote spill.
#[derive(Debug)]
pub struct RemoteVisibilityClient {
    query_id: u64,
    coordinator_url: Url,
    rt_handle: tokio::runtime::Handle,
    channel: Arc<tokio::sync::OnceCell<tonic::transport::Channel>>,
    shared_page_cache: Arc<parking_lot::RwLock<HashMap<PageCacheKey, PageVisibilityBitmap>>>,
    rpc_calls: Arc<AtomicUsize>,
    rpc_blocks: Arc<AtomicUsize>,
    cache_hits: Arc<AtomicUsize>,
    spill_reported: Arc<AtomicBool>,
}

impl RemoteVisibilityClient {
    pub fn new(query_id: u64, coordinator_url: Url, rt_handle: tokio::runtime::Handle) -> Self {
        Self {
            query_id,
            coordinator_url,
            rt_handle,
            channel: Arc::new(tokio::sync::OnceCell::new()),
            shared_page_cache: Arc::new(parking_lot::RwLock::new(HashMap::default())),
            rpc_calls: Arc::new(AtomicUsize::new(0)),
            rpc_blocks: Arc::new(AtomicUsize::new(0)),
            cache_hits: Arc::new(AtomicUsize::new(0)),
            spill_reported: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn counters(&self) -> RemoteVisibilityCounters {
        RemoteVisibilityCounters {
            rpc_calls: self.rpc_calls.load(Ordering::Relaxed),
            rpc_blocks: self.rpc_blocks.load(Ordering::Relaxed),
            rpc_ctids: 0,
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
        }
    }

    async fn connect_channel(
        channel_cell: &tokio::sync::OnceCell<tonic::transport::Channel>,
        coordinator_url: &Url,
    ) -> std::result::Result<tonic::transport::Channel, String> {
        let ch = channel_cell
            .get_or_try_init(|| async {
                let endpoint = tonic::transport::Endpoint::from_shared(coordinator_url.to_string())
                    .map_err(|e| format!("invalid coordinator visibility URL: {e}"))?
                    .connect_timeout(Duration::from_secs(5))
                    .initial_stream_window_size(
                        crate::postgres::customscan::mpp::worker::HTTP2_STREAM_WINDOW_SIZE,
                    )
                    .tcp_nodelay(true);
                endpoint.connect().await.map_err(|e| {
                    format!("failed to connect to coordinator visibility service: {e}")
                })
            })
            .await?;
        Ok(ch.clone())
    }

    /// Notify the coordinator once per task that a remote worker spilled to disk so `warn_if_spilled`
    /// fires even when `EXPLAIN ANALYZE` (`collect_metrics`) is disabled.
    pub fn notify_spill_async(&self) {
        if self.spill_reported.swap(true, Ordering::AcqRel) {
            return;
        }
        let channel_cell = Arc::clone(&self.channel);
        let coordinator_url = self.coordinator_url.clone();
        let query_id = self.query_id;
        self.rt_handle.spawn(async move {
            let Ok(channel) = Self::connect_channel(&channel_cell, &coordinator_url).await else {
                return;
            };
            let mut grpc = tonic::client::Grpc::new(channel);
            if grpc.ready().await.is_err() {
                return;
            }
            let path = http::uri::PathAndQuery::from_static(PATH_REPORT_SPILL);
            let _ = grpc
                .unary(
                    tonic::Request::new(ReportSpillRequest { query_id }),
                    path,
                    ProstCodec::<ReportSpillRequest, ReportSpillResponse>::default(),
                )
                .await;
        });
    }
}

fn is_worker_cancelled() -> bool {
    #[cfg(test)]
    {
        false
    }
    #[cfg(not(test))]
    {
        cancel_pending() || unsafe { pg_sys::ProcDiePending != 0 }
    }
}

impl RemoteHeapVisibilityCallback for RemoteVisibilityClient {
    fn check_heap_pages_visibility(
        &self,
        heap_relid: u32,
        blocknos: &[u32],
    ) -> std::result::Result<Vec<PageVisibilityBitmap>, String> {
        if blocknos.is_empty() {
            return Ok(Vec::new());
        }
        if is_worker_cancelled() {
            return Err("remote visibility RPC cancelled".into());
        }

        let mut out = vec![PageVisibilityBitmap::default(); blocknos.len()];
        let mut misses: Vec<(usize, u32)> = Vec::new();
        let mut unique_blocks: Vec<u32> = Vec::new();
        let mut seen = crate::api::HashSet::default();
        let mut local_hits = 0usize;

        {
            let cache = self.shared_page_cache.read();
            for (i, &blk) in blocknos.iter().enumerate() {
                if let Some(page) = cache.get(&(heap_relid, blk)) {
                    out[i] = page.clone();
                    local_hits += 1;
                } else {
                    misses.push((i, blk));
                    if seen.insert(blk) {
                        unique_blocks.push(blk);
                    }
                }
            }
        }
        if local_hits > 0 {
            self.cache_hits.fetch_add(local_hits, Ordering::Relaxed);
        }
        if unique_blocks.is_empty() {
            return Ok(out);
        }

        let rpc_block_count = unique_blocks.len();
        let req = CheckHeapPagesVisibilityRequest {
            query_id: self.query_id,
            heap_oid: heap_relid,
            blocknos: unique_blocks.clone(),
        };
        let channel_cell = Arc::clone(&self.channel);
        let coordinator_url = self.coordinator_url.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel::<
            std::result::Result<Vec<HeapPageVisibility>, String>,
        >(1);

        let rpc_handle = self.rt_handle.spawn(async move {
            let res: std::result::Result<Vec<HeapPageVisibility>, String> = async {
                let channel = Self::connect_channel(&channel_cell, &coordinator_url).await?;
                let mut grpc = tonic::client::Grpc::new(channel);
                grpc.ready()
                    .await
                    .map_err(|e| format!("coordinator visibility service not ready: {e}"))?;
                let path = http::uri::PathAndQuery::from_static(PATH_CHECK_HEAP_PAGES_VISIBILITY);
                let response = grpc
                    .unary(
                        tonic::Request::new(req),
                        path,
                        ProstCodec::<
                            CheckHeapPagesVisibilityRequest,
                            CheckHeapPagesVisibilityResponse,
                        >::default(),
                    )
                    .await
                    .map_err(|status| {
                        format!(
                            "coordinator visibility RPC failed ({}): {}",
                            status.code(),
                            status.message()
                        )
                    })?;
                Ok(response.into_inner().pages)
            }
            .await;
            let _ = tx.send(res);
        });

        let wire_pages = loop {
            match rx.recv_timeout(RPC_CANCEL_POLL_INTERVAL) {
                Ok(res) => break res?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if is_worker_cancelled() {
                        rpc_handle.abort();
                        return Err("remote visibility RPC cancelled".into());
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("remote visibility RPC task aborted".into());
                }
            }
        };

        if wire_pages.len() != unique_blocks.len() {
            return Err(format!(
                "coordinator visibility RPC returned {} pages for {} blocks",
                wire_pages.len(),
                unique_blocks.len()
            ));
        }

        let mut decoded = Vec::with_capacity(wire_pages.len());
        for wire in wire_pages {
            let max_offset = u16::try_from(wire.max_offset).map_err(|_| {
                format!(
                    "coordinator visibility RPC max_offset {} out of u16 range",
                    wire.max_offset
                )
            })?;
            decoded.push(PageVisibilityBitmap::from_bits(
                max_offset,
                wire.visible_bits,
            )?);
        }

        self.rpc_calls.fetch_add(1, Ordering::Relaxed);
        self.rpc_blocks
            .fetch_add(rpc_block_count, Ordering::Relaxed);

        {
            let mut cache = self.shared_page_cache.write();
            for (&blk, page) in unique_blocks.iter().zip(decoded) {
                cache.insert((heap_relid, blk), page);
            }
        }
        let cache = self.shared_page_cache.read();
        for (idx, blk) in misses {
            if let Some(page) = cache.get(&(heap_relid, blk)) {
                out[idx] = page.clone();
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::heap::pack_visibility_bitmap;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;

    #[test]
    fn coordinator_visibility_rpc_roundtrip_caching_singleflight_spill_and_close() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();

        let spilled = Arc::new(AtomicBool::new(false));
        let query_id = next_query_id();
        let backend_page_reads = Arc::new(AtomicUsize::new(0));
        let backend_page_reads_for_cb = Arc::clone(&backend_page_reads);
        let state = Arc::new(CoordinatorVisibilityState {
            query_id,
            closed: AtomicBool::new(false),
            spilled: Arc::clone(&spilled),
            checkers: parking_lot::Mutex::new(HashMap::default()),
            page_cache: parking_lot::RwLock::new(HashMap::default()),
            in_flight: parking_lot::Mutex::new(HashMap::default()),
            test_handler: Some(Arc::new(move |heap_oid, blocknos| {
                backend_page_reads_for_cb.fetch_add(blocknos.len(), Ordering::Relaxed);
                blocknos
                    .iter()
                    .map(|&blk| {
                        let bits: Vec<bool> = (1..=8u16)
                            .map(|off| ((blk + heap_oid + u32::from(off)) & 1) == 1)
                            .collect();
                        PageVisibilityBitmap::from_bits(8, pack_visibility_bitmap(&bits)).unwrap()
                    })
                    .collect()
            })),
        });

        let (url, shutdown_tx, server_handle) = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let incoming = TcpListenerStream::new(listener);
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let svc = CoordinatorVisibilityServer::new(Arc::clone(&state));
            let handle = tokio::spawn(async move {
                let _ = tonic::transport::Server::builder()
                    .add_service(svc)
                    .serve_with_incoming_shutdown(incoming, async move {
                        let _ = rx.await;
                    })
                    .await;
            });
            (Url::parse(&format!("http://{addr}")).unwrap(), tx, handle)
        });

        let client1 = RemoteVisibilityClient::new(query_id, url.clone(), rt.handle().clone());
        let client2 = RemoteVisibilityClient::new(query_id, url.clone(), rt.handle().clone());

        // 1. Page-level visibility RPC roundtrip with deduplication.
        let blocks = vec![10, 11, 12, 11, 13];
        let pages = client1.check_heap_pages_visibility(1, &blocks).unwrap();
        assert_eq!(pages.len(), 5);
        // For heap_oid=1, blk=10, off=2 -> (10+1+2)=13 (odd -> true); off=1 -> 12 (even -> false).
        assert!(!pages[0].is_offset_visible(1));
        assert!(pages[0].is_offset_visible(2));
        assert_eq!(pages[1], pages[3]);
        assert_eq!(client1.counters().rpc_calls, 1);
        assert_eq!(client1.counters().rpc_blocks, 4);
        assert_eq!(backend_page_reads.load(Ordering::Relaxed), 4);

        // 2. Second identical call on client1 hits client page cache (0 new RPCs).
        let pages2 = client1.check_heap_pages_visibility(1, &[10, 12]).unwrap();
        assert_eq!(pages2[0], pages[0]);
        assert_eq!(pages2[1], pages[2]);
        assert_eq!(client1.counters().rpc_calls, 1);
        assert_eq!(client1.counters().cache_hits, 2);

        // 3. Separate worker (client2) requesting the same blocks hits the coordinator's RAM page
        // cache with 0 additional backend heap page reads!
        let pages_c2 = client2
            .check_heap_pages_visibility(1, &[10, 11, 12, 13])
            .unwrap();
        assert_eq!(pages_c2[0], pages[0]);
        assert_eq!(pages_c2[3], pages[4]);
        assert_eq!(backend_page_reads.load(Ordering::Relaxed), 4);

        // 3b. Concurrent cold-block requests from multiple workers singleflight on the coordinator
        // so each dirty heap block is pinned at most once.
        let cold_blocks: Vec<u32> = (50..66).collect();
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let c = RemoteVisibilityClient::new(query_id, url.clone(), rt.handle().clone());
                let blks = cold_blocks.clone();
                std::thread::spawn(move || c.check_heap_pages_visibility(1, &blks).unwrap())
            })
            .collect();
        let mut results = Vec::new();
        for h in handles {
            results.push(h.join().unwrap());
        }
        for r in &results[1..] {
            assert_eq!(r, &results[0]);
        }
        assert_eq!(
            backend_page_reads.load(Ordering::Relaxed),
            4 + cold_blocks.len()
        );

        // 4. ReportSpill sets the coordinator's spilled flag.
        client1.notify_spill_async();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !spilled.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(spilled.load(Ordering::Relaxed));

        // 5. Query ID mismatch is rejected.
        let wrong_client = RemoteVisibilityClient::new(query_id + 999, url, rt.handle().clone());
        let err = wrong_client
            .check_heap_pages_visibility(1, &[100])
            .unwrap_err();
        assert!(err.contains("cancelled"), "unexpected error: {err}");

        // 6. After close(), even the matching client receives cancellation.
        state.close();
        let err2 = client1.check_heap_pages_visibility(1, &[200]).unwrap_err();
        assert!(err2.contains("cancelled"), "unexpected error: {err2}");

        let _ = shutdown_tx.send(());
        let _ = rt.block_on(server_handle);
    }
}
