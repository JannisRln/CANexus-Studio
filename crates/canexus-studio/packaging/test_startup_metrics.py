"""Deterministic metric and input-validation regressions; no display required."""

import unittest

from startup_metrics import cpu_ticks, host_cpu_percent, summarize


class StartupMetricsTests(unittest.TestCase):
    def test_linux_stat_includes_only_own_user_and_system_ticks(self):
        # Field 2 can contain spaces and closing parentheses. Child times are excluded.
        self.assertEqual(cpu_ticks("123 (name ) with spaces) S 1 2 3 4 5 6 7 8 9 10 41 59 999 999"), 100)

    def test_malformed_process_stat_rejected(self):
        for value in ("", "123 (name) S 1", "123 (name) S 1 2 3 4 5 6 7 8 9 10 -1 1"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                cpu_ticks(value)

    def test_cpu_normalizes_by_wall_time_and_logical_cpu_count(self):
        self.assertAlmostEqual(host_cpu_percent(100, 300, 100, 10, 4), 5.0)
        self.assertEqual(host_cpu_percent(100, 100, 100, 10, 4), 0.0)

    def test_invalid_cpu_evidence_rejected(self):
        for values in ((100, 99, 100, 10, 4), (0, 1, 0, 10, 4),
                       (0, 1, 100, 0, 4), (0, 1, 100, float("nan"), 4),
                       (0, 1, 100, 10, 0), (-1, 1, 100, 10, 4)):
            with self.subTest(values=values), self.assertRaises(ValueError):
                host_cpu_percent(*values)

    def test_nearest_rank_p95_and_sample_count(self):
        self.assertEqual(summarize(range(20, 0, -1)),
                         {"count": 20, "median": 10.5, "min": 1, "max": 20, "p95": 19})
        self.assertEqual(summarize([9])["p95"], 9)
        self.assertEqual(summarize([1, 2, 3])["p95"], 3)

    def test_missing_and_nonfinite_samples_rejected(self):
        for values in ([], [float("nan")], [float("inf")]):
            with self.subTest(values=values), self.assertRaises(ValueError):
                summarize(values)


if __name__ == "__main__":
    unittest.main()
