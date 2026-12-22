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
             "poll_signals", "wait_signals", "SignalCache", "_channel_set",
             "wait_can_any", "run_can_channels", "_EventRegistry", "_channel_signal_params"}
    declarations = [node for node in tree.body
                    if isinstance(node, (ast.FunctionDef, ast.ClassDef))
                    and node.name in names]
    namespace = {"_ERROR_HINTS": {}, "_MAX_RESPONSE": 65536, "_event_wait_format": "lease_v1",
                 "time": time, "copy": copy}
    exec(compile(ast.Module(body=declarations, type_ignores=[]),
                 str(source), "exec"), namespace)
    return namespace


class MultiChannelCallbackTests(unittest.TestCase):
    def test_multi_channel_callbacks_reject_async_or_deferred_execution(self):
        import inspect

        async def handler(*args):
            pass

        namespace = sdk_namespace()
        waiter = mock.Mock()
        namespace["wait_can_any"] = waiter
        for name in ("on_frame", "on_batch", "on_loss", "stop"):
            callbacks = {"on_frame": mock.Mock(), name: handler}
            with self.subTest(name=name), self.assertRaisesRegex(
                TypeError, "must be synchronous"
            ):
                namespace["run_can_channels"](["CAN1"], **callbacks)
        waiter.assert_not_called()

        class DeferredCallable:
            def __init__(self):
                self.result = None

            def __call__(self, *args):
                self.result = handler()
                return self.result

        callback = DeferredCallable()
        waiter.return_value = {
            "logical_channel": "CAN1", "next_start_index": 0,
            "overflow_events": 0, "frames": [{}],
        }
        with self.assertRaisesRegex(TypeError, "returned deferred execution"):
            namespace["run_can_channels"](["CAN1"], on_frame=callback)
        self.assertEqual(inspect.getcoroutinestate(callback.result), inspect.CORO_CLOSED)
        waiter.assert_called_once()

    def test_selected_dbc_channels_and_conservative_page_budget(self):
        namespace = sdk_namespace()
        data = mock.Mock()
        namespace["_data"] = data
        wait = namespace["wait_can_any"]
        selections = {"CAN2": [(291, False, "Speed")]}
        wait(["CAN1", "CAN2"], signals_by_channel=selections, max_bytes=16384)
        data.call.assert_called_once_with("wait_can_any", {
            "channels": ("CAN1", "CAN2"), "start_index": 0, "limit": 4,
            "timeout_ms": 1000, "max_bytes": 16384,
            "signals": [{"channel": "CAN2", "keys": [
                {"can_id": 291, "extended": False, "name": "Speed"}]}],
        })
        data.reset_mock()
        for kwargs in (
            {"signals_by_channel": {}},
            {"signals_by_channel": {"CAN3": [(291, False, "Speed")]}},
            {"signals_by_channel": selections, "limit": 5},
            {"signals_by_channel": selections, "max_bytes": 16383},
            {"signals_by_channel": {"CAN1": [(291, False, str(i)) for i in range(16)],
                                    "CAN2": [(291, False, "Speed")]}},
        ):
            with self.subTest(kwargs=kwargs), self.assertRaises(ValueError):
                wait(["CAN1", "CAN2"], **kwargs)
        data.call.assert_not_called()

    def test_mixed_raw_and_decoded_callback_order_and_signal_stop(self):
        namespace = sdk_namespace()
        namespace["wait_can_any"] = mock.Mock(side_effect=[
            {"logical_channel": "CAN1", "next_start_index": 1,
             "overflow_events": 0, "frames": [{"logical_channel": "CAN1"}]},
            {"logical_channel": "CAN2", "next_start_index": 0,
             "overflow_events": 3, "frames": [{"logical_channel": "CAN2",
                 "signals_omitted": 1, "signals": [{"name": "Speed", "physical": 42}]}]},
        ])
        calls = []
        namespace["run_can_channels"](
            ["CAN1", "CAN2"], signals_by_channel={"CAN2": [(291, False, "Speed")]},
            on_frame=lambda frame: calls.append(("frame", frame["logical_channel"])),
            on_loss=lambda channel, total: calls.append(("loss", channel, total)),
            on_signal_loss=lambda count, frame: calls.append(("omitted", count)),
            on_signal=lambda signal, frame: calls.append(("signal", signal["physical"])),
            stop=lambda: ("signal", 42) in calls,
        )
        self.assertEqual(calls, [
            ("frame", "CAN1"), ("loss", "CAN2", 3), ("omitted", 1), ("signal", 42),
        ])

    def test_request_validation_and_explicit_rotation(self):
        namespace = sdk_namespace()
        data = mock.Mock()
        namespace["_data"] = data
        wait = namespace["wait_can_any"]
        wait(["CAN1", "CAN2"], 3, start_index=1, timeout_ms=None, max_bytes=2560)
        data.call.assert_called_once_with("wait_can_any", {
            "channels": ("CAN1", "CAN2"), "start_index": 1, "limit": 3,
            "timeout_ms": 0, "max_bytes": 2560,
        })
        data.reset_mock()
        for channels in ([], ["CAN1", "CAN1"], [None], [""] * 9, "CAN1"):
            with self.subTest(channels=channels), self.assertRaises(ValueError):
                wait(channels)
        for kwargs in ({"start_index": 2}, {"start_index": True},
                       {"limit": 33}, {"max_bytes": 2559}, {"timeout_ms": 0}):
            with self.subTest(kwargs=kwargs), self.assertRaises(ValueError):
                wait(["CAN1", "CAN2"], **kwargs)
        data.call.assert_not_called()

    def test_callback_rotation_and_channel_local_loss(self):
        namespace = sdk_namespace()
        pages = [None]
        for channel, count, next_index in [
            ("CAN1", 2, 1), ("CAN2", 2, 0), ("CAN1", 2, 1), ("CAN2", 3, 0),
        ]:
            pages.append({
                "logical_channel": channel, "next_start_index": next_index,
                "overflow_events": count, "frames": [{"logical_channel": channel}],
            })
        waiter = mock.Mock(side_effect=pages)
        namespace["wait_can_any"] = waiter
        events = []
        frames = []

        def loss(channel, total):
            events.append(("loss", channel, total))

        def batch(page):
            events.append(("batch", page["logical_channel"]))

        def frame(value):
            frames.append(value["logical_channel"])
            events.append(("frame", value["logical_channel"]))

        namespace["run_can_channels"](
            ["CAN1", "CAN2"], on_loss=loss, on_batch=batch, on_frame=frame,
            stop=lambda: len(frames) == 4, stop_check_ms=20,
        )
        self.assertEqual(frames, ["CAN1", "CAN2", "CAN1", "CAN2"])
        self.assertEqual([call.kwargs["start_index"] for call in waiter.call_args_list],
                         [0, 0, 1, 0, 1])
        self.assertEqual(events, [
            ("loss", "CAN1", 2), ("batch", "CAN1"), ("frame", "CAN1"),
            ("loss", "CAN2", 2), ("batch", "CAN2"), ("frame", "CAN2"),
            ("batch", "CAN1"), ("frame", "CAN1"),
            ("loss", "CAN2", 3), ("batch", "CAN2"), ("frame", "CAN2"),
        ])

    def test_cancellation_after_wait_or_loss_and_fatal_error(self):
        for stage in ("wait", "loss"):
            with self.subTest(stage=stage):
                namespace = sdk_namespace()
                stopped = False
                events = []

                def wait(*args, **kwargs):
                    nonlocal stopped
                    if stage == "wait":
                        stopped = True
                    return {
                        "logical_channel": "CAN1", "next_start_index": 0,
                        "overflow_events": 1, "frames": [{}],
                    }

                def loss(*args):
                    nonlocal stopped
                    stopped = True
                    events.append("loss")

                namespace["wait_can_any"] = wait
                namespace["run_can_channels"](
                    ["CAN1"], on_frame=lambda _: events.append("frame"),
                    on_batch=lambda _: events.append("batch"), on_loss=loss,
                    stop=lambda: stopped,
                )
                self.assertEqual(events, [] if stage == "wait" else ["loss"])

        namespace = sdk_namespace()
        error = namespace["ScriptApiError"]("permission_denied")
        namespace["wait_can_any"] = mock.Mock(side_effect=error)
        with self.assertRaises(namespace["ScriptApiError"]) as result:
            namespace["run_can_channels"](["CAN1"], on_frame=mock.Mock())
        self.assertEqual(result.exception.code, "permission_denied")
        namespace["wait_can_any"].assert_called_once()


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
        self.assertEqual([worker["worker_index"] for worker in workers], [1, 2])
        for worker in workers:
            self.assertIsNone(worker["activation_ns"])
            self.assertFalse(worker["diagnostics"])
            self.assertIsInstance(worker["cpu_ns"], int)
            self.assertGreaterEqual(worker["cpu_ns"], 0)
            self.assertGreater(worker["cpu_clock_resolution_ns"], 0)
            self.assertGreater(worker["memory"]["rss_bytes"], 0)
            self.assertEqual(worker["kernels"]["python"]["steady_state"]["count"], 3)

    def test_failed_workers_preserve_completed_reports_in_submission_order(self):
        harness = load(HARNESS)
        args = types.SimpleNamespace(items=17, repeats=2, batch_size=8,
                                     workers=8, timeout=30, package=[], kernel=[])
        good = {"diagnostics": {}, "cpu_ns": 123}
        outcomes = [
            (json.dumps(good).encode(), 900),
            subprocess.CalledProcessError(7, ["python"]),
            subprocess.TimeoutExpired(["python"], 30),
            (b"not json", 100),
            (b"[]", 100),
            (b'{"diagnostics": {}, "cpu_ns": NaN}', 100),
            (b'{"diagnostics": {}, "cpu_ns": 1e309}', 100),
            (json.dumps({"diagnostics": {"numpy": "missing"}}).encode(), 901),
        ]
        futures = []
        for outcome in outcomes:
            future = harness.concurrent.futures.Future()
            if isinstance(outcome, Exception):
                future.set_exception(outcome)
            else:
                future.set_result(outcome)
            futures.append(future)
        with mock.patch.object(harness, "run_process", return_value=(b"", 50)):
            with mock.patch.object(harness.concurrent.futures, "ThreadPoolExecutor") as pool:
                pool.return_value.__enter__.return_value.submit.side_effect = futures
                report = harness.run_candidate("fixture", sys.executable, args, ROOT)
        workers = report["workers"]
        self.assertEqual([worker["worker_index"] for worker in workers],
                         list(range(1, 9)))
        self.assertEqual(workers[0], {**good, "worker_index": 1,
                                     "process_wall_ns": 900})
        self.assertEqual(workers[1]["returncode"], 7)
        for worker, error in zip(workers[1:7], (
                "CalledProcessError", "TimeoutExpired", "JSONDecodeError",
                "ValueError", "ValueError", "ValueError")):
            self.assertTrue(worker["error"].startswith(error + ":"), worker)
            self.assertNotIn("cpu_ns", worker)
            self.assertNotIn("process_wall_ns", worker)
        self.assertEqual(workers[7]["diagnostics"], {"numpy": "missing"})
        self.assertEqual(workers[7]["process_wall_ns"], 901)
        json.dumps(report, allow_nan=False)

    def test_benchmark_exit_status_preserves_partial_candidate_report(self):
        harness = load(HARNESS)
        successful = {"worker_index": 1, "diagnostics": {}, "cpu_ns": 123}
        for peer, expected in (
                ({"worker_index": 2, "diagnostics": {}}, 0),
                ({"worker_index": 2, "error": "TimeoutExpired: fixture"}, 1),
                ({"worker_index": 2, "diagnostics": {"numpy": "missing"}}, 1)):
            with self.subTest(peer=peer):
                report = {"label": "fixture", "workers": [successful, peer]}
                argv = [str(HARNESS), "--python", "fixture=" + sys.executable]
                with mock.patch.object(sys, "argv", argv), \
                        mock.patch.object(harness, "run_candidate", return_value=report), \
                        mock.patch("builtins.print") as output:
                    self.assertEqual(harness.main(), expected)
                output.assert_called_once()
                self.assertEqual(json.loads(output.call_args.args[0])["candidates"], [report])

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
