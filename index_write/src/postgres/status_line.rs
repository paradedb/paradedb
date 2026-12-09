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

//! The one writer of a build's or a merge's status, and the words for a merge phase.

use crate::postgres::ps_status::set_ps_display_suffix;
use crate::postgres::storage::block::{CTID_MAP_EXT, STATS_EXT};
use pgrx::pg_sys;
use std::ffi::CString;
use tantivy::MergePhase;

/// Writes `title` as the process title suffix and, when given, `query` as this backend's
/// `pg_stat_activity.query`.
///
/// Only a process with no user statement passes a `query`: a parallel build worker, a background
/// merge worker, the mutable sweep. Any other backend's `query` is the user's statement.
pub(super) fn report_status(title: &str, query: Option<&str>) {
    let title = CString::new(title).expect("a status title has no NUL byte");
    // SAFETY: `title` is NUL-terminated and outlives the call, which copies it into this
    // backend's title buffer.
    unsafe { set_ps_display_suffix(title.as_ptr()) };
    if let Some(query) = query {
        let query = CString::new(query).expect("a status line has no NUL byte");
        // SAFETY: `query` is NUL-terminated and outlives the call, which copies it into this
        // backend's own status entry.
        unsafe {
            pg_sys::pgstat_report_activity(pg_sys::BackendState::STATE_RUNNING, query.as_ptr())
        };
    }
}

/// The words for a merge phase, in a build worker's line and a merge worker's line.
pub(super) fn merge_phase_label(phase: MergePhase<'_>) -> &'static str {
    match phase {
        MergePhase::DocIdMapping => "document mapping",
        MergePhase::InvertedIndex => "inverted index",
        MergePhase::FastFields => "fast fields",
        MergePhase::Store => "document store",
        MergePhase::Vectors => "vectors",
        MergePhase::VectorTrain => "training",
        MergePhase::VectorAssign => "assigning",
        MergePhase::VectorWrite => "writing vectors",
        MergePhase::Custom([STATS_EXT]) => "statistics",
        MergePhase::Custom([CTID_MAP_EXT]) => "tuple map",
        _ => "custom components",
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn merge_phase_labels() {
        let labels = [
            (MergePhase::DocIdMapping, "document mapping"),
            (MergePhase::InvertedIndex, "inverted index"),
            (MergePhase::FastFields, "fast fields"),
            (MergePhase::Store, "document store"),
            (MergePhase::Vectors, "vectors"),
            (MergePhase::VectorTrain, "training"),
            (MergePhase::VectorAssign, "assigning"),
            (MergePhase::VectorWrite, "writing vectors"),
            (MergePhase::Custom(&[STATS_EXT]), "statistics"),
            (MergePhase::Custom(&[CTID_MAP_EXT]), "tuple map"),
            (MergePhase::Custom(&["marker"]), "custom components"),
            (
                MergePhase::Custom(&[STATS_EXT, CTID_MAP_EXT]),
                "custom components",
            ),
        ];
        for (phase, label) in labels {
            assert_eq!(merge_phase_label(phase), label, "{phase:?}");
        }
    }
}
