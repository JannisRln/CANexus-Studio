"""Offline smoke test for trusted CANexus scripts with registered CAN handlers."""

import argparse
import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import types

HERE = Path(__file__).resolve().parent
ENGINE = HERE.parent / "crates/canexus-core/src/script_engine"


def simulate(script, fixture):
    from preflight_frames import load_fixture

    channels, frames = load_fixture(fixture)
    worker = {"__name__": "__canexus_offline__"}
    source = ENGINE / "worker.py"
    exec(compile(source.read_bytes(), str(source), "exec"), worker)
    registry = worker["_events"]
    sdk = types.ModuleType("canexus")
    for name in (
        "on_message",
        "on_signal",
        "on_signal_change",
        "on_message_timeout",
        "on_timer",
    ):
        setattr(sdk, name, getattr(registry, name))
    registry._list_channels = lambda: [{"name": name} for name in channels]
    registry._find_signal = lambda key: [
        name
        for name in channels
        if any(
            frame["logical_channel"] == name
            and (frame["can_id"], frame["extended"], signal["name"]) == key
            for frame in frames
            for signal in frame["signals"]
        )
    ]
    sdk.signal_key = worker["signal_key"]
    sdk.write = lambda text, level="info": print(f"[{level}] {text}")
    # Outgoing frames are validated by the real SDK and printed, never sent.
    sdk.send = worker["send"]
    sdk.send_signals = worker["send_signals"]
    sys.modules["canexus"] = sdk
    completed = []

    class EndOfFixture(Exception):
        pass

    pending = iter(frames)

    def wait_many(selected, limit, *, signals_by_channel=None, **options):
        for name in selected:
            if name not in channels:
                raise ValueError(f"unknown logical channel {name!r}")
        for frame in pending:
            name = frame["logical_channel"]
            if name not in selected:
                continue
            keys = (signals_by_channel or {}).get(name, ())
            frame["signals"] = [
                signal
                for signal in frame["signals"]
                if (frame["can_id"], frame["extended"], signal["name"]) in keys
            ]
            return {
                "logical_channel": name,
                "overflow_events": 0,
                "frames": [frame],
                "next_start_index": (selected.index(name) + 1) % len(selected),
            }
        raise EndOfFixture

    def wait_one(limit, *, channel=None, signals=None, **options):
        if channel is None:
            if len(channels) != 1:
                raise ValueError("specify a logical channel for this fixture")
            channel = channels[0]
        return wait_many((channel,), limit, signals_by_channel={channel: signals or ()})

    worker.update(wait_can=wait_one, wait_signals=wait_one, wait_can_any=wait_many)

    def run(**kwargs):
        if completed:
            raise ValueError("preflight supports a single event loop")
        handlers = registry._handlers
        if not handlers:
            raise ValueError("preflight requires registered CAN handlers")
        missing = {}
        wrapped = []
        for index, (kind, channel, key, direction, period, function) in enumerate(
            handlers
        ):
            if kind not in ("message", "signal", "change"):
                raise ValueError(f"preflight cannot simulate {kind} handlers")
            missing[index] = f"{kind} {channel or 'default'} {key} {direction or ''}"

            def track(*args, callback=function, number=index):
                result = registry._invoke(callback, *args)
                missing.pop(number, None)
                return result

            wrapped.append((kind, channel, key, direction, period, track))
        registry._handlers = wrapped
        try:
            registry.run(**kwargs)
        except EndOfFixture:
            pass
        finally:
            registry._handlers = handlers
        if missing:
            raise ValueError("uncovered handlers: " + ", ".join(missing.values()))
        completed.append(len(handlers))

    sdk.run = run
    if script.stat().st_size > 1024 * 1024:
        raise ValueError("script exceeds 1 MiB")
    digest = hashlib.sha256(script.read_bytes()).hexdigest()

    def control(method, params):
        if method in ("send", "send_signals"):
            if params.get("channel", channels[0]) not in channels:
                raise ValueError(f"unknown logical channel {params['channel']!r}")
            print(f"[{method}] {params}")
            return {}
        if method == "prepare_plan":
            return {"source_sha256": digest, "warmup": True}
        if method not in ("prepare_ready", "prepare_failed"):
            raise ValueError(f"unsupported offline operation {method}")

    sys.argv = [str(script)]
    worker.update(script=str(script), sdk=sdk, _call=control)
    prepare = ENGINE / "prepare_worker.py"
    exec(compile(prepare.read_bytes(), str(prepare), "exec"), worker)
    if not completed:
        run()
    if completed[0] != len(registry._handlers):
        raise ValueError("handlers registered after preflight dispatch")
    print(
        f"Preflight passed: {completed[0]} handler(s), {len(frames)} fixture frame(s)"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--trusted",
        action="store_true",
        required=True,
        help="allow local Python execution with your OS permissions",
    )
    parser.add_argument("--timeout", type=float, default=10)
    parser.add_argument("script", type=Path)
    parser.add_argument("fixture", type=Path)
    args = parser.parse_args()
    if not 0 < args.timeout <= 300:
        parser.error("timeout must be in (0, 300] seconds")
    script = args.script.resolve()
    with tempfile.TemporaryDirectory() as directory:
        marker = Path(directory) / "complete"
        bootstrap = """
import sys
from pathlib import Path
sys.path.insert(0, sys.argv[1])
from script_preflight import simulate
script, fixture, marker = map(Path, sys.argv[2:])
simulate(script, fixture)
marker.touch()
"""
        try:
            result = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-c",
                    bootstrap,
                    HERE,
                    script,
                    args.fixture.resolve(),
                    marker,
                ],
                cwd=script.parent,
                stdin=subprocess.DEVNULL,
                timeout=args.timeout,
                check=False,
            )
        except subprocess.TimeoutExpired:
            parser.exit(1, "Preflight timed out\n")
        if result.returncode or not marker.exists():
            parser.exit(1, "Preflight failed or exited early\n")


if __name__ == "__main__":
    main()
