"""Check PostgreSQL data mounts without changing benchmark resources or other services."""

import copy
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("configure_benchmark_compose.sh")
FIXTURE = {
    "name": "vector-benchmark",
    "services": {
        "paradedb": {
            "image": "paradedb-source:ci",
            "environment": {"POSTGRES_DB": "benchmark"},
            "volumes": [
                {
                    "type": "bind",
                    "source": "/runner/heap",
                    "target": "/var/lib/postgresql/18/docker",
                },
                {
                    "type": "bind",
                    "source": "/runner/backups",
                    "target": "/backups",
                    "read_only": True,
                },
            ],
            "command": ["postgres", "-c", "shared_preload_libraries=pg_search,pg_cron"],
            "cpuset": "0-7",
            "mem_limit": "32g",
        },
        "vectorchord": {
            "image": "vectorchord:pg18",
            "volumes": [
                {
                    "type": "volume",
                    "source": "comparison",
                    "target": "/var/lib/postgresql/18/docker",
                }
            ],
        },
    },
    "volumes": {"comparison": {"name": "vector-benchmark_comparison"}},
}


def configure(major, fixture=None, docker_fails=False, script=SCRIPT):
    """Execute the shell helper against a resolved Compose fixture."""
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        fixture_path = root / "compose.json"
        fixture_path.write_text(json.dumps(FIXTURE if fixture is None else fixture))
        docker = root / "docker"
        docker.write_text(
            "#!/usr/bin/env python3\n"
            "import os, pathlib, sys\n"
            "assert sys.argv[1:] == ['compose', 'config', '--format', 'json']\n"
            "if os.environ['DOCKER_FAILS'] == 'true': sys.exit(1)\n"
            "print(pathlib.Path(os.environ['COMPOSE_FIXTURE']).read_text())\n"
        )
        docker.chmod(0o755)
        output = root / "result.json"
        result = subprocess.run(
            ["bash", str(script), str(major), str(output)],
            env=os.environ
            | {
                "PATH": str(root) + os.pathsep + os.environ["PATH"],
                "COMPOSE_FIXTURE": str(fixture_path),
                "DOCKER_FAILS": str(docker_fails).lower(),
            },
            check=False,
            capture_output=True,
            text=True,
        )
        value = json.loads(output.read_text()) if result.returncode == 0 else None
        return result, value


class ConfigureBenchmarkComposeTest(unittest.TestCase):
    """Exercise the helper with isolated Docker output."""

    def test_pg19_retargets_heap_without_changing_other_settings(self):
        """Adapting a heap must preserve resources and other services."""
        result, value = configure(19)
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = copy.deepcopy(FIXTURE)
        database = expected["services"]["paradedb"]
        database["environment"]["PGDATA"] = "/var/lib/postgresql/19/docker"
        database["volumes"][0]["target"] = "/var/lib/postgresql/19/docker"
        self.assertEqual(value, expected)

    def test_pg18_comparison_retains_its_heap_mount(self):
        """The unsupported comparator still needs its existing PG18 data."""
        result, value = configure(18)
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = copy.deepcopy(FIXTURE)
        expected["services"]["paradedb"]["environment"]["PGDATA"] = (
            "/var/lib/postgresql/18/docker"
        )
        self.assertEqual(value, expected)

    def test_legacy_named_data_volume_uses_pg19_target(self):
        """Retarget the mount without replacing its named volume."""
        fixture = copy.deepcopy(FIXTURE)
        fixture["services"]["paradedb"]["volumes"][0] = {
            "type": "volume",
            "source": "benchmark_heap",
            "target": "/var/lib/postgresql/data",
        }
        result, value = configure(19, fixture)
        self.assertEqual(result.returncode, 0, result.stderr)
        volume = value["services"]["paradedb"]["volumes"][0]
        self.assertEqual(volume["target"], "/var/lib/postgresql/19/docker")
        self.assertEqual(volume["source"], "benchmark_heap")

    def test_parent_mount_is_preserved(self):
        """A mount covering every major already contains the selected PGDATA."""
        fixture = copy.deepcopy(FIXTURE)
        fixture["services"]["paradedb"]["volumes"][0]["target"] = "/var/lib/postgresql"
        result, value = configure(19, fixture)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            value["services"]["paradedb"]["volumes"],
            fixture["services"]["paradedb"]["volumes"],
        )

    def test_invalid_major_is_rejected(self):
        """Malformed metadata must not produce a usable configuration."""
        for major in ("", "19beta", "19/other"):
            with self.subTest(major=major):
                result, value = configure(major)
                self.assertNotEqual(result.returncode, 0)
                self.assertIsNone(value)

    def test_compose_failure_is_not_accepted(self):
        """Failure to resolve the original file must stop the caller."""
        result, value = configure(19, docker_fails=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIsNone(value)


if __name__ == "__main__":
    unittest.main()
