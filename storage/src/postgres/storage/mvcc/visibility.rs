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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

use super::columnar::Run;
use super::{Committed, Directory, Pending, merge, merge_sorted};
use crate::api::{HashMap, HashSet};
use crate::postgres::heap::HeapFetchState;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::u64_to_item_pointer;
use pgrx::pg_sys::{self, Datum, Snapshot, TransactionId};
use pgrx::{direct_function_call_as_datum, varlena_to_byte_slice};
use std::ops::Range;
use std::{ptr, slice};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Committed,
    Aborted,
    InProgress,
    Unknown,
}

/// Uses PostgreSQL's epoch check and truncation lock. A bare TransactionIdDidCommit
/// is unsafe for an arbitrary XID copied from an older directory generation.
pub unsafe fn outcome(xid: u64) -> Outcome {
    let Some(value) =
        direct_function_call_as_datum(pg_sys::pg_xact_status, &[Some(Datum::from(xid))])
    else {
        return Outcome::Unknown;
    };
    let text = value.cast_mut_ptr::<pg_sys::varlena>();
    let result = match varlena_to_byte_slice(text) {
        b"committed" => Outcome::Committed,
        b"aborted" => Outcome::Aborted,
        b"in progress" => Outcome::InProgress,
        _ => Outcome::Unknown,
    };
    pg_sys::pfree(text.cast());
    result
}

// Like FullTransactionIdFromAllowableAt, for recent XIDs from a pinned tuple or snapshot.
pub(super) fn full_xid(xid: TransactionId, next: u64) -> u64 {
    next.wrapping_sub((next as u32).wrapping_sub(xid.into_inner()) as u64)
}

/// The caller must already have verified this insertion or deletion committed.
/// Keep the physical XID. pg_subtrans may already have discarded its parent.
pub unsafe fn committed_xid(xid: TransactionId) -> Option<u64> {
    if xid == pg_sys::InvalidTransactionId {
        return None;
    }
    if xid == pg_sys::FrozenTransactionId || xid == pg_sys::BootstrapTransactionId {
        return Some(0);
    }
    if pg_sys::GlobalVisCheckRemovableXid(ptr::null_mut(), xid) {
        return Some(0);
    }
    Some(full_xid(xid, pg_sys::ReadNextFullTransactionId().value))
}

#[derive(Debug)]
struct QuerySnapshot {
    xmin: u64,
    xmax: u64,
    active: HashSet<u64>,
}

impl QuerySnapshot {
    unsafe fn capture(snapshot: Snapshot) -> Option<Self> {
        let snapshot = snapshot.as_ref()?;
        if snapshot.snapshot_type != pg_sys::SnapshotType::SNAPSHOT_MVCC
            || snapshot.takenDuringRecovery
            || snapshot.suboverflowed
            || pg_sys::XactIsoLevel == pg_sys::XACT_SERIALIZABLE as i32
        {
            return None;
        }
        let next = pg_sys::ReadNextFullTransactionId().value;
        // XidInMVCCSnapshot checks both arrays for a non-overflowed primary snapshot.
        let mut active = HashSet::default();
        for (xids, len) in [
            (snapshot.xip, snapshot.xcnt as usize),
            (snapshot.subxip, snapshot.subxcnt as usize),
        ] {
            if len > 0 {
                let entries = slice::from_raw_parts(xids, len);
                active.extend(entries.iter().map(|&xid| full_xid(xid, next)));
            }
        }
        Some(Self {
            xmin: full_xid(snapshot.xmin, next),
            xmax: full_xid(snapshot.xmax, next),
            active,
        })
    }

    fn sees(&self, xid: u64) -> bool {
        xid < self.xmin || (xid < self.xmax && !self.active.contains(&xid))
    }
}

impl Directory<'_> {
    // Only a batch of final outcomes can be reused. Store the deleting XIDs
    // so even a query with an earlier snapshot can use the same batch.
    unsafe fn resolve_pending(
        &self,
        query: &QuerySnapshot,
        snapshot: Snapshot,
        slots: usize,
    ) -> (Vec<Committed>, bool) {
        let mut deleted = Vec::with_capacity(slots);
        let mut statuses = HashMap::default();
        let mut heap = None;
        let current = pg_sys::GetTopFullTransactionIdIfAny().value;
        let mut reusable = true;
        for event in self.pending() {
            let Pending {
                ctid,
                xmax,
                snapshot_xid,
                cmax,
            } = event;
            let visible_xid = if xmax == 0 {
                snapshot_xid
            } else if current != 0 && snapshot_xid == current {
                reusable = false;
                if cmax >= (*snapshot).curcid
                    || !pg_sys::TransactionIdIsCurrentTransactionId(TransactionId::from(
                        xmax as u32,
                    ))
                {
                    continue;
                }
                0
            } else {
                match event.resolve(&mut statuses) {
                    Outcome::Committed => snapshot_xid,
                    Outcome::Aborted => continue,
                    Outcome::InProgress => {
                        reusable = false;
                        continue;
                    }
                    Outcome::Unknown => {
                        reusable = false;
                        if !query.sees(snapshot_xid) {
                            continue;
                        }
                        let fetch = heap.get_or_insert_with(|| {
                            HeapFetchState::new(&self.index.heap_relation().expect("missing heap"))
                        });
                        let mut tid = pg_sys::ItemPointerData::default();
                        u64_to_item_pointer(ctid, &mut tid);
                        if fetch.fetch_tuple(&mut tid, snapshot, &mut false, &mut false) {
                            continue;
                        }
                        0
                    }
                }
            };
            deleted.push(Committed {
                ctid,
                snapshot_xid: visible_xid,
            });
        }
        deleted.sort_unstable();
        deleted.dedup_by_key(|entry| entry.ctid);
        (deleted, reusable)
    }
}

/// Owned snapshot and sorted runs. After loading, visibility makes no backend calls.
#[derive(Debug)]
pub struct Visibility {
    snapshot: QuerySnapshot,
    pub(super) runs: Vec<Run>,
}

impl Visibility {
    /// The caller holds cleanup admission across segment selection and this load.
    pub unsafe fn load(index: &PgSearchRelation, snapshot: Snapshot) -> Option<Self> {
        let flags = index.rd_index.as_ref()?;
        if !(flags.indisvalid && flags.indisready && flags.indislive) {
            return None;
        }
        let query = QuerySnapshot::capture(snapshot)?;
        let directory = Directory::read(index)?;
        let runs =
            directory.cached_runs(|slots| directory.resolve_pending(&query, snapshot, slots))?;
        Some(Self {
            snapshot: query,
            runs,
        })
    }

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
    use super::super::columnar::DeleteRun;
    use super::*;

    #[test]
    fn full_xid_wraparound() {
        let epoch = 1u64 << u32::BITS;
        let next = epoch + 12;
        assert_eq!(full_xid(u32::MAX.into(), next), epoch - 1);
        assert_eq!(full_xid(3.into(), next), epoch + 3);
        assert_eq!(full_xid(12.into(), next), next);
    }

    #[test]
    fn delete_blocks_coalesces_runs_and_keeps_snapshot_checks() {
        let delete = |block: u64, snapshot_xid| Committed {
            ctid: (block << u16::BITS) + 1,
            snapshot_xid,
        };
        let view = Visibility {
            snapshot: QuerySnapshot {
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
            snapshot: QuerySnapshot {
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
