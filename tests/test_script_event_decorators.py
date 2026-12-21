"""Deterministic tests of the embedded worker's actual event registry."""
import ast
import functools
import inspect
import unittest
from pathlib import Path
from unittest.mock import Mock


WORKER = (Path(__file__).resolve().parents[1] / "crates" / "canexus-core"
          / "src" / "script_engine" / "worker.py")


class Clock:
    def __init__(self):
        self.now = 0.0

    def monotonic(self):
        return self.now


def registry_with(run):
    # Load declarations without launching the IPC bootstrap or project code.
    names = {"_EventRegistry", "_channel_params", "signal_key", "ScriptApiError"}
    parsed = ast.parse(WORKER.read_text(encoding="utf-8"))
    nodes = [node for node in parsed.body if getattr(node, "name", None) in names]
    namespace = {"run": run, "time": Clock()}
    exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), namespace)
    return namespace["_EventRegistry"](), namespace["time"], namespace


def frame(can_id=0x123, extended=False, direction="rx"):
    return {"can_id": can_id, "extended": extended, "direction": direction}


class EventDecoratorTests(unittest.TestCase):
    def test_legacy_api_is_unchanged(self):
        run = Mock(return_value=42)
        registry, _, _ = registry_with(run)
        handler = Mock()
        self.assertEqual(registry.run(on_frame=handler, channel="CAN1"), 42)
        run.assert_called_once_with(on_frame=handler, channel="CAN1")

    def test_exact_message_id_direction_channel_and_registration_order(self):
        events = []

        def consume(**options):
            self.assertEqual(options["channel"], "CAN1")
            callback = options["on_frame"]
            for observation in (frame(0x124), frame(extended=True),
                                frame(direction="tx"), frame()):
                callback(observation)

        registry, _, _ = registry_with(consume)
        first = lambda observation: events.append(("first", observation))
        self.assertIs(registry.on_message(can_id=0x123, channel="CAN1")(first), first)
        registry.on_message(can_id=0x123)(lambda observation: events.append(("second", observation)))
        registry.on_message(can_id=0x123, direction="tx")(
            lambda observation: events.append(("tx", observation)))
        registry.run()
        self.assertEqual(events, [("tx", frame(direction="tx")),
                                  ("first", frame()), ("second", frame())])

    def test_signal_selection_change_baseline_and_loss(self):
        changes, observations, losses = [], [], []

        def consume(**options):
            self.assertEqual(options["signals"], ((0x123, False, "Speed"),))
            callback = options["on_signal"]
            for value in (1, 1, 2):
                callback({"name": "Speed", "physical": value}, frame())
            callback({"name": "Speed", "error": "decode"}, frame())
            callback({"name": "Speed", "physical": 3}, frame())
            options["on_loss"](4)
            callback({"name": "Speed", "physical": 4}, frame())
            callback({"name": "Speed", "physical": 5}, frame())
            options["on_signal_loss"](1, frame())
            callback({"name": "Speed", "physical": 6}, frame())

        registry, _, _ = registry_with(consume)
        registry.on_signal("Speed", can_id=0x123)(
            lambda signal, _: observations.append(signal.get("physical")))
        registry.on_signal_change("Speed", can_id=0x123)(
            lambda old, new: changes.append((old, new)))
        registry.run(on_loss=losses.append, on_signal_loss=lambda *_: None)
        self.assertEqual(observations, [1, 1, 2, None, 3, 4, 5, 6])
        self.assertEqual(changes, [(1, 2), (4, 5)])
        self.assertEqual(losses, [4])

    def test_omission_is_not_silently_ignored(self):
        def consume(**options):
            options["on_signal_loss"](1, frame())

        registry, _, ns = registry_with(consume)
        registry.on_signal_change("Speed", can_id=0x123)(lambda *_: None)
        with self.assertRaises(ns["ScriptApiError"]):
            registry.run()

    def test_periodic_timers_and_one_shot_timeout_rearm(self):
        events = []

        def consume(**options):
            self.assertEqual(options["interval_ms"], 50)
            timer = options["on_timer"]
            for instant in (0.11, 0.16, 0.21, 0.61):
                clock.now = instant
                timer()
            options["on_frame"](frame(direction="tx"))  # no rearm
            clock.now = 0.66
            timer()
            options["on_frame"](frame())
            clock.now = 0.82
            timer()

        registry, clock, _ = registry_with(consume)
        registry.on_timer(interval_ms=100)(lambda: events.append("fast"))
        registry.on_timer(interval_ms=200)(lambda: events.append("slow"))
        registry.on_message_timeout(can_id=0x123, timeout_ms=150)(
            lambda: events.append("timeout"))
        registry.run()
        self.assertEqual(events, ["fast", "timeout", "fast", "slow",
                                  "fast", "slow", "fast", "slow", "timeout"])

    def test_overflow_restarts_pending_timeout_and_resets_each_run(self):
        timeouts = []

        def consume(**options):
            clock.now += 0.09
            options["on_loss"](1)
            clock.now += 0.02
            options["on_timer"]()
            self.assertEqual(len(timeouts), starts)
            clock.now += 0.10
            options["on_timer"]()

        registry, clock, _ = registry_with(consume)
        registry.on_message_timeout(can_id=0x123, timeout_ms=100)(
            lambda: timeouts.append(clock.now))
        for starts in range(2):
            registry.run()
        self.assertEqual(len(timeouts), 2)

    def test_stop_between_registered_callbacks_and_registration_fence(self):
        calls = []

        def consume(**options):
            options["on_frame"](frame())

        registry, _, _ = registry_with(consume)

        def first(_):
            with self.assertRaises(RuntimeError):
                registry.on_timer(interval_ms=100)(lambda: None)
            calls.append("first")

        registry.on_message(can_id=0x123)(first)
        registry.on_message(can_id=0x123)(lambda _: calls.append("second"))
        registry.run(stop=lambda: bool(calls))
        self.assertEqual(calls, ["first"])

    def test_actual_event_loop_routes_frames_and_preserves_stop(self):
        names = {"_EventRegistry", "_channel_params", "signal_key",
                 "ScriptApiError", "run", "_byte_budget", "SignalCache"}
        parsed = ast.parse(WORKER.read_text(encoding="utf-8"))
        nodes = [node for node in parsed.body if getattr(node, "name", None) in names]
        received = []
        pages = [
            {"frames": [frame(0x124), frame(), frame()], "overflow_events": 0},
        ]

        def wait_can(*args, **kwargs):
            self.assertEqual(kwargs["channel"], "CAN1")
            return pages.pop(0)

        namespace = {"time": Clock(), "_MAX_RESPONSE": 65536, "wait_can": wait_can}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), namespace)
        registry = namespace["_EventRegistry"]()
        registry.on_message(can_id=0x123, channel="CAN1")(received.append)
        registry.run(stop=lambda: bool(received))
        self.assertEqual(received, [frame()])
        self.assertFalse(pages)

    def test_legacy_run_rejects_and_closes_deferred_callback_result(self):
        names = {"ScriptApiError", "_channel_params", "run", "_byte_budget",
                 "SignalCache", "_EventRegistry", "run_can_batches", "_wait_timeout"}
        parsed = ast.parse(WORKER.read_text(encoding="utf-8"))
        nodes = [node for node in parsed.body if getattr(node, "name", None) in names]
        namespace = {"time": Clock(), "_MAX_RESPONSE": 65536,
                     "wait_can": lambda *args, **kwargs: {
                         "frames": [frame()], "overflow_events": 0}}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), namespace)
        coroutines = []

        async def deferred():
            pass

        with self.assertRaisesRegex(TypeError, "synchronous"):
            namespace["run_can_batches"](deferred)
        with self.assertRaisesRegex(TypeError, "deferred execution"):
            namespace["run_can_batches"](lambda batch: None, stop=lambda: deferred())

        def callback(_):
            result = deferred()
            coroutines.append(result)
            return result

        with self.assertRaisesRegex(TypeError, "returned deferred execution"):
            namespace["run"](on_frame=callback)
        self.assertEqual(len(coroutines), 1)
        self.assertEqual(inspect.getcoroutinestate(coroutines[0]), inspect.CORO_CLOSED)

    def test_callback_failure_releases_registry_for_next_run(self):
        def consume(**options):
            options["on_frame"](frame())

        registry, _, _ = registry_with(consume)
        callback = Mock(side_effect=[RuntimeError("handler failed"), None])
        registry.on_message(can_id=0x123)(callback)
        with self.assertRaisesRegex(RuntimeError, "handler failed"):
            registry.run()
        registry.run()
        self.assertEqual(callback.call_count, 2)

    def test_rejects_deferred_handler_functions_at_registration(self):
        async def coroutine(*args):
            pass

        async def async_generator(*args):
            yield 1

        def generator(*args):
            yield 1

        class AsyncCallable:
            async def __call__(self, *args):
                pass

        registry, _, _ = registry_with(Mock())
        for register in (
            registry.on_message(can_id=0x123),
            registry.on_signal("Speed", can_id=0x123),
            registry.on_signal_change("Speed", can_id=0x123),
            registry.on_timer(interval_ms=100),
            registry.on_message_timeout(can_id=0x123, timeout_ms=100),
        ):
            for handler in (coroutine, async_generator, generator,
                            AsyncCallable(), functools.partial(coroutine)):
                with self.subTest(handler=handler), self.assertRaisesRegex(
                    TypeError, "must be synchronous"
                ):
                    register(handler)
        self.assertEqual(registry._handlers, [])

    def test_hidden_coroutine_result_fails_and_is_closed(self):
        coroutines = []
        calls = []

        async def deferred():
            calls.append("unexpected")

        def wrapper(*args):
            coroutine = deferred()
            coroutines.append(coroutine)
            return coroutine

        def consume(**options):
            options["on_frame"](frame())

        registry, _, _ = registry_with(consume)
        registry.on_message(can_id=0x123)(wrapper)
        registry.on_message(can_id=0x123)(lambda _: calls.append("later"))
        for _ in range(2):
            with self.assertRaisesRegex(TypeError, "returned deferred execution"):
                registry.run()
        self.assertEqual(calls, [])
        self.assertEqual(len(coroutines), 2)
        for coroutine in coroutines:
            self.assertEqual(inspect.getcoroutinestate(coroutine), inspect.CORO_CLOSED)

    def test_registered_loop_rejects_async_auxiliary_callbacks(self):
        async def coroutine(*args):
            return False

        def consume(**options):
            options["stop"]()

        registry, _, _ = registry_with(consume)
        registry.on_signal("Speed", can_id=0x123)(lambda *_: None)
        for name in ("stop", "on_loss", "on_signal_loss"):
            with self.subTest(name=name), self.assertRaisesRegex(
                TypeError, "must be synchronous"
            ):
                registry.run(**{name: coroutine})
        deferred = coroutine()
        with self.assertRaisesRegex(TypeError, "returned deferred execution"):
            registry.run(stop=lambda: deferred)
        self.assertEqual(inspect.getcoroutinestate(deferred), inspect.CORO_CLOSED)

    def test_actual_multi_loop_registry_routes_and_stops(self):
        names = {"_EventRegistry", "_channel_params", "_channel_set",
                 "_channel_signal_params", "signal_key", "_signal_keys",
                 "ScriptApiError", "run_can_channels", "_byte_budget",
                 "_wait_timeout"}
        parsed = ast.parse(WORKER.read_text(encoding="utf-8"))
        nodes = [node for node in parsed.body if getattr(node, "name", None) in names]
        received = []
        waiter = Mock(side_effect=[
            {"logical_channel": "CAN1", "next_start_index": 1,
             "overflow_events": 0, "frames": [dict(frame(), logical_channel="CAN1")]},
            {"logical_channel": "CAN2", "next_start_index": 0,
             "overflow_events": 0, "frames": [dict(frame(), logical_channel="CAN2",
                 signals_omitted=0, signals=[{"name": "Speed", "physical": 42}])]},
        ])
        namespace = {"time": Clock(), "_MAX_RESPONSE": 65536, "wait_can_any": waiter}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), namespace)
        registry = namespace["_EventRegistry"]()
        registry.on_message(can_id=0x123, channel="CAN1")(
            lambda frame: received.append(frame["logical_channel"]))
        registry.on_signal("Speed", can_id=0x123, channel="CAN2")(
            lambda signal, frame: received.append(signal["physical"]))
        registry.run(stop=lambda: len(received) == 2)
        self.assertEqual(received, ["CAN1", 42])
        self.assertEqual(waiter.call_count, 2)

    def test_multi_channel_signal_identity_and_loss_are_channel_local(self):
        calls = []

        def consume(channels, **options):
            self.assertEqual(channels, ("CAN1", "CAN2"))
            self.assertEqual(options["signals_by_channel"], {
                "CAN1": [(0x123, False, "Speed")],
                "CAN2": [(0x123, False, "Speed")],
            })
            callback = options["on_signal"]

            def observe(channel, value):
                callback({"name": "Speed", "physical": value},
                         dict(frame(), logical_channel=channel))

            observe("CAN1", 1)
            observe("CAN2", 100)
            observe("CAN1", 2)
            options["on_loss"]("CAN1", 4)
            observe("CAN1", 3)
            observe("CAN2", 101)
            options["on_signal_loss"](1, dict(frame(), logical_channel="CAN2"))
            observe("CAN2", 102)
            observe("CAN1", 4)

        registry, _, namespace = registry_with(Mock())
        namespace["run_can_channels"] = consume
        registry.on_signal_change("Speed", can_id=0x123, channel="CAN1")(
            lambda old, new: calls.append(("CAN1", old, new)))
        registry.on_signal_change("Speed", can_id=0x123, channel="CAN2")(
            lambda old, new: calls.append(("CAN2", old, new)))
        registry.run(on_loss=lambda channel, total: calls.append(("loss", channel, total)),
                     on_signal_loss=lambda *_: None)
        self.assertEqual(calls, [
            ("CAN1", 1, 2), ("loss", "CAN1", 4),
            ("CAN2", 100, 101), ("CAN1", 3, 4),
        ])

    def test_multi_channel_messages_and_timeouts_are_independent(self):
        events = []

        def consume(channels, **options):
            self.assertEqual(channels, ("CAN1", "CAN2"))
            self.assertEqual(options["interval_ms"], 100)
            clock.now = 0.09
            options["on_loss"]("CAN1", 1)
            clock.now = 0.11
            options["on_timer"]()
            clock.now = 0.21
            options["on_timer"]()
            clock.now = 0.22
            options["on_frame"](dict(frame(), logical_channel="CAN2"))
            clock.now = 0.33
            options["on_timer"]()

        registry, clock, namespace = registry_with(Mock())
        namespace["run_can_channels"] = consume
        registry.on_message(can_id=0x123, channel="CAN1")(
            lambda _: events.append("message1"))
        registry.on_message(can_id=0x123, channel="CAN2")(
            lambda _: events.append("message2"))
        registry.on_message_timeout(can_id=0x123, channel="CAN1", timeout_ms=100)(
            lambda: events.append("timeout1"))
        registry.on_message_timeout(can_id=0x123, channel="CAN2", timeout_ms=100)(
            lambda: events.append("timeout2"))
        registry.run()
        self.assertEqual(events, ["timeout2", "timeout1", "message2", "timeout2"])

    def test_bounds_and_conflicting_channels(self):
        registry, _, _ = registry_with(Mock())
        for invalid in (-1, 0x800, True):
            with self.assertRaises(ValueError):
                registry.on_message(can_id=invalid)
        with self.assertRaises(ValueError):
            registry.on_timer(interval_ms=9)
        registry.on_message(can_id=1, channel="CAN1")(lambda _: None)
        registry.on_message(can_id=2, channel="CAN2")(lambda _: None)
        with self.assertRaisesRegex(ValueError, "conflicts"):
            registry.run(channel="CAN1")
        registry.on_message(can_id=3)(lambda _: None)
        with self.assertRaisesRegex(ValueError, "explicit logical channels"):
            registry.run()
        with self.assertRaises(TypeError):
            registry.run(on_frame=lambda _: None)
        registry, _, _ = registry_with(Mock())
        for _ in range(64):
            registry.on_timer(interval_ms=100)(lambda: None)
        with self.assertRaises(ValueError):
            registry.on_timer(interval_ms=100)(lambda: None)
        registry, _, _ = registry_with(Mock())
        for index in range(17):
            registry.on_signal(str(index), can_id=1)(lambda *_: None)
        with self.assertRaisesRegex(ValueError, "16"):
            registry.run()


if __name__ == "__main__":
    unittest.main()
