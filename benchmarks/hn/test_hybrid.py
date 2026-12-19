"""Regression checks for the HN hybrid workload."""

import unittest
from unittest.mock import MagicMock

from benchmarks.hn.hybrid import NEIGHBORS, RRF_K, WORKLOAD, calibrate, queries
from benchmarks.hn.prepare import ASSETS


class HybridTest(unittest.TestCase):
    """Check matched queries and recall gates."""

    def test_same_filter_and_fusion(self):
        """Both engines must use the published time cutoff and candidate depth."""
        published = (ASSETS / "queries" / f"{WORKLOAD}.sql").read_text()
        predicate = next(
            line for line in published.splitlines() if line.startswith("WHERE")
        ).split(" AND ")[1]
        for engine in ("paradedb", "postgres"):
            vector, hybrid = queries(engine)
            self.assertIn(vector, hybrid)
            self.assertEqual(hybrid.count(predicate), 2)
            self.assertEqual(hybrid.count(f"LIMIT {NEIGHBORS}"), 3)
            self.assertIn(f"sum(1.0 / ({RRF_K} + position))", hybrid)
            self.assertIn("$2", hybrid)
            self.assertIn("emb <=> $1", vector)

    def test_short_or_inaccurate_results_cannot_pass(self):
        """Only the final probe reaches the target."""
        conn = MagicMock()
        rows = [(str(i),) for i in range(NEIGHBORS)]
        truth = [{row[0] for row in rows}]
        conn.execute.return_value.fetchall.side_effect = [
            rows[:-1],
            [("wrong",), *rows[1:]],
            rows,
        ]
        probes = [1, 2, 3]
        attempts = calibrate(conn, "SELECT $1", [("vector", truth[0])], "probe", probes)
        self.assertEqual(attempts[-1]["probe"], probes[-1])
        self.assertFalse(attempts[0]["complete"])
        self.assertEqual(attempts[-1]["recall"], 1)

    def test_unreachable_target(self):
        """Do not time an engine that misses the target."""
        conn = MagicMock()
        conn.execute.return_value.fetchall.return_value = []
        with self.assertRaisesRegex(ValueError, "failed recall"):
            calibrate(conn, "SELECT $1", [("vector", set())], "probe", [1])
