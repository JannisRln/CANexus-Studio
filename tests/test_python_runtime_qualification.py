"""DEV-042 runtime probe, harness and opt-in GC regression tests."""
import ast
import copy
import gc
import importlib.util
import json
import subprocess
import sys
import time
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


def sdk_namespace():
    # Load the actual SDK callback declarations without executing the worker's
    # bootstrap (which redirects stdout and opens authenticated IPC).
    source = WORKER.with_name("worker.py")
    tree = ast.parse(source.read_text(encoding="utf-8"), filename=str(source))
    names = {"ScriptApiError", "_channel_params", "_wait_timeout",
             "_event_timeout", "_byte_budget", "run", "run_can_batches",
             "poll_can", "signal_key", "_signal_keys", "_signal_page_params",
             "poll_signals", "wait_signals", "SignalCache"}
    declarations = [node for node in tree.body
                    if isinstance(node, (ast.FunctionDef, ast.ClassDef))
                    and node.name in names]
    namespace = {"_MAX_RESPONSE": 65536, "_event_wait_format": "lease_v1",
                 "time": time, "copy": copy}
    exec(compile(ast.Module(body=declarations, type_ignores=[]),
                 str(source), "exec"), namespace)
    return namespace


class CallbackCancellationTests(unittest.TestCase):
    def dispatch(self, typed, *, stop_stage):
        namespace = sdk_namespace()
        if typed:
            class Batch:
                overflow_events = 3

                def __len__(self):
                    return 1

            page = Batch()
        else:
            page = {"overflow_events": 3, "frames": [{"can_id": 0x123}]}
        calls = []
        stopped = False

        def wait(*args, **kwargs):
            nonlocal stopped
            calls.append("wait")
            if stop_stage == "wait":
                stopped = True
            return page

        def on_loss(count):
            nonlocal stopped
            calls.append(("loss", count))
            if stop_stage == "loss":
                stopped = True

        def on_batch(batch):
            nonlocal stopped
            self.assertIs(batch, page)
            calls.append("batch")
            stopped = True

        if typed:
            namespace["wait_can_buffer"] = wait
            namespace["run_can_batches"](
                on_batch, on_loss=on_loss, stop=lambda: stopped)
        else:
            namespace["wait_can"] = wait
            namespace["run"](
                on_batch=on_batch, on_loss=on_loss, stop=lambda: stopped)
        return calls

    def test_stop_during_wait_suppresses_all_callbacks(self):
        for typed in (False, True):
            with self.subTest(typed=typed):
                self.assertEqual(self.dispatch(typed, stop_stage="wait"), ["wait"])

    def test_stop_in_loss_callback_suppresses_batch(self):
        for typed in (False, True):
            with self.subTest(typed=typed):
                self.assertEqual(self.dispatch(typed, stop_stage="loss"),
                                 ["wait", ("loss", 3)])

    def test_running_dispatch_keeps_loss_before_batch(self):
        for typed in (False, True):
            with self.subTest(typed=typed):
                self.assertEqual(self.dispatch(typed, stop_stage="batch"),
                                 ["wait", ("loss", 3), "batch"])


class SnapshotBudgetTests(unittest.TestCase):
    def setUp(self):
        self.sdk = sdk_namespace()
        self.page = {"generation": 1, "overflow_events": 0,
                     "pending_events": 0, "frames": []}
        self.wire = mock.Mock()
        self.wire.call.return_value = self.page
        self.sdk["_data"] = self.wire

    def test_explicit_and_default_raw_snapshot_budget(self):
        poll = self.sdk["poll_can"]
        self.assertIs(poll(channel="body", max_bytes=2560), self.page)
        self.wire.call.assert_called_once_with(
            "poll_can", {"limit": 32, "channel": "body", "max_bytes": 2560})
        self.wire.reset_mock()
        poll()
        self.wire.call.assert_called_once_with(
            "poll_can", {"limit": 32, "max_bytes": 65536})

    def test_selected_signal_snapshot_and_cache_budget(self):
        key = self.sdk["signal_key"](291, "Speed")
        params = {"limit": 4, "channel": "powertrain", "max_bytes": 16384,
                  "signals": [{"can_id": 291, "extended": False, "name": "Speed"}]}
        poll = self.sdk["poll_signals"]
        self.assertIs(poll(signals=[key], channel="powertrain", max_bytes=16384),
                      self.page)
        self.wire.call.assert_called_once_with("poll_signals", params)
        self.wire.reset_mock()
        cache = self.sdk["SignalCache"]([key], channel="powertrain")
        self.assertIs(cache.refresh(max_bytes=16384), self.page)
        self.wire.call.assert_called_once_with("poll_signals", params)
        self.wire.reset_mock()
        self.assertIs(cache.refresh(timeout_ms=20, max_bytes=16384), self.page)
        self.wire.call.assert_called_once_with(
            "wait_signals", {**params, "timeout_ms": 20})

    def test_invalid_budget_rejected_without_ipc_or_cache_change(self):
        key = self.sdk["signal_key"](291, "Speed")
        cache = self.sdk["SignalCache"]([key])
        for method, minimum in ((self.sdk["poll_can"], 2560),
                                (self.sdk["poll_signals"], 16384),
                                (cache.refresh, 16384)):
            for value in (minimum - 1, 65537, True, 16384.0):
                with self.subTest(method=method.__name__, value=value):
                    with self.assertRaises(ValueError):
                        method(max_bytes=value)
        self.wire.call.assert_not_called()
        self.assertIsNone(cache.generation)
        self.assertIsNone(cache.last_poll_error)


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
