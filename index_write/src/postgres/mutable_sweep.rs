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
use crate::index::remote::{self, Target, migrate};
use crate::index::writer::index::SearchIndexMerger;
use crate::postgres::PgSearchRelation;
use crate::postgres::catalog::{OidExt, lookup_extension_version, paradedb_index_oids};
use crate::postgres::delete::VacuumSignal;
use crate::postgres::index::free_leaf_partition_indexes;
use crate::postgres::locks::AdvisoryLock;
use crate::postgres::merge::{
    MergeMode, MergeSlot, MergeSlotVariant, MergeStyle, do_merge, garbage_collect_index,
    merge_crash_details, merge_index, warn_unsupported_vector_merge,
};
use crate::postgres::ps_status::{MERGING, set_ps_display_suffix};
use crate::postgres::storage::block::MVCCEntry;
use crate::postgres::storage::metadata::MetaPage;
use common::dst;
use pgrx::bgworkers::{BackgroundWorker, BackgroundWorkerBuilder, SignalWakeFlags};
use pgrx::{
    GucContext, GucFlags, GucRegistry, GucSetting, IntoDatum, PgTryBuilder, check_for_interrupts,
    pg_guard, pg_sys,
};
use std::ffi::CStr;
use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};

const DEFAULT_INTERVAL_MS: i32 = 1000;
static INTERVAL_MS: GucSetting<i32> = GucSetting::<i32>::new(DEFAULT_INTERVAL_MS);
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

unsafe fn migrate_largest(index: &PgSearchRelation, target: &Target) -> anyhow::Result<bool> {
    let metadata = MetaPage::open(index);
    let Some((_pins, lock)) = metadata.try_pin_and_lock_merge() else {
        return Ok(false);
    };
    let mut reserved = metadata.vacuum_list().read_list();
    reserved.extend(lock.merge_list().list_segment_ids());
    let Some((_, entry)) = metadata
        .segment_metas()
        .list(None)
        .into_iter()
        .filter(|entry| !reserved.contains(&entry.segment_id()))
        .filter_map(|entry| target.migration_size(&entry).map(|size| (size, entry)))
        .max_by_key(|(size, _)| *size)
    else {
        return Ok(false);
    };
    let xid = pg_sys::GetCurrentFullTransactionId();
    let reservation = lock
        .merge_list()
        .add_segment_ids([&entry.segment_id()], xid)?;
    drop(lock);
    let result = migrate(index, entry);
    metadata
        .acquire_merge_lock()
        .merge_list()
        .remove_entry(reservation)?;
    result?;
    garbage_collect_index(index, xid, pg_sys::ReadNextFullTransactionId());
    Ok(true)
}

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
        if INTERVAL_MS.get() != 0 || remote::configured() {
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
    loop {
        reload();
        if INTERVAL_MS.get() != interval {
            interval = INTERVAL_MS.get();
            next_sweep = Instant::now();
            previous_counts.clear();
            merge_retry_after.clear();
        }
        if interval == 0 && !remote::configured() {
            return;
        }
        let sweeping = Instant::now() >= next_sweep;
        let available = BackgroundWorker::transaction(|| {
            // Yield to database maintenance while idle; protect merges during an active pass.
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
            if sweeping {
                pg_sys::LockSharedObjectForSession(
                    pg_sys::DatabaseRelationId,
                    pg_sys::MyDatabaseId,
                    0,
                    pg_sys::RowExclusiveLock as _,
                );
            }
            true
        });
        if !available {
            return;
        }
        if sweeping {
            merge_retry_after.retain(|_, deadline| *deadline > Instant::now());
            let observed_counts = pass_context.switch_to(|_| {
                let indexes = BackgroundWorker::transaction(|| {
                    if lookup_extension_version(c"pg_search").as_deref()
                        != Some(LIBRARY_SCHEMA_VERSION)
                    {
                        return None;
                    }
                    // Planner hooks can hide shard indexes or race with concurrent drops.
                    let indexes = paradedb_index_oids();
                    let mut current_counts = HashMap::default();
                    let mut maintenance = Vec::new();
                    let flushes = free_leaf_partition_indexes(&indexes)
                        .filter_map(|index| {
                            if !(*index.rd_rel).relam.is_paradedb_am() || !index.is_valid() {
                                return None;
                            }
                            let mut idle_mutable_segments = HashMap::default();
                            let mut visible_segment_count = 0;
                            let target = Target::from(&index);
                            if interval == 0 && !target.enabled() {
                                return None;
                            }
                            let mut needs_migration = false;
                            MetaPage::open(&index).segment_metas().for_each(|_, entry| {
                                if target.enabled() && !needs_migration {
                                    needs_migration = target.migration_size(&entry).is_some();
                                }
                                if entry.visible() {
                                    visible_segment_count += 1;
                                }
                                if interval != 0
                                    && entry.is_mutable()
                                    && entry.xmax() == pg_sys::InvalidTransactionId
                                {
                                    let key = (index.oid(), entry.segment_id());
                                    let count = entry.num_docs();
                                    current_counts.insert(key, count);
                                    if previous_counts.get(&key) == Some(&count) {
                                        idle_mutable_segments.insert(entry.segment_id(), count);
                                    }
                                }
                            });
                            let needs_merge = interval != 0
                                && visible_segment_count
                                    > SWEEP_MERGE_MULTIPLIER * index.target_segment_count()
                                && !index.options().background_layer_sizes().is_empty()
                                && !merge_retry_after.contains_key(&index.oid());
                            if needs_migration || (needs_merge && idle_mutable_segments.is_empty())
                            {
                                maintenance.push((index.oid(), HashMap::default()));
                            }
                            (!idle_mutable_segments.is_empty())
                                .then_some((index.oid(), idle_mutable_segments))
                        })
                        .collect::<Vec<_>>();
                    // A deferred flush and a failed migration must not block each other.
                    Some((flushes.into_iter().chain(maintenance), current_counts))
                });
                let (indexes, current_counts) = indexes?;
                pg_sys::pgstat_report_appname(c"pg_search mutable sweep".as_ptr());
                for (index, idle_mutable_segments) in indexes {
                    reload();
                    if INTERVAL_MS.get() == 0 && !remote::configured() {
                        break;
                    }
                    let mut no_candidates = false;
                    BackgroundWorker::transaction(AssertUnwindSafe(|| {
                        let Some(index) = free_leaf_partition_indexes(&[index]).next() else {
                            return;
                        };
                        if (*index.rd_rel).relam.is_paradedb_am() && index.is_valid() {
                            if VacuumSignal::new(index.oid()).wants_cancel() {
                                return;
                            }
                            PgTryBuilder::new(AssertUnwindSafe(|| {
                                let target = Target::from(&index);
                                if idle_mutable_segments.is_empty() && target.enabled() {
                                    match migrate_largest(&index, &target) {
                                        Ok(true) => return,
                                        Ok(false) => (),
                                        Err(error) => {
                                            pgrx::warning!("S3 migration failed: {error:#}");
                                            return;
                                        }
                                    }
                                }
                                if INTERVAL_MS.get() == 0 {
                                    return;
                                }
                                if idle_mutable_segments.is_empty() {
                                    no_candidates = do_merge(&index, MergeStyle::Background)
                                        .expect("should be able to schedule a background merge");
                                    return;
                                }
                                let Some(_slot) =
                                    MergeSlot::new(index.oid(), MergeSlotVariant::Small).lock()
                                else {
                                    return;
                                };
                                let metadata = MetaPage::open(&index);
                                let Some((merge_pins, merge_lock)) =
                                    metadata.try_pin_and_lock_merge()
                                else {
                                    return;
                                };
                                let frozen = metadata.freeze_mutable_segments_matching(|entry| {
                                    idle_mutable_segments.get(&entry.segment_id())
                                        == Some(&entry.num_docs())
                                });
                                if frozen.is_empty() {
                                    return;
                                }
                                set_ps_display_suffix(MERGING.as_ptr());
                                pg_sys::pgstat_report_activity(
                                    pg_sys::BackendState::STATE_RUNNING,
                                    MERGING.as_ptr(),
                                );
                                let merger =
                                    SearchIndexMerger::open(&index, MvccSatisfies::Mergeable)
                                        .expect("should be able to open mutable sweeper merger");
                                let mut policy = LayeredMergePolicy::new(Vec::new());
                                policy.set_mergeable_segment_entries(
                                    &metadata,
                                    &merge_lock,
                                    &merger,
                                );
                                policy.retain(
                                    frozen.iter().map(|entry| entry.segment_id()).collect(),
                                );
                                let (merge_lock, candidates, _, skipped) = policy
                                    .simulate_supported(&merger, &metadata, merge_lock)
                                    .expect("should be able to validate mutable sweep candidates");
                                warn_unsupported_vector_merge(&index, skipped);
                                let xid = pg_sys::GetCurrentFullTransactionId();
                                merge_index(
                                    &index,
                                    merger,
                                    &candidates,
                                    merge_lock,
                                    merge_pins,
                                    MergeMode::Background,
                                    xid,
                                    xid,
                                );
                            }))
                            .catch_others(|caught| {
                                dst::observe!(|| {
                                    if let Some(details) = merge_crash_details(&caught) {
                                        dst::assert_unreachable!(
                                            "pg_search mutable sweep crashed",
                                            &details
                                        );
                                    }
                                });
                                caught.rethrow()
                            })
                            .execute();
                        }
                    }));
                    if no_candidates {
                        merge_retry_after.insert(index, Instant::now() + BACKGROUND_MERGE_COOLDOWN);
                    }
                }
                Some(current_counts)
            });
            pg_sys::UnlockSharedObjectForSession(
                pg_sys::DatabaseRelationId,
                pg_sys::MyDatabaseId,
                0,
                pg_sys::RowExclusiveLock as _,
            );
            pass_context.reset();
            let Some(current_counts) = observed_counts else {
                return;
            };
            previous_counts = current_counts;
            pg_sys::pgstat_report_activity(pg_sys::BackendState::STATE_IDLE, std::ptr::null());
            let delay = if interval == 0 {
                DEFAULT_INTERVAL_MS
            } else {
                interval
            };
            next_sweep = Instant::now() + Duration::from_millis(delay as u64);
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
