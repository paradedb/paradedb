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
#![allow(clippy::not_unsafe_ptr_arg_deref)]

//! Parallel-aware BaseScan: DSM attach hooks and the process-local handle to
//! shared work assignment / telemetry IPC.

use std::cell::RefCell;
use std::mem::DropGuard;
use std::os::raw::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;

use crate::index::mvcc::SegmentPins;
use crate::index::reader::io_stats::Trace;
use crate::postgres::customscan::basescan::BaseScan;
use crate::postgres::customscan::basescan::scan_state::BaseScanState;
use crate::postgres::customscan::basescan::telemetry::ScanTelemetry;
use crate::postgres::customscan::builders::custom_state::CustomScanStateWrapper;
use crate::postgres::customscan::dsm::ParallelQueryCapable;
use crate::postgres::customscan::mpp::interrupt::PgTokioRuntimeShutdownHandle;
use crate::postgres::{ParallelScanArgs, ParallelScanState};

use pgrx::pg_sys::{self, Size, dsa_area, shm_toc};

/// Role of this backend in a parallel-aware scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParallelRole {
    Leader,
    Worker,
}

/// Handle to parallel-aware DSM: work assignment (segment checkout, thresholds,
/// agg rendezvous) plus telemetry publish/collect for EXPLAIN.
#[derive(Debug, Clone, Copy)]
pub struct ParallelScanHandle {
    dsm: NonNull<ParallelScanState>,
    role: ParallelRole,
}

impl ParallelScanHandle {
    /// # Safety
    /// `dsm` must point at a live [`ParallelScanState`] in DSM for the duration
    /// of this handle's use.
    pub unsafe fn new(dsm: *mut ParallelScanState, role: ParallelRole) -> Self {
        Self {
            dsm: NonNull::new(dsm).expect("ParallelScanState pointer must be non-null"),
            role,
        }
    }

    pub fn role(&self) -> ParallelRole {
        self.role
    }

    pub fn is_leader(&self) -> bool {
        self.role == ParallelRole::Leader
    }

    pub fn dsm_ptr(&self) -> *mut ParallelScanState {
        self.dsm.as_ptr()
    }

    /// Worker Shutdown: publish local vector statistics into DSM.
    pub fn publish_telemetry(&self, local: &ScanTelemetry, trace: Option<&Trace>) {
        debug_assert_eq!(self.role, ParallelRole::Worker);
        let dsm = unsafe { &mut *self.dsm.as_ptr() };
        dsm.publish_segment_info(&local.vector_stats().published_entries());
        if let Some(trace) = trace {
            let hits = trace.shared_hits();
            let _lock = dsm.acquire_mutex();
            dsm.worker_buffer_hits.merge(hits);
        }
    }

    /// Leader Shutdown: snapshot explain metadata and add the workers' vector statistics to
    /// local.
    pub fn finalize_explain(&self, local: &mut ScanTelemetry) {
        debug_assert_eq!(self.role, ParallelRole::Leader);
        let dsm = unsafe { &mut *self.dsm.as_ptr() };
        let explain_data = dsm.explain_data();
        local.add_published_vector_stats(dsm.take_segment_info());
        local.set_parallel_explain(explain_data);
    }

    pub(crate) fn finalize_buffer_hits(&self, trace: &Trace) {
        let dsm = unsafe { &mut *self.dsm.as_ptr() };
        trace.merge_hits(std::mem::take(&mut dsm.worker_buffer_hits));
    }
}

struct BaseScanDsmDetach {
    // Workers can still replay this view after the leader replaces its reader.
    _published_view: SegmentPins,
    parallel: ParallelScanHandle,
    trace: Option<Trace>,
    runtime_shutdown: Rc<RefCell<Option<PgTokioRuntimeShutdownHandle>>>,
}

fn register_detach<T>(payload: Box<T>, register: impl FnOnce(*mut T)) {
    // We intentionally do NOT use `impl_safe_drop!` here because the box must be reclaimed
    // on unwind if on_dsm_detach fails. Its fields guard their own PostgreSQL cleanup.
    let pending = DropGuard::new(Box::into_raw(payload), |ptr| {
        // SAFETY: until registration succeeds this guard owns the only raw box.
        unsafe { drop(Box::from_raw(ptr)) };
    });
    register(*pending);
    let _ = DropGuard::dismiss(pending);
}

// LIMIT can shut down the leader scan before its workers; collect after Gather joins them.
// On abnormal transaction/subtransaction abort (`!IsTransactionState()`), `AtEOXact_Parallel` /
// `AtEOSubXact_Parallel` detaches `Gather`'s DSM segment before `AtSubAbort_Portals` and
// `XactCallback` / `SubXactCallback` run, so shut down this specific `BaseScan`'s `PgTokioRuntime`
// directly via its handle before the segment unmaps while leaving unrelated runtimes intact.
#[pgrx::pg_guard]
unsafe extern "C-unwind" fn on_basescan_dsm_detach(
    _seg: *mut pg_sys::dsm_segment,
    arg: pg_sys::Datum,
) {
    let BaseScanDsmDetach {
        _published_view,
        parallel,
        trace,
        runtime_shutdown,
    } = *unsafe { Box::from_raw(arg.cast_mut_ptr::<BaseScanDsmDetach>()) };
    if unsafe { pg_sys::IsTransactionState() } {
        if let Some(trace) = trace {
            parallel.finalize_buffer_hits(&trace);
        }
    } else if let Some(handle) = runtime_shutdown.borrow_mut().take() {
        handle.shutdown_workers();
    }
}

struct LeaderView {
    args: ParallelScanArgs,
    pins: SegmentPins,
}

impl LeaderView {
    fn capture(state: &BaseScanState) -> Self {
        let Some(reader) = &state.search_reader else {
            pgrx::error!("cannot publish a parallel scan without an open reader");
        };
        Self {
            args: ParallelScanArgs {
                all_sources: vec![reader.segment_view_for_parallel_workers()],
                with_aggregates: !state.window_aggregates.is_empty(),
                with_segment_info: true,
            },
            pins: reader.segment_pins(),
        }
    }

    fn dsm_size(&self) -> Size {
        ParallelScanState::size_of(
            &self.args.all_nsegments(),
            self.args.with_aggregates,
            self.args.with_segment_info,
        )
    }

    unsafe fn publish(
        self,
        state: &mut CustomScanStateWrapper<BaseScan>,
        pscan: *mut ParallelScanState,
        segment: NonNull<pg_sys::dsm_segment>,
        area: *mut dsa_area,
    ) {
        unsafe {
            (*pscan).create_and_populate(self.args);
            state
                .custom_state_mut()
                .attach_parallel(pscan, ParallelRole::Leader);
            leader_publish_query(state, &mut *pscan, area);

            let callback = Box::new(BaseScanDsmDetach {
                _published_view: self.pins,
                parallel: ParallelScanHandle::new(pscan, ParallelRole::Leader),
                trace: state.custom_state().io_trace.clone(),
                runtime_shutdown: state.custom_state_mut().alloc_dsm_runtime_shutdown_slot(),
            });
            register_detach(callback, |ptr| {
                pg_sys::on_dsm_detach(
                    segment.as_ptr(),
                    Some(on_basescan_dsm_detach),
                    pg_sys::Datum::from(ptr),
                );
            });
        }
    }
}

impl ParallelQueryCapable for BaseScan {
    fn estimate_dsm_custom_scan(state: &mut CustomScanStateWrapper<Self>) -> Size {
        if state.custom_state().search_reader.is_none() {
            BaseScan::init_search_reader(state);
        }

        LeaderView::capture(state.custom_state()).dsm_size()
    }

    fn initialize_dsm_custom_scan(
        state: &mut CustomScanStateWrapper<Self>,
        pcxt: *mut pg_sys::ParallelContext,
        coordinate: *mut c_void,
    ) {
        let Some(area) = try_query_area(state) else {
            // PostgreSQL's `InitializeParallelDSM` fell back to backend-private memory
            // (`pcxt->seg == NULL`, `pcxt->nworkers == 0`, `pei->area == NULL`), e.g. due to
            // DSM exhaustion or held interrupts. No workers will launch, so leave `parallel`
            // unattached and let the leader run serially (matching PostgreSQL's
            // `ExecBitmapHeapInitializeDSM`).
            debug_assert!(unsafe { (*pcxt).seg.is_null() && (*pcxt).nworkers == 0 });
            return;
        };

        unsafe {
            let Some(segment) = NonNull::new((*pcxt).seg) else {
                pgrx::error!("parallel query area has no DSM segment");
            };
            let pscan_state = coordinate.cast::<ParallelScanState>();
            assert!(!pscan_state.is_null(), "coordinate is null");
            LeaderView::capture(state.custom_state()).publish(state, pscan_state, segment, area);

            // The leader owns the bitmap build: build in this scan's own DSA area,
            // mint one iteration state per participant slot, and publish the claim
            // table before any worker launches. Workers only wait and attach. The
            // context's worker count is the most that can attach, not how many launch.
            let planned_workers = (*pcxt).nworkers as u32;
            (*pscan_state).bitmap_slots = planned_workers + 1;
            leader_publish_bitmap(state, pscan_state);
            state
                .custom_state_mut()
                .leader_publish_vector_routing_plan(area, pg_sys::parallel_leader_participation);
        }
    }

    fn reinitialize_dsm_custom_scan(
        state: &mut CustomScanStateWrapper<Self>,
        coordinate: *mut c_void,
    ) {
        let Some(area) = try_query_area(state) else {
            // Same private-memory fallback as `initialize_dsm_custom_scan` (matching
            // PostgreSQL's `ExecBitmapHeapReInitializeDSM`): no workers will launch, and
            // `rescan_custom_scan` resets local state because `parallel` is `None`.
            debug_assert!(state.custom_state().parallel.is_none());
            return;
        };

        // The one place the shared segment work queue is reset for a rescan.
        // PostgreSQL guarantees this runs while no workers are attached (see
        // nodeGather.c: "ReInitializeDSM should reset only shared state, ReScan
        // should reset only local state"). Resetting the queue anywhere else —
        // in particular from the leader's ReScan callback, which runs after
        // LaunchParallelWorkers — races with workers' segment claims and makes
        // already-claimed segments get scanned twice (#5024).
        let pscan_state = coordinate.cast::<ParallelScanState>();
        assert!(!pscan_state.is_null(), "coordinate is null");
        let pscan_state = unsafe { &mut *pscan_state };
        // Only the counters are reset, never the segment payload: the DSM was sized once at
        // estimate time, so it cannot hold a larger set. Every participant therefore keeps
        // replaying the first published view for the life of the query, which also keeps the
        // leader's pins on those segments held that long.
        pscan_state.bitmap_reset();
        pscan_state.reset();
        pscan_state.vector_routing_ready = false;
        pscan_state.vector_search_budget = None;
        state.custom_state_mut().vector_routing_plan = None;
        if let Some(reader) = state.custom_state_mut().search_reader.as_mut() {
            reader.vector_routing_plan = None;
        }
        // The leader's own ReScan runs only after the relaunched workers launch (see above),
        // too late to change what they read, so this callback solves the query for the
        // round's parameters, publishes it, and rebuilds the bitmap. The leader's results
        // from the last round point into the solved query and the bitmap, so they drop
        // first; its reader stays, holding the segment pins, until that ReScan replaces it.
        state.custom_state_mut().reset_exec_results();
        BaseScan::prepare_query(state);
        if state.custom_state().needs_vector_routing() {
            BaseScan::init_search_reader(state);
        }
        unsafe { leader_publish_query(state, pscan_state, area) };
        unsafe { leader_publish_bitmap(state, pscan_state) };
        unsafe {
            state
                .custom_state_mut()
                .leader_publish_vector_routing_plan(area, pg_sys::parallel_leader_participation)
        };
    }

    fn initialize_worker_custom_scan(
        state: &mut CustomScanStateWrapper<Self>,
        _toc: *mut shm_toc,
        coordinate: *mut c_void,
    ) {
        let pscan_state = coordinate.cast::<ParallelScanState>();
        assert!(!pscan_state.is_null(), "coordinate is null");

        unsafe {
            state
                .custom_state_mut()
                .attach_parallel(pscan_state, ParallelRole::Worker)
        };
        let query = unsafe { (*pscan_state).query(query_area(state)) }
            .expect("should be able to read the query from the ParallelScanState");
        state.custom_state_mut().vector_routing_pending =
            unsafe { (*pscan_state).vector_search_budget.is_some() };
        state
            .custom_state_mut()
            .set_base_search_query_input(Arc::new(query));
    }
}

/// The parallel query's DSA area, if Postgres created a DSM segment for this parallel context.
/// Returns `None` when `InitializeParallelDSM` fell back to backend-private memory
/// (`pcxt->seg == NULL`, `pcxt->nworkers == 0`, `pei->area == NULL`).
pub(super) fn try_query_area(state: &CustomScanStateWrapper<BaseScan>) -> Option<*mut dsa_area> {
    let area = unsafe { (*state.csstate.ss.ps.state).es_query_dsa };
    (!area.is_null()).then_some(area)
}

/// The parallel query's DSA area, required for workers and leader paths that attached parallel
/// DSM state. Leader DSM init/reinit use [`try_query_area`] because PostgreSQL's private-memory
/// fallback leaves `es_query_dsa` null.
pub(super) fn query_area(state: &CustomScanStateWrapper<BaseScan>) -> *mut dsa_area {
    try_query_area(state)
        .expect("es_query_dsa must be set during parallel initialization or execution")
}

/// Leader-only: hand the coming round's workers the solved query.
unsafe fn leader_publish_query(
    state: &mut CustomScanStateWrapper<BaseScan>,
    pscan_state: &mut ParallelScanState,
    area: *mut dsa_area,
) {
    let query = serde_json::to_vec(&state.custom_state().search_query_input())
        .expect("should be able to serialize query");
    unsafe { pscan_state.publish_query(area, &query) };
}

/// Leader-only: ensure the reader (and with it the executed query and cell) exists,
/// build the shared bitmap over its segments, publish, and swap the leader's cell
/// to the shared view.
unsafe fn leader_publish_bitmap(
    state: &mut CustomScanStateWrapper<BaseScan>,
    pscan_state: *mut ParallelScanState,
) {
    if state.custom_state().bitmap_exec.is_none() {
        return;
    }
    if state.custom_state().search_reader.is_none() {
        BaseScan::init_search_reader(state);
    }
    let pscan_state = unsafe { &mut *pscan_state };
    let consumers = state
        .custom_state()
        .search_query_input()
        .bitmap_consumer_count();
    if consumers == 0 {
        pscan_state.publish_bitmap_handle(None);
        return;
    }
    let segments: Vec<tantivy::index::SegmentId> = state
        .custom_state()
        .search_reader
        .as_ref()
        .expect("search reader should be open")
        .searcher()
        .segment_readers()
        .iter()
        .map(|r| r.segment_id())
        .collect();
    let handle = unsafe {
        state
            .custom_state_mut()
            .bitmap_exec
            .as_mut()
            .unwrap()
            .shared_source(consumers, &segments, pscan_state.bitmap_slots)
    };
    pscan_state.publish_bitmap_handle(handle);
    if let Some(cell) = state.custom_state().bitmap_cell.clone()
        && let Some(source) = state.custom_state().bitmap_exec.as_ref().unwrap().source()
    {
        cell.fill(source);
    }
}

#[cfg(test)]
mod tests {
    use super::register_detach;
    use std::rc::Rc;

    #[test]
    fn detach_registration_transfers_ownership_only_on_success() {
        let view = Rc::new(());
        let failed = std::panic::catch_unwind(|| {
            register_detach(Box::new(view.clone()), |_| panic!("registration failed"));
        });
        assert!(failed.is_err());
        assert_eq!(Rc::strong_count(&view), 1);

        let mut installed = None;
        register_detach(Box::new(view.clone()), |ptr| installed = Some(ptr));
        assert_eq!(Rc::strong_count(&view), 2);
        let ptr = installed.expect("callback installed");
        // SAFETY: the test stands in for the sole detach callback.
        unsafe { drop(Box::from_raw(ptr)) };
        assert_eq!(Rc::strong_count(&view), 1);
    }
}
