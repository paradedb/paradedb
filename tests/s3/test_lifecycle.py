# Copyright (c) 2026 ParadeDB, Inc.
# SPDX-License-Identifier: AGPL-3.0

"""Concurrent readers, writers and index maintenance with S3 storage."""

# pylint: disable=missing-function-docstring

import json
import random
import time
import unittest
from concurrent.futures import ThreadPoolExecutor

from cluster import TIMEOUT, Cluster
from test_segments import BUDGET, QUERY, ROWS


class Lifecycle(unittest.TestCase):
    """Concurrent readers, writers and index maintenance."""

    def test_parallel_view(self):
        with Cluster() as db:
            db.create()
            for start in range(0, ROWS, ROWS // 4):
                db.insert(start + 1, start + ROWS // 4)
            db.sql("DELETE FROM docs WHERE id IN (2,5)")
            db.sql("VACUUM (INDEX_CLEANUP ON) docs")
            settings = """SET max_parallel_workers_per_gather=2;
                SET parallel_tuple_cost=0; SET parallel_setup_cost=0;
                SET paradedb.min_rows_per_worker=0;"""
            plan = db.sql(settings + "EXPLAIN (ANALYZE,FORMAT JSON) " + QUERY)
            self.assertIn("Workers Launched", plan)
            nodes = [json.loads(plan)[0]["Plan"]]
            launched = 0
            while nodes:
                node = nodes.pop()
                launched += node.get("Workers Launched", 0)
                nodes.extend(node.get("Plans", []))
            self.assertGreater(launched, 0)
            self.assertIn("category", plan)
            self.assertEqual(db.sql(settings + QUERY), "1\n3\n4\n6")
            self.assertEqual(db.count(), str(ROWS - 2))

    def test_owner_cancellation(self):
        with Cluster(BUDGET) as db, ThreadPoolExecutor(max_workers=2) as pool:
            db.create(ROWS)
            db.store.resume.clear()
            owner = pool.submit(db.sql, "SET application_name='owner';" + QUERY, True)
            try:
                self.assertTrue(db.store.reading.wait(TIMEOUT))
                waiter = pool.submit(db.sql, QUERY)
                self.assertEqual(
                    db.sql(
                        "SELECT pg_cancel_backend(pid) FROM pg_stat_activity "
                        "WHERE application_name='owner'"
                    ),
                    "t",
                )
                self.assertTrue(owner.result(timeout=TIMEOUT))
            finally:
                db.store.resume.set()
            self.assertEqual(waiter.result(), "1\n2\n3\n4")
            db.store.offline = True
            self.assertEqual(db.sql(QUERY), "1\n2\n3\n4")

    def test_cancelled_cleanup_before_heap_slot_reuse(self):
        with Cluster() as db, ThreadPoolExecutor(max_workers=1) as pool:
            db.create(ROWS)
            victim = ROWS - 2
            slot = db.sql(f"DELETE FROM docs WHERE id={victim} RETURNING ctid")

            def wait_for_lock(condition, running):
                locks = """SELECT pid FROM pg_locks WHERE locktype='page'
                           AND relation='idx'::regclass"""
                deadline = time.monotonic() + TIMEOUT
                while not (pid := db.sql(locks + " AND " + condition)):
                    self.assertTrue(running())
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.02)
                return int(pid)

            with db.client() as old:
                old.stdin.write("""BEGIN; DECLARE c CURSOR FOR
                    SELECT id FROM docs WHERE body === 'match'; FETCH 1 FROM c;\n""")
                old.stdin.flush()
                wait_for_lock(
                    "mode='ShareLock' AND granted", lambda: old.poll() is None
                )
                vacuum = "VACUUM (INDEX_CLEANUP ON) docs"
                first = pool.submit(db.sql, vacuum, True)
                pending = "mode='ExclusiveLock' AND NOT granted"
                pid = wait_for_lock(pending, first.running)
                self.assertEqual(
                    db.sql("SELECT sum(num_deleted) FROM pdb.index_info('idx')"), "1"
                )
                self.assertEqual(db.sql(f"SELECT pg_cancel_backend({pid})"), "t")
                self.assertIn("cancel", first.result())
                retry = pool.submit(db.sql, vacuum)
                wait_for_lock(pending, retry.running)
                ids, err = old.communicate(
                    "FETCH ALL FROM c; COMMIT;\n", timeout=TIMEOUT
                )
                self.assertEqual(old.returncode, 0, err)
                self.assertEqual(
                    sorted(map(int, ids.splitlines())),
                    [i for i in range(1, ROWS + 1) if i != victim],
                )
                retry.result()
            replacement = ROWS + 1
            self.assertEqual(
                db.sql(f"""INSERT INTO docs VALUES
                ({replacement},'other ' || md5('{replacement}'),'shoe','initial')
                RETURNING ctid"""),
                slot,
            )
            self.assertEqual(
                db.sql(
                    f"SELECT count(*) FROM docs WHERE body === 'match' AND id={replacement}"
                ),
                "0",
            )
            self.assertEqual(db.count(), str(ROWS - 1))

    def test_vacuum_exclusion(self):
        with Cluster() as db, ThreadPoolExecutor(max_workers=1) as pool:
            db.create(ROWS)
            db.sql("DELETE FROM docs WHERE id=1")
            db.store.reading.clear()
            db.store.resume.clear()
            try:
                vacuum = pool.submit(db.sql, "VACUUM (INDEX_CLEANUP ON) docs")
                self.assertTrue(db.store.reading.wait(TIMEOUT))
                self.assertNotEqual(
                    db.sql("SELECT count(*) FROM pdb.vacuum_info('idx')"), "0"
                )
                db.sql(
                    "SET statement_timeout=1000; SELECT * FROM pdb.merge_info('idx')"
                )
            finally:
                db.store.resume.set()
            vacuum.result()
            self.assertEqual(db.count(), str(ROWS - 1))

    def test_seeded_mutations(self):
        rng = random.Random(7731)
        with Cluster(BUDGET) as db:
            db.create(ROWS)
            for turn in range(5):
                keys = ",".join(map(str, rng.sample(range(1, ROWS), 17)))
                db.sql(f"UPDATE docs SET body='other' WHERE id IN ({keys})")
                db.sql(f"BEGIN; DELETE FROM docs WHERE id > {turn}; ROLLBACK")
                db.sql(f"DELETE FROM docs WHERE id%7={turn}")
                db.sql("VACUUM (INDEX_CLEANUP ON) docs")
                result = db.sql(
                    "SELECT id FROM docs WHERE body === 'match' ORDER BY id"
                )
                expected = db.sql(
                    "SELECT id FROM docs WHERE split_part(body,' ',1)='match' ORDER BY id"
                )
                self.assertEqual(result, expected)

    def test_concurrent_validation(self):
        with Cluster() as db:
            db.create(ROWS)
            db.sql("REINDEX INDEX CONCURRENTLY idx")
            self.assertEqual(db.count(), str(ROWS))

    def test_storage_report(self):
        with Cluster(BUDGET) as db:
            db.create(ROWS)
            size = sum(len(data) for _, data in db.store.objects.values())
            usage = "SELECT active_bytes,unreferenced_bytes FROM pdb.s3_storage('test')"
            self.assertEqual(db.sql(usage), f"{size}|0")
            db.sql("DROP TABLE docs")
            self.assertEqual(db.sql(usage), f"0|{size}")
            self.assertTrue(db.store.objects)

    def test_stalled_vacuum(self):
        with Cluster() as db, ThreadPoolExecutor(max_workers=1) as pool:
            db.create(ROWS)
            db.sql("DELETE FROM docs WHERE id=1")
            db.store.reading.clear()
            db.store.resume.clear()
            try:
                vacuum = pool.submit(db.sql, "VACUUM (INDEX_CLEANUP ON) docs", True)
                self.assertTrue(db.store.reading.wait(TIMEOUT))
                deadline = time.monotonic() + 8
                while (
                    time.monotonic() < deadline
                    and "S3 request stalled" not in (db.root / "pg.log").read_text()
                ):
                    time.sleep(0.1)
                self.assertIn("S3 request stalled", (db.root / "pg.log").read_text())
                self.assertEqual(
                    db.sql(
                        "SELECT pg_cancel_backend(pid) FROM pg_stat_activity "
                        "WHERE query LIKE 'VACUUM%'"
                    ),
                    "t",
                )
                self.assertTrue(vacuum.result())
            finally:
                db.store.resume.set()
            db.sql("VACUUM (INDEX_CLEANUP ON) docs")
            self.assertEqual(db.count(), str(ROWS - 1))

    def test_transient_corruption_and_revocation(self):
        with Cluster(BUDGET) as db:
            db.create(ROWS)
            db.store.transient = True
            self.assertEqual(db.count(), str(ROWS))
            self.assertGreater(len(db.gets()), len(set(db.gets())))
            db.store.requests.clear()
            with (db.data / "postgresql.conf").open("a") as conf:
                conf.write("paradedb.s3_profiles='{}'\n")
            db.ctl("reload")
            deadline = time.monotonic() + TIMEOUT
            while db.sql("SHOW paradedb.s3_profiles") != "{}":
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.1)
            self.assertIn("disabled", db.count(error=True))
            self.assertFalse(db.store.requests)

    def test_mid_copy_failure(self):
        rows = 300_000
        with Cluster() as db, ThreadPoolExecutor(max_workers=1) as pool:
            db.create()
            source = db.root / "copy"
            db.sql(f"""COPY (SELECT i, 'match ' || md5(i::text), 'shoe', 'note'
                         FROM generate_series(1,{rows}) i) TO '{source}'""")
            db.store.reject_after = 1
            db.store.acknowledge.clear()
            try:
                load = pool.submit(db.sql, f"COPY docs FROM '{source}'", True)
                self.assertTrue(db.store.verifying.wait(TIMEOUT))
                self.assertFalse(load.done())
                self.assertEqual(
                    db.sql(
                        "SELECT bytes_processed < bytes_total FROM pg_stat_progress_copy"
                    ),
                    "t",
                )
                self.assertEqual(len(db.store.objects), 1)
            finally:
                db.store.acknowledge.set()
            self.assertIn("S3", load.result())
            self.assertEqual(db.count(), "0")
            db.store.reject_after = None
            db.insert(1, 1)
            db.sql("VACUUM (INDEX_CLEANUP ON) docs")
            self.assertEqual(db.count(), "1")

    def test_copy(self):
        with Cluster() as db:
            db.create()
            data = "".join(f"{i}\tmatch\tshoe\tnote\n" for i in range(ROWS))
            source = db.root / "copy"
            source.write_text(data)
            db.store.reject = True
            db.sql(f"COPY docs FROM '{source}'", True)
            self.assertEqual(db.count(), "0")
            db.store.reject = False
            db.sql(f"COPY docs FROM '{source}'")
            self.assertEqual(db.count(), str(ROWS))

    def test_merge(self):
        with Cluster() as db:
            db.create()
            for i in range(4):
                db.insert(i * ROWS + 1, (i + 1) * ROWS)
            db.sql("DELETE FROM docs WHERE id%4=0")
            db.sql("VACUUM (INDEX_CLEANUP ON) docs")
            before = db.count()
            db.store.reject = True
            db.sql("SELECT paradedb.test_merge_index('idx')", True)
            self.assertEqual(db.count(), before)
            db.store.reject = False
            self.assertGreater(
                int(db.sql("SELECT paradedb.test_merge_index('idx')")), 0
            )
            self.assertEqual(db.count(), str(3 * ROWS))


if __name__ == "__main__":
    unittest.main()
