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
//! worker's lives through its share of the build. A phase entry writes the leader's
//! `pg_stat_progress_create_index` subphase, and every status write goes through
//! [`report_status`], so the process title, the progress view and a worker's
//! `pg_stat_activity.query` always name the same phase. A worker's
//! record ends as a [`ParticipantReport`] in its response message, and the leader renders every
//! report into one [`BuildSummary`] NOTICE.

use crate::gucs;
use crate::index::writer::index::BuiltSegment;
use crate::postgres::build::BuildPhase;
use crate::postgres::ps_status::set_ps_display_remove_suffix;
use crate::postgres::status_line::{merge_phase_label, report_status};
use crate::postgres::utils::format_bytes;
use pgrx::pg_sys::panic::ErrorReport;
use pgrx::{PgLogLevel, PgSqlErrorCode, function_name, pg_sys};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{Duration, Instant};
use tantivy::MergePhase;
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

impl Role {
    /// Whether the process shows its line as its `query`. The leader's `query` is the user's
    /// statement.
    fn writes_query(self) -> bool {
        matches!(self, Role::Worker { .. })
    }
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
pub(super) struct Partition {
    /// Counted from 0.
    pub index: usize,
    /// The build's partition count.
    pub count: usize,
    pub rows: u64,
}

/// The record of one build process.
pub(super) struct BuildStatus {
    role: Role,
    started: Instant,
    clock: PhaseClock,
    scanned: u64,
    indexed: u64,
    partition: Option<Partition>,
    /// `indexed` when the partition began.
    partition_start: u64,
    /// The final segment this process is filling or building, while it exists.
    segment: Option<SegmentId>,
    /// Rows of the final segment being built, while Clustering or Merging.
    segment_rows: u64,
    /// The words for the merge phase the final segment's merge is in, while it runs.
    merge: Option<&'static str>,
    segments: Vec<SegmentRow>,
    reltuples: f64,
    broken_hot_chain: bool,
    nmerges: usize,
    /// The row counts at which the row loops next read the clock. Never, for a process that writes
    /// no line.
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
        let first_read = if role.writes_query() {
            ROWS_PER_CLOCK_READ
        } else {
            u64::MAX
        };
        Self {
            role,
            started: Instant::now(),
            clock: PhaseClock::new(),
            scanned: 0,
            indexed: 0,
            partition: None,
            partition_start: 0,
            segment: None,
            segment_rows: 0,
            merge: None,
            segments: Vec::new(),
            reltuples: 0.0,
            broken_hot_chain: false,
            nmerges: 0,
            next_scan_read: first_read,
            next_index_read: first_read,
            line_written: None,
        }
    }

    pub fn is_leader(&self) -> bool {
        self.role == Role::Leader
    }

    /// The time since the record was created.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Leaves the current phase and starts `phase`: sets the leader's progress subphase and
    /// writes the status.
    pub fn enter(&mut self, phase: BuildPhase) {
        let now = Instant::now();
        self.clock.enter(phase, now);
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
        self.write_status(now);
    }

    /// Starts making a final segment of `rows` rows: enters `phase`, Clustering or Merging.
    pub fn enter_segment_build(&mut self, phase: BuildPhase, rows: u64) {
        self.segment_rows = rows;
        self.enter(phase);
    }

    /// Sets the merge phase shown after the build phase; `None` when the segment is done. Writes
    /// the status when the words change. Times nothing: the summary's times come from the
    /// segment's [`VectorBuildReport`].
    pub fn set_merge_phase(&mut self, phase: Option<MergePhase<'_>>) {
        let merge = phase.map(merge_phase_label);
        if merge != self.merge {
            self.merge = merge;
            self.write_status(Instant::now());
        }
    }

    /// Sets the partition a drain works on; `None` outside a drain. Writes the status, so the
    /// line names the partition from before its rows are gathered.
    pub fn set_partition(&mut self, partition: Option<Partition>) {
        self.partition = partition;
        self.partition_start = self.indexed;
        self.segment = None;
        if self.role.writes_query() {
            // A streamed partition's segment exists from its first row: read it there.
            self.next_index_read = self.indexed + 1;
        }
        self.write_status(Instant::now());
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
    pub fn record_share(&mut self, reltuples: f64, nmerges: usize, broken_hot_chain: bool) {
        self.reltuples = reltuples;
        self.nmerges = nmerges;
        self.broken_hot_chain = broken_hot_chain;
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
            broken_hot_chain: self.broken_hot_chain,
            nmerges: self.nmerges,
        }
    }

    /// Rewrites the status when a second has passed since the last write.
    fn refresh_line(&mut self, now: Instant) {
        if self
            .line_written
            .is_none_or(|written| now.duration_since(written) >= LINE_INTERVAL)
        {
            self.write_status(now);
        }
    }

    /// Writes the phase as the process title and, for a process that writes its `query`, its
    /// line there. Otherwise the title also carries the merge phase.
    fn write_status(&mut self, now: Instant) {
        let Some(phase) = self.clock.phase() else {
            return;
        };
        if self.role.writes_query() {
            report_status(phase.label(), Some(&self.activity_line()));
        } else {
            match self.merge {
                Some(merge) => report_status(&format!("{}: {merge}", phase.label()), None),
                None => report_status(phase.label(), None),
            }
        }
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
            parts.push(match self.merge {
                Some(merge) => format!("{}: {merge}", phase.label()),
                None => phase.label().to_owned(),
            });
            let rows = match phase {
                BuildPhase::Scanning => Some(format!("{} rows", format_count(self.scanned))),
                BuildPhase::Indexing | BuildPhase::Committing => Some(match self.partition {
                    Some(partition) => format!(
                        "{} of {} rows",
                        format_count(self.indexed - self.partition_start),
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
    broken_hot_chain: bool,
    /// Merges of staged segments.
    pub nmerges: usize,
}

impl ParticipantReport {
    fn time_in(&self, phase: BuildPhase) -> Duration {
        self.phases[phase.index()]
    }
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
    pub fn broken_hot_chain(&self) -> bool {
        self.leader.broken_hot_chain || self.workers.iter().any(|w| w.broken_hot_chain)
    }

    /// Heap tuples the participants' scans counted.
    pub fn reltuples(&self) -> f64 {
        self.leader.reltuples + self.workers.iter().map(|w| w.reltuples).sum::<f64>()
    }

    /// Merges of staged segments the participants ran.
    pub fn nmerges(&self) -> usize {
        self.leader.nmerges + self.workers.iter().map(|w| w.nmerges).sum::<usize>()
    }

    /// Ends the leader's record and gathers every report into the build's summary.
    pub fn finish(self, index: &str) -> BuildSummary {
        let elapsed = self.leader.elapsed();
        BuildSummary {
            index: index.to_owned(),
            elapsed,
            leader: self.leader.finish(),
            workers: self.workers,
        }
    }
}

/// The NOTICE that ends a long build: time per phase for each process, and each final segment.
pub(super) struct BuildSummary {
    pub index: String,
    pub elapsed: Duration,
    pub leader: ParticipantReport,
    pub workers: Vec<ParticipantReport>,
}

impl BuildSummary {
    /// Prints the summary as one NOTICE when the build took at least
    /// `paradedb.index_build_summary_min_duration`.
    pub fn report(&self) {
        let Some(min_duration) = gucs::index_build_summary_min_duration() else {
            return;
        };
        if self.elapsed < min_duration {
            return;
        }
        let (message, detail) = self.render();
        ErrorReport::new(
            PgSqlErrorCode::ERRCODE_SUCCESSFUL_COMPLETION,
            message,
            function_name!(),
        )
        .set_detail(detail)
        .report(PgLogLevel::NOTICE);
    }

    /// The NOTICE's message and detail.
    pub fn render(&self) -> (String, String) {
        let mut participants: Vec<&ParticipantReport> = self.workers.iter().collect();
        participants.sort_by_key(|report| match report.role {
            Role::Worker { number, .. } => number,
            Role::Leader => usize::MAX,
        });
        participants.push(&self.leader);
        let segments: Vec<(&ParticipantReport, &SegmentRow)> = participants
            .iter()
            .flat_map(|report| {
                report
                    .segments
                    .iter()
                    .map(move |segment| (*report, segment))
            })
            .collect();

        let rows = participants
            .iter()
            .map(|report| report.indexed)
            .sum::<u64>();
        let bytes = segments
            .iter()
            .map(|(_, segment)| segment.bytes)
            .sum::<u64>();
        let message = format!(
            "pg_search index build \"{}\": {} rows into {} segment{} ({}) in {}",
            self.index,
            format_count(rows),
            segments.len(),
            if segments.len() == 1 { "" } else { "s" },
            format_bytes(bytes),
            format_duration(self.elapsed),
        );

        let leader_phases = [
            BuildPhase::Sampling,
            BuildPhase::Training,
            BuildPhase::Finalizing,
        ]
        .into_iter()
        .filter(|phase| *phase == BuildPhase::Finalizing || !self.leader.time_in(*phase).is_zero())
        .map(|phase| {
            format!(
                "{} {}",
                phase.label(),
                format_duration(self.leader.time_in(phase))
            )
        })
        .collect::<Vec<_>>();
        let mut detail = vec![format!("leader: {}", leader_phases.join(", "))];

        detail.extend(table(
            &[
                ("participant", Align::Left),
                ("scanned", Align::Right),
                ("indexed", Align::Right),
                ("scan", Align::Right),
                ("wait", Align::Right),
                ("index", Align::Right),
                ("commit", Align::Right),
                ("segments", Align::Right),
            ],
            participants.iter().map(|report| {
                vec![
                    report.role.to_string(),
                    format_count(report.scanned),
                    format_count(report.indexed),
                    format_duration(report.time_in(BuildPhase::Scanning)),
                    format_duration(report.time_in(BuildPhase::Waiting)),
                    format_duration(report.time_in(BuildPhase::Indexing)),
                    format_duration(report.time_in(BuildPhase::Committing)),
                    format_duration(
                        report.time_in(BuildPhase::Clustering)
                            + report.time_in(BuildPhase::Merging),
                    ),
                ]
            }),
        ));

        if !segments.is_empty() {
            let vector = |segment: &SegmentRow, value: fn(&VectorRow) -> String| {
                segment
                    .vector
                    .as_ref()
                    .map_or_else(|| "-".to_owned(), value)
            };
            detail.extend(table(
                &[
                    ("segment", Align::Left),
                    ("participant", Align::Left),
                    ("partition", Align::Left),
                    ("rows", Align::Right),
                    ("lists", Align::Right),
                    ("train", Align::Right),
                    ("cluster", Align::Right),
                    ("write", Align::Right),
                    ("total", Align::Right),
                    ("bytes", Align::Right),
                ],
                segments.iter().map(|(report, segment)| {
                    vec![
                        segment.id.short_uuid_string(),
                        report.role.to_string(),
                        segment.partition.map_or_else(
                            || "-".to_owned(),
                            |(index, count)| format!("{}/{count}", index + 1),
                        ),
                        format_count(segment.rows),
                        vector(segment, |v| v.lists.to_string()),
                        vector(segment, |v| format_duration(v.train)),
                        vector(segment, |v| format_duration(v.cluster)),
                        vector(segment, |v| format_duration(v.write)),
                        format_duration(segment.total),
                        format_bytes(segment.bytes),
                    ]
                }),
            ));
        }
        (message, detail.join("\n"))
    }
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Right,
}

/// `rows` under `header`, each column as wide as its widest cell, two spaces apart.
fn table(header: &[(&str, Align)], rows: impl Iterator<Item = Vec<String>>) -> Vec<String> {
    let mut cells = vec![
        header
            .iter()
            .map(|(name, _)| name.to_string())
            .collect::<Vec<_>>(),
    ];
    cells.extend(rows);
    let widths = (0..header.len())
        .map(|column| cells.iter().map(|row| row[column].len()).max().unwrap_or(0))
        .collect::<Vec<_>>();
    cells
        .iter()
        .map(|row| {
            let line = row
                .iter()
                .zip(header)
                .zip(&widths)
                .map(|((cell, (_, align)), width)| match align {
                    Align::Left => format!("{cell:<width$}"),
                    Align::Right => format!("{cell:>width$}"),
                })
                .collect::<Vec<_>>()
                .join("  ");
            line.trim_end().to_owned()
        })
        .collect()
}

/// `n` with one decimal in thousands (K), millions (M) or billions (B); exact below a thousand.
fn format_count(n: u64) -> String {
    const UNITS: [(u64, &str); 3] = [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "K")];
    let Some(at) = UNITS.iter().position(|&(scale, _)| n >= scale) else {
        return n.to_string();
    };
    let in_unit = |(scale, unit): (u64, &str)| format!("{:.1}{unit}", n as f64 / scale as f64);
    // Rounding to one decimal can reach 1000 of a unit, which reads as 1.0 of the next.
    let text = in_unit(UNITS[at]);
    if at > 0 && text.starts_with("1000.") {
        in_unit(UNITS[at - 1])
    } else {
        text
    }
}

/// `duration` in seconds, with one decimal.
fn format_duration(duration: Duration) -> String {
    format!("{:.1} s", duration.as_secs_f64())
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
    fn counts_round_into_the_next_unit() {
        for (n, text) in [
            (999, "999"),
            (1_000, "1.0K"),
            (999_949, "999.9K"),
            (999_960, "1.0M"),
            (1_000_000, "1.0M"),
            (999_999_960, "1.0B"),
            (1_234_567_890_123, "1234.6B"),
        ] {
            assert_eq!(format_count(n), text, "{n}");
        }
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
            merge: Option<MergePhase<'static>>,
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
            merge: None,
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
                partition: Some((1, 4, 997_400, 1_000_200)),
                indexed: 1_000_200,
                ..shape(
                    (1, 3),
                    BuildPhase::Indexing,
                    "pg_search build: worker 1/3, partition 2/4, indexing, 0 of 997.4K rows",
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
            Shape {
                segment: Some("b6218f25aabbccddeeff001122334455"),
                partition: Some((1, 4, 1_000_000, 0)),
                indexed: 1_000_000,
                segment_rows: 1_000_000,
                merge: Some(MergePhase::InvertedIndex),
                ..shape(
                    (2, 3),
                    BuildPhase::Clustering,
                    "pg_search build: worker 2/3, segment b6218f25, partition 2/4, clustering: inverted index, 1.0M rows",
                )
            },
            Shape {
                segment: Some("b6218f25aabbccddeeff001122334455"),
                partition: Some((1, 4, 1_000_000, 0)),
                indexed: 1_000_000,
                segment_rows: 1_000_000,
                merge: Some(MergePhase::VectorTrain),
                ..shape(
                    (2, 3),
                    BuildPhase::Clustering,
                    "pg_search build: worker 2/3, segment b6218f25, partition 2/4, clustering: training, 1.0M rows",
                )
            },
            Shape {
                segment: Some("b6218f25aabbccddeeff001122334455"),
                partition: Some((1, 4, 1_000_000, 0)),
                indexed: 1_000_000,
                segment_rows: 1_000_000,
                merge: Some(MergePhase::VectorAssign),
                ..shape(
                    (2, 3),
                    BuildPhase::Clustering,
                    "pg_search build: worker 2/3, segment b6218f25, partition 2/4, clustering: assigning, 1.0M rows",
                )
            },
            Shape {
                segment: Some("b6218f25aabbccddeeff001122334455"),
                partition: Some((1, 4, 1_000_000, 0)),
                indexed: 1_000_000,
                segment_rows: 1_000_000,
                merge: Some(MergePhase::VectorWrite),
                ..shape(
                    (2, 3),
                    BuildPhase::Clustering,
                    "pg_search build: worker 2/3, segment b6218f25, partition 2/4, clustering: writing vectors, 1.0M rows",
                )
            },
            Shape {
                segment_rows: 3_500,
                merge: Some(MergePhase::FastFields),
                ..shape(
                    (1, 3),
                    BuildPhase::Merging,
                    "pg_search build: worker 1/3, merging: fast fields, 3.5K rows",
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
            if let Some((index, count, rows, start)) = shape.partition {
                status.partition = Some(Partition { index, count, rows });
                status.partition_start = start;
            }
            status.scanned = shape.scanned;
            status.indexed = shape.indexed;
            status.segment_rows = shape.segment_rows;
            status.merge = shape.merge.map(merge_phase_label);
            assert_eq!(status.activity_line(), shape.line);
        }
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use pgrx::pg_test;

    fn phases(times: &[(BuildPhase, f64)]) -> [Duration; BuildPhase::COUNT] {
        let mut phases = [Duration::ZERO; BuildPhase::COUNT];
        for (phase, seconds) in times {
            phases[phase.index()] = Duration::from_secs_f64(*seconds);
        }
        phases
    }

    fn segment(
        id: &str,
        partition: (usize, usize),
        rows: u64,
        vector: Option<VectorRow>,
        total: f64,
        bytes: u64,
    ) -> SegmentRow {
        SegmentRow {
            id: SegmentId::from_uuid_string(id).unwrap(),
            partition: Some(partition),
            rows,
            vector,
            total: Duration::from_secs_f64(total),
            bytes,
        }
    }

    fn vector(lists: u64, train: f64, cluster: f64, write: f64) -> Option<VectorRow> {
        Some(VectorRow {
            lists,
            train: Duration::from_secs_f64(train),
            cluster: Duration::from_secs_f64(cluster),
            write: Duration::from_secs_f64(write),
        })
    }

    /// Two workers and a leader with three segments, one of them without an IVF build: workers
    /// in number order and the leader last, a `-` where a segment has no vector numbers.
    #[pg_test]
    fn summary_renders_participants_and_segments() {
        use BuildPhase::*;
        let worker =
            |number, scanned, indexed, times: &[(BuildPhase, f64)], segments| ParticipantReport {
                role: Role::Worker { number, of: 2 },
                scanned,
                indexed,
                phases: phases(times),
                segments,
                reltuples: indexed as f64,
                broken_hot_chain: false,
                nmerges: 0,
            };
        let summary = BuildSummary {
            index: "items_idx".to_owned(),
            elapsed: Duration::from_secs_f64(80_751.7),
            workers: vec![
                worker(
                    2,
                    140_200_000,
                    140_800_000,
                    &[
                        (Scanning, 30_655.0),
                        (Waiting, 19.5),
                        (Indexing, 40_811.9),
                        (Committing, 1_162.7),
                        (Clustering, 6_012.8),
                    ],
                    vec![segment(
                        "90c2e7f1aabbccddeeff001122334455",
                        (1, 3),
                        140_800_000,
                        vector(110_016, 409.8, 4_301.2, 1_190.4),
                        6_012.8,
                        546 << 30,
                    )],
                ),
                worker(
                    1,
                    141_900_000,
                    141_200_000,
                    &[
                        (Scanning, 30_662.1),
                        (Waiting, 12.4),
                        (Indexing, 41_020.7),
                        (Committing, 1_180.2),
                        (Clustering, 6_100.3),
                    ],
                    vec![segment(
                        "3f9a1c2e5b6d4e7f8a9b0c1d2e3f4a5b",
                        (0, 3),
                        141_200_000,
                        vector(110_336, 412.3, 4_364.0, 1_210.9),
                        6_100.3,
                        548 << 30,
                    )],
                ),
            ],
            leader: ParticipantReport {
                role: Role::Leader,
                scanned: 141_300_000,
                indexed: 450,
                phases: phases(&[
                    (Sampling, 41.2),
                    (Training, 388.0),
                    (Scanning, 30_610.8),
                    (Waiting, 1_268.2),
                    (Indexing, 0.4),
                    (Committing, 0.1),
                    (Merging, 0.2),
                    (Finalizing, 96.3),
                ]),
                segments: vec![segment(
                    "b71d04aa00112233445566778899aabb",
                    (2, 3),
                    450,
                    None,
                    0.2,
                    3 << 20,
                )],
                reltuples: 450.0,
                broken_hot_chain: false,
                nmerges: 0,
            },
        };
        let (message, detail) = summary.render();
        assert_eq!(
            message,
            "pg_search index build \"items_idx\": 282.0M rows into 3 segments (1094 GB) in 80751.7 s"
        );
        assert_eq!(
            detail,
            "\
leader: sampling 41.2 s, training 388.0 s, finalizing 96.3 s
participant  scanned  indexed       scan      wait      index    commit  segments
worker 1/2    141.9M   141.2M  30662.1 s    12.4 s  41020.7 s  1180.2 s  6100.3 s
worker 2/2    140.2M   140.8M  30655.0 s    19.5 s  40811.9 s  1162.7 s  6012.8 s
leader        141.3M      450  30610.8 s  1268.2 s      0.4 s     0.1 s     0.2 s
segment   participant  partition    rows   lists    train   cluster     write     total    bytes
3f9a1c2e  worker 1/2   1/3        141.2M  110336  412.3 s  4364.0 s  1210.9 s  6100.3 s   548 GB
90c2e7f1  worker 2/2   2/3        140.8M  110016  409.8 s  4301.2 s  1190.4 s  6012.8 s   546 GB
b71d04aa  leader       3/3           450       -        -         -         -     0.2 s  3072 kB"
        );
    }
}
