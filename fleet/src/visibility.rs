// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

use bytemuck::{Pod, Zeroable};
use rustc_hash::FxHashSet as HashSet;
use serde::{Deserialize, Serialize};
use std::ops::Range;

mod blocks;
mod run;

pub use itertools::kmerge as merge_sorted;
pub use run::{DeleteRun, DeleteSegment, MAX_SEGMENT_BYTES, Run, RunId, SEGMENT_ROWS, run_id};

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Pod, Zeroable, Serialize, Deserialize,
)]
#[repr(C)]
pub struct Committed {
    pub ctid: u64,
    pub snapshot_xid: u64,
}

pub fn merge<I: Iterator<Item = Committed>>(
    inputs: impl Iterator<Item = I>,
) -> impl Iterator<Item = Committed> {
    let mut last = None;
    merge_sorted(inputs).filter(move |entry| last.replace(entry.ctid) != Some(entry.ctid))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub xmin: u64,
    pub xmax: u64,
    pub active: HashSet<u64>,
}

impl Snapshot {
    pub fn sees(&self, xid: u64) -> bool {
        xid < self.xmin || (xid < self.xmax && !self.active.contains(&xid))
    }
}
#[derive(Clone, Debug)]
pub struct Visibility {
    pub snapshot: Snapshot,
    pub runs: Vec<Run>,
}
impl Visibility {
    pub fn has_deletes(&self) -> bool {
        !self.runs.is_empty()
    }

    /// Includes every possible deletion, even those invisible to this snapshot.
    pub fn delete_blocks(&self, span: Range<u32>) -> Option<Vec<Range<u32>>> {
        let runs = self
            .runs
            .iter()
            .map(|run| run.blocks(span.clone()))
            .collect::<Option<Vec<_>>>()?;
        let mut ranges: Vec<Range<u32>> = Vec::new();
        for block in merge_sorted(runs) {
            if let Some(last) = ranges.last_mut()
                && block <= last.end
            {
                last.end = block + 1;
            } else {
                ranges.push(block..block + 1);
            }
        }
        Some(ranges)
    }

    pub fn may_have_deletes(&self, first: u64, last: u64) -> bool {
        self.runs
            .iter()
            .any(|run| run.range(first, last).next().is_some())
    }

    pub fn all_inserts_visible_through(&self, max_xmin: u64) -> bool {
        max_xmin < self.snapshot.xmin
    }

    pub fn sees_insert(&self, xmin: u64) -> bool {
        self.snapshot.sees(xmin)
    }

    pub fn is_deleted(&self, ctid: u64) -> bool {
        self.runs
            .iter()
            .any(|run| run.lookup(ctid).is_some_and(|xid| self.snapshot.sees(xid)))
    }

    pub fn is_visible(&self, ctid: u64, xmin: u64) -> bool {
        self.sees_insert(xmin) && !self.is_deleted(ctid)
    }

    pub fn deleted_ctids(&self) -> impl Iterator<Item = u64> + '_ {
        self.deleted_ctids_in_range(0, u64::MAX)
    }

    pub fn deleted_ctids_in_range(&self, first: u64, last: u64) -> impl Iterator<Item = u64> + '_ {
        let runs = self.runs.iter().map(move |run| run.range(first, last));
        merge(runs)
            .filter(|entry| self.snapshot.sees(entry.snapshot_xid))
            .map(|entry| entry.ctid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delete_blocks_coalesces_runs_and_keeps_snapshot_checks() {
        let delete = |block: u64, snapshot_xid| Committed {
            ctid: (block << u16::BITS) + 1,
            snapshot_xid,
        };
        let view = Visibility {
            snapshot: Snapshot {
                xmin: 13,
                xmax: 18,
                active: [13].into_iter().collect(),
            },
            runs: vec![
                DeleteRun::from(&[delete(1, 12), delete(3, 13), delete(7, 9)][..]).into(),
                DeleteRun::from(&[delete(2, 0), delete(3, 13), delete(6, 18)][..]).into(),
            ],
        };
        assert_eq!(view.delete_blocks(0..8).unwrap(), [1..4, 6..8]);
        assert_eq!(view.delete_blocks(2..7).unwrap(), [2..4, 6..7]);
        assert!(view.delete_blocks(4..6).unwrap().is_empty());
        assert!(!view.is_deleted(delete(3, 13).ctid));
        assert!(view.is_deleted(delete(7, 9).ctid));
    }

    #[test]
    fn point_lookup_and_range_merge_agree() {
        let delete = |ctid, snapshot_xid| Committed { ctid, snapshot_xid };
        let view = Visibility {
            snapshot: Snapshot {
                xmin: 13,
                xmax: 18,
                active: [13, 15].into_iter().collect(),
            },
            runs: vec![
                DeleteRun::from(&[delete(1, 15), delete(3, 16), delete(5, 18)][..]).into(),
                DeleteRun::from(&[delete(2, 0), delete(3, 16), delete(4, 12)][..]).into(),
            ],
        };
        assert!(view.all_inserts_visible_through(12));
        assert!(!view.all_inserts_visible_through(13));
        assert!(view.is_visible(1, 0));
        assert!(!view.is_visible(1, 15));
        assert!(!view.is_visible(1, 18));
        assert!(view.is_visible(5, 17));
        assert_eq!(view.deleted_ctids().collect::<Vec<_>>(), [2, 3, 4]);
        for first in 0..=6 {
            for last in 0..=6 {
                let point = (first..=last).filter(|&id| view.is_deleted(id));
                assert!(view.deleted_ctids_in_range(first, last).eq(point));
            }
        }
    }
}
