# Copyright (c) 2026 ParadeDB, Inc.
# SPDX-License-Identifier: AGPL-3.0

"""Measure disposable PostgreSQL clusters. Pass --live explicitly to write to AWS."""

import argparse
import json
import os
import statistics
import threading
import time
import uuid

from cluster import Cluster
from test_segments import BUDGET, QUERY
from test_storage import PAYLOAD_ROWS

DISK_SAMPLE_SECONDS = 0.01
SAMPLES = 20
EXPECTED = "1\n2\n3\n4"


def connect_live(db):
    """Use an isolated prefix in the explicitly supplied live test bucket."""
    profile = json.loads(os.environ["PARADEDB_TEST_S3_PROFILE"])
    if set(profile) != {"region", "bucket", "prefix"} or not profile["prefix"].strip(
        "/"
    ):
        raise ValueError("Set a dedicated region, bucket and nonempty prefix")
    profile["prefix"] += "/" + uuid.uuid4().hex
    settings = json.dumps({"test": profile})
    if "'" in settings or "\\" in settings:
        raise ValueError("Invalid profile value")
    db.ctl("stop", "-m", "fast")
    with (db.data / "postgresql.conf").open("a") as conf:
        conf.write(f"paradedb.s3_profiles = '{settings}'\n")
    for key in (
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_EC2_METADATA_DISABLED",
    ):
        db.env.pop(key, None)
        if key in os.environ:
            db.env[key] = os.environ[key]
    db.ctl("start")
    return profile["prefix"]


def plan(db):
    """Require an indexed category filter and return the measured scan."""
    output = json.loads(db.sql("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) " + QUERY))[0]
    nodes = [output["Plan"]]
    while nodes:
        node = nodes.pop()
        if "Tantivy Query" in node and "category" in json.dumps(node["Tantivy Query"]):
            return {"execution_ms": output["Execution Time"], "scan": node}
        nodes.extend(node.get("Plans", []))
    raise AssertionError(f"category filter was not pushed down in {output}")


def sample_disk(db, result, stop):
    """Track peak scratch and cache file sizes until the workload ends."""
    result["disk_sample_seconds"] = DISK_SAMPLE_SECONDS
    scratch = db.data / "base" / "pgsql_tmp"
    while True:
        for name, directory in [
            ("peak_temp_bytes", scratch),
            ("peak_cache_file_bytes", db.cache),
        ]:
            size = 0
            for path in directory.rglob("*"):
                try:
                    if path.is_file():
                        size += path.stat().st_size
                except FileNotFoundError:
                    continue
            result[name] = max(size, result.get(name, 0))
        if stop.wait(DISK_SAMPLE_SECONDS):
            return


def measure(mode, live):
    """Run the same insert, search, and VACUUM workload for one storage mode."""
    remote = mode != "local"
    with Cluster(BUDGET if mode == "cached" else "0") as db:
        result = {"mode": mode, "endpoint": "AWS" if live else "fixture"}
        if remote and live:
            result["retained_prefix"] = connect_live(db)
        stop = threading.Event()
        sampler = threading.Thread(target=sample_disk, args=(db, result, stop))
        sampler.start()
        db.callback(sampler.join)
        db.callback(stop.set)
        db.sql("CREATE EXTENSION pg_walinspect")
        db.create(remote=remote)
        db.sql("CHECKPOINT")
        start = db.sql("SELECT pg_current_wal_insert_lsn()")
        begin = time.monotonic()
        db.insert(1, PAYLOAD_ROWS)
        result["insert_seconds"] = time.monotonic() - begin
        result["index_wal_block_bytes"] = int(
            db.sql(f"""
            SELECT coalesce(sum(block_data_length+block_fpi_length),0)
            FROM pg_get_wal_block_info('{start}', pg_current_wal_flush_lsn())
            WHERE relfilenode=pg_relation_filenode('idx')""")
        )
        result["first"] = plan(db)
        result["repeat"] = plan(db)
        times = []
        for _ in range(SAMPLES):
            begin = time.monotonic()
            if db.sql(QUERY) != EXPECTED:
                raise AssertionError("wrong result")
            times.append(1000 * (time.monotonic() - begin))
        result["client_ms_p50"] = statistics.median(times)
        result["client_ms_p95"] = statistics.quantiles(times, n=20, method="inclusive")[
            -1
        ]
        result["cache_file_bytes"] = sum(f.stat().st_size for f in db.cache.iterdir())
        result["segments"] = int(db.sql("SELECT count(*) FROM pdb.index_info('idx')"))
        result["merges_running"] = int(
            db.sql("SELECT count(*) FROM pdb.merge_info('idx')")
        )
        db.sql("DELETE FROM docs WHERE id%5=0")
        begin = time.monotonic()
        db.sql("VACUUM (INDEX_CLEANUP ON) docs")
        result["vacuum_seconds"] = time.monotonic() - begin
        if int(db.count()) != PAYLOAD_ROWS - PAYLOAD_ROWS // 5:
            raise AssertionError("wrong result after VACUUM")
        result["local_index_bytes"] = int(db.sql("SELECT pg_relation_size('idx')"))
        if remote:
            result["inventory"] = json.loads(
                db.sql("SELECT to_json(s) FROM pdb.s3_storage('test') s")
            )
        return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true")
    args = parser.parse_args()
    for mode_name in ("local", "disabled", "cached"):
        print(json.dumps(measure(mode_name, args.live)), flush=True)
