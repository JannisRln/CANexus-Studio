"""Internal worker bootstrap; loaded by the Rust supervisor, not the project."""
import copy
import json
import math
import os
import runpy
import secrets
import socket
import struct
import sys
import threading
import time
import types

if sys.implementation.name != "cpython":
    raise RuntimeError("CANexus requires CPython")

_VERSION = 1
_MAX_REQUEST = 4096
_MAX_RESPONSE = 65536
_CAN_RECORD_BYTES = 144
_CAN_MAX_ITEMS = 128
_CAN_FORMAT = "can_le_v1"

_offline = __name__ == "__canexus_offline__"

# Preserve the protocol pipe, redirect ordinary output (including native writes)
# to stderr, and keep stdin reserved for replies. This is not a sandbox.
if not _offline:
    _wire_out = os.fdopen(os.dup(1), "wb")
    _wire_in = sys.stdin.buffer
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    sys.stdin = open(os.devnull, encoding="utf-8")


_ERROR_HINTS = {
    "no_measurement": "no measurement is running; start it, then run the script",
    "unknown_channel": "the measurement has no channel with this name; see canexus.channels()",
    "channel_required": "several channels are possible; name one with channel=...",
    "missing_dbc": "no DBC is assigned to this channel",
    "unknown_signal": "no assigned DBC defines this message and signal",
    "unknown_message": "the assigned DBC does not define this message",
    "receive_only_channel": "the channel is not opened with Receive + Transmit "
                            "(a replay never sends)",
    "tx_stopped": "transmission was stopped; start the script again to send",
    "tx_queue_full": "frames are sent faster than they can be transmitted",
    "too_many_cyclic": "a script can run at most 32 cyclic messages at the same time",
    "ambiguous_value": "several ECUs or source files have a value of this name; "
                       "add ecu=... or file=... (see canexus.values())",
    "too_many_values": "a script can listen to at most 64 measured values",
    "unknown_object": "no EDS or DCF assigned in the CANopen Network Explorer maps "
                      "such an object to a PDO",
    "too_many_objects": "too many objects match; add node=..., index=... or subindex=...",
    "uds_busy": "the script already waits for the answer of an ECU",
    "too_many_sequences": "a script can define at most 64 sequences",
    "too_many_steps": "a sequence can have at most 255 steps",
    "sequence_running": "the sequence still runs; wait for it or stop it first",
    "invalid_sequence": "the sequence has no steps, repeats too often, or repeats "
                        "without a wait or an expected message",
    "cyclic_ended": "the cyclic message has ended; call send_cyclic again",
}


class ScriptApiError(RuntimeError):
    """Stable error code returned by the host or detected by the SDK."""

    def __init__(self, code):
        hint = _ERROR_HINTS.get(code)
        super().__init__(f"{code}: {hint}" if hint else code)
        self.code = code


class _Wire:
    """Independent ordered request/reply stream with a bounded frame size."""

    def __init__(self, reader, writer):
        self._reader = reader
        self._writer = writer
        self._lock = threading.Lock()
        self._next_id = 0
        self._broken = False

    def call(self, method, params):
        with self._lock:
            if self._broken:
                raise ScriptApiError("connection_closed")
            self._next_id += 1
            request = json.dumps(
                {"version": _VERSION, "id": self._next_id,
                 "method": method, "params": params},
                separators=(",", ":"), allow_nan=False,
            ).encode("utf-8") + b"\n"
            if len(request) > _MAX_REQUEST:
                raise ScriptApiError("request_too_large")
            try:
                self._writer.write(request)
                self._writer.flush()
                line = self._reader.readline(_MAX_RESPONSE + 1)
            except OSError as error:
                self._broken = True
                raise ScriptApiError("connection_closed") from error
            if not line:
                self._broken = True
                raise ScriptApiError("connection_closed")
            if len(line) > _MAX_RESPONSE or not line.endswith(b"\n"):
                self._broken = True
                raise ScriptApiError("invalid_response")
            try:
                reply = json.loads(line)
            except (ValueError, UnicodeError) as error:
                self._broken = True
                raise ScriptApiError("invalid_response") from error
            if (
                not isinstance(reply, dict)
                or reply.get("version") != _VERSION
                or reply.get("id") != self._next_id
                or ("result" in reply) == ("error" in reply)
            ):
                self._broken = True
                raise ScriptApiError("invalid_response")
            if "error" in reply:
                error = reply["error"]
                if not isinstance(error, dict) or not isinstance(error.get("code"), str):
                    self._broken = True
                    raise ScriptApiError("invalid_response")
                raise ScriptApiError(error["code"])
            result = reply["result"]
            if method == "wait_can_buffer":
                try:
                    count = result["count"]
                    size = result["binary_bytes"]
                    if (
                        result["format"] != _CAN_FORMAT
                        or result["record_bytes"] != _CAN_RECORD_BYTES
                        or type(count) is not int
                        or not 0 <= count <= params["limit"]
                        or type(size) is not int
                        or size != count * _CAN_RECORD_BYTES
                        or len(line) + size > params["max_bytes"]
                    ):
                        raise ValueError("invalid batch bounds")
                    # BufferedReader.read returns immutable bytes. Never reuse
                    # backing storage while Python retains a memoryview.
                    payload = self._reader.read(size)
                    if len(payload) != size:
                        raise ValueError("truncated binary batch")
                    return CanBatch(result, payload)
                except (OSError, ValueError, TypeError, KeyError) as error:
                    self._broken = True
                    raise ScriptApiError("invalid_binary_response") from error
            return result


if not _offline:
    _control = _Wire(_wire_in, _wire_out)


def _call(method, params):
    return _control.call(method, params)


def _open_data():
    # The secret crosses only the inherited control pipe and the loopback
    # authentication exchange, never project configuration or process args.
    token = secrets.token_hex(32)
    info = _call("open_data", {"token": token})
    if info.get("transport") != "loopback_json_v1":
        raise ScriptApiError("unsupported_data_transport")
    try:
        connection = socket.create_connection(("127.0.0.1", info["port"]), timeout=5)
        connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        connection.sendall(token.encode("ascii") + b"\n")
        reader = connection.makefile("rb")
        if reader.readline(4) != b"OK\n":
            raise ScriptApiError("data_authentication_failed")
        connection.settimeout(None)
        return (connection, _Wire(reader, connection.makefile("wb")),
                info.get("can_buffer"), info.get("event_wait"))
    except OSError as error:
        raise ScriptApiError("data_unavailable") from error


# Establish the independent stream before loading any project code, including
# authorized Prepare. A live binding is still mandatory for actual delivery.
if not _offline:
    _data_socket, _data, _can_buffer_format, _event_wait_format = _open_data()


def transport_info():
    """Report the negotiated transport; no implicit downgrade is performed."""
    return {"control": "inherited_pipe_json_v1", "data": "loopback_json_v1"}


def transport_capabilities():
    """Report optional negotiated wire capabilities without implicit fallback."""
    return {"can_buffer": _can_buffer_format, "event_wait": _event_wait_format}


def buffer_capabilities():
    """Report the actual negotiated typed-buffer capability."""
    return {"can": _can_buffer_format, "read_only": _can_buffer_format == _CAN_FORMAT}


class CanBatch:
    """Immutable worker-owned CAN batch, layout can_le_v1.

    A read-only memoryview may outlive this batch and later receives. Retained
    buffers consume worker memory, never shared capture storage. No NumPy
    dependency is required. Wire fields are explicitly little endian.
    """

    __slots__ = ("_metadata", "_payload")

    def __init__(self, metadata, payload):
        if type(payload) is not bytes:
            raise TypeError("expected immutable bytes")
        self._metadata = types.MappingProxyType(dict(metadata))
        self._payload = payload

    @property
    def metadata(self):
        return self._metadata

    @property
    def buffer(self):
        return memoryview(self._payload)

    @property
    def generation(self):
        return self._metadata["generation"]

    @property
    def logical_channel(self):
        return self._metadata["logical_channel"]

    @property
    def overflow_events(self):
        return self._metadata["overflow_events"]

    @property
    def pending_events(self):
        return self._metadata["pending_events"]

    def __len__(self):
        return self._metadata["count"]

    def frame(self, index):
        """Decode one record on demand; payload remains a read-only view."""
        if type(index) is not int or not 0 <= index < len(self):
            raise IndexError(index)
        offset = index * _CAN_RECORD_BYTES
        (source, sequence, ticks, clock, numerator, denominator, elapsed,
         channel, can_id, flags, dlc, length, origin, quality) = struct.unpack_from(
            "<7Q2IH4B", self._payload, offset
        )
        return {
            "source": source, "sequence": sequence, "ticks": ticks,
            "clock_domain": clock, "resolution_numerator_ns": numerator,
            "resolution_denominator": denominator,
            "timestamp_ns": elapsed if flags & 64 else None,
            "channel": channel, "can_id": can_id, "dlc": dlc,
            "extended": bool(flags & 1), "fd": bool(flags & 2),
            "brs": bool(flags & 4), "esi": bool(flags & 8),
            "remote": bool(flags & 16), "direction": "tx" if flags & 32 else "rx",
            "timestamp_origin": ("Hardware", "Host", "Synthetic", "Imported")[origin],
            "timestamp_quality": (
                "Uncorrelated", "Estimated", "Synchronized", "Discontinuous"
            )[quality],
            "logical_channel": self.logical_channel,
            "data": self.buffer[offset + 80:offset + 80 + length],
        }

    def as_numpy(self):
        """Optional structured read-only view; import NumPy only on request."""
        import numpy as np
        names = (
            "source", "sequence", "ticks", "clock_domain",
            "resolution_numerator_ns", "resolution_denominator",
            "timestamp_ns", "channel", "can_id", "flags", "dlc",
            "data_len", "timestamp_origin", "timestamp_quality", "data",
        )
        dtype = np.dtype({
            "names": names,
            "formats": ["<u8"] * 7 + ["<u4", "<u4", "<u2"] + ["u1"] * 4
                       + [("u1", (64,))],
            "offsets": [0, 8, 16, 24, 32, 40, 48, 56, 60, 64, 66, 67, 68, 69, 80],
            "itemsize": _CAN_RECORD_BYTES,
        })
        return np.frombuffer(self._payload, dtype=dtype, count=len(self))


def wait_can_buffer(limit=128, *, channel=None, timeout_ms=1000,
                    max_bytes=_MAX_RESPONSE):
    """Wait for a typed CAN batch, explicitly requiring can_le_v1.

    timeout_ms=None requires lease_v1 and waits until publication or teardown.
    """
    if _can_buffer_format != _CAN_FORMAT:
        raise ScriptApiError("unsupported_can_buffer")
    if type(limit) is not int or not 1 <= limit <= _CAN_MAX_ITEMS:
        raise ValueError("limit must be 1..128")
    if type(max_bytes) is not int or not 1168 <= max_bytes <= _MAX_RESPONSE:
        raise ValueError("max_bytes must be 1168..65536")
    return _data.call("wait_can_buffer", {
        "limit": limit, "timeout_ms": _event_timeout(timeout_ms),
        "max_bytes": max_bytes, **_channel_params(channel),
    })


def run_can_batches(on_batch, *, channel=None, batch_size=128,
                    max_bytes=_MAX_RESPONSE, stop=None, on_loss=None,
                    stop_check_ms=100):
    """Dispatch typed batches without constructing a Python dict per frame."""
    invoke = _EventRegistry._invoke
    _EventRegistry._validate_handler(on_batch)
    for fn in (stop, on_loss):
        if fn is not None:
            _EventRegistry._validate_handler(fn)
    _wait_timeout(stop_check_ms)
    overflow = 0
    while stop is None or not invoke(stop):
        _EventRegistry.report()
        try:
            batch = wait_can_buffer(
                batch_size, channel=channel, max_bytes=max_bytes,
                timeout_ms=stop_check_ms if stop is not None else None,
            )
        except ScriptApiError as error:
            if error.code not in ("unavailable", "rate_limited"):
                raise
            time.sleep(0.01)
            continue
        # The wait may have completed after cooperative cancellation.
        if stop is not None and invoke(stop):
            return
        lost = batch.overflow_events != overflow
        if lost:
            overflow = batch.overflow_events
            if on_loss is not None:
                invoke(on_loss, overflow)
                if stop is not None and invoke(stop):
                    return
        if len(batch) or lost:
            invoke(on_batch, batch)


def ping():
    """Return the host IPC version."""
    return _call("ping", {})


def project_info():
    """Read the authorized project's summary."""
    return _call("project_info", {})


_WRITE_LEVELS = ("info", "warning", "error")
_WRITE_MAX_BYTES = 1024
_WRITE_MAX_JSON = 3000
_WRITE_MARKER = "...[truncated]"


def write(text, level="info"):
    """Send a message to the application's Write Console.

    The text is converted with str() and bounded to 1024 UTF-8 bytes; it is
    shortened further if its JSON-escaped form would not fit one control-pipe
    request. Longer text is truncated with a "...[truncated]" marker, never
    rejected. The level must be "info", "warning" or "error"; anything else
    raises ValueError. The host drops messages beyond its queue bound and
    counts them; the call never blocks on the console.
    """
    if type(level) is not str or level not in _WRITE_LEVELS:
        raise ValueError("level must be 'info', 'warning' or 'error'")
    text = str(text).encode("utf-8", "replace").decode("utf-8")
    keep = len(text)
    if len(text.encode("utf-8")) > _WRITE_MAX_BYTES or len(json.dumps(text)) > _WRITE_MAX_JSON:
        room = _WRITE_MAX_BYTES - len(_WRITE_MARKER)
        keep = min(keep, room)
        while True:
            cut = text[:keep]
            while len(cut.encode("utf-8")) > room:
                cut = cut[:-1]
            candidate = cut + _WRITE_MARKER
            if len(json.dumps(candidate)) <= _WRITE_MAX_JSON or not cut:
                break
            keep = len(cut) * 3 // 4
        text = candidate
    _call("write", {"text": text, "level": level})


_FD_LENGTHS = (0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64)


def _send_params(can_id, channel, extended, fd, brs):
    signal_key(can_id, "_", extended=extended)
    if type(fd) is not bool or type(brs) is not bool:
        raise TypeError("fd and brs must be bool")
    if brs and not fd:
        raise ValueError("brs requires fd=True")
    return {"can_id": can_id, "extended": extended, "fd": fd, "brs": brs,
            **_channel_params(channel)}


def send(can_id, data=b"", *, channel=None, extended=False, fd=False, brs=False,
         remote=False, dlc=None):
    """Send one CAN frame on a channel of the running measurement.

    data is bytes or a list of integers (8 bytes, or a CAN FD length with
    fd=True). dlc is only for remote frames. The channel is optional when only
    one channel of the measurement can transmit. The call queues the frame and returns; the
    sent frame is observed by handlers registered with direction="tx".

    Raises ScriptApiError: "no_measurement", "receive_only_channel" (the channel is not opened
    for transmission), "tx_stopped" (Stop all or disarm; start the script
    again to send), "tx_queue_full" (sending faster than the bus).
    """
    params = _send_params(can_id, channel, extended, fd, brs)
    if type(remote) is not bool:
        raise TypeError("remote must be bool")
    if isinstance(data, (str, int)):
        raise TypeError("data must be bytes or a list of integers")
    payload = list(bytes(data))
    if len(payload) not in _FD_LENGTHS or (not fd and len(payload) > 8):
        raise ValueError(f"invalid payload length {len(payload)}")
    if remote and (fd or payload):
        raise ValueError("a remote frame has no data and is never CAN FD")
    if dlc is not None and (not remote or type(dlc) is not int or not 0 <= dlc <= 8):
        raise ValueError("dlc must be 0..8 and is only valid for remote frames")
    _call("send", {**params, "remote": remote, "dlc": dlc, "data": payload})


def send_signals(can_id, signals, *, channel=None, extended=False, fd=False, brs=False):
    """Send one DBC message from physical signal values, e.g. {"Speed": 50}.

    The channel needs an assigned DBC. Bits of signals that are not named are
    zero. Raises ScriptApiError like send, plus "missing_dbc",
    "unknown_message", "unknown_signal" and "invalid_signal_value".
    """
    params = _send_params(can_id, channel, extended, fd, brs)
    _call("send_signals", {**params, "signals": _signal_values(can_id, signals, extended)})


def _signal_values(can_id, signals, extended):
    if not isinstance(signals, dict) or not 1 <= len(signals) <= 64:
        raise ValueError("signals must be a dict with 1..64 values")
    values = []
    for name, value in signals.items():
        signal_key(can_id, name, extended=extended)
        values.append((name, float(value)))
    return values


class CyclicMessage:
    """A message the application sends periodically for this script.

    Returned by send_cyclic and send_signals_cyclic. The application keeps
    the period; it does not depend on how busy the script is. The message ends
    with stop(), with the script, with Stop all and with the measurement.
    """

    def __init__(self, params, content):
        self._extended = params["extended"]
        self._can_id = params["can_id"]
        self._signals = dict(content) if isinstance(content, dict) else None
        self._length = None if self._signals is not None else len(content)
        self._ended = None
        self._job = _call("send_cyclic", {**params, "content": self._encode(content)})["job"]

    def _encode(self, content):
        if self._signals is not None:
            return {"signals": _signal_values(self._can_id, content, self._extended)}
        return {"data": content}

    def update(self, content):
        """Change the content from the next frame on; the period continues.

        For send_cyclic: new data of the same length. For send_signals_cyclic:
        the signals that change; the others keep their value. Only the newest
        content is sent if several updates arrive within one period.

        Raises ScriptApiError: "cyclic_ended", or "tx_stopped" after Stop all.
        """
        if self._signals is not None:
            if not isinstance(content, dict):
                raise TypeError("update needs a dict of signals")
            content = {**self._signals, **content}
        else:
            content = list(bytes(content))
            if len(content) != self._length:
                raise ValueError("the length of a cyclic message cannot change")
        _call("cyclic_update", {"job": self._job, "content": self._encode(content)})
        if self._signals is not None:
            self._signals = content

    def stop(self):
        """End the message. Has no effect if it already ended."""
        _call("cyclic_stop", {"job": self._job})

    @property
    def state(self):
        """"starting", "running", "finished" (count reached), "stopped" or
        "refused" (the transmit log names the reason)."""
        if self._ended is None:
            state = _call("cyclic_state", {"job": self._job})["state"]
            if state in ("starting", "running"):
                return state
            self._ended = state
        return self._ended


def _start_cyclic(params, content, period_ms, count, delay_ms):
    if type(period_ms) is not int or not 1 <= period_ms <= 3600000:
        raise ValueError("period_ms must be 1..3600000")
    if type(delay_ms) is not int or not 0 <= delay_ms <= 3600000:
        raise ValueError("delay_ms must be 0..3600000")
    if count is not None and (type(count) is not int or not 1 <= count <= 0xFFFFFFFF):
        raise ValueError("count must be None or a positive integer")
    message = CyclicMessage({**params, "period_ms": period_ms, "delay_ms": delay_ms,
                             "count": count}, content)
    _events.keep_alive = True
    return message


def send_cyclic(can_id, data=b"", *, period_ms, count=None, delay_ms=0, channel=None,
                extended=False, fd=False, brs=False):
    """Send one CAN frame periodically and return a CyclicMessage.

    The application sends the frames; no Python code runs per period. count
    limits the number of frames, delay_ms delays the first one. A script can
    run 32 cyclic messages at the same time.

    Raises ScriptApiError like send, plus "too_many_cyclic".
    """
    params = _send_params(can_id, channel, extended, fd, brs)
    payload = list(bytes(data))
    if len(payload) not in _FD_LENGTHS or (not fd and len(payload) > 8):
        raise ValueError(f"invalid payload length {len(payload)}")
    return _start_cyclic(params, payload, period_ms, count, delay_ms)


def send_signals_cyclic(can_id, signals, *, period_ms, count=None, delay_ms=0,
                        channel=None, extended=False, fd=False, brs=False):
    """Send one DBC message periodically and return a CyclicMessage.

    Like send_cyclic, with the content given as physical signal values.
    update() changes single signals. Raises ScriptApiError like send_signals.
    """
    params = _send_params(can_id, channel, extended, fd, brs)
    if not isinstance(signals, dict):
        raise ValueError("signals must be a dict with 1..64 values")
    return _start_cyclic(params, signals, period_ms, count, delay_ms)


class SendSequence:
    """Messages and waits the application runs on its own.

    The steps are added in their order and start together with start(). The
    application keeps the times; they do not depend on how busy the script is.
    A running sequence ends with stop(), with the script, with Stop all and
    with the measurement.
    """

    def __init__(self, *, channel=None):
        self._job = _call("sequence_new",
                          {"channel": _channel_params(channel).get("channel")})["job"]

    def _step(self, **step):
        _call("sequence_step", {"job": self._job, "step": step})
        return self

    def send(self, can_id, data=b"", *, extended=False, fd=False, brs=False):
        """Send a CAN frame, then continue at once."""
        params = _send_params(can_id, None, extended, fd, brs)
        data = _payload(data, fd)
        if len(data) not in _FD_LENGTHS:
            raise ValueError(f"invalid payload length {len(data)}")
        return self._step(send={**params, "data": data})

    def send_signals(self, can_id, signals, *, extended=False, fd=False, brs=False):
        """Send a DBC message with physical values, then continue at once.

        The values are encoded now. Signals that are not named are 0.
        """
        params = _send_params(can_id, None, extended, fd, brs)
        return self._step(send_signals={
            **params, "signals": _signal_values(can_id, signals, extended)})

    def wait(self, milliseconds):
        """Wait before the next step."""
        return self._step(wait_ms=_milliseconds(milliseconds))

    def expect(self, can_id, data=b"", *, mask=None, extended=False, timeout_ms=1000):
        """Wait until a message is received, else fail after timeout_ms.

        With data, the message must start with these bytes; only the bits set
        in mask are compared. Messages before this step do not count.
        """
        signal_key(can_id, "_", extended=extended)
        data = _payload(data, True)
        mask = [0xFF] * len(data) if mask is None else _payload(mask, True)
        if len(mask) != len(data):
            raise ValueError("mask must be as long as data")
        return self._step(expect={"can_id": can_id, "extended": extended, "data": data,
                                  "mask": mask, "timeout_ms": _milliseconds(timeout_ms)})

    def start(self, *, repeat=1):
        """Run the steps repeat times. Can be called again after the end."""
        if type(repeat) is not int or not 1 <= repeat <= 10001:
            raise ValueError("repeat must be 1..10001")
        _call("sequence_start", {"job": self._job, "repeat": repeat})
        _events.keep_alive = True
        return self

    def stop(self):
        """End the sequence. Has no effect if it does not run."""
        _call("sequence_stop", {"job": self._job})

    def join(self):
        """Wait for the end; True if every step ran.

        Handlers of the script run afterwards.
        """
        while (state := _call("sequence_wait", {"job": self._job})["state"]) == "running":
            pass
        return state == "finished"

    @property
    def state(self):
        """"new", "running", "finished", "failed" (see error) or "stopped"."""
        return _call("sequence_state", {"job": self._job})["state"]

    @property
    def error(self):
        """Why the sequence failed, such as "step 3: wait timed out", or None."""
        return _call("sequence_state", {"job": self._job})["error"]


def _milliseconds(value):
    if type(value) is not int or not 1 <= value <= 3600000:
        raise ValueError("the time must be 1..3600000 ms")
    return value


def _payload(data, fd):
    if isinstance(data, (str, int)):
        raise TypeError("data must be bytes or a list of integers")
    payload = list(bytes(data))
    if len(payload) > (64 if fd else 8):
        raise ValueError(f"invalid payload length {len(payload)}")
    return payload


class UdsError(ScriptApiError):
    """An ECU refused a diagnostic request or gave no usable answer.

    nrc is the negative response code, or None without an answer.
    """

    def __init__(self, text, nrc=None):
        RuntimeError.__init__(self, text)
        self.code = "uds_failed" if nrc is None else "uds_refused"
        self.nrc = nrc


def _uds_read(read, request_id, response_id, channel, fd, timeout_ms):
    if type(request_id) is not int or not 0 <= request_id <= 0x1FFFFFFF:
        raise ValueError("request_id must be a CAN identifier")
    if response_id is None:
        if 0x7E0 <= request_id <= 0x7E7:
            response_id = request_id + 8
        elif request_id & 0x1FFF00FF == 0x18DA00F1:
            response_id = 0x18DAF100 | request_id >> 8 & 0xFF
        else:
            raise ValueError("this request_id needs a response_id")
    if type(response_id) is not int or not 0 <= response_id <= 0x1FFFFFFF:
        raise ValueError("response_id must be a CAN identifier")
    if type(fd) is not bool:
        raise TypeError("fd must be bool")
    if type(timeout_ms) is not int or not 1 <= timeout_ms <= 60000:
        raise ValueError("timeout_ms must be 1..60000")
    _call("uds_read", {
        "channel": _channel_params(channel).get("channel"),
        "request_id": request_id, "response_id": response_id,
        "extended": max(request_id, response_id) > 0x7FF, "fd": fd,
        "read": read, "timeout_ms": timeout_ms})
    while True:
        answer = _call("uds_answer", {})
        if answer["done"]:
            break
    if "failed" in answer:
        raise UdsError(answer["failed"])
    if answer["nrc"] is not None:
        raise UdsError(f"the ECU refused: {answer['nrc']:02X} {answer['error']}", answer["nrc"])
    return bytes(answer["response"])


def read_did(did, *, request_id=0x7E0, response_id=None, channel=None, fd=False,
             timeout_ms=1000):
    """Read a data identifier of an ECU and return its data as bytes.

    Waits for the answer; handlers of the script run afterwards. response_id
    is only needed for identifiers other than 7E0..7E7 and 18DAxxF1. The
    channel must be able to transmit. Raises UdsError if the ECU refuses or
    does not answer within timeout_ms ("response pending" extends the wait).
    """
    if type(did) is not int or not 0 <= did <= 0xFFFF:
        raise ValueError("did must be 0..0xFFFF")
    return _uds_read({"did": did}, request_id, response_id, channel, fd, timeout_ms)[3:]


def read_dtcs(status_mask=0xFF, *, request_id=0x7E0, response_id=None, channel=None,
              fd=False, timeout_ms=1000):
    """Read the trouble codes of an ECU as a list of (code, status).

    Only codes with one of the bits of status_mask in their status. The code
    has 24 bits. See read_did for the other parameters and errors.
    """
    if type(status_mask) is not int or not 0 <= status_mask <= 0xFF:
        raise ValueError("status_mask must be 0..0xFF")
    records = _uds_read({"dtcs": status_mask}, request_id, response_id, channel, fd,
                        timeout_ms)[3:]
    return [(int.from_bytes(records[i:i + 3], "big"), records[i + 3])
            for i in range(0, len(records), 4)]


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


def _status_changes(after):
    """Next position and changes of the channel and recording state."""
    try:
        page = _call("status_changes", {"after": after})
    except ScriptApiError as error:
        if error.code != "unavailable" or after is None:
            raise
        return after, []  # The host is busy; the changes wait.
    if page["lost"]:
        write(f"{page['lost']} status changes were lost", "warning")
    return page["next"], page["changes"]


def _replay_clock():
    """Position of the replay, None in a measurement, False if the host is busy."""
    try:
        return _call("replay_clock", {})
    except ScriptApiError as error:
        if error.code != "unavailable":
            raise
        return False


def _module_events(after):
    """Next position, whether more is waiting, and the events until there."""
    try:
        page = _call("module_events", {"after": after})
    except ScriptApiError as error:
        if error.code != "unavailable" or after is None:
            raise
        return after, False, []  # The host is busy; the events wait.
    if page["lost"]:
        write(f"{page['lost']} protocol events were lost; the script takes too long",
              "warning")
    return page["next"], page["more"], page["events"]


def _value_selector(name, ecu, file):
    for text, optional in ((name, False), (ecu, True), (file, True)):
        if text is None and optional:
            continue
        if not isinstance(text, str) or not 1 <= len(text.encode("utf-8")) <= 1024:
            raise ValueError("name, ecu and file must be non-empty text")
    return {"name": name, "ecu": ecu, "file": file}


def _measured_values(page):
    """Which of the asked values it is, and the sample as a dict of its own."""
    signals = page["signals"]
    return [(signals[index][0], {
        **signals[index][1], "value": value, "raw": raw, "label": label,
        "timestamp_ns": timestamp,
    }) for index, (value, raw, label, timestamp) in page["samples"]]


def values():
    """List the measured values and the computed signals, each with its newest reading.

    Measured are those of the running XCP measurement. Reading the list does
    not start one and causes no traffic. A computed signal has no value while
    nobody needs it: no plot, no trigger and no script asks for it.
    """
    result, start = [], 0
    while start is not None:
        page = _call("list_values", {"start": start, "only": None})
        result += [sample for _, sample in _measured_values(page)]
        start = page["next"]
    return result


def value(name, *, ecu=None, file=None):
    """Return the newest reading of a measured value or a computed signal.

    None if the running XCP measurement does not contain it and no computed
    signal has this name. ecu and file tell values of the same name apart.
    The first call has a computed signal computed from then on, so its value
    can still be None.
    """
    page = _call("list_values", {"start": 0, "only": _value_selector(name, ecu, file)})
    found = _measured_values(page)
    return found[0][1] if found else None


def set_signal(name, value, *, timestamp_ns=None):
    """Set the value of a signal this script computes.

    Create the signal first in the Signal Explorer: New computed signal...,
    set by a script. Plots and value displays then show it like any other.
    In a handler the value gets the time of the event, else that of the newest
    message; timestamp_ns is a timestamp_ns of an event. A value older than
    the last one is dropped. nan and None mean that there is no valid value.

    Raises ScriptApiError: "unknown_signal", "ambiguous_signal" (several have
    this name), "signal_has_formula", "signal_in_use" (another script sets it),
    "no_measurement" or "ambiguous_time" (in a replay, the channels have
    different clocks and the channel of the time is not known).
    """
    if not isinstance(name, str):
        raise TypeError("name must be a string")
    if timestamp_ns is not None and (type(timestamp_ns) is not int or timestamp_ns < 0):
        raise ValueError("timestamp_ns must be a timestamp_ns of an event")
    value = None if value is None else float(value)
    channel = timeline_ns = None
    event = _EventRegistry.event
    if event is not None:
        channel = event.get("logical_channel", event.get("channel"))
        if timestamp_ns is None:
            timestamp_ns = event.get("timestamp_ns")
            timeline_ns = event.get("timeline_ns")
    params = {"name": name, "timestamp_ns": timestamp_ns, "timeline_ns": timeline_ns,
              "value": value if value is not None and math.isfinite(value) else None,
              "channel": channel if isinstance(channel, str) else None}
    for wait in (0.001, 0.005, 0.02, 0.1, None):
        try:
            _call("set_signal", params)
            return
        except ScriptApiError as error:
            if error.code != "unavailable" or wait is None:
                raise
            time.sleep(wait)  # The host is busy.


_watched_names = []


def _watch_values(selectors):
    """Listen to exactly these measured values; returns the position from now."""
    position = 0
    _watched_names[:] = [selector["name"] for selector in selectors]
    for index, selector in enumerate(selectors):
        position = _call("watch_value", {"value": selector, "first": index == 0})["next"]
    return position


_lost_values = {"count": 0, "due": 0.0}


def _read_values(position):
    """Next position, whether more is waiting, and the samples until there."""
    try:
        page = _call("read_values", {"after": position})
    except ScriptApiError as error:
        if error.code != "unavailable":
            raise
        return position, False, []  # The host is busy; the values wait.
    for index, similar in page["missing"]:
        hint = (f"did you mean {similar}?" if similar
                else "canexus.values() lists what is")
        write(f"{_watched_names[index]} is not part of the running XCP measurement; {hint}",
              "warning")
    _lost_values["count"] += page["lost"]
    now = time.monotonic()
    if _lost_values["count"] and now >= _lost_values["due"]:
        write(f"up to {_lost_values['count']} measured values were lost; "
              "the script takes too long", "warning")
        _lost_values.update(count=0, due=now + 10)
    return page["next"], page["more"], _measured_values(page)


def _signal_channels(key):
    can_id, extended, name = key
    return _call("signal_channels", {"can_id": can_id, "extended": extended, "name": name})


def _mapped_objects(selection, channel, first):
    return _call("watch_canopen", {**selection, "channel": channel, "first": first})["objects"]


def _channel_params(channel):
    if channel is None:
        return {}
    if not isinstance(channel, str) or not 1 <= len(channel.encode("utf-8")) <= 128:
        raise ValueError("invalid logical channel name")
    return {"channel": channel}


def subscription_stats(*, channel=None):
    """Read cumulative channel consumer counters without consuming events.

    Counters describe the host queue, not successful Python callback delivery.
    This uses the independent control stream and does not wait for live data.
    """
    return _call("subscription_stats", _channel_params(channel))


def poll_can(limit=32, *, channel=None, max_bytes=_MAX_RESPONSE):
    """Read a nonblocking, byte-bounded CAN page and cumulative overflow."""
    if type(limit) is not int or not 1 <= limit <= 32:
        raise ValueError("limit must be an integer from 1 to 32")
    return _data.call("poll_can", {
        "limit": limit, "max_bytes": _byte_budget(max_bytes, False),
        **_channel_params(channel),
    })


def _wait_timeout(timeout_ms):
    if type(timeout_ms) is not int or not 1 <= timeout_ms <= 1000:
        raise ValueError("timeout_ms must be 1..1000")
    return timeout_ms


def _event_timeout(timeout_ms):
    if timeout_ms is None:
        if _event_wait_format != "lease_v1":
            raise ScriptApiError("unsupported_event_wait")
        return 0
    return _wait_timeout(timeout_ms)


def _byte_budget(max_bytes, decoded):
    minimum = 16384 if decoded else 2560
    if type(max_bytes) is not int or not minimum <= max_bytes <= _MAX_RESPONSE:
        raise ValueError(f"max_bytes must be {minimum}..{_MAX_RESPONSE}")
    return max_bytes


def wait_can(limit=32, *, channel=None, timeout_ms=1000, max_bytes=_MAX_RESPONSE):
    """Wait for a bounded CAN batch; None waits until publication or teardown."""
    if type(limit) is not int or not 1 <= limit <= 32:
        raise ValueError("limit must be an integer from 1 to 32")
    return _data.call("wait_can", {
        "limit": limit, "timeout_ms": _event_timeout(timeout_ms),
        "max_bytes": _byte_budget(max_bytes, False), **_channel_params(channel),
    })


def _channel_set(channels):
    if not isinstance(channels, (list, tuple)) or not 1 <= len(channels) <= 8:
        raise ValueError("select 1..8 logical channels")
    for channel in channels:
        if channel is None:
            raise ValueError("explicit logical channel required")
        _channel_params(channel)
    if len(set(channels)) != len(channels):
        raise ValueError("duplicate logical channel")
    return tuple(channels)


def _channel_signal_params(channels, signals_by_channel):
    if signals_by_channel is None:
        return None
    if not isinstance(signals_by_channel, dict) or not signals_by_channel:
        raise ValueError("signals_by_channel must be a nonempty dict")
    if any(channel not in channels for channel in signals_by_channel):
        raise ValueError("signal selection requires a selected channel")
    selections = []
    total = 0
    for channel in channels:
        if channel not in signals_by_channel:
            continue
        keys = _signal_keys(signals_by_channel[channel])
        total += len(keys)
        if total > 16:
            raise ValueError("select at most 16 signals across channels")
        selections.append({
            "channel": channel,
            "keys": [{"can_id": can_id, "extended": extended, "name": name}
                     for can_id, extended, name in keys],
        })
    return selections


def wait_can_any(channels, limit=None, *, start_index=0, timeout_ms=1000,
                 max_bytes=_MAX_RESPONSE, signals_by_channel=None):
    """Wait for one channel's bounded page; return None on timeout.

    Use the returned next_start_index with the same channel order for fair
    rotation. The page carries channel-local loss and pending counters.
    Explicit signal selections decode only the corresponding channels.
    Shares the existing per-channel cursor with other receive methods.
    """
    selected = _channel_set(channels)
    selections = _channel_signal_params(selected, signals_by_channel)
    decoded = selections is not None
    maximum = 4 if decoded else 32
    if limit is None:
        limit = maximum
    if type(start_index) is not int or not 0 <= start_index < len(selected):
        raise ValueError("invalid start_index")
    if type(limit) is not int or not 1 <= limit <= maximum:
        raise ValueError("invalid limit for the selected event type")
    params = {
        "channels": selected, "start_index": start_index, "limit": limit,
        "timeout_ms": _event_timeout(timeout_ms),
        "max_bytes": _byte_budget(max_bytes, decoded),
    }
    if decoded:
        params["signals"] = selections
    return _data.call("wait_can_any", params)


def run_can_channels(channels, *, on_frame=None, on_batch=None, on_loss=None,
                     on_signal=None, on_signal_loss=None, signals_by_channel=None,
                     on_timer=None, interval_ms=100, batch_size=None,
                     max_bytes=_MAX_RESPONSE, stop=None, stop_check_ms=100):
    """Dispatch channel pages serially without polling empty queues.

    on_loss(channel, total) reports cumulative loss independently for each
    selected channel. on_signal(signal, frame) uses explicit channel selectors.
    No global ordering across clock domains or native timer guarantee is implied.
    """
    selected = _channel_set(channels)
    selections = _channel_signal_params(selected, signals_by_channel)
    decoded = selections is not None
    if all(fn is None for fn in (on_frame, on_batch, on_signal)):
        raise ValueError("at least one live callback is required")
    if (on_signal is not None or on_signal_loss is not None) and not decoded:
        raise ValueError("signal callbacks require explicit signal selections")
    if decoded and on_signal is None and on_batch is None:
        raise ValueError("signal selections require on_signal or on_batch")
    for function in (on_frame, on_batch, on_loss, on_signal, on_signal_loss,
                     on_timer, stop):
        if function is not None:
            _EventRegistry._validate_handler(function)
    maximum = 4 if decoded else 32
    if batch_size is None:
        batch_size = maximum
    if type(batch_size) is not int or not 1 <= batch_size <= maximum:
        raise ValueError("invalid batch_size for the selected event type")
    _byte_budget(max_bytes, decoded)
    _wait_timeout(stop_check_ms)
    if type(interval_ms) is not int or not 10 <= interval_ms <= 3600000:
        raise ValueError("interval_ms must be 10..3600000")
    period = interval_ms / 1000
    next_timer = time.monotonic() + period
    start_index = 0
    overflow = dict.fromkeys(selected, 0)
    # Copy the normalized selectors once; callbacks must not alter subscriptions.
    if decoded:
        signals_by_channel = {
            entry["channel"]: tuple(
                (key["can_id"], key["extended"], key["name"]) for key in entry["keys"])
            for entry in selections
        }

    def stopped():
        return stop is not None and _EventRegistry._invoke(stop)

    while not stopped():
        now = time.monotonic()
        if on_timer is not None and now >= next_timer:
            _EventRegistry._invoke(on_timer)
            now = time.monotonic()
            next_timer += (int((now - next_timer) / period) + 1) * period
            if stopped():
                return
        _EventRegistry.report()
        timeout_ms = stop_check_ms if stop is not None else (
            1000 if on_timer is not None else None)
        if on_timer is not None:
            timeout_ms = min(timeout_ms, max(1, int((next_timer - now) * 1000) + 1))
        try:
            page = wait_can_any(
                selected, batch_size, start_index=start_index,
                timeout_ms=timeout_ms, max_bytes=max_bytes,
                signals_by_channel=signals_by_channel,
            )
        except ScriptApiError as error:
            if error.code not in ("unavailable", "rate_limited"):
                raise
            delay = stop_check_ms if timeout_ms is None else min(timeout_ms, stop_check_ms)
            time.sleep(delay / 1000)
            continue
        if stopped():
            return
        if page is None:
            continue
        channel = page["logical_channel"]
        start_index = page["next_start_index"]
        total = page["overflow_events"]
        if total != overflow[channel]:
            overflow[channel] = total
            if on_loss is not None:
                _EventRegistry._invoke(on_loss, channel, total)
        if stopped():
            return
        if on_batch is not None:
            _EventRegistry._invoke(on_batch, page)
        for frame in page["frames"]:
            if stopped():
                return
            if decoded and channel in signals_by_channel:
                if frame["signals_omitted"]:
                    if on_signal_loss is not None:
                        _EventRegistry._invoke(on_signal_loss, frame["signals_omitted"], frame)
                    elif on_signal is not None:
                        raise ScriptApiError("signal_page_truncated")
                if on_signal is not None:
                    for signal in frame["signals"]:
                        if stopped():
                            return
                        _EventRegistry._invoke(on_signal, signal, frame)
            if stopped():
                return
            if on_frame is not None:
                _EventRegistry._invoke(on_frame, frame)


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


def _signal_page_params(limit, signals, channel):
    if type(limit) is not int or not 1 <= limit <= 4:
        raise ValueError("limit must be an integer from 1 to 4")
    params = {"limit": limit, **_channel_params(channel)}
    if signals is not None:
        params["signals"] = [
            {"can_id": can_id, "extended": extended, "name": name}
            for can_id, extended, name in _signal_keys(signals)
        ]
    return params


def poll_signals(limit=4, *, signals=None, channel=None, max_bytes=_MAX_RESPONSE):
    """Read a nonblocking, byte-bounded DBC page with omission counts.

    Shares the same cursor as poll_can; do not alternate them to duplicate
    delivery. Each frame has signals and signals_omitted fields.
    """
    params = _signal_page_params(limit, signals, channel)
    params["max_bytes"] = _byte_budget(max_bytes, True)
    return _data.call("poll_signals", params)


def wait_signals(limit=4, *, signals=None, channel=None, timeout_ms=1000,
                 max_bytes=_MAX_RESPONSE):
    """Wait for a DBC-decoded batch; None waits until publication or teardown."""
    params = _signal_page_params(limit, signals, channel)
    params["timeout_ms"] = _event_timeout(timeout_ms)
    params["max_bytes"] = _byte_budget(max_bytes, True)
    return _data.call("wait_signals", params)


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

    def refresh(self, *, timeout_ms=None, max_bytes=_MAX_RESPONSE, wait_for_event=False):
        """Consume a byte-bounded page; wait_for_event permits a lease wait."""
        if type(wait_for_event) is not bool:
            raise TypeError("wait_for_event must be bool")
        try:
            if timeout_ms is None and not wait_for_event:
                page = poll_signals(signals=self._keys, channel=self._channel,
                                    max_bytes=max_bytes)
            else:
                page = wait_signals(signals=self._keys, channel=self._channel,
                                    timeout_ms=timeout_ms, max_bytes=max_bytes)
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


def run(*, on_frame=None, on_signal=None, on_batch=None, on_timer=None,
        on_loss=None, on_signal_loss=None, signals=None, cache=None, channel=None,
        interval_ms=100, poll_ms=20, batch_size=None, max_bytes=_MAX_RESPONSE,
        stop=None):
    """Wait for live batches and dispatch callbacks serially on this thread.

    The host wakes the wait on publication, or it returns at a deadline.
    poll_ms is retained as the stop-predicate check / busy-retry interval,
    not a live-data polling interval. The capture session owns sparse flush.
    on_batch receives the bounded page (including generation and loss).
    Timers remain Python orchestration timers, not native engineering jobs.
    """
    invoke = _EventRegistry._invoke

    if all(fn is None for fn in (on_frame, on_signal, on_batch, on_timer)) and cache is None:
        raise ValueError("at least one callback or cache is required")
    _channel_params(channel)
    if cache is not None and channel is not None:
        raise ValueError("choose the channel on SignalCache instead")
    if cache is not None and not isinstance(cache, SignalCache):
        raise TypeError("cache must be a SignalCache")
    if signals is not None:
        if cache is not None or (on_signal is None and on_batch is None):
            raise ValueError("signals requires on_signal or on_batch and no cache")
        signals = _signal_keys(signals)
    live = any(fn is not None for fn in (on_frame, on_signal, on_batch)) or cache is not None
    decoded = on_signal is not None or signals is not None or cache is not None
    if on_loss is not None and not live:
        raise ValueError("on_loss requires a live callback or cache")
    if on_signal_loss is not None and not decoded:
        raise ValueError("on_signal_loss requires decoded events")
    for fn in (on_frame, on_signal, on_batch, on_timer, on_loss, on_signal_loss, stop):
        if fn is not None:
            _EventRegistry._validate_handler(fn)
    if type(interval_ms) is not int or not 10 <= interval_ms <= 3600000:
        raise ValueError("interval_ms must be 10..3600000")
    if type(poll_ms) is not int or not 10 <= poll_ms <= 1000:
        raise ValueError("poll_ms must be 10..1000")
    _byte_budget(max_bytes, decoded)
    maximum = 4 if decoded else 32
    if batch_size is None:
        batch_size = maximum
    if type(batch_size) is not int or not 1 <= batch_size <= maximum:
        raise ValueError("invalid batch_size for the selected event type")
    if cache is not None and batch_size != maximum:
        raise ValueError("SignalCache uses its fixed bounded page size")
    period = interval_ms / 1000
    next_timer = time.monotonic() + period
    overflow = 0
    while stop is None or not invoke(stop):
        now = time.monotonic()
        if on_timer is not None and now >= next_timer:
            invoke(on_timer)
            now = time.monotonic()
            next_timer += (int((now - next_timer) / period) + 1) * period
            if stop is not None and invoke(stop):
                return
        _EventRegistry.report()
        timeout_ms = poll_ms if stop is not None else (
            1000 if on_timer is not None else None)
        if on_timer is not None:
            timeout_ms = min(timeout_ms, max(1, int((next_timer - now) * 1000) + 1))
        if not live:
            time.sleep(timeout_ms / 1000)
            continue
        try:
            if cache is not None:
                page = cache.refresh(timeout_ms=timeout_ms, max_bytes=max_bytes,
                                     wait_for_event=timeout_ms is None)
            elif decoded:
                page = wait_signals(batch_size, signals=signals, channel=channel,
                                    timeout_ms=timeout_ms, max_bytes=max_bytes)
            else:
                page = wait_can(batch_size, channel=channel, timeout_ms=timeout_ms,
                                max_bytes=max_bytes)
        except ScriptApiError as error:
            if error.code not in ("unavailable", "rate_limited"):
                raise
            # Explicit transient control-plane contention, not empty-queue polling.
            time.sleep((poll_ms if timeout_ms is None else min(timeout_ms, poll_ms)) / 1000)
            continue
        # Check cancellation before dispatching any callback from this wait.
        if stop is not None and invoke(stop):
            return
        lost = page["overflow_events"] != overflow
        if lost:
            overflow = page["overflow_events"]
            if on_loss is not None:
                invoke(on_loss, overflow)
                if stop is not None and invoke(stop):
                    return
        if on_batch is not None and (page["frames"] or lost):
            invoke(on_batch, page)
        for frame in page["frames"]:
            if stop is not None and invoke(stop):
                return
            if decoded and frame["signals_omitted"]:
                if on_signal_loss is not None:
                    invoke(on_signal_loss, frame["signals_omitted"], frame)
                elif on_signal is not None:
                    raise ScriptApiError("signal_page_truncated")
            if on_signal is not None:
                for signal in frame["signals"]:
                    if stop is not None and invoke(stop):
                        return
                    invoke(on_signal, signal, frame)
            if on_frame is not None:
                # A decoded callback may have requested a cooperative stop.
                if decoded and stop is not None and invoke(stop):
                    return
                invoke(on_frame, frame)


class _ReplayTimers:
    """Timers and message timeouts on the timeline of a replay.

    Each message first runs what was due before it. The position of the replay
    does the same for channels without messages, once the script has read
    everything up to there. Nothing depends on the speed of the replay.
    """

    def __init__(self, read, first, periods, routes, fire, stopped):
        self._read = read
        self._periods = periods  # nanoseconds by handler
        self._routes = routes  # channels by timeout handler; timers have none
        self._fire = fire  # with the handler and its time
        self._stopped = stopped
        self._timers = tuple(i for i in periods if i not in routes)
        self._deadlines = {}
        self._begun = set()
        self._now = None
        self._seen = {}
        # Channels that still deliver messages from before a jump back.
        self._stale = set()
        self._clock = first
        # A script that starts later has no timers for what it missed.
        self._floor = (first["pass"], first["time_ns"])

    def _start(self, time_ns):
        """Where timers begin that are first needed at `time_ns`."""
        number, floor = self._floor
        start = self._clock["start_ns"]
        if self._clock["pass"] == number and floor is not None:
            start = floor
        return time_ns if start is None else min(start, time_ns)

    def _begin(self, handlers, time_ns):
        start = self._start(time_ns)
        for i in handlers:
            self._begun.add(i)
            self._deadlines[i] = start + self._periods[i]

    def _run(self, handlers, time_ns):
        new = [i for i in handlers if i not in self._begun]
        if new:
            self._begin(new, time_ns)
        while True:
            due = min(((self._deadlines[i], i) for i in handlers
                       if self._deadlines.get(i, time_ns + 1) <= time_ns), default=None)
            if due is None or self._stopped():
                return
            at, i = due
            if i in self._routes:
                del self._deadlines[i]  # Once, until the message is back.
            else:
                self._deadlines[i] = at + self._periods[i]
            self._fire(i, at)

    def _timeouts(self, name):
        return [i for i, names in self._routes.items() if name in names]

    def _refresh(self):
        clock = self._read()
        if clock:
            self._clock = clock
        return bool(clock)

    def _move(self, name, time_ns):
        """The channel has reached this time; False if it jumped back."""
        last = self._seen.get(name)
        self._seen[name] = time_ns
        if last is None or time_ns >= last:
            return True
        self._begin(self._timeouts(name), time_ns)
        return False

    def message(self, name, timestamp_ns):
        """Runs what is due before a message; returns its time."""
        if timestamp_ns is None:
            return None
        channels = self._clock["channels"]
        entry = channels.get(name) if name is not None else next(iter(channels.values()), None)
        last = self._seen.get(name)
        offset = entry and entry["offset_ns"]
        if last is None or offset is None or timestamp_ns + offset < last:
            while not self._refresh():
                time.sleep(0.01)
            channels = self._clock["channels"]
            entry = channels.get(name) if name is not None else next(
                iter(channels.values()), None)
            offset = entry and entry["offset_ns"]
            if offset is None:
                return None
        time_ns = timestamp_ns + offset
        if not self._move(name, time_ns):
            if name in self._stale:
                self._stale.discard(name)
            else:
                self._stale = set(self._seen) - {name}
                self._now = time_ns
                self._begin(self._timers, time_ns)
        handlers = self._timeouts(name)
        if name not in self._stale and (self._now is None or time_ns >= self._now):
            self._now = time_ns
            handlers.extend(self._timers)
        self._run(handlers, time_ns)
        return time_ns

    def rearm(self, i, time_ns):
        if time_ns is not None:
            self._begun.add(i)
            self._deadlines[i] = time_ns + self._periods[i]

    def lost(self, name):
        """Messages are missing, perhaps the awaited one."""
        for i in self._timeouts(name):
            if i in self._deadlines and name in self._seen:
                self.rearm(i, self._seen[name])

    def poll(self, names):
        """Runs what is due where no message is waiting."""
        if not self._refresh() or self._clock["time_ns"] is None:
            return
        time_ns = self._clock["time_ns"]
        channels = self._clock["channels"]
        if self._clock["submitting"] and any(
                time_ns < last for last in (self._now, *self._seen.values())
                if last is not None):
            return  # The script has read the next message already; no jump back.

        def behind(name):
            if name is None:
                return any(entry["behind"] for entry in channels.values())
            return name not in channels or channels[name]["behind"]

        ready = [name for name in names if not behind(name)]
        for name in ready:
            self._move(name, time_ns)
        handlers = [i for i, wanted in self._routes.items()
                    if all(name in ready for name in wanted)]
        if len(ready) == len(names):
            self._stale.clear()
            if self._now is not None and time_ns < self._now:
                self._begin(self._timers, time_ns)
            self._now = time_ns
            handlers.extend(self._timers)
        self._run(handlers, time_ns)


class _EventRegistry:
    """Bounded convenience handlers over the existing authorized event loops."""

    # Handlers for events that protocol modules of the host report.
    _MODULES = ("uds", "uds_unanswered", "canopen_state", "canopen_emergency", "canopen_sdo")
    # Measures the handlers while a loop runs; None outside of a loop.
    observer = None
    # The event a handler runs for; signals it sets get its time.
    event = None

    def __init__(self, list_channels=None, find_signal=None, read_status=None,
                 watch_values=None, read_values=None, read_modules=None,
                 watch_objects=None, read_clock=None):
        self._handlers = []
        self._running = False
        # Cyclic messages and sequences end with the script, so run() may only wait.
        self.keep_alive = False
        # Host queries that let handlers without a channel observe all of them.
        self._list_channels = list_channels
        self._find_signal = find_signal
        self._read_status = read_status
        self._watch_values = watch_values
        self._read_values = read_values
        self._read_modules = read_modules
        self._watch_objects = watch_objects
        self._read_clock = read_clock

    def _available(self):
        """Names of all measurement channels, or None if there is no choice."""
        if self._list_channels is None:
            return None
        names = tuple(entry["name"] for entry in self._list_channels())
        return names if len(names) > 1 else None

    def _run_explicit(self, kwargs):
        """Explicit frame callbacks without a channel receive every channel."""
        events = ("on_frame", "on_signal", "on_batch", "on_timer", "cache")
        if self.keep_alive and all(kwargs.get(name) is None for name in events):
            # Nothing to receive: only what the host sends needs the script.
            def idle():
                pass

            idle.canexus_dispatch = True
            return run(**{**kwargs, "on_timer": idle, "interval_ms": 1000})
        single = ("signals", "cache", "on_signal", "on_signal_loss")
        live = kwargs.get("on_frame") is not None or kwargs.get("on_batch") is not None
        names = None
        if (live and kwargs.get("channel") is None
                and all(kwargs.get(name) is None for name in single)):
            names = self._available()
        kwargs = self._explicit_replay(kwargs, names)
        if names is None:
            return run(**kwargs)
        options = {key: value for key, value in kwargs.items()
                   if key not in ("channel", *single)}
        options["stop_check_ms"] = options.pop("poll_ms", 20)
        on_loss = options.pop("on_loss", None)
        if on_loss is not None:
            totals = {}

            def total_loss(name, total):
                totals[name] = total
                return on_loss(sum(totals.values()))

            total_loss.__name__ = getattr(on_loss, "__name__", type(on_loss).__name__)
            options["on_loss"] = total_loss
        return run_can_channels(names, **options)

    def _explicit_replay(self, kwargs, names):
        """The callbacks of run() with a timer on the timeline of a replay."""
        timer, interval = kwargs.get("on_timer"), kwargs.get("interval_ms", 100)
        if timer is None or type(interval) is not int or not 10 <= interval <= 3600000:
            return kwargs  # Nothing to do, or run() reports the mistake.
        given = {name: kwargs.get(name) for name in ("on_frame", "on_signal", "on_batch")}
        stop = kwargs.get("stop")
        for function in (timer, stop, *given.values()):
            if function is not None:
                self._validate_handler(function)

        def stopped():
            return stop is not None and self._invoke(stop)

        replay = self._replay_timers(
            {0: interval * 1_000_000}, {}, lambda _, at: self._invoke(timer, event={"timeline_ns": at}), stopped)
        if replay is None:
            return kwargs
        cache = kwargs.get("cache")
        channel = kwargs.get("channel") if cache is None else getattr(cache, "_channel", None)
        live = cache is not None or any(fn is not None for fn in given.values())
        waited = names if names is not None else (channel,) * live

        def before(frame):
            replay.message(channel if names is None else frame["logical_channel"],
                           frame["timestamp_ns"])

        def on_timer():
            if not stopped():
                replay.poll(waited)

        def on_batch(page):
            if page["frames"]:
                before(page["frames"][0])
            if not stopped():
                self._invoke(given["on_batch"], page)

        def on_signal(signal, frame):
            before(frame)
            if not stopped():
                self._invoke(given["on_signal"], signal, frame)

        def on_frame(frame):
            before(frame)
            if given["on_frame"] is not None and not stopped():
                self._invoke(given["on_frame"], frame)

        for function in (on_timer, on_batch, on_signal, on_frame):
            function.canexus_dispatch = True
        kwargs = {**kwargs, "on_timer": on_timer, "interval_ms": 50}
        if live:
            kwargs["on_frame"] = on_frame
        for name, function in (("on_batch", on_batch), ("on_signal", on_signal)):
            if given[name] is not None:
                kwargs[name] = function
        return kwargs

    @staticmethod
    def _validate_handler(function):
        import inspect

        if not callable(function):
            raise TypeError("event handler must be callable")
        for candidate in (function, getattr(function, "__call__", None)):
            if (inspect.iscoroutinefunction(candidate)
                    or inspect.isasyncgenfunction(candidate)
                    or inspect.isgeneratorfunction(candidate)):
                raise TypeError("event handlers must be synchronous functions")

    @staticmethod
    def _invoke(function, *args, event=None):
        import inspect

        observer = _EventRegistry.observer
        outer = _EventRegistry.event
        if event is None:
            event = next((arg for arg in reversed(args)
                          if isinstance(arg, dict) and "timestamp_ns" in arg), None)
        # A loop that wraps its handlers calls some without an event.
        _EventRegistry.event = event if event is not None else outer
        try:
            if observer is None:
                result = function(*args)
            else:
                result = observer.measure(function, args)
        finally:
            _EventRegistry.event = outer
        # A regular wrapper or callable may hide an async/generator body.
        # Never silently discard an unexecuted callback or stop predicate.
        if inspect.iscoroutine(result) or inspect.isgenerator(result):
            result.close()
            raise TypeError("event handler returned deferred execution")
        if inspect.isawaitable(result) or inspect.isasyncgen(result):
            raise TypeError("event handler returned deferred execution")
        return result

    @staticmethod
    def report():
        if _EventRegistry.observer is not None:
            _EventRegistry.observer.report()

    def _register(self, kind, channel, key, direction, period):
        _channel_params(channel)

        def decorate(function):
            if self._running:
                raise RuntimeError("cannot register during an event loop")
            self._validate_handler(function)
            if len(self._handlers) >= 64:
                raise ValueError("at most 64 registered handlers")
            self._handlers.append((kind, channel, key, direction, period, function))
            return function

        return decorate

    @staticmethod
    def _period(milliseconds):
        if type(milliseconds) is not int or not 10 <= milliseconds <= 3600000:
            raise ValueError("interval must be 10..3600000 ms")
        return milliseconds

    @staticmethod
    def _message_key(can_id, extended, direction):
        if direction not in (None, "rx", "tx"):
            raise ValueError("direction must be rx, tx or None")
        return signal_key(can_id, "_", extended=extended)[:2]

    def on_message(self, *, can_id, channel=None, extended=False, direction="rx"):
        """Register a handler for an exact typed CAN ID and optional direction."""
        key = self._message_key(can_id, extended, direction)
        return self._register("message", channel, key, direction, None)

    def on_signal(self, name, *, can_id, channel=None, extended=False):
        """Register a handler receiving a selected decoded signal and its frame."""
        key = signal_key(can_id, name, extended=extended)
        return self._register("signal", channel, key, None, None)

    def on_signal_change(self, name, *, can_id, channel=None, extended=False):
        """Register a handler receiving old and new observed physical values."""
        key = signal_key(can_id, name, extended=extended)
        return self._register("change", channel, key, None, None)

    def on_timer(self, *, interval_ms):
        """Register a periodic worker-monotonic orchestration timer."""
        return self._register("timer", None, None, None, self._period(interval_ms))

    def on_channel_state(self, *, channel=None):
        """Register a handler for the error state of the CAN controllers."""
        _channel_params(channel)
        return self._register("state", None, channel, None, None)

    def on_recording(self):
        """Register a handler for the start and the end of a recording."""
        return self._register("recording", None, None, None, None)

    def on_value(self, name, *, ecu=None, file=None):
        """Register a handler for the samples of one measured value."""
        selector = _value_selector(name, ecu, file)
        return self._register("value", None, tuple(selector.values()), None, None)

    def on_uds(self, *, service=None, did=None, channel=None):
        """Register a handler for answered diagnostic requests."""
        return self._on_uds("uds", service, did, channel)

    def on_uds_unanswered(self, *, service=None, did=None, channel=None):
        """Register a handler for diagnostic requests without a final answer."""
        return self._on_uds("uds_unanswered", service, did, channel)

    def _on_uds(self, kind, service, did, channel):
        for number, limit in ((service, 0xFF), (did, 0xFFFF)):
            if number is not None and (type(number) is not int or not 0 <= number <= limit):
                raise ValueError("service must be 0..0xFF and did 0..0xFFFF")
        _channel_params(channel)
        wanted = {"service": service, "did": did, "channel": channel}
        return self._register_module(kind, wanted)

    def _register_module(self, kind, wanted):
        return self._register(kind, None, tuple(
            (name, value) for name, value in wanted.items() if value is not None), None, None)

    def _on_canopen(self, kind, node, channel, **others):
        self._check_object(node, **others)
        _channel_params(channel)
        return self._register_module(kind, {"node": node, "channel": channel, **others})

    @staticmethod
    def _check_object(node, index=None, subindex=None):
        if node is not None and (type(node) is not int or not 1 <= node <= 127):
            raise ValueError("node must be 1..127")
        for number, limit in ((index, 0xFFFF), (subindex, 0xFF)):
            if number is not None and (type(number) is not int or not 0 <= number <= limit):
                raise ValueError("index must be 0..0xFFFF and subindex 0..0xFF")

    def on_canopen_state(self, *, node=None, channel=None):
        """Register a handler for boot-ups and state changes of CANopen nodes."""
        return self._on_canopen("canopen_state", node, channel)

    def on_canopen_emergency(self, *, node=None, channel=None):
        """Register a handler for the emergency messages of CANopen nodes."""
        return self._on_canopen("canopen_emergency", node, channel)

    def on_canopen_sdo(self, *, node=None, index=None, subindex=None, channel=None):
        """Register a handler for SDO transfers that ended."""
        return self._on_canopen("canopen_sdo", node, channel, index=index, subindex=subindex)

    def on_canopen_pdo(self, *, node=None, index=None, subindex=None, channel=None):
        """Register a handler for the values of objects in PDOs."""
        self._check_object(node, index, subindex)
        return self._register("pdo", channel, (node, index, subindex), None, None)

    def on_message_timeout(self, *, can_id, timeout_ms, channel=None,
                           extended=False, direction="rx"):
        """Notify once per absence of matching observed messages until rearmed."""
        key = self._message_key(can_id, extended, direction)
        return self._register("timeout", channel, key, direction,
                              self._period(timeout_ms))

    def run(self, **kwargs):
        """Dispatch events until the measurement ends or stop() returns true.

        See _run. The end of the measurement is a normal return, so code
        after canexus.run() can clean up.
        """
        try:
            return self._run(**kwargs)
        except ScriptApiError as error:
            if error.code != "stale_handle":
                raise
            return None

    def _replay_timers(self, periods, routes, fire, stopped):
        """Timers of a replay, or None if the clock of the computer counts."""
        if not periods or self._read_clock is None:
            return None
        while (first := self._read_clock()) is False:
            time.sleep(0.01)
        if first is None:
            return None
        return _ReplayTimers(self._read_clock, first, periods, routes, fire, stopped)

    def _run(self, **kwargs):
        """Dispatch events until the measurement ends or stop() returns true.

        Handlers without a channel observe every channel of the measurement;
        run(channel=...) restricts them to one. Without registered handlers
        the explicit callbacks of the call are used.
        """
        if not self._handlers:
            return self._run_explicit(kwargs)
        if self._running:
            raise RuntimeError("event loop already running")
        allowed = {"channel", "stop", "poll_ms", "batch_size", "max_bytes",
                   "on_loss", "on_signal_loss"}
        if set(kwargs) - allowed:
            raise TypeError("registered handlers cannot be mixed with explicit callbacks")
        channel = kwargs.pop("channel", None)
        _channel_params(channel)
        stop = kwargs.get("stop")
        loss_handler = kwargs.pop("on_loss", None)
        omission_handler = kwargs.pop("on_signal_loss", None)
        for function in (stop, loss_handler, omission_handler):
            if function is not None:
                self._validate_handler(function)
        handlers = tuple(self._handlers)
        channels = tuple(dict.fromkeys(h[1] for h in handlers if h[1] is not None))
        if channel is not None and any(name != channel for name in channels):
            raise ValueError("run(channel=...) conflicts with registered channels")
        available = None
        # Handlers that do not wait for frames of a channel.
        detached = ("timer", "state", "recording", "value", *self._MODULES)
        watchers = tuple(h for h in handlers if h[0] in ("state", "recording"))
        if channel is None and any(h[0] not in detached and h[1] is None for h in handlers):
            available = self._available()

        # Mapped objects of each PDO handler, by the frame that carries them.
        mapped = {}

        def route(position, handler):
            kind, name, key = handler[:3]
            if kind in detached:
                return ()
            if kind == "pdo":
                mapped[position] = self._watch_objects(
                    dict(zip(("node", "index", "subindex"), key)),
                    name if name is not None else channel, not mapped)
                if name is None and available is not None:
                    return tuple(dict.fromkeys(entry[0] for entry in mapped[position]))
            if name is not None or available is None:
                return (name,)
            if kind in ("signal", "change"):
                found = tuple(self._find_signal(key))
                if not found:
                    raise ScriptApiError("unknown_signal")
                return found
            return available

        routes = tuple(route(i, handler) for i, handler in enumerate(handlers))
        # Callback arguments follow the script, not the number of channels
        # the measurement happens to have.
        loss_by_channel = len(channels) > 1
        channels = tuple(dict.fromkeys(
            name for names in routes for name in names if name is not None))
        multi = len(channels) > 1
        losses = {}
        if multi:
            if len(channels) > 8:
                raise ValueError("select at most 8 logical channels")
            if any(None in names for names in routes):
                raise ValueError("multi-channel handlers require explicit logical channels")
        else:
            channel = channel if channel is not None else next(iter(channels), None)

        def identity(name, key):
            return (name, key) if multi else key

        signal_keys = tuple(dict.fromkeys(
            identity(name, h[2]) for h, names in zip(handlers, routes)
            if h[0] in ("signal", "change") for name in names
        ))
        if len(signal_keys) > 16:
            raise ValueError("at most 16 distinct selected signals")
        signals_by_channel = {}
        if multi:
            for name, key in signal_keys:
                signals_by_channel.setdefault(name, []).append(key)
        # Pre-index exact typed identities once, rather than scan all
        # registered handlers on every frame or decoded sample.
        frame_handlers = {}
        signal_handlers = {}
        for i, handler in enumerate(handlers):
            kind = handler[0]
            if kind == "pdo":
                carriers = {}
                for name, can_id, extended, *place in mapped[i]:
                    carriers.setdefault(identity(name, (can_id, extended)), []).append(place)
                for key in carriers:
                    frame_handlers.setdefault(key, []).append(i)
                mapped[i] = carriers
                continue
            index = frame_handlers if kind in ("message", "timeout") else signal_handlers
            for name in routes[i]:
                index.setdefault(identity(name, handler[2]), []).append(i)
        periods = {i: h[4] / 1000 for i, h in enumerate(handlers)
                   if h[4] is not None}
        if loss_handler is not None and not (frame_handlers or signal_keys):
            raise ValueError("on_loss requires a live handler")
        if omission_handler is not None and not signal_keys:
            raise ValueError("on_signal_loss requires a signal handler")
        modules = tuple(h for h in handlers if h[0] in self._MODULES)
        watched = {h[2] for h in watchers if h[2] is not None}
        watched.update(dict(h[2])["channel"] for h in modules if "channel" in dict(h[2]))
        if watched and watched - {entry["name"] for entry in self._list_channels()}:
            raise ScriptApiError("unknown_channel")
        # One function can have several names; one name several functions.
        listeners = {}
        for handler in handlers:
            if handler[0] == "value":
                listeners.setdefault(handler[2], []).append(handler[5])
        value_position = self._watch_values(
            [dict(zip(("name", "ecu", "file"), key)) for key in listeners]
        ) if listeners else None
        listeners = tuple(listeners.values())
        # Only changes from here on; channels() tells the state before.
        position = self._read_status(None)[0] if watchers else None
        module_position = self._read_modules(None)[0] if modules else None
        previous = {}
        now = time.monotonic()
        status_due = now
        modules_due = now
        values_due = now
        deadlines = {i: now + period for i, period in periods.items()}

        def stopped():
            return stop is not None and self._invoke(stop)

        replay = self._replay_timers(
            {i: handlers[i][4] * 1_000_000 for i in periods},
            {i: routes[i] if multi else (channel,) for i in periods
             if handlers[i][0] == "timeout"},
            lambda i, at: self._invoke(handlers[i][5], event={"timeline_ns": at}), stopped)

        def dispatch_frame(frame):
            key = identity(frame["logical_channel"] if multi else channel,
                           (frame["can_id"], frame["extended"]))
            if replay is not None:
                at = replay.message(key[0] if multi else channel, frame["timestamp_ns"])
            direction = frame["direction"]
            pdos = dict(frame.pop("pdo", ()))
            matches = [i for i in frame_handlers.get(key, ())
                       if handlers[i][3] in (None, direction)]
            if not matches:
                return
            event = {"timestamp_ns": frame.get("timestamp_ns"),
                     "channel": key[0] if multi else channel}
            now = time.monotonic()
            for i in matches:
                if handlers[i][0] == "timeout":
                    if replay is not None:
                        replay.rearm(i, at)
                    else:
                        deadlines[i] = now + periods[i]
            for i in matches:
                if stopped():
                    return
                if handlers[i][0] == "message":
                    self._invoke(handlers[i][5], frame, event=event)
                elif handlers[i][0] == "pdo":
                    for number, position, described in mapped[i][key]:
                        if number not in pdos:
                            continue  # Another frame format than the PDO.
                        if stopped():
                            return
                        self._invoke(handlers[i][5], {
                            **described, "value": pdos[number][position],
                            "direction": direction, "timestamp_ns": frame["timestamp_ns"]},
                            event=event)

        def dispatch_signal(signal, frame):
            key = identity(frame["logical_channel"] if multi else channel,
                           (frame["can_id"], frame["extended"], signal["name"]))
            if replay is not None:
                replay.message(key[0] if multi else channel, frame["timestamp_ns"])
            event = {"timestamp_ns": frame.get("timestamp_ns"),
                     "channel": key[0] if multi else channel}
            old = previous.get(key)
            value = signal.get("physical")
            if value is None:
                previous.pop(key, None)
            else:
                previous[key] = value
            for i in signal_handlers.get(key, ()):
                if stopped():
                    return
                kind, _, _, _, _, function = handlers[i]
                if kind == "signal":
                    self._invoke(function, signal, frame, event=event)
                elif kind == "change" and old is not None and value is not None and old != value:
                    self._invoke(function, old, value, event=event)

        def dispatch_status():
            nonlocal position, status_due
            now = time.monotonic()
            if now < status_due:
                return
            status_due = now + 0.05
            position, changes = self._read_status(position)
            for change in changes:
                for kind, _, name, _, _, function in watchers:
                    if stopped():
                        return
                    if kind == "recording":
                        if "recording" in change:
                            self._invoke(function, change["recording"])
                    elif "channel" in change and name in (None, change["channel"]):
                        self._invoke(function, change["channel"], change["old"], change["new"])

        def dispatch_modules():
            nonlocal module_position, modules_due
            now = time.monotonic()
            if now < modules_due:
                return
            modules_due = now + 0.05
            more = True
            for _ in range(8):
                if not more or stopped():
                    return
                module_position, more, events = self._read_modules(module_position)
                for kind, event in events:
                    for wanted, _, conditions, _, _, function in modules:
                        if wanted != kind or any(
                                event[name] != value for name, value in conditions):
                            continue
                        if stopped():
                            return
                        # Payloads travel as text; every handler owns its dict.
                        self._invoke(function, {
                            name: bytes.fromhex(value)
                            if name in ("request", "response", "data") and value is not None
                            else value for name, value in event.items()})

        def dispatch_values():
            nonlocal value_position, values_due
            now = time.monotonic()
            if now < values_due:
                return
            values_due = now + 0.05
            # A few pages at a time, so that frames and timers get their turn.
            more = True
            for _ in range(8):
                if not more or stopped():
                    return
                value_position, more, samples = self._read_values(value_position)
                for asked, sample in samples:
                    for index in asked:
                        for function in listeners[index]:
                            if stopped():
                                return
                            self._invoke(function, sample)

        def dispatch_timer():
            if watchers:
                dispatch_status()
            if listeners:
                dispatch_values()
            if modules:
                dispatch_modules()
            if replay is not None:
                if not stopped():
                    replay.poll(channels if multi else (channel,) * bool(
                        frame_handlers or signal_keys))
                return
            for i, period in periods.items():
                if stopped():
                    return
                now = time.monotonic()
                deadline = deadlines.get(i)
                if deadline is None or now < deadline:
                    continue
                if handlers[i][0] == "timeout":
                    del deadlines[i]
                else:
                    deadlines[i] = deadline + (int((now - deadline) / period) + 1) * period
                self._invoke(handlers[i][5])

        def reset_previous(name):
            if multi:
                for key in tuple(previous):
                    if key[0] == name:
                        del previous[key]
            else:
                previous.clear()

        def dispatch_channel_loss(name, total):
            reset_previous(name)
            if replay is not None:
                replay.lost(name)
            now = time.monotonic()
            for i in tuple(deadlines):
                if handlers[i][0] == "timeout" and (not multi or name in routes[i]):
                    deadlines[i] = now + periods[i]
            if loss_handler is not None and not stopped():
                if loss_by_channel:
                    self._invoke(loss_handler, name, total)
                else:
                    losses[name] = total
                    self._invoke(loss_handler, sum(losses.values()))

        def dispatch_loss(total):
            dispatch_channel_loss(channel, total)

        def dispatch_omission(count, frame):
            reset_previous(frame["logical_channel"] if multi else channel)
            if stopped():
                return
            if omission_handler is None:
                raise ScriptApiError("signal_page_truncated")
            self._invoke(omission_handler, count, frame)

        for function in (stopped, dispatch_frame, dispatch_signal, dispatch_timer,
                         dispatch_values, dispatch_modules, dispatch_channel_loss, dispatch_loss,
                         dispatch_omission):
            # Not a handler of the script; never named as the longest one.
            function.canexus_dispatch = True

        # Reuse the legacy loop's timer and wait deadlines. A 10 ms floor
        # avoids a busy loop for relatively prime intervals.
        from math import gcd
        polled = bool(watchers or listeners or modules or replay is not None)
        intervals = [50] * polled
        if replay is None:
            intervals += [h[4] for h in handlers if h[4] is not None]
        tick = max(10, gcd(*intervals)) if intervals else 100
        if stop is not None:
            kwargs["stop"] = stopped
        self._running = True
        try:
            if multi:
                stop_check_ms = kwargs.pop("poll_ms", 20)
                if type(stop_check_ms) is not int or not 10 <= stop_check_ms <= 1000:
                    raise ValueError("poll_ms must be 10..1000")
                return run_can_channels(
                    channels,
                    on_frame=dispatch_frame if frame_handlers or replay is not None else None,
                    on_signal=dispatch_signal if signal_keys else None,
                    signals_by_channel=signals_by_channel or None,
                    on_timer=dispatch_timer if intervals else None,
                    interval_ms=tick,
                    on_loss=dispatch_channel_loss if frame_handlers or signal_keys else None,
                    on_signal_loss=dispatch_omission if signal_keys else None,
                    stop_check_ms=stop_check_ms,
                    **kwargs,
                )
            return run(
                channel=channel,
                on_frame=dispatch_frame if frame_handlers or (
                    signal_keys and replay is not None) else None,
                on_signal=dispatch_signal if signal_keys else None,
                signals=signal_keys or None,
                on_timer=dispatch_timer if intervals else None,
                interval_ms=tick,
                on_loss=dispatch_loss if frame_handlers or signal_keys else None,
                on_signal_loss=dispatch_omission if signal_keys else None,
                **kwargs,
            )
        finally:
            self._running = False


class _LoadObserver:
    """Longest handler call and garbage collection pause of the event loops.

    The host shows them to the user. Reported before the loop waits again: at
    most once per second, after a call of 100 ms or more, and at the end.
    """

    _PERIOD_NS = 1_000_000_000
    _LONG_NS = 100_000_000

    def __init__(self, send):
        self._send = send
        self._loops = 0
        self._sent = None
        self._collecting = None
        # Never reset: a report may leave from a loop inside of a handler.
        self._calls = 0
        self._clear()

    def _clear(self):
        self._longest = 0
        self._name = ""
        self._pause = 0

    def _collected(self, phase, _info):
        now = time.perf_counter_ns()
        if phase == "start":
            self._collecting = now
        elif self._collecting is not None:
            self._pause = max(self._pause, now - self._collecting)
            self._collecting = None

    def measure(self, function, args):
        # A handler inside of another call counts, the call around it does not.
        calls = self._calls
        started = time.perf_counter_ns()
        try:
            return function(*args)
        finally:
            if self._calls == calls:
                self._calls = calls + 1
                duration = time.perf_counter_ns() - started
                if duration > self._longest and not getattr(
                        function, "canexus_dispatch", False):
                    self._longest = duration
                    name = getattr(function, "__name__", None)
                    self._name = name if isinstance(name, str) else type(function).__name__

    def report(self, last=False):
        """Send the longest times since the last report, if it is time to."""
        if not self._name and not self._pause:
            return
        now = time.perf_counter_ns()
        if (not last and self._sent is not None and self._longest < self._LONG_NS
                and now - self._sent < self._PERIOD_NS):
            return
        self._sent = now
        name = self._name[:64].encode("utf-8", "replace").decode("utf-8")
        report = {"callback_us": self._longest // 1000, "callback": name,
                  "collection_us": self._pause // 1000}
        self._clear()
        try:
            self._send("report_load", report)
        except ScriptApiError:
            # Only information. The loop itself finds out about a lost host.
            pass

    def watch(self, loop):
        """The same event loop, measured while it runs."""
        import functools
        import gc

        @functools.wraps(loop)
        def watched(*args, **kwargs):
            self._loops += 1
            if self._loops == 1:
                self._clear()
                gc.callbacks.append(self._collected)
                _EventRegistry.observer = self
            try:
                return loop(*args, **kwargs)
            finally:
                self._loops -= 1
                if self._loops == 0:
                    _EventRegistry.observer = None
                    if self._collected in gc.callbacks:
                        gc.callbacks.remove(self._collected)
                    self.report(last=True)

        return watched


_events = _EventRegistry(channels, _signal_channels, _status_changes,
                         _watch_values, _read_values, _module_events, _mapped_objects,
                         _replay_clock)
_load = _LoadObserver(_call)


# Inject only the host-owned API into the interpreter. No ECU-side install.
sdk = types.ModuleType("canexus")
sdk.__doc__ = "Internal CANexus-Studio script API, IPC revision 1."
sdk.ScriptApiError = ScriptApiError
sdk.ping = ping
sdk.project_info = project_info
sdk.write = write
sdk.send = send
sdk.send_signals = send_signals
sdk.send_cyclic = send_cyclic
sdk.send_signals_cyclic = send_signals_cyclic
sdk.CyclicMessage = CyclicMessage
sdk.SendSequence = SendSequence
sdk.UdsError = UdsError
sdk.read_did = read_did
sdk.read_dtcs = read_dtcs
sdk.trace = trace
sdk.channels = channels
sdk.values = values
sdk.value = value
sdk.set_signal = set_signal
sdk.subscription_stats = subscription_stats
sdk.transport_info = transport_info
sdk.transport_capabilities = transport_capabilities
sdk.buffer_capabilities = buffer_capabilities
sdk.CanBatch = CanBatch
sdk.wait_can_buffer = wait_can_buffer
sdk.run_can_batches = _load.watch(run_can_batches)
sdk.poll_can = poll_can
sdk.wait_can = wait_can
sdk.wait_can_any = wait_can_any
sdk.run_can_channels = _load.watch(run_can_channels)
sdk.poll_signals = poll_signals
sdk.wait_signals = wait_signals
sdk.signal_key = signal_key
sdk.SignalCache = SignalCache
sdk.on_message = _events.on_message
sdk.on_signal = _events.on_signal
sdk.on_signal_change = _events.on_signal_change
sdk.on_timer = _events.on_timer
sdk.on_channel_state = _events.on_channel_state
sdk.on_recording = _events.on_recording
sdk.on_value = _events.on_value
sdk.on_uds = _events.on_uds
sdk.on_uds_unanswered = _events.on_uds_unanswered
sdk.on_canopen_state = _events.on_canopen_state
sdk.on_canopen_emergency = _events.on_canopen_emergency
sdk.on_canopen_sdo = _events.on_canopen_sdo
sdk.on_canopen_pdo = _events.on_canopen_pdo
sdk.on_message_timeout = _events.on_message_timeout
sdk.run = _load.watch(_events.run)
if not _offline:
    _install_runtime_support(sdk)
    sys.modules["canexus"] = sdk

    script = sys.argv[1]
    _managed_mode = len(sys.argv) == 3 and sys.argv[2] in (
        "--canexus-tests", "--canexus-prepare"
    )
    sys.argv = [script]
    if not _managed_mode:
        sys.path.insert(0, os.path.dirname(script))
        runpy.run_path(script, run_name="__main__")
