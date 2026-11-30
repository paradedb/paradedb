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
//! process title, of the leader's `pg_stat_progress_create_index` subphase and of a worker's
//! `pg_stat_activity.query` during a build, so the three always name the same phase. A worker's
//! record ends as a [`ParticipantReport`] in its response message to the leader.

use crate::index::writer::index::BuiltSegment;
use crate::postgres::build::BuildPhase;
use crate::postgres::ps_status::{set_ps_display_remove_suffix, set_ps_display_suffix};
use pgrx::pg_sys;
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fmt;
use std::time::{Duration, Instant};
use tantivy::index::SegmentId;
use tantivy::vector::VectorBuildReport;

/// Rows between two clock reads in the row loops.
const ROWS_PER_CLOCK_READ: u64 = 1024;

/// The least time between two rewrites of a worker's line from the row loops.
const LINE_INTERVAL: Duration = Duration::from_secs(1);

/// Which process of a build a record belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Role {
    /// The backend running `CREATE INDEX`, alone in a serial build.
    Leader,
    /// Parallel worker `number`, counted from 1, of `of` active workers.
    Worker { number: usize, of: usize },
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Role::Leader => f.write_str("leader"),
            Role::Worker { number, of } => write!(f, "worker {number}/{of}"),
        }
    }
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

    fn phase(&self) -> Option<BuildPhase> {
        self.current.map(|(phase, _)| phase)
    }

    /// When the current phase began.
    fn since(&self) -> Option<Instant> {
        self.current.map(|(_, since)| since)
    }
}

/// The partition a drain works on.
#[derive(Clone, Copy, Debug)]
struct Partition {
    /// Counted from 0.
    index: usize,
    count: usize,
    rows: u64,
    /// `indexed` when the partition began.
    indexed_before: u64,
}

/// The record of one build process.
pub(super) struct BuildStatus {
    role: Role,
    clock: PhaseClock,
    scanned: u64,
    indexed: u64,
    partition: Option<Partition>,
    /// The final segment this process is filling or building, while it exists.
    segment: Option<SegmentId>,
    /// Rows of the final segment being built, while Clustering or Merging.
    segment_rows: u64,
    segments: Vec<SegmentRow>,
    reltuples: f64,
    nmerges: usize,
    /// The row counts at which the row loops next read the clock. Never, for the leader.
    next_scan_read: u64,
    next_index_read: u64,
    line_written: Option<Instant>,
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
        // The leader's query is the user's statement, so only a worker writes a line.
        let first_read = match role {
            Role::Leader => u64::MAX,
            Role::Worker { .. } => ROWS_PER_CLOCK_READ,
        };
        Self {
            role,
            clock: PhaseClock::new(),
            scanned: 0,
            indexed: 0,
            partition: None,
            segment: None,
            segment_rows: 0,
            segments: Vec::new(),
            reltuples: 0.0,
            nmerges: 0,
            next_scan_read: first_read,
            next_index_read: first_read,
            line_written: None,
        }
    }

    pub fn is_leader(&self) -> bool {
        self.role == Role::Leader
    }

    /// Leaves the current phase and starts `phase`. The only place that sets the process title,
    /// the leader's progress subphase and a worker's activity line during a build.
    pub fn enter(&mut self, phase: BuildPhase) {
        let now = Instant::now();
        self.clock.enter(phase, now);
        // SAFETY: the label is a NUL-terminated static string, which Postgres copies into its
        // title buffer.
        unsafe { set_ps_display_suffix(phase.label().as_ptr()) };
        match self.role {
            // SAFETY: SUBPHASE is one of the backend's progress parameter slots, and updating it
            // only writes this backend's own status entry.
            Role::Leader => unsafe {
                pg_sys::pgstat_progress_update_param(
                    pg_sys::PROGRESS_CREATEIDX_SUBPHASE as i32,
                    phase as i64,
                )
            },
            Role::Worker { .. } => self.write_line(now),
        }
    }

    /// Starts making a final segment of `rows` rows: enters `phase`, Clustering or Merging.
    pub fn enter_segment_build(&mut self, phase: BuildPhase, rows: u64) {
        self.segment_rows = rows;
        self.enter(phase);
    }

    /// Sets the partition a drain works on, counted from 0, of the build's partition count, with
    /// its rows; `None` outside a drain.
    pub fn set_partition(&mut self, partition: Option<(usize, usize)>, rows: Option<u64>) {
        self.partition = partition.map(|(index, count)| Partition {
            index,
            count,
            rows: rows.unwrap_or(0),
            indexed_before: self.indexed,
        });
        if !self.is_leader() {
            // A streamed partition's segment exists from its first row: read it there.
            self.next_index_read = self.indexed + 1;
        }
    }

    /// Counts rows the heap scan delivered to this process.
    #[inline]
    pub fn add_scanned(&mut self, rows: u64) {
        self.scanned += rows;
        if self.scanned >= self.next_scan_read {
            self.next_scan_read = self.scanned + ROWS_PER_CLOCK_READ;
            self.refresh_line(Instant::now());
        }
    }

    /// Counts rows this process put into its writer. Every 1,024 rows, and at a partition's first
    /// row, it takes the final segment being filled from `segment` and reads the clock.
    #[inline]
    pub fn add_indexed(&mut self, rows: u64, segment: impl FnOnce() -> Option<SegmentId>) {
        self.indexed += rows;
        if self.indexed >= self.next_index_read {
            self.next_index_read = self.indexed + ROWS_PER_CLOCK_READ;
            self.segment = segment();
            self.refresh_line(Instant::now());
        }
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
            partition: self.partition.map(|p| (p.index, p.count)),
            rows: u64::from(built.meta.num_docs()),
            vector: built.vector.as_ref().map(VectorRow::from),
            total,
            bytes: built.bytes,
        });
        self.segment = None;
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

    /// Rewrites the line when a second has passed since the last write.
    fn refresh_line(&mut self, now: Instant) {
        if self
            .line_written
            .is_none_or(|written| now.duration_since(written) >= LINE_INTERVAL)
        {
            self.write_line(now);
        }
    }

    fn write_line(&mut self, now: Instant) {
        let line = CString::new(self.activity_line()).expect("the line has no NUL byte");
        // SAFETY: `line` is NUL-terminated and outlives the call, which copies it into this
        // backend's status entry.
        unsafe {
            pg_sys::pgstat_report_activity(pg_sys::BackendState::STATE_RUNNING, line.as_ptr())
        };
        self.line_written = Some(now);
    }

    /// The line a worker shows as its `query`: who it is, the segment and partition it works on,
    /// its phase, and the rows that phase has done.
    fn activity_line(&self) -> String {
        let mut parts = vec![self.role.to_string()];
        if let Some(segment) = self.segment {
            parts.push(format!("segment {}", segment.short_uuid_string()));
        }
        if let Some(partition) = self.partition {
            parts.push(format!(
                "partition {}/{}",
                partition.index + 1,
                partition.count
            ));
        }
        if let Some(phase) = self.clock.phase() {
            parts.push(phase.label().to_string_lossy().into_owned());
            let rows = match phase {
                BuildPhase::Scanning => Some(format!("{} rows", format_count(self.scanned))),
                BuildPhase::Indexing | BuildPhase::Committing => Some(match self.partition {
                    Some(partition) => format!(
                        "{} of {} rows",
                        format_count(self.indexed - partition.indexed_before),
                        format_count(partition.rows)
                    ),
                    None => format!("{} rows", format_count(self.indexed)),
                }),
                BuildPhase::Clustering | BuildPhase::Merging => {
                    Some(format!("{} rows", format_count(self.segment_rows)))
                }
                BuildPhase::Waiting
                | BuildPhase::Sampling
                | BuildPhase::Training
                | BuildPhase::Finalizing => None,
            };
            parts.extend(rows);
        }
        format!("pg_search build: {}", parts.join(", "))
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

/// `n` with one decimal in thousands (K), millions (M) or billions (B); exact below a thousand.
fn format_count(n: u64) -> String {
    for (scale, unit) in [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "K")] {
        if n >= scale {
            return format!("{:.1}{unit}", n as f64 / scale as f64);
        }
    }
    n.to_string()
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

    /// A worker's line in each shape: who it is, the segment and partition while they exist, the
    /// phase, and the rows that phase counts.
    #[test]
    fn activity_line_shapes() {
        struct Shape {
            worker: (usize, usize),
            phase: BuildPhase,
            segment: Option<&'static str>,
            /// Index, count, rows, and the rows indexed before it began.
            partition: Option<(usize, usize, u64, u64)>,
            scanned: u64,
            indexed: u64,
            segment_rows: u64,
            line: &'static str,
        }
        let shape = |worker, phase, line| Shape {
            worker,
            phase,
            segment: None,
            partition: None,
            scanned: 0,
            indexed: 0,
            segment_rows: 0,
            line,
        };
        let shapes = [
            Shape {
                scanned: 98_400_000,
                ..shape(
                    (3, 3),
                    BuildPhase::Scanning,
                    "pg_search build: worker 3/3, scanning, 98.4M rows",
                )
            },
            shape(
                (3, 3),
                BuildPhase::Waiting,
                "pg_search build: worker 3/3, waiting",
            ),
            Shape {
                segment: Some("3f9a1c2e5b6d4e7f8a9b0c1d2e3f4a5b"),
                partition: Some((0, 4, 141_200_000, 0)),
                indexed: 41_200_000,
                ..shape(
                    (1, 3),
                    BuildPhase::Indexing,
                    "pg_search build: worker 1/3, segment 3f9a1c2e, partition 1/4, indexing, 41.2M of 141.2M rows",
                )
            },
            Shape {
                partition: Some((2, 4, 5_000, 12_000)),
                indexed: 12_512,
                ..shape(
                    (2, 2),
                    BuildPhase::Committing,
                    "pg_search build: worker 2/2, partition 3/4, committing, 512 of 5.0K rows",
                )
            },
            Shape {
                indexed: 12_345_678,
                ..shape(
                    (1, 2),
                    BuildPhase::Indexing,
                    "pg_search build: worker 1/2, indexing, 12.3M rows",
                )
            },
            Shape {
                indexed: 999,
                ..shape(
                    (2, 2),
                    BuildPhase::Committing,
                    "pg_search build: worker 2/2, committing, 999 rows",
                )
            },
            Shape {
                segment: Some("90c2e7f1aabbccddeeff001122334455"),
                partition: Some((1, 4, 140_800_000, 0)),
                indexed: 140_800_000,
                segment_rows: 140_800_000,
                ..shape(
                    (2, 3),
                    BuildPhase::Clustering,
                    "pg_search build: worker 2/3, segment 90c2e7f1, partition 2/4, clustering, 140.8M rows",
                )
            },
            Shape {
                segment_rows: 2_500_000,
                ..shape(
                    (1, 2),
                    BuildPhase::Merging,
                    "pg_search build: worker 1/2, merging, 2.5M rows",
                )
            },
        ];
        for shape in shapes {
            let (number, of) = shape.worker;
            let mut status = BuildStatus::worker(number - 1, of);
            status.clock.enter(shape.phase, Instant::now());
            status.segment = shape
                .segment
                .map(|id| SegmentId::from_uuid_string(id).unwrap());
            status.partition =
                shape
                    .partition
                    .map(|(index, count, rows, indexed_before)| Partition {
                        index,
                        count,
                        rows,
                        indexed_before,
                    });
            status.scanned = shape.scanned;
            status.indexed = shape.indexed;
            status.segment_rows = shape.segment_rows;
            assert_eq!(status.activity_line(), shape.line);
        }
    }
}
