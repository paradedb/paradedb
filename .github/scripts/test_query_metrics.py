"""Exercise the query publisher up to the shared benchmark action, offline."""

import json
import statistics
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import yaml  # pylint: disable=import-error

ACTIONS = Path(__file__).resolve().parents[1] / "actions"
PRODUCER = yaml.safe_load(
    (ACTIONS / "benchmark-queries/action.yml").read_text(encoding="utf-8")
)
PUBLISHER = yaml.safe_load(
    (ACTIONS / "publish-queries-results/action.yml").read_text(encoding="utf-8")
)
STEPS = PUBLISHER["runs"]["steps"]
INPUTS = {
    "source_directory": "source",
    "dataset": "stackoverflow",
    "index": "bm25",
    "size": "20m",
}
BASELINE_MS = 176
SAMPLES = [187] * 9 + [790]
SQL = "SELECT '; p50=900; timed_out=true; query=other'"
HOT = {
    "name": "join_aggregate_topk_count_high_selectivity - hash_partitioned",
    "unit": "mean ms",
    "value": statistics.mean(SAMPLES),
    "range": "±136.408 ms",
    "extra": (
        f"cold_query_ms=860.000; n=10; p50={statistics.median(SAMPLES):.3f}; "
        f"p95=518.650; p99=735.730; query={SQL}"
    ),
}
INDEX = {"name": "idx index size", "unit": "MB", "value": 125, "extra": "segments=8"}


def resolve(path):
    """Substitute the query action's inputs in a file path."""
    for key, value in INPUTS.items():
        path = path.replace("${{ inputs." + key + " }}", value)
    return path


class QueryMetricsTests(unittest.TestCase):
    """Verify the actual file handed to the alert action and the PR summary."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()  # pylint: disable=consider-using-with
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "_benchmark_publish").mkdir()
        self.source = (
            self.root / "source/benchmarks/results_stackoverflow_bm25_20m.json"
        )
        self.source.parent.mkdir(parents=True)

    def publish(self, rows):
        """Run the local preparation steps and stop before any GitHub calls."""
        original = json.dumps(rows)
        self.source.write_text(original, encoding="utf-8")
        for step in STEPS:
            if step.get("id") == "metrics":
                self.assertEqual(
                    step["with"]["alert_threshold"], "${{ inputs.alert_threshold }}"
                )
                output = self.root / resolve(step["with"]["metrics_file"])
                self.assertEqual(self.source.read_text(encoding="utf-8"), original)
                return json.loads(output.read_text(encoding="utf-8"))
            self.assertEqual(step["shell"], "python3 {0}")
            subprocess.run(
                [sys.executable, "-c", step["run"]],
                env={k: resolve(v) for k, v in step["env"].items()},
                cwd=self.root,
                check=True,
            )
        self.fail("Missing metrics step")

    def test_outlier_and_sustained_slowdown(self):
        """One spike should not cross the existing threshold, a real regression should."""
        threshold = PRODUCER["inputs"]["alert_threshold"]["default"]
        self.assertEqual(threshold, "115%")
        self.assertEqual(PUBLISHER["inputs"]["alert_threshold"]["default"], threshold)
        limit = BASELINE_MS * int(threshold.removesuffix("%")) / 100
        self.assertGreater(HOT["value"], limit)
        slow = dict(
            HOT,
            name="slow",
            value=220,
            range="±0.000 ms",
            extra="cold_query_ms=280; n=10; p50=220; p95=220; p99=220; query=SELECT 1",
        )
        low_outlier = dict(
            slow,
            name="slow with one fast sample",
            value=statistics.mean([220] * 9 + [20]),
            range="±45.243 ms",
        )
        current, regression, masked = self.publish([HOT, slow, low_outlier])
        self.assertLess(current["value"], limit)
        self.assertEqual(current["value"], 187)
        self.assertEqual(current["unit"], "median ms")
        self.assertEqual(current["name"], HOT["name"])
        self.assertFalse(current.get("range"))
        metadata, sql = current["extra"].split("; query=", 1)
        self.assertEqual(sql, SQL)
        self.assertIn("mean_ms=247.3", metadata)
        self.assertIn("mean_ci95=±136.408 ms", metadata)
        self.assertGreater(regression["value"], limit)
        self.assertEqual(regression["unit"], "median ms")
        self.assertEqual(low_outlier["value"], 200)
        self.assertLess(low_outlier["value"], limit)
        self.assertEqual(masked["value"], 220)
        self.assertGreater(masked["value"], limit)
        self.assertEqual(masked["unit"], "median ms")

    def test_exclusions(self):
        """Keep timeouts, cold samples, index builds, sweeps and older artifacts unchanged."""
        rows = [
            dict(
                HOT,
                value=10.1234,
                range="",
                extra="cold_query_ms=20; n=1; p50=10.123; query=SELECT 1",
            ),
            dict(HOT, name="query (cold)"),
            dict(HOT, value=60000, range="timed out"),
            dict(
                HOT, extra=HOT["extra"].replace("query=", "timed_out=true; query=", 1)
            ),
            INDEX,
            dict(HOT, name="idx build time", unit="min"),
            dict(
                HOT,
                name="knn@r90",
                range="93% recall, max_probe=2",
                extra="n=10, p50=3 ms",
            ),
            dict(HOT, extra=f"cold_query_ms=220.000; n=10; query={SQL}"),
            dict(HOT, extra=SQL),
        ]
        for count in ("", "n=0; ", "n=-1; ", "n=2.5; ", "n=bad; "):
            rows.append(dict(HOT, extra=HOT["extra"].replace("n=10; ", count)))
        for invalid in ("bad", "NaN", "inf", "-1", "0.000"):
            rows.append(dict(HOT, extra=HOT["extra"].replace("187.000", invalid)))
        self.assertEqual(self.publish(rows), rows)

    def test_issue_comment(self):
        """Show hot and cold queries together, even against a mean baseline."""
        cold = dict(HOT, name="query (cold)")
        entries = [
            {"commit": {"id": "base"}, "benches": [dict(HOT, value=BASELINE_MS)]},
            {"commit": {"id": "head"}, "benches": self.publish([HOT, cold, INDEX])},
        ]
        comparison = self.root / "comparison.js"
        comparison.write_text(
            "window.BENCHMARK_DATA = " + json.dumps({"entries": {"suite": entries}}),
            encoding="utf-8",
        )
        gh = self.root / "gh"
        gh.write_text("#!/bin/sh\n/bin/cat\n", encoding="utf-8")
        gh.chmod(0o755)
        summary = next(
            s for s in STEPS if s.get("if") == "github.event_name == 'issue_comment'"
        )
        body = subprocess.check_output(
            [sys.executable, "-c", summary["run"]],
            cwd=self.root,
            env={
                "PATH": str(self.root),
                "COMPARISON_FILE": str(comparison),
                "PR_NUMBER": "1",
                "GITHUB_REPOSITORY": "test/repo",
                "RUN_URL": "test",
            },
            text=True,
        )
        queries, indexes = body.split("<details><summary>Index build</summary>")
        self.assertIn("`187` median ms | `176` mean ms", queries)
        self.assertIn("`1.06`", queries)
        self.assertIn(cold["name"], queries)
        self.assertIn(INDEX["name"], indexes)


if __name__ == "__main__":
    unittest.main()
