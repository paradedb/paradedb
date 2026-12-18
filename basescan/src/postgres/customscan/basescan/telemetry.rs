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

//! Process-local scan telemetry for EXPLAIN.
//!
//! During a scan (serial or parallel), metrics are recorded into
//! [`ScanTelemetry`]. A parallel scan also adds each query to this process's
//! count in DSM as it runs, so the count does not depend on hook order. Parallel
//! workers publish the rest of their local state into DSM at `ShutdownCustomScan`
//! via [`ParallelScanHandle`](super::parallel::ParallelScanHandle).
//! The leader assembles worker telemetry plus shared metadata (e.g. segment
//! claims) at `ShutdownCustomScan` for EXPLAIN.

use std::collections::BTreeMap;

use tantivy::query::Bm25Pruning;

use crate::index::reader::vector_scan_stats::VectorScanStats;
use crate::postgres::ParallelExplainData;

/// Process-local EXPLAIN metrics accumulated while the scan runs.
#[derive(Debug, Default)]
pub struct ScanTelemetry {
    query_count: usize,
    /// Kept across rescans so a parameterized scan reports every strategy it used.
    pub(super) bm25_pruning: Bm25Pruning,
    vector_stats: VectorScanStats,
    /// Set on the leader at Shutdown after assembling DSM explain data.
    parallel_explain: Option<ParallelExplainData>,
}

impl ScanTelemetry {
    pub(super) fn pruning_for_explain(&self) -> String {
        let pruning = self.bm25_pruning;
        let strategies = [
            (pruning.block_maxscore, "Block-MaxScore"),
            (pruning.block_wand, "Block-WAND"),
            (pruning.basic, "Basic"),
        ]
        .into_iter()
        .filter_map(|(used, name)| used.then_some(name))
        .collect::<Vec<_>>();
        if strategies.is_empty() {
            return "None".into();
        }
        strategies.join(", ")
    }

    /// Nanoseconds across every timed vector stage of this process's segments.
    pub fn stage_elapsed_ns(&self) -> u64 {
        self.vector_stats.stage_elapsed_ns()
    }

    /// Charges executor result assembly to the first segment.
    pub fn add_result_assembly_ns(&mut self, elapsed_ns: u64) {
        self.vector_stats.add_result_assembly_ns(elapsed_ns);
    }

    pub fn record_query(&mut self) {
        self.query_count += 1;
    }

    pub fn query_count(&self) -> usize {
        self.query_count
    }

    pub fn total_query_count(&self) -> usize {
        if let Some(explain_data) = &self.parallel_explain {
            explain_data.total_query_count
        } else {
            self.query_count
        }
    }

    /// Adds another Top-K collection's vector statistics.
    pub fn extend_vector_stats(&mut self, stats: VectorScanStats) {
        self.vector_stats.extend(stats);
    }

    pub fn vector_stats(&self) -> &VectorScanStats {
        &self.vector_stats
    }

    /// Adds the vector statistics parallel workers published.
    pub(crate) fn add_published_vector_stats(
        &mut self,
        entries: BTreeMap<tantivy::index::SegmentId, serde_json::Value>,
    ) {
        self.vector_stats.add_published(entries);
    }

    /// EXPLAIN-friendly view: segment short UUID → JSON value.
    pub fn segment_info_for_explain(&self) -> BTreeMap<String, serde_json::Value> {
        self.vector_stats
            .segment_info()
            .into_iter()
            .map(|(id, value)| (id.short_uuid_string(), value))
            .collect()
    }

    pub fn parallel_explain(&self) -> Option<&ParallelExplainData> {
        self.parallel_explain.as_ref()
    }

    pub(crate) fn set_parallel_explain(&mut self, data: ParallelExplainData) {
        self.parallel_explain = Some(data);
    }

    pub fn reset(&mut self) {
        self.query_count = 0;
        self.vector_stats = VectorScanStats::default();
        self.parallel_explain = None;
    }
}
