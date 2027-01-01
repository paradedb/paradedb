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

use crate::api::{HashMap, HashSet};
use crate::index::merge_policy::LayeredMergePolicy;
use crate::index::mvcc::MvccSatisfies;
use crate::index::writer::index::SearchIndexMerger;
use crate::postgres::catalog::{OidExt, lookup_extension_version, paradedb_index_oids};
use crate::postgres::delete::VacuumSignal;
use crate::postgres::index::free_leaf_partition_indexes;
use crate::postgres::index_owner::IndexOwnerGuard;
use crate::postgres::locks::AdvisoryLock;
use crate::postgres::merge::{
    MergeMode, MergeSlot, MergeSlotVariant, MergeStyle, do_merge, merge_crash_details, merge_index,
    warn_unsupported_vector_merge,
};
use crate::postgres::ps_status::{MERGING, set_ps_display_suffix};
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::storage::block::MVCCEntry;
use crate::postgres::storage::metadata::MetaPage;
use common::dst;
use pgrx::bgworkers::{BackgroundWorker, BackgroundWorkerBuilder, SignalWakeFlags};
use pgrx::pg_sys::panic::{CaughtError, ErrorReport};
use pgrx::{
    GucContext, GucFlags, GucRegistry, GucSetting, IntoDatum, PgLogLevel, PgTryBuilder,
    check_for_interrupts, function_name, pg_guard, pg_sys,
};
use std::ffi::CStr;
use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};
use tantivy::index::SegmentId;

/// Documents in each mutable segment, by index and segment.
type SegmentCounts = HashMap<(pg_sys::Oid, SegmentId), usize>;

static INTERVAL_MS: GucSetting<i32> = GucSetting::<i32>::new(1000);
const SWEEP_MERGE_MULTIPLIER: usize = 2;
const BACKGROUND_MERGE_COOLDOWN: Duration = Duration::from_secs(30);

// Check for missing workers and new databases independently of the sweep interval.
const WORKER_CHECK_INTERVAL: Duration = Duration::from_secs(30);

// Yield to database maintenance on the same cadence as PostgreSQL's DROP DATABASE wait.
const DATABASE_CHECK_INTERVAL: Duration = Duration::from_millis(100);

// Release workers must match their loaded library even after a newer package replaces `.control`,
// while development installs use pgrx's assembled ephemeral version when fragments are present.
const LIBRARY_SCHEMA_VERSION: &str = match pgrx::extversion!() {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

pub fn init() {
    GucRegistry::define_int_guc(
        c"paradedb.mutable_sweep_interval",
        c"Time between mutable-segment sweeps, in milliseconds.",
        c"Zero disables periodic sweeps. Write-triggered merging is unaffected.",
        &INTERVAL_MS,
        0,
        i32::MAX,
        GucContext::Sighup,
        GucFlags::UNIT_MS,
    );
    BackgroundWorkerBuilder::new("pg_search mutable sweep launcher")
        .enable_spi_access()
        .set_library("pg_search")
        .set_function("mutable_sweep_launcher")
        .set_restart_time(Some(Duration::from_secs(1)))
        .load();
}

unsafe fn connect(database: Option<pg_sys::Oid>) {
    super::install_worker_sigterm_handler();
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP);
    BackgroundWorker::connect_worker_to_spi_by_oid(database, None);
    if pg_sys::synchronous_commit > pg_sys::SyncCommitLevel::SYNCHRONOUS_COMMIT_LOCAL_FLUSH as i32 {
        pg_sys::SetConfigOption(
            c"synchronous_commit".as_ptr(),
            c"local".as_ptr(),
            pg_sys::GucContext::PGC_SUSET,
            pg_sys::GucSource::PGC_S_OVERRIDE,
        );
    }
}

unsafe fn reload() {
    check_for_interrupts();
    if BackgroundWorker::sighup_received() {
        pg_sys::ProcessConfigFile(pg_sys::GucContext::PGC_SIGHUP);
    }
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn mutable_sweep_launcher(_arg: pg_sys::Datum) {
    connect(None);
    let mut worker_context = pgrx::PgMemoryContexts::new("pg_search sweep worker handles");
    loop {
        reload();
        if INTERVAL_MS.get() != 0 {
            let (databases, active) = BackgroundWorker::transaction(|| {
                let mut active = HashSet::default();
                for backend in 1..=pg_sys::pgstat_fetch_stat_numbackends() {
                    #[cfg(feature = "pg15")]
                    let status = pg_sys::pgstat_fetch_stat_beentry(backend);
                    #[cfg(not(feature = "pg15"))]
                    let status = {
                        let entry = pg_sys::pgstat_get_local_beentry_by_index(backend);
                        if entry.is_null() {
                            continue;
                        }
                        &raw mut (*entry).backendStatus
                    };
                    if !status.is_null()
                        && (*status).st_backendType == pg_sys::BackendType::B_BG_WORKER
                        && CStr::from_ptr((*status).st_appname) == c"pg_search mutable sweep"
                    {
                        active.insert((*status).st_databaseid);
                    }
                }
                let relation =
                    pg_sys::table_open(pg_sys::DatabaseRelationId, pg_sys::AccessShareLock as _);
                let scan = pg_sys::systable_beginscan(
                    relation,
                    pg_sys::InvalidOid,
                    false,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                );
                let mut databases = HashSet::default();
                loop {
                    let tuple = pg_sys::systable_getnext(scan);
                    if tuple.is_null() {
                        break;
                    }
                    let database = &*pgrx::GETSTRUCT!(tuple)
                        .get()
                        .cast::<pg_sys::FormData_pg_database>();
                    if database.datallowconn
                        && !database.datistemplate
                        && database.datconnlimit >= -1
                    {
                        databases.insert(database.oid);
                    }
                }
                pg_sys::systable_endscan(scan);
                pg_sys::table_close(relation, pg_sys::AccessShareLock as _);
                (databases, active)
            });
            for database in databases {
                if active.contains(&database) {
                    continue;
                }
                worker_context.switch_to(|_| {
                    let _ = BackgroundWorkerBuilder::new("pg_search mutable sweep")
                        .enable_spi_access()
                        .set_library("pg_search")
                        .set_function("mutable_sweep_database")
                        .set_argument(database.into_datum())
                        .load_dynamic();
                });
                worker_context.reset();
            }
        }
        if !BackgroundWorker::wait_latch(Some(WORKER_CHECK_INTERVAL)) {
            return;
        }
    }
}

/// Lock the database against maintenance such as `DROP DATABASE`, unless it's already under way.
/// The lock lasts for one transaction, or for a whole pass until [`unlock_database`].
unsafe fn try_lock_database(whole_pass: bool) -> bool {
    BackgroundWorker::transaction(|| unsafe {
        let tag = pg_sys::LOCKTAG {
            locktag_field1: pg_sys::InvalidOid.into(),
            locktag_field2: pg_sys::DatabaseRelationId.into(),
            locktag_field3: pg_sys::MyDatabaseId.into(),
            locktag_field4: 0,
            locktag_type: pg_sys::LockTagType::LOCKTAG_OBJECT as u8,
            locktag_lockmethodid: pg_sys::DEFAULT_LOCKMETHOD as u8,
        };
        if pg_sys::LockAcquire(&tag, pg_sys::RowExclusiveLock as _, false, true)
            == pg_sys::LockAcquireResult::LOCKACQUIRE_NOT_AVAIL
        {
            return false;
        }
        if whole_pass {
            pg_sys::LockSharedObjectForSession(
                pg_sys::DatabaseRelationId,
                pg_sys::MyDatabaseId,
                0,
                pg_sys::RowExclusiveLock as _,
            );
        }
        true
    })
}

unsafe fn unlock_database() {
    unsafe {
        pg_sys::UnlockSharedObjectForSession(
            pg_sys::DatabaseRelationId,
            pg_sys::MyDatabaseId,
            0,
            pg_sys::RowExclusiveLock as _,
        );
    }
}

/// Log the error and abort the transaction, in the same order as autovacuum.
unsafe fn recover(error: &CaughtError, index_name: Option<String>) {
    // Hold interrupts while cleaning up. PostgreSQL resets the count for its own errors, but not
    // for a Rust panic. One raised while holding a buffer lock would otherwise leave the worker
    // ignoring every interrupt, even shutdown.
    pg_sys::InterruptHoldoffCount = 1;
    let (CaughtError::PostgresError(report)
    | CaughtError::ErrorReport(report)
    | CaughtError::RustPanic {
        ereport: report, ..
    }) = error;
    let index_name = index_name.map_or_else(String::new, |name| format!(" \"{name}\""));
    let mut warning = ErrorReport::new(
        report.sql_error_code(),
        format!("could not sweep index{index_name}: {}", report.message()),
        function_name!(),
    );
    if let Some(detail) = report.detail() {
        warning = warning.set_detail(detail);
    }
    if let Some(hint) = report.hint() {
        warning = warning.set_hint(hint);
    }
    warning.report(PgLogLevel::WARNING);
    pg_sys::AbortOutOfAnyTransaction();
    pg_sys::InterruptHoldoffCount = 0;
}

/// Like [`BackgroundWorker::transaction`], but logs an error and aborts instead of raising it. `work`
/// can set the index name for the log. The abort also releases the session lock on the database.
unsafe fn try_transaction<R>(
    work: impl FnOnce(&mut Option<String>) -> R,
) -> Result<R, Box<CaughtError>> {
    // Saved for the error message, when the catalog can't be read.
    let mut index_name = None;
    let result = PgTryBuilder::new(AssertUnwindSafe(|| {
        Ok(BackgroundWorker::transaction(AssertUnwindSafe(|| {
            work(&mut index_name)
        })))
    }))
    .catch_others(|error| Err(Box::new(error)))
    .execute();
    if let Err(error) = &result {
        recover(error, index_name);
    }
    result
}

/// Report a crash to the DST harness. Development builds panic here.
fn report_crash(error: &CaughtError) {
    dst::observe!(|| {
        if let Some(details) = merge_crash_details(error) {
            dst::assert_unreachable!("pg_search mutable sweep crashed", &details);
        }
    });
}

/// Merge the mutable segments of one index that are idle, or schedule a merge when it has too many
/// segments. Returns whether there was nothing to merge in the second case.
///
/// `current_counts` receives the documents in each mutable segment. A segment is idle when
/// `previous_counts` has the same number.
unsafe fn sweep_index(
    index: &PgSearchRelation,
    previous_counts: &SegmentCounts,
    current_counts: &mut SegmentCounts,
    may_schedule_merge: bool,
) -> bool {
    let mut idle_mutable_segments = HashMap::default();
    let mut visible_segment_count = 0;
    MetaPage::open(index).segment_metas().for_each(|_, entry| {
        if entry.visible() {
            visible_segment_count += 1;
        }
        if entry.is_mutable() && entry.xmax() == pg_sys::InvalidTransactionId {
            let key = (index.oid(), entry.segment_id());
            let count = entry.num_docs();
            current_counts.insert(key, count);
            if previous_counts.get(&key) == Some(&count) {
                idle_mutable_segments.insert(entry.segment_id(), count);
            }
        }
    });
    let needs_merge = || {
        may_schedule_merge
            && visible_segment_count > SWEEP_MERGE_MULTIPLIER * index.target_segment_count()
            && !index.options().background_layer_sizes().is_empty()
    };
    if idle_mutable_segments.is_empty() && !needs_merge() {
        return false;
    }
    if VacuumSignal::new(index.oid()).wants_cancel() {
        return false;
    }

    if idle_mutable_segments.is_empty() {
        return do_merge(index, MergeStyle::Background)
            .expect("should be able to schedule a background merge");
    }
    let Some(_slot) = MergeSlot::new(index.oid(), MergeSlotVariant::Small).lock() else {
        return false;
    };
    let metadata = MetaPage::open(index);
    let Some((merge_pins, merge_lock)) = metadata.try_pin_and_lock_merge() else {
        return false;
    };
    let frozen = metadata.freeze_mutable_segments_matching(|entry| {
        idle_mutable_segments.get(&entry.segment_id()) == Some(&entry.num_docs())
    });
    if frozen.is_empty() {
        return false;
    }
    set_ps_display_suffix(MERGING.as_ptr());
    pg_sys::pgstat_report_activity(pg_sys::BackendState::STATE_RUNNING, MERGING.as_ptr());
    let merger = SearchIndexMerger::open(index, MvccSatisfies::Mergeable)
        .expect("should be able to open mutable sweeper merger");
    let mut policy = LayeredMergePolicy::new(Vec::new());
    policy.set_mergeable_segment_entries(&metadata, &merge_lock, &merger);
    policy.retain(frozen.iter().map(|entry| entry.segment_id()).collect());
    let (candidates, _, skipped) = policy
        .simulate_supported(&merger)
        .expect("should be able to validate mutable sweep candidates");
    warn_unsupported_vector_merge(index, skipped);
    let xid = pg_sys::GetCurrentFullTransactionId();
    merge_index(
        index,
        merger,
        &candidates,
        merge_lock,
        merge_pins,
        MergeMode::Background,
        xid,
        xid,
    );
    false
}

#[pg_guard]
#[unsafe(no_mangle)]
unsafe extern "C-unwind" fn mutable_sweep_database(database: pg_sys::Datum) {
    connect(Some(pg_sys::Oid::from(database.value() as u32)));
    let Some(_worker_lock) = BackgroundWorker::transaction(|| {
        AdvisoryLock::conditional_lock_session(i64::from_be_bytes(*b"pdbsweep"))
    }) else {
        return;
    };
    let mut pass_context = pgrx::PgMemoryContexts::new("pg_search mutable sweep pass");
    let mut next_sweep = Instant::now();
    let mut interval = INTERVAL_MS.get();
    let mut previous_counts = HashMap::default();
    let mut merge_retry_after = HashMap::default();
    let mut sweep_retry_after = HashMap::default();
    loop {
        reload();
        if INTERVAL_MS.get() != interval {
            interval = INTERVAL_MS.get();
            next_sweep = Instant::now();
            previous_counts.clear();
            merge_retry_after.clear();
            sweep_retry_after.clear();
        }
        if interval == 0 {
            return;
        }
        let sweeping = Instant::now() >= next_sweep;
        // Yield to database maintenance while idle; protect merges during an active pass.
        if !try_lock_database(sweeping) {
            return;
        }
        if sweeping {
            merge_retry_after.retain(|_, deadline| *deadline > Instant::now());
            sweep_retry_after.retain(|_, deadline| *deadline > Instant::now());
            // `None` when the worker has to stop, with the database unlocked.
            let observed_counts = pass_context.switch_to(|_| {
                let indexes = BackgroundWorker::transaction(|| {
                    // Planner hooks can hide shard indexes or race with concurrent drops.
                    (lookup_extension_version(c"pg_search").as_deref()
                        == Some(LIBRARY_SCHEMA_VERSION))
                    .then(paradedb_index_oids)
                });
                let Some(indexes) = indexes else {
                    unlock_database();
                    return None;
                };
                pg_sys::pgstat_report_appname(c"pg_search mutable sweep".as_ptr());
                let mut current_counts = HashMap::default();
                for oid in indexes {
                    reload();
                    if INTERVAL_MS.get() == 0 {
                        break;
                    }
                    if sweep_retry_after.contains_key(&oid) {
                        continue;
                    }
                    let swept = try_transaction(|index_name| {
                        let Some(index) = free_leaf_partition_indexes(&[oid]).next() else {
                            return false;
                        };
                        if !(*index.rd_rel).relam.is_paradedb_am() || !index.is_valid() {
                            return false;
                        }
                        *index_name = Some(index.name().to_owned());
                        let _owner = IndexOwnerGuard::enter(&index);
                        sweep_index(
                            &index,
                            &previous_counts,
                            &mut current_counts,
                            !merge_retry_after.contains_key(&oid),
                        )
                    });
                    // A cancel meant for this index must not hit the next one.
                    pg_sys::QueryCancelPending = 0;
                    match swept {
                        Ok(no_candidates) => {
                            if no_candidates {
                                merge_retry_after
                                    .insert(oid, Instant::now() + BACKGROUND_MERGE_COOLDOWN);
                            }
                        }
                        // One broken index must not hold up the others.
                        Err(error) => {
                            report_crash(&error);
                            sweep_retry_after
                                .insert(oid, Instant::now() + BACKGROUND_MERGE_COOLDOWN);
                            if !try_lock_database(true) {
                                return None;
                            }
                        }
                    }
                }
                Some(current_counts)
            });
            let Some(current_counts) = observed_counts else {
                return;
            };
            unlock_database();
            pass_context.reset();
            previous_counts = current_counts;
            pg_sys::pgstat_report_activity(pg_sys::BackendState::STATE_IDLE, std::ptr::null());
            next_sweep = Instant::now() + Duration::from_millis(interval as u64);
        }
        if !BackgroundWorker::wait_latch(Some(
            next_sweep
                .saturating_duration_since(Instant::now())
                .min(DATABASE_CHECK_INTERVAL),
        )) {
            return;
        }
    }
}
