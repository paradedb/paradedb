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

//! Per-segment vector scan statistics of one scan: tantivy's typed [`ProbeStats`] per segment
//! plus the counters Postgres owns, from which the `Segment Info` JSON and the [`ProbeSummary`]
//! are derived.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use tantivy::index::SegmentId;
use tantivy::vector::{ProbeStats, ProbeSummary};

use crate::index::reader::io_stats::SegmentBuffers;

// --- One segment ---

/// One segment's statistics in this process.
#[derive(Debug, Default)]
struct SegmentScanStats {
    probe: ProbeStats,
    /// Reader initialization charged to the segment, on top of the probe's own.
    reader_init_ns: u64,
    /// Result assembly the executor measured after the probes, when charged to this segment.
    executor_assembly_ns: Option<u64>,
    /// Buffer counters, when the scan traced buffers.
    buffers: Option<SegmentBuffers>,
}

impl SegmentScanStats {
    /// Folds a later pull's statistics of the same segment in.
    fn absorb(&mut self, later: SegmentScanStats) {
        let SegmentScanStats {
            probe,
            reader_init_ns,
            executor_assembly_ns,
            buffers,
        } = later;
        self.probe.absorb(probe);
        self.reader_init_ns = self.reader_init_ns.saturating_add(reader_init_ns);
        if let Some(later) = executor_assembly_ns {
            let earlier = self.executor_assembly_ns.unwrap_or(0);
            self.executor_assembly_ns = Some(earlier.saturating_add(later));
        }
        if let Some(later) = buffers {
            self.add_buffers(later);
        }
    }

    fn add_buffers(&mut self, later: SegmentBuffers) {
        match &mut self.buffers {
            Some(earlier) => earlier.absorb(later),
            None => self.buffers = Some(later),
        }
    }

    /// The segment's `Segment Info` JSON: the serialized probe with the Postgres-owned counters
    /// added.
    fn segment_info(&self) -> Value {
        let mut value = serde_json::to_value(&self.probe).expect("ProbeStats should serialize");
        let Value::Object(map) = &mut value else {
            unreachable!("ProbeStats serializes to a JSON object");
        };
        map.insert(
            "scan_init_ns".to_string(),
            self.probe
                .scan_init_ns
                .saturating_add(self.reader_init_ns)
                .into(),
        );
        if let Some(buffers) = &self.buffers {
            buffers.write_json(map);
        }
        if let Some(executor) = self.executor_assembly_ns {
            let probe = self.probe.result_assembly_ns.unwrap_or(0);
            map.insert(
                "result_assembly_ns".to_string(),
                probe.saturating_add(executor).into(),
            );
        }
        value
    }

    /// Nanoseconds across every timed stage, the Postgres-owned ones included.
    fn elapsed_ns(&self) -> u64 {
        self.probe
            .elapsed_ns()
            .saturating_add(self.reader_init_ns)
            .saturating_add(self.executor_assembly_ns.unwrap_or(0))
    }
}

// --- One scan ---

/// Vector scan statistics per segment, for the segments this process searched and those other
/// processes published.
///
/// Each segment is searched by one process, so published segments never repeat a local one.
#[derive(Debug, Default)]
pub struct VectorScanStats {
    segments: BTreeMap<SegmentId, SegmentScanStats>,
    published: BTreeMap<SegmentId, Value>,
    published_summary: ProbeSummary,
}

/// Keys of a published segment's DSM entry.
const PUBLISHED_INFO: &str = "info";
const PUBLISHED_SUMMARY: &str = "summary";

impl VectorScanStats {
    /// Records one segment's statistics from a probe, folding a repeat probe in.
    pub fn record(&mut self, segment: SegmentId, stats: ProbeStats) {
        self.absorb_segment(
            segment,
            SegmentScanStats {
                probe: stats,
                ..SegmentScanStats::default()
            },
        );
    }

    /// Charges reader initialization to a recorded segment.
    pub fn add_reader_init_ns(&mut self, segment: SegmentId, elapsed_ns: u64) {
        if let Some(stats) = self.segments.get_mut(&segment) {
            stats.reader_init_ns = stats.reader_init_ns.saturating_add(elapsed_ns);
        }
    }

    /// Adds buffer counters to the recorded segments; counters of other segments are dropped.
    pub fn record_buffers(&mut self, buffers: BTreeMap<SegmentId, SegmentBuffers>) {
        for (segment, buffers) in buffers {
            if let Some(stats) = self.segments.get_mut(&segment) {
                stats.add_buffers(buffers);
            }
        }
    }

    /// Charges executor result assembly to the first recorded segment.
    pub fn add_result_assembly_ns(&mut self, elapsed_ns: u64) {
        if let Some(mut first) = self.segments.first_entry() {
            let stats = first.get_mut();
            let earlier = stats.executor_assembly_ns.unwrap_or(0);
            stats.executor_assembly_ns = Some(earlier.saturating_add(elapsed_ns));
        }
    }

    /// Adds another pull's statistics from this process.
    pub fn extend(&mut self, other: VectorScanStats) {
        let VectorScanStats {
            segments,
            published,
            published_summary,
        } = other;
        for (segment, stats) in segments {
            self.absorb_segment(segment, stats);
        }
        self.published.extend(published);
        self.published_summary.merge(&published_summary);
    }

    fn absorb_segment(&mut self, segment: SegmentId, stats: SegmentScanStats) {
        match self.segments.get_mut(&segment) {
            Some(earlier) => earlier.absorb(stats),
            None => {
                self.segments.insert(segment, stats);
            }
        }
    }

    /// Whether no segment was recorded or published.
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty() && self.published.is_empty()
    }

    /// Per-segment `Segment Info` JSON, local and published segments together.
    pub fn segment_info(&self) -> BTreeMap<SegmentId, Value> {
        let mut info = self.published.clone();
        info.extend(
            self.segments
                .iter()
                .map(|(segment, stats)| (*segment, stats.segment_info())),
        );
        info
    }

    /// Statistics summed over local and published segments.
    pub fn summary(&self) -> ProbeSummary {
        let mut summary = self.published_summary.clone();
        for stats in self.segments.values() {
            summary.add(&stats.probe);
        }
        summary
    }

    /// Nanoseconds across every timed stage of the local segments.
    pub fn stage_elapsed_ns(&self) -> u64 {
        self.segments
            .values()
            .fold(0, |total, stats| total.saturating_add(stats.elapsed_ns()))
    }

    /// Each local segment's DSM entry for the leader: its `Segment Info` JSON and its summary.
    pub fn published_entries(&self) -> BTreeMap<SegmentId, Value> {
        self.segments
            .iter()
            .map(|(segment, stats)| {
                let mut summary = ProbeSummary::default();
                summary.add(&stats.probe);
                let mut entry = Map::new();
                entry.insert(PUBLISHED_INFO.to_string(), stats.segment_info());
                entry.insert(
                    PUBLISHED_SUMMARY.to_string(),
                    serde_json::to_value(summary).expect("ProbeSummary should serialize"),
                );
                (*segment, Value::Object(entry))
            })
            .collect()
    }

    /// Adds the DSM entries other processes published with
    /// [`VectorScanStats::published_entries`]; an entry that does not parse is skipped.
    pub fn add_published(&mut self, entries: BTreeMap<SegmentId, Value>) {
        for (segment, entry) in entries {
            let Value::Object(mut entry) = entry else {
                continue;
            };
            let (Some(info), Some(summary)) = (
                entry.remove(PUBLISHED_INFO),
                entry.remove(PUBLISHED_SUMMARY),
            ) else {
                continue;
            };
            let Ok(summary) = serde_json::from_value::<ProbeSummary>(summary) else {
                continue;
            };
            self.published.insert(segment, info);
            self.published_summary.merge(&summary);
        }
    }
}

// --- EXPLAIN inputs ---

/// What EXPLAIN shows for one vector scan: summed probe counters, the filter plans its tasks
/// used, and the vector field's quantization schedule.
#[derive(Debug, Default, Clone)]
pub struct VectorScanSummary {
    pub probe: ProbeSummary,
    /// Each filter plan's label with the number of tasks that used it; empty when the scan is
    /// unfiltered.
    pub filtering: Vec<(&'static str, u64)>,
    pub layers: Option<Vec<u8>>,
}

/// Segments of one kind: how many, their live documents, and the smallest and largest.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KindCount {
    pub count: u64,
    pub docs: u64,
    pub min: u64,
    pub max: u64,
}

impl KindCount {
    /// Counts one segment of `docs` live documents.
    pub fn add(&mut self, docs: u64) {
        self.min = if self.count == 0 {
            docs
        } else {
            self.min.min(docs)
        };
        self.max = self.max.max(docs);
        self.count += 1;
        self.docs += docs;
    }
}

/// A reader's segments split into immutable (on disk) and mutable (rebuilt from the table).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SegmentKinds {
    pub immutable: KindCount,
    pub mutable: KindCount,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;
    use tantivy::index::SegmentId;
    use tantivy::vector::{
        ProbeStats, ProbeSummary, ProbeTermination, RouterMetrics, SegmentScanKind, VectorIoStats,
    };

    use super::VectorScanStats;

    fn quantized(candidates: usize, approximate: usize, exact: usize) -> RouterMetrics {
        RouterMetrics::QuantizedStacked {
            candidate_count: candidates,
            lists_scanned: 1,
            approximate_scored: approximate,
            approximate_members_scored: approximate,
            exact_scored: exact,
        }
    }

    /// Repeat probes of one segment add counters and durations and keep its inventory.
    #[test]
    fn repeat_probes_add_counters_and_keep_inventory() {
        let segment = SegmentId::from_bytes([1; 16]);
        let mut stats = VectorScanStats::default();
        stats.record(segment, {
            let mut probe = ProbeStats::default();
            probe.kind = SegmentScanKind::Ivf;
            probe.candidates_scored = 10;
            probe.routing = Some(quantized(3, 24, 6));
            probe.routing_ns = 20;
            probe.work_charged = 1.25;
            probe.segment_rows = Some(100);
            probe.segment_clusters = Some(2);
            probe.termination = ProbeTermination::Ceiling;
            probe
        });
        stats.record(segment, {
            let mut probe = ProbeStats::default();
            probe.kind = SegmentScanKind::Ivf;
            probe.candidates_scored = 7;
            probe.routing = Some(quantized(2, 16, 4));
            probe.routing_ns = 30;
            probe.work_charged = 0.75;
            probe.segment_rows = Some(80);
            probe.segment_clusters = Some(3);
            probe.termination = ProbeTermination::QuantizedRecall;
            probe
        });

        let value = &stats.segment_info()[&segment];
        assert_eq!(value["candidates_scored"], 17);
        assert_eq!(value["routing_kind"], "quantized_stacked");
        assert_eq!(value["routing_approximate_members_scored"], 40);
        assert_eq!(value["routing_approximate_pruned"], 30);
        assert_eq!(value["routing_exact_scored"], 10);
        assert_eq!(value["routing_exact_pruned"], 5);
        assert_eq!(value["routing_candidate_count"], 5);
        assert_eq!(value["routing_ns"], 50);
        assert_eq!(value["work_charged"], 2.0);
        assert_eq!(value["segment_rows"], 100);
        assert_eq!(value["segment_clusters"], 3);
        assert_eq!(value["termination"], "QuantizedRecall");
    }

    /// Statistics of different segments stay apart.
    #[test]
    fn segments_stay_separate() {
        let first = SegmentId::from_bytes([1; 16]);
        let second = SegmentId::from_bytes([2; 16]);
        let mut stats = VectorScanStats::default();
        for (segment, candidates) in [(first, 5), (second, 8)] {
            stats.record(segment, {
                let mut probe = ProbeStats::default();
                probe.candidates_scored = candidates;
                probe
            });
        }

        let info = stats.segment_info();
        assert_eq!(info[&first]["candidates_scored"], 5);
        assert_eq!(info[&second]["candidates_scored"], 8);
    }

    /// Stage time sums the probe's stages and the Postgres-owned ones.
    #[test]
    fn stage_elapsed_sums_stage_timings() {
        let segment = SegmentId::from_bytes([1; 16]);
        let mut stats = VectorScanStats::default();
        stats.record(segment, {
            let mut probe = ProbeStats::default();
            probe.scan_init_ns = 10;
            probe.non_vector_search_ns = 20;
            probe.routing_ns = 30;
            probe.result_assembly_ns = Some(1);
            probe.candidates_scored = 100;
            probe
        });
        stats.add_reader_init_ns(segment, 4);
        stats.add_result_assembly_ns(2);

        assert_eq!(stats.stage_elapsed_ns(), 67);
        let value = &stats.segment_info()[&segment];
        assert_eq!(value["scan_init_ns"], 14);
        assert_eq!(value["result_assembly_ns"], 3);
    }

    /// Adding to a counter at its maximum keeps the maximum.
    #[test]
    fn counter_addition_saturates() {
        let segment = SegmentId::from_bytes([1; 16]);
        let mut stats = VectorScanStats::default();
        for candidates in [usize::MAX, 1] {
            stats.record(segment, {
                let mut probe = ProbeStats::default();
                probe.candidates_scored = candidates;
                probe
            });
        }

        assert_eq!(
            stats.segment_info()[&segment]["candidates_scored"],
            u64::MAX
        );
    }

    /// Exact-scoring I/O is exposed as additive scalar counters in per-segment EXPLAIN data.
    #[test]
    fn exact_io_counters_are_flat_segment_fields() {
        let segment = SegmentId::from_bytes([7; 16]);
        let mut stats = VectorScanStats::default();
        stats.record(segment, {
            let mut probe = ProbeStats::default();
            probe.exact_io = VectorIoStats {
                reads: 3,
                bytes_read: 64,
                storage_blocks: 5,
            };
            probe
        });

        let info = stats.segment_info();
        assert_eq!(info[&segment]["exact_reads"], 3);
        assert_eq!(info[&segment]["exact_bytes_read"], 64);
        assert_eq!(info[&segment]["exact_storage_blocks"], 5);
        assert!(info[&segment].get("exact_io").is_none());
    }

    /// Segment counts keep the smallest and largest document counts.
    #[test]
    fn kind_count_tracks_extremes() {
        let mut kind = super::KindCount::default();
        for docs in [7, 2, 9] {
            kind.add(docs);
        }
        assert_eq!(
            kind,
            super::KindCount {
                count: 3,
                docs: 18,
                min: 2,
                max: 9
            }
        );
    }

    /// A worker's published entries reach the leader's `Segment Info` and summary unchanged.
    #[test]
    fn published_entries_round_trip() {
        let local = SegmentId::from_bytes([1; 16]);
        let remote = SegmentId::from_bytes([2; 16]);
        let probe = |candidates| {
            let mut probe = ProbeStats::default();
            probe.kind = SegmentScanKind::Flat;
            probe.exact_rows = candidates;
            probe.candidates_scored = candidates;
            probe
        };
        let mut worker = VectorScanStats::default();
        worker.record(remote, probe(9));
        let entries: BTreeMap<_, _> = worker
            .published_entries()
            .into_iter()
            .map(|(segment, entry)| {
                let bytes = serde_json::to_vec(&entry).unwrap();
                (segment, serde_json::from_slice(&bytes).unwrap())
            })
            .collect();
        let mut leader = VectorScanStats::default();
        leader.record(local, probe(4));
        leader.add_published(entries);
        leader.add_published(BTreeMap::from([(
            SegmentId::from_bytes([3; 16]),
            json!({"candidates_scored": 1}),
        )]));

        let info = leader.segment_info();
        assert_eq!(info.len(), 2);
        assert_eq!(info[&remote], worker.segment_info()[&remote]);
        let mut expected = ProbeSummary::default();
        expected.add(&probe(4));
        expected.add(&probe(9));
        assert_eq!(leader.summary(), expected);
    }
}
