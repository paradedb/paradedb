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
//! What the planner and the executor take from the component: logical split points stamped
//! by a partitioned build, and the execution segments a range partition has to search. The
//! planner keeps only the values; segment ownership is resolved at execution.

use std::cmp::Ordering;
use std::ops::Bound;

use tantivy::SegmentOrdinal;
use tantivy::index::SegmentId;

use super::SegmentStats;
use crate::api::HashSet;
use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::pdb_owned_value::PdbOwnedValue;
use crate::postgres::rel::PgSearchRelation;
use crate::scan::range_partitioning::RangePartitioning;

/// Split points for `partition_by`, collected from the boxes of the visible segments: every
/// box edge is a split point. `None` if no segment has a box. A segment without a box is not
/// a problem: at execution, it is kept or skipped on its own statistics.
pub fn persisted_split_points(
    indexrel: &PgSearchRelation,
    partition_by: &str,
) -> anyhow::Result<Option<Vec<PdbOwnedValue>>> {
    if indexrel.options().partition_by().is_empty() {
        return Ok(None);
    }
    let index = crate::index::open_index(MvccSatisfies::Snapshot.directory(indexrel))?;
    let Ok(field) = index.schema().get_field(partition_by) else {
        return Ok(None);
    };
    let mut points = Vec::new();
    for segment in index.searchable_segments()? {
        let Some(stats) = SegmentStats::of_segment(&segment)? else {
            continue;
        };
        let Some(bounds) = stats.logical(field)? else {
            continue;
        };
        for bound in [bounds.lower, bounds.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = bound {
                points.push(v);
            }
        }
    }
    points.sort_unstable_by(PdbOwnedValue::total_cmp);
    points.dedup_by(|a, b| a.total_cmp(b) == Ordering::Equal);
    Ok((!points.is_empty()).then_some(points))
}

/// How a segment's bounds relate to a partition's range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentInclusion {
    /// The segment is fully contained within the partition; no range filter needed.
    FullyIncluded,
    /// The segment overlaps the partition boundary; range filter must be applied.
    PartiallyIncluded,
    /// The segment does not intersect the partition; excluded from execution.
    Excluded,
}

/// The classified segments for a given partition. Pruned segments are listed by ID, not
/// counted, so a receiver can prove the decisions were made over its own segment view.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PartitionSegments {
    pub included: Vec<SegmentId>,
    pub partially_included: Vec<SegmentId>,
    pub pruned: Vec<SegmentId>,
}

impl PartitionSegments {
    /// Whether these decisions were made over exactly `reader`'s segment view: the three lists
    /// name every segment of the view once and nothing else. Mutable segments keep their ID
    /// across views and are always partially included, so ID identity is sufficient.
    pub fn covers_view(&self, reader: &SearchIndexReader) -> bool {
        let snapshot = reader.segment_stats_snapshot();
        let listed: HashSet<SegmentId> = self
            .included
            .iter()
            .chain(&self.partially_included)
            .chain(&self.pruned)
            .copied()
            .collect();
        listed.len() == self.included.len() + self.partially_included.len() + self.pruned.len()
            && listed.len() == reader.segment_readers().len()
            && listed
                .iter()
                .all(|id| snapshot.segment_index(*id).is_some())
    }
}

#[cfg(any(test, feature = "pg_test"))]
impl PartitionSegments {
    pub fn len(&self) -> usize {
        self.included.len() + self.partially_included.len()
    }

    pub fn is_empty(&self) -> bool {
        self.included.is_empty() && self.partially_included.is_empty()
    }

    pub fn contains(&self, id: &SegmentId) -> bool {
        self.included.contains(id) || self.partially_included.contains(id)
    }
}

#[cfg(any(test, feature = "pg_test"))]
impl IntoIterator for PartitionSegments {
    type Item = SegmentId;
    type IntoIter = std::vec::IntoIter<SegmentId>;

    fn into_iter(self) -> Self::IntoIter {
        let mut all = self.included;
        all.extend(self.partially_included);
        all.into_iter()
    }
}

#[cfg(any(test, feature = "pg_test"))]
impl From<PartitionSegments> for Vec<SegmentId> {
    fn from(segments: PartitionSegments) -> Self {
        segments.into_iter().collect()
    }
}

/// The segments of `reader` that can hold a row of `partition`, classified by whether they
/// require a partition `RangeQuery` or are fully contained within the partition range.
///
/// A segment the reader would not search at all (it is empty, or the reader's query rules it
/// out from its statistics) is pruned before its partition-column statistics are decoded. The
/// three lists still name every segment of the view, so the classification can be shipped to
/// workers, and `EXPLAIN` counts the same segments that execution skips.
pub fn segments_for_partition(
    reader: &SearchIndexReader,
    boundaries: &RangePartitioning,
    partition: usize,
) -> PartitionSegments {
    let range = boundaries.partition_range(partition);
    let field = range
        .as_ref()
        .and_then(|_| {
            reader
                .schema()
                .search_field(boundaries.partition_by.as_ref())
        })
        .filter(|field| field.stats_order_matches_values());
    let snapshot = reader.segment_stats_snapshot();
    let mut segments = PartitionSegments {
        included: Vec::new(),
        partially_included: Vec::new(),
        pruned: Vec::new(),
    };
    for (ord, id) in reader.segment_ids().into_iter().enumerate() {
        let inclusion = if !reader.is_candidate(ord as SegmentOrdinal) {
            SegmentInclusion::Excluded
        } else {
            match (&range, &field) {
                // A single partition: every segment is inside it.
                (None, _) => SegmentInclusion::FullyIncluded,
                (Some(range), Some(field)) => {
                    snapshot.classify_partition_segment(ord, field, range)
                }
                (Some(_), None) => SegmentInclusion::PartiallyIncluded,
            }
        };
        match inclusion {
            SegmentInclusion::FullyIncluded => segments.included.push(id),
            SegmentInclusion::PartiallyIncluded => segments.partially_included.push(id),
            SegmentInclusion::Excluded => segments.pruned.push(id),
        }
    }
    segments
}
