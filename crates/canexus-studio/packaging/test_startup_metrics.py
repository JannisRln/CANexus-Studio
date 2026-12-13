"""Deterministic metric and input-validation regressions; no display required."""

import hashlib
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import measure_startup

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


class StartupHarnessTests(unittest.TestCase):
    def test_only_sampled_process_accessibility_tree_is_selected(self):
        def node(pid, children=()):
            return SimpleNamespace(
                get_process_id=lambda: pid,
                get_child_count=lambda: len(children),
                get_child_at_index=lambda index: children[index],
            )

        own_control = node(42)
        own = node(42, [own_control])
        other = node(99, [node(99)])
        desktop = node(0, [other, own])
        atspi = SimpleNamespace(get_desktop=lambda _: desktop)
        glib = SimpleNamespace(Error=RuntimeError)
        with patch.object(measure_startup, "Atspi", atspi, create=True), \
                patch.object(measure_startup, "GLib", glib, create=True):
            self.assertEqual(measure_startup.nodes(42), [own, own_control])
            self.assertEqual(measure_startup.nodes(100), [])

    def test_default_idle_rss_does_not_invent_cpu_measurement(self):
        with patch.object(measure_startup, "process_rss_kib", return_value=100), \
                patch.object(measure_startup, "process_cpu_ticks") as ticks:
            self.assertEqual(measure_startup.sample_idle(42, 0), {
                "rss_idle_end_kib": 100, "rss_idle_max_kib": 100,
            })
            ticks.assert_not_called()

    def test_idle_uses_observed_wall_time_and_peak_rss(self):
        clock = SimpleNamespace(now=0.0)

        def sleep(seconds):
            clock.now += seconds

        fake_time = SimpleNamespace(monotonic=lambda: clock.now, sleep=sleep)
        settings = {"SC_CLK_TCK": 100, "SC_NPROCESSORS_ONLN": 4}
        with patch.object(measure_startup, "time", fake_time), \
                patch.object(measure_startup.os, "sysconf", settings.__getitem__, create=True), \
                patch.object(measure_startup, "process_cpu_ticks", side_effect=[200, 220]), \
                patch.object(measure_startup, "process_rss_kib", side_effect=[100, 120, 110]):
            result = measure_startup.sample_idle(42, 2)
        self.assertEqual(result["idle_elapsed_seconds"], 2)
        self.assertEqual(result["idle_host_cpu_percent"], 2.5)
        self.assertEqual(result["rss_idle_end_kib"], 110)
        self.assertEqual(result["rss_idle_max_kib"], 120)

    def test_manifest_binds_binary_bytes_and_diagnostic_scope(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "fixture"
            binary.write_bytes(b"fixture")
            args = SimpleNamespace(binary=binary, runs=20, settle_seconds=2.0,
                                   idle_seconds=0.0, capture_seconds=2.5, timeout=15.0)
            with patch.object(measure_startup.os, "sysconf", return_value=4, create=True):
                manifest = measure_startup.evidence_manifest(args)
        self.assertEqual(manifest["binary_sha256"], hashlib.sha256(b"fixture").hexdigest())
        self.assertEqual(manifest["runs"], 20)
        self.assertIn("shared", manifest["cache_policy"])
        self.assertEqual(manifest["renderer_request"], "LIBGL_ALWAYS_SOFTWARE=1")


if __name__ == "__main__":
    unittest.main()
