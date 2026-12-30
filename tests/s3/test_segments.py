# Copyright (c) 2026 ParadeDB, Inc.
# SPDX-License-Identifier: AGPL-3.0

"""Index settings, query behavior, migration and caching with S3 storage."""

# pylint: disable=missing-function-docstring

import json
import time
import unittest
from concurrent.futures import ThreadPoolExecutor

from cluster import BLOCK, TIMEOUT, Cluster

ROWS = 2000
BUDGET = "8MB"
QUERY = "SELECT id FROM docs WHERE body === 'match' AND category = 'shoe' ORDER BY id LIMIT 4"


class Segments(unittest.TestCase):  # pylint: disable=too-many-public-methods
    """Index settings, query behavior, migration and caching."""

    def cluster(self, budget="0"):
        return self.enterContext(Cluster(budget))

    def test_local_control(self):
        db = self.cluster()
        db.create(ROWS, remote=False)
        self.assertEqual(db.count(), str(ROWS))
        db.sql("DELETE FROM docs WHERE id=1")
        db.sql("VACUUM (INDEX_CLEANUP ON) docs")
        self.assertEqual(db.count(), str(ROWS - 1))
        self.assertEqual(db.store.requests, [])

    def test_opt_in(self):
        db = self.cluster()
        db.create()
        self.assertEqual(db.store.objects, {})
        db.insert(1, 1)
        self.assertEqual(len(db.store.objects), 1)
        self.assertEqual(db.count(), "1")
        self.assertTrue(db.gets())
        self.assertTrue(all(v == db.store.objects[k][0] for _, k, v, _ in db.gets()))

    def test_profile_alter_search_path(self):
        db = self.cluster()
        db.create(remote=False)
        db.sql("""CREATE SCHEMA other;
            CREATE UNLOGGED TABLE other.docs (id bigint PRIMARY KEY, body text);
            CREATE INDEX idx ON other.docs USING paradedb(id,body);
            CREATE FUNCTION move_path() RETURNS event_trigger LANGUAGE plpgsql AS $$
            BEGIN
                PERFORM set_config('search_path', 'other,public', true);
            END
            $$;
            CREATE EVENT TRIGGER move_path ON ddl_command_start WHEN TAG IN ('ALTER INDEX')
                EXECUTE FUNCTION move_path();
            ALTER INDEX idx SET(s3_profile='test')""")
        for schema, enabled in [("public", "t"), ("other", "f")]:
            self.assertEqual(
                db.sql(f"""SELECT coalesce('s3_profile=test'=ANY(reloptions),false)
                FROM pg_class WHERE oid='{schema}.idx'::regclass"""),
                enabled,
            )

    def test_profile_rejection(self):
        db = self.cluster()
        db.create(1)
        for kind in ["TEMP", "UNLOGGED"]:
            db.sql(
                f"CREATE {kind} TABLE other (id bigint PRIMARY KEY, body text); DROP TABLE other"
            )
            error = db.sql(
                f"""CREATE {kind} TABLE other (id bigint PRIMARY KEY, body text);
                CREATE INDEX other_idx ON other USING paradedb(id,body) WITH(s3_profile='test')""",
                True,
            )
            self.assertIn("permanent", error)
        error = db.sql("ALTER INDEX idx SET (s3_profile='unknown')", True)
        self.assertIn("unknown", error)
        self.assertEqual(db.count(), "1")

    def test_offline_planning_and_visibility(self):
        db = self.cluster()
        db.create(ROWS)
        db.store.offline = True
        db.store.requests.clear()
        for query in [
            QUERY,
            "SELECT * FROM docs WHERE id @@@ pdb.all() AND id > 5",
            "SELECT category, count(*) FROM docs WHERE body === 'match' GROUP BY category",
        ]:
            self.assertIn("Scan", db.sql("EXPLAIN (VERBOSE) " + query))
        self.assertEqual(db.store.requests, [])
        self.assertTrue(db.count(error=True))
        db.store.offline = False
        db.sql("VACUUM docs")
        db.sql("UPDATE docs SET note='hot' WHERE id=6")
        db.sql("BEGIN; DELETE FROM docs; ROLLBACK")
        db.sql("DELETE FROM docs WHERE id<6")
        self.assertEqual(db.sql(QUERY), "6\n7\n8\n9")
        self.assertEqual(
            db.sql("SELECT note FROM docs WHERE body === 'match' ORDER BY id LIMIT 1"),
            "hot",
        )
        self.assertEqual(db.count(), str(ROWS - 5))
        self.assertEqual(
            db.sql(
                "SELECT category,count(*) FROM docs WHERE body === 'match' GROUP BY category"
            ),
            f"shoe|{ROWS - 5}",
        )

    def test_mask_union(self):
        db = self.cluster()
        db.create(ROWS)
        initial = len(db.store.objects)
        for deleted in (1, 2):
            db.sql(f"DELETE FROM docs WHERE id={deleted}")
            db.sql("VACUUM (INDEX_CLEANUP ON) docs")
            self.assertEqual(len(db.store.objects), initial + deleted)
            self.assertEqual(
                db.sql("SELECT sum(num_deleted) FROM pdb.index_info('idx')"),
                str(deleted),
            )
            self.assertEqual(db.count(), str(ROWS - deleted))
        db.sql("VACUUM (INDEX_CLEANUP ON) docs")
        self.assertEqual(len(db.store.objects), initial + 2)
        db.sql("DELETE FROM docs")
        db.sql("VACUUM (INDEX_CLEANUP ON) docs")
        self.assertEqual(db.count(), "0")
        self.assertEqual(len(db.store.objects), initial + 2)

    def test_unverified_upload(self):
        db = self.cluster()
        db.create(ROWS)
        db.store.version = "null"
        db.sql("INSERT INTO docs VALUES (0,'match','shoe')", True)
        db.store.version = None
        db.store.reject = True
        db.sql("REINDEX INDEX idx", True)
        db.store.reject = False
        self.assertEqual(db.count(), str(ROWS))
        db.store.corrupt = True
        self.assertTrue(db.count(error=True))
        db.store.corrupt = False
        self.assertEqual(db.count(), str(ROWS))

    def test_mutable_and_reindex(self):
        db = self.cluster()
        db.create(mutable=100)
        db.insert(1, 3)
        self.assertFalse(db.store.objects)
        self.assertEqual(db.count(), "3")
        db.insert(4, ROWS)
        self.assertTrue(db.store.objects)
        self.assertEqual(db.count(), str(ROWS))
        db.sql("REINDEX INDEX idx")
        self.assertEqual(db.count(), str(ROWS))

    def test_single_busy_slot_across_databases(self):
        db = self.cluster(f"{BLOCK // 1024}kB")
        db.create(ROWS)
        (db.store.pause_key,) = db.store.objects
        db.sql("CREATE DATABASE second")
        db.env["PGDATABASE"] = "second"
        db.sql("CREATE EXTENSION pg_search")
        db.create(ROWS + 1)
        db.env["PGDATABASE"] = "postgres"
        (cache,) = db.cache.iterdir()
        self.assertEqual(cache.stat().st_size, BLOCK)
        self.assertEqual(cache.stat().st_mode & 0o077, 0)
        db.store.reading.clear()
        db.store.resume.clear()
        with ThreadPoolExecutor(max_workers=1) as pool:
            owner = pool.submit(db.count)
            try:
                self.assertTrue(db.store.reading.wait(TIMEOUT))
                db.env["PGDATABASE"] = "second"
                self.assertEqual(db.count(), str(ROWS + 1))
                self.assertFalse(owner.done())
            finally:
                db.store.resume.set()
            self.assertEqual(owner.result(), str(ROWS))
        db.env["PGDATABASE"] = "postgres"
        self.assertEqual(db.count(), str(ROWS))
        self.assertEqual(list(db.cache.iterdir()), [cache])
        self.assertEqual(cache.stat().st_size, BLOCK)

    def test_unsafe_cache_path_bypasses(self):
        db = self.cluster(BUDGET)
        db.create(ROWS)
        db.ctl("stop", "-m", "fast")
        with (db.data / "postgresql.conf").open("a") as conf:
            conf.write(f"paradedb.s3_cache_dir='{db.data}'\n")
        db.ctl("start")
        for _ in range(2):
            db.store.requests.clear()
            self.assertEqual(db.count(), str(ROWS))
            self.assertTrue(db.gets())
        self.assertFalse((db.data / "pg_search_s3.cache").exists())

    def test_shared_cache(self):
        db = self.cluster(BUDGET)
        db.create(ROWS)
        db.store.requests.clear()
        db.store.resume.clear()
        with ThreadPoolExecutor(max_workers=3) as pool:
            reads = [pool.submit(db.count) for _ in range(3)]
            self.assertTrue(db.store.reading.wait(TIMEOUT))
            db.store.resume.set()
            for read in reads:
                self.assertEqual(read.result(), str(ROWS))
        self.assertTrue(db.gets())
        self.assertEqual(len(set(db.gets())), len(db.gets()))
        self.assertEqual(len(list(db.cache.iterdir())), 1)
        db.store.offline = True
        db.store.requests.clear()
        self.assertEqual(db.count(), str(ROWS))
        self.assertEqual(db.store.requests, [])
        db.ctl("restart", "-m", "fast")
        db.count(error=True)

    def test_cache_corruption_and_metrics(self):
        db = self.cluster(BUDGET)
        db.create(ROWS)
        db.store.requests.clear()
        plan = json.loads(db.sql("EXPLAIN (ANALYZE, FORMAT JSON) " + QUERY))[0]
        self.assertIn("S3", json.dumps(plan))
        self.assertTrue(db.gets())
        db.store.requests.clear()
        db.sql(QUERY)
        self.assertEqual(db.store.requests, [])
        (cache,) = db.cache.iterdir()
        with cache.open("r+b") as data:
            data.truncate(0)
        self.assertEqual(db.sql(QUERY), "1\n2\n3\n4")
        self.assertTrue(db.gets())

    def test_largest_first_with_mask_and_failed_migration(self):
        db = self.cluster()
        db.create(remote=False)
        db.insert(1, ROWS)
        db.insert(ROWS + 1, 3 * ROWS)
        db.sql(f"DELETE FROM docs WHERE id>{ROWS} AND id<{3 * ROWS}")
        db.sql("VACUUM (INDEX_CLEANUP ON) docs")
        sizes = db.sql(
            "SELECT byte_size FROM pdb.index_info('idx') WHERE visible ORDER BY byte_size DESC"
        )
        self.assertEqual(len(sizes.splitlines()), 2)
        db.store.reject_after = 2
        db.sql("ALTER INDEX idx SET(s3_profile='test')")
        deadline = time.monotonic() + TIMEOUT
        while sum(req[0] == "PUT" for req in db.store.requests) < 3:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.05)
        self.assertEqual(len(db.store.objects), 2)
        self.assertEqual(db.count(), str(ROWS + 1))
        self.assertTrue(db.gets())
        db.store.reject_after = None
        while len({key for _, key, _, _ in db.gets()}) < 3:
            self.assertLess(time.monotonic(), deadline)
            self.assertEqual(db.count(), str(ROWS + 1))
            time.sleep(0.1)
        first, mask, last = [data for _, data in db.store.objects.values()]
        self.assertGreater(len(first), len(last))
        self.assertLess(len(mask), len(last))
        self.assertEqual(
            sizes,
            db.sql(
                "SELECT byte_size FROM pdb.index_info('idx') WHERE visible ORDER BY byte_size DESC"
            ),
        )

    def test_idle_upload(self):
        db = self.cluster()
        db.create(mutable=ROWS)
        db.insert(1, 3)
        deadline = time.monotonic() + TIMEOUT
        while not db.store.objects:
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.1)
        while not db.gets():
            self.assertLess(time.monotonic(), deadline)
            self.assertEqual(db.count(), "3")
            time.sleep(0.1)

    def test_migration_and_offline_exit(self):
        db = self.cluster()
        db.create(ROWS, remote=False)
        before = db.sql("SELECT sum(byte_size) FROM pdb.index_info('idx')")
        db.sql("BEGIN; ALTER INDEX idx SET(s3_profile='test'); ROLLBACK")
        self.assertEqual(db.store.objects, {})
        db.sql("ALTER INDEX idx SET(s3_profile='test')")
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            self.assertEqual(db.count(), str(ROWS))
            if db.gets():
                break
            time.sleep(0.1)
        self.assertTrue(db.gets())
        self.assertEqual(
            before, db.sql("SELECT sum(byte_size) FROM pdb.index_info('idx')")
        )
        db.store.offline = True
        db.store.requests.clear()
        db.sql("ALTER INDEX idx RESET(s3_profile)")
        db.sql("REINDEX INDEX idx")
        self.assertEqual(db.count(), str(ROWS))
        self.assertEqual(db.store.requests, [])

    def test_rollback_reset_with_insert(self):
        db = self.cluster()
        db.create(ROWS)
        db.store.requests.clear()
        db.sql("""BEGIN; ALTER INDEX idx RESET(s3_profile);
            INSERT INTO docs VALUES (0, 'match', 'shoe'); ROLLBACK""")
        self.assertTrue(any(r[0] == "PUT" for r in db.store.requests))
        self.assertEqual(db.count(), str(ROWS))

    def test_prepared_opt_in(self):
        db = self.cluster()
        db.create(remote=False)
        with db.client() as client:
            client.stdin.write("""BEGIN; ALTER INDEX idx SET(s3_profile='test');
                PREPARE TRANSACTION 'optin';\n""")
            client.stdin.flush()
            deadline = time.monotonic() + TIMEOUT
            while (
                db.sql("SELECT count(*) FROM pg_prepared_xacts WHERE gid='optin'")
                != "1"
            ):
                self.assertIsNone(client.poll())
                self.assertLess(time.monotonic(), deadline)
                time.sleep(0.05)
            db.sql("COMMIT PREPARED 'optin'")
            db.store.requests.clear()
            _, err = client.communicate(
                "INSERT INTO docs VALUES (0, 'match', 'shoe');\n", timeout=TIMEOUT
            )
            self.assertEqual(client.returncode, 0, err)
            self.assertTrue(any(r[0] == "PUT" for r in db.store.requests))
        self.assertEqual(db.count(), "1")

    def test_rollback_opt_in_with_insert(self):
        db = self.cluster()
        db.create(ROWS, remote=False)
        db.sql("""BEGIN; ALTER INDEX idx SET(s3_profile='test');
            INSERT INTO docs VALUES (0, 'match', 'shoe'); ROLLBACK""")
        db.store.offline = True
        db.store.requests.clear()
        self.assertEqual(db.count(), str(ROWS))
        self.assertEqual(db.store.requests, [])

    def test_synonym_offline_planning(self):
        db = self.cluster()
        db.sql("""CREATE TABLE synonyms(rule pdb.synonym_rule NOT NULL);
            INSERT INTO synonyms VALUES ('sofa, couch, divan');
            CREATE INDEX synonym_idx ON synonyms USING paradedb(rule) WITH(s3_profile='test');
            CREATE TABLE items(id bigint PRIMARY KEY, body text);
            INSERT INTO items VALUES (1,'red couch'),(2,'green sofa');
            CREATE INDEX item_idx ON items USING paradedb(id,body)""")
        query = """SELECT id FROM items WHERE body |||
                   (SELECT pdb.expand('sofa',rule) FROM synonyms)
                   ORDER BY pdb.score(id) DESC,id LIMIT 2"""
        db.store.requests.clear()
        db.store.offline = True
        self.assertIn("Scan", db.sql("EXPLAIN (VERBOSE) " + query))
        self.assertEqual(db.store.requests, [])
        db.store.offline = False
        self.assertEqual(sorted(db.sql(query).split()), ["1", "2"])
        self.assertTrue(db.gets())

    def test_migration_with_idle_flush_disabled(self):
        with Cluster(sweep="0") as db:
            db.create(ROWS, remote=False)
            db.sql("ALTER INDEX idx SET(s3_profile='test')")
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline and not db.store.objects:
                time.sleep(0.1)
            self.assertTrue(db.store.objects)
            self.assertEqual(db.count(), str(ROWS))

    def test_profile_permissions(self):
        db = self.cluster()
        db.create(ROWS)
        db.sql(
            "CREATE ROLE app; GRANT CREATE ON SCHEMA public TO app; GRANT SELECT ON docs TO app"
        )
        self.assertEqual(db.sql("SET ROLE app;" + QUERY), "1\n2\n3\n4")
        db.sql(
            "CREATE TABLE other (id bigint PRIMARY KEY, body text); ALTER TABLE other OWNER TO app"
        )
        error = db.sql(
            "SET ROLE app; CREATE INDEX denied ON other USING paradedb(id,body) "
            "WITH(s3_profile='test')",
            True,
        )
        self.assertIn("superuser", error)
        db.store.versioned = False
        self.assertIn(
            "versioning", db.sql("ALTER INDEX idx SET (s3_profile='test')", True)
        )
        db.store.versioned = True
        db.sql(
            "CREATE EXTENSION vector; CREATE TABLE embeddings(id bigint PRIMARY KEY, v vector(16))"
        )
        self.assertIn(
            "vector",
            db.sql(
                "CREATE INDEX vec_idx ON embeddings USING paradedb(id,v vector_l2_ops) "
                "WITH(s3_profile='test')",
                True,
            ),
        )
        db.sql("CREATE INDEX vec_idx ON embeddings USING paradedb(id,v vector_l2_ops)")
        self.assertIn(
            "vector", db.sql("ALTER INDEX vec_idx SET (s3_profile='test')", True)
        )

    def test_cold_warm_counters(self):
        db = self.cluster(BUDGET)
        db.create(ROWS)
        for buffers in ["OFF", "ON"]:
            db.store.requests.clear()
            db.store.downloaded = 0
            plan = json.loads(
                db.sql(f"EXPLAIN (ANALYZE,BUFFERS {buffers},FORMAT JSON) " + QUERY)
            )
            nodes = [plan[0]["Plan"]]
            while nodes and "S3" not in nodes[-1]:
                nodes.extend(nodes.pop().get("Plans", []))
            self.assertTrue(nodes)
            stats = nodes[-1]["S3"]
            self.assertEqual(stats["Range Requests"], len(db.gets()))
            self.assertEqual(stats["Bytes Downloaded"], db.store.downloaded)
            if buffers == "ON":
                self.assertGreater(stats["Cache Hits"], 0)
                self.assertFalse(db.gets())
            else:
                self.assertGreater(stats["Range Requests"], 0)

    def test_crash_recovery(self):
        db = self.cluster()
        db.create(ROWS)
        db.sql("CHECKPOINT")
        db.sql("DELETE FROM docs WHERE id=2")
        db.sql("VACUUM (INDEX_CLEANUP ON) docs")
        db.sql("INSERT INTO docs VALUES (0,'match','shoe')")
        db.stop()
        db.store.offline = True
        db.store.requests.clear()
        db.ctl("start")
        self.assertEqual(db.sql("SELECT count(*) FROM docs"), str(ROWS))
        self.assertEqual(db.store.requests, [])
        db.store.offline = False
        self.assertEqual(db.sql(QUERY), "0\n1\n3\n4")
        db.sql("DROP TABLE docs")
        self.assertFalse([r for r in db.store.requests if r[0] == "DELETE"])


if __name__ == "__main__":
    unittest.main()
