"""DEV-042 runtime probe, harness and opt-in GC regression tests."""
import gc
import importlib.util
import json
import subprocess
import sys
import types
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
HARNESS = ROOT / "scripts" / "benchmark_python_runtime.py"
WORKER = ROOT / "crates" / "canexus-core" / "src" / "script_engine" / "runtime_worker.py"


def load(path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class RuntimeQualificationTests(unittest.TestCase):
    def test_numeric_and_callback_equivalence(self):
        harness = load(HARNESS)
        self.assertEqual(harness.python_kernel([1, 2, 3]), 14)
        result = harness.callbacks(list(range(17)), 8, 3)
        self.assertEqual(result["individual"]["steady_state"]["count"], 3)
        self.assertEqual(result["batch"]["steady_state"]["count"], 3)
        with self.assertRaises(ValueError):
            harness.measure_kernel(lambda: 0, 1, 2)
        self.assertEqual(harness.summarize([1, 2, 3, 100])["p99_ns"], 100)

    def test_probe_reports_import_failure(self):
        harness = load(HARNESS)
        identity, errors = harness.identity(["canexus_nonexistent_fixture_package"])
        self.assertEqual(identity["implementation"], "cpython")
        self.assertTrue(identity["soabi"])
        self.assertIn("canexus_nonexistent_fixture_package", errors)
        self.assertNotIn("canexus_nonexistent_fixture_package", identity["packages"])

    def test_two_fresh_workers(self):
        process = subprocess.run(
            [sys.executable, "-I", "-B", str(HARNESS), "--python",
             "baseline=" + sys.executable, "--items", "257", "--repeats", "3",
             "--batch-size", "16", "--workers", "2", "--timeout", "30"],
            check=True, capture_output=True, timeout=90,
        )
        result = json.loads(process.stdout)
        self.assertFalse(result["capture_active"])
        self.assertFalse(result["recording_active"])
        workers = result["candidates"][0]["workers"]
        self.assertEqual(len(workers), 2)
        for worker in workers:
            self.assertIsNone(worker["activation_ns"])
            self.assertFalse(worker["diagnostics"])
            self.assertIsInstance(worker["cpu_ns"], int)
            self.assertGreaterEqual(worker["cpu_ns"], 0)
            self.assertGreater(worker["cpu_clock_resolution_ns"], 0)
            self.assertGreater(worker["memory"]["rss_bytes"], 0)
            self.assertEqual(worker["kernels"]["python"]["steady_state"]["count"], 3)

    def test_cpu_sample_below_clock_resolution_is_reported_without_invention(self):
        harness = load(HARNESS)
        args = types.SimpleNamespace(package=[], kernel=[], items=17,
                                     repeats=2, batch_size=8)
        with mock.patch.object(harness.time, "process_time_ns", return_value=123):
            worker = harness.child(args)
        self.assertEqual(worker["cpu_ns"], 0)
        self.assertGreater(worker["cpu_clock_resolution_ns"], 0)
        self.assertEqual(worker["kernels"]["python"]["steady_state"]["count"], 2)

    def test_gc_tuning_restored_after_exception(self):
        module = load(WORKER)
        sdk = types.ModuleType("canexus")
        old_module = sys.modules.get("canexus.runtime")
        module._install_runtime_support(sdk)
        original = gc.get_threshold()
        callbacks = list(gc.callbacks)
        try:
            with self.assertRaisesRegex(RuntimeError, "fixture"):
                with sdk.runtime.observe(gc_thresholds=(500, 7, 7)) as metrics:
                    self.assertEqual(gc.get_threshold(), (500, 7, 7))
                    gc.collect()
                    with self.assertRaisesRegex(RuntimeError, "already active"):
                        with sdk.runtime.observe():
                            pass
                    raise RuntimeError("fixture")
            self.assertEqual(gc.get_threshold(), original)
            self.assertEqual(gc.callbacks, callbacks)
            self.assertGreaterEqual(metrics["gc_collections"], 1)
            self.assertGreater(metrics["elapsed_ns"], 0)
            with sdk.runtime.observe():
                self.assertEqual(gc.get_threshold(), original)
            with self.assertRaises(ValueError):
                sdk.runtime.observe(gc_thresholds=(0, 7, 7))
        finally:
            gc.set_threshold(*original)
            if old_module is None:
                sys.modules.pop("canexus.runtime", None)
            else:
                sys.modules["canexus.runtime"] = old_module


if __name__ == "__main__":
    unittest.main()
