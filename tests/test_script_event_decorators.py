"""Deterministic tests of the embedded worker's actual event registry."""
import ast
import functools
import gc
import inspect
import types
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
    names = {"_EventRegistry", "_channel_params", "_value_selector", "signal_key",
             "ScriptApiError", "_status_changes", "_ReplayTimers"}
    parsed = ast.parse(WORKER.read_text(encoding="utf-8"))
    nodes = [node for node in parsed.body if getattr(node, "name", None) in names]
    namespace = {"run": run, "_ERROR_HINTS": {}, "time": Clock()}
    exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), namespace)
    return namespace["_EventRegistry"](), namespace["time"], namespace


def frame(can_id=0x123, extended=False, direction="rx"):
    return {"can_id": can_id, "extended": extended, "direction": direction}


class SendSequenceTests(unittest.TestCase):
    """Steps of a sequence as the worker hands them to the host."""

    def setUp(self):
        names = {"signal_key", "_channel_params", "_send_params", "_signal_values",
                 "SendSequence", "_milliseconds", "_payload"}
        parsed = ast.parse(WORKER.read_text(encoding="utf-8"))
        nodes = [node for node in parsed.body if getattr(node, "name", None) in names
                 or isinstance(node, ast.Assign) and any(
                     getattr(target, "id", None) == "_FD_LENGTHS" for target in node.targets)]
        self.calls = []
        self.states = ["running", "finished"]

        def call(method, params):
            self.calls.append((method, params))
            if method == "sequence_wait":
                return {"state": self.states.pop(0), "error": None}
            return {"job": 4} if method == "sequence_new" else {}

        self.events = types.SimpleNamespace(keep_alive=False)
        self.sdk = {"_call": call, "_events": self.events}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), self.sdk)

    def test_steps_keep_their_order_and_join_waits_for_the_end(self):
        sequence = self.sdk["SendSequence"](channel="CAN1")
        sequence.send(0x100, b"\x01").wait(20).expect(0x200, [2, 0xF0], mask=[0xFF, 0xF0])
        self.assertFalse(self.events.keep_alive)
        self.assertTrue(sequence.start(repeat=3).join())
        self.assertTrue(self.events.keep_alive, "run() waits without handlers")
        steps = [params["step"] for method, params in self.calls if method == "sequence_step"]
        self.assertEqual(steps, [
            {"send": {"can_id": 0x100, "extended": False, "fd": False, "brs": False,
                      "data": [1]}},
            {"wait_ms": 20},
            {"expect": {"can_id": 0x200, "extended": False, "data": [2, 0xF0],
                        "mask": [0xFF, 0xF0], "timeout_ms": 1000}}])
        self.assertEqual(self.calls[0], ("sequence_new", {"channel": "CAN1"}))
        self.assertEqual(self.calls[4], ("sequence_start", {"job": 4, "repeat": 3}))
        self.assertEqual(len(self.calls), 7)

    def test_wrong_steps_are_not_handed_over(self):
        sequence = self.sdk["SendSequence"]()
        for wrong in (lambda: sequence.wait(0), lambda: sequence.send(0x800),
                      lambda: sequence.send(1, bytes(9)), lambda: sequence.send(1, bytes(9), fd=True),
                      lambda: sequence.expect(1, [1], mask=[1, 2]),
                      lambda: sequence.expect(1, timeout_ms=0), lambda: sequence.start(repeat=0)):
            with self.assertRaises(ValueError):
                wrong()
        self.assertEqual(len(self.calls), 1)


class UdsReadTests(unittest.TestCase):
    """Reading requests as the worker hands them to the host."""

    def setUp(self):
        names = {"_channel_params", "ScriptApiError", "UdsError", "_uds_read", "read_did",
                 "read_dtcs"}
        parsed = ast.parse(WORKER.read_text(encoding="utf-8"))
        nodes = [node for node in parsed.body if getattr(node, "name", None) in names]
        self.calls = []
        self.answers = []

        def call(method, params):
            self.calls.append((method, params))
            return self.answers.pop(0) if method == "uds_answer" else {}

        self.sdk = {"_ERROR_HINTS": {}, "_call": call}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), self.sdk)

    def positive(self, *response):
        return {"done": True, "response": list(response), "nrc": None, "error": None}

    def test_waits_for_the_answer_and_returns_the_data(self):
        self.answers = [{"done": False}, self.positive(0x62, 0xF1, 0x90, 1, 2)]
        self.assertEqual(self.sdk["read_did"](0xF190), b"\x01\x02")
        self.assertEqual(self.calls[0], ("uds_read", {
            "channel": None, "request_id": 0x7E0, "response_id": 0x7E8, "extended": False,
            "fd": False, "read": {"did": 0xF190}, "timeout_ms": 1000}))
        self.answers = [self.positive(0x59, 2, 0xFF, 1, 2, 3, 9, 0, 0, 4, 8)]
        self.assertEqual(self.sdk["read_dtcs"](8), [(0x010203, 9), (4, 8)])
        self.assertEqual(self.calls[-2][1]["read"], {"dtcs": 8})
        self.answers = [self.positive(0x59, 2, 0xFF)]
        self.assertEqual(self.sdk["read_dtcs"](), [])

    def test_answer_identifier_follows_the_usual_pairs(self):
        self.answers = [self.positive(0x62, 0, 1)] * 2
        self.sdk["read_did"](1, request_id=0x18DA10F1, channel="CAN1")
        sent = self.calls[0][1]
        self.assertEqual((sent["response_id"], sent["extended"], sent["channel"]),
                         (0x18DAF110, True, "CAN1"))
        self.sdk["read_did"](1, request_id=0x700, response_id=0x708)
        self.assertEqual(self.calls[2][1]["response_id"], 0x708)
        for wrong in ({"request_id": 0x700}, {"did": 0x10000}, {"timeout_ms": 0},
                      {"response_id": -1}, {"request_id": 0x20000000}):
            with self.assertRaises(ValueError):
                self.sdk["read_did"](**{"did": 1, **wrong})

    def test_a_refusal_and_a_missing_answer_are_errors(self):
        self.answers = [{"done": True, "response": [0x7F, 0x22, 0x31], "nrc": 0x31,
                         "error": "RequestOutOfRange"},
                        {"done": True, "failed": "The ECU did not answer in time"}]
        for nrc, code in ((0x31, "uds_refused"), (None, "uds_failed")):
            with self.assertRaises(self.sdk["ScriptApiError"]) as raised:
                self.sdk["read_did"](1)
            self.assertIsInstance(raised.exception, self.sdk["UdsError"])
            self.assertEqual((raised.exception.nrc, raised.exception.code), (nrc, code))


class LoadObserverTests(unittest.TestCase):
    """Times of the handlers that the worker reports to the host."""

    def setUp(self):
        names = {"_EventRegistry", "_LoadObserver", "ScriptApiError"}
        parsed = ast.parse(WORKER.read_text(encoding="utf-8"))
        nodes = [node for node in parsed.body if getattr(node, "name", None) in names]
        self.clock = Mock()
        self.clock.perf_counter_ns = lambda: self.now
        self.now = 0
        namespace = {"_ERROR_HINTS": {}, "time": self.clock}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), namespace)
        self.registry = namespace["_EventRegistry"]
        self.error = namespace["ScriptApiError"]
        self.sent = []
        self.observer = namespace["_LoadObserver"](
            lambda method, report: self.sent.append((method, report)))

    def handler(self, name, milliseconds):
        def handler():
            self.now += milliseconds * 1_000_000

        handler.__name__ = name
        return handler

    def test_reports_the_longest_handler_not_the_dispatch_around_it(self):
        def dispatch():
            self.registry._invoke(self.handler("short", 2))
            self.registry._invoke(self.handler("long", 7))
            self.now += 50_000_000

        dispatch.canexus_dispatch = True

        def outer():
            # A handler with its own loop: only the inner calls count.
            self.registry._invoke(self.handler("inner", 9))
            self.registry.report()

        @self.observer.watch
        def loop():
            self.registry._invoke(dispatch)
            self.registry.report()
            self.now += 1_000_000_000
            self.registry._invoke(outer)
            self.registry.report()

        self.registry._invoke(self.handler("before the loop", 500))
        loop()
        self.assertEqual(self.sent, [
            ("report_load", {"callback_us": 7000, "callback": "long", "collection_us": 0}),
            ("report_load", {"callback_us": 9000, "callback": "inner", "collection_us": 0}),
        ])
        self.assertIsNone(self.registry.observer)

    def test_reports_once_per_second_and_long_calls_at_once(self):
        @self.observer.watch
        def loop():
            for _ in range(250):
                self.registry._invoke(self.handler("tick", 10))
                self.registry.report()
            self.assertEqual(len(self.sent), 3)
            self.registry._invoke(self.handler("stuck", 100))
            self.registry.report()
            self.assertEqual(self.sent[-1][1]["callback"], "stuck")
            self.registry.report()
            self.assertEqual(len(self.sent), 4)

        loop()
        self.assertEqual(len(self.sent), 4)

    def test_measures_garbage_collection_and_errors_and_cleans_up(self):
        def broken():
            gc.collect()
            self.now += 1_000_000
            raise ValueError("handler")

        def collected(phase, _info):
            if phase == "start":
                self.now += 3_000_000

        def refuse(*_):
            raise self.error("connection_closed")

        before = list(gc.callbacks)

        @self.observer.watch
        def loop():
            gc.callbacks.append(collected)
            try:
                self.registry._invoke(broken)
            finally:
                gc.callbacks.remove(collected)

        with self.assertRaisesRegex(ValueError, "handler"):
            loop()
        self.assertEqual(self.sent, [("report_load", {
            "callback_us": 4000, "callback": "broken", "collection_us": 3000})])
        self.observer._send = refuse
        with self.assertRaisesRegex(ValueError, "handler"):
            loop()
        self.assertEqual(gc.callbacks, before)
        self.assertIsNone(self.registry.observer)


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

    def test_timers_follow_the_timeline_of_a_replay(self):
        events = []
        ms = 1_000_000
        clock = {"pass": 1, "start_ns": None, "time_ns": None,
                 "submitting": False, "channels": {"CAN1": {"offset_ns": None, "behind": False}}}

        def position(time_ms, behind=False):
            clock.update(start_ns=5000 * ms, time_ns=time_ms * ms, channels={
                "CAN1": {"offset_ns": 4000 * ms, "behind": behind}})

        def message(time_ms, **options):
            # The recording numbers its time differently than the message.
            return {**frame(**options), "timestamp_ns": (time_ms - 4000) * ms}

        def consume(**options):
            tick, receive = options["on_timer"], options["on_frame"]
            tick()
            position(5400, behind=True)
            tick()
            self.assertEqual(events, [], "messages are waiting")
            receive(message(5000))
            receive(message(5090, can_id=0x7))
            self.assertEqual(events, [])
            receive(message(5230, can_id=0x7))
            self.assertEqual(events, ["timer", "timeout", "timer"])
            receive(message(5240))
            position(5400)
            tick()
            tick()
            self.assertEqual(events[3:], ["timer", "timeout", "timer"])
            # Read before the host has told its position: no way back.
            clock["submitting"] = True
            receive(message(5450))
            tick()
            clock["submitting"] = False
            position(5450)
            tick()
            self.assertEqual(events[6:], [])
            # A loop starts again; nothing is due for the way back.
            events.clear()
            clock["pass"] = 2
            position(5050)
            receive(message(5000))
            tick()
            self.assertEqual(events, [])
            position(5100)
            tick()
            self.assertEqual(events, ["timer"])

        registry, _, _ = registry_with(consume)
        registry._read_clock = lambda: dict(clock)
        registry.on_timer(interval_ms=100)(lambda: events.append("timer"))
        registry.on_message_timeout(can_id=0x123, timeout_ms=150)(
            lambda: events.append("timeout"))
        registry.run()

    def test_explicit_timer_follows_the_timeline_of_a_replay(self):
        events = []
        ms = 1_000_000
        clock = {"pass": 1, "start_ns": 5000 * ms, "time_ns": None,
                 "submitting": False, "channels": {"CAN1": {"offset_ns": 4000 * ms, "behind": False}}}

        def message(time_ms):
            return {**frame(), "timestamp_ns": (time_ms - 4000) * ms}

        def consume(**options):
            page = {"frames": [message(5050), message(5110), message(5320)]}
            options["on_batch"](page)
            for received in page["frames"]:
                options["on_frame"](received)
            self.assertEqual(events, ["batch", "timer", "timer", "timer"])
            clock["time_ns"] = 5400 * ms
            options["on_timer"]()
            self.assertEqual(events[4:], ["timer"])
            events.clear()

        registry, _, _ = registry_with(consume)
        registry._read_clock = lambda: dict(clock)
        registry.run(on_batch=lambda _: events.append("batch"),
                     on_timer=lambda: events.append("timer"), interval_ms=100)
        self.assertEqual(events, [])

        # Without messages the position of the replay is enough.
        def only_timer(**options):
            self.assertNotIn("on_frame", options)
            clock["time_ns"] = 5700 * ms
            options["on_timer"]()

        registry, _, _ = registry_with(only_timer)
        registry._read_clock = lambda: dict(clock)
        registry.run(on_timer=lambda: events.append("timer"), interval_ms=100)
        self.assertEqual(events, ["timer"] * 3)

        # In a measurement the callbacks are passed on unchanged.
        def timer():
            pass

        registry, _, _ = registry_with(
            lambda **options: self.assertEqual(options, {"on_timer": timer}))
        registry._read_clock = lambda: None
        registry.run(on_timer=timer)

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

        namespace = {"time": Clock(), "_ERROR_HINTS": {}, "_MAX_RESPONSE": 65536, "wait_can": wait_can}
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
        namespace = {"time": Clock(), "_ERROR_HINTS": {}, "_MAX_RESPONSE": 65536,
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
        namespace = {"time": Clock(), "_ERROR_HINTS": {}, "_MAX_RESPONSE": 65536, "wait_can_any": waiter}
        exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), namespace)
        registry = namespace["_EventRegistry"]()
        registry.on_message(can_id=0x123, channel="CAN1")(
            lambda frame: received.append(frame["logical_channel"]))
        registry.on_signal("Speed", can_id=0x123, channel="CAN2")(
            lambda signal, frame: received.append(signal["physical"]))
        registry.run(stop=lambda: len(received) == 2)
        self.assertEqual(received, ["CAN1", 42])
        self.assertEqual(waiter.call_count, 2)

    def test_status_handlers_get_changes_of_their_channel(self):
        pages = {None: (5, []),
                 5: (7, [{"channel": "CAN1", "old": "error_active", "new": "bus_off"},
                         {"channel": "CAN2", "old": "error_active", "new": "error_passive"}]),
                 7: (8, [{"recording": True}])}
        reads = []

        def read(position):
            reads.append(position)
            return pages.get(position, (position, []))

        def consume(**options):
            self.assertEqual(options["interval_ms"], 50)
            self.assertIsNone(options["on_frame"])
            for _ in range(3):
                clock.now += 0.05
                options["on_timer"]()
                options["on_timer"]()

        registry, clock, namespace = registry_with(consume)
        registry._list_channels = lambda: [{"name": "CAN1"}, {"name": "CAN2"}]
        registry._read_status = read
        seen = []
        registry.on_channel_state()(lambda *change: seen.append(("all", *change)))
        registry.on_channel_state(channel="CAN2")(lambda *change: seen.append(("CAN2", *change)))
        registry.on_recording()(lambda active: seen.append(active))
        registry.run()
        self.assertEqual(seen, [
            ("all", "CAN1", "error_active", "bus_off"),
            ("all", "CAN2", "error_active", "error_passive"),
            ("CAN2", "CAN2", "error_active", "error_passive"),
            True,
        ])
        # One request per interval, however often the timer fires.
        self.assertEqual(reads, [None, 5, 7, 8])
        registry.on_channel_state(channel="CAN9")(lambda *change: None)
        with self.assertRaisesRegex(namespace["ScriptApiError"], "unknown_channel"):
            registry.run()

    def test_value_handlers_get_every_sample_of_their_value(self):
        def sample(name, value):
            return {"name": name, "value": value}

        pages = {3: (6, True, [([0], sample("speed", 1)), ([1, 0], sample("speed", 2))]),
                 6: (7, False, [([0], sample("speed", 3))])}
        asked = []

        def consume(**options):
            self.assertEqual(options["interval_ms"], 50)
            self.assertIsNone(options["on_frame"])
            for _ in range(3):
                clock.now += 0.05
                options["on_timer"]()
                options["on_timer"]()

        registry, clock, namespace = registry_with(consume)
        registry._watch_values = lambda selectors: asked.append(selectors) or 3
        reads = []
        registry._read_values = lambda position: reads.append(position) or pages.get(
            position, (position, False, []))
        seen = []
        registry.on_value("speed")(lambda v: seen.append(("a", v["value"])))
        registry.on_value("speed", ecu="Motor", file="a.c")(
            lambda v: seen.append(("b", v["value"])))
        registry.on_value("speed")(lambda v: seen.append(("c", v["value"])))
        registry.run()
        self.assertEqual(asked, [[{"name": "speed", "ecu": None, "file": None},
                                  {"name": "speed", "ecu": "Motor", "file": "a.c"}]])
        self.assertEqual(seen, [("a", 1), ("c", 1), ("b", 2), ("a", 2), ("c", 2),
                                ("a", 3), ("c", 3)])
        # Everything that waits at once, then one request per interval.
        self.assertEqual(reads, [3, 6, 7, 7])
        for wrong in ("", None, "x" * 1025):
            with self.assertRaises(ValueError):
                registry.on_value(wrong)

    def test_uds_handlers_get_the_exchanges_they_ask_for(self):
        def exchange(service, did, channel="Drive", response="62f19001"):
            return ["uds", {"service": service, "did": did, "channel": channel,
                            "request": None if response is None else "22f190",
                            "response": response}]

        pages = {5: (7, True, [exchange(0x22, 0xF190), exchange(0x27, None, response=None)]),
                 7: (9, False, [exchange(0x22, 0xF195, "Body"), ["other", {}]])}

        def consume(**options):
            self.assertEqual(options["interval_ms"], 50)
            for _ in range(3):
                clock.now += 0.05
                options["on_timer"]()
                options["on_timer"]()

        registry, clock, namespace = registry_with(consume)
        registry._list_channels = lambda: [{"name": "Drive"}, {"name": "Body"}]
        reads = []

        def read(position):
            reads.append(position)
            return (5, False, []) if position is None else pages.get(
                position, (position, False, []))

        registry._read_modules = read
        seen = []

        def keep(name):
            return lambda x: seen.append((name, x["did"], x["request"], x["response"]))

        registry.on_uds()(keep("all"))
        registry.on_uds(service=0x22, did=0xF190)(keep("vin"))
        registry.on_uds(channel="Body")(keep("body"))
        registry.run()
        asked, answer = bytes.fromhex("22f190"), bytes.fromhex("62f19001")
        self.assertEqual(seen, [
            ("all", 0xF190, asked, answer), ("vin", 0xF190, asked, answer),
            ("all", None, None, None),
            ("all", 0xF195, asked, answer), ("body", 0xF195, asked, answer)])
        self.assertEqual(reads, [None, 5, 7, 9, 9])
        for wrong in ({"service": 256}, {"service": True}, {"did": -1}, {"did": "F190"}):
            with self.assertRaises(ValueError):
                registry.on_uds(**wrong)
        registry.on_uds(channel="Missing")(keep("none"))
        with self.assertRaisesRegex(namespace["ScriptApiError"], "unknown_channel"):
            registry.run()

    def test_canopen_handlers_select_kind_and_node(self):
        def event(kind, node, **data):
            return [kind, {"channel": "Drive", "node": node, **data}]

        events = [event("canopen_state", 5, new="operational"),
                  event("canopen_emergency", 5, data="0102030405"),
                  event("canopen_emergency", 6, data="0000000000")]

        def consume(**options):
            clock.now += 0.05
            options["on_timer"]()

        registry, clock, _ = registry_with(consume)
        registry._read_modules = lambda position: (
            (0, False, []) if position is None else (3, False, events))
        seen = []
        registry.on_canopen_state()(lambda e: seen.append(e["new"]))
        registry.on_canopen_emergency(node=5)(lambda e: seen.append(e["data"]))
        registry.run()
        self.assertEqual(seen, ["operational", bytes([1, 2, 3, 4, 5])])
        for wrong in (0, 128, "5", True):
            with self.assertRaises(ValueError):
                registry.on_canopen_state(node=wrong)

    def test_pdo_handlers_get_the_values_of_their_objects(self):
        def described(node, index, channel):
            return {"node": node, "index": index, "pdo": "TPDO1", "channel": channel}

        # Two objects of node 5 share a frame; node 6 has the same identifier
        # on the other channel.
        layout = [["CAN1", 0x185, False, 0, 0, described(5, 0x2000, "CAN1")],
                  ["CAN1", 0x185, False, 0, 1, described(5, 0x2001, "CAN1")],
                  ["CAN2", 0x185, False, 0, 0, described(6, 0x2000, "CAN2")]]
        asked = []

        def watch(selection, channel, first):
            asked.append((selection["node"], channel, first))
            return [entry for entry in layout if channel in (None, entry[0])
                    and all(value in (None, entry[5].get(name))
                            for name, value in selection.items())]

        def carrier(channel, **values):
            return {**frame(0x185), "logical_channel": channel, "timestamp_ns": 7, **values}

        def consume(channels, **options):
            self.assertEqual(channels, ("CAN1", "CAN2"))
            self.assertIsNone(options["on_signal"])
            options["on_frame"](carrier("CAN1", pdo=[[0, [-2, None]]]))
            options["on_frame"](carrier("CAN2", pdo=[[0, [9]]]))
            # Not in the format of a PDO: no value and no event.
            options["on_frame"](carrier("CAN2"))

        registry, _, namespace = registry_with(None)
        namespace["run_can_channels"] = consume
        registry._list_channels = lambda: [{"name": "CAN1"}, {"name": "CAN2"}]
        registry._watch_objects = watch
        seen = []
        registry.on_canopen_pdo(index=0x2000)(
            lambda sample: seen.append((sample["node"], sample["value"], sample["direction"])))
        registry.on_canopen_pdo(node=5, channel="CAN1")(
            lambda sample: seen.append((hex(sample["index"]), sample["value"])))
        registry.on_message(can_id=0x185, channel="CAN2")(
            lambda received: seen.append("pdo" in received))
        registry.run()
        self.assertEqual(asked, [(None, None, True), (5, "CAN1", False)])
        self.assertEqual(seen, [(5, -2, "rx"), ("0x2000", -2), ("0x2001", None),
                                (6, 9, "rx"), False, False])
        for wrong in ({"node": 128}, {"index": -1}, {"subindex": 256}, {"channel": ""}):
            with self.assertRaises(ValueError):
                registry.on_canopen_pdo(**wrong)

    def test_a_pdo_handler_on_a_single_channel_needs_no_names(self):
        entry = ["CAN1", 0x185, False, 3, 0, {"node": 5}]
        seen = []

        def consume(**options):
            self.assertIsNone(options["channel"])
            options["on_frame"]({**frame(0x185), "timestamp_ns": 1, "pdo": [[3, [4]]]})

        registry, _, _ = registry_with(consume)
        registry._watch_objects = lambda selection, channel, first: [entry]
        registry.on_canopen_pdo()(seen.append)
        registry.run()
        self.assertEqual(seen, [{"node": 5, "value": 4, "direction": "rx", "timestamp_ns": 1}])

    def test_handlers_without_channel_observe_every_channel(self):
        calls = []

        def consume(channels, **options):
            self.assertEqual(channels, ("CAN1", "CAN2"))
            self.assertEqual(options["signals_by_channel"],
                             {"CAN2": [(0x123, False, "Speed")]})
            for name in channels:
                options["on_frame"](dict(frame(), logical_channel=name))
            options["on_signal"]({"name": "Speed", "physical": 7},
                                 dict(frame(), logical_channel="CAN2"))
            # Seen on CAN2 only: a timeout without a channel means any channel.
            clock.now = 0.09
            options["on_frame"](dict(frame(), logical_channel="CAN2"))
            clock.now = 0.15
            options["on_timer"]()

        registry, clock, namespace = registry_with(Mock())
        namespace["run_can_channels"] = consume
        registry._list_channels = lambda: [{"name": "CAN1"}, {"name": "CAN2"}]
        registry._find_signal = lambda key: ["CAN2"]
        registry.on_message(can_id=0x123)(lambda f: calls.append(f["logical_channel"]))
        registry.on_signal("Speed", can_id=0x123)(lambda s, _: calls.append(s["physical"]))
        registry.on_message_timeout(can_id=0x123, timeout_ms=100)(
            lambda: calls.append("timeout"))
        registry.run()
        self.assertEqual(calls, ["CAN1", "CAN2", 7, "CAN2"])

        registry._find_signal = lambda key: []
        with self.assertRaises(namespace["ScriptApiError"]) as raised:
            registry.run()
        self.assertEqual(raised.exception.code, "unknown_signal")

    def test_explicit_frame_callback_without_channel_observes_every_channel(self):
        losses = []

        def consume(channels, **options):
            self.assertEqual(channels, ("CAN1", "CAN2"))
            options["on_loss"]("CAN1", 2)
            options["on_loss"]("CAN2", 3)

        run = Mock()
        registry, _, namespace = registry_with(run)
        namespace["run_can_channels"] = consume
        registry._list_channels = lambda: [{"name": "CAN1"}, {"name": "CAN2"}]
        registry.run(on_frame=Mock(), on_loss=losses.append)
        self.assertEqual(losses, [2, 5])
        run.assert_not_called()
        registry.run(on_frame=Mock(), channel="CAN1")
        run.assert_called_once()

    def test_measurement_end_is_a_normal_return(self):
        failure = {}

        def consume(**_options):
            raise failure["error"]

        registry, _, namespace = registry_with(consume)
        registry.on_timer(interval_ms=10)(lambda: None)
        failure["error"] = namespace["ScriptApiError"]("stale_handle")
        self.assertIsNone(registry.run())
        failure["error"] = namespace["ScriptApiError"]("unknown_client")
        with self.assertRaises(namespace["ScriptApiError"]):
            registry.run()

    def test_a_busy_host_delays_status_changes_and_never_ends_the_script(self):
        _, _, namespace = registry_with(Mock())
        busy = namespace["ScriptApiError"]("unavailable")
        change = {"recording": True}
        namespace["_call"] = Mock(side_effect=[
            {"next": 4, "lost": 0, "changes": []}, busy,
            {"next": 5, "lost": 0, "changes": [change]},
            namespace["ScriptApiError"]("stale_handle")])
        read = namespace["_status_changes"]
        self.assertEqual(read(None), (4, []))
        self.assertEqual(read(4), (4, []))
        self.assertEqual(read(4), (5, [change]))
        with self.assertRaises(namespace["ScriptApiError"]):
            read(5)
        self.assertEqual(namespace["_call"].call_args_list[2].args,
                         ("status_changes", {"after": 4}))

    def test_loss_without_a_channel_is_one_total(self):
        def consume(_channels, **options):
            options["on_loss"]("CAN1", 2)
            options["on_loss"]("CAN2", 5)
            options["on_loss"]("CAN1", 3)

        registry, _, namespace = registry_with(Mock())
        namespace["run_can_channels"] = consume
        registry._list_channels = lambda: [{"name": "CAN1"}, {"name": "CAN2"}]
        registry.on_message(can_id=0x123)(lambda _: None)
        totals = []
        registry.run(on_loss=totals.append)
        self.assertEqual(totals, [2, 7, 8])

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
