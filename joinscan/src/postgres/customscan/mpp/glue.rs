// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

//! High-level glue between PostgreSQL parallel-query callbacks and the
//! leader/worker MPP architecture over DSM `AsyncRead`/`AsyncWrite` SPSC rings.
//!
//! The leader-driven launch (`mpp::launch`) calls into this module; the shared-memory layout and
//! SPSC byte rings live in [`super::dsm_stream`] and are reached through these entry points:
//!
//! - [`bg_worker_cap`] / [`sources_and_exprs_allow_parallel`]: parallel-mode and worker-budget
//!   helpers used by [`super::launch::mpp_budget`].
//! - [`estimate_dsm_size`]: mesh-region sizing for the plan-first launch.
//! - [`leader_setup`]: leader-side mesh init, called by `launch_mpp` after the workers spawn.
//!   Returns the leader's [`MppLeaderState`], which carries the [`DsmGrpcChannelResolver`] the
//!   customscan installs on its DataFusion `SessionContext`.
//! - [`worker_setup`]: worker-side mesh attach, called from `run_launched_worker`. Returns the
//!   [`WorkerSession`] carrying the DSM base pointer, owning `dsm_segment`, and `ServerProc`.
//! - [`MppLeaderState::register_streams_on_dsm_detach`] / [`register_worker_streams_on_dsm_detach`]:
//!   `on_dsm_detach` callbacks that synchronize DSM unmap via [`super::dsm_stream::DsmLease`] and
//!   join live `PgTokioRuntime` worker threads via [`PgTokioRuntimeShutdownHandle`] on abnormal
//!   transaction, subtransaction, or process abort while keeping the backend runtime warm after a
//!   clean [`shutdown_mpp_scan`] or [`teardown_mpp_scan`].

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use arrow_array::RecordBatch;
use datafusion::execution::TaskContext;
use datafusion::physical_plan::{ExecutionPlan, SendableRecordBatchStream};
use datafusion_distributed::{DistributedExec, NetworkBoundaryExt};
use pgrx::pg_sys;

use crate::parallel_worker::builder::ParallelProcessFinish;
use crate::postgres::customscan::mpp::dsm_stream::{
    DsmAsyncStream, DsmLeaderShutdownHandle, DsmWorkerDetachHandle, DsmWorkerShutdownWatcher,
    ServerProc, assign_wakeup_slots, build_leader_streams, init_dsm_mesh,
};
use crate::postgres::customscan::mpp::interrupt::{
    PgTokioRuntime, PgTokioRuntimeShutdownHandle, cancel_pending,
};
use crate::postgres::customscan::mpp::remote_worker::RemoteMppLeaderState;
use crate::postgres::customscan::mpp::wakeup::{WakeupDispatcher, WakeupSlotReservation};
use crate::postgres::customscan::mpp::worker::DsmGrpcChannelResolver;

pub use ::scan::postgres::customscan::mpp::glue::*;

type LeaderServerTask = tokio::task::JoinHandle<std::result::Result<(), tonic::transport::Error>>;

/// Incoming DSM server streams and shutdown watcher for `ServerProc(0)` when the leader
/// participates in executing stage tasks (`parallel_leader_participation = on`).
pub struct LeaderServerStreams {
    pub incoming_server_streams: Vec<DsmAsyncStream>,
    pub shutdown_watcher: DsmWorkerShutdownWatcher,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LeaderSessionStage {
    Running = 0,
    ShutdownSignaled = 1,
    TornDown = 2,
}

/// Leader session handle holding the gRPC channel resolver, DSM shutdown handle, wakeup slot
/// reservation, and optional in-process Tonic `Worker` server task.
pub struct LeaderSession {
    pub resolver: Arc<DsmGrpcChannelResolver>,
    pub shutdown_handle: DsmLeaderShutdownHandle,
    pub wakeup_reservation: Arc<WakeupSlotReservation>,
    server_task: parking_lot::Mutex<Option<LeaderServerTask>>,
    stage: AtomicU8,
}

impl LeaderSession {
    pub fn install_server_task(&self, task: LeaderServerTask) {
        let prev = self.server_task.lock().replace(task);
        debug_assert!(
            prev.is_none(),
            "leader server task installed more than once"
        );
    }

    pub fn take_server_task(&self) -> Option<LeaderServerTask> {
        self.server_task.lock().take()
    }

    fn abort_server_task(&self) {
        if let Some(task) = self.take_server_task() {
            task.abort();
        }
    }

    /// Signal workers (and any leader server task) to shut down their Tonic servers and close all
    /// leader-side outbound DSM streams. Idempotent across `shutdown_custom_scan`,
    /// `end_custom_scan`, and `on_dsm_detach`.
    pub fn shutdown(&self) {
        self.stage
            .fetch_max(LeaderSessionStage::ShutdownSignaled as u8, Ordering::AcqRel);
        self.shutdown_handle.signal_shutdown();
        self.resolver.close_all();
    }

    fn is_shutdown_signaled(&self) -> bool {
        self.stage.load(Ordering::Acquire) >= LeaderSessionStage::ShutdownSignaled as u8
    }

    fn mark_torn_down(&self) {
        self.stage
            .store(LeaderSessionStage::TornDown as u8, Ordering::Release);
    }

    fn is_torn_down(&self) -> bool {
        self.stage.load(Ordering::Acquire) == LeaderSessionStage::TornDown as u8
    }
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because `shutdown()` only flips atomic
// ring flags and detaches the `WakeupDispatcher` from the reusable `PgTokioRuntime` without
// calling into Postgres FFI, and must run when a subtransaction or query error drops the scan
// state without calling `shutdown_custom_scan` or `end_custom_scan`.
impl Drop for LeaderSession {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(task) = self.server_task.get_mut().take() {
            task.abort();
        }
    }
}

/// Worker session handle pointing to the initialized DSM mesh, its owning `dsm_segment`, and this
/// worker's `ServerProc`.
pub struct WorkerSession {
    pub dsm_base: *mut u8,
    pub dsm_seg: *mut pg_sys::dsm_segment,
    pub worker_proc: ServerProc,
}

/// Returned to the leader from [`leader_setup`]. The customscan stashes this on its execution
/// state and consults it during `exec_custom_scan`.
pub struct MppLeaderState {
    /// Active leader session handle holding the gRPC channel resolver and DSM shutdown handle.
    pub session: Arc<LeaderSession>,
    /// Incoming server streams for `ServerProc(0)` when `leader_participation.is_participating()`,
    /// consumed by `build_mpp_exec_context` before execution starts.
    pub server_streams: Option<LeaderServerStreams>,
    /// Number of attached parallel background workers (`1..=W`) in this mesh.
    pub bg_workers: BgWorkerCount,
    /// Leader participation mode captured when this MPP launch was planned and initialized.
    pub leader_participation: LeaderParticipation,
    /// The builder handle owning the launched background workers. The leader controls the launch,
    /// so it owns the teardown too: `shutdown_custom_scan` takes this and calls `wait_for_finish`
    /// to join the workers and destroy the parallel context. `None` until `launch` installs it on
    /// the success path, and again after that teardown.
    pub finish: Option<crate::parallel_worker::builder::ParallelProcessFinish>,
    /// Per-phase launch timing the leader fills in as it commits, for `EXPLAIN ANALYZE`.
    pub timing: MppLaunchTiming,
}

/// Runtime MPP lifecycle for a single `CustomScanState` across its `ExecutorRun` (including
/// `ReScanCustomScan` iterations).
#[derive(Default)]
pub enum MppLifecycle {
    /// Serial execution: plan-time ineligible (`!parallel_mode_ok`), a `launch_mpp` attempt fell
    /// back to serial, or `EndCustomScan` tore down the scan. Once `Disabled`, rescans in the same
    /// `ExecutorRun` stay serial without retrying worker launch.
    #[default]
    Disabled,
    /// Eligible to attempt MPP on the next initial tuple pull (`exec_custom_scan` or after a
    /// rescan of an `Active` launch).
    Eligible,
    /// Active distributed execution holding the leader's DSM mesh and worker handles.
    Active(Box<MppLeaderState>),
    /// Active remote TCP MPP execution holding the coordinator's ephemeral TCP server handle.
    RemoteActive(Box<RemoteMppLeaderState>),
}

impl MppLifecycle {
    pub fn from_plan(parallel_mode_ok: bool) -> Self {
        if parallel_mode_ok {
            Self::Eligible
        } else {
            Self::Disabled
        }
    }

    pub fn active(leader: MppLeaderState) -> Self {
        Self::Active(Box::new(leader))
    }

    pub fn remote_active(leader: RemoteMppLeaderState) -> Self {
        Self::RemoteActive(Box::new(leader))
    }

    pub fn is_eligible(&self) -> bool {
        matches!(self, Self::Eligible)
    }

    pub fn is_active(&self) -> bool {
        matches!(self, Self::Active(_) | Self::RemoteActive(_))
    }

    pub fn as_leader(&self) -> Option<&MppLeaderState> {
        match self {
            Self::Active(leader) => Some(leader),
            Self::RemoteActive(_) | Self::Disabled | Self::Eligible => None,
        }
    }

    pub fn as_leader_mut(&mut self) -> Option<&mut MppLeaderState> {
        match self {
            Self::Active(leader) => Some(leader),
            Self::RemoteActive(_) | Self::Disabled | Self::Eligible => None,
        }
    }

    pub fn as_remote_leader(&self) -> Option<&RemoteMppLeaderState> {
        match self {
            Self::RemoteActive(leader) => Some(leader),
            Self::Active(_) | Self::Disabled | Self::Eligible => None,
        }
    }
}

/// Whether [`teardown_mpp_scan`] is resetting for `ReScanCustomScan` or ending at `EndCustomScan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MppTeardown {
    /// Transition an `Active` scan back to [`MppLifecycle::Eligible`] so the next rescan launches
    /// workers again, while preserving [`MppLifecycle::Disabled`] after a serial fallback.
    Rescan,
    /// Permanently transition to [`MppLifecycle::Disabled`].
    EndScan,
}

/// Initialize the leader's DSM SPSC ring mesh using a pre-reserved [`WakeupSlotReservation`] and
/// build its [`MppLeaderState`]. Called by [`crate::postgres::customscan::mpp::launch`] on a
/// builder-allocated region.
///
/// # Safety
/// - `coordinate` must point to a DSM byte region of at least `estimate_dsm_size(bg_workers)`
///   bytes.
/// - `bg_workers` (`>= 1`) must not exceed the background worker count passed to
///   [`estimate_dsm_size`] for this region. A short launch may use fewer workers than the
///   preallocated region was sized for.
pub unsafe fn leader_setup(
    coordinate: *mut c_void,
    bg_workers: BgWorkerCount,
    leader_participation: LeaderParticipation,
    wakeup_reservation: WakeupSlotReservation,
) -> Result<MppLeaderState, String> {
    // `mpp_trace` reads a pgrx GucSetting, which requires the backend thread. Safe here
    // because this runs synchronously on the leader backend from `launch_mpp`.
    let t_setup = crate::gucs::mpp_trace().then(std::time::Instant::now);
    let base = coordinate as *mut u8;
    let n_procs = bg_workers.mesh_procs();
    let slots = wakeup_reservation.slots();
    let Some(&leader_slot) = slots.first() else {
        return Err("mpp: wakeup reservation is empty".into());
    };
    unsafe {
        init_dsm_mesh(base, n_procs, spsc_ring_capacity(bg_workers)?)?;
        assign_wakeup_slots(base, &slots)?;
    }
    let dispatcher = WakeupDispatcher::new(leader_slot);
    let leader_streams = unsafe { build_leader_streams(base, &dispatcher)? };
    let server_streams = if leader_participation.is_participating() {
        Some(LeaderServerStreams {
            incoming_server_streams: leader_streams.incoming_server_streams,
            shutdown_watcher: leader_streams.shutdown_watcher,
        })
    } else {
        // When `parallel_leader_participation = off`, no worker routes requests to `ServerProc(0)`.
        // Dropping `incoming_server_streams` immediately closes those rings and decrements
        // `active_streams` to track only the outbound client streams.
        drop(leader_streams.incoming_server_streams);
        drop(leader_streams.shutdown_watcher);
        None
    };
    let resolver = Arc::new(DsmGrpcChannelResolver::new(
        bg_workers,
        dispatcher,
        leader_streams.client_streams,
    ));
    if let Some(t) = t_setup {
        pgrx::warning!(
            "mpp trace: leader_setup (ring create + self attach) took {:.3} ms",
            t.elapsed().as_secs_f64() * 1000.0
        );
    }
    Ok(MppLeaderState {
        session: Arc::new(LeaderSession {
            resolver,
            shutdown_handle: leader_streams.shutdown_handle,
            wakeup_reservation: Arc::new(wakeup_reservation),
            server_task: parking_lot::Mutex::new(None),
            stage: AtomicU8::new(LeaderSessionStage::Running as u8),
        }),
        server_streams,
        bg_workers,
        leader_participation,
        finish: None,
        timing: MppLaunchTiming::default(),
    })
}

struct LeaderDsmDetachArg {
    session: Arc<LeaderSession>,
    runtime_shutdown: PgTokioRuntimeShutdownHandle,
}

#[pgrx::pg_guard]
unsafe extern "C-unwind" fn mark_dsm_detached_on_dsm_detach(
    _seg: *mut pg_sys::dsm_segment,
    arg: pg_sys::Datum,
) {
    let detach_arg = unsafe { Box::from_raw(arg.cast_mut_ptr::<LeaderDsmDetachArg>()) };
    let clean_teardown = detach_arg.session.is_torn_down();
    if !clean_teardown {
        // Abnormal detach (`AbortTransaction` / `AtEOXact_Parallel`, `AtEOSubXact_Parallel`, or
        // `proc_exit`): signal mesh shutdown and abort `server_task` while the DSM segment is
        // still mapped, detach `DsmLease` so in-flight ring copies finish, and join all
        // `PgTokioRuntime` worker threads before releasing wakeup slots or returning to `munmap`.
        detach_arg.session.shutdown();
        detach_arg.session.abort_server_task();
    }
    detach_arg.session.shutdown_handle.lease().detach();
    if !clean_teardown {
        detach_arg.runtime_shutdown.shutdown_workers();
    }
    detach_arg.session.wakeup_reservation.release();
}

impl MppLeaderState {
    /// Register an `on_dsm_detach` callback that detaches all leader DSM streams, joins
    /// `PgTokioRuntime` worker threads if not cleanly torn down via [`shutdown_mpp_scan`] or
    /// [`teardown_mpp_scan`], and releases the query's reserved wakeup slots before the DSM segment
    /// unmaps.
    ///
    /// # Safety
    /// `seg` must be the live DSM segment that owns the ring memory.
    pub unsafe fn register_streams_on_dsm_detach(
        &self,
        seg: *mut pg_sys::dsm_segment,
        runtime_shutdown: PgTokioRuntimeShutdownHandle,
    ) {
        let detach_arg = Box::into_raw(Box::new(LeaderDsmDetachArg {
            session: Arc::clone(&self.session),
            runtime_shutdown,
        }));
        unsafe {
            pg_sys::on_dsm_detach(
                seg,
                Some(mark_dsm_detached_on_dsm_detach),
                pg_sys::Datum::from(detach_arg as *mut c_void),
            );
        }
    }
}

struct WorkerDsmDetachArg {
    detach_handle: DsmWorkerDetachHandle,
    peer_resolver: Arc<DsmGrpcChannelResolver>,
    runtime_shutdown: PgTokioRuntimeShutdownHandle,
}

#[pgrx::pg_guard]
unsafe extern "C-unwind" fn detach_worker_streams_on_dsm_detach(
    _seg: *mut pg_sys::dsm_segment,
    arg: pg_sys::Datum,
) {
    let detach_arg = unsafe { Box::from_raw(arg.cast_mut_ptr::<WorkerDsmDetachArg>()) };
    detach_arg.detach_handle.close_worker_rings();
    detach_arg.peer_resolver.close_all();
    detach_arg.detach_handle.lease().detach();
    detach_arg.runtime_shutdown.shutdown_workers();
}

/// Register an `on_dsm_detach` callback on `seg` (when non-null) that closes all SPSC rings in the
/// mesh owned by this worker, wakes any sleeping peers, detaches the worker's
/// [`super::dsm_stream::DsmLease`], and joins any live `PgTokioRuntime` worker threads immediately
/// before the DSM segment unmaps.
///
/// # Safety
/// If `seg` is non-null, it must be the live DSM segment that owns the ring memory referenced by
/// `detach_handle`.
pub unsafe fn register_worker_streams_on_dsm_detach(
    seg: *mut pg_sys::dsm_segment,
    detach_handle: DsmWorkerDetachHandle,
    peer_resolver: Arc<DsmGrpcChannelResolver>,
    runtime_shutdown: PgTokioRuntimeShutdownHandle,
) {
    if seg.is_null() {
        return;
    }
    let arg_ptr = Box::into_raw(Box::new(WorkerDsmDetachArg {
        detach_handle,
        peer_resolver,
        runtime_shutdown,
    }));
    unsafe {
        pg_sys::on_dsm_detach(
            seg,
            Some(detach_worker_streams_on_dsm_detach),
            pg_sys::Datum::from(arg_ptr as *mut c_void),
        );
    }
}

/// Body of worker attach in `launch::run_launched_worker`.
///
/// # Safety
/// `coordinate` must be the DSM region pointer PG supplied, and `dsm_seg` must be the owning
/// `dsm_segment` (or null in standalone tests).
pub unsafe fn worker_setup(
    coordinate: *mut c_void,
    dsm_seg: *mut pg_sys::dsm_segment,
    worker_number: i32,
) -> Result<WorkerSession, String> {
    if worker_number < 0 {
        return Err("mpp: worker_number < 0".into());
    }
    // Leader is `proc_idx = 0`, workers are `1..n_procs`. Worker N maps from PG's
    // `ParallelWorkerNumber = N` to `proc_idx = N + 1`.
    let proc_idx = (worker_number as u32) + 1;
    Ok(WorkerSession {
        dsm_base: coordinate as *mut u8,
        dsm_seg,
        worker_proc: ServerProc(proc_idx),
    })
}

/// One producer stage discovered in a distributed physical plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageEntry {
    pub task_count: usize,
}

/// Enumerate every producer stage in `root`.
pub(crate) fn collect_stages(root: &Arc<dyn ExecutionPlan>) -> Vec<StageEntry> {
    let mut out = Vec::new();
    walk_stages(root, &mut out);
    out
}

fn walk_stages(plan: &Arc<dyn ExecutionPlan>, out: &mut Vec<StageEntry>) {
    if let Some(nb) = plan.as_ref().as_network_boundary() {
        let stage = nb.input_stage();
        if let Some(stage_plan) = stage.local_plan() {
            out.push(StageEntry {
                task_count: stage.task_count(),
            });
            walk_stages(stage_plan, out);
        }
        return;
    }
    for child in plan.children() {
        walk_stages(child, out);
    }
}

/// Largest producer-stage task count, or 0 when the plan has no network boundaries (#5667).
pub(crate) fn max_producer_task_count(stages: &[StageEntry]) -> usize {
    stages
        .iter()
        .map(|stage| stage.task_count)
        .max()
        .unwrap_or(0)
}

/// True when discovered stages have enough producer tasks (`>= 2`) for MPP to launch (#5784).
pub(crate) fn stages_have_data_parallelism(stages: &[StageEntry]) -> bool {
    max_producer_task_count(stages) >= 2
}

/// Convenience wrapper over [`stages_have_data_parallelism`] for a finished physical plan.
pub(crate) fn mpp_plan_has_data_parallelism(plan: &Arc<dyn ExecutionPlan>) -> bool {
    stages_have_data_parallelism(&collect_stages(plan))
}

/// Wait briefly for worker `TaskMetrics` to arrive over `coordinator_channel` (after the leader
/// stream has been dropped, triggering `EndStreamNotifier`), then signal all background workers
/// (and any participating leader `ServerProc(0)` server task) to shut down their Tonic servers and
/// close all leader DSM streams.
pub fn finish_leader_execution(
    runtime: Option<&PgTokioRuntime>,
    plan: Option<&Arc<dyn ExecutionPlan>>,
    leader: &MppLeaderState,
) {
    if !leader.session.is_shutdown_signaled()
        && let (Some(rt), Some(plan)) = (runtime, plan)
        && let Some(dist) = plan.downcast_ref::<DistributedExec>()
        && !cancel_pending()
        && rt.is_running()
    {
        let _ = rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_millis(250),
                dist.wait_for_metrics(),
            )
            .await
        });
    }
    leader.session.shutdown();
    let server_task = leader.session.take_server_task();
    if let Some(rt) = runtime {
        if cancel_pending() {
            if let Some(task) = server_task {
                task.abort();
            }
            rt.shutdown_workers();
        } else {
            if let Some(task) = server_task {
                if rt.is_running() {
                    let abort_handle = task.abort_handle();
                    if rt
                        .block_on(async {
                            tokio::time::timeout(std::time::Duration::from_millis(250), task).await
                        })
                        .is_err()
                    {
                        abort_handle.abort();
                    }
                } else {
                    task.abort();
                }
            }
            rt.quiesce_tasks();
            if leader.session.shutdown_handle.active_streams() > 0 {
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
                while leader.session.shutdown_handle.active_streams() > 0
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_micros(50));
                }
                if leader.session.shutdown_handle.active_streams() > 0 {
                    rt.shutdown_workers();
                }
            }
        }
    } else if let Some(task) = server_task {
        task.abort();
    }
    debug_assert_eq!(
        leader.session.shutdown_handle.active_streams(),
        0,
        "all leader DsmAsyncStreams must be dropped before DSM detach"
    );
}

/// Whether any backend (leader or a worker) spilled a DataFusion operator to disk this query.
/// Reads the `ParallelScanState` slot the leader populated at launch.
fn mpp_did_spill(finish: &ParallelProcessFinish) -> bool {
    match finish
        .state_manager()
        .slice_mut::<u8>(crate::postgres::customscan::mpp::launch::SCAN_IDX)
    {
        Ok(Some(s)) => unsafe {
            (*(s.as_mut_ptr() as *mut crate::postgres::ParallelScanState)).did_spill()
        },
        _ => {
            // Structurally shouldn't happen: both launch-time readers of this same slot
            // (`launch.rs`) treat a missing/wrong-typed region as fatal. Debug-only here
            // because this runs at shutdown, after the query's results already exist;
            // erroring out of teardown for an advisory warning is worse than just not
            // warning. Release builds fall through to `false`: a genuine DSM bug would
            // surface elsewhere (or in debug/regress builds here) rather than only here.
            debug_assert!(false, "mpp: parallel scan state missing at shutdown");
            false
        }
    }
}

/// Marks `session` cleanly torn down, joins the background workers, records their DSM spill flag
/// in `spilled`, and destroys the parallel context. `wait_for_finish` also exits parallel mode.
fn finish_parallel_context(
    mut finish: ParallelProcessFinish,
    session: &LeaderSession,
    spilled: &AtomicBool,
) {
    // Every leader stream and task has already been dropped and quiesced by
    // `finish_leader_execution`, so `mark_dsm_detached_on_dsm_detach` inside `wait_for_finish` can
    // keep the backend's `PgTokioRuntime` worker pool warm for subsequent queries.
    session.mark_torn_down();
    // Join first: a producer can still spill while it winds down, and the join is what orders
    // its store before this load. `recv` is idempotent, so the one inside `wait_for_finish`
    // returns at once.
    let _ = finish.recv();
    if mpp_did_spill(&finish) {
        spilled.store(true, Ordering::Relaxed);
    }
    finish.wait_for_finish();
}

/// Emits the spill warning, once per scan node per `ExecutorRun`. `spilled` includes a worker's
/// spill only after `finish_parallel_context`, so call this after it.
fn warn_if_spilled(spilled: &AtomicBool) {
    if spilled.load(Ordering::Relaxed) {
        pgrx::warning!(
            "query exceeded work_mem and spilled to disk; consider raising work_mem \
             for better performance (paradedb.spill_to_disk allowed it to complete \
             instead of erroring)"
        );
    }
}

/// Wait briefly for worker `TaskMetrics` to arrive over `coordinator_channel` (folding any
/// remote spill metrics into `spilled`), then shut down the coordinator's ephemeral TCP `Worker`
/// and `CoordinatorVisibilityService` server, quiesce the backend's `PgTokioRuntime`, and release
/// the listener's PostgreSQL external VFD slot.
pub fn finish_remote_leader_execution(
    runtime: Option<&PgTokioRuntime>,
    plan: Option<&Arc<dyn ExecutionPlan>>,
    leader: &RemoteMppLeaderState,
    spilled: &AtomicBool,
) {
    if !leader.is_shutdown_signaled()
        && let (Some(rt), Some(plan)) = (runtime, plan)
        && let Some(dist) = plan.downcast_ref::<DistributedExec>()
        && !cancel_pending()
        && rt.is_running()
        && let Ok(Some(metrics_map)) = rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_millis(250),
                dist.wait_for_metrics(),
            )
            .await
        })
    {
        for task_metrics in metrics_map.values() {
            if task_metrics
                .task_metrics
                .sum_by_name(
                    crate::postgres::customscan::mpp::remote_worker::PARADEDB_SPILLED_METRIC,
                )
                .is_some_and(|v| v.as_usize() > 0)
            {
                spilled.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
    leader.signal_shutdown();
    let server_task = leader.take_server_task();
    if let Some(rt) = runtime {
        if cancel_pending() {
            leader.force_close_sockets();
            if let Some(task) = server_task {
                task.abort();
            }
            rt.shutdown_workers();
        } else {
            if let Some(mut task) = server_task {
                if rt.is_running() {
                    let abort_handle = task.abort_handle();
                    // Allow a brief graceful HTTP/2 GOAWAY window; if early-LIMIT workers still
                    // hold open connections, forcibly close coordinator sockets so detached Tonic
                    // `serve_connection` tasks unwind immediately instead of stalling
                    // `quiesce_tasks()` until its 5s deadline.
                    let graceful = rt.block_on(async {
                        tokio::time::timeout(std::time::Duration::from_millis(25), &mut task).await
                    });
                    if graceful.is_err() {
                        leader.force_close_sockets();
                        if rt
                            .block_on(async {
                                tokio::time::timeout(std::time::Duration::from_millis(250), task)
                                    .await
                            })
                            .is_err()
                        {
                            abort_handle.abort();
                        }
                    }
                } else {
                    leader.force_close_sockets();
                    task.abort();
                }
            }
            // Also terminate any lingering outbound HTTP/2 client connection drivers before
            // quiescing `PgTokioRuntime`.
            leader.force_close_sockets();
            rt.quiesce_tasks();
        }
    } else {
        leader.force_close_sockets();
        if let Some(task) = server_task {
            task.abort();
        }
    }
    leader.release_listener_fd();
}

/// Shared `ShutdownCustomScan` step for `JoinScan` and `AggregateScan`. Postgres also calls it at
/// the end of every partial `ExecutePlan` (each `FETCH` of a cursor, each batch of a PL/pgSQL `FOR`
/// loop) and then resumes the scan, so a serial scan keeps its `stream` until `EndCustomScan` or
/// `ReScanCustomScan` tears it down. An MPP launch drops `stream` (triggering `EndStreamNotifier`
/// on `DistributedExec` so `c2w_stream` closes and workers flush their final `TaskMetrics`), shuts
/// down the leader session, and joins the background workers so their metrics land before
/// `EXPLAIN ANALYZE` renders. It then destroys the parallel context, as `ExecShutdownGather` does.
/// Either way, emits the spill warning if any operator spilled.
pub fn shutdown_mpp_scan(
    stream: &mut Option<SendableRecordBatchStream>,
    runtime: Option<&PgTokioRuntime>,
    physical_plan: Option<&Arc<dyn ExecutionPlan>>,
    mpp: &mut MppLifecycle,
    spilled: &AtomicBool,
) {
    if let Some(leader) = mpp.as_leader() {
        *stream = None;
        finish_leader_execution(runtime, physical_plan, leader);
    } else if let Some(remote_leader) = mpp.as_remote_leader() {
        *stream = None;
        finish_remote_leader_execution(runtime, physical_plan, remote_leader, spilled);
    }
    // The backend must leave parallel mode before `ExecutorRun` returns. PostgreSQL applies a
    // configuration reload between protocol messages, and that fails in parallel mode.
    if let Some(leader) = mpp.as_leader_mut()
        && let Some(finish) = leader.finish.take()
    {
        finish_parallel_context(finish, &leader.session, spilled);
    }
    warn_if_spilled(spilled);
}

/// Shared `EndCustomScan` and `ReScanCustomScan` teardown for `JoinScan` and `AggregateScan`:
/// drops `stream`, shuts down the leader session (or quiesces serial tasks), transitions `mpp`
/// according to `teardown`, clears `current_batch`, `physical_plan`, `physical_task_ctx`, and
/// `runtime` before the DSM is destroyed, and joins and destroys the parallel worker context while
/// folding any worker spill flag into `spilled`. The parallel context still exists here only if
/// `shutdown_mpp_scan` did not run for this launch, for example on a rescan in the middle of a
/// scan.
#[allow(clippy::too_many_arguments)]
pub fn teardown_mpp_scan(
    stream: &mut Option<SendableRecordBatchStream>,
    current_batch: &mut Option<RecordBatch>,
    physical_plan: &mut Option<Arc<dyn ExecutionPlan>>,
    physical_task_ctx: &mut Option<Arc<TaskContext>>,
    runtime: &mut Option<PgTokioRuntime>,
    mpp: &mut MppLifecycle,
    spilled: &AtomicBool,
    teardown: MppTeardown,
) {
    *stream = None;
    if let Some(leader) = mpp.as_leader() {
        finish_leader_execution(runtime.as_ref(), physical_plan.as_ref(), leader);
    } else if let Some(remote_leader) = mpp.as_remote_leader() {
        finish_remote_leader_execution(
            runtime.as_ref(),
            physical_plan.as_ref(),
            remote_leader,
            spilled,
        );
    } else if let Some(rt) = runtime.as_ref() {
        rt.quiesce_tasks();
    }
    let next_state = match (&*mpp, teardown) {
        (
            MppLifecycle::Active(_) | MppLifecycle::RemoteActive(_) | MppLifecycle::Eligible,
            MppTeardown::Rescan,
        ) => MppLifecycle::Eligible,
        (MppLifecycle::Disabled, MppTeardown::Rescan) | (_, MppTeardown::EndScan) => {
            MppLifecycle::Disabled
        }
    };
    let finish = match std::mem::replace(mpp, next_state) {
        MppLifecycle::Active(mut leader) => leader
            .finish
            .take()
            .map(|finish| (finish, Arc::clone(&leader.session))),
        MppLifecycle::RemoteActive(_) | MppLifecycle::Disabled | MppLifecycle::Eligible => None,
    };
    // Drop order: the physical plan and session hold DSM stream references, so both must go before
    // the DSM is destroyed below, and the stream/plan must go before the runtime.
    *current_batch = None;
    *physical_plan = None;
    *physical_task_ctx = None;
    *runtime = None;
    if let Some((finish, session)) = finish {
        finish_parallel_context(finish, &session, spilled);
    }
}

/// The executed plan rewritten for EXPLAIN ANALYZE by [`merge_worker_metrics`].
pub struct MergedPlan {
    pub plan: Arc<dyn ExecutionPlan>,
    /// Why the plan shows its worker scans' dynamic filters as `empty`, if rewriting it with the
    /// filters the workers reported failed. The plan still has the worker metrics.
    pub dynamic_filter_error: Option<String>,
}

/// Rewrite the executed plan with the dynamic filters its tasks reported (when `task_ctx`, the
/// context it executed with, is given), then with the worker metrics collected in
/// `DistributedExec.metrics_store`. `datafusion-distributed` requires that order. Both read what
/// the tasks already reported, so they are safe at EXPLAIN-render time, after the DSM is gone.
///
/// Returns `None` if the metrics could not be merged.
pub fn merge_worker_metrics(
    plan: &Arc<dyn ExecutionPlan>,
    task_ctx: Option<&Arc<TaskContext>>,
) -> Option<MergedPlan> {
    plan.downcast_ref::<DistributedExec>()?;
    let runtime = PgTokioRuntime::new().ok()?;
    runtime
        .block_on(async {
            tokio::time::timeout(std::time::Duration::from_millis(250), async {
                let (plan, dynamic_filter_error) = match task_ctx {
                    Some(task_ctx) => {
                        match datafusion_distributed::rewrite_distributed_plan_with_dynamic_filters(
                            Arc::clone(plan),
                            task_ctx,
                        )
                        .await
                        {
                            Ok(rewritten) => (rewritten, None),
                            Err(e) => (Arc::clone(plan), Some(e.to_string())),
                        }
                    }
                    None => (Arc::clone(plan), None),
                };
                let plan = datafusion_distributed::rewrite_distributed_plan_with_metrics(
                    plan,
                    datafusion_distributed::DistributedMetricsFormat::PerTask,
                )
                .await?;
                Ok::<_, datafusion::error::DataFusionError>(MergedPlan {
                    plan,
                    dynamic_filter_error,
                })
            })
            .await
        })
        .ok()?
        .ok()
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::postgres::customscan::mpp::dsm_stream::dsm_region_bytes;
    use crate::postgres::customscan::mpp::wakeup::reserve_wakeup_slots;
    use pgrx::pg_test;

    unsafe fn leader_setup_for_test(
        coordinate: *mut c_void,
        bg_workers: BgWorkerCount,
        leader_participation: LeaderParticipation,
    ) -> Result<MppLeaderState, String> {
        let n_procs = bg_workers.mesh_procs() as usize;
        let reservation = reserve_wakeup_slots(n_procs).ok_or_else(|| {
            format!("mpp: failed to reserve {n_procs} wakeup slots from pre-allocated pool")
        })?;
        unsafe { leader_setup(coordinate, bg_workers, leader_participation, reservation) }
    }

    #[pg_test]
    fn mesh_can_use_fewer_processes_than_its_reserved_region() {
        // `launch_mpp` must allocate DSM before PostgreSQL tells it how many workers actually
        // attached. Pin the transport contract that lets a short launch initialize its smaller
        // logical mesh in the region reserved for the requested width, including `BgWorkerCount(1)`
        // and across power-of-two rounding boundaries.
        for (requested_bg, launched_bg) in [(5, 3), (5, 4), (3, 2), (2, 1), (1, 1)] {
            let requested = BgWorkerCount::new(requested_bg);
            let launched = BgWorkerCount::new(launched_bg);
            let region_bytes = estimate_dsm_size(requested).unwrap();
            assert!(
                region_bytes
                    >= dsm_region_bytes(
                        launched.mesh_procs(),
                        spsc_ring_capacity(launched).unwrap()
                    )
                    .unwrap()
            );
            for leader_mode in [
                LeaderParticipation::CoordinatorOnly,
                LeaderParticipation::Participating,
            ] {
                let mut region = vec![0_u64; region_bytes.div_ceil(std::mem::size_of::<u64>())];
                let state = unsafe {
                    leader_setup_for_test(region.as_mut_ptr().cast(), launched, leader_mode)
                        .unwrap()
                };
                assert_eq!(state.session.resolver.bg_workers(), launched);
                assert_eq!(
                    state.server_streams.is_some(),
                    leader_mode.is_participating()
                );
            }
        }
    }

    #[pg_test]
    fn dsm_detach_marks_handle_detached_and_stops_untorn_down_runtime() {
        let bg = BgWorkerCount::new(2);
        let region_bytes = estimate_dsm_size(bg).unwrap();
        let mut region = vec![0_u64; region_bytes.div_ceil(std::mem::size_of::<u64>())];
        let state = unsafe {
            leader_setup_for_test(
                region.as_mut_ptr().cast(),
                bg,
                LeaderParticipation::CoordinatorOnly,
            )
            .unwrap()
        };
        let rt = PgTokioRuntime::new().unwrap();
        let detach_arg = Box::into_raw(Box::new(LeaderDsmDetachArg {
            session: Arc::clone(&state.session),
            runtime_shutdown: rt.shutdown_handle(),
        }));
        unsafe {
            mark_dsm_detached_on_dsm_detach(
                std::ptr::null_mut(),
                pg_sys::Datum::from(detach_arg as *mut c_void),
            );
        }
        assert!(state.session.shutdown_handle.lease().is_detached());
        assert!(state.session.is_shutdown_signaled());
        assert!(!rt.is_running());
        assert!(state.session.wakeup_reservation.slots().is_empty());
    }

    #[test]
    fn boundary_free_plan_yields_no_stages() {
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::physical_plan::empty::EmptyExec;

        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int32, false)]));
        let plan: Arc<dyn ExecutionPlan> = Arc::new(EmptyExec::new(schema));
        let out = collect_stages(&plan);
        assert!(out.is_empty());
        assert_eq!(max_producer_task_count(&out), 0);
        assert!(!mpp_plan_has_data_parallelism(&plan));
    }
}
