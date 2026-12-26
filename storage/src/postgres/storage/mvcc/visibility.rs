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

use super::{Committed, Directory, Pending};
use crate::api::{HashMap, HashSet};
use crate::postgres::heap::HeapFetchState;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::utils::u64_to_item_pointer;
use fleet::{Snapshot as QuerySnapshot, Visibility as SharedVisibility};
use pgrx::pg_sys::{self, Datum, Snapshot, TransactionId};
use pgrx::{direct_function_call_as_datum, varlena_to_byte_slice};
use std::{ops::Deref, sync::Arc};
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

unsafe fn capture(snapshot: Snapshot) -> Option<QuerySnapshot> {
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
    Some(QuerySnapshot {
        xmin: full_xid(snapshot.xmin, next),
        xmax: full_xid(snapshot.xmax, next),
        active,
    })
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
pub struct Visibility(Arc<SharedVisibility>);

impl Deref for Visibility {
    type Target = SharedVisibility;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Visibility {
    /// The caller holds cleanup admission across segment selection and this load.
    pub unsafe fn load(index: &PgSearchRelation, snapshot: Snapshot) -> Option<Self> {
        let flags = index.rd_index.as_ref()?;
        if !(flags.indisvalid && flags.indisready && flags.indislive) {
            return None;
        }
        let query = capture(snapshot)?;
        let directory = Directory::read(index)?;
        let runs =
            directory.cached_runs(|slots| directory.resolve_pending(&query, snapshot, slots))?;
        Some(Self(Arc::new(SharedVisibility {
            snapshot: query,
            runs,
        })))
    }

    pub fn share(&self) -> Arc<SharedVisibility> {
        self.0.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_xid_wraparound() {
        let epoch = 1u64 << u32::BITS;
        let next = epoch + 12;
        assert_eq!(full_xid(u32::MAX.into(), next), epoch - 1);
        assert_eq!(full_xid(3.into(), next), epoch + 3);
        assert_eq!(full_xid(12.into(), next), next);
    }
}
