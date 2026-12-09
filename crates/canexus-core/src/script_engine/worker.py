"""Internal worker bootstrap; loaded by the Rust supervisor, not the project."""
import copy
import json
import os
import runpy
import sys
import threading
import time
import types

if sys.implementation.name != "cpython":
    raise RuntimeError("CANexus requires CPython")

_VERSION = 1
_MAX_REQUEST = 4096
_MAX_RESPONSE = 65536

# Preserve the protocol pipe, redirect ordinary output (including native writes)
# to stderr, and keep stdin reserved for replies. This is not a sandbox.
_wire_out = os.fdopen(os.dup(1), "wb")
_wire_in = sys.stdin.buffer
os.dup2(2, 1)
sys.stdout = sys.stderr
sys.stdin = open(os.devnull, encoding="utf-8")
_lock = threading.Lock()
_next_id = 0


class ScriptApiError(RuntimeError):
    """Stable error code returned by the host or detected by the SDK."""

    def __init__(self, code):
        super().__init__(code)
        self.code = code


def _call(method, params):
    global _next_id
    with _lock:
        _next_id += 1
        request = json.dumps(
            {"version": _VERSION, "id": _next_id, "method": method, "params": params},
            separators=(",", ":"),
            allow_nan=False,
        ).encode("utf-8") + b"\n"
        if len(request) > _MAX_REQUEST:
            raise ScriptApiError("request_too_large")
        try:
            _wire_out.write(request)
            _wire_out.flush()
            line = _wire_in.readline(_MAX_RESPONSE + 1)
        except OSError as error:
            raise ScriptApiError("connection_closed") from error
        if not line:
            raise ScriptApiError("connection_closed")
        if len(line) > _MAX_RESPONSE or not line.endswith(b"\n"):
            raise ScriptApiError("invalid_response")
        try:
            reply = json.loads(line)
        except (ValueError, UnicodeError) as error:
            raise ScriptApiError("invalid_response") from error
        if (
            not isinstance(reply, dict)
            or reply.get("version") != _VERSION
            or reply.get("id") != _next_id
            or ("result" in reply) == ("error" in reply)
        ):
            raise ScriptApiError("invalid_response")
        if "error" in reply:
            error = reply["error"]
            if not isinstance(error, dict) or not isinstance(error.get("code"), str):
                raise ScriptApiError("invalid_response")
            raise ScriptApiError(error["code"])
        return reply["result"]


def ping():
    """Return the host IPC version."""
    return _call("ping", {})


def project_info():
    """Read the authorized project's summary."""
    return _call("project_info", {})


def trace(limit=64, *, after=None):
    """Read a bounded trace page from the host-selected capture generation."""
    if type(limit) is not int or not 1 <= limit <= 64:
        raise ValueError("limit must be an integer from 1 to 64")
    if after is not None and (type(after) is not int or not 0 <= after < 2**64):
        raise ValueError("after must be an unsigned 64-bit integer")
    return _call("trace", {"limit": limit, "after": after})


def channels():
    """List currently authorized logical CAN channels and their runtime mapping."""
    return _call("channels", {})


def _channel_params(channel):
    if channel is None:
        return {}
    if not isinstance(channel, str) or not 1 <= len(channel.encode("utf-8")) <= 128:
        raise ValueError("invalid logical channel name")
    return {"channel": channel}


def poll_can(limit=32, *, channel=None):
    """Read live CAN observations and cumulative subscription overflow."""
    if type(limit) is not int or not 1 <= limit <= 32:
        raise ValueError("limit must be an integer from 1 to 32")
    return _call("poll_can", {"limit": limit, **_channel_params(channel)})


def signal_key(can_id, name, *, extended=False):
    """Identify a signal by exact typed arbitration ID and DBC signal name."""
    if type(extended) is not bool:
        raise TypeError("extended must be bool")
    maximum = 0x1FFFFFFF if extended else 0x7FF
    if type(can_id) is not int or not 0 <= can_id <= maximum:
        raise ValueError("invalid CAN identifier")
    if not isinstance(name, str) or not 1 <= len(name.encode("utf-8")) <= 128:
        raise ValueError("signal name must occupy 1..128 UTF-8 bytes")
    return (can_id, extended, name)


def _signal_keys(signals):
    if not isinstance(signals, (list, tuple)) or not 1 <= len(signals) <= 16:
        raise ValueError("select 1..16 signal keys")
    keys = tuple(signal_key(can_id, name, extended=extended)
                 for can_id, extended, name in signals)
    if len(set(keys)) != len(keys):
        raise ValueError("duplicate signal key")
    return keys


def poll_signals(limit=4, *, signals=None, channel=None):
    """Read live frames with the default DBC interpretation and omission counts.

    Shares the same cursor as poll_can; do not alternate them to duplicate
    delivery. Each frame has signals and signals_omitted fields.
    """
    if type(limit) is not int or not 1 <= limit <= 4:
        raise ValueError("limit must be an integer from 1 to 4")
    params = {"limit": limit, **_channel_params(channel)}
    if signals is not None:
        params["signals"] = [
            {"can_id": can_id, "extended": extended, "name": name}
            for can_id, extended, name in _signal_keys(signals)
        ]
    return _call("poll_signals", params)


class SignalCache:
    """Bounded last-observed samples for explicitly selected signals.

    Refresh consumes the worker's existing live cursor; it is not an
    independent capture or a synchronous ECU read. Samples include the
    observation identity and age since receipt. Loss is sticky per generation.
    Use from one script thread, not concurrent refresh calls.
    """

    def __init__(self, signals, *, channel=None):
        self._keys = _signal_keys(signals)
        _channel_params(channel)
        self._channel = channel
        self._samples = {}
        self.generation = None
        self.incomplete = False
        self.overflow_events = 0
        self.pending_events = None
        self.last_poll_error = None

    def refresh(self):
        """Consume one bounded selected page and update last-observed samples."""
        try:
            page = poll_signals(signals=self._keys, channel=self._channel)
        except ScriptApiError as error:
            self.last_poll_error = error.code
            if error.code not in ("unavailable", "rate_limited"):
                self._samples.clear()
                self.incomplete = True
                self.pending_events = None
            raise
        self.last_poll_error = None
        if self.generation != page["generation"]:
            self._samples.clear()
            self.incomplete = False
            self.generation = page["generation"]
        self.overflow_events = page["overflow_events"]
        self.pending_events = page["pending_events"]
        self.incomplete |= self.overflow_events != 0
        received_at = time.monotonic()
        for frame in page["frames"]:
            self.incomplete |= frame["signals_omitted"] != 0
            metadata = {k: v for k, v in frame.items() if k != "signals"}
            for signal in frame["signals"]:
                key = (frame["can_id"], frame["extended"], signal["name"])
                if key in self._keys:
                    # Store decode errors as the newest observation; never
                    # retain a previous successful value over a failed sample.
                    self._samples[key] = (copy.deepcopy(signal),
                                          copy.deepcopy(metadata), received_at)
        return page

    def get(self, key):
        """Return a copy of the last observed sample, or None before observation."""
        key, = _signal_keys([key])
        if key not in self._keys:
            raise KeyError(key)
        sample = self._samples.get(key)
        if sample is None:
            return None
        signal, frame, received_at = sample
        return {
            "signal": copy.deepcopy(signal),
            "frame": copy.deepcopy(frame),
            "generation": self.generation,
            "age_ms": (time.monotonic() - received_at) * 1000,
            "incomplete": self.incomplete,
            "overflow_events": self.overflow_events,
            "pending_events": self.pending_events,
            "last_poll_error": self.last_poll_error,
        }


def run(*, on_frame=None, on_signal=None, on_timer=None, on_loss=None,
        on_signal_loss=None, signals=None, cache=None, channel=None,
        interval_ms=100, poll_ms=20, stop=None):
    """Run callbacks serially on this script thread until stop() is true.

    Timers use host monotonic time, skip missed ticks and do not claim real-time
    or replay-clock scheduling. Callback exceptions terminate the loop.
    on_loss receives the cumulative subscription overflow count.
    on_signal(signal, frame) includes per-signal decode errors. If entries are
    omitted, on_signal_loss(count, frame) is called or the loop raises.
    """
    if on_frame is None and on_signal is None and on_timer is None:
        raise ValueError("at least one callback is required")
    _channel_params(channel)
    if cache is not None and channel is not None:
        raise ValueError("choose the channel on SignalCache instead")
    if cache is not None and not isinstance(cache, SignalCache):
        raise TypeError("cache must be a SignalCache")
    if signals is not None:
        if cache is not None or on_signal is None:
            raise ValueError("signals requires on_signal and no cache")
        signals = _signal_keys(signals)
    if on_loss is not None and on_frame is None and on_signal is None and cache is None:
        raise ValueError("on_loss requires a frame or signal callback")
    if on_signal_loss is not None and on_signal is None:
        raise ValueError("on_signal_loss requires on_signal")
    if any(fn is not None and not callable(fn)
           for fn in (on_frame, on_signal, on_timer, on_loss, on_signal_loss, stop)):
        raise TypeError("callbacks must be callable")
    if type(interval_ms) is not int or not 10 <= interval_ms <= 3600000:
        raise ValueError("interval_ms must be 10..3600000")
    if type(poll_ms) is not int or not 10 <= poll_ms <= 1000:
        raise ValueError("poll_ms must be 10..1000")
    period = interval_ms / 1000
    next_timer = time.monotonic() + period
    overflow = 0
    while stop is None or not stop():
        if on_frame is not None or on_signal is not None or cache is not None:
            try:
                if cache is not None:
                    page = cache.refresh()
                elif on_signal is not None:
                    page = poll_signals(signals=signals, channel=channel)
                else:
                    page = poll_can(channel=channel)
            except ScriptApiError as error:
                if error.code not in ("unavailable", "rate_limited"):
                    raise
            else:
                if page["overflow_events"] != overflow:
                    overflow = page["overflow_events"]
                    if on_loss is not None:
                        on_loss(overflow)
                for frame in page["frames"]:
                    if stop is not None and stop():
                        return
                    if on_signal is not None:
                        if frame["signals_omitted"]:
                            if on_signal_loss is None:
                                raise ScriptApiError("signal_page_truncated")
                            on_signal_loss(frame["signals_omitted"], frame)
                        for signal in frame["signals"]:
                            if stop is not None and stop():
                                return
                            on_signal(signal, frame)
                    if on_frame is not None:
                        on_frame(frame)
        now = time.monotonic()
        if on_timer is not None and now >= next_timer:
            on_timer()
            # Skip missed periods without a burst of callbacks.
            now = time.monotonic()
            next_timer += (int((now - next_timer) / period) + 1) * period
        time.sleep(poll_ms / 1000)


# Inject only the host-owned API into the interpreter. No ECU-side install.
sdk = types.ModuleType("canexus")
sdk.__doc__ = "Internal CANexus-Studio script API, IPC revision 1."
sdk.ScriptApiError = ScriptApiError
sdk.ping = ping
sdk.project_info = project_info
sdk.trace = trace
sdk.channels = channels
sdk.poll_can = poll_can
sdk.poll_signals = poll_signals
sdk.signal_key = signal_key
sdk.SignalCache = SignalCache
sdk.run = run
sys.modules["canexus"] = sdk

script = sys.argv[1]
_managed_mode = len(sys.argv) == 3 and sys.argv[2] in (
    "--canexus-tests", "--canexus-prepare"
)
sys.argv = [script]
if not _managed_mode:
    sys.path.insert(0, os.path.dirname(script))
    runpy.run_path(script, run_name="__main__")
