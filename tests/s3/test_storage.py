# Copyright (c) 2026 ParadeDB, Inc.
# SPDX-License-Identifier: AGPL-3.0

"""Object layout, temporary files and WAL attribution with S3 storage."""

# pylint: disable=missing-function-docstring

import hashlib
import json
import sys
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager

from cluster import BLOCK, Cluster

PAGE_HEADER_BYTES = 24
BLOCK_NUMBER_BYTES = 4
SAMPLE_SIZE = 64
PAYLOAD_ROWS = 20000
PART_BYTES = 8 * 1024 * 1024


class Storage(unittest.TestCase):
    """Object layout, temporary files and WAL attribution."""

    def test_large_object_layout(self):
        with Cluster() as db:
            db.sql(
                "CREATE TABLE docs AS SELECT i::bigint id, "
                "repeat(md5(i::text)||' ', 2) || 'match' body, "
                "'shoe'::text category FROM generate_series(1,300000) i"
            )
            db.sql("ALTER TABLE docs ADD PRIMARY KEY(id)")
            db.sql("""CREATE INDEX idx ON docs USING paradedb(id,body,(category::pdb.literal))
                      WITH (s3_profile='test',target_segment_count=1)""")
            self.assertTrue(
                any(len(data) > PART_BYTES for _, data in db.store.objects.values())
            )
            self.assertTrue(any(r[0] == "POST" for r in db.store.requests))
            for _, data in db.store.objects.values():
                length = int.from_bytes(data[-8:], "little")
                footer = json.loads(data[-8 - length : -8])
                payload = data[: -8 - length]
                self.assertEqual(
                    sum(f["length"] for f in footer["files"]), len(payload)
                )
                names = {f["name"] for f in footer["files"]}
                self.assertTrue({"idx", "fast", "term"}.issubset(names))
                self.assertEqual(
                    footer["checksums"],
                    [
                        list(hashlib.sha256(payload[i : i + BLOCK]).digest())
                        for i in range(0, len(payload), BLOCK)
                    ],
                )
            self.assertEqual(db.count(), "300000")

    def test_partition_run_count(self):
        with Cluster() as db, ThreadPoolExecutor(max_workers=1) as worker:
            rows = 409_600
            max_open_files = 32
            db.sql(
                f"CREATE TABLE docs AS SELECT i::bigint id FROM generate_series(1,{rows}) i"
            )
            db.sql("ALTER TABLE docs ADD PRIMARY KEY(id)")
            build = worker.submit(
                db.sql,
                """SET maintenance_work_mem='15MB';
                SET max_parallel_maintenance_workers=0;
                CREATE INDEX idx ON docs USING paradedb(id) WITH
                (partition_by='id', target_segment_count=1, s3_profile='test')""",
            )
            peak = 0
            while not build.done():
                peak = max(
                    peak, len(list((db.data / "base/pgsql_tmp").glob("pgsql_tmp*")))
                )
                time.sleep(0.01)
            build.result()
            self.assertGreater(peak, 0)
            self.assertLessEqual(peak, max_open_files)
            self.assertEqual(
                db.sql("SELECT count(*) FROM docs WHERE id @@@ pdb.all()"), str(rows)
            )

    def test_partition_sort_budget(self):
        with Cluster() as db:
            rows = 100_000
            db.sql(
                f"CREATE TABLE docs AS SELECT i::bigint id FROM generate_series(1,{rows}) i"
            )
            db.sql("ALTER TABLE docs ADD PRIMARY KEY(id)")
            build = """SET maintenance_work_mem='15MB'; SET max_parallel_maintenance_workers=0;
                   CREATE INDEX idx ON docs USING paradedb(id) WITH
                   (partition_by='id', target_segment_count=1, s3_profile='test')"""
            for budget in ["1200kB", "8MB"]:
                with (db.data / "postgresql.conf").open("a") as conf:
                    conf.write(f"paradedb.s3_scratch_size='{budget}'\n")
                db.ctl("restart", "-m", "fast")
                if budget == "1200kB":
                    self.assertIn("CTID sort", db.sql(build, True))
                    self.assertFalse(db.store.objects)
                else:
                    db.sql(build)
                    self.assertEqual(
                        db.sql("SELECT count(*) FROM docs WHERE id @@@ pdb.all()"),
                        str(rows),
                    )

    def test_partition_spill_budget(self):
        with Cluster() as db:
            db.sql(
                f"CREATE TABLE docs AS SELECT i::bigint id FROM generate_series(1,{PAYLOAD_ROWS}) i"
            )
            db.sql("ALTER TABLE docs ADD PRIMARY KEY(id)")
            with (db.data / "postgresql.conf").open("a") as conf:
                conf.write("paradedb.s3_scratch_size='64kB'\n")
            db.ctl("restart", "-m", "fast")
            error = db.sql(
                """CREATE INDEX idx ON docs USING paradedb(id) WITH
                    (partition_by='id', target_segment_count=4, s3_profile='test')""",
                True,
            )
            self.assertIn("CTID spill", error)
            self.assertFalse(db.store.objects)
            db.sql("DELETE FROM docs WHERE id>5")
            db.sql("""CREATE INDEX idx ON docs USING paradedb(id) WITH
                    (partition_by='id', target_segment_count=1, s3_profile='test')""")
            self.assertEqual(
                db.sql("SELECT count(*) FROM docs WHERE id @@@ pdb.all()"), "5"
            )

    def test_failed_mask_batch_does_not_allocate_descriptors(self):
        with Cluster() as db:
            db.create()
            db.insert(1, 1000)
            db.insert(1001, 2000)
            db.sql("DELETE FROM docs WHERE id IN (1,1001)")
            first = None
            for attempt in range(5):
                db.store.reject_after = len(db.store.objects) + 1
                self.assertIn("S3", db.sql("VACUUM (INDEX_CLEANUP ON) docs", True))
                self.assertEqual(
                    db.sql("SELECT sum(num_deleted) FROM pdb.index_info('idx')"), "0"
                )
                size = db.sql("SELECT pg_relation_size('idx')")
                if attempt == 0:
                    first = size
                self.assertEqual(size, first)
            db.store.reject_after = None
            db.sql("VACUUM (INDEX_CLEANUP ON) docs")
            self.assertEqual(db.count(), "1998")

    def test_scratch_budget(self):
        with Cluster() as db:
            db.create()
            with (db.data / "postgresql.conf").open("a") as conf:
                conf.write("paradedb.s3_scratch_size='64kB'\n")
            db.ctl("restart", "-m", "fast")
            self.assertIn(
                "scratch",
                db.sql(
                    f"""INSERT INTO docs SELECT i,md5(i::text),'shoe','note'
                                           FROM generate_series(1,{PAYLOAD_ROWS}) i""",
                    True,
                ),
            )
            self.assertEqual(db.count(), "0")
            db.insert(1, 1)
            self.assertEqual(db.count(), "1")

    def test_payload_block_attribution(self):
        with Cluster() as db:
            db.sql("CREATE EXTENSION pg_walinspect")
            db.sql("CREATE EXTENSION pageinspect")

            def page_contents(block):
                raw = db.sql(f"SELECT encode(get_raw_page('idx',{block}),'hex')")
                return bytes.fromhex(raw)[PAGE_HEADER_BYTES:]

            for remote in (False, True):
                db.create(remote=remote)
                db.sql("CHECKPOINT")
                start = db.sql("SELECT pg_current_wal_insert_lsn()")
                db.insert(1, PAYLOAD_ROWS)
                db.sql("DELETE FROM docs WHERE id%3=0")
                db.sql("VACUUM (INDEX_CLEANUP ON) docs")
                db.sql("CHECKPOINT")
                end = db.sql("SELECT pg_current_wal_flush_lsn()")
                entries = db.sql("""SELECT contents FROM pdb.storage_info('idx') s,
                    LATERAL pdb.page_info('idx',s.block) WHERE visible""")
                self.assertTrue(entries)
                for row in entries.splitlines():
                    entry = json.loads(row)["content"]["Immutable"]
                    for component in ("terms", "postings", "fast_fields", "delete"):
                        file = entry[component]
                        if component == "delete":
                            file = file["file_entry"]
                        header = page_contents(file["starting_block"])
                        block = int.from_bytes(
                            header[:BLOCK_NUMBER_BYTES], sys.byteorder
                        )
                        sample = page_contents(block)[:SAMPLE_SIZE]
                        self.assertEqual(sample.startswith(b'{"format":'), remote)
                        count = db.sql(f"""
                            SELECT count(*) FROM pg_get_wal_block_info('{start}','{end}')
                            WHERE relfilenode=pg_relation_filenode('idx') AND relblocknumber={block}
                            AND position(decode('{sample.hex()}','hex') in
                                coalesce(block_data,''::bytea) ||
                                coalesce(block_fpi_data,''::bytea))>0""")
                        self.assertGreater(int(count), 0, component)
                db.sql("DROP TABLE docs")

    def test_writer_wal_samples(self):
        with Cluster() as db:
            db.sql("CREATE EXTENSION pg_walinspect")
            db.create(PAYLOAD_ROWS, remote=False)
            db.sql("DROP INDEX idx")

            @contextmanager
            def check_write(writer):
                db.sql("CHECKPOINT")
                start = db.sql("SELECT pg_current_wal_insert_lsn()")
                previous = set(db.store.objects)
                yield
                db.sql("CHECKPOINT")
                new_keys = set(db.store.objects) - previous
                self.assertTrue(new_keys, writer)
                records = db.sql(f"""
                    SELECT encode(coalesce(block_data,''::bytea) || coalesce(block_fpi_data,''::bytea),'hex')
                    FROM pg_get_wal_block_info('{start}',pg_current_wal_flush_lsn())
                    WHERE relfilenode=pg_relation_filenode('idx')""")
                self.assertTrue(records, writer)
                for key in new_keys:
                    _, data = db.store.objects[key]
                    length = int.from_bytes(data[-8:], "little")
                    footer = json.loads(data[-8 - length : -8])
                    checked = 0
                    for component in footer["files"]:
                        start_byte = component["offset"]
                        end_byte = start_byte + component["length"]
                        for offset in range(
                            start_byte, end_byte - SAMPLE_SIZE + 1, BLOCK
                        ):
                            marker = data[offset : offset + SAMPLE_SIZE]
                            if len(set(marker)) == 1:
                                continue
                            self.assertFalse(
                                marker.hex() in records,
                                (writer, component["name"], offset),
                            )
                            checked += 1
                    self.assertGreater(checked, 0, writer)

            with check_write("build"):
                db.index()
            with check_write("reindex"):
                db.sql("REINDEX INDEX idx")
            with check_write("update"):
                db.sql("UPDATE docs SET body='changed ' || md5(id::text) WHERE id%3=0")
            source = db.root / "extra"
            db.sql(f"""COPY (SELECT i, 'match ' || md5(i::text), 'shoe', 'note'
                        FROM generate_series({PAYLOAD_ROWS + 1},{2 * PAYLOAD_ROWS}) i)
                        TO '{source}'""")
            with check_write("copy"):
                db.sql(f"COPY docs FROM '{source}'")
            with check_write("mask"):
                db.sql("VACUUM (INDEX_CLEANUP ON) docs")
            with check_write("merge"):
                db.store.requests.clear()
                db.sql("SELECT paradedb.test_merge_index('idx')")
                gets = db.gets()
                self.assertTrue(gets)
                self.assertLessEqual(len(gets), 2 * len(set(gets)))
            db.sql("DROP INDEX idx")
            db.index(mutable=100)
            with check_write("mutable flush"):
                db.insert(2 * PAYLOAD_ROWS + 1, 3 * PAYLOAD_ROWS)

    def test_wal_payload(self):
        with Cluster() as db:
            db.sql("CREATE EXTENSION pg_walinspect")
            local = None
            for remote in [False, True]:
                db.create(remote=remote)
                db.sql("CHECKPOINT")
                start = db.sql("SELECT pg_current_wal_insert_lsn()")
                db.insert(1, PAYLOAD_ROWS)
                end = db.sql("SELECT pg_current_wal_flush_lsn()")
                logged = int(
                    db.sql(f"""
                    SELECT coalesce(sum(block_data_length + block_fpi_length),0)
                    FROM pg_get_wal_block_info('{start}', '{end}')
                    WHERE relfilenode = pg_relation_filenode('idx')""")
                )
                if remote:
                    self.assertTrue(db.store.objects)
                    self.assertLess(logged, local)
                    for _, data in db.store.objects.values():
                        marker = data[:SAMPLE_SIZE].hex()
                        self.assertEqual(
                            db.sql(f"""
                            SELECT count(*) FROM pg_get_wal_block_info('{start}','{end}')
                            WHERE relfilenode = pg_relation_filenode('idx') AND
                            position(decode('{marker}','hex') in
                                coalesce(block_data,''::bytea) ||
                                coalesce(block_fpi_data,''::bytea)) > 0"""),
                            "0",
                        )
                else:
                    local = logged
                    self.assertGreater(local, 0)
                db.sql("DROP TABLE docs")


if __name__ == "__main__":
    unittest.main()
