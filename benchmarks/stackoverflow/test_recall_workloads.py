"""Tests for matching Stack Overflow benchmark names to recall fixtures."""

import unittest

from recall_workloads import recall_queries


class RecallWorkloadsTest(unittest.TestCase):
    """Fixture stems must be safe while benchmark names keep their SQL directory names."""

    def test_decimal_selectivity_variants(self):
        """Keep the decimal benchmark name when selecting normalized fixture stems."""
        name = "join_top_k_vector_chunked_00.5pct_uuid"
        stem = "join_top_k_vector_chunked_00p5pct_uuid"
        queries = recall_queries(
            {f"{name} - {variant}" for variant in ("default", "lazy_topk", "rank_join")}
        )

        self.assertEqual(set(queries), {stem, f"{stem}_lazy_topk", f"{stem}_rank_join"})
        self.assertEqual(queries[stem].name, f"{name} - default")
        self.assertEqual(queries[stem].k, 100)
