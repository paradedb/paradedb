"""Check the Compose configuration used to mount restored benchmark heaps."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("configure_benchmark_compose.sh")


class BenchmarkComposeTest(unittest.TestCase):
    """Exercise the benchmark helper with Docker Compose."""

    def test_data_mount_matches_postgres_major(self):
        """Both majors must mount the heap at PGDATA and preserve the backup mount."""
        with tempfile.TemporaryDirectory() as directory:
            compose = Path(directory, "compose.yaml")
            output = Path(directory, "result.json")
            compose.write_text("""\
services:
  paradedb:
    image: postgres
    volumes:
      - heap:/var/lib/postgresql/18/docker
      - backups:/backups:ro
volumes:
  heap: {}
  backups: {}
""")
            for major in ("18", "19"):
                with self.subTest(major=major):
                    subprocess.run(
                        ["bash", SCRIPT, major, output],
                        env=os.environ | {"COMPOSE_FILE": str(compose)},
                        check=True,
                    )
                    service = json.loads(output.read_text(encoding="utf-8"))["services"]["paradedb"]
                    pgdata = f"/var/lib/postgresql/{major}/docker"
                    self.assertEqual(service["environment"]["PGDATA"], pgdata)
                    mounts = {v["source"]: v for v in service["volumes"]}
                    self.assertEqual(mounts["heap"]["target"], pgdata)
                    self.assertEqual(mounts["backups"]["target"], "/backups")
                    self.assertTrue(mounts["backups"]["read_only"])
