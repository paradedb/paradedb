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
#![allow(unsafe_op_in_unsafe_fn)]

use crate::api::HashSet;
#[cfg(feature = "pg_test")]
use crate::index::directory::check_stale_mask_publication;
use crate::index::merge_policy::LayeredMergePolicy;
use crate::index::mvcc::MvccSatisfies;
use crate::index::writer::index::SearchIndexMerger;
use crate::postgres::merge::{MergeMode, merge_index};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::SegmentMetaEntry;
use crate::postgres::storage::coordination_test::{live_segments, merge_pause, selection_pause};
use crate::postgres::storage::metadata::MetaPage;
use pgrx::{PgRelation, pg_extern, pg_sys};
use tantivy::index::SegmentId;

#[cfg(feature = "pg_test")]
use {
    crate::index::reader::index::SearchIndexReader,
    crate::index::stats::persisted_split_points,
    common::postgres::customscan::mpp::interrupt::{
        HeldInterrupts, PgTokioRuntime, cancel_pending, check_for_interrupts, is_main_thread,
        try_run_on_main_thread_with,
    },
    pgrx::{PgSqlErrorCode::ERRCODE_RAISE_EXCEPTION, Spi, ereport},
    std::io::{Write, stderr},
    std::mem::DropGuard,
};

#[cfg(feature = "pg_test")]
#[pg_extern(sql = false)]
unsafe fn test_s3_split_points(index: PgRelation, field: &str) -> String {
    let index = PgSearchRelation::with_lock(index.oid(), pg_sys::AccessShareLock as _);
    serde_json::to_string(&persisted_split_points(&index, field).unwrap()).unwrap()
}

#[cfg(feature = "pg_test")]
#[pg_extern(sql = false)]
unsafe fn test_s3_deny() {
    unsafe extern "C-unwind" fn deny(
        _: *mut pg_sys::List,
        #[cfg(not(feature = "pg15"))] _: *mut pg_sys::List,
        _: bool,
    ) -> bool {
        false
    }
    pg_sys::ExecutorCheckPerms_hook = Some(deny);
}

#[cfg(feature = "pg_test")]
#[pg_extern(sql = false)]
unsafe fn test_s3_dispatched_read(
    index: PgRelation,
    worker: bool,
    nested: bool,
    expected_error: &str,
) -> bool {
    let oid = index.oid();
    let expect_diagnostic = !expected_error.is_empty();
    let runtime = PgTokioRuntime::new().unwrap();
    let worker = worker.then(|| (HeldInterrupts::hold(), runtime.enter_mpp_worker()));
    let read = runtime.spawn(async move {
        assert!(!is_main_thread());
        // We intentionally do NOT use `impl_safe_drop!` because this worker must signal even on unwind.
        let _notify = DropGuard::new((), |_| {
            let _ = writeln!(stderr(), "S3 read returned to submitter");
        });
        let result = try_run_on_main_thread_with(
            |_| {
                assert!(is_main_thread());
                if nested {
                    return Ok(Spi::get_one::<bool>("SELECT nested_scan(1)")
                        .unwrap()
                        .unwrap());
                }
                let index = PgSearchRelation::with_lock(oid, pg_sys::AccessShareLock as _);
                let reader = SearchIndexReader::empty(&index, MvccSatisfies::Snapshot).unwrap();
                Ok(reader
                    .segment_readers()
                    .iter()
                    .any(|segment| segment.alive_bitset().is_some()))
            },
            |message| message,
        );
        if nested {
            let cancelled = result.is_err() && !expect_diagnostic;
            assert_eq!(cancel_pending(), cancelled);
            let mut entered = false;
            let probe = try_run_on_main_thread_with(
                |_| {
                    entered = true;
                    Ok(())
                },
                |message| message,
            );
            assert_eq!(entered, !cancelled);
            assert_eq!(probe.is_err(), cancelled);
        }
        result
    });
    let result = runtime.block_on(read);
    runtime.shutdown_workers();
    let result = result.unwrap();
    if let Some((held, guard)) = worker {
        guard.finish(held);
    } else {
        check_for_interrupts();
    }
    if expect_diagnostic {
        assert_eq!(result.unwrap_err(), expected_error);
        // Roll back the failed SPI call in the test's PL/pgSQL exception block.
        ereport!(ERROR, ERRCODE_RAISE_EXCEPTION, "worker diagnostic verified");
    }
    result.unwrap()
}

#[cfg(feature = "pg_test")]
#[pg_extern(sql = false)]
unsafe fn test_s3_stale_mask_publication(index: PgRelation) {
    let index = PgSearchRelation::with_lock(index.oid(), pg_sys::AccessShareLock as _);
    check_stale_mask_publication(&index);
}

/// Runs a foreground `merge_index` whose single layer admits every live segment, and returns how
/// many of the segments live beforehand it consumed. A lone mutable segment converted to an
/// immutable one counts as one; zero means selection found no candidate.
#[pg_extern]
unsafe fn test_merge_index(index: PgRelation) -> i64 {
    let index = PgSearchRelation::with_lock(index.oid(), pg_sys::AccessShareLock as _);
    let metadata = MetaPage::open(&index);
    let before = live_segments(&metadata);
    let layer_size = before
        .iter()
        .map(|entry| entry.byte_size())
        .max()
        .expect("fixture must have segments");
    let before: HashSet<SegmentId> = before.iter().map(SegmentMetaEntry::segment_id).collect();
    let merge_pins = metadata.pin_merge();
    let merge_lock = metadata.acquire_merge_lock();
    let merger = SearchIndexMerger::open(&index, MvccSatisfies::Mergeable).unwrap();
    selection_pause();
    let mut policy = LayeredMergePolicy::new(vec![layer_size]);
    policy.set_mergeable_segment_entries(&metadata, &merge_lock, &merger);
    let (merge_lock, candidates, _, _) = policy
        .simulate_supported(&merger, &metadata, merge_lock)
        .unwrap();
    let selected: HashSet<SegmentId> = candidates
        .iter()
        .flat_map(|(_, candidate)| candidate.0.iter().copied())
        .collect();
    merge_index(
        &index,
        merger,
        &candidates,
        merge_lock,
        merge_pins,
        MergeMode::Foreground,
        pg_sys::GetCurrentFullTransactionId(),
        pg_sys::ReadNextFullTransactionId(),
    );
    let after: HashSet<SegmentId> = live_segments(&MetaPage::open(&index))
        .iter()
        .map(SegmentMetaEntry::segment_id)
        .collect();
    before
        .difference(&after)
        .filter(|id| selected.contains(*id))
        .count() as i64
}

#[pg_extern]
unsafe fn test_vacuum_active(index: PgRelation) -> bool {
    let index = PgSearchRelation::with_lock(index.oid(), pg_sys::AccessShareLock as _);
    MetaPage::open(&index)
        .vacuum_list()
        .is_ambulkdelete_running()
}

#[pg_extern]
unsafe fn test_live_docs(index: PgRelation) -> i64 {
    let index = PgSearchRelation::with_lock(index.oid(), pg_sys::AccessShareLock as _);
    live_segments(&MetaPage::open(&index))
        .iter()
        .map(|entry| entry.num_docs() as i64)
        .sum()
}

#[pg_extern]
unsafe fn test_hold_merger(index: PgRelation, fail: bool) -> i32 {
    let index = PgSearchRelation::with_lock(index.oid(), pg_sys::AccessShareLock as _);
    let metadata = MetaPage::open(&index);
    let _merge_pins = metadata.pin_merge();
    drop(metadata.acquire_merge_lock());
    merge_pause();
    if fail {
        pgrx::error!("injected merge-pin ERROR");
    }
    pg_sys::InterruptHoldoffCount as i32
}

#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    /// Target for `pgrx_tests::run_test` so `tests/merge_cleanup.rs` can start the test server
    /// without running a real test as a side effect.
    #[pg_test]
    fn bootstrap_test_server() {}
}

#[pg_extern]
unsafe fn test_hold_retired_cleanup(index: PgRelation) {
    let index = PgSearchRelation::with_lock(index.oid(), pg_sys::AccessShareLock as _);
    let _admission = MetaPage::open(&index).lock_retired_for_test();
    merge_pause();
}
