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

//! Per-scan buffer accounting shared by the reader and its storage handles.
//! A missing context bypasses collection. `BUFFERS` enables the context at the
//! executor, and `VERBOSE` additionally exposes per-segment/vector-stage counters.

use parking_lot::Mutex;
#[cfg(any(feature = "pg15", feature = "pg16"))]
use pgrx::pg_sys::{MyBackendId as MY_SLOT, ParallelLeaderBackendId as LEADER_SLOT};
#[cfg(not(any(feature = "pg15", feature = "pg16")))]
use pgrx::pg_sys::{MyProcNumber as MY_SLOT, ParallelLeaderProcNumber as LEADER_SLOT};
use pgrx::spinlock::PgSpinLock;
use pgrx::{
    GucContext, GucFlags, GucRegistry, GucSetting, PGRXSharedMemory, PgXactCallbackEvent, error,
    pg_sys, register_xact_callback,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::BTreeMap;
use std::mem;
use std::panic::AssertUnwindSafe;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};
use tantivy::index::{SegmentComponent, SegmentId};
use tantivy::vector::{VectorReadKind, current_vector_read_kind, current_vector_stage};

#[cfg(any(test, feature = "pg_test"))]
thread_local! {
    static VECTOR_BUFFER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts vector buffer accesses recorded by the component instrumentation in tests.
#[cfg(any(test, feature = "pg_test"))]
pub fn vector_buffer_reads() -> usize {
    VECTOR_BUFFER_READS.get()
}

const COMPONENT_NAMES: [(&str, &str); 16] = [
    ("idx", "Postings"),
    ("pos", "Positions"),
    ("term", "Term Dictionary"),
    ("fieldnorm", "Field Norms"),
    ("pnorm", "Posting Norms"),
    ("bmap", "Posting Bitmaps"),
    ("ctid_map", "CTID Map"),
    ("fast", "Columnar Fields"),
    ("store", "Document Store"),
    ("temp", "Temporary Store"),
    ("del", "Liveness Bitmap"),
    ("stats", "Segment Statistics"),
    ("vec", "Vectors"),
    ("centroids", "Centroids"),
    ("Heap", "Heap"),
    ("Metadata", "Metadata"),
];

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct S3Stats {
    pub hits: u64,
    pub requests: u64,
    pub bytes: u64,
    pub verified_bytes: u64,
    pub footer_decodes: u64,
    pub download_us: u64,
    pub wait_us: u64,
}

impl S3Stats {
    pub(crate) fn merge(&mut self, other: Self) {
        self.hits += other.hits;
        self.requests += other.requests;
        self.bytes += other.bytes;
        self.verified_bytes += other.verified_bytes;
        self.footer_decodes += other.footer_decodes;
        self.download_us += other.download_us;
        self.wait_us += other.wait_us;
    }
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct SharedBufferHits {
    s3: S3Stats,
    total: u64,
    components: [u64; COMPONENT_NAMES.len()],
    vectors: [u64; 3],
}

impl SharedBufferHits {
    pub fn merge(&mut self, other: Self) {
        self.s3.merge(other.s3);
        self.total += other.total;
        for (target, source) in self.components.iter_mut().zip(other.components) {
            *target += source;
        }
        for (target, source) in self.vectors.iter_mut().zip(other.vectors) {
            *target += source;
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct IoCounters {
    blks_hit: u64,
    blks_read: u64,
}

/// One segment's buffer counters: by component, by vector stage, and by component while the
/// reader initialized.
#[derive(Debug, Default, Clone)]
pub struct SegmentBuffers {
    components: BTreeMap<String, IoCounters>,
    stages: BTreeMap<String, IoCounters>,
    scan_init_components: BTreeMap<String, IoCounters>,
}

impl SegmentBuffers {
    fn is_empty(&self) -> bool {
        self.components.is_empty()
    }

    /// Adds a later read of the same segment.
    pub fn absorb(&mut self, later: SegmentBuffers) {
        for (target, source) in [
            (&mut self.components, later.components),
            (&mut self.stages, later.stages),
            (&mut self.scan_init_components, later.scan_init_components),
        ] {
            for (key, counters) in source {
                let total = target.entry(key).or_default();
                total.blks_hit += counters.blks_hit;
                total.blks_read += counters.blks_read;
            }
        }
    }

    /// Writes the segment's `io_<component>_*`, `buffer_*`, `blocks_fetched`, `<stage>_buffer_*`
    /// and `scan_init_io_<component>_*` EXPLAIN keys.
    pub fn write_json(&self, map: &mut serde_json::Map<String, serde_json::Value>) {
        let mut total = IoCounters::default();
        for (component, counters) in &self.components {
            total.blks_hit += counters.blks_hit;
            total.blks_read += counters.blks_read;
            let component = json_key(component);
            map.insert(
                format!("io_{component}_buffer_hits"),
                counters.blks_hit.into(),
            );
            map.insert(
                format!("io_{component}_buffer_reads"),
                counters.blks_read.into(),
            );
        }
        map.insert("buffer_hits".to_string(), total.blks_hit.into());
        map.insert("buffer_reads".to_string(), total.blks_read.into());
        map.insert(
            "blocks_fetched".to_string(),
            (total.blks_hit + total.blks_read).into(),
        );
        for (name, counters) in &self.stages {
            map.insert(format!("{name}_buffer_hits"), counters.blks_hit.into());
            map.insert(format!("{name}_buffer_reads"), counters.blks_read.into());
        }
        for (component, counters) in &self.scan_init_components {
            let component = json_key(component);
            map.insert(
                format!("scan_init_io_{component}_buffer_hits"),
                counters.blks_hit.into(),
            );
            map.insert(
                format!("scan_init_io_{component}_buffer_reads"),
                counters.blks_read.into(),
            );
        }
    }
}

/// A component name as a JSON key fragment: lowercase alphanumerics, everything else `_`.
fn json_key(component: &str) -> String {
    component
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Debug, Default)]
struct Data {
    s3: S3Stats,
    s3_only: bool,
    total: u64,
    components: BTreeMap<String, u64>,
    vector_hits: [u64; 3],
    current: SegmentBuffers,
    per_segment: BTreeMap<SegmentId, SegmentBuffers>,
    scan_init: bool,
    preserve_next_reset: bool,
    depth: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Trace(Arc<Mutex<Data>>);

#[derive(Debug, Clone)]
pub struct ComponentStats {
    trace: Trace,
    component: String,
}

pub struct Scope {
    trace: Trace,
    before: i64,
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because the body only reads the
// `pgBufferUsage` global and updates a Rust side trace behind a `parking_lot` lock, neither of
// which can raise, and it has to run on a panic too or `depth` never comes back down.
impl Drop for Scope {
    fn drop(&mut self) {
        let mut data = self.trace.0.lock();
        data.depth -= 1;
        if data.depth == 0 {
            data.total += snapshot().0.saturating_sub(self.before) as u64;
        }
    }
}

pub struct External {
    trace: Trace,
    before: i64,
    attributed: u64,
    name: &'static str,
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because the body, like `Scope`'s, only
// reads `pgBufferUsage` and attributes the difference on the trace.
impl Drop for External {
    fn drop(&mut self) {
        let mut data = self.trace.0.lock();
        if data.depth > 0 {
            let attributed = data
                .components
                .values()
                .sum::<u64>()
                .saturating_sub(self.attributed);
            let hits = (snapshot().0.saturating_sub(self.before) as u64).saturating_sub(attributed);
            *data.components.entry(self.name.into()).or_default() += hits;
        }
    }
}

pub struct ScanInitGuard {
    trace: Trace,
    before: (i64, i64),
}

// NOTE: We intentionally do NOT use `impl_safe_drop!` here because the body, like `Scope`'s, only
// reads `pgBufferUsage` and records the scan init stage on the trace.
impl Drop for ScanInitGuard {
    fn drop(&mut self) {
        let after = snapshot();
        let mut data = self.trace.0.lock();
        let current = &mut data.current;
        let attributed = current.stages.get("scan_init").copied().unwrap_or_default();
        let direct = IoCounters {
            blks_hit: (after.0.saturating_sub(self.before.0) as u64)
                .saturating_sub(attributed.blks_hit),
            blks_read: (after.1.saturating_sub(self.before.1) as u64)
                .saturating_sub(attributed.blks_read),
        };
        let stage = current.stages.entry("scan_init".into()).or_default();
        stage.blks_hit += direct.blks_hit;
        stage.blks_read += direct.blks_read;
        let component = current
            .scan_init_components
            .entry("executor".into())
            .or_default();
        component.blks_hit += direct.blks_hit;
        component.blks_read += direct.blks_read;
        data.scan_init = false;
        data.preserve_next_reset = true;
    }
}

struct ExplainTraces {
    planning: Trace,
    execution: Trace,
    workers: Option<WorkerScope>,
}

thread_local! {
    static EXPLAIN: RefCell<Option<ExplainTraces>> = const { RefCell::new(None) };
    static PLANNING: Cell<bool> = const { Cell::new(false) };
    static WORKER: OnceCell<Option<Trace>> = const { OnceCell::new() };
    static EXIT_REGISTERED: OnceCell<()> = const { OnceCell::new() };
}

// Gather can run a private index scan without any parallel-aware ParadeDB node.
// Each leader owns a slot for the duration of EXPLAIN ANALYZE, including rescans.
static SLOTS: AtomicPtr<PgSpinLock<WorkerSlot>> = AtomicPtr::new(ptr::null_mut());
static SCOPE: GucSetting<i32> = GucSetting::<i32>::new(0);

#[derive(Default)]
struct WorkerSlot {
    sequence: i32,
    active: Option<WorkerStats>,
    next: Option<NestedSlot>,
}

// Only the leader extends this chain. A slot is reused at each nesting depth
// and stays mapped through the worker's transaction callbacks.
#[derive(Clone, Copy)]
struct NestedSlot {
    session: pg_sys::dsm_handle,
    offset: pg_sys::dsa_pointer,
}

impl NestedSlot {
    fn allocate(parent: &PgSpinLock<WorkerSlot>) -> &'static PgSpinLock<WorkerSlot> {
        unsafe {
            if pg_sys::CurrentSession.is_null() {
                error!("nested EXPLAIN worker I/O requires a PostgreSQL session");
            }
            let session = pg_sys::GetSessionDsmHandle();
            if session == pg_sys::DSM_HANDLE_INVALID {
                error!("could not allocate session memory for nested EXPLAIN worker I/O");
            }
            let area = (*pg_sys::CurrentSession).area;
            let offset =
                pg_sys::dsa_allocate_extended(area, size_of::<PgSpinLock<WorkerSlot>>(), 0);
            let slot = pg_sys::dsa_get_address(area, offset).cast::<PgSpinLock<WorkerSlot>>();
            slot.write(PgSpinLock::new(WorkerSlot::default()));
            parent.lock().next = Some(Self { session, offset });
            &*slot
        }
    }

    fn get(self) -> &'static PgSpinLock<WorkerSlot> {
        unsafe {
            let Some(session) = pg_sys::CurrentSession.as_ref() else {
                error!("nested EXPLAIN worker I/O requires a PostgreSQL session");
            };
            if session.segment.is_null()
                || pg_sys::dsm_segment_handle(session.segment) != self.session
            {
                error!("nested EXPLAIN worker I/O belongs to another session");
            }
            &*pg_sys::dsa_get_address(session.area, self.offset).cast::<PgSpinLock<WorkerSlot>>()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WorkerKey {
    leader: i32,
    started: pg_sys::TimestampTz,
    token: i32,
}

struct WorkerStats {
    key: WorkerKey,
    stats: S3Stats,
}

// Only fixed-size values, shared by backends running the same extension binary.
unsafe impl PGRXSharedMemory for WorkerSlot {}

impl WorkerSlot {
    fn count() -> usize {
        unsafe { pg_sys::MaxBackends as usize }
    }

    fn get(index: usize) -> Option<&'static PgSpinLock<Self>> {
        let slots = SLOTS.load(Ordering::Acquire);
        if slots.is_null() || index >= Self::count() {
            return None;
        }
        Some(unsafe { &*slots.add(index) })
    }

    fn leader_index(id: i32) -> Option<usize> {
        // BackendId is one-based. ProcNumber is zero-based.
        #[cfg(any(feature = "pg15", feature = "pg16"))]
        let id = id - 1;
        (0..unsafe { pg_sys::MaxBackends })
            .contains(&id)
            .then_some(id as usize)
    }

    fn destination(key: WorkerKey) -> Option<&'static PgSpinLock<Self>> {
        let mut slot = Self::get(Self::leader_index(key.leader)?)?;
        loop {
            let state = slot.lock();
            let owner = state.active.as_ref()?.key;
            if owner == key {
                return Some(slot);
            }
            if owner.leader != key.leader || owner.started != key.started {
                return None;
            }
            let next = state.next?;
            drop(state);
            slot = next.get();
        }
    }

    fn attach() -> Option<Trace> {
        if unsafe { pg_sys::ParallelWorkerNumber } < 0 {
            return None;
        }
        let token = SCOPE.get();
        if token == 0 {
            return None;
        }
        let key = WorkerKey {
            leader: unsafe { LEADER_SLOT },
            started: unsafe { pg_sys::GetCurrentStatementStartTimestamp() },
            token,
        };
        let slot = Self::destination(key)?;
        // A caught worker error can still owe I/O.
        for event in [
            PgXactCallbackEvent::ParallelPreCommit,
            PgXactCallbackEvent::ParallelAbort,
        ] {
            let slot = AssertUnwindSafe(slot);
            register_xact_callback(event, move || {
                let Some(stats) = WORKER.with(|t| t.get()?.as_ref().map(Trace::take_s3)) else {
                    return;
                };
                if let Some(active) = slot.lock().active.as_mut()
                    && active.key == key
                {
                    active.stats.merge(stats);
                }
            });
        }
        Some(Trace::s3_only())
    }
}

struct WorkerScope {
    slot: &'static PgSpinLock<WorkerSlot>,
    previous: i32,
}

impl WorkerScope {
    // FATAL exits without unwinding the EXPLAIN guards.
    unsafe extern "C-unwind" fn release_on_exit(_code: i32, _arg: pg_sys::Datum) {
        let leader = unsafe { MY_SLOT };
        let Some(root) = WorkerSlot::leader_index(leader).and_then(WorkerSlot::get) else {
            return;
        };
        let mut state = root.lock();
        state.active = None;
        state.next = None;
    }

    fn begin() -> Option<Self> {
        if unsafe { pg_sys::ParallelWorkerNumber } >= 0 {
            return None;
        }
        let leader = unsafe { MY_SLOT };
        let mut slot = WorkerSlot::get(WorkerSlot::leader_index(leader)?)?;
        EXIT_REGISTERED.with(|registered| {
            registered.get_or_init(|| unsafe {
                pg_sys::before_shmem_exit(Some(Self::release_on_exit), pg_sys::Datum::from(0));
            });
        });
        let started = unsafe { pg_sys::GetCurrentStatementStartTimestamp() };
        let mut state = slot.lock();
        state.sequence = state.sequence.checked_add(1).unwrap_or(1);
        let key = WorkerKey {
            leader,
            started,
            token: state.sequence,
        };
        while state.active.is_some() {
            let next = state.next;
            drop(state);
            slot = next.map_or_else(|| NestedSlot::allocate(slot), NestedSlot::get);
            state = slot.lock();
        }
        state.active = Some(WorkerStats {
            key,
            stats: S3Stats::default(),
        });
        Some(Self {
            slot,
            previous: unsafe { SCOPE.as_ptr().replace(key.token) },
        })
    }

    fn take(&self) -> S3Stats {
        self.slot
            .lock()
            .active
            .as_mut()
            .map(|s| mem::take(&mut s.stats))
            .unwrap_or_default()
    }
}

// Do not use impl_safe_drop here. Restore nested counters even during unwind.
// The locks guard only updates to pinned slots.
impl Drop for WorkerScope {
    fn drop(&mut self) {
        unsafe { SCOPE.as_ptr().write(self.previous) };
        self.slot.lock().active = None;
    }
}

pub struct ExplainIo(Option<ExplainTraces>);

impl ExplainIo {
    pub(crate) fn register_scope() {
        let name = c"pg_search.s3_explain_scope";
        GucRegistry::define_int_guc(
            name,
            c"EXPLAIN worker accounting scope",
            c"Reserved for PostgreSQL parallel worker startup.",
            &SCOPE,
            0,
            i32::MAX,
            GucContext::SuBackend,
            GucFlags::NO_SHOW_ALL
                | GucFlags::NO_RESET_ALL
                | GucFlags::SUPERUSER_ONLY
                | GucFlags::DISALLOW_IN_FILE
                | GucFlags::DISALLOW_IN_AUTO_FILE
                | GucFlags::from_bits_retain(pg_sys::GUC_ALLOW_IN_PARALLEL as i32),
        );
        // SerializeGUCState skips compiled defaults. Seed the source once,
        // then swap only our backend-local integer for the lifetime of a scope.
        unsafe {
            pg_sys::SetConfigOption(
                name.as_ptr(),
                c"0".as_ptr(),
                pg_sys::GucContext::PGC_SU_BACKEND,
                pg_sys::GucSource::PGC_S_OVERRIDE,
            );
        }
    }

    fn bytes() -> usize {
        WorkerSlot::count() * size_of::<PgSpinLock<WorkerSlot>>()
    }

    /// # Safety
    /// Called by the S3 shared memory request hook.
    pub unsafe fn request_shmem() {
        unsafe { pg_sys::RequestAddinShmemSpace(Self::bytes()) };
    }

    /// # Safety
    /// Called by the S3 shared memory startup hook before workers can attach.
    pub unsafe fn init_shmem() {
        unsafe {
            let mut found = false;
            let slots = pg_sys::ShmemInitStruct(
                c"pg_search_s3_explain".as_ptr(),
                Self::bytes(),
                &mut found,
            )
            .cast::<PgSpinLock<WorkerSlot>>();
            if !found {
                for i in 0..WorkerSlot::count() {
                    slots.add(i).write(PgSpinLock::new(WorkerSlot::default()));
                }
            }
            SLOTS.store(slots, Ordering::Release);
        }
    }

    pub fn begin(analyze: bool) -> Self {
        Self(EXPLAIN.replace(Some(ExplainTraces {
            planning: Trace::s3_only(),
            execution: Trace::s3_only(),
            workers: if analyze { WorkerScope::begin() } else { None },
        })))
    }

    pub fn take() -> Option<(S3Stats, S3Stats)> {
        EXPLAIN.with_borrow(|traces| {
            let traces = traces.as_ref()?;
            let mut execution = traces.execution.take_s3();
            if let Some(workers) = &traces.workers {
                execution.merge(workers.take());
            }
            Some((traces.planning.take_s3(), execution))
        })
    }
}

// Do not use impl_safe_drop here. The Rust trace must be restored even on errors.
impl Drop for ExplainIo {
    fn drop(&mut self) {
        EXPLAIN.replace(self.0.take());
    }
}

pub struct PlanningIo(bool);

impl PlanningIo {
    pub fn enter() -> Self {
        Self(PLANNING.replace(true))
    }

    // Recursive EXPLAIN estimates reuse an execution reader, whose handles
    // still record into the scan trace.
    pub fn with_scan<T>(scan: Option<&Trace>, estimate: impl FnOnce() -> T) -> T {
        let planning = EXPLAIN.with_borrow(|traces| traces.as_ref().map(|t| t.planning.clone()));
        let Some((scan, planning)) = scan.zip(planning) else {
            return estimate();
        };
        let execution = scan.take_s3();
        let result = estimate();
        let added = mem::replace(&mut scan.0.lock().s3, execution);
        planning.record_s3(added);
        result
    }
}

// Do not use impl_safe_drop here. A failed plan must also restore the previous phase.
impl Drop for PlanningIo {
    fn drop(&mut self) {
        PLANNING.set(self.0);
    }
}

impl Trace {
    pub fn current_explain() -> Option<Self> {
        EXPLAIN.with_borrow(|traces| {
            let Some(traces) = traces else {
                return WORKER.with(|worker| worker.get_or_init(WorkerSlot::attach).clone());
            };
            Some(if PLANNING.get() {
                traces.planning.clone()
            } else {
                traces.execution.clone()
            })
        })
    }

    pub fn s3_only() -> Self {
        Self(Arc::new(Mutex::new(Data {
            s3_only: true,
            ..Default::default()
        })))
    }

    pub fn record_s3(&self, stats: S3Stats) {
        self.0.lock().s3.merge(stats);
    }

    pub fn s3(&self) -> S3Stats {
        self.0.lock().s3
    }

    fn take_s3(&self) -> S3Stats {
        mem::take(&mut self.0.lock().s3)
    }

    pub fn enter(&self) -> Scope {
        self.0.lock().depth += 1;
        Scope {
            trace: self.clone(),
            before: snapshot().0,
        }
    }

    pub fn component(&self, component: &SegmentComponent) -> ComponentStats {
        ComponentStats {
            trace: self.clone(),
            component: component.to_string(),
        }
    }

    pub fn external(&self, name: &'static str) -> External {
        External {
            trace: self.clone(),
            before: snapshot().0,
            attributed: self.0.lock().components.values().sum(),
            name,
        }
    }

    pub fn begin_scan_init(&self) -> ScanInitGuard {
        let mut data = self.0.lock();
        data.current = SegmentBuffers::default();
        data.per_segment.clear();
        data.scan_init = true;
        data.preserve_next_reset = false;
        ScanInitGuard {
            trace: self.clone(),
            before: snapshot(),
        }
    }

    pub fn reset(&self) {
        let mut data = self.0.lock();
        if std::mem::take(&mut data.preserve_next_reset) {
            return;
        }
        data.current = SegmentBuffers::default();
        data.per_segment.clear();
    }

    pub fn end_segment(&self, segment_id: SegmentId) {
        let mut data = self.0.lock();
        let current = std::mem::take(&mut data.current);
        if data.s3_only {
            return;
        }
        data.per_segment
            .entry(segment_id)
            .or_default()
            .absorb(current);
    }

    /// Takes the buffer counters of every segment ended since the last reset, leaving out
    /// segments that read no component.
    pub fn take_segments(&self) -> BTreeMap<SegmentId, SegmentBuffers> {
        let mut per_segment = std::mem::take(&mut self.0.lock().per_segment);
        per_segment.retain(|_, buffers| !buffers.is_empty());
        per_segment
    }

    pub fn hits(&self) -> Vec<(String, u64)> {
        let data = self.0.lock();
        let mut hits: Vec<_> = data
            .components
            .iter()
            .filter(|(_, hits)| **hits > 0)
            .map(|(component, hits)| {
                let name = COMPONENT_NAMES
                    .iter()
                    .find(|(key, _)| *key == component)
                    .map(|(_, name)| *name)
                    .unwrap_or(component);
                (name.to_owned(), *hits)
            })
            .collect();
        hits.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        hits.insert(0, ("Total".into(), data.total));
        let other = data.total.saturating_sub(data.components.values().sum());
        if other > 0 {
            hits.push(("Other".into(), other));
        }
        hits
    }

    pub fn shared_hits(&self) -> SharedBufferHits {
        let data = self.0.lock();
        SharedBufferHits {
            s3: data.s3,
            total: data.total,
            components: COMPONENT_NAMES
                .map(|(key, _)| data.components.get(key).copied().unwrap_or(0)),
            vectors: data.vector_hits,
        }
    }

    pub fn merge_hits(&self, hits: SharedBufferHits) {
        let mut data = self.0.lock();
        data.s3.merge(hits.s3);
        data.total += hits.total;
        for ((key, _), count) in COMPONENT_NAMES.iter().zip(hits.components) {
            if count > 0 {
                *data.components.entry((*key).into()).or_default() += count;
            }
        }
        for (target, source) in data.vector_hits.iter_mut().zip(hits.vectors) {
            *target += source;
        }
    }

    pub fn vector_hits(&self) -> [(&'static str, u64); 4] {
        let data = self.0.lock();
        let [layer0, layer1, full_precision] = data.vector_hits;
        let other =
            data.components.get("vec").copied().unwrap_or(0) - data.vector_hits.iter().sum::<u64>();
        [
            ("Quantized Layer 0", layer0),
            ("Quantized Layer 1", layer1),
            ("Full Precision", full_precision),
            ("Other", other),
        ]
    }

    #[cfg(any(test, feature = "pg_test"))]
    pub fn set_vector_hits_for_test(&self, layers: [u64; 3]) {
        self.0.lock().vector_hits = layers;
    }
}

impl ComponentStats {
    pub fn buffer<R>(&self, read: impl FnOnce() -> R) -> R {
        #[cfg(any(test, feature = "pg_test"))]
        if self.component == "vec" {
            VECTOR_BUFFER_READS.set(VECTOR_BUFFER_READS.get() + 1);
        }
        let before = snapshot();
        let result = read();
        let after = snapshot();
        let delta = IoCounters {
            blks_hit: after.0.saturating_sub(before.0) as u64,
            blks_read: after.1.saturating_sub(before.1) as u64,
        };
        let mut data = self.trace.0.lock();
        let slot = data
            .current
            .components
            .entry(self.component.clone())
            .or_default();
        slot.blks_hit += delta.blks_hit;
        slot.blks_read += delta.blks_read;
        let stage = if data.scan_init {
            Some("scan_init".into())
        } else {
            current_vector_stage().name()
        };
        if let Some(stage) = stage {
            let slot = data.current.stages.entry(stage.into()).or_default();
            slot.blks_hit += delta.blks_hit;
            slot.blks_read += delta.blks_read;
            if data.scan_init {
                let slot = data
                    .current
                    .scan_init_components
                    .entry(self.component.clone())
                    .or_default();
                slot.blks_hit += delta.blks_hit;
                slot.blks_read += delta.blks_read;
            }
        }
        if data.depth > 0 {
            *data.components.entry(self.component.clone()).or_default() += delta.blks_hit;
            if self.component == "vec" {
                let slot = match current_vector_read_kind() {
                    VectorReadKind::QuantizedLayer(0) => Some(0),
                    VectorReadKind::QuantizedLayer(1) => Some(1),
                    VectorReadKind::FullPrecision => Some(2),
                    _ => None,
                };
                if let Some(slot) = slot {
                    data.vector_hits[slot] += delta.blks_hit;
                }
            }
        }
        result
    }
}

fn snapshot() -> (i64, i64) {
    unsafe {
        let usage = std::ptr::addr_of!(pg_sys::pgBufferUsage).read();
        (usage.shared_blks_hit, usage.shared_blks_read)
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;

    #[pgrx::pg_test]
    fn recursive_estimates_charge_only_additional_reads_to_planning() {
        let _statement = ExplainIo::begin(false);
        let _planning = PlanningIo::enter();
        let scan = Trace::s3_only();
        let record = |trace: &Trace, bytes| {
            trace.record_s3(S3Stats {
                requests: 1,
                bytes,
                ..Default::default()
            })
        };
        record(&Trace::current_explain().unwrap(), 10);
        record(&scan, 20);
        PlanningIo::with_scan(Some(&scan), || record(&scan, 30));
        let (planning, execution) = ExplainIo::take().unwrap();
        assert_eq!((planning.requests, planning.bytes), (2, 40));
        assert_eq!((scan.s3().requests, scan.s3().bytes), (1, 20));
        assert_eq!((execution.requests, execution.bytes), (0, 0));
    }

    /// The EXPLAIN keys of each segment the trace ended since its last reset.
    fn segment_json(trace: &Trace) -> BTreeMap<SegmentId, serde_json::Value> {
        trace
            .take_segments()
            .into_iter()
            .map(|(segment, buffers)| {
                let mut map = serde_json::Map::new();
                buffers.write_json(&mut map);
                (segment, serde_json::Value::Object(map))
            })
            .collect()
    }

    fn read_buffers(stats: Option<&ComponentStats>, hits: i64, reads: i64) {
        let read = || unsafe {
            pg_sys::pgBufferUsage.shared_blks_hit += hits;
            pg_sys::pgBufferUsage.shared_blks_read += reads;
        };
        match stats {
            Some(stats) => stats.buffer(read),
            None => read(),
        }
    }

    #[pgrx::pg_test]
    fn component_handles_share_buffer_counts_without_double_counting() {
        let trace = Trace::default();
        let vectors = trace.component(&SegmentComponent::Custom("vec".into()));
        let centroids = trace.component(&SegmentComponent::Custom("centroids".into()));
        let ctids = trace.component(&SegmentComponent::Custom("ctid_map".into()));
        {
            let _scope = trace.enter();
            let _metadata = trace.external("Metadata");
            read_buffers(Some(&vectors), 2, 1);
            read_buffers(Some(&centroids), 3, 2);
            read_buffers(Some(&vectors), 5, 0);
            read_buffers(Some(&ctids), 7, 0);
            read_buffers(None, 11, 0);
        }
        let hits: BTreeMap<_, _> = trace.hits().into_iter().collect();
        assert_eq!(hits["Total"], 28);
        assert_eq!(hits["Vectors"], 7);
        assert_eq!(trace.vector_hits().map(|(_, hits)| hits), [0, 0, 0, 7]);
        assert_eq!(hits["Centroids"], 3);
        assert_eq!(hits["CTID Map"], 7);
        assert_eq!(hits["Metadata"], 11);
        assert!(!hits.contains_key("Other"));
        let segment = SegmentId::generate_random();
        trace.end_segment(segment);
        let info = segment_json(&trace);
        let counters = &info[&segment];
        assert_eq!(counters["io_vec_buffer_hits"], hits["Vectors"]);
        assert_eq!(counters["io_vec_buffer_reads"], 1);
        assert_eq!(counters["io_centroids_buffer_hits"], hits["Centroids"]);
        assert_eq!(counters["io_centroids_buffer_reads"], 2);
        assert_eq!(counters["io_ctid_map_buffer_hits"], hits["CTID Map"]);
        assert_eq!(counters["buffer_hits"], 17);
        assert_eq!(counters["buffer_reads"], 3);
        assert_eq!(counters["blocks_fetched"], 20);
    }

    #[pgrx::pg_test]
    fn interleaved_segments_accumulate_buffer_counts() {
        let trace = Trace::default();
        let vectors = trace.component(&SegmentComponent::Custom("vec".into()));
        let first = SegmentId::generate_random();
        let second = SegmentId::generate_random();
        let _init = trace.begin_scan_init();
        for (segment, hits, reads) in [(first, 2, 1), (second, 7, 3), (first, 5, 2)] {
            read_buffers(Some(&vectors), hits, reads);
            trace.end_segment(segment);
        }
        let info = segment_json(&trace);
        for segment in [first, second] {
            for name in [
                "buffer_hits",
                "io_vec_buffer_hits",
                "scan_init_buffer_hits",
                "scan_init_io_vec_buffer_hits",
            ] {
                assert_eq!(info[&segment][name], 7, "{name}");
            }
            for name in [
                "buffer_reads",
                "io_vec_buffer_reads",
                "scan_init_buffer_reads",
                "scan_init_io_vec_buffer_reads",
            ] {
                assert_eq!(info[&segment][name], 3, "{name}");
            }
            assert_eq!(info[&segment]["blocks_fetched"], 10);
        }
    }

    #[pgrx::pg_test]
    fn reader_init_counts_survive_without_an_execution_scope() {
        let trace = Trace::default();
        let vectors = trace.component(&SegmentComponent::Custom("vec".into()));
        {
            let _init = trace.begin_scan_init();
            read_buffers(Some(&vectors), 2, 3);
            read_buffers(None, 4, 0);
        }
        trace.reset();
        let segment = SegmentId::generate_random();
        trace.end_segment(segment);
        let info = segment_json(&trace);
        let counters = &info[&segment];
        assert_eq!(counters["io_vec_buffer_hits"], 2);
        assert_eq!(counters["io_vec_buffer_reads"], 3);
        assert_eq!(counters["scan_init_buffer_hits"], 6);
        assert_eq!(counters["scan_init_buffer_reads"], 3);
        assert_eq!(counters["scan_init_io_vec_buffer_hits"], 2);
        assert_eq!(counters["scan_init_io_executor_buffer_hits"], 4);
        assert_eq!(trace.hits(), vec![("Total".into(), 0)]);
    }

    #[pgrx::pg_test]
    fn interleaved_scans_keep_components_and_segment_counters_separate() {
        let outer = Trace::default();
        let inner = Trace::default();
        let vectors = outer.component(&SegmentComponent::Custom("vec".into()));
        let centroids = inner.component(&SegmentComponent::Custom("centroids".into()));
        {
            let _outer = outer.enter();
            read_buffers(Some(&vectors), 2, 1);
            {
                let _inner = inner.enter();
                read_buffers(Some(&centroids), 3, 2);
                inner.reset();
                read_buffers(Some(&centroids), 4, 0);
            }
            read_buffers(Some(&vectors), 5, 0);
        }
        let hits: BTreeMap<_, _> = outer.hits().into_iter().collect();
        assert_eq!(hits["Total"], 14);
        assert_eq!(hits["Vectors"], 7);
        assert_eq!(hits["Other"], 7);
        assert!(!hits.contains_key("Centroids"));
        let hits: BTreeMap<_, _> = inner.hits().into_iter().collect();
        assert_eq!(hits["Total"], 7);
        assert_eq!(hits["Centroids"], 7);
        assert!(!hits.contains_key("Vectors"));
        let segment = SegmentId::generate_random();
        for (trace, component, hits) in [
            (outer, "io_vec_buffer_hits", 7),
            (inner, "io_centroids_buffer_hits", 4),
        ] {
            trace.end_segment(segment);
            let info = segment_json(&trace);
            assert_eq!(info[&segment][component], hits);
            assert_eq!(info[&segment]["buffer_hits"], hits);
        }
    }

    #[pgrx::pg_test]
    fn execution_scope_restores_after_unwind() {
        let trace = Trace::default();
        let vectors = trace.component(&SegmentComponent::Custom("vec".into()));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _scope = trace.enter();
            read_buffers(Some(&vectors), 2, 1);
            panic!("test unwind");
        }));
        assert_eq!(trace.0.lock().depth, 0);
        read_buffers(Some(&vectors), 7, 0);
        let hits: BTreeMap<_, _> = trace.hits().into_iter().collect();
        assert_eq!(hits["Total"], 2);
        assert_eq!(hits["Vectors"], 2);
    }

    #[pgrx::pg_test]
    fn repeated_and_nested_execution_scopes_count_once() {
        let trace = Trace::default();
        let vectors = trace.component(&SegmentComponent::Custom("vec".into()));
        {
            let _scope = trace.enter();
            read_buffers(Some(&vectors), 2, 0);
            {
                let _nested = trace.enter();
                read_buffers(Some(&vectors), 3, 0);
            }
        }
        {
            let _rescan = trace.enter();
            read_buffers(Some(&vectors), 5, 0);
        }
        let hits: BTreeMap<_, _> = trace.hits().into_iter().collect();
        assert_eq!(hits["Total"], 10);
        assert_eq!(hits["Vectors"], 10);
        assert!(!hits.contains_key("Other"));
    }
}
