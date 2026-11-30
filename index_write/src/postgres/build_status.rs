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

//! What one build process is doing: its role, its phase and since when, its row counts and the
//! final segments it made.
//!
//! The leader's record lives from the top of `build_index` to the end of `ambuild`; a parallel
//! worker's lives through its share of the build. [`BuildStatus::enter`] is the only writer of the
//! process title and of the leader's `pg_stat_progress_create_index` subphase during a build, so
//! the two always name the same phase. A worker's record ends as a [`ParticipantReport`] in its
//! response message to the leader.

use crate::index::writer::index::BuiltSegment;
use crate::postgres::build::BuildPhase;
use crate::postgres::ps_status::{set_ps_display_remove_suffix, set_ps_display_suffix};
use pgrx::pg_sys;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tantivy::index::SegmentId;
use tantivy::vector::VectorBuildReport;

/// Which process of a build a record belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Role {
    /// The backend running `CREATE INDEX`, alone in a serial build.
    Leader,
    /// Parallel worker `number`, counted from 1, of `of` active workers.
    Worker { number: usize, of: usize },
}

/// Exclusive time per phase from one clock: entering a phase charges the time since the previous
/// entry to the phase being left.
#[derive(Debug)]
struct PhaseClock {
    current: Option<(BuildPhase, Instant)>,
    spent: [Duration; BuildPhase::COUNT],
}

impl PhaseClock {
    fn new() -> Self {
        Self {
            current: None,
            spent: [Duration::ZERO; BuildPhase::COUNT],
        }
    }

    /// Leaves the current phase at `now` and starts `phase`.
    fn enter(&mut self, phase: BuildPhase, now: Instant) {
        self.leave(now);
        self.current = Some((phase, now));
    }

    /// Charges the time since the last entry to the current phase and stops the clock.
    fn leave(&mut self, now: Instant) {
        if let Some((phase, since)) = self.current.take() {
            self.spent[phase.index()] += now.duration_since(since);
        }
    }

    /// When the current phase began.
    fn since(&self) -> Option<Instant> {
        self.current.map(|(_, since)| since)
    }
}

/// The record of one build process.
pub(super) struct BuildStatus {
    role: Role,
    clock: PhaseClock,
    scanned: u64,
    indexed: u64,
    /// The partition being drained, counted from 0, and the build's partition count.
    partition: Option<(usize, usize)>,
    segments: Vec<SegmentRow>,
    reltuples: f64,
    nmerges: usize,
}

impl BuildStatus {
    /// The record of the backend running the build.
    pub fn leader() -> Self {
        Self::new(Role::Leader)
    }

    /// The record of the parallel worker whose `ParallelWorkerNumber` is `worker`, of `workers`
    /// active workers.
    pub fn worker(worker: usize, workers: usize) -> Self {
        Self::new(Role::Worker {
            number: worker + 1,
            of: workers,
        })
    }

    fn new(role: Role) -> Self {
        Self {
            role,
            clock: PhaseClock::new(),
            scanned: 0,
            indexed: 0,
            partition: None,
            segments: Vec::new(),
            reltuples: 0.0,
            nmerges: 0,
        }
    }

    pub fn is_leader(&self) -> bool {
        self.role == Role::Leader
    }

    /// Leaves the current phase and starts `phase`. The only place that sets the process title and
    /// the leader's progress subphase during a build.
    pub fn enter(&mut self, phase: BuildPhase) {
        self.clock.enter(phase, Instant::now());
        // SAFETY: the label is a NUL-terminated static string, which Postgres copies into its
        // title buffer.
        unsafe { set_ps_display_suffix(phase.label().as_ptr()) };
        if self.is_leader() {
            // SAFETY: SUBPHASE is one of the backend's progress parameter slots, and updating it
            // only writes this backend's own status entry.
            unsafe {
                pg_sys::pgstat_progress_update_param(
                    pg_sys::PROGRESS_CREATEIDX_SUBPHASE as i32,
                    phase as i64,
                )
            };
        }
    }

    /// Sets the partition a drain works on, counted from 0, of the build's partition count;
    /// `None` outside a drain.
    pub fn set_partition(&mut self, partition: Option<(usize, usize)>) {
        self.partition = partition;
    }

    /// Counts rows the heap scan delivered to this process.
    pub fn add_scanned(&mut self, rows: u64) {
        self.scanned += rows;
    }

    /// Counts rows this process put into its writer.
    pub fn add_indexed(&mut self, rows: u64) {
        self.indexed += rows;
    }

    pub fn indexed(&self) -> u64 {
        self.indexed
    }

    /// Records a final segment this process made. Called before leaving the phase whose `enter`
    /// began the call that made it, so the phase's time so far is the segment's.
    pub fn segment_built(&mut self, built: &BuiltSegment) {
        let total = self
            .clock
            .since()
            .map_or(Duration::ZERO, |since| since.elapsed());
        self.segments.push(SegmentRow {
            id: built.meta.id(),
            partition: self.partition,
            rows: u64::from(built.meta.num_docs()),
            vector: built.vector.as_ref().map(VectorRow::from),
            total,
            bytes: built.bytes,
        });
    }

    /// Records what this process's share of the build came to: the heap tuples its scan counted
    /// and the merges of staged segments it ran.
    pub fn record_share(&mut self, reltuples: f64, nmerges: usize) {
        self.reltuples = reltuples;
        self.nmerges = nmerges;
    }

    /// Stops the clock, clears the process title's suffix, and returns what this process did.
    pub fn finish(mut self) -> ParticipantReport {
        self.clock.leave(Instant::now());
        // SAFETY: removing the suffix only truncates the title buffer this backend owns.
        unsafe { set_ps_display_remove_suffix() };
        ParticipantReport {
            role: self.role,
            scanned: self.scanned,
            indexed: self.indexed,
            phases: self.clock.spent,
            segments: self.segments,
            reltuples: self.reltuples,
            nmerges: self.nmerges,
        }
    }
}

/// What one process did in a build. A worker sends it to the leader in its response message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ParticipantReport {
    pub role: Role,
    pub scanned: u64,
    pub indexed: u64,
    /// Time in each phase, in [`BuildPhase::ALL`] order.
    pub phases: [Duration; BuildPhase::COUNT],
    pub segments: Vec<SegmentRow>,
    /// Heap tuples the scan counted.
    pub reltuples: f64,
    /// Merges of staged segments.
    pub nmerges: usize,
}

/// One final segment a process made.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct SegmentRow {
    pub id: SegmentId,
    /// The partition it holds, counted from 0, and the build's partition count.
    pub partition: Option<(usize, usize)>,
    pub rows: u64,
    /// The IVF build's numbers; `None` for a flat or non-vector segment.
    pub vector: Option<VectorRow>,
    /// The time it took to make, from staged segments to the final one.
    pub total: Duration,
    pub bytes: u64,
}

/// The numbers of a segment's IVF build that the summary shows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct VectorRow {
    pub lists: u64,
    pub train: Duration,
    pub cluster: Duration,
    pub write: Duration,
}

impl From<&VectorBuildReport> for VectorRow {
    fn from(report: &VectorBuildReport) -> Self {
        Self {
            lists: report.lists,
            train: report.train,
            cluster: report.cluster(),
            write: report.write,
        }
    }
}

/// The leader's record and the workers' reports of the build `build_index` ran, carried to
/// `ambuild`.
pub(super) struct IndexBuild {
    pub leader: BuildStatus,
    pub workers: Vec<ParticipantReport>,
}

impl IndexBuild {
    /// Heap tuples the participants' scans counted.
    pub fn reltuples(&self) -> f64 {
        self.leader.reltuples + self.workers.iter().map(|w| w.reltuples).sum::<f64>()
    }

    /// Merges of staged segments the participants ran.
    pub fn nmerges(&self) -> usize {
        self.leader.nmerges + self.workers.iter().map(|w| w.nmerges).sum::<usize>()
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    /// Scripted entries at constructed instants: each interval lands in the phase that was
    /// current, and the per-phase times sum to the span from the first entry to the leave.
    #[test]
    fn phase_time_is_exclusive() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut clock = PhaseClock::new();
        let script = [
            (BuildPhase::Scanning, 0),
            (BuildPhase::Waiting, 100),
            (BuildPhase::Indexing, 130),
            (BuildPhase::Committing, 400),
            (BuildPhase::Indexing, 450),
            (BuildPhase::Clustering, 700),
            (BuildPhase::Indexing, 1_000),
        ];
        for (phase, ms) in script {
            clock.enter(phase, at(ms));
        }
        assert_eq!(clock.since(), Some(at(1_000)));
        clock.leave(at(1_010));
        assert_eq!(clock.since(), None);

        let ms = |phase: BuildPhase| clock.spent[phase.index()].as_millis();
        assert_eq!(ms(BuildPhase::Scanning), 100);
        assert_eq!(ms(BuildPhase::Waiting), 30);
        assert_eq!(ms(BuildPhase::Indexing), 270 + 250 + 10);
        assert_eq!(ms(BuildPhase::Committing), 50);
        assert_eq!(ms(BuildPhase::Clustering), 300);
        for phase in [
            BuildPhase::Sampling,
            BuildPhase::Training,
            BuildPhase::Merging,
            BuildPhase::Finalizing,
        ] {
            assert_eq!(ms(phase), 0, "{phase:?}");
        }
        assert_eq!(
            clock.spent.iter().sum::<Duration>(),
            at(1_010) - at(0),
            "the phases partition the span"
        );
    }

    #[test]
    fn phase_index_is_position_in_all() {
        for (position, phase) in BuildPhase::ALL.into_iter().enumerate() {
            assert_eq!(phase.index(), position, "{phase:?}");
        }
    }
}
