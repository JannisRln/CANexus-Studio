"""Behaviour of cyclic script messages on the script's side, without a host."""
import ast
import unittest
from pathlib import Path

WORKER = (Path(__file__).resolve().parents[1] / "crates" / "canexus-core"
          / "src" / "script_engine" / "worker.py")
NAMES = {"_send_params", "_signal_values", "signal_key", "_channel_params", "_start_cyclic",
         "CyclicMessage", "send_cyclic", "send_signals_cyclic", "_EventRegistry", "_FD_LENGTHS"}


def load(answers=None, run=None):
    """The worker's own definitions with a recorded host call."""
    calls = []

    def call(method, params):
        calls.append((method, params))
        if method == "send_cyclic":
            return {"job": 7}
        return (answers or {}).get(method, {})

    source = ast.parse(WORKER.read_text(encoding="utf-8"))
    nodes = [node for node in source.body
             if getattr(node, "name", None) in NAMES
             or isinstance(node, ast.Assign) and getattr(node.targets[0], "id", None) in NAMES]
    space = {"_call": call, "run": run}
    exec(compile(ast.Module(body=nodes, type_ignores=[]), str(WORKER), "exec"), space)
    space["_events"] = space["_EventRegistry"]()
    return space, calls


class CyclicTests(unittest.TestCase):
    def test_one_start_carries_the_whole_message(self):
        api, calls = load()
        api["send_cyclic"](0x123, b"\x01\x02", period_ms=50, count=3, delay_ms=5, channel="CAN1")
        self.assertEqual(calls, [("send_cyclic", {
            "can_id": 0x123, "extended": False, "fd": False, "brs": False, "channel": "CAN1",
            "content": {"data": [1, 2]}, "period_ms": 50, "delay_ms": 5, "count": 3})])

    def test_update_keeps_the_other_signals_and_the_length(self):
        api, calls = load()
        message = api["send_signals_cyclic"](1, {"Speed": 50, "Gear": 2}, period_ms=100)
        message.update({"Speed": 60})
        message.update({"Gear": 3})
        self.assertEqual(calls[-1], ("cyclic_update", {
            "job": 7, "content": {"signals": [("Speed", 60.0), ("Gear", 3.0)]}}))
        with self.assertRaises(TypeError):
            message.update([1])
        raw = api["send_cyclic"](1, [1, 2], period_ms=100)
        raw.update([3, 4])
        self.assertEqual(calls[-1][1]["content"], {"data": [3, 4]})
        sent = len(calls)
        with self.assertRaisesRegex(ValueError, "length"):
            raw.update([1])
        self.assertEqual(len(calls), sent)

    def test_a_refused_update_does_not_change_the_known_signals(self):
        api, _ = load()
        message = api["send_signals_cyclic"](1, {"Speed": 50}, period_ms=100)

        def refuse(method, params):
            raise RuntimeError("unknown_signal")

        api["_call"] = refuse
        with self.assertRaises(RuntimeError):
            message.update({"Nope": 1})
        self.assertEqual(message._signals, {"Speed": 50})

    def test_state_is_final_once_ended(self):
        answers = {"cyclic_state": {"state": "running"}}
        api, calls = load(answers)
        message = api["send_cyclic"](1, period_ms=10)
        self.assertEqual(message.state, "running")
        answers["cyclic_state"] = {"state": "finished"}
        self.assertEqual(message.state, "finished")
        asked = len(calls)
        self.assertEqual(message.state, "finished")
        self.assertEqual(len(calls), asked)
        message.stop()
        self.assertEqual(calls[-1], ("cyclic_stop", {"job": 7}))

    def test_invalid_times_and_payloads_never_reach_the_host(self):
        api, calls = load()
        for options in ({"period_ms": 0}, {"period_ms": 10.0}, {"period_ms": 3600001},
                        {"period_ms": 10, "delay_ms": -1}, {"period_ms": 10, "count": 0},
                        {"period_ms": 10, "count": True}):
            with self.subTest(options), self.assertRaises(ValueError):
                api["send_cyclic"](1, **options)
        with self.assertRaises(ValueError):
            api["send_cyclic"](1, bytes(9), period_ms=10)
        with self.assertRaises(ValueError):
            api["send_signals_cyclic"](1, {}, period_ms=10)
        self.assertEqual(calls, [])

    def test_run_without_handlers_waits_only_for_a_script_that_sends(self):
        runs = []
        api, _ = load(run=lambda **options: runs.append(options))
        api["_events"].run()
        self.assertEqual(runs.pop(), {})
        api["send_cyclic"](1, period_ms=10)
        stop = lambda: True
        api["_events"].run(stop=stop)
        options = runs.pop()
        self.assertIsNone(options.pop("on_timer")())
        self.assertEqual(options, {"interval_ms": 1000, "stop": stop})


if __name__ == "__main__":
    unittest.main()
