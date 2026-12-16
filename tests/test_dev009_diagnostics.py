"""Deterministic evidence validation tests; no timing threshold in smoke."""
import unittest
from scripts.run_dev009_diagnostics import (
    LOSS, REFERENCE_SEED, assess, parse_metrics, requested_events, summarize_memory_windows,
)


def fixture():
    metrics = {key: "0" for key in LOSS}
    metrics.update({key: "5000" for key in (
        "requested_events", "events_offered", "events_accepted", "session_accepted_events",
        "events_delivered", "trace_history_admitted", "latency_samples", "publication_latency_samples",
    )})
    metrics.update(
        measurement="paced_capture_session_trace_history", build_profile="optimized", workload="legacy",
        sources="4", target_events_per_second="5000", duration_ms="1000",
        receiver_queue_batches="256", checksum_matches="true",
        accepted_checksum="0x1", delivered_checksum="0x1", sequence_gaps_match_known_loss="true",
        trace_history_retained="100", trace_history_evicted="4900",
        shared_batch_budget_peak_bytes="100", shared_batch_budget_bytes="200",
        publication_latency_boundary="submit_entry_to_session_batch_fanout_complete",
        publication_latency_p99_upper_bound_us="2000", submission_elapsed_seconds="1.0",
    )
    metrics.update({f"source_{source}_receiver_peak_pending_batches": "10" for source in range(1, 5)})
    return metrics


class EvidenceTests(unittest.TestCase):
    def test_complete_report(self):
        self.assertEqual(assess(fixture(), 5000, 1000, 256, True), [])

    def test_duplicate_and_malformed_output(self):
        for output in ("a=1\na=2", "not a metric"):
            with self.subTest(output=output), self.assertRaises(ValueError):
                parse_metrics(output)
        self.assertEqual(parse_metrics("a=1\nb=two"), {"a": "1", "b": "two"})

    def test_known_loss_and_missing_metric_fail(self):
        data = fixture()
        data["receiver_overflow_events"] = "1"
        self.assertIn("receiver_overflow_events", assess(data, 5000, 1000, 256, False))
        del data["publication_latency_samples"]
        self.assertTrue(any("Missing or invalid evidence" in item for item in assess(data, 5000, 1000, 256, False)))

    def test_budget_and_history_accounting(self):
        data = fixture()
        data["shared_batch_budget_peak_bytes"] = "201"
        data["trace_history_evicted"] = "4899"
        data["source_1_receiver_peak_pending_batches"] = "257"
        errors = assess(data, 5000, 1000, 256, False)
        self.assertIn("batch ceiling", errors)
        self.assertIn("history accounting", errors)
        self.assertIn("source_1_receiver_peak_pending_batches", errors)

    def test_smoke_does_not_gate_timing(self):
        data = fixture()
        data["submission_elapsed_seconds"] = "1.1"
        data["publication_latency_p99_upper_bound_us"] = "6000"
        self.assertEqual(assess(data, 5000, 1000, 256, False), [])
        errors = assess(data, 5000, 1000, 256, True)
        self.assertIn("actual offered rate below requested rate", errors)
        self.assertIn("publication p99 diagnostic target", errors)

    def test_overflow_is_not_upper_bound(self):
        data = fixture()
        del data["publication_latency_p99_upper_bound_us"]
        data["publication_latency_p99_at_least_us"] = "10000"
        self.assertEqual(assess(data, 5000, 1000, 256, False), [])
        self.assertTrue(assess(data, 5000, 1000, 256, True))

    def test_reference_fixture_metadata_is_required(self):
        data = fixture()
        data.update(workload="reference", fixture_seed=str(REFERENCE_SEED), fixture_key_space="1024",
                    fixture_verified_distinct_keys="1024", fixture_verified_classic_frames="2500",
                    fixture_verified_fd_frames="2500")
        self.assertEqual(assess(data, 5000, 1000, 256, False, "reference"), [])
        data["fixture_key_space"] = "8"
        data["fixture_verified_distinct_keys"] = "1023"
        data["fixture_verified_classic_frames"] = "2499"
        errors = assess(data, 5000, 1000, 256, False, "reference")
        self.assertIn("fixture key space", errors)
        self.assertIn("verified distinct keys", errors)
        self.assertIn("verified frame mix", errors)

    def test_burst_report_checks_counts_and_measured_window(self):
        data = fixture()
        data.update(workload="burst", fixture_seed=str(REFERENCE_SEED), fixture_key_space="1024",
                    fixture_verified_distinct_keys="1024", fixture_verified_classic_frames="5000",
                    fixture_verified_fd_frames="5000",
                    burst_period_ms="60000", burst_duration_ms="1000",
                    burst_target_events_per_second="10000", burst_events_offered="10000",
                    burst_full_windows="1", burst_window_max_elapsed_ns="1000000000",
                    burst_cycle_max_elapsed_ns="0")
        for key in ("requested_events", "events_offered", "events_accepted", "session_accepted_events",
                    "events_delivered", "trace_history_admitted", "latency_samples", "publication_latency_samples"):
            data[key] = "10000"
        data["trace_history_evicted"] = "9900"
        self.assertEqual(assess(data, 5000, 1000, 256, True, "burst"), [])
        data["burst_window_max_elapsed_ns"] = "1000000001"
        self.assertEqual(assess(data, 5000, 1000, 256, False, "burst"), [])
        self.assertIn("actual burst window exceeded one second",
                      assess(data, 5000, 1000, 256, True, "burst"))
        data["burst_events_offered"] = "9999"
        self.assertIn("burst offered", assess(data, 5000, 1000, 256, False, "burst"))

    def test_burst_count_includes_partial_final_window(self):
        self.assertEqual(requested_events(50000, 1800000, "burst"), 91500000)
        self.assertEqual(requested_events(50000, 60500, "burst"), 3100000)
        self.assertEqual(requested_events(50000, 1800000, "reference"), 90000000)

    def test_memory_windows_report_signed_median_growth(self):
        samples = [(299.9, 999), (300.0, 100), (450.0, 120), (599.75, 110),
                   (600.0, 999), (1500.0, 80), (1650.0, 90), (1799.75, 100),
                   (1800.0, 999)]
        report = summarize_memory_windows(samples)
        self.assertEqual(report["early"]["samples"], 3)
        self.assertEqual(report["late"]["samples"], 3)
        self.assertEqual(report["early"]["median_rss_bytes"], 110)
        self.assertEqual(report["late"]["median_rss_bytes"], 90)
        self.assertEqual(report["sampled_median_growth_bytes"], -20)

    def test_memory_windows_do_not_infer_growth_from_incomplete_samples(self):
        for samples in ([], [(300.0, 100), (599.75, 100)],
                        [(300.0, 100), (599.75, 100), (1650.0, 150)]):
            with self.subTest(samples=samples):
                report = summarize_memory_windows(samples)
                self.assertIsNone(report["sampled_median_growth_bytes"])
                self.assertFalse(report["late"]["edge_coverage"])

    def test_nonfinite_and_negative_metrics(self):
        data = fixture()
        data["submission_elapsed_seconds"] = "nan"
        self.assertIn("valid submission elapsed", assess(data, 5000, 1000, 256, False))
        data["receiver_overflow_events"] = "-1"
        self.assertTrue(any("Negative metric" in item for item in assess(data, 5000, 1000, 256, False)))


if __name__ == "__main__":
    unittest.main()
