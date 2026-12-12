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

//! Shared vector routing abstraction (`LocalVectorRouter` + `DsmVectorRouter`).
//!
//! Coordinates global centroid-similarity cluster ordering across segments and parallel
//! participants via PostgreSQL DSM/DSA (`ParallelScanState`), with lock-free global-order
//! segment ownership claiming and chunked append-only widening.

use std::time::{Duration, Instant};

use anyhow::Result;
use pgrx::pg_sys;
use tantivy::SegmentOrdinal;
use tantivy::schema::Field;
use tantivy::vector::{
    GlobalClusterStream, ProbeParams, VectorRoutingStats, VectorSearchBudget, VectorSegment,
};

use super::index::SearchIndexReader;
use crate::api::HashSet;
use crate::postgres::{
    AttachedDsaGuard, FLAT_SEGMENT_CLUSTER_SENTINEL, MAX_ROUTING_EPOCHS, ParallelScanState,
    RoutedClusterEntry, RoutingChunkDesc, VectorRoutingInitAction, VectorRoutingWidenAction,
    VectorRoutingWidenState,
};

/// Next work unit claimed by a participant from a [`VectorRouter`].
#[derive(Clone, Copy, Debug)]
pub enum ClaimedWork {
    /// Probe this flat (unclustered) segment exhaustively.
    FlatSegment { segment_ord: SegmentOrdinal },
    /// Probe this IVF cluster (`segment_ord` is guaranteed owned by this participant).
    Cluster {
        segment_ord: SegmentOrdinal,
        cluster_id: u32,
        centroid_sim: f32,
    },
    /// All currently published epochs have been scanned; caller may call [`VectorRouter::widen`]
    /// if `can_widen` is true.
    EpochExhausted { epoch: u32, can_widen: bool },
}

/// How a [`DsmVectorRouter`] decides which segments belong to this participant.
#[derive(Clone, Debug)]
pub enum SegmentOwnershipMode {
    /// Dynamic global-order CAS claiming via `ParallelScanState::vector_segment_owners`.
    /// Each stream gets a unique participant id (`>= 0`) so multiplexed MPP tasks never collide.
    DynamicClaim { participant_id: i32 },
    /// Predetermined ownership for range co-partitioned joins: bypasses `segment_owner` CAS
    /// and yields every cluster whose `segment_ord` lies in the partition's segment set.
    Partitioned(HashSet<SegmentOrdinal>),
}

/// Incremental routing telemetry recorded by one participant.
#[derive(Clone, Copy, Debug, Default)]
pub struct VectorRouterTelemetry {
    pub routing_time: Duration,
    pub wait_time: Duration,
    pub widens: usize,
    pub clusters_routed: usize,
}

/// Abstraction over process-local and DSM-shared global vector cluster routing.
pub trait VectorRouter {
    /// Returns the next flat segment or IVF cluster for this participant, initializing routing
    /// lazily on first call if not yet computed.
    fn next_work(
        &mut self,
        match_fraction_hint: f64,
        reader: &SearchIndexReader,
    ) -> Result<ClaimedWork>;

    /// Records that one routed IVF cluster returned by [`Self::next_work`] has been probed.
    fn record_cluster_probed(&mut self);

    /// Returns whether widening past the current epoch is warranted given the global work
    /// charged so far (`work_charged`).
    ///
    /// Prevents a participant whose segment received few or zero clusters in the current epoch
    /// (common under `partition_by = embedding`) from triggering global re-routing while sibling
    /// participants still hold unprobed clusters projected to exhaust the global work budget.
    fn should_widen(&mut self, work_charged: f64) -> bool;

    /// Widens routing past `seen_epoch` (doubling `router_k`) when a scan underfills.
    /// Returns `Ok(true)` if new clusters were appended.
    fn widen(&mut self, seen_epoch: u32, reader: &SearchIndexReader) -> Result<bool>;

    /// Takes `VectorRoutingStats` accumulated by THIS participant (only the participant that
    /// actually executed `GlobalRanking` reports non-zero stats so summing never double-counts).
    fn take_routing_stats(&mut self) -> Vec<VectorRoutingStats>;

    /// Returns accumulated routing/wait timing and widen counters for this participant.
    fn telemetry(&self) -> VectorRouterTelemetry;
}

/// Process-local router for serial queries and `RankJoinExec`.
pub struct LocalVectorRouter {
    field: Field,
    query: Vec<f32>,
    params: ProbeParams,
    budget: VectorSearchBudget,
    segments: Vec<VectorSegment>,
    /// Flat segment ordinals emitted before IVF clusters on epoch 0.
    flat_segments: Vec<SegmentOrdinal>,
    flat_next: usize,
    stream: Option<GlobalClusterStream<f32>>,
    initialized: bool,
    epoch: u32,
    entries: Vec<RoutedClusterEntry>,
    cursor: usize,
    stats: Vec<VectorRoutingStats>,
    telemetry: VectorRouterTelemetry,
}

impl LocalVectorRouter {
    pub fn new(
        field: Field,
        query: Vec<f32>,
        params: ProbeParams,
        budget: VectorSearchBudget,
        segments: Vec<VectorSegment>,
    ) -> Result<Self> {
        let mut flat_segments = Vec::new();
        for seg in &segments {
            if !seg.reader.vector_index(field)?.is_clustered() {
                flat_segments.push(seg.ordinal);
            }
        }
        Ok(Self {
            field,
            query,
            params,
            budget,
            segments,
            flat_segments,
            flat_next: 0,
            stream: None,
            initialized: false,
            epoch: 0,
            entries: Vec::new(),
            cursor: 0,
            stats: Vec::new(),
            telemetry: VectorRouterTelemetry::default(),
        })
    }

    fn init_if_needed(
        &mut self,
        match_fraction_hint: f64,
        reader: &SearchIndexReader,
    ) -> Result<()> {
        if self.initialized {
            return Ok(());
        }
        self.initialized = true;
        let t0 = Instant::now();
        let ivf_segments: Vec<VectorSegment> = self
            .segments
            .iter()
            .filter(|seg| {
                seg.reader
                    .vector_index(self.field)
                    .ok()
                    .is_some_and(|v| v.is_clustered())
            })
            .cloned()
            .collect();
        if ivf_segments.is_empty() {
            self.epoch = 1;
            return Ok(());
        }
        let mut stream = GlobalClusterStream::new(
            self.field,
            self.query.clone(),
            self.params.clone(),
            match_fraction_hint.clamp(0.0, 1.0),
            Some(self.budget),
            &ivf_segments,
            |ord| reader.on_vector_segment_step(ord),
        )?;
        let (batch, stats) = stream.next_batch(|ord| reader.on_vector_segment_step(ord))?;
        self.telemetry.routing_time += t0.elapsed();
        self.telemetry.clusters_routed += batch.len();
        self.entries
            .extend(batch.into_iter().map(|c| RoutedClusterEntry {
                segment_ord: c.node.0,
                cluster_id: c.node.1,
                centroid_sim: c.sim.score(),
            }));
        self.stats.extend(stats);
        self.stream = Some(stream);
        self.epoch = 1;
        Ok(())
    }
}

impl VectorRouter for LocalVectorRouter {
    fn next_work(
        &mut self,
        match_fraction_hint: f64,
        reader: &SearchIndexReader,
    ) -> Result<ClaimedWork> {
        if self.flat_next < self.flat_segments.len() {
            let segment_ord = self.flat_segments[self.flat_next];
            self.flat_next += 1;
            return Ok(ClaimedWork::FlatSegment { segment_ord });
        }
        self.init_if_needed(match_fraction_hint, reader)?;
        if self.cursor < self.entries.len() {
            let entry = self.entries[self.cursor];
            self.cursor += 1;
            return Ok(ClaimedWork::Cluster {
                segment_ord: entry.segment_ord,
                cluster_id: entry.cluster_id,
                centroid_sim: entry.centroid_sim,
            });
        }
        let can_widen = self.stream.as_ref().is_some_and(|s| !s.is_exhausted());
        Ok(ClaimedWork::EpochExhausted {
            epoch: self.epoch,
            can_widen,
        })
    }

    fn record_cluster_probed(&mut self) {}

    fn should_widen(&mut self, work_charged: f64) -> bool {
        // Single-participant router has already drained 100% of the current epoch.
        work_charged < self.budget.to_raw().total
    }

    fn widen(&mut self, seen_epoch: u32, reader: &SearchIndexReader) -> Result<bool> {
        if self.epoch > seen_epoch {
            return Ok(true);
        }
        let Some(stream) = &mut self.stream else {
            return Ok(false);
        };
        if stream.is_exhausted() {
            return Ok(false);
        }
        let t0 = Instant::now();
        let (batch, stats) = stream.next_batch(|ord| reader.on_vector_segment_step(ord))?;
        self.telemetry.routing_time += t0.elapsed();
        self.telemetry.widens += 1;
        self.telemetry.clusters_routed += batch.len();
        self.stats.extend(stats);
        self.epoch += 1;
        let added = !batch.is_empty();
        self.entries
            .extend(batch.into_iter().map(|c| RoutedClusterEntry {
                segment_ord: c.node.0,
                cluster_id: c.node.1,
                centroid_sim: c.sim.score(),
            }));
        Ok(added)
    }

    fn take_routing_stats(&mut self) -> Vec<VectorRoutingStats> {
        std::mem::take(&mut self.stats)
    }

    fn telemetry(&self) -> VectorRouterTelemetry {
        self.telemetry
    }
}

/// DSM-shared global vector router backed by `ParallelScanState` + PostgreSQL DSA.
///
/// Multiple parallel workers (or multiplexed MPP tasks) share the append-only epoch chunks in
/// DSA and coordinate segment ownership via lock-free CAS on `vector_segment_owners` (in
/// `DynamicClaim` mode) or filter to predetermined `Partitioned` segments.
pub struct DsmVectorRouter {
    parallel_state: *mut ParallelScanState,
    dsa_guard: AttachedDsaGuard,
    source_idx: usize,
    ownership: SegmentOwnershipMode,
    field: Field,
    query: Vec<f32>,
    params: ProbeParams,
    budget: VectorSearchBudget,
    /// Full snapshot segments for this source (used if THIS worker wins routing or widening).
    all_segments: Vec<VectorSegment>,
    /// Cached snapshot of published chunks up to `cached_epoch`.
    cached_epoch: u32,
    cached_widen_state: VectorRoutingWidenState,
    cached_initial_k: u32,
    cached_clusters_routed_total: u32,
    cached_chunks: [RoutingChunkDesc; MAX_ROUTING_EPOCHS],
    chunk_idx: usize,
    offset: usize,
    stats: Vec<VectorRoutingStats>,
    telemetry: VectorRouterTelemetry,
}

impl DsmVectorRouter {
    /// Creates a DSM-backed router for `source_idx`.
    ///
    /// # Safety
    /// `parallel_state` must remain mapped and valid for the lifetime of this router, and its
    /// `vector_routing_dsa_handle()` must already be published by the leader.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn new(
        parallel_state: *mut ParallelScanState,
        source_idx: usize,
        ownership: SegmentOwnershipMode,
        field: Field,
        query: Vec<f32>,
        params: ProbeParams,
        budget: VectorSearchBudget,
        all_segments: Vec<VectorSegment>,
    ) -> Result<Self> {
        assert!(!parallel_state.is_null());
        let handle = unsafe { (*parallel_state).vector_routing_dsa_handle() };
        let dsa_guard = unsafe { AttachedDsaGuard::attach(handle) }.ok_or_else(|| {
            anyhow::anyhow!("DsmVectorRouter requires a valid vector_routing_dsa_handle")
        })?;
        Ok(Self {
            parallel_state,
            dsa_guard,
            source_idx,
            ownership,
            field,
            query,
            params,
            budget,
            all_segments,
            cached_epoch: 0,
            cached_widen_state: VectorRoutingWidenState::Ready,
            cached_initial_k: 0,
            cached_clusters_routed_total: 0,
            cached_chunks: [RoutingChunkDesc::default(); MAX_ROUTING_EPOCHS],
            chunk_idx: 0,
            offset: 0,
            stats: Vec::new(),
            telemetry: VectorRouterTelemetry::default(),
        })
    }

    fn refresh_snapshot(&mut self) {
        let snap =
            unsafe { (*self.parallel_state).vector_routing_snapshot_chunks(self.source_idx) };
        self.cached_epoch = snap.epoch;
        self.cached_widen_state = snap.widen_state;
        self.cached_initial_k = snap.initial_k;
        self.cached_clusters_routed_total = snap.clusters_routed_total;
        self.cached_chunks = snap.chunks;
        self.budget = snap.budget;
    }

    fn owns_segment(&self, segment_ord: SegmentOrdinal) -> bool {
        match &self.ownership {
            SegmentOwnershipMode::DynamicClaim { participant_id } => unsafe {
                (*self.parallel_state).vector_routing_claim_segment(
                    self.source_idx,
                    segment_ord,
                    *participant_id,
                )
            },
            SegmentOwnershipMode::Partitioned(allowed) => allowed.contains(&segment_ord),
        }
    }

    fn ensure_epoch0(
        &mut self,
        match_fraction_hint: f64,
        reader: &SearchIndexReader,
    ) -> Result<()> {
        if self.cached_epoch > 0 {
            return Ok(());
        }
        match unsafe { (*self.parallel_state).vector_routing_try_claim_init(self.source_idx) } {
            VectorRoutingInitAction::RunRouting => {
                let t0 = Instant::now();
                let InitialEpochResult {
                    entries,
                    current_k,
                    total_clusters,
                    exhausted,
                    stats,
                } = compute_initial_epoch(
                    self.field,
                    &self.query,
                    &self.params,
                    match_fraction_hint,
                    self.budget,
                    &self.all_segments,
                    reader,
                )?;
                self.telemetry.routing_time += t0.elapsed();
                self.telemetry.clusters_routed += entries
                    .iter()
                    .filter(|e| e.cluster_id != FLAT_SEGMENT_CLUSTER_SENTINEL)
                    .count();
                self.stats.extend(stats);
                unsafe {
                    (*self.parallel_state).vector_routing_publish_initial(
                        self.source_idx,
                        self.dsa_guard.area(),
                        &entries,
                        &[],
                        self.budget,
                        current_k,
                        total_clusters,
                        exhausted,
                    );
                }
                self.refresh_snapshot();
            }
            VectorRoutingInitAction::Wait => {
                let t0 = Instant::now();
                unsafe { (*self.parallel_state).vector_routing_wait_ready(self.source_idx)? };
                self.telemetry.wait_time += t0.elapsed();
                self.refresh_snapshot();
            }
            VectorRoutingInitAction::Ready => {
                self.refresh_snapshot();
            }
        }
        Ok(())
    }
}

impl VectorRouter for DsmVectorRouter {
    fn next_work(
        &mut self,
        match_fraction_hint: f64,
        reader: &SearchIndexReader,
    ) -> Result<ClaimedWork> {
        self.ensure_epoch0(match_fraction_hint, reader)?;
        loop {
            while self.chunk_idx < self.cached_epoch as usize {
                let slice = read_chunk_slice(&self.dsa_guard, self.cached_chunks[self.chunk_idx]);
                while self.offset < slice.len() {
                    let entry = slice[self.offset];
                    self.offset += 1;
                    if !self.owns_segment(entry.segment_ord) {
                        continue;
                    }
                    if entry.cluster_id == FLAT_SEGMENT_CLUSTER_SENTINEL {
                        return Ok(ClaimedWork::FlatSegment {
                            segment_ord: entry.segment_ord,
                        });
                    }
                    return Ok(ClaimedWork::Cluster {
                        segment_ord: entry.segment_ord,
                        cluster_id: entry.cluster_id,
                        centroid_sim: entry.centroid_sim,
                    });
                }
                self.chunk_idx += 1;
                self.offset = 0;
            }
            // Re-check DSM in case another worker already widened past `cached_epoch`.
            let prev_epoch = self.cached_epoch;
            self.refresh_snapshot();
            if self.cached_epoch > prev_epoch {
                continue;
            }
            return Ok(ClaimedWork::EpochExhausted {
                epoch: self.cached_epoch,
                can_widen: self.cached_widen_state != VectorRoutingWidenState::Exhausted,
            });
        }
    }

    fn record_cluster_probed(&mut self) {
        unsafe {
            (*self.parallel_state).vector_routing_record_cluster_probed(self.source_idx);
        }
    }

    fn should_widen(&mut self, work_charged: f64) -> bool {
        self.refresh_snapshot();
        match self.cached_widen_state {
            VectorRoutingWidenState::Exhausted => return false,
            // If another worker already committed to widening, join the next epoch instead of
            // exiting early and leaving this worker's owned segments unprobed.
            VectorRoutingWidenState::Widening => return true,
            VectorRoutingWidenState::Ready => {}
        }
        let clusters_probed =
            unsafe { (*self.parallel_state).vector_routing_clusters_probed(self.source_idx) };
        should_widen_epoch(EpochWorkProjection {
            total_budget: self.budget.to_raw().total,
            work_charged,
            initial_k: self.cached_initial_k,
            clusters_routed: self.cached_clusters_routed_total,
            clusters_probed,
        })
    }

    fn widen(&mut self, seen_epoch: u32, reader: &SearchIndexReader) -> Result<bool> {
        match unsafe {
            (*self.parallel_state).vector_routing_try_claim_widen(self.source_idx, seen_epoch)
        } {
            VectorRoutingWidenAction::RunWiden { current_k } => {
                let t0 = Instant::now();
                // Collect already-published cluster refs from chunks[0..seen_epoch] so any
                // participant can widen statelessly without owning epoch 0's router instance.
                self.refresh_snapshot();
                let mut already_emitted = HashSet::default();
                for idx in 0..self.cached_epoch as usize {
                    for entry in read_chunk_slice(&self.dsa_guard, self.cached_chunks[idx]) {
                        if entry.cluster_id != FLAT_SEGMENT_CLUSTER_SENTINEL {
                            already_emitted.insert((entry.segment_ord, entry.cluster_id));
                        }
                    }
                }
                let (entries, new_k, exhausted, stats) = compute_widened_epoch(
                    self.field,
                    &self.query,
                    &self.params,
                    current_k as usize,
                    &already_emitted,
                    &self.all_segments,
                    reader,
                )?;
                self.telemetry.routing_time += t0.elapsed();
                self.telemetry.widens += 1;
                self.telemetry.clusters_routed += entries.len();
                self.stats.extend(stats);
                let added = !entries.is_empty();
                unsafe {
                    (*self.parallel_state).vector_routing_publish_widened(
                        self.source_idx,
                        self.dsa_guard.area(),
                        &entries,
                        new_k,
                        exhausted,
                    );
                }
                self.refresh_snapshot();
                Ok(added)
            }
            VectorRoutingWidenAction::Wait => {
                let t0 = Instant::now();
                let advanced = unsafe {
                    (*self.parallel_state)
                        .vector_routing_wait_epoch_past(self.source_idx, seen_epoch)?
                };
                self.telemetry.wait_time += t0.elapsed();
                self.refresh_snapshot();
                Ok(advanced)
            }
            VectorRoutingWidenAction::Advanced => {
                self.refresh_snapshot();
                Ok(true)
            }
            VectorRoutingWidenAction::Exhausted => {
                self.refresh_snapshot();
                Ok(false)
            }
        }
    }

    fn take_routing_stats(&mut self) -> Vec<VectorRoutingStats> {
        std::mem::take(&mut self.stats)
    }

    fn telemetry(&self) -> VectorRouterTelemetry {
        self.telemetry
    }
}

fn read_chunk_slice_from_area(
    area: *mut pg_sys::dsa_area,
    desc: RoutingChunkDesc,
) -> &'static [RoutedClusterEntry] {
    if desc.ptr == 0 || desc.len == 0 {
        return &[];
    }
    unsafe {
        let ptr = pg_sys::dsa_get_address(area, desc.ptr).cast::<RoutedClusterEntry>();
        std::slice::from_raw_parts(ptr, desc.len as usize)
    }
}

fn read_chunk_slice(guard: &AttachedDsaGuard, desc: RoutingChunkDesc) -> &[RoutedClusterEntry] {
    read_chunk_slice_from_area(guard.area(), desc)
}

fn entries_to_candidates_by_segment(
    entries: &[RoutedClusterEntry],
) -> crate::api::HashMap<SegmentOrdinal, Vec<tantivy::vector::Candidate<tantivy::vector::ClusterRef>>>
{
    let mut candidates: crate::api::HashMap<
        SegmentOrdinal,
        Vec<tantivy::vector::Candidate<tantivy::vector::ClusterRef>>,
    > = Default::default();
    for entry in entries {
        if entry.cluster_id == FLAT_SEGMENT_CLUSTER_SENTINEL {
            continue;
        }
        candidates
            .entry(entry.segment_ord)
            .or_default()
            .push(tantivy::vector::Candidate {
                node: (entry.segment_ord, entry.cluster_id),
                sim: tantivy::vector::Similarity::new(entry.centroid_sim),
            });
    }
    candidates
}

/// Resolves epoch-0 global routing results through `ParallelScanState`'s per-source
/// [`VectorRoutingSlot`](crate::postgres::VectorRoutingSlot) for single-pass `LazySort` and
/// `BaseScan` parallel scans.
///
/// The first participant to claim `RunRouting` computes epoch 0 and publishes both the cluster
/// list and CBOR-encoded routing stats into DSA; all other participants wait (if needed) and
/// materialize the same candidate lists from DSA.
///
/// # Safety
/// `parallel_state` (and `external_area` when `Some`) must point to live DSM/DSA memory for
/// the duration of the call.
#[allow(clippy::too_many_arguments)]
pub unsafe fn resolve_epoch0_routing_results(
    parallel_state: *mut ParallelScanState,
    external_area: Option<*mut pg_sys::dsa_area>,
    source_idx: usize,
    field: Field,
    query: &[f32],
    match_fraction_hint: f64,
    budget: VectorSearchBudget,
    reader: &SearchIndexReader,
) -> Result<crate::index::reader::vector::VectorRoutingResults> {
    let owned_guard = if external_area.is_none() {
        let handle = unsafe { (*parallel_state).vector_routing_dsa_handle() };
        Some(
            unsafe { AttachedDsaGuard::attach(handle) }
                .ok_or_else(|| anyhow::anyhow!("missing vector routing DSA handle in DSM"))?,
        )
    } else {
        None
    };
    let area = external_area.unwrap_or_else(|| owned_guard.as_ref().unwrap().area());

    match unsafe { (*parallel_state).vector_routing_try_claim_init(source_idx) } {
        VectorRoutingInitAction::RunRouting => {
            let all_segments = reader.vector_segments_for_field(field);
            let params = reader.vector_probe_params();
            let InitialEpochResult {
                entries,
                current_k,
                total_clusters,
                exhausted,
                stats,
            } = compute_initial_epoch(
                field,
                query,
                &params,
                match_fraction_hint,
                budget,
                &all_segments,
                reader,
            )?;
            let stats_bytes = serde_cbor::to_vec(&stats)?;
            unsafe {
                (*parallel_state).vector_routing_publish_initial(
                    source_idx,
                    area,
                    &entries,
                    &stats_bytes,
                    budget,
                    current_k,
                    total_clusters,
                    exhausted,
                );
            }
            Ok(crate::index::reader::vector::VectorRoutingResults {
                budget,
                candidates: entries_to_candidates_by_segment(&entries),
                statistics: stats,
            })
        }
        VectorRoutingInitAction::Wait => {
            unsafe { (*parallel_state).vector_routing_wait_ready(source_idx)? };
            let snap = unsafe { (*parallel_state).vector_routing_snapshot_chunks(source_idx) };
            let slice = read_chunk_slice_from_area(area, snap.chunks[0]);
            let statistics = if snap.stats_ptr != 0 && snap.stats_len > 0 {
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        pg_sys::dsa_get_address(area, snap.stats_ptr).cast::<u8>(),
                        snap.stats_len as usize,
                    )
                };
                serde_cbor::from_slice(bytes)?
            } else {
                Vec::new()
            };
            Ok(crate::index::reader::vector::VectorRoutingResults {
                budget: snap.budget,
                candidates: entries_to_candidates_by_segment(slice),
                statistics,
            })
        }
        VectorRoutingInitAction::Ready => {
            let snap = unsafe { (*parallel_state).vector_routing_snapshot_chunks(source_idx) };
            let slice = read_chunk_slice_from_area(area, snap.chunks[0]);
            let statistics = if snap.stats_ptr != 0 && snap.stats_len > 0 {
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        pg_sys::dsa_get_address(area, snap.stats_ptr).cast::<u8>(),
                        snap.stats_len as usize,
                    )
                };
                serde_cbor::from_slice(bytes)?
            } else {
                Vec::new()
            };
            Ok(crate::index::reader::vector::VectorRoutingResults {
                budget: snap.budget,
                candidates: entries_to_candidates_by_segment(slice),
                statistics,
            })
        }
    }
}

pub(crate) struct InitialEpochResult {
    pub(crate) entries: Vec<RoutedClusterEntry>,
    pub(crate) current_k: u32,
    pub(crate) total_clusters: u32,
    pub(crate) exhausted: bool,
    pub(crate) stats: Vec<VectorRoutingStats>,
}

/// Computes epoch 0 (flat segment sentinels followed by initial `router_k` IVF clusters).
pub(crate) fn compute_initial_epoch(
    field: Field,
    query: &[f32],
    params: &ProbeParams,
    match_fraction_hint: f64,
    budget: VectorSearchBudget,
    all_segments: &[VectorSegment],
    reader: &SearchIndexReader,
) -> Result<InitialEpochResult> {
    let mut entries = Vec::new();
    let mut ivf_segments = Vec::new();
    for seg in all_segments {
        if !seg.reader.vector_index(field)?.is_clustered() {
            entries.push(RoutedClusterEntry {
                segment_ord: seg.ordinal,
                cluster_id: FLAT_SEGMENT_CLUSTER_SENTINEL,
                centroid_sim: f32::INFINITY,
            });
        } else {
            ivf_segments.push(seg.clone());
        }
    }
    if ivf_segments.is_empty() {
        return Ok(InitialEpochResult {
            entries,
            current_k: 0,
            total_clusters: 0,
            exhausted: true,
            stats: Vec::new(),
        });
    }
    let mut stream = GlobalClusterStream::new(
        field,
        query.to_vec(),
        params.clone(),
        match_fraction_hint.clamp(0.0, 1.0),
        Some(budget),
        &ivf_segments,
        |ord| reader.on_vector_segment_step(ord),
    )?;
    let total_clusters = stream.total_clusters() as u32;
    let (batch, stats) = stream.next_batch(|ord| reader.on_vector_segment_step(ord))?;
    let current_k = stream.current_k() as u32;
    let exhausted = stream.is_exhausted();
    entries.extend(batch.into_iter().map(|c| RoutedClusterEntry {
        segment_ord: c.node.0,
        cluster_id: c.node.1,
        centroid_sim: c.sim.score(),
    }));
    Ok(InitialEpochResult {
        entries,
        current_k,
        total_clusters,
        exhausted,
        stats,
    })
}

/// Computes a widened epoch at `new_k = (current_k * 2).min(total_clusters)`, emitting only
/// clusters not present in `already_emitted`.
fn compute_widened_epoch(
    field: Field,
    query: &[f32],
    params: &ProbeParams,
    current_k: usize,
    already_emitted: &HashSet<(u32, u32)>,
    all_segments: &[VectorSegment],
    reader: &SearchIndexReader,
) -> Result<(Vec<RoutedClusterEntry>, u32, bool, Vec<VectorRoutingStats>)> {
    let ivf_segments: Vec<VectorSegment> = all_segments
        .iter()
        .filter(|seg| {
            seg.reader
                .vector_index(field)
                .ok()
                .is_some_and(|v| v.is_clustered())
        })
        .cloned()
        .collect();
    if ivf_segments.is_empty() {
        return Ok((Vec::new(), current_k as u32, true, Vec::new()));
    }
    let total_clusters: usize = ivf_segments
        .iter()
        .filter_map(|s| s.reader.vector_index(field).ok())
        .map(|v| v.num_clusters())
        .sum();
    let new_k = current_k
        .max(1)
        .saturating_mul(2)
        .min(total_clusters)
        .max((current_k + 1).min(total_clusters));
    let mut widen_params = params.clone();
    widen_params.max_probe = new_k;
    let mut stream = GlobalClusterStream::new(
        field,
        query.to_vec(),
        widen_params,
        1.0,
        None,
        &ivf_segments,
        |ord| reader.on_vector_segment_step(ord),
    )?;
    let (batch, stats) = stream.next_batch(|ord| reader.on_vector_segment_step(ord))?;
    let entries: Vec<RoutedClusterEntry> = batch
        .into_iter()
        .filter(|c| !already_emitted.contains(&(c.node.0, c.node.1)))
        .map(|c| RoutedClusterEntry {
            segment_ord: c.node.0,
            cluster_id: c.node.1,
            centroid_sim: c.sim.score(),
        })
        .collect();
    let exhausted = new_k >= total_clusters || stream.is_exhausted();
    Ok((entries, new_k as u32, exhausted, stats))
}

/// Inputs for projecting whether the currently published routing epochs will exhaust the global
/// vector work budget without widening.
#[derive(Clone, Copy, Debug)]
struct EpochWorkProjection {
    total_budget: f64,
    work_charged: f64,
    initial_k: u32,
    clusters_routed: u32,
    clusters_probed: u32,
}

/// Fraction of `total_budget` below which the projected end-of-epoch work triggers widening.
const WIDEN_PROJECTED_BUDGET_RATIO: f64 = 0.80;

/// Returns `true` when widening past the currently published epochs is warranted.
///
/// Uses a Bayesian smoothed per-cluster cost estimate seeded with `0.5 * total_budget` of prior
/// weight at epoch 0's planned rate (`total_budget / initial_k`). When a far-away segment finishes
/// its few (or zero) epoch-0 clusters while hotter segments still hold unprobed clusters, the
/// prior keeps the projection near `total_budget` and avoids spurious global re-routing; when the
/// observed per-cluster work genuinely underfills across the epoch (e.g. an overestimated filter
/// selectivity), the projection drops below `WIDEN_PROJECTED_BUDGET_RATIO * total_budget` and
/// widens promptly across all active workers.
fn should_widen_epoch(proj: EpochWorkProjection) -> bool {
    if proj.total_budget <= 0.0 || proj.work_charged >= proj.total_budget {
        return false;
    }
    if proj.clusters_routed == 0 {
        return false;
    }
    let remaining = proj.clusters_routed.saturating_sub(proj.clusters_probed);
    if remaining == 0 {
        return true;
    }
    let initial_k = proj.initial_k.max(1) as f64;
    let prior_n = (initial_k * 0.5).max(1.0);
    let prior_work = prior_n * (proj.total_budget / initial_k);
    let smoothed_rate = (proj.work_charged + prior_work) / (proj.clusters_probed as f64 + prior_n);
    let projected = proj.work_charged + (remaining as f64) * smoothed_rate;
    projected < WIDEN_PROJECTED_BUDGET_RATIO * proj.total_budget
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_widen_epoch_cases() {
        // Already at or past global budget never widens.
        assert!(!should_widen_epoch(EpochWorkProjection {
            total_budget: 100.0,
            work_charged: 100.0,
            initial_k: 100,
            clusters_routed: 100,
            clusters_probed: 100,
        }));
        // Far-away segment with 0 clusters probed in epoch 0 does not widen.
        assert!(!should_widen_epoch(EpochWorkProjection {
            total_budget: 100.0,
            work_charged: 0.0,
            initial_k: 331,
            clusters_routed: 331,
            clusters_probed: 0,
        }));
        // Fast far-away segment finishing 1 small cluster out of 100 does not widen.
        assert!(!should_widen_epoch(EpochWorkProjection {
            total_budget: 100.0,
            work_charged: 0.55,
            initial_k: 100,
            clusters_routed: 100,
            clusters_probed: 1,
        }));
        // Selective 0.16% scan: worker finishes its 136 clusters while siblings hold 1,210 more
        // clusters charging above the planned rate -> must not widen.
        assert!(!should_widen_epoch(EpochWorkProjection {
            total_budget: 100.0,
            work_charged: 85.0,
            initial_k: 2310,
            clusters_routed: 2310,
            clusters_probed: 1100,
        }));
        // Fully drained epoch with remaining budget widens.
        assert!(should_widen_epoch(EpochWorkProjection {
            total_budget: 100.0,
            work_charged: 45.0,
            initial_k: 100,
            clusters_routed: 100,
            clusters_probed: 100,
        }));
        // Genuine underfill (1% actual filter vs 100% estimate) widens well before draining epoch 0.
        assert!(should_widen_epoch(EpochWorkProjection {
            total_budget: 100.0,
            work_charged: 0.32,
            initial_k: 100,
            clusters_routed: 100,
            clusters_probed: 20,
        }));
        // Multi-epoch underfill (epoch 3, 800 clusters routed, initial_k=100) still widens cleanly.
        assert!(should_widen_epoch(EpochWorkProjection {
            total_budget: 100.0,
            work_charged: 8.0,
            initial_k: 100,
            clusters_routed: 800,
            clusters_probed: 500,
        }));
    }
}
