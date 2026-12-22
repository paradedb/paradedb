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

use postgres::{Client, Error, NoTls, Row, types::FromSqlOwned};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, Once};
use std::thread::{JoinHandle, sleep, spawn};
use std::time::{Duration, Instant};

/// Keep other schedules' write transactions out of VACUUM's snapshot horizon.
static SCHEDULE: Mutex<()> = Mutex::new(());

const SWEEP_INTERVAL_MS: i32 = 1000;
const SWEEP_MERGE_THRESHOLD: i32 = 2;
const SWEEP_PRESSURE_SEGMENT_COUNT: i32 = SWEEP_MERGE_THRESHOLD + 1;
const IMMUTABLE_SEGMENT_ROWS: i32 = 250;
const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

// PostgreSQL 19 renamed the `BufferPin` wait event and split `BufferContent` by lock mode.
#[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18"))]
const CLEANUP_LOCK_WAIT: &str = "BufferPin";
#[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
const CLEANUP_LOCK_WAIT: &str = "BufferCleanup";
#[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18"))]
const EXCLUSIVE_LOCK_WAIT: &str = "BufferContent";
#[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
const EXCLUSIVE_LOCK_WAIT: &str = "BufferExclusive";

fn connect() -> Client {
    let mut client = if let Ok(url) = std::env::var("PG_SEARCH_TEST_DATABASE_URL") {
        Client::connect(&url, NoTls).unwrap()
    } else {
        static INITIALIZE: Once = Once::new();
        INITIALIZE.call_once(|| {
            pgrx_tests::run_test(
                "bootstrap_test_server",
                None,
                vec![
                    "shared_preload_libraries='pg_search'",
                    "autovacuum_naptime='1s'",
                ],
            )
            .unwrap();
        });
        pgrx_tests::client().unwrap().0
    };
    client.batch_execute("SET statement_timeout='15s'").unwrap();
    client
}

fn wait_until(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        sleep(Duration::from_millis(10));
    }
}

struct Actor {
    pid: i32,
    ready: i64,
    gate: i64,
    handle: JoinHandle<(Client, Result<Vec<Row>, Error>)>,
}

impl Actor {
    fn finish(self) -> (Client, Result<Vec<Row>, Error>) {
        self.handle.join().unwrap()
    }
}

struct Fixture {
    controller: Client,
    mutable: bool,
    table: &'static str,
    index: String,
    sweep_interval: i32,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.controller
                .batch_execute(&format!(
                    "SELECT pg_advisory_unlock_all(); DROP TABLE {}",
                    self.table
                ))
                .unwrap();
        }
        let interval = self.sweep_interval;
        let restored = self
            .controller
            .batch_execute(&format!(
                "ALTER SYSTEM SET paradedb.mutable_sweep_interval = {interval}"
            ))
            .and_then(|_| self.controller.simple_query("SELECT pg_reload_conf()"));
        if !std::thread::panicking() {
            restored.unwrap();
        }
    }
}

impl Fixture {
    fn new(table: &'static str, mutable: bool) -> Self {
        let mut controller = connect();
        let sweep_interval: i32 = controller
            .query_one(
                "SELECT setting::int FROM pg_settings WHERE name='paradedb.mutable_sweep_interval'",
                &[],
            )
            .unwrap()
            .get(0);
        if sweep_interval != 0 {
            controller
                .batch_execute("ALTER SYSTEM SET paradedb.mutable_sweep_interval = 0")
                .unwrap();
            controller.simple_query("SELECT pg_reload_conf()").unwrap();
            wait_until("sweep configuration reload", || {
                controller
                    .query_one(
                        "SELECT setting::int FROM pg_settings WHERE name='paradedb.mutable_sweep_interval'",
                        &[],
                    )
                    .unwrap()
                    .get::<_, i32>(0)
                    == 0
            });
        }
        wait_until("existing sweeps exiting", || {
            controller.query_one(
                "SELECT NOT EXISTS(SELECT FROM pg_stat_activity WHERE backend_type='pg_search mutable sweep')",
                &[],
            ).unwrap().get(0)
        });
        controller
            .batch_execute("CREATE EXTENSION IF NOT EXISTS pg_search")
            .unwrap();
        let index = format!("{table}_idx");
        let options = if mutable {
            "mutable_segment_rows=200, target_segment_count=1, background_layer_sizes='0'"
        } else {
            "mutable_segment_rows=0, target_segment_count=1, layer_sizes='0', background_layer_sizes='0'"
        };
        controller
            .batch_execute(&format!(
                "DROP TABLE IF EXISTS {table}; CREATE TABLE {table}(id bigint, body text) WITH (autovacuum_enabled=false);
             CREATE INDEX {index} ON {table} USING paradedb(id,body) WITH ({options})"
            ))
            .unwrap();
        Self {
            controller,
            mutable,
            table,
            index,
            sweep_interval,
        }
    }

    fn segments(&mut self) {
        let rows = if self.mutable { 100 } else { 250 };
        self.segments_with_rows(rows);
    }

    fn segments_with_rows(&mut self, rows: i32) {
        let batches = if self.mutable { 6 } else { 4 };
        self.segments_with_batches(rows, batches);
    }

    fn segments_with_batches(&mut self, rows: i32, batches: i32) {
        self.insert_segments(rows, batches);
        self.delete_and_wait("id % 2 = 0");
    }

    fn delete_where(&mut self, predicate: &str) -> String {
        let mut tx = self.controller.transaction().unwrap();
        let sql = format!("DELETE FROM {} WHERE {predicate}", self.table);
        assert!(tx.execute(&sql, &[]).unwrap() > 0);
        let xid = tx
            .query_one("SELECT pg_current_xact_id()::xid::text", &[])
            .unwrap()
            .get(0);
        tx.commit().unwrap();
        xid
    }

    fn horizon_clear(&mut self, deletion_xid: &str) -> bool {
        // Include our own xmin. An open XID in another database can hold back a new cursor's xmin.
        self.controller
            .query_one(
                "SELECT NOT EXISTS (
                    SELECT FROM pg_stat_activity
                    WHERE datname = current_database()
                      AND (age(backend_xid) >= age($1::text::xid)
                        OR age(backend_xmin) >= age($1::text::xid))
                )",
                &[&deletion_xid],
            )
            .unwrap()
            .get(0)
    }

    fn delete_and_wait(&mut self, predicate: &str) {
        let xid = self.delete_where(predicate);
        // VACUUM skips the index while a snapshot older than the DELETE exists, and the pauses
        // are in `ambulkdelete`. Autovacuum holds such a snapshot while it analyzes a catalog.
        wait_until("the removal horizon to pass the DELETE", || {
            self.horizon_clear(&xid)
        });
    }

    fn insert_segments(&mut self, rows: i32, batches: i32) {
        let body = if self.mutable {
            "'alpha beta'"
        } else {
            "'alpha beta ' || md5(id::text)"
        };
        for batch in 0..batches {
            self.controller
                .batch_execute(&format!(
                    "INSERT INTO {} SELECT id, {body} FROM generate_series({}, {}) id",
                    self.table,
                    batch * rows + 1,
                    (batch + 1) * rows
                ))
                .unwrap();
        }
    }

    fn start_sweep(&mut self) {
        self.controller
            .batch_execute(&format!(
                "ALTER SYSTEM SET paradedb.mutable_sweep_interval = {SWEEP_INTERVAL_MS}"
            ))
            .unwrap();
        self.controller
            .simple_query("SELECT pg_reload_conf()")
            .unwrap();
    }

    fn value<T: FromSqlOwned>(&mut self, query: &str) -> T {
        self.controller.query_one(query, &[]).unwrap().get(0)
    }

    fn actor(&mut self, phase: &str, query: String) -> Actor {
        self.actor_with_timeout(phase, query, "15s")
    }

    fn actor_with_timeout(&mut self, phase: &str, query: String, timeout: &str) -> Actor {
        let (ready, gate) = self.pause_keys();
        let mut client = connect();
        client
            .batch_execute(&format!(
                "SET pg_search.test_{phase}_ready='{ready}';
             SET pg_search.test_{phase}_gate='{gate}'; SET statement_timeout='{timeout}'"
            ))
            .unwrap();
        let pid = client
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        let handle = spawn(move || {
            let result = client.query(&query, &[]);
            (client, result)
        });
        Actor {
            pid,
            ready,
            gate,
            handle,
        }
    }

    fn pause_keys(&mut self) -> (i64, i64) {
        // Small keys cannot collide with pg_search's own advisory keys, which set the upper
        // 32 bits (see VACUUM_SIGNAL_KEY_BASE and MERGE_SLOT_KEY_BASE).
        static NEXT_KEY: AtomicI64 = AtomicI64::new(884000);
        let ready = NEXT_KEY.fetch_add(2, Ordering::Relaxed);
        let gate = ready + 1;
        self.controller
            .query_one("SELECT pg_advisory_lock($1)", &[&gate])
            .unwrap();
        (ready, gate)
    }

    fn stage(&mut self, actor: &Actor) {
        wait_until(
            &format!("backend {} reaching ready key {}", actor.pid, actor.ready),
            || {
                self.controller
                    .query_one(
                        "SELECT EXISTS(SELECT FROM pg_locks WHERE pid=$1 AND locktype='advisory'
             AND objid::bigint=$2 AND granted)",
                        &[&actor.pid, &actor.ready],
                    )
                    .unwrap()
                    .get(0)
            },
        );
    }

    fn waiting(&mut self, actor: &Actor, event: &str) {
        wait_until(&format!("backend {} waiting on {event}", actor.pid), || {
            self.controller
                .query_opt(
                    "SELECT coalesce(wait_event,'') FROM pg_stat_activity WHERE pid=$1",
                    &[&actor.pid],
                )
                .unwrap()
                .is_some_and(|row| row.get::<_, String>(0) == event)
        });
    }

    fn release(&mut self, actor: &Actor) {
        self.controller
            .query_one("SELECT pg_advisory_unlock($1)", &[&actor.gate])
            .unwrap();
    }

    fn cancel(&mut self, actor: &Actor, terminate: bool) {
        self.cancel_pid(actor.pid, terminate);
    }

    fn cancel_pid(&mut self, pid: i32, terminate: bool) {
        let function = if terminate {
            "pg_terminate_backend"
        } else {
            "pg_cancel_backend"
        };
        assert!(
            self.controller
                .query_one(&format!("SELECT {function}($1)"), &[&pid])
                .unwrap()
                .get::<_, bool>(0)
        );
    }

    fn cursor(&self) -> (Client, i32) {
        let mut client = connect();
        client
            .batch_execute(&format!(
                "SET statement_timeout='3s'; SET max_parallel_workers_per_gather=0;
             BEGIN; DECLARE c CURSOR FOR SELECT id FROM {} WHERE body @@@ 'alpha'",
                self.table
            ))
            .unwrap();
        assert_eq!(client.query("FETCH 1 FROM c", &[]).unwrap().len(), 1);
        let page = client
            .query_one(
                &format!(
                    "SELECT page FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='page'
             AND relation='{}'::regclass AND mode='ShareLock' AND granted",
                    self.index
                ),
                &[],
            )
            .unwrap()
            .get(0);
        (client, page)
    }

    fn pending_page(&mut self, pid: i32) -> i32 {
        let sql = format!(
            "SELECT page FROM pg_locks WHERE pid=$1 AND locktype='page'
             AND relation='{}'::regclass AND mode='ExclusiveLock' AND NOT granted",
            self.index
        );
        let mut page = None;
        wait_until(
            &format!("backend {pid} waiting for cleanup admission"),
            || {
                page = self
                    .controller
                    .query_opt(&sql, &[&pid])
                    .unwrap()
                    .map(|row| row.get(0));
                page.is_some()
            },
        );
        page.unwrap()
    }

    fn assert_empty_retry_drains(&mut self, mut old: Client, page: i32) {
        let retry = self.actor("vacuum", format!("VACUUM {}", self.table));
        self.stage(&retry);
        let (mut during, same_page) = self.cursor();
        assert_eq!(same_page, page);
        self.release(&retry);
        assert_eq!(self.pending_page(retry.pid), page);
        let (mut fresh, new_page) = self.cursor();
        assert_ne!(new_page, page);
        old.batch_execute("COMMIT").unwrap();
        assert_eq!(self.pending_page(retry.pid), page);
        during.batch_execute("COMMIT").unwrap();
        retry.finish().1.unwrap();
        assert_eq!(fresh.query("FETCH 1 FROM c", &[]).unwrap().len(), 1);
        fresh.batch_execute("COMMIT").unwrap();
    }

    fn cleanup_round(&mut self, expected: i64, cancellations: usize) -> (i32, i32) {
        let live_docs = format!("SELECT paradedb.test_live_docs('{}')", self.index);
        let before = self.value::<i64>(&live_docs);
        let (mut old, old_page) = self.cursor();
        let mut vacuum = self.actor("vacuum_published", format!("VACUUM {}", self.table));
        self.stage(&vacuum);
        // VACUUM can leave deleted tuples on a heap page pinned by the cursor.
        let after = self.value::<i64>(&live_docs);
        assert!(expected <= after && after < before);
        let (mut fresh, fresh_page) = self.cursor();
        assert_ne!(fresh_page, old_page);
        self.release(&vacuum);
        assert_eq!(self.pending_page(vacuum.pid), old_page);
        self.assert_rows(expected);
        for _ in 0..cancellations {
            self.cancel(&vacuum, false);
            assert_vacuum_error(vacuum);
            vacuum = self.actor("vacuum", format!("VACUUM {}", self.table));
            assert_eq!(self.pending_page(vacuum.pid), old_page);
            self.release(&vacuum);
        }
        old.batch_execute("COMMIT").unwrap();
        if cancellations > 0 {
            // The fresh cursor predates the retry's switch.
            assert_eq!(self.pending_page(vacuum.pid), fresh_page);
            let (latest, page) = self.cursor();
            assert_eq!(page, old_page);
            fresh.batch_execute("COMMIT").unwrap();
            fresh = latest;
        }
        vacuum.finish().1.unwrap();
        assert_eq!(fresh.query("FETCH 1 FROM c", &[]).unwrap().len(), 1);
        fresh.batch_execute("COMMIT").unwrap();
        (old_page, fresh_page)
    }

    fn assert_rows(&mut self, expected: i64) {
        // The reference query can use this index even without a search predicate.
        let mut tx = self.controller.transaction().unwrap();
        tx.batch_execute(
            "SET LOCAL enable_indexscan = off;
             SET LOCAL enable_indexonlyscan = off;
             SET LOCAL enable_bitmapscan = off;
             SET LOCAL paradedb.enable_custom_scan = off",
        )
        .unwrap();
        let reference = format!("SELECT ARRAY(SELECT id FROM {} ORDER BY id)", self.table);
        let plan = tx
            .query(&format!("EXPLAIN (COSTS OFF) {reference}"), &[])
            .unwrap();
        assert!(
            plan.iter()
                .any(|row| row.get::<_, &str>(0).contains("Seq Scan on ")),
            "expected a heap scan for {reference}"
        );
        let heap_ids: Vec<i64> = tx.query_one(&reference, &[]).unwrap().get(0);
        tx.commit().unwrap();
        assert_eq!(heap_ids.len() as i64, expected);
        let search_ids: Vec<i64> = self.value(&format!(
            "SELECT ARRAY(SELECT id FROM {} WHERE body @@@ 'alpha' ORDER BY id)",
            self.table
        ));
        assert_eq!(search_ids, heap_ids);
        assert_eq!(
            self.value::<i64>(&format!(
                "SELECT count(*) FROM {} WHERE body @@@ 'alpha'",
                self.table
            )),
            expected
        );
    }
}

fn assert_error(result: Result<Vec<Row>, Error>, code: &str) {
    let error = result.unwrap_err();
    assert_eq!(error.as_db_error().unwrap().code().code(), code, "{error}");
}

fn assert_vacuum_error(actor: Actor) {
    let (mut client, result) = actor.finish();
    assert_error(result, "57014");
    assert_eq!(
        client
            .query_one(
                "SELECT count(*) FROM pg_locks WHERE pid=pg_backend_pid() AND locktype='advisory'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        0
    );
}

#[test]
fn merger_error_and_termination_release_vacuum_barriers() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    for terminate in [false, true] {
        let table = if terminate {
            "merge_cleanup_terminated_holder"
        } else {
            "merge_cleanup_failed_holder"
        };
        let mut fixture = Fixture::new(table, false);
        fixture.segments();
        let holder = fixture.actor(
            "merge",
            format!(
                "SELECT paradedb.test_hold_merger('{}',{})",
                fixture.index, !terminate
            ),
        );
        fixture.stage(&holder);
        let vacuum = fixture.actor("vacuum", format!("VACUUM {table}"));
        fixture.waiting(&vacuum, CLEANUP_LOCK_WAIT);
        if terminate {
            fixture.cancel(&holder, true);
        } else {
            fixture.release(&holder);
        }
        assert_error(holder.finish().1, if terminate { "57P01" } else { "XX000" });
        fixture.stage(&vacuum);
        fixture.release(&vacuum);
        vacuum.finish().1.unwrap();
        fixture.assert_rows(500);
    }
}

#[test]
fn merger_admission_and_vacuum_waits_remain_interruptible() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("merge_cleanup_admission", false);
    fixture.segments();
    let holder = fixture.actor(
        "merge",
        format!(
            "SELECT paradedb.test_hold_merger('{}',false)",
            fixture.index
        ),
    );
    fixture.stage(&holder);
    let vacuum = fixture.actor("vacuum", format!("VACUUM {}", fixture.table));
    fixture.waiting(&vacuum, CLEANUP_LOCK_WAIT);
    let newcomer = fixture.actor(
        "merge",
        format!(
            "SELECT paradedb.test_hold_merger('{}',false)",
            fixture.index
        ),
    );
    fixture.stage(&newcomer);
    fixture.cancel(&newcomer, false);
    assert_error(newcomer.finish().1, "57014");
    fixture.cancel(&vacuum, false);
    assert_vacuum_error(vacuum);
    let timed = fixture.actor_with_timeout("vacuum", format!("VACUUM {}", fixture.table), "500ms");
    fixture.waiting(&timed, CLEANUP_LOCK_WAIT);
    assert_vacuum_error(timed);
    fixture.release(&holder);
    assert_eq!(holder.finish().1.unwrap()[0].get::<_, i32>(0), 0);
    let retry = fixture.actor("vacuum", format!("VACUUM {}", fixture.table));
    fixture.stage(&retry);
    fixture.release(&retry);
    retry.finish().1.unwrap();
    fixture.assert_rows(500);
}

#[test]
fn cancelling_an_old_merger_unblocks_vacuum_with_a_fresh_merger_still_running() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("cleanup_merger_cancel", false);
    fixture.segments();
    let vacuum = fixture.actor("vacuum", format!("VACUUM {}", fixture.table));
    fixture.stage(&vacuum);
    let hold = format!(
        "SELECT paradedb.test_hold_merger('{}',false)",
        fixture.index
    );
    let old = fixture.actor("merge", hold.clone());
    fixture.stage(&old);
    fixture.release(&vacuum);
    let retired = fixture.pending_page(vacuum.pid);

    let fresh = fixture.actor("merge", hold);
    fixture.stage(&fresh);
    let active: i32 = fixture.value(&format!(
        "SELECT page FROM pg_locks WHERE pid={} AND locktype='page'
         AND relation='{}'::regclass AND mode='ShareLock' AND granted",
        fresh.pid, fixture.index
    ));
    assert_ne!(active, retired);
    fixture.cancel(&old, false);
    assert_error(old.finish().1, "57014");
    vacuum.finish().1.unwrap();
    fixture.release(&fresh);
    assert_eq!(fresh.finish().1.unwrap()[0].get::<_, i32>(0), 0);
    fixture.assert_rows(500);
}

#[test]
fn cancelled_vacuum_does_not_make_retired_segments_mergeable() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    for mutable in [false, true] {
        let mut fixture = Fixture::new("merge_cancelled_vacuum", mutable);
        let live_docs = if mutable { 300 } else { 500 };
        fixture.segments();
        let vacuum = fixture.actor("vacuum", format!("VACUUM {}", fixture.table));
        fixture.stage(&vacuum);
        let merger = fixture.actor(
            "selection",
            format!("SELECT paradedb.test_merge_index('{}')", fixture.index),
        );
        // The merger has cached the original segments but has not selected inputs.
        fixture.stage(&merger);
        fixture.release(&vacuum);
        wait_until("segment metadata publication", || {
            fixture.value::<i64>(&format!(
                "SELECT paradedb.test_live_docs('{}')",
                fixture.index
            )) == live_docs
        });
        let retired = fixture.pending_page(vacuum.pid);
        let (mut fresh, fresh_page) = fixture.cursor();
        fixture.assert_rows(live_docs);
        assert_ne!(retired, fresh_page);
        fixture.cancel(&vacuum, false);
        assert_vacuum_error(vacuum);
        assert!(!fixture.value::<bool>(&format!(
            "SELECT paradedb.test_vacuum_active('{}')",
            fixture.index
        )));

        let retry = fixture.actor("vacuum", format!("VACUUM {}", fixture.table));
        assert_eq!(fixture.pending_page(retry.pid), retired);
        let (mut during, page) = fixture.cursor();
        assert_eq!(page, fresh_page);
        fixture.release(&merger);
        assert_eq!(merger.finish().1.unwrap()[0].get::<_, i64>(0), 0);
        fixture.stage(&retry);
        fixture.release(&retry);
        assert_eq!(fixture.pending_page(retry.pid), fresh_page);
        let (mut latest, page) = fixture.cursor();
        assert_eq!(page, retired);
        fresh.batch_execute("COMMIT").unwrap();
        assert_eq!(fixture.pending_page(retry.pid), fresh_page);
        during.batch_execute("COMMIT").unwrap();
        retry.finish().1.unwrap();
        assert_eq!(latest.query("FETCH 1 FROM c", &[]).unwrap().len(), 1);
        latest.batch_execute("COMMIT").unwrap();
        fixture.assert_rows(live_docs);
    }
}

#[test]
fn concurrent_drop_preserves_admission_until_readers_leave() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("cleanup_drop", false);
    fixture.segments();
    fixture
        .controller
        .batch_execute("VACUUM cleanup_drop")
        .unwrap();
    let oid: u32 = fixture.value("SELECT 'cleanup_drop_idx'::regclass::oid");
    // DROP INDEX CONCURRENTLY commits the invalidation before waiting for the cursor.
    let (mut reader, page) = fixture.cursor();
    let pid: i32 = reader
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);
    let drop_index = "DROP INDEX CONCURRENTLY cleanup_drop_idx";
    fixture
        .controller
        .batch_execute("SET lock_timeout = '250ms'")
        .unwrap();
    assert_error(fixture.controller.query(drop_index, &[]), "55P03");
    fixture
        .controller
        .batch_execute("RESET lock_timeout")
        .unwrap();
    assert!(!fixture.value::<bool>(
        "SELECT indisvalid FROM pg_index WHERE indexrelid='cleanup_drop_idx'::regclass"
    ));
    assert!(fixture.value::<bool>(&format!(
        "SELECT EXISTS (SELECT FROM pg_locks WHERE pid={pid} AND relation={oid}
         AND locktype='page' AND page={page} AND mode='ShareLock' AND granted)"
    )));
    reader.batch_execute("COMMIT").unwrap();

    fixture.controller.batch_execute(drop_index).unwrap();
    assert!(fixture.value::<bool>("SELECT to_regclass('cleanup_drop_idx') IS NULL"));
}

#[test]
fn cleanup_horizon_waits_for_old_xmin_and_allows_newer_transactions() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("cleanup_horizon", false);
    fixture.insert_segments(2, 1);
    let mut reader = connect();
    let begin = "BEGIN ISOLATION LEVEL REPEATABLE READ";
    let count = "SELECT count(*) FROM cleanup_horizon";
    reader.batch_execute(begin).unwrap();
    assert_eq!(reader.query_one(count, &[]).unwrap().get::<_, i64>(0), 2);
    let xid = fixture.delete_where("id = 1");
    assert!(!fixture.horizon_clear(&xid));
    reader.batch_execute("COMMIT").unwrap();

    wait_until("the old snapshot to clear", || fixture.horizon_clear(&xid));
    reader.batch_execute(begin).unwrap();
    reader.simple_query("SELECT pg_current_xact_id()").unwrap();
    assert_eq!(reader.query_one(count, &[]).unwrap().get::<_, i64>(0), 1);
    assert!(fixture.horizon_clear(&xid));
    reader.batch_execute("COMMIT").unwrap();
}

#[test]
fn failed_drop_preserves_the_old_cursor_barrier() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("cleanup_failed_drop", false);
    fixture.segments();
    fixture
        .controller
        .batch_execute("VACUUM cleanup_failed_drop")
        .unwrap();
    fixture.delete_and_wait("id % 4 = 1");

    let (mut old, page) = fixture.cursor();
    assert_eq!(
        page, 0,
        "the first cleanup must have switched to the secondary lock"
    );
    old.batch_execute("SAVEPOINT s").unwrap();
    assert_error(
        old.query("DROP INDEX cleanup_failed_drop_idx", &[]),
        "55006",
    );
    old.batch_execute("ROLLBACK TO s").unwrap();

    let vacuum = fixture.actor("vacuum_published", "VACUUM cleanup_failed_drop".into());
    fixture.stage(&vacuum);
    fixture.release(&vacuum);
    assert_eq!(fixture.pending_page(vacuum.pid), page);
    let (mut fresh, new_page) = fixture.cursor();
    assert_ne!(new_page, page);
    old.batch_execute("COMMIT").unwrap();
    vacuum.finish().1.unwrap();
    assert_eq!(fresh.query("FETCH 1 FROM c", &[]).unwrap().len(), 1);
    fresh.batch_execute("COMMIT").unwrap();
    fixture.assert_rows(250);
}

#[test]
fn cancellation_between_last_write_and_switch_still_requires_a_drain() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("cleanup_gap", false);
    fixture.insert_segments(100, 6);
    fixture.delete_and_wait("id = 597");
    let (old, page) = fixture.cursor();
    let vacuum = fixture.actor("vacuum_after_delete", "VACUUM cleanup_gap".into());
    fixture.stage(&vacuum);
    assert_eq!(
        fixture.value::<i64>("SELECT paradedb.test_live_docs('cleanup_gap_idx')"),
        599
    );
    assert_eq!(
        fixture.cursor().1,
        page,
        "admission switched before cleanup finished"
    );
    fixture.cancel(&vacuum, false);
    assert_vacuum_error(vacuum);
    fixture.assert_empty_retry_drains(old, page);
    fixture.assert_rows(599);
}

fn cancel_after_first_deletion() -> (Fixture, Client, i32) {
    let mut fixture = Fixture::new("cleanup_partial", false);
    fixture.insert_segments(100, 6);
    fixture
        .controller
        .batch_execute("SET paradedb.global_mutable_segment_rows=1000")
        .unwrap();
    for first in (601..3101).step_by(500) {
        fixture
            .controller
            .batch_execute(&format!(
                "INSERT INTO cleanup_partial SELECT i, 'alpha beta ' || md5(i::text)
             FROM generate_series({first}, {}) i",
                first + 499
            ))
            .unwrap();
    }
    fixture
        .controller
        .batch_execute("RESET paradedb.global_mutable_segment_rows")
        .unwrap();
    fixture.delete_and_wait("id = 597");
    let (old, page) = fixture.cursor();
    let vacuum = fixture.actor("vacuum_after_delete", "VACUUM cleanup_partial".into());
    fixture.stage(&vacuum);
    fixture.cancel(&vacuum, false);
    assert_vacuum_error(vacuum);
    let counts = "SELECT ARRAY[count(*) FILTER (WHERE mutable), sum(num_deleted)::bigint]
                  FROM pdb.index_info('cleanup_partial_idx') WHERE visible";
    assert_eq!(fixture.value::<Vec<i64>>(counts), [3, 1]);

    // Trigger a foreground merge so the retry has no mutable batches to flush.
    fixture
        .controller
        .batch_execute("INSERT INTO cleanup_partial VALUES (3601, 'alpha new')")
        .unwrap();
    assert_eq!(fixture.value::<Vec<i64>>(counts), [0, 1]);
    (fixture, old, page)
}

#[test]
fn cancelled_partial_publication_still_drains_after_a_foreground_merge() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let (mut fixture, old, page) = cancel_after_first_deletion();
    fixture.assert_empty_retry_drains(old, page);
    fixture.assert_rows(3100);
}

#[test]
fn retry_with_new_deletions_drains_a_reader_admitted_after_cancellation() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let (mut fixture, mut old, page) = cancel_after_first_deletion();
    old.batch_execute("COMMIT").unwrap();
    fixture.delete_and_wait("id = 598");

    // The cursor's index view excludes 597 but can still yield the CTID for 598.
    let (mut during, same_page) = fixture.cursor();
    assert_eq!(same_page, page);
    let retry = fixture.actor("vacuum_published", "VACUUM cleanup_partial".into());
    fixture.stage(&retry);
    assert_eq!(
        fixture.value::<i64>("SELECT paradedb.test_live_docs('cleanup_partial_idx')"),
        3099
    );
    let (mut fresh, new_page) = fixture.cursor();
    assert_ne!(new_page, page);
    fixture.release(&retry);
    assert_eq!(fixture.pending_page(retry.pid), page);
    during.batch_execute("COMMIT").unwrap();
    retry.finish().1.unwrap();
    assert_eq!(fresh.query("FETCH 1 FROM c", &[]).unwrap().len(), 1);
    fresh.batch_execute("COMMIT").unwrap();
    fixture.assert_rows(3099);
}

#[test]
fn cleanup_switches_after_publication_and_reuses_only_drained_pages() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("cleanup_rotation", false);
    fixture.segments();
    let (primary, secondary) = fixture.cleanup_round(500, 0);
    fixture.delete_and_wait("id % 4 = 1");
    assert_eq!(fixture.cleanup_round(250, 2), (secondary, primary));
}

#[test]
fn vacuum_exclusion_handoff_and_reader_barrier_are_preserved() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("merge_cleanup_exclusions", false);
    fixture.segments();
    let vacuum = fixture.actor("vacuum", format!("VACUUM {}", fixture.table));
    fixture.stage(&vacuum);
    let merger = fixture.actor(
        "selection",
        format!("SELECT paradedb.test_merge_index('{}')", fixture.index),
    );
    fixture.stage(&merger);
    fixture.release(&vacuum);
    wait_until("deletion metadata publication", || {
        fixture.value::<i64>(&format!(
            "SELECT paradedb.test_live_docs('{}')",
            fixture.index
        )) == 500
    });
    fixture.waiting(&vacuum, "page");
    assert!(fixture.value::<bool>(&format!(
        "SELECT paradedb.test_vacuum_active('{}')",
        fixture.index
    )));
    fixture.release(&merger);
    assert_eq!(merger.finish().1.unwrap()[0].get::<_, i64>(0), 0);
    vacuum.finish().1.unwrap();
    fixture.assert_rows(500);

    // Positive control: the same selection merges when no VACUUM list is active.
    let mut fixture = Fixture::new("merge_cleanup_no_exclusion", false);
    fixture.segments();
    assert!(
        fixture.value::<i64>(&format!(
            "SELECT paradedb.test_merge_index('{}')",
            fixture.index
        )) > 0
    );
    fixture.assert_rows(500);

    let mut fixture = Fixture::new("merge_cleanup_reader", false);
    fixture.segments();
    let mut reader = connect();
    reader
        .batch_execute(&format!(
            "BEGIN; DECLARE reader CURSOR FOR SELECT id FROM {} WHERE id @@@ paradedb.all()",
            fixture.table
        ))
        .unwrap();
    assert_eq!(reader.query("FETCH 1 FROM reader", &[]).unwrap().len(), 1);
    let vacuum = fixture.actor("vacuum", format!("VACUUM {}", fixture.table));
    fixture.stage(&vacuum);
    fixture.release(&vacuum);
    fixture.waiting(&vacuum, "page");
    assert_eq!(
        fixture.value::<i64>(&format!(
            "SELECT paradedb.test_live_docs('{}')",
            fixture.index
        )),
        500
    );
    reader.batch_execute("COMMIT").unwrap();
    vacuum.finish().1.unwrap();

    let mut fixture = Fixture::new("merge_cleanup_setup", false);
    fixture.segments();
    let vacuum = fixture.actor("vacuum_setup", format!("VACUUM {}", fixture.table));
    fixture.stage(&vacuum);
    let merger = fixture.actor(
        "merge",
        format!(
            "SELECT paradedb.test_hold_merger('{}',false)",
            fixture.index
        ),
    );
    fixture.waiting(&merger, EXCLUSIVE_LOCK_WAIT);
    fixture.release(&vacuum);
    fixture.stage(&merger);
    fixture.waiting(&vacuum, "page");
    assert!(fixture.value::<bool>(&format!(
        "SELECT paradedb.test_vacuum_active('{}')",
        fixture.index
    )));
    fixture.release(&merger);
    merger.finish().1.unwrap();
    vacuum.finish().1.unwrap();
}

#[test]
fn cancelled_foreground_merge_does_not_keep_inputs_reserved() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("merge_cleanup_cancelled_reservation", true);
    fixture
        .controller
        .batch_execute(&format!(
            "ALTER TABLE {} SET (autovacuum_enabled=false)",
            fixture.table
        ))
        .unwrap();
    fixture.segments();

    // The production merge pause runs after add_segment_ids has reserved the inputs.
    let inserter = fixture.actor(
        "merge",
        format!(
            "INSERT INTO {} SELECT id, 'alpha beta' FROM generate_series(601,700) id",
            fixture.table
        ),
    );
    fixture.stage(&inserter);
    let inserter_pid = inserter.pid;
    assert!(
        fixture.value::<i64>(&format!(
            "SELECT count(*) FROM pdb.merge_info('{}') WHERE pid={inserter_pid}",
            fixture.index
        )) > 0
    );

    fixture.cancel(&inserter, false);
    let (mut inserter_client, result) = inserter.finish();
    assert_error(result, "57014");
    assert_eq!(
        inserter_client
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get::<_, i32>(0),
        inserter_pid
    );

    // Keep the cancelled session connected, and run no VACUUM or reservation GC before this
    // assertion: either backend exit or GC could hide a stale MergeEntry.
    assert!(
        fixture.value::<i64>(&format!(
            "SELECT paradedb.test_merge_index('{}')",
            fixture.index
        )) > 0,
        "a cancelled merge must not keep its inputs reserved while its session remains connected"
    );
    fixture.assert_rows(300);
    drop(inserter_client);
}

#[test]
fn foreground_merging_does_not_queue_behind_waiting_vacuum() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    for cancel in [false, true] {
        let table = if cancel {
            "merge_cleanup_foreground_cancel"
        } else {
            "merge_cleanup_foreground"
        };
        let mut fixture = Fixture::new(table, true);
        fixture.segments();
        let inserter = fixture.actor(
            "merge",
            format!("INSERT INTO {table} SELECT id, 'alpha beta' FROM generate_series(601,700) id"),
        );
        fixture.stage(&inserter);
        let vacuum = fixture.actor("vacuum", format!("VACUUM {table}"));
        fixture.waiting(&vacuum, CLEANUP_LOCK_WAIT);
        if cancel {
            fixture.cancel(&inserter, false);
            assert_error(inserter.finish().1, "57014");
        } else {
            let mut writer = connect();
            for batch in 7..12 {
                writer
                    .batch_execute(&format!(
                        "INSERT INTO {table} SELECT id, 'alpha beta' FROM generate_series({},{}) id",
                        batch * 100 + 1,
                        (batch + 1) * 100
                    ))
                    .unwrap();
            }
            let newcomer = fixture.actor(
                "merge",
                format!(
                    "INSERT INTO {table} SELECT id, 'alpha beta' FROM generate_series(1201,1300) id"
                ),
            );
            fixture.stage(&newcomer);
            fixture.release(&newcomer);
            newcomer.finish().1.unwrap();
            fixture.release(&inserter);
            inserter.finish().1.unwrap();
        }
        fixture.stage(&vacuum);
        fixture.release(&vacuum);
        vacuum.finish().1.unwrap();
        fixture.assert_rows(if cancel { 300 } else { 1000 });
    }
}

#[test]
fn late_reader_does_not_cancel_autovacuum_waiting_for_merger() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("merge_cleanup_autovacuum", false);
    fixture.segments();
    let (ready, gate) = fixture.pause_keys();
    fixture.controller.batch_execute(&format!(
        "DO $$ BEGIN
         EXECUTE format('ALTER DATABASE %I SET pg_search.test_vacuum_ready = %L', current_database(), '{ready}');
         EXECUTE format('ALTER DATABASE %I SET pg_search.test_vacuum_gate = %L', current_database(), '{gate}');
         END $$"
    )).unwrap();
    let previous_workers: Vec<i32> = fixture
        .controller
        .query(
            "SELECT pid FROM pg_stat_activity WHERE backend_type='autovacuum worker'
         AND datname=current_database()",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    wait_until("workers with old database settings exiting", || {
        fixture
            .controller
            .query_one(
                "SELECT NOT EXISTS(SELECT FROM pg_stat_activity WHERE pid=ANY($1))",
                &[&previous_workers],
            )
            .unwrap()
            .get(0)
    });
    fixture
        .controller
        .batch_execute(
            "ALTER TABLE merge_cleanup_autovacuum SET
         (autovacuum_enabled=true, autovacuum_vacuum_threshold=0,
          autovacuum_vacuum_scale_factor=0, autovacuum_vacuum_cost_delay=0);
         SELECT pg_stat_force_next_flush()",
        )
        .unwrap();
    let mut vacuum_pid = 0;
    wait_until("autovacuum reaching the exclusion handoff", || {
        let row = fixture
            .controller
            .query_opt(
                "SELECT a.pid, a.query FROM pg_stat_activity a
             JOIN pg_stat_progress_vacuum v ON v.pid=a.pid
             JOIN pg_locks l ON l.pid=a.pid
             WHERE a.backend_type='autovacuum worker'
             AND v.relid='merge_cleanup_autovacuum'::regclass
             AND v.datid=(SELECT oid FROM pg_database WHERE datname=current_database())
             AND l.locktype='advisory' AND l.objid::bigint=$1 AND l.granted",
                &[&ready],
            )
            .unwrap();
        if let Some(row) = row {
            vacuum_pid = row.get(0);
            assert!(!row.get::<_, String>(1).contains("prevent wraparound"));
            true
        } else {
            false
        }
    });
    fixture
        .controller
        .batch_execute(
            "DO $$ BEGIN
         EXECUTE format('ALTER DATABASE %I RESET pg_search.test_vacuum_ready', current_database());
         EXECUTE format('ALTER DATABASE %I RESET pg_search.test_vacuum_gate', current_database());
         END $$",
        )
        .unwrap();
    for batch in 4..8 {
        fixture
            .controller
            .batch_execute(&format!(
                "INSERT INTO merge_cleanup_autovacuum SELECT id, 'alpha beta ' || md5(id::text)
             FROM generate_series({},{}) id",
                batch * 250 + 1,
                (batch + 1) * 250
            ))
            .unwrap();
    }
    let merger = fixture.actor(
        "merge",
        format!("SELECT paradedb.test_merge_index('{}')", fixture.index),
    );
    fixture.stage(&merger);
    fixture
        .controller
        .query_one("SELECT pg_advisory_unlock($1)", &[&gate])
        .unwrap();
    fixture.pending_page(vacuum_pid);
    let mut reader = connect();
    reader
        .batch_execute(
            "SET deadlock_timeout='100ms'; SET log_lock_waits=on; SET statement_timeout='3s'",
        )
        .unwrap();
    let count: i64 = reader
        .query_one(
            "SELECT count(*) FROM merge_cleanup_autovacuum WHERE id @@@ paradedb.all()",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(count, 1500);
    let survived: bool = fixture
        .controller
        .query_one(
            "SELECT EXISTS(SELECT FROM pg_stat_progress_vacuum WHERE pid=$1
         AND relid='merge_cleanup_autovacuum'::regclass)",
            &[&vacuum_pid],
        )
        .unwrap()
        .get(0);
    fixture.release(&merger);
    assert!(merger.finish().1.unwrap()[0].get::<_, i64>(0) > 0);
    assert!(
        survived,
        "late reader canceled autovacuum while the merger held its pins"
    );
    wait_until("successful automatic vacuum", || {
        fixture.value::<i64>(
        "SELECT autovacuum_count FROM pg_stat_user_tables WHERE relname='merge_cleanup_autovacuum'"
    ) > 0
    });
    fixture.assert_rows(1500);
    assert!(fixture.value::<bool>(&format!(
        "SELECT bool_and(passed) FROM pdb.verify_index('{}',heapallindexed=>true)",
        fixture.index
    )));
}

#[test]
fn periodic_sweep_cancellation_releases_vacuum_barriers() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    for terminate in [false, true] {
        let table = if terminate {
            "mutable_sweep_terminated"
        } else {
            "mutable_sweep_cancelled"
        };
        let mut fixture = Fixture::new(table, true);
        fixture
            .controller
            .batch_execute(&format!(
                "INSERT INTO {table} SELECT id, 'alpha beta' FROM generate_series(1,50) id"
            ))
            .unwrap();
        let (ready, gate) = fixture.pause_keys();
        fixture.controller.batch_execute(&format!(
            "DO $$ BEGIN
             EXECUTE format('ALTER DATABASE %I SET pg_search.test_merge_ready = %L', current_database(), '{ready}');
             EXECUTE format('ALTER DATABASE %I SET pg_search.test_merge_gate = %L', current_database(), '{gate}');
             END $$;"
        )).unwrap();
        fixture
            .controller
            .batch_execute("ALTER SYSTEM SET paradedb.mutable_sweep_interval = 1000")
            .unwrap();
        fixture
            .controller
            .simple_query("SELECT pg_reload_conf()")
            .unwrap();
        let mut pid = 0;
        wait_until("periodic sweep reaching merge publication", || {
            let row = fixture
                .controller
                .query_opt(
                    "SELECT a.pid FROM pg_stat_activity a JOIN pg_locks l ON l.pid=a.pid
                 WHERE a.backend_type='pg_search mutable sweep' AND a.datname=current_database() AND a.query='merging'
                   AND l.locktype='advisory' AND l.objid::bigint=$1 AND l.granted",
                    &[&ready],
                )
                .unwrap();
            if let Some(row) = row {
                pid = row.get(0);
                true
            } else {
                false
            }
        });
        fixture.controller.batch_execute(
            "DO $$ BEGIN
             EXECUTE format('ALTER DATABASE %I RESET pg_search.test_merge_ready', current_database());
             EXECUTE format('ALTER DATABASE %I RESET pg_search.test_merge_gate', current_database());
             END $$"
        ).unwrap();
        fixture.cancel_pid(pid, terminate);
        wait_until("cancelled sweep releasing its backend", || {
            fixture
                .controller
                .query_one(
                    "SELECT NOT EXISTS(SELECT FROM pg_stat_activity WHERE pid=$1)",
                    &[&pid],
                )
                .unwrap()
                .get(0)
        });
        fixture
            .controller
            .query_one("SELECT pg_advisory_unlock($1)", &[&gate])
            .unwrap();
        fixture
            .controller
            .batch_execute(&format!("VACUUM {table}"))
            .unwrap();
        fixture.assert_rows(50);
        // Wake the launcher on one pass only. The other pass waits for its 30-second check.
        if terminate {
            fixture
                .controller
                .simple_query("SELECT pg_reload_conf()")
                .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(45);
        while !fixture.value::<bool>(&format!(
            "SELECT NOT EXISTS(SELECT FROM pdb.index_info('{}') WHERE visible AND mutable)",
            fixture.index
        )) {
            assert!(
                Instant::now() < deadline,
                "cancelled worker was not rediscovered"
            );
            sleep(Duration::from_millis(20));
        }
        assert!(fixture.value::<bool>(&format!(
            "SELECT bool_and(passed) FROM pdb.verify_index('{}', heapallindexed => true)",
            fixture.index
        )));
    }
}

#[test]
fn periodic_sweep_waits_for_unchanged_document_counts() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("sweep_growing", true);
    fixture.controller.batch_execute(
        "INSERT INTO sweep_growing VALUES(1,'alpha beta');
         DROP TABLE IF EXISTS sweep_unchanged;
         CREATE TABLE sweep_unchanged (id bigint,body text);
         CREATE INDEX sweep_unchanged_idx ON sweep_unchanged USING paradedb(id,body) WITH(mutable_segment_rows=10000);
         INSERT INTO sweep_unchanged VALUES(1,'alpha beta')"
    ).unwrap();
    fixture
        .controller
        .batch_execute("ALTER SYSTEM SET paradedb.mutable_sweep_interval = 1000")
        .unwrap();
    fixture
        .controller
        .simple_query("SELECT pg_reload_conf()")
        .unwrap();
    wait_until("first sweep observation", || {
        fixture.value::<bool>("SELECT EXISTS(SELECT FROM pg_stat_activity WHERE backend_type='pg_search mutable sweep' AND datname=current_database() AND state='idle' AND wait_event_type='Extension')")
    });
    let segment: String = fixture.value("SELECT segno FROM pdb.index_info('sweep_growing_idx') WHERE visible AND mutable AND num_docs=1");
    assert!(fixture.value::<bool>(
        "SELECT EXISTS(SELECT FROM pdb.index_info('sweep_unchanged_idx') WHERE visible AND mutable)"
    ));
    fixture
        .controller
        .batch_execute("INSERT INTO sweep_growing VALUES(2,'alpha beta')")
        .unwrap();
    wait_until(
        "unchanged segment flushing on the second observation",
        || {
            fixture.value::<bool>("SELECT NOT EXISTS(SELECT FROM pdb.index_info('sweep_unchanged_idx') WHERE visible AND mutable)")
        },
    );
    assert_eq!(fixture.value::<String>("SELECT segno FROM pdb.index_info('sweep_growing_idx') WHERE visible AND mutable AND num_docs=2"), segment);
    wait_until(
        "growing segment flushing after its count stabilizes",
        || {
            fixture.value::<bool>("SELECT NOT EXISTS(SELECT FROM pdb.index_info('sweep_growing_idx') WHERE visible AND mutable)")
        },
    );
    fixture.assert_rows(2);
    assert!(fixture.value::<bool>(
        "SELECT bool_and(passed) FROM pdb.verify_index('sweep_growing_idx',heapallindexed=>true)"
    ));
    fixture
        .controller
        .batch_execute("DROP TABLE sweep_unchanged")
        .unwrap();
}

#[test]
fn vacuum_cleanup_skips_busy_merge_scheduling() {
    const SCHEDULING_DEADLINE: Duration = Duration::from_secs(2);
    const POLL_INTERVAL: Duration = Duration::from_millis(10);
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    for (table, phase, function) in [
        ("vacuum_busy_selection", "selection", "test_merge_index"),
        (
            "vacuum_busy_admission",
            "merge",
            "test_hold_retired_cleanup",
        ),
    ] {
        let mut fixture = Fixture::new(table, false);
        fixture.insert_segments(IMMUTABLE_SEGMENT_ROWS, SWEEP_PRESSURE_SEGMENT_COUNT);
        fixture
            .controller
            .batch_execute(&format!(
                "ALTER INDEX {} SET (background_layer_sizes='1mb')",
                fixture.index,
            ))
            .unwrap();
        let holder = fixture.actor(
            phase,
            format!("SELECT paradedb.{function}('{}')", fixture.index),
        );
        fixture.stage(&holder);
        let mut vacuum = connect();
        let query = format!("VACUUM {table}");
        let vacuum = spawn(move || vacuum.batch_execute(&query));
        let deadline = Instant::now() + SCHEDULING_DEADLINE;
        while !vacuum.is_finished() && Instant::now() < deadline {
            sleep(POLL_INTERVAL);
        }
        let completed_while_busy = vacuum.is_finished();
        fixture.release(&holder);
        holder.finish().1.unwrap();
        vacuum.join().unwrap().unwrap();
        assert!(completed_while_busy, "VACUUM waited for merge scheduling");
        fixture.assert_rows(i64::from(
            SWEEP_PRESSURE_SEGMENT_COUNT * IMMUTABLE_SEGMENT_ROWS,
        ));
        assert!(fixture.value::<bool>(&format!(
            "SELECT bool_and(passed) FROM pdb.verify_index('{}', heapallindexed=>true)",
            fixture.index,
        )));
    }
}

#[test]
fn periodic_sweep_retries_background_merges_without_new_writes() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut disabled = Fixture::new("sweep_disabled", false);
    disabled.segments_with_batches(IMMUTABLE_SEGMENT_ROWS, SWEEP_PRESSURE_SEGMENT_COUNT);
    let mut at_threshold = Fixture::new("sweep_at_threshold", false);
    at_threshold.segments_with_batches(IMMUTABLE_SEGMENT_ROWS, SWEEP_MERGE_THRESHOLD);
    at_threshold
        .controller
        .batch_execute("ALTER INDEX sweep_at_threshold_idx SET (background_layer_sizes='1mb')")
        .unwrap();
    let mut fixture = Fixture::new("sweep_immutable", false);
    fixture.segments_with_batches(IMMUTABLE_SEGMENT_ROWS, SWEEP_PRESSURE_SEGMENT_COUNT);
    fixture
        .controller
        .batch_execute("ALTER INDEX sweep_immutable_idx SET (background_layer_sizes='1mb')")
        .unwrap();
    assert_eq!(
        fixture.value::<i64>(
            "SELECT count(*) FROM pdb.index_info('sweep_immutable_idx') WHERE visible"
        ),
        i64::from(SWEEP_PRESSURE_SEGMENT_COUNT)
    );
    fixture.start_sweep();
    wait_until(
        "sweep retrying immutable merges without another write",
        || {
            fixture.value::<i64>(
                "SELECT count(*) FROM pdb.index_info('sweep_immutable_idx') WHERE visible",
            ) < i64::from(SWEEP_PRESSURE_SEGMENT_COUNT)
        },
    );
    assert_eq!(
        disabled.value::<i64>(
            "SELECT count(*) FROM pdb.index_info('sweep_disabled_idx') WHERE visible"
        ),
        i64::from(SWEEP_PRESSURE_SEGMENT_COUNT)
    );
    assert_eq!(
        at_threshold.value::<i64>(
            "SELECT count(*) FROM pdb.index_info('sweep_at_threshold_idx') WHERE visible"
        ),
        i64::from(SWEEP_MERGE_THRESHOLD)
    );
    fixture.assert_rows(i64::from(
        SWEEP_PRESSURE_SEGMENT_COUNT * IMMUTABLE_SEGMENT_ROWS / 2,
    ));
    fixture
        .controller
        .batch_execute("VACUUM sweep_immutable")
        .unwrap();
    assert!(fixture.value::<bool>(
        "SELECT bool_and(passed) FROM pdb.verify_index('sweep_immutable_idx',heapallindexed=>true)"
    ));
}

#[test]
fn periodic_sweep_retries_after_a_busy_background_merger() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("sweep_busy_worker", false);
    const INITIAL_SEGMENTS: i32 = SWEEP_MERGE_THRESHOLD;
    const ADDITIONAL_SEGMENTS: i32 = SWEEP_MERGE_THRESHOLD + 1;
    let started_segments = INITIAL_SEGMENTS + 1;
    let total_segments = started_segments + ADDITIONAL_SEGMENTS;
    fixture.segments_with_batches(IMMUTABLE_SEGMENT_ROWS, INITIAL_SEGMENTS);
    let (ready, gate) = fixture.pause_keys();
    fixture.controller.batch_execute(&format!(
        "DO $$ BEGIN
         EXECUTE format('ALTER DATABASE %I SET pg_search.test_merge_ready = %L', current_database(), '{ready}');
         EXECUTE format('ALTER DATABASE %I SET pg_search.test_merge_gate = %L', current_database(), '{gate}');
         END $$"
    )).unwrap();
    fixture.controller.batch_execute(&format!(
        "ALTER INDEX sweep_busy_worker_idx SET (background_layer_sizes='1mb');
         INSERT INTO sweep_busy_worker SELECT id, 'alpha beta ' || md5(id::text) FROM generate_series({}, {}) id",
        INITIAL_SEGMENTS * IMMUTABLE_SEGMENT_ROWS + 1,
        started_segments * IMMUTABLE_SEGMENT_ROWS,
    )).unwrap();
    wait_until("background merger holding its slot", || {
        fixture
            .controller
            .query_one(
                "SELECT EXISTS(SELECT FROM pg_stat_activity a JOIN pg_locks l ON l.pid=a.pid
             WHERE a.backend_type='background merger for public.sweep_busy_worker_idx' AND a.datname=current_database()
               AND l.locktype='advisory' AND l.objid::bigint=$1 AND l.granted)",
                &[&ready],
            )
            .unwrap()
            .get(0)
    });
    fixture
        .controller
        .batch_execute(
            "DO $$ BEGIN
         EXECUTE format('ALTER DATABASE %I RESET pg_search.test_merge_ready', current_database());
         EXECUTE format('ALTER DATABASE %I RESET pg_search.test_merge_gate', current_database());
         END $$",
        )
        .unwrap();
    let mut writers = Vec::new();
    for batch in started_segments..total_segments {
        let mut writer = connect();
        writer.batch_execute(&format!(
            "BEGIN; INSERT INTO sweep_busy_worker SELECT id, 'alpha beta ' || md5(id::text) FROM generate_series({}, {}) id",
            batch * IMMUTABLE_SEGMENT_ROWS + 1, (batch + 1) * IMMUTABLE_SEGMENT_ROWS
        )).unwrap();
        writers.push(writer);
    }
    for writer in &mut writers {
        writer.batch_execute("COMMIT").unwrap();
    }
    fixture.controller.batch_execute(
        "DROP TABLE IF EXISTS sweep_busy_worker_control;
         CREATE TABLE sweep_busy_worker_control (id bigint,body text);
         CREATE INDEX sweep_busy_worker_control_idx ON sweep_busy_worker_control USING paradedb(id,body) WITH(mutable_segment_rows=10000);
         INSERT INTO sweep_busy_worker_control VALUES(1,'alpha beta')"
    ).unwrap();
    fixture.start_sweep();
    wait_until("sweep passing the busy background merger", || {
        fixture.value::<bool>("SELECT NOT EXISTS(SELECT FROM pdb.index_info('sweep_busy_worker_control_idx') WHERE visible AND mutable)")
    });
    assert_eq!(
        fixture.value::<i64>(
            "SELECT count(*) FROM pdb.index_info('sweep_busy_worker_idx') WHERE visible"
        ),
        i64::from(total_segments)
    );
    fixture
        .controller
        .query_one("SELECT pg_advisory_unlock($1)", &[&gate])
        .unwrap();
    wait_until("another background merge after writes have stopped", || {
        fixture.value::<i64>(
            "SELECT count(*) FROM pdb.index_info('sweep_busy_worker_idx') WHERE visible",
        ) < i64::from(ADDITIONAL_SEGMENTS + 1)
    });
    fixture.assert_rows(i64::from(
        (INITIAL_SEGMENTS / 2 + 1 + ADDITIONAL_SEGMENTS) * IMMUTABLE_SEGMENT_ROWS,
    ));
    fixture
        .controller
        .batch_execute("VACUUM sweep_busy_worker")
        .unwrap();
    assert!(fixture.value::<bool>(
        "SELECT bool_and(passed) FROM pdb.verify_index('sweep_busy_worker_idx',heapallindexed=>true)"
    ));
    fixture
        .controller
        .batch_execute("DROP TABLE sweep_busy_worker_control")
        .unwrap();
}

#[test]
fn periodic_sweep_skips_immutable_indexes_with_a_busy_merge_lock() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("sweep_idle_merge", false);
    fixture.segments_with_batches(IMMUTABLE_SEGMENT_ROWS, SWEEP_PRESSURE_SEGMENT_COUNT);
    assert!(fixture.value::<bool>(&format!(
        "SELECT NOT EXISTS(SELECT FROM pdb.index_info('{}') WHERE visible AND mutable)",
        fixture.index
    )));
    fixture
        .controller
        .batch_execute("ALTER INDEX sweep_idle_merge_idx SET (background_layer_sizes='1mb')")
        .unwrap();
    let holder = fixture.actor(
        "selection",
        format!("SELECT paradedb.test_merge_index('{}')", fixture.index),
    );
    fixture.stage(&holder);
    fixture.controller.batch_execute(
        "DROP TABLE IF EXISTS sweep_after_idle;
         CREATE TABLE sweep_after_idle (id bigint,body text);
         CREATE INDEX sweep_after_idle_idx ON sweep_after_idle USING paradedb(id,body) WITH(mutable_segment_rows=10000);
         INSERT INTO sweep_after_idle VALUES(1,'alpha beta')"
    ).unwrap();
    fixture
        .controller
        .batch_execute("ALTER SYSTEM SET paradedb.mutable_sweep_interval = 1000")
        .unwrap();
    fixture
        .controller
        .simple_query("SELECT pg_reload_conf()")
        .unwrap();
    wait_until("sweep passing an idle index with a busy merge lock", || {
        fixture.value::<bool>("SELECT NOT EXISTS(SELECT FROM pdb.index_info('sweep_after_idle_idx') WHERE visible AND mutable)")
    });
    fixture.release(&holder);
    holder.finish().1.unwrap();
    fixture
        .controller
        .batch_execute("DROP TABLE sweep_after_idle")
        .unwrap();
}

#[test]
fn periodic_sweep_proceeds_while_retired_lock_is_exclusive() {
    let _schedule = SCHEDULE.lock().unwrap_or_else(|error| error.into_inner());
    let mut fixture = Fixture::new("sweep_busy_admission", false);
    fixture.segments_with_batches(IMMUTABLE_SEGMENT_ROWS, SWEEP_PRESSURE_SEGMENT_COUNT);
    fixture
        .controller
        .batch_execute("ALTER INDEX sweep_busy_admission_idx SET (background_layer_sizes='1mb')")
        .unwrap();
    let visible = "SELECT count(*) FROM pdb.index_info('sweep_busy_admission_idx') WHERE visible";
    let before = fixture.value::<i64>(visible);
    assert_eq!(before, i64::from(SWEEP_PRESSURE_SEGMENT_COUNT));
    let holder = fixture.actor(
        "merge",
        format!(
            "SELECT paradedb.test_hold_retired_cleanup('{}')",
            fixture.index
        ),
    );
    fixture.stage(&holder);
    fixture.start_sweep();
    wait_until(
        "the sweep to merge the index during the retired lock drain",
        || fixture.value::<i64>(visible) < before,
    );
    assert!(fixture.value::<bool>(&format!(
        "SELECT EXISTS (SELECT FROM pg_locks WHERE pid={} AND locktype='page'
         AND relation='sweep_busy_admission_idx'::regclass AND mode='ExclusiveLock' AND granted)",
        holder.pid
    )));
    fixture.release(&holder);
    holder.finish().1.unwrap();
    fixture
        .controller
        .batch_execute("VACUUM sweep_busy_admission")
        .unwrap();
    fixture.assert_rows(i64::from(
        SWEEP_PRESSURE_SEGMENT_COUNT * IMMUTABLE_SEGMENT_ROWS / 2,
    ));
}
