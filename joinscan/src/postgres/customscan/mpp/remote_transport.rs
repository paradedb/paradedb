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

use std::sync::Arc;

use async_trait::async_trait;
use datafusion::common::{DataFusionError, Result};
use datafusion::physical_plan::ExecutionPlan;
use datafusion_distributed::grpc::DefaultChannelResolver;
use datafusion_distributed::{
    ChannelResolver, NetworkBoundaryExt, RouteTaskEvent, RouteTaskEventResponse, RouteTaskHandler,
    WorkerChannel, WorkerResolver,
};
use pgrx::pg_sys;
use tonic::codegen::http::{HeaderMap, HeaderName, HeaderValue};
use url::Url;

use crate::api::HashSet;
use crate::postgres::customscan::joinscan::visibility_filter::VisibilityFilterExec;
use crate::postgres::customscan::mpp::glue::{BgWorkerCount, LeaderParticipation, MppBudget};
use crate::postgres::customscan::mpp::remote_registry::{self, DatabaseOid};
use crate::scan::execution_plan::PgSearchScanPlan;
use crate::scan::filter_passthrough_exec::FilterPassthroughExec;
use crate::scan::segmented_topk_exec::SegmentedTopKExec;
use crate::scan::tantivy_decode_exec::TantivyDecodeExec;
use crate::scan::tantivy_fetch_exec::TantivyFetchExec;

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

/// Cached HTTP/2 TCP `ChannelResolver` backed by `datafusion-distributed`'s
/// [`DefaultChannelResolver`], with explicit `close_all()` so coordinator teardown drops all
/// `tonic::transport::Channel`s and their HTTP/2 driver tasks before `PgTokioRuntime::quiesce_tasks()`.
#[derive(Clone)]
pub struct RemoteTcpChannelResolver {
    inner: Arc<parking_lot::Mutex<Option<Arc<DefaultChannelResolver>>>>,
}

impl Default for RemoteTcpChannelResolver {
    fn default() -> Self {
        Self {
            inner: Arc::new(parking_lot::Mutex::new(Some(Arc::new(
                DefaultChannelResolver::default(),
            )))),
        }
    }
}

impl RemoteTcpChannelResolver {
    /// Drop the underlying `DefaultChannelResolver` and all cached HTTP/2 TCP channels.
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

/// Worker-side `ChannelResolver` that reuses persistent HTTP/2 channels for long-lived sibling
/// workers while isolating ephemeral per-query coordinator URLs in a task-scoped resolver so
/// closed coordinator ports are never cached across queries.
pub struct WorkerPeerChannelResolver {
    persistent_peers: Arc<DefaultChannelResolver>,
    coordinator_url: Option<Url>,
    ephemeral_coordinator: DefaultChannelResolver,
}

impl WorkerPeerChannelResolver {
    pub fn new(
        persistent_peers: Arc<DefaultChannelResolver>,
        coordinator_url: Option<Url>,
    ) -> Self {
        Self {
            persistent_peers,
            coordinator_url,
            ephemeral_coordinator: DefaultChannelResolver::default(),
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
        let mut candidates = remote_urls;
        if leader_participation.is_participating() {
            candidates.push(coordinator_url.clone());
        }
        if candidates.is_empty() {
            candidates.push(coordinator_url.clone());
        }
        Self {
            coordinator_url,
            candidates,
            mutable_source_indices,
        }
    }
}

/// Returns `true` if any operator within this stage's specialized plan (stopping at child network
/// boundaries) requires coordinator-local execution.
pub fn stage_task_requires_coordinator(
    plan: &Arc<dyn ExecutionPlan>,
    mutable_source_indices: &HashSet<usize>,
) -> bool {
    if plan.as_ref().as_network_boundary().is_some() {
        // Child stages behind a network boundary are routed independently.
        return false;
    }
    if let Some(scan) = plan.downcast_ref::<PgSearchScanPlan>()
        && scan.requires_coordinator()
    {
        return true;
    }
    if let Some(vis) = plan.downcast_ref::<VisibilityFilterExec>()
        && vis.requires_coordinator()
    {
        return true;
    }
    if !mutable_source_indices.is_empty() {
        if let Some(fetch) = plan.downcast_ref::<TantivyFetchExec>()
            && fetch.fetch_fields().iter().any(|f| {
                f.rebuild
                    .as_ref()
                    .and_then(|rb| rb.source_idx)
                    .is_some_and(|idx| mutable_source_indices.contains(&idx))
            })
        {
            return true;
        }
        if let Some(decode) = plan.downcast_ref::<TantivyDecodeExec>()
            && decode.deferred_fields().iter().any(|f| {
                f.rebuild
                    .as_ref()
                    .and_then(|rb| rb.source_idx)
                    .is_some_and(|idx| mutable_source_indices.contains(&idx))
            })
        {
            return true;
        }
        if let Some(topk) = plan.downcast_ref::<SegmentedTopKExec>()
            && topk.deferred_columns().iter().any(|f| {
                f.rebuild
                    .as_ref()
                    .and_then(|rb| rb.source_idx)
                    .is_some_and(|idx| mutable_source_indices.contains(&idx))
            })
        {
            return true;
        }
    }
    if let Some(fp) = plan.downcast_ref::<FilterPassthroughExec>() {
        return stage_task_requires_coordinator(fp.inner(), mutable_source_indices);
    }
    plan.children()
        .into_iter()
        .any(|child| stage_task_requires_coordinator(child, mutable_source_indices))
}

#[async_trait]
impl RouteTaskHandler for PgSearchRouteTaskHandler {
    async fn handle(&self, ev: RouteTaskEvent<'_>) -> Option<Result<RouteTaskEventResponse>> {
        if stage_task_requires_coordinator(ev.task_specialized_plan, &self.mutable_source_indices) {
            return Some(ev.dialer.dial(self.coordinator_url.clone()).await);
        }
        let idx = ev.task_key.task_number % self.candidates.len();
        let primary = self.candidates[idx].clone();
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
}
