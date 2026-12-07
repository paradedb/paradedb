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

//! A background merge worker's status: the index, the batch and its target, then the merge phase
//! or the state around it.

use crate::index::merge_policy::MUTABLE_SEGMENT_LAYER;
use crate::postgres::status_line::{merge_phase_label, report_status};
use crate::postgres::utils::format_bytes;
use tantivy::MergePhase;

/// The status of one merge batch in a process with no user statement.
pub(super) struct MergeProgress {
    /// The line up to the phase or state.
    prefix: String,
}

impl MergeProgress {
    /// Starts batch `batch` of `batches`, merging `segments` segments into `layer`, and reports
    /// it as preparing.
    pub fn start(index: &str, batch: usize, batches: usize, layer: u64, segments: usize) -> Self {
        let target = if layer == MUTABLE_SEGMENT_LAYER {
            "mutable conversion".to_owned()
        } else {
            format!("target layer {}", format_bytes(layer))
        };
        let segment_label = if segments == 1 { "segment" } else { "segments" };
        let progress = Self {
            prefix: format!(
                "pg_search merge \"{index}\": batch {batch}/{batches}, {segments} {segment_label}, {target}"
            ),
        };
        progress.report("preparing");
        progress
    }

    pub fn report_merge_phase(&self, phase: MergePhase<'_>) {
        self.report(merge_phase_label(phase));
    }

    /// Reports a state around the merge: preparing, skipped when its inputs stay as they are,
    /// reclaiming space, complete.
    pub fn report(&self, state: &str) {
        let line = format!("{}, {state}", self.prefix);
        report_status(&line, Some(&line));
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::index::mvcc::MvccSatisfies;
    use crate::index::writer::index::{Mergeable, SearchIndexMerger};
    use crate::postgres::PgSearchRelation;
    use crate::postgres::storage::block::{CTID_MAP_EXT, STATS_EXT};
    use pgrx::pg_sys::Oid;
    use pgrx::prelude::*;
    use std::ffi::CStr;
    use std::thread;

    const TARGET_LAYER_BYTES: u64 = 1024 * 1024;

    fn activity() -> String {
        // SAFETY: for this backend's own pid the call returns its NUL-terminated activity string,
        // which is copied before any other call can change it.
        unsafe {
            CStr::from_ptr(pg_sys::pgstat_get_backend_current_activity(
                pg_sys::MyProcPid,
                false,
            ))
            .to_string_lossy()
            .into_owned()
        }
    }

    #[pg_test]
    fn test_merge_progress_activity() {
        let progress = MergeProgress::start("items_idx", 2, 5, TARGET_LAYER_BYTES, 8);
        let prefix = "pg_search merge \"items_idx\": batch 2/5, 8 segments, target layer 1024 kB";
        assert_eq!(activity(), format!("{prefix}, preparing"));
        progress.report_merge_phase(MergePhase::FastFields);
        assert_eq!(activity(), format!("{prefix}, fast fields"));
        progress.report_merge_phase(MergePhase::VectorAssign);
        assert_eq!(activity(), format!("{prefix}, assigning"));

        progress.report("complete");
        assert_eq!(activity(), format!("{prefix}, complete"));

        let _progress = MergeProgress::start("items_idx", 1, 1, MUTABLE_SEGMENT_LAYER, 1);
        assert_eq!(
            activity(),
            "pg_search merge \"items_idx\": batch 1/1, 1 segment, mutable conversion, preparing"
        );
    }

    #[pg_test]
    fn test_tantivy_merge_reports_phase() {
        Spi::run(
            "CREATE TABLE phase_merge (id bigint, body text);
             CREATE INDEX phase_merge_idx ON phase_merge USING paradedb (id, body)
             WITH (mutable_segment_rows=0, layer_sizes='0', background_layer_sizes='0');
             INSERT INTO phase_merge VALUES (1, 'beer');
             INSERT INTO phase_merge VALUES (2, 'wine');",
        )
        .unwrap();
        let oid = Spi::get_one::<Oid>("SELECT 'phase_merge_idx'::regclass::oid")
            .unwrap()
            .unwrap();
        let index = PgSearchRelation::with_lock(oid, pg_sys::AccessShareLock as _);
        let mut merger = SearchIndexMerger::open(&index, MvccSatisfies::Mergeable).unwrap();
        let segments = merger
            .searchable_segment_ids()
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(segments.len(), 2);
        let progress =
            MergeProgress::start("phase_merge_idx", 1, 1, TARGET_LAYER_BYTES, segments.len());
        let caller = thread::current().id();
        let mut expected = [
            MergePhase::DocIdMapping,
            MergePhase::InvertedIndex,
            MergePhase::FastFields,
            MergePhase::Store,
            MergePhase::Vectors,
            MergePhase::Custom(&[STATS_EXT]),
            MergePhase::Custom(&[CTID_MAP_EXT]),
        ]
        .into_iter();
        let replaced = merger
            .merge_segments_with_progress(&segments, &mut |phase| {
                assert_eq!(thread::current().id(), caller);
                assert_eq!(Some(phase), expected.next());
                progress.report_merge_phase(phase);
            })
            .unwrap();
        assert!(replaced, "both input segments are replaced by the merge");
        assert!(expected.next().is_none());
        assert!(activity().ends_with(", tuple map"));
    }
}
