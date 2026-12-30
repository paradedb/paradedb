# Copyright (c) 2026 ParadeDB, Inc.
# SPDX-License-Identifier: AGPL-3.0

"""Crash recovery and point-in-time restores with S3 storage."""

# pylint: disable=missing-function-docstring

import shutil
import time
import unittest
from concurrent.futures import ThreadPoolExecutor

from cluster import TIMEOUT, Cluster
from test_segments import QUERY, ROWS


class Recovery(unittest.TestCase):
    """Crash recovery and point-in-time restores."""

    def test_crash_before_publication(self):
        with Cluster() as db, ThreadPoolExecutor(max_workers=1) as pool:
            db.create(ROWS)
            db.sql("CHECKPOINT")
            db.store.verifying.clear()
            db.store.acknowledge.clear()
            try:
                writer = pool.submit(
                    db.sql, "INSERT INTO docs VALUES(0,'match','shoe')", True
                )
                self.assertTrue(db.store.verifying.wait(TIMEOUT))
                self.assertFalse(writer.done())
                db.stop()
            finally:
                db.store.acknowledge.set()
            self.assertTrue(writer.result())
            db.store.offline = True
            db.store.requests.clear()
            db.ctl("start")
            self.assertEqual(db.sql("SELECT count(*) FROM docs"), str(ROWS))
            self.assertFalse(db.store.requests)
            db.store.offline = False
            self.assertEqual(db.sql(QUERY), "1\n2\n3\n4")
            self.assertGreater(
                int(db.sql("SELECT unreferenced_bytes FROM pdb.s3_storage('test')")), 0
            )

    def test_restore_history(self):
        with Cluster() as db:
            db.create(ROWS)
            backup = db.root / "base"
            db.run("pg_basebackup", "-D", backup, "-X", "stream", "--checkpoint=fast")
            primary = db.data
            db.sql("SELECT pg_create_restore_point('before_mask')")
            db.sql("DELETE FROM docs WHERE id = 1")
            db.sql("VACUUM (INDEX_CLEANUP ON) docs")
            db.sql("SELECT pg_create_restore_point('after_mask')")
            db.sql("SELECT pg_switch_wal()")
            archive = db.root / "archive"
            shutil.copytree(primary / "pg_wal", archive)
            known = dict(db.store.objects)
            db.ctl("stop", "-m", "fast")
            for point, expected in [
                ("before_mask", "1\n2\n3\n4"),
                ("after_mask", "2\n3\n4\n5"),
            ]:
                db.data = db.root / point
                shutil.copytree(backup, db.data)
                with (db.data / "postgresql.conf").open("a") as config:
                    config.write(f"""
hot_standby = off
restore_command = 'cp {archive}/%f %p'
recovery_target_name = '{point}'
recovery_target_action = 'promote'
""")
                (db.data / "recovery.signal").touch()
                db.store.offline = True
                db.store.requests.clear()
                db.ctl("start")
                deadline = time.monotonic() + TIMEOUT
                while db.run("pg_isready", check=False).returncode:
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.1)
                self.assertEqual(db.sql("SELECT pg_is_in_recovery()"), "f")
                self.assertFalse(db.store.requests)
                db.store.offline = False
                self.assertEqual(db.sql(QUERY), expected)
                expected_versions = list(known.items())[
                    : 1 if point == "before_mask" else 2
                ]
                self.assertEqual(
                    {(key, version) for _, key, version, _ in db.gets()},
                    {(key, version) for key, (version, _) in expected_versions},
                )
                deleted = 0 if point == "before_mask" else 1
                self.assertEqual(
                    db.sql("SELECT sum(num_deleted) FROM pdb.index_info('idx')"),
                    str(deleted),
                )
                db.insert(ROWS + 1, ROWS + 2)
                self.assertTrue(known.items() <= db.store.objects.items())
                db.ctl("stop", "-m", "fast")


if __name__ == "__main__":
    unittest.main()
