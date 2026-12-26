// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Error, Result, ensure};
use bytes::Bytes;
use fleet::{MAGIC, MAX_FRAME, Response, Search};
use tokio::sync::Semaphore;
use tonic::transport::{
    Certificate, Channel, ClientTlsConfig, Endpoint, Identity, Server, ServerTlsConfig,
};
use tonic::{Code, Request, Response as RpcResponse, Status};

use crate::root::{Coordinator, documents};
use crate::worker::Worker;
use crate::{MAX_CONNECTIONS, REQUEST_TIMEOUT};
use search_service_server::{SearchService, SearchServiceServer};
use worker_client::WorkerClient;
use worker_server::{Worker as Service, WorkerServer};

tonic::include_proto!("paradedb.fleet.v1.Worker");
tonic::include_proto!("quickwit.search.SearchService");

#[derive(Clone, prost::Message)]
pub struct GetLoadRequest {}

#[derive(Clone, prost::Message)]
pub struct GetLoadResponse {
    #[prost(uint64, tag = "1")]
    load_job_cost: u64,
}

#[derive(Clone, Copy)]
pub enum Target {
    Coordinator,
    Leaf,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
// A coordinator may send leaf work to itself while holding an inbound request.
static COORDINATOR_FRAMES: Semaphore = Semaphore::const_new(MAX_FRAME);
static WORKER_FRAMES: Semaphore = Semaphore::const_new(MAX_FRAME);

#[derive(Clone, prost::Message)]
pub struct Packet {
    #[prost(fixed64, tag = "1")]
    version: u64,
    #[prost(bytes = "bytes", tag = "2")]
    data: Bytes,
}

impl Packet {
    fn new(data: Vec<u8>) -> Self {
        Self {
            version: u64::from_be_bytes(MAGIC),
            data: data.into(),
        }
    }

    fn checked(&self) -> Result<&[u8]> {
        ensure!(
            self.version == u64::from_be_bytes(MAGIC),
            "incompatible worker protocol"
        );
        Ok(&self.data)
    }
}

pub struct Tls {
    ca: Certificate,
    identity: Identity,
}

impl Tls {
    pub fn read(dir: &Path) -> Result<Self> {
        Ok(Self {
            ca: Certificate::from_pem(fs::read(dir.join("ca.pem"))?),
            identity: Identity::from_pem(
                fs::read(dir.join("cert.pem"))?,
                fs::read(dir.join("key.pem"))?,
            ),
        })
    }
}

pub struct Peer {
    pub address: SocketAddr,
    channel: Channel,
    outstanding: AtomicU64,
    failed: Mutex<Option<Instant>>,
}

pub struct Reservation<'a> {
    load: &'a AtomicU64,
    docs: u64,
}

impl<'a> Reservation<'a> {
    fn new(load: &'a AtomicU64, docs: u64) -> Self {
        load.fetch_add(docs, Ordering::Relaxed);
        Self { load, docs }
    }
}

// We intentionally do NOT use `impl_safe_drop!` here because the standalone coordinator only updates an atomic counter.
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.load.fetch_sub(self.docs, Ordering::Relaxed);
    }
}

impl Peer {
    pub fn new(address: SocketAddr, tls: Option<&Tls>) -> Result<Self> {
        ensure!(
            address.ip().is_loopback() || tls.is_some(),
            "remote workers require --tls-dir"
        );
        let scheme = if tls.is_some() { "https" } else { "http" };
        let mut endpoint = Endpoint::from_shared(format!("{scheme}://{address}"))?
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .http2_adaptive_window(true);
        if let Some(tls) = tls {
            endpoint = endpoint.tls_config(
                ClientTlsConfig::new()
                    .domain_name(address.ip().to_string())
                    .ca_certificate(tls.ca.clone())
                    .identity(tls.identity.clone()),
            )?;
        }
        Ok(Self {
            address,
            channel: endpoint.connect_lazy(),
            outstanding: AtomicU64::new(0),
            failed: Mutex::default(),
        })
    }

    pub fn channel(&self) -> Channel {
        self.channel.clone()
    }

    pub fn outstanding(&self) -> u64 {
        self.outstanding.load(Ordering::Relaxed)
    }

    pub fn reserve(&self, docs: u64) -> Reservation<'_> {
        Reservation::new(&self.outstanding, docs)
    }

    pub fn available(&self) -> bool {
        self.failed
            .lock()
            .expect("worker health lock poisoned")
            .is_none_or(|failure| failure.elapsed() >= CONNECT_TIMEOUT)
    }

    pub fn retry(&self, error: &Error) -> bool {
        let retry = error.downcast_ref::<Status>().is_some_and(|status| {
            matches!(
                status.code(),
                Code::Unavailable | Code::DeadlineExceeded | Code::Cancelled | Code::Unknown
            )
        });
        if retry {
            *self.failed.lock().expect("worker health lock poisoned") = Some(Instant::now());
        }
        retry
    }

    pub(crate) async fn search(&self, search: &Search, target: Target) -> Result<Response> {
        let mut request = Request::new(Packet::new(postcard::to_allocvec(search)?));
        request.set_timeout(REQUEST_TIMEOUT);
        let mut client = WorkerClient::new(self.channel())
            .max_encoding_message_size(MAX_FRAME)
            .max_decoding_message_size(MAX_FRAME);
        let packet = match target {
            Target::Coordinator => client.coordinate(request).await?,
            Target::Leaf => client.search(request).await?,
        }
        .into_inner();
        Ok(postcard::from_bytes(packet.checked()?)?)
    }
}

pub(crate) struct Node {
    worker: Worker,
    coordinator: Option<Coordinator>,
    load: AtomicU64,
}

impl Node {
    pub(crate) fn new(worker: Worker, coordinator: Option<Coordinator>) -> Self {
        Self {
            worker,
            coordinator,
            load: AtomicU64::default(),
        }
    }

    async fn handle(
        &self,
        request: Request<Packet>,
        target: Target,
    ) -> Result<RpcResponse<Packet>, Status> {
        let budget = match target {
            Target::Coordinator => &COORDINATOR_FRAMES,
            Target::Leaf => &WORKER_FRAMES,
        };
        let packet = request.into_inner();
        let bytes = packet
            .checked()
            .map_err(|error| Status::failed_precondition(error.to_string()))?;
        let _frame = budget
            .acquire_many(bytes.len() as u32)
            .await
            .map_err(|_| Status::unavailable("worker stopping"))?;
        let search: Search = postcard::from_bytes(bytes)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        drop(packet);
        let result = match target {
            Target::Leaf => {
                let _job = Reservation::new(&self.load, documents(&search.segments));
                self.worker.search(search).await
            }
            Target::Coordinator => {
                let coordinator = self.coordinator.as_ref().ok_or_else(|| {
                    Status::failed_precondition("worker cannot coordinate searches")
                })?;
                coordinator.search(&self.worker, search).await
            }
        }
        .map_err(|error| Status::internal(format!("{error:#}")))?;
        let bytes =
            postcard::to_allocvec(&result).map_err(|error| Status::internal(error.to_string()))?;
        Ok(RpcResponse::new(Packet::new(bytes)))
    }
}

#[tonic::async_trait]
impl Service for Node {
    async fn search(&self, request: Request<Packet>) -> Result<RpcResponse<Packet>, Status> {
        self.handle(request, Target::Leaf).await
    }

    async fn coordinate(&self, request: Request<Packet>) -> Result<RpcResponse<Packet>, Status> {
        self.handle(request, Target::Coordinator).await
    }
}

#[tonic::async_trait]
impl SearchService for Node {
    async fn get_load(
        &self,
        _: Request<GetLoadRequest>,
    ) -> Result<RpcResponse<GetLoadResponse>, Status> {
        Ok(RpcResponse::new(GetLoadResponse {
            load_job_cost: self.load.load(Ordering::Relaxed),
        }))
    }
}

pub async fn serve(
    worker: Worker,
    address: SocketAddr,
    tls: Option<Tls>,
    coordinator: Option<Coordinator>,
) -> Result<()> {
    ensure!(
        address.ip().is_loopback() || tls.is_some(),
        "public listeners require --tls-dir"
    );
    let mut server = Server::builder()
        .http2_adaptive_window(Some(true))
        .concurrency_limit_per_connection(MAX_CONNECTIONS)
        .timeout(REQUEST_TIMEOUT);
    if let Some(tls) = tls {
        server = server.tls_config(
            ServerTlsConfig::new()
                .identity(tls.identity)
                .client_ca_root(tls.ca),
        )?;
    }
    let node = Arc::new(Node::new(worker, coordinator));
    let service = WorkerServer::from_arc(node.clone())
        .max_encoding_message_size(MAX_FRAME)
        .max_decoding_message_size(MAX_FRAME);
    server
        .add_service(service)
        .add_service(SearchServiceServer::from_arc(node))
        .serve(address)
        .await?;
    Ok(())
}
