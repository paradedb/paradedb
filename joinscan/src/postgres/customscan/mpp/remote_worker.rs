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

//! Persistent per-database TCP gRPC worker pool (`remote_worker_launcher`, `remote_worker_main`)
//! and coordinator-side ephemeral TCP `Worker` server for remote distributed queries.

use std::borrow::Cow;
use std::ffi::CStr;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use datafusion::common::{DataFusionError, Result};
use datafusion::execution::SessionStateBuilder;
use datafusion::execution::memory_pool::{
    MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
use datafusion::physical_plan::metrics::{Count, Metric, MetricValue, MetricsSet};
use datafusion::prelude::SessionContext;
use datafusion_distributed::{
    ChannelResolver, DistributedConfig, DistributedExt, SessionStateBuilderExt, TaskFinishedEvent,
    TaskFinishedEventResponse, Worker, WorkerPlanRewriteEvent, WorkerPlanRewriteEventResponse,
    WorkerQueryContext,
};
use pgrx::bgworkers::{BackgroundWorker, BackgroundWorkerBuilder, SignalWakeFlags};
use pgrx::{IntoDatum, check_for_interrupts, pg_guard, pg_sys};
use tokio::sync::oneshot;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::server::TcpIncoming;
use url::Url;

use crate::api::HashSet;
use crate::index::mvcc::SegmentView;
use crate::postgres::customscan::datafusion::memory::{
    WorkMemMemoryPool, build_runtime_env, build_runtime_env_with_spill,
};
use crate::postgres::customscan::mpp::glue::{MppBudget, MppLaunchTiming};
use crate::postgres::customscan::mpp::interrupt::{HeldInterrupts, PgTokioRuntime};
use crate::postgres::customscan::mpp::remote_registry::{
    self, DatabaseOid, RegistrySlot, WorkerIndex, WorkerPid, WorkerPort,
};
use crate::postgres::customscan::mpp::remote_transport::{
    PgSearchRouteTaskHandler, RemoteQueryHeader, RemoteTcpChannelResolver,
    ShutdownAwareTcpIncoming, StaticWorkerResolver, TcpChannelPool, TcpShutdownSignal,
    WorkerPeerChannelResolver, configured_distributed_compression,
};
use crate::postgres::customscan::mpp::remote_visibility::{
    CoordinatorVisibilityServer, CoordinatorVisibilityState, RemoteVisibilityClient, next_query_id,
};
use crate::postgres::customscan::mpp::worker::{
    MppMetricsCollection, mpp_grpc_server_builder, worker_base_session_state,
};
use crate::postgres::heap::RemoteHeapVisibilityCallback;
use crate::scan::execution_plan::{
    RemotePlanConfig, pg_search_scan_desired_task_count, pg_search_scan_scale_up_leaf_node,
};
use crate::scan::physical_codec::PgSearchPhysicalExtensionCodec;

/// Task-level metric name emitted by remote workers via `TaskFinishedHandler` when any operator in
/// the task spilled to disk.
pub const PARADEDB_SPILLED_METRIC: &str = "paradedb_spilled";

/// RAII wrapper around PostgreSQL's `AcquireExternalFD` / `ReleaseExternalFD` VFD accounting for
/// TCP listening sockets owned by distributed workers and coordinators.
struct ExternalFdGuard {
    acquired: AtomicBool,
}

impl ExternalFdGuard {
    fn acquire() -> Result<Self> {
        let ok = crate::postgres::customscan::mpp::try_run_on_main_thread(|_| {
            Ok(unsafe { pg_sys::AcquireExternalFD() })
        })?;
        if !ok {
            return Err(DataFusionError::Execution(
                "AcquireExternalFD failed: PostgreSQL external file descriptor limit reached"
                    .into(),
            ));
        }
        Ok(Self {
            acquired: AtomicBool::new(true),
        })
    }

    fn release(&self) {
        if self.acquired.swap(false, Ordering::AcqRel) {
            crate::postgres::customscan::mpp::drop_on_main_thread(ExternalFdRelease);
        }
    }
}

struct ExternalFdRelease;

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because `ReleaseExternalFD()` only
// decrements PostgreSQL's process-global `numExternalFDs` counter (never elogs, independent of
// `ResourceOwner`), and must run even on query abort/unwind so external VFD budget never leaks.
impl Drop for ExternalFdRelease {
    fn drop(&mut self) {
        unsafe {
            if !pg_sys::proc_exit_inprogress {
                pg_sys::ReleaseExternalFD();
            }
        }
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only toggles an atomic and
// forwards `ExternalFdRelease` to `drop_on_main_thread` so aborted queries release their VFD slot.
impl Drop for ExternalFdGuard {
    fn drop(&mut self) {
        self.release();
    }
}

const LAUNCHER_POLL_INTERVAL: Duration = Duration::from_secs(2);
const LAUNCHER_WARMUP_POLL_INTERVAL: Duration = Duration::from_millis(200);
const WORKER_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Register the persistent distributed worker launcher during `_PG_init`.
pub fn init() {
    BackgroundWorkerBuilder::new("pg_search distributed worker launcher")
        .enable_spi_access()
        .set_library("pg_search")
        .set_function("remote_worker_launcher")
        .set_restart_time(Some(Duration::from_secs(1)))
        .load();
}

/// Install PostgreSQL's `die` SIGTERM handler so `ProcDiePending` is set cleanly on stop.
unsafe fn install_worker_sigterm_handler() {
    unsafe extern "C-unwind" {
        #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18"))]
        #[link_name = "die"]
        fn worker_sigterm(signal: i32);
        #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
        #[link_name = "die"]
        fn worker_sigterm(signal: i32, info: *const pg_sys::pg_signal_info);
    }
    #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
    unsafe {
        pg_sys::pqsignal(pg_sys::SIGTERM as i32, Some(worker_sigterm));
    }
    #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
    unsafe {
        pg_sys::pqsignal_be(pg_sys::SIGTERM as i32, Some(worker_sigterm));
    }
}

unsafe fn reload_config_if_sighup() {
    check_for_interrupts();
    if BackgroundWorker::sighup_received() {
        pg_sys::ProcessConfigFile(pg_sys::GucContext::PGC_SIGHUP);
    }
}

fn pack_worker_arg(db: DatabaseOid, idx: WorkerIndex) -> i64 {
    ((i64::from(db.0)) << 32) | i64::from(idx.0)
}

fn unpack_worker_arg(raw: i64) -> (DatabaseOid, WorkerIndex) {
    let raw = raw as u64;
    let db = DatabaseOid((raw >> 32) as u32);
    let idx = WorkerIndex((raw & 0xFFFF_FFFF) as u32);
    (db, idx)
}

/// Background worker launcher that maintains up to `effective_distributed_worker_count()`
/// persistent TCP gRPC worker processes.
#[pg_guard]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn remote_worker_launcher(_arg: pg_sys::Datum) {
    install_worker_sigterm_handler();
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP);
    BackgroundWorker::connect_worker_to_spi_by_oid(None, None);
    remote_registry::set_launcher_pid(WorkerPid(pg_sys::MyProcPid));

    let mut worker_context = pgrx::PgMemoryContexts::new("pg_search distributed worker handles");
    loop {
        reload_config_if_sighup();
        let desired = crate::gucs::effective_distributed_worker_count();
        if desired > 0 {
            let static_listen = crate::gucs::distributed_listen_port() > 0;
            let (databases, active_client_dbs, booting_workers) =
                BackgroundWorker::transaction(|| {
                    let mut client_dbs = Vec::new();
                    let mut booting: HashSet<(DatabaseOid, WorkerIndex)> = HashSet::default();
                    for backend in 1..=pg_sys::pgstat_fetch_stat_numbackends() {
                        #[cfg(feature = "pg15")]
                        let status = pg_sys::pgstat_fetch_stat_beentry(backend);
                        #[cfg(not(feature = "pg15"))]
                        let status = {
                            let entry = pg_sys::pgstat_get_local_beentry_by_index(backend);
                            if entry.is_null() {
                                continue;
                            }
                            &raw mut (*entry).backendStatus
                        };
                        if status.is_null() || (*status).st_databaseid == pg_sys::InvalidOid {
                            continue;
                        }
                        let db = DatabaseOid((*status).st_databaseid.to_u32());
                        if (*status).st_backendType == pg_sys::BackendType::B_BACKEND {
                            client_dbs.push(db);
                        } else if (*status).st_backendType == pg_sys::BackendType::B_BG_WORKER
                            && let Ok(app) = CStr::from_ptr((*status).st_appname).to_str()
                            && let Some(idx_str) = app.strip_prefix("pg_search distributed worker ")
                            && let Ok(idx) = idx_str.parse::<u32>()
                        {
                            booting.insert((db, WorkerIndex(idx)));
                        }
                    }

                    let relation = pg_sys::table_open(
                        pg_sys::DatabaseRelationId,
                        pg_sys::AccessShareLock as _,
                    );
                    let scan = pg_sys::systable_beginscan(
                        relation,
                        pg_sys::InvalidOid,
                        false,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                    );
                    let mut dbs: Vec<(DatabaseOid, String)> = Vec::new();
                    loop {
                        let tuple = pg_sys::systable_getnext(scan);
                        if tuple.is_null() {
                            break;
                        }
                        let db = &*pgrx::GETSTRUCT!(tuple)
                            .get()
                            .cast::<pg_sys::FormData_pg_database>();
                        if db.datallowconn && !db.datistemplate && db.datconnlimit >= -1 {
                            let name = CStr::from_ptr(db.datname.data.as_ptr())
                                .to_string_lossy()
                                .into_owned();
                            dbs.push((DatabaseOid(db.oid.to_u32()), name));
                        }
                    }
                    pg_sys::systable_endscan(scan);
                    pg_sys::table_close(relation, pg_sys::AccessShareLock as _);
                    (dbs, client_dbs, booting)
                });

            let valid_oids: HashSet<DatabaseOid> = databases.iter().map(|(oid, _)| *oid).collect();
            let target_dbs: Vec<DatabaseOid> = if static_listen {
                remote_registry::set_active_target_db(None);
                // Dedicated remote cluster node: serve connectable databases, preferring
                // user databases first so `distributed_listen_port` binds deterministically.
                let mut ordered: Vec<DatabaseOid> = databases
                    .iter()
                    .filter(|(_, name)| name != "postgres")
                    .map(|(oid, _)| *oid)
                    .collect();
                if ordered.is_empty() {
                    ordered.extend(databases.iter().map(|(oid, _)| *oid));
                }
                ordered.truncate(1);
                ordered
            } else {
                // Loopback mode: focus the pool on the active database so multi-DB test/CI
                // clusters never exhaust `max_worker_processes`.
                let chosen = remote_registry::requested_db()
                    .filter(|db| valid_oids.contains(db))
                    .or_else(|| {
                        active_client_dbs
                            .iter()
                            .copied()
                            .find(|db| valid_oids.contains(db))
                    })
                    .or_else(|| {
                        databases
                            .iter()
                            .find(|(_, name)| name != "postgres")
                            .map(|(oid, _)| *oid)
                    })
                    .or_else(|| databases.first().map(|(oid, _)| *oid));
                remote_registry::set_active_target_db(chosen);
                chosen.into_iter().collect()
            };

            let mut needs_warmup_recheck = false;
            for db in target_dbs {
                let live: HashSet<WorkerIndex> = remote_registry::live_worker_indices_for_db(db)
                    .into_iter()
                    .collect();
                if live.len() < desired as usize {
                    needs_warmup_recheck = true;
                }
                for idx in 0..desired {
                    let widx = WorkerIndex(idx);
                    if live.contains(&widx) || booting_workers.contains(&(db, widx)) {
                        continue;
                    }
                    worker_context.switch_to(|_| {
                        let _ = BackgroundWorkerBuilder::new(&format!(
                            "pg_search distributed worker {idx}"
                        ))
                        .enable_spi_access()
                        .set_library("pg_search")
                        .set_function("remote_worker_main")
                        .set_argument(pack_worker_arg(db, widx).into_datum())
                        .load_dynamic();
                    });
                    worker_context.reset();
                }
            }
            let wait = if needs_warmup_recheck {
                LAUNCHER_WARMUP_POLL_INTERVAL
            } else {
                LAUNCHER_POLL_INTERVAL
            };
            if !BackgroundWorker::wait_latch(Some(wait)) {
                return;
            }
            continue;
        }
        if !BackgroundWorker::wait_latch(Some(LAUNCHER_POLL_INTERVAL)) {
            return;
        }
    }
}

/// Ref-counted read-only PostgreSQL transaction manager for a persistent remote worker.
///
/// Opens a read-only transaction + snapshot on `0 -> 1` active tasks, and schedules a deferred
/// commit on `1 -> 0` after `TaskData` finishes dropping `base_plan` / `final_plan` (whose
/// `MainThread<T>` destructors enqueue onto `MainThreadExecutor::drops` and drain before
/// `CommitTransactionCommand`).
struct WorkerTxManager {
    active_tasks: AtomicUsize,
    tx_open: AtomicBool,
    registry_slot: Option<RegistrySlot>,
    rt_handle: tokio::runtime::Handle,
}

impl WorkerTxManager {
    fn new(registry_slot: Option<RegistrySlot>, rt_handle: tokio::runtime::Handle) -> Self {
        Self {
            active_tasks: AtomicUsize::new(0),
            tx_open: AtomicBool::new(false),
            registry_slot,
            rt_handle,
        }
    }

    fn is_idle(&self) -> bool {
        self.active_tasks.load(Ordering::Acquire) == 0
    }

    fn acquire(self: &Arc<Self>) -> Result<WorkerTxGuard> {
        if unsafe { pg_sys::ProcDiePending != 0 } {
            return Err(DataFusionError::Execution(
                "remote worker is shutting down".into(),
            ));
        }
        self.active_tasks.fetch_add(1, Ordering::AcqRel);
        if let Some(slot) = self.registry_slot {
            remote_registry::adjust_active_tasks(slot, 1);
        }
        let open_res = crate::postgres::customscan::mpp::try_run_on_main_thread(|_| {
            if unsafe { pg_sys::ProcDiePending != 0 } {
                return Err(DataFusionError::Execution(
                    "remote worker is shutting down".into(),
                ));
            }
            if !self.tx_open.load(Ordering::Acquire) {
                unsafe {
                    pg_sys::StartTransactionCommand();
                    pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot());
                }
                self.tx_open.store(true, Ordering::Release);
            }
            Ok(())
        });
        if let Err(err) = open_res {
            self.active_tasks.fetch_sub(1, Ordering::AcqRel);
            if let Some(slot) = self.registry_slot {
                remote_registry::adjust_active_tasks(slot, -1);
            }
            return Err(err);
        }
        Ok(WorkerTxGuard {
            manager: Arc::clone(self),
        })
    }

    /// Must be called on the Postgres main thread (after `MainThreadExecutor::drain_drops` has
    /// released any queued `PgSearchRelation` / `PinCushion` / `Buffer` handles).
    fn commit_if_idle(&self) {
        if self.active_tasks.load(Ordering::Acquire) == 0
            && self.tx_open.swap(false, Ordering::AcqRel)
        {
            unsafe {
                if pg_sys::IsAbortedTransactionBlockState() {
                    pg_sys::FlushErrorState();
                    pg_sys::AbortCurrentTransaction();
                } else {
                    if pg_sys::ActiveSnapshotSet() {
                        pg_sys::PopActiveSnapshot();
                    }
                    pg_sys::CommitTransactionCommand();
                }
            }
        }
    }
}

struct WorkerTxGuard {
    manager: Arc<WorkerTxManager>,
}

/// Wraps [`WorkMemMemoryPool`] with an `Arc<WorkerTxGuard>` so the remote worker's read-only
/// PostgreSQL transaction stays open across the entire lifetime of `WorkerService::execute_task`
/// response streams (`spawn_select_all` retains `task_ctx.runtime_env().memory_pool`) and every
/// DataFusion `MemoryReservation` — even if `CoordinatorChannel` evicts `TaskData` first.
#[derive(Debug)]
struct TxGuardedMemoryPool {
    inner: Arc<WorkMemMemoryPool>,
    _tx_guard: Arc<WorkerTxGuard>,
}

impl std::fmt::Debug for WorkerTxGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerTxGuard").finish_non_exhaustive()
    }
}

impl std::fmt::Display for TxGuardedMemoryPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.inner.as_ref(), f)
    }
}

impl MemoryPool for TxGuardedMemoryPool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn register(&self, consumer: &MemoryConsumer) {
        self.inner.register(consumer);
    }

    fn unregister(&self, consumer: &MemoryConsumer) {
        self.inner.unregister(consumer);
    }

    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
    }

    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
    }

    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> Result<()> {
        self.inner.try_grow(reservation, additional)
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    fn memory_limit(&self) -> MemoryLimit {
        self.inner.memory_limit()
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because this only updates atomic
// counters and spawns a Tokio task without calling into Postgres FFI directly, and must run even
// when a task unwinds so `active_tasks` never leaks.
impl Drop for WorkerTxGuard {
    fn drop(&mut self) {
        let prev = self.manager.active_tasks.fetch_sub(1, Ordering::AcqRel);
        if let Some(slot) = self.manager.registry_slot {
            remote_registry::adjust_active_tasks(slot, -1);
        }
        if prev == 1 {
            let mgr = Arc::clone(&self.manager);
            // Defer commit past synchronous `TaskData` drop so `base_plan` / `final_plan`
            // enqueue their `MainThread<T>` drops before `CommitTransactionCommand` runs.
            self.manager.rt_handle.spawn(async move {
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                let _ = crate::postgres::customscan::mpp::try_run_on_main_thread(|_| {
                    mgr.commit_if_idle();
                    Ok(())
                });
            });
        }
    }
}

struct RegistryGuard {
    slot: Option<RegistrySlot>,
    pid: WorkerPid,
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because `unregister_worker` only
// updates shmem atomics without calling into Postgres FFI, and must run on worker unwind so the
// registry slot is released promptly.
impl Drop for RegistryGuard {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            remote_registry::unregister_worker(slot, self.pid);
        }
    }
}

/// Non-blocking check matching `mutable_sweep.rs` so persistent workers exit promptly when
/// `DROP DATABASE` or `ALTER DATABASE` requests exclusive database access.
unsafe fn database_available_for_worker() -> bool {
    pg_sys::StartTransactionCommand();
    let tag = pg_sys::LOCKTAG {
        locktag_field1: pg_sys::InvalidOid.into(),
        locktag_field2: pg_sys::DatabaseRelationId.into(),
        locktag_field3: pg_sys::MyDatabaseId.into(),
        locktag_field4: 0,
        locktag_type: pg_sys::LockTagType::LOCKTAG_OBJECT as u8,
        locktag_lockmethodid: pg_sys::DEFAULT_LOCKMETHOD as u8,
    };
    let acquired = pg_sys::LockAcquire(&tag, pg_sys::RowExclusiveLock as _, false, true)
        != pg_sys::LockAcquireResult::LOCKACQUIRE_NOT_AVAIL;
    pg_sys::CommitTransactionCommand();
    acquired
}

/// Entrypoint for each persistent per-database remote TCP gRPC worker.
#[pg_guard]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn remote_worker_main(arg: pg_sys::Datum) {
    let (db_oid, worker_idx) = unpack_worker_arg(arg.value() as i64);
    install_worker_sigterm_handler();
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP);
    BackgroundWorker::connect_worker_to_spi_by_oid(Some(pg_sys::Oid::from(db_oid.0)), None);

    let local_system_id = pg_sys::GetSystemIdentifier();
    let base_port = crate::gucs::distributed_listen_port();
    let bind_addr = if base_port > 0 {
        let port = base_port.saturating_add(worker_idx.0 as u16);
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
    };

    let listener_fd_guard = match ExternalFdGuard::acquire() {
        Ok(guard) => guard,
        Err(e) => {
            pgrx::warning!(
                "pg_search distributed worker {} (db={}) failed to reserve VFD: {e}",
                worker_idx.0,
                db_oid.0
            );
            return;
        }
    };

    let std_listener = match StdTcpListener::bind(bind_addr) {
        Ok(l) => l,
        Err(e) => {
            pgrx::warning!(
                "pg_search distributed worker {} (db={}) failed to bind {bind_addr}: {e}",
                worker_idx.0,
                db_oid.0
            );
            return;
        }
    };
    if let Err(e) = std_listener.set_nonblocking(true) {
        pgrx::warning!("pg_search distributed worker set_nonblocking failed: {e}");
        return;
    }
    let listen_port = match std_listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(e) => {
            pgrx::warning!("pg_search distributed worker local_addr failed: {e}");
            return;
        }
    };

    let runtime = match PgTokioRuntime::new() {
        Ok(rt) => rt,
        Err(e) => {
            pgrx::warning!("pg_search distributed worker failed to create Tokio runtime: {e}");
            return;
        }
    };

    let my_pid = WorkerPid(pg_sys::MyProcPid);
    let Some(slot) =
        remote_registry::register_worker(db_oid, worker_idx, WorkerPort(listen_port), my_pid)
    else {
        return;
    };
    let _registry_guard = RegistryGuard {
        slot: Some(slot),
        pid: my_pid,
    };

    let tx_manager = Arc::new(WorkerTxManager::new(Some(slot), runtime.handle().clone()));
    let peer_resolver = Arc::new(TcpChannelPool::default());
    let rt_handle_for_builder = runtime.handle().clone();
    let expected_version = env!("CARGO_PKG_VERSION").to_string();

    let tx_mgr_for_builder = Arc::clone(&tx_manager);
    let worker = Worker::from_session_builder(move |mut ctx: WorkerQueryContext| {
        let tx_mgr = Arc::clone(&tx_mgr_for_builder);
        let persistent_peers = Arc::clone(&peer_resolver);
        let rt_handle = rt_handle_for_builder.clone();
        let expected_version = expected_version.clone();
        async move {
            let hdr = RemoteQueryHeader::from_header_map(&ctx.headers)?;
            if hdr.system_identifier != local_system_id {
                return Err(DataFusionError::Execution(format!(
                    "remote worker cluster mismatch: coordinator system_id={} != worker system_id={}",
                    hdr.system_identifier, local_system_id
                )));
            }
            if hdr.db_oid != db_oid.0 {
                return Err(DataFusionError::Execution(format!(
                    "remote worker database mismatch: coordinator db={} != worker db={}",
                    hdr.db_oid, db_oid.0
                )));
            }
            if hdr.pg_search_version != expected_version {
                return Err(DataFusionError::Execution(format!(
                    "remote worker version mismatch: coordinator={} != worker={}",
                    hdr.pg_search_version, expected_version
                )));
            }

            let coord_url = Url::parse(&hdr.coordinator_url).map_err(|e| {
                DataFusionError::Execution(format!(
                    "remote worker received invalid coordinator URL '{}': {e}",
                    hdr.coordinator_url
                ))
            })?;
            let tx_guard = Arc::new(tx_mgr.acquire()?);
            let vis_client = Arc::new(RemoteVisibilityClient::new(
                hdr.query_id,
                coord_url.clone(),
                rt_handle,
            ));
            let codec = PgSearchPhysicalExtensionCodec::new_remote_worker(
                Arc::clone(&vis_client) as Arc<dyn RemoteHeapVisibilityCallback>,
            );
            let task_peer_resolver: Arc<dyn ChannelResolver + Send + Sync> = Arc::new(
                WorkerPeerChannelResolver::new(persistent_peers, Some(coord_url)),
            );
            let work_mem_bytes = hdr.work_mem_bytes.max(64 * 1024);
            let hash_mem_multiplier = hdr.hash_mem_multiplier.max(1.0);
            let stage_pool = Arc::new(WorkMemMemoryPool::new(work_mem_bytes));
            let guarded_pool: Arc<dyn MemoryPool> = Arc::new(TxGuardedMemoryPool {
                inner: Arc::clone(&stage_pool),
                _tx_guard: Arc::clone(&tx_guard),
            });
            let task_spilled = Arc::new(AtomicBool::new(false));
            let task_spilled_for_cb = Arc::clone(&task_spilled);
            let vis_client_for_spill = Arc::clone(&vis_client);
            let tx_guard_for_spill = Arc::clone(&tx_guard);
            let on_spill: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let _keep_tx_alive = &tx_guard_for_spill;
                task_spilled_for_cb.store(true, Ordering::Relaxed);
                vis_client_for_spill.notify_spill_async();
            });
            let runtime_env = build_runtime_env_with_spill(
                guarded_pool,
                hdr.spill_to_disk,
                on_spill,
            );
            let vis_client_for_metrics = Arc::clone(&vis_client);
            let task_spilled_for_metrics = Arc::clone(&task_spilled);
            let cfg = ctx
                .builder
                .config()
                .clone()
                .unwrap_or_default()
                .with_extension(tx_guard);
            Ok(ctx
                .builder
                .with_config(cfg)
                .with_runtime_env(runtime_env)
                .with_distributed_user_codec(codec)
                .with_distributed_channel_resolver(task_peer_resolver)
                .with_distributed_worker_plan_rewrite_handler(
                    move |ev: WorkerPlanRewriteEvent<'_>| {
                        stage_pool.resize_for_plan(
                            &ev.plan,
                            work_mem_bytes,
                            hash_mem_multiplier,
                            ev.session_config
                                .options()
                                .execution
                                .sort_spill_reservation_bytes,
                        );
                        Ok(WorkerPlanRewriteEventResponse::new(ev.plan))
                    },
                )
                .with_distributed_task_finished_handler(move |_ev: TaskFinishedEvent<'_>| {
                    let mut metrics = MetricsSet::new();
                    if task_spilled_for_metrics.load(Ordering::Relaxed) {
                        let count = Count::new();
                        count.add(1);
                        metrics.push(Arc::new(Metric::new(
                            MetricValue::Count {
                                name: Cow::Borrowed(PARADEDB_SPILLED_METRIC),
                                count,
                            },
                            None,
                        )));
                    }
                    let vis_counters = vis_client_for_metrics.counters();
                    if vis_counters.rpc_calls > 0 {
                        let count = Count::new();
                        count.add(vis_counters.rpc_calls);
                        metrics.push(Arc::new(Metric::new(
                            MetricValue::Count {
                                name: Cow::Borrowed("task_remote_vis_rpc_calls"),
                                count,
                            },
                            None,
                        )));
                    }
                    if vis_counters.rpc_blocks > 0 {
                        let count = Count::new();
                        count.add(vis_counters.rpc_blocks);
                        metrics.push(Arc::new(Metric::new(
                            MetricValue::Count {
                                name: Cow::Borrowed("task_remote_vis_rpc_blocks"),
                                count,
                            },
                            None,
                        )));
                    }
                    if vis_counters.rpc_ctids > 0 {
                        let count = Count::new();
                        count.add(vis_counters.rpc_ctids);
                        metrics.push(Arc::new(Metric::new(
                            MetricValue::Count {
                                name: Cow::Borrowed("task_remote_vis_rpc_ctids"),
                                count,
                            },
                            None,
                        )));
                    }
                    if vis_counters.cache_hits > 0 {
                        let count = Count::new();
                        count.add(vis_counters.cache_hits);
                        metrics.push(Arc::new(Metric::new(
                            MetricValue::Count {
                                name: Cow::Borrowed("task_remote_vis_cache_hits"),
                                count,
                            },
                            None,
                        )));
                    }
                    Ok(TaskFinishedEventResponse::new(metrics))
                })
                .build())
        }
    })
    .with_base_session_state(worker_base_session_state());

    let tokio_listener = {
        let _enter = runtime.handle().enter();
        match tokio::net::TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(e) => {
                pgrx::warning!("pg_search distributed worker TcpListener::from_std failed: {e}");
                return;
            }
        }
    };
    // Tonic's `serve_with_incoming_shutdown` ignores `Server::tcp_nodelay`, so set `TCP_NODELAY`
    // directly via `TcpIncoming` to prevent 40ms Linux Nagle + Delayed ACK stalls on loopback/LAN.
    let incoming = TcpIncoming::from(tokio_listener).with_nodelay(Some(true));

    let tx_mgr_for_shutdown = Arc::clone(&tx_manager);
    let is_loopback = base_port == 0;
    let shutdown_future = async move {
        let mut tick = tokio::time::interval(WORKER_IDLE_POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if unsafe { pg_sys::ProcDiePending != 0 } {
                break;
            }
            let should_exit = crate::postgres::customscan::mpp::try_run_on_main_thread(|_| {
                if unsafe { !pg_sys::PostmasterIsAlive!() || pg_sys::ProcDiePending != 0 } {
                    return Ok(true);
                }
                if unsafe { pg_sys::ProcSignalBarrierPending != 0 } {
                    unsafe {
                        pg_sys::ProcessProcSignalBarrier();
                    }
                }
                if BackgroundWorker::sighup_received() {
                    unsafe {
                        pg_sys::ProcessConfigFile(pg_sys::GucContext::PGC_SIGHUP);
                    }
                    let desired = crate::gucs::effective_distributed_worker_count();
                    if worker_idx.0 >= desired {
                        return Ok(true);
                    }
                }
                if tx_mgr_for_shutdown.is_idle() {
                    tx_mgr_for_shutdown.commit_if_idle();
                    if is_loopback
                        && let Some(target_db) = remote_registry::active_target_db()
                        && target_db != db_oid
                    {
                        return Ok(true);
                    }
                    if !unsafe { database_available_for_worker() } {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .unwrap_or(true);
            if should_exit {
                break;
            }
        }
    };

    let held = HeldInterrupts::hold();
    let mpp_worker_guard = runtime.enter_mpp_worker();
    let server_task = runtime.spawn(async move {
        mpp_grpc_server_builder()
            .add_service(worker.into_worker_server())
            .serve_with_incoming_shutdown(incoming, shutdown_future)
            .await
    });
    let _ = runtime.block_on(server_task);
    runtime.shutdown_workers();
    drop(mpp_worker_guard);
    // Listener socket has been dropped inside `server_task`; release the reserved VFD slot now.
    drop(listener_fd_guard);
    // Final safety commit if any transaction remained open.
    tx_manager.commit_if_idle();
    drop(held);
}

// ---------------------------------------------------------------------------
// Coordinator-side remote TCP MPP session builders & lifecycle handle
// ---------------------------------------------------------------------------

type CoordinatorServerTask =
    tokio::task::JoinHandle<std::result::Result<(), tonic::transport::Error>>;

/// Active remote TCP MPP leader state owned by `MppLifecycle::RemoteActive`.
pub struct RemoteMppLeaderState {
    pub coordinator_url: Url,
    pub remote_urls: Vec<Url>,
    pub budget: MppBudget,
    pub timing: MppLaunchTiming,
    resolver: RemoteTcpChannelResolver,
    tcp_shutdown: Arc<TcpShutdownSignal>,
    vis_state: Arc<CoordinatorVisibilityState>,
    shutdown_tx: parking_lot::Mutex<Option<oneshot::Sender<()>>>,
    server_task: parking_lot::Mutex<Option<CoordinatorServerTask>>,
    listener_fd_guard: parking_lot::Mutex<Option<ExternalFdGuard>>,
    shutdown_signaled: AtomicBool,
}

impl RemoteMppLeaderState {
    pub fn signal_shutdown(&self) {
        self.shutdown_signaled.store(true, Ordering::Release);
        self.vis_state.close();
        self.resolver.close_all();
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }
    }

    /// Forcibly close all coordinator-owned inbound and outbound TCP sockets so any detached
    /// Tonic/hyper per-connection tasks unwind immediately before `PgTokioRuntime::quiesce_tasks`.
    pub fn force_close_sockets(&self) {
        self.tcp_shutdown.close();
    }

    pub fn is_shutdown_signaled(&self) -> bool {
        self.shutdown_signaled.load(Ordering::Acquire)
    }

    pub fn take_server_task(&self) -> Option<CoordinatorServerTask> {
        self.server_task.lock().take()
    }

    /// Release the PostgreSQL external VFD slot after the coordinator listener task has exited.
    pub fn release_listener_fd(&self) {
        if let Some(guard) = self.listener_fd_guard.lock().take() {
            guard.release();
        }
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because shutdown only updates atomics,
// closes the visibility service state, drops Tokio HTTP/2 channels, sends on a oneshot channel,
// wakes/closes pure-Rust socket wrappers, aborts a Tokio task, and enqueues VFD release without
// calling Postgres FFI inline, and must run on query or subtransaction error (mirroring
// `LeaderSession`).
impl Drop for RemoteMppLeaderState {
    fn drop(&mut self) {
        self.signal_shutdown();
        self.force_close_sockets();
        if let Some(task) = self.server_task.get_mut().take() {
            task.abort();
        }
        self.release_listener_fd();
    }
}

/// Build a plan-time distributed `SessionContext` for remote TCP MPP (with [`RemotePlanConfig`]
/// attached so `pg_search_scan_scale_up_leaf_node` emits static `AssignedSegments` and
/// `RemotePlacement` metadata).
pub(crate) fn build_remote_mpp_plan_context(
    seed: SessionContext,
    budget: MppBudget,
    remote_urls: &[Url],
    metrics: MppMetricsCollection,
) -> SessionContext {
    let n_participants = budget.participants().as_usize();
    let cfg = seed
        .copied_config()
        .with_target_partitions(n_participants)
        .with_extension(Arc::new(RemotePlanConfig {
            remote_worker_count: remote_urls.len(),
        }));

    let state_builder = SessionStateBuilder::new_from_existing(seed.state())
        .with_config(cfg)
        .with_distributed_option_extension(DistributedConfig::default())
        .with_distributed_worker_resolver(StaticWorkerResolver::for_planning(budget, remote_urls))
        .with_distributed_user_codec(PgSearchPhysicalExtensionCodec::default())
        .with_distributed_desired_task_count_handler(pg_search_scan_desired_task_count)
        .with_distributed_scale_up_leaf_node_handler(pg_search_scan_scale_up_leaf_node)
        .with_distributed_desired_task_count_handler(n_participants)
        .with_distributed_compression(configured_distributed_compression())
        .expect("with_distributed_compression")
        .with_distributed_broadcast_joins(true)
        .expect("with_distributed_broadcast_joins")
        .with_distributed_remote_dynamic_filters(true)
        .expect("with_distributed_remote_dynamic_filters")
        .with_distributed_dynamic_filter_collection(true)
        .expect("with_distributed_dynamic_filter_collection")
        .with_distributed_metrics_collection(metrics.is_enabled())
        .expect("with_distributed_metrics_collection")
        .with_distributed_planner();
    SessionContext::new_with_state(state_builder.build())
}

fn determine_coordinator_bind_and_advertise_ip(remote_urls: &[Url]) -> (IpAddr, IpAddr) {
    let all_loopback = remote_urls.iter().all(|u| {
        matches!(
            u.host_str(),
            Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
        )
    });
    if all_loopback {
        let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
        return (lo, lo);
    }
    // Discover the local routable interface IP toward the first remote worker.
    let advertise = remote_urls
        .first()
        .and_then(|u| {
            let host = u.host_str()?;
            let port = u.port_or_known_default()?;
            let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
            sock.connect((host, port)).ok()?;
            Some(sock.local_addr().ok()?.ip())
        })
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    (IpAddr::V4(Ipv4Addr::UNSPECIFIED), advertise)
}

/// Start the coordinator's ephemeral TCP `Worker` server (serving `worker-0` for coordinator-pinned
/// tasks and shuffle fetches from remote workers) and return the active execution `SessionContext`
/// and [`RemoteMppLeaderState`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_remote_mpp_leader(
    seed: SessionContext,
    budget: MppBudget,
    remote_urls: Vec<Url>,
    full_source_views: Vec<SegmentView>,
    expr_context: Option<*mut pg_sys::ExprContext>,
    mutable_source_indices: HashSet<usize>,
    remote_heap_oids: Vec<u32>,
    runtime: &PgTokioRuntime,
    leader_spilled: Arc<AtomicBool>,
    metrics: MppMetricsCollection,
) -> Result<(SessionContext, RemoteMppLeaderState)> {
    let t_setup = std::time::Instant::now();
    let listener_fd_guard = ExternalFdGuard::acquire()?;
    let (bind_ip, advertise_ip) = determine_coordinator_bind_and_advertise_ip(&remote_urls);
    let std_listener = StdTcpListener::bind(SocketAddr::new(bind_ip, 0)).map_err(|e| {
        DataFusionError::Execution(format!(
            "remote mpp coordinator failed to bind ephemeral TCP listener: {e}"
        ))
    })?;
    std_listener.set_nonblocking(true).map_err(|e| {
        DataFusionError::Execution(format!(
            "remote mpp coordinator set_nonblocking failed: {e}"
        ))
    })?;
    let port = std_listener
        .local_addr()
        .map_err(|e| DataFusionError::Execution(format!("coordinator local_addr failed: {e}")))?
        .port();
    let coordinator_url = Url::parse(&format!("http://{advertise_ip}:{port}"))
        .map_err(|e| DataFusionError::Internal(format!("invalid coordinator URL: {e}")))?;

    let query_id = next_query_id();
    let vis_state = Arc::new(CoordinatorVisibilityState::new(
        query_id,
        &remote_heap_oids,
        Arc::clone(&leader_spilled),
    )?);

    let tokio_listener = {
        let _enter = runtime.handle().enter();
        tokio::net::TcpListener::from_std(std_listener).map_err(|e| {
            DataFusionError::Execution(format!(
                "remote mpp coordinator TcpListener::from_std failed: {e}"
            ))
        })?
    };
    let tcp_shutdown = Arc::new(TcpShutdownSignal::default());
    let incoming = ShutdownAwareTcpIncoming::new(
        TcpListenerStream::new(tokio_listener),
        Arc::clone(&tcp_shutdown),
    );

    let channel_resolver = RemoteTcpChannelResolver::new(Arc::clone(&tcp_shutdown));
    let coord_codec =
        PgSearchPhysicalExtensionCodec::new_remote_coordinator(full_source_views, expr_context);
    let work_mem_bytes = unsafe { (pg_sys::work_mem as usize).saturating_mul(1024) };
    let hash_mem_multiplier = unsafe { pg_sys::hash_mem_multiplier };
    let on_spill: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        leader_spilled.store(true, Ordering::Relaxed);
    });

    let worker_peer_resolver = channel_resolver.clone();
    let worker_codec = coord_codec.clone();
    let worker = Worker::from_session_builder(move |ctx: WorkerQueryContext| {
        let codec = worker_codec.clone();
        let peer_resolver: Arc<dyn ChannelResolver + Send + Sync> =
            Arc::new(worker_peer_resolver.clone());
        let stage_pool = Arc::new(WorkMemMemoryPool::new(work_mem_bytes));
        let runtime_env = build_runtime_env(
            Arc::clone(&stage_pool) as Arc<dyn MemoryPool>,
            Arc::clone(&on_spill),
        );
        async move {
            Ok(ctx
                .builder
                .with_runtime_env(runtime_env)
                .with_distributed_user_codec(codec)
                .with_distributed_channel_resolver(peer_resolver)
                .with_distributed_worker_plan_rewrite_handler(
                    move |ev: WorkerPlanRewriteEvent<'_>| {
                        stage_pool.resize_for_plan(
                            &ev.plan,
                            work_mem_bytes,
                            hash_mem_multiplier,
                            ev.session_config
                                .options()
                                .execution
                                .sort_spill_reservation_bytes,
                        );
                        Ok(WorkerPlanRewriteEventResponse::new(ev.plan))
                    },
                )
                .build())
        }
    })
    .with_base_session_state(worker_base_session_state());

    let local_worker_ctx = worker.to_local_worker_context(coordinator_url.clone());

    let vis_server = CoordinatorVisibilityServer::new(Arc::clone(&vis_state));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = runtime.spawn(async move {
        mpp_grpc_server_builder()
            .add_service(worker.into_worker_server())
            .add_service(vis_server)
            .serve_with_incoming_shutdown(incoming, async move {
                let _ = shutdown_rx.await;
            })
            .await
    });

    let n_participants = budget.participants().as_usize();
    let passthrough_headers =
        RemoteQueryHeader::from_current_backend(&coordinator_url, query_id).to_header_map()?;
    let route_handler = PgSearchRouteTaskHandler::new(
        coordinator_url.clone(),
        remote_urls.clone(),
        budget.leader,
        mutable_source_indices,
    );
    let leader_resolver = channel_resolver.clone();
    let dyn_resolver: Arc<dyn ChannelResolver + Send + Sync> = Arc::new(channel_resolver);
    let cfg = seed
        .copied_config()
        .with_target_partitions(n_participants)
        .with_extension(Arc::new(RemotePlanConfig {
            remote_worker_count: remote_urls.len(),
        }));

    let state_builder = SessionStateBuilder::new_from_existing(seed.state())
        .with_config(cfg)
        .with_distributed_option_extension(DistributedConfig::default())
        .with_distributed_worker_resolver(StaticWorkerResolver::new(
            coordinator_url.clone(),
            remote_urls.clone(),
            budget.leader,
        ))
        .with_distributed_channel_resolver(dyn_resolver)
        .with_distributed_local_worker_context(local_worker_ctx)
        .with_distributed_route_task_handler(route_handler)
        .with_distributed_passthrough_headers(passthrough_headers)?
        .with_distributed_user_codec(coord_codec)
        .with_distributed_desired_task_count_handler(pg_search_scan_desired_task_count)
        .with_distributed_scale_up_leaf_node_handler(pg_search_scan_scale_up_leaf_node)
        .with_distributed_desired_task_count_handler(n_participants)
        .with_distributed_compression(configured_distributed_compression())?
        .with_distributed_broadcast_joins(true)?
        .with_distributed_remote_dynamic_filters(true)?
        .with_distributed_dynamic_filter_collection(true)?
        .with_distributed_metrics_collection(metrics.is_enabled())?
        .with_distributed_planner();
    let exec_ctx = SessionContext::new_with_state(state_builder.build());

    let timing = MppLaunchTiming {
        leader_setup_us: t_setup.elapsed().as_micros() as u64,
        workers: remote_urls.len() as u32,
        remote: true,
        ..Default::default()
    };

    let leader = RemoteMppLeaderState {
        coordinator_url,
        remote_urls,
        budget,
        timing,
        resolver: leader_resolver,
        tcp_shutdown,
        vis_state,
        shutdown_tx: parking_lot::Mutex::new(Some(shutdown_tx)),
        server_task: parking_lot::Mutex::new(Some(server_task)),
        listener_fd_guard: parking_lot::Mutex::new(Some(listener_fd_guard)),
        shutdown_signaled: AtomicBool::new(false),
    };
    Ok((exec_ctx, leader))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_arg_pack_unpack_roundtrip() {
        for (db, idx) in [(0, 0), (16384, 7), (u32::MAX, 127)] {
            let packed = pack_worker_arg(DatabaseOid(db), WorkerIndex(idx));
            assert_eq!(
                unpack_worker_arg(packed),
                (DatabaseOid(db), WorkerIndex(idx))
            );
        }
    }
}
