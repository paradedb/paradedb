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
use pgrx::pg_sys;
use std::collections::BTreeMap;
use std::sync::Arc;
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
    pub download_us: u64,
    pub wait_us: u64,
}

impl S3Stats {
    fn merge(&mut self, other: Self) {
        self.hits += other.hits;
        self.requests += other.requests;
        self.bytes += other.bytes;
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

impl Trace {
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
