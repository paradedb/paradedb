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
    RemoteHeapVisibilityCallback, RemoteVisibilityCounters, VisibilityChecker,
    unpack_visibility_bitmap,
};
use crate::postgres::rel::PgSearchRelation;

/// gRPC service name registered alongside `worker.WorkerService` on the coordinator's ephemeral
/// TCP server.
pub const SERVICE_NAME: &str = "paradedb.distributed.CoordinatorVisibilityService";
const PATH_CHECK_HEAP_VISIBILITY: &str =
    "/paradedb.distributed.CoordinatorVisibilityService/CheckHeapVisibility";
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
pub struct CheckHeapVisibilityRequest {
    #[prost(uint64, tag = "1")]
    pub query_id: u64,
    #[prost(uint32, tag = "2")]
    pub heap_oid: u32,
    #[prost(uint64, repeated, tag = "3")]
    pub ctids: Vec<u64>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CheckHeapVisibilityResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub visible_bitmap: Vec<u8>,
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

#[cfg(test)]
type TestVisibilityHandler = Arc<dyn Fn(u32, &[u64]) -> Vec<u8> + Send + Sync>;

/// Per-query coordinator state shared between `RemoteMppLeaderState` (which closes it on teardown
/// or abort) and [`CoordinatorVisibilityServer`] (mounted on the coordinator's ephemeral TCP
/// server).
pub struct CoordinatorVisibilityState {
    query_id: u64,
    closed: AtomicBool,
    spilled: Arc<AtomicBool>,
    checkers: parking_lot::Mutex<HashMap<u32, SharedChecker>>,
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
    }

    fn handle_check_visibility(
        &self,
        req: CheckHeapVisibilityRequest,
    ) -> std::result::Result<CheckHeapVisibilityResponse, Status> {
        if self.closed.load(Ordering::Acquire) || req.query_id != self.query_id {
            return Err(Status::cancelled("query finished or cancelled"));
        }
        if req.ctids.is_empty() {
            return Ok(CheckHeapVisibilityResponse {
                visible_bitmap: Vec::new(),
            });
        }
        #[cfg(test)]
        if let Some(handler) = &self.test_handler {
            return Ok(CheckHeapVisibilityResponse {
                visible_bitmap: handler(req.heap_oid, &req.ctids),
            });
        }
        let checker_arc = self
            .checkers
            .lock()
            .get(&req.heap_oid)
            .cloned()
            .ok_or_else(|| {
                Status::not_found(format!(
                    "coordinator visibility checker not registered for heap oid {}",
                    req.heap_oid
                ))
            })?;
        let ctids = req.ctids;
        let closed = &self.closed;
        let visible_bitmap = try_run_on_main_thread(|token| -> Result<Vec<u8>> {
            if closed.load(Ordering::Acquire) {
                return Err(DataFusionError::Execution(
                    "query finished or cancelled".into(),
                ));
            }
            let mut guard = checker_arc.lock();
            Ok(guard.get_mut(token).check_ctids_visibility_bitmap(&ctids))
        })
        .map_err(|e| Status::cancelled(e.to_string()))?;

        Ok(CheckHeapVisibilityResponse { visible_bitmap })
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
            PATH_CHECK_HEAP_VISIBILITY => {
                struct CheckSvc(Arc<CoordinatorVisibilityState>);
                impl tonic::server::UnaryService<CheckHeapVisibilityRequest> for CheckSvc {
                    type Response = CheckHeapVisibilityResponse;
                    type Future = BoxFuture<tonic::Response<Self::Response>, Status>;

                    fn call(
                        &mut self,
                        request: tonic::Request<CheckHeapVisibilityRequest>,
                    ) -> Self::Future {
                        let state = Arc::clone(&self.0);
                        Box::pin(async move {
                            let resp = state.handle_check_visibility(request.into_inner())?;
                            Ok(tonic::Response::new(resp))
                        })
                    }
                }
                Box::pin(async move {
                    let mut grpc = tonic::server::Grpc::new(ProstCodec::<
                        CheckHeapVisibilityResponse,
                        CheckHeapVisibilityRequest,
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
/// the coordinator's [`CoordinatorVisibilityServer`] and notifies the coordinator on remote spill.
#[derive(Debug)]
pub struct RemoteVisibilityClient {
    query_id: u64,
    coordinator_url: Url,
    rt_handle: tokio::runtime::Handle,
    channel: Arc<tokio::sync::OnceCell<tonic::transport::Channel>>,
    shared_cache: Arc<parking_lot::Mutex<HashMap<(u32, u64), bool>>>,
    rpc_calls: Arc<AtomicUsize>,
    rpc_ctids: Arc<AtomicUsize>,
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
            shared_cache: Arc::new(parking_lot::Mutex::new(HashMap::default())),
            rpc_calls: Arc::new(AtomicUsize::new(0)),
            rpc_ctids: Arc::new(AtomicUsize::new(0)),
            cache_hits: Arc::new(AtomicUsize::new(0)),
            spill_reported: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn counters(&self) -> RemoteVisibilityCounters {
        RemoteVisibilityCounters {
            rpc_calls: self.rpc_calls.load(Ordering::Relaxed),
            rpc_ctids: self.rpc_ctids.load(Ordering::Relaxed),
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
    fn check_heap_visibility(
        &self,
        heap_relid: u32,
        ctids: &[u64],
    ) -> std::result::Result<Vec<bool>, String> {
        if ctids.is_empty() {
            return Ok(Vec::new());
        }
        if is_worker_cancelled() {
            return Err("remote visibility RPC cancelled".into());
        }

        let mut out = vec![false; ctids.len()];
        let mut misses: Vec<(usize, u64)> = Vec::new();
        let mut unique_ctids: Vec<u64> = Vec::new();
        let mut seen = crate::api::HashSet::default();
        let mut local_hits = 0usize;

        {
            let cache = self.shared_cache.lock();
            for (i, &ctid) in ctids.iter().enumerate() {
                if let Some(&vis) = cache.get(&(heap_relid, ctid)) {
                    out[i] = vis;
                    local_hits += 1;
                } else {
                    misses.push((i, ctid));
                    if seen.insert(ctid) {
                        unique_ctids.push(ctid);
                    }
                }
            }
        }
        if local_hits > 0 {
            self.cache_hits.fetch_add(local_hits, Ordering::Relaxed);
        }
        if unique_ctids.is_empty() {
            return Ok(out);
        }

        let rpc_ctid_count = unique_ctids.len();
        let req = CheckHeapVisibilityRequest {
            query_id: self.query_id,
            heap_oid: heap_relid,
            ctids: unique_ctids.clone(),
        };
        let channel_cell = Arc::clone(&self.channel);
        let coordinator_url = self.coordinator_url.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel::<std::result::Result<Vec<u8>, String>>(1);

        let rpc_handle = self.rt_handle.spawn(async move {
            let res: std::result::Result<Vec<u8>, String> = async {
                let channel = Self::connect_channel(&channel_cell, &coordinator_url).await?;
                let mut grpc = tonic::client::Grpc::new(channel);
                grpc.ready()
                    .await
                    .map_err(|e| format!("coordinator visibility service not ready: {e}"))?;
                let path = http::uri::PathAndQuery::from_static(PATH_CHECK_HEAP_VISIBILITY);
                let response =
                            grpc
                                .unary(
                                    tonic::Request::new(req),
                                    path,
                                    ProstCodec::<
                                        CheckHeapVisibilityRequest,
                                        CheckHeapVisibilityResponse,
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
                Ok(response.into_inner().visible_bitmap)
            }
            .await;
            let _ = tx.send(res);
        });

        let bitmap = loop {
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

        let flags = unpack_visibility_bitmap(&bitmap, unique_ctids.len())?;
        self.rpc_calls.fetch_add(1, Ordering::Relaxed);
        self.rpc_ctids.fetch_add(rpc_ctid_count, Ordering::Relaxed);

        let mut cache = self.shared_cache.lock();
        for (&ctid, &vis) in unique_ctids.iter().zip(&flags) {
            cache.insert((heap_relid, ctid), vis);
        }
        for (idx, ctid) in misses {
            out[idx] = cache.get(&(heap_relid, ctid)).copied().unwrap_or(false);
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
    fn coordinator_visibility_rpc_roundtrip_caching_spill_and_close() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let spilled = Arc::new(AtomicBool::new(false));
        let query_id = next_query_id();
        let state = Arc::new(CoordinatorVisibilityState {
            query_id,
            closed: AtomicBool::new(false),
            spilled: Arc::clone(&spilled),
            checkers: parking_lot::Mutex::new(HashMap::default()),
            test_handler: Some(Arc::new(|heap_oid, ctids| {
                let bits: Vec<bool> = ctids
                    .iter()
                    .map(|&c| ((c + u64::from(heap_oid)) & 1) == 1)
                    .collect();
                pack_visibility_bitmap(&bits)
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

        let client = RemoteVisibilityClient::new(query_id, url.clone(), rt.handle().clone());

        // 1. Visibility RPC roundtrip with deduplication and bitset packing.
        let ctids = vec![10, 11, 12, 13, 11, 14];
        let res = client.check_heap_visibility(1, &ctids).unwrap();
        assert_eq!(res, vec![true, false, true, false, false, true]);
        assert_eq!(client.counters().rpc_calls, 1);
        assert_eq!(client.counters().rpc_ctids, 5);

        // 2. Second identical call hits the client cache (0 new RPCs).
        let res2 = client.check_heap_visibility(1, &[10, 11, 13]).unwrap();
        assert_eq!(res2, vec![true, false, false]);
        assert_eq!(client.counters().rpc_calls, 1);
        assert_eq!(client.counters().cache_hits, 3);

        // 3. ReportSpill sets the coordinator's spilled flag.
        client.notify_spill_async();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !spilled.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(spilled.load(Ordering::Relaxed));

        // 4. Query ID mismatch is rejected.
        let wrong_client = RemoteVisibilityClient::new(query_id + 999, url, rt.handle().clone());
        let err = wrong_client.check_heap_visibility(1, &[100]).unwrap_err();
        assert!(err.contains("cancelled"), "unexpected error: {err}");

        // 5. After close(), even the matching client receives cancellation.
        state.close();
        let err2 = client.check_heap_visibility(1, &[200]).unwrap_err();
        assert!(err2.contains("cancelled"), "unexpected error: {err2}");

        let _ = shutdown_tx.send(());
        let _ = rt.block_on(server_handle);
    }
}
