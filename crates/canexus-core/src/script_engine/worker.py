"""Internal worker bootstrap; loaded by the Rust supervisor, not the project."""
import json
import os
import runpy
import sys
import threading
import types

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


# Inject only the host-owned API into the interpreter. No ECU-side install.
sdk = types.ModuleType("canexus")
sdk.__doc__ = "Internal CANexus-Studio script API, IPC revision 1."
sdk.ScriptApiError = ScriptApiError
sdk.ping = ping
sdk.project_info = project_info
sdk.trace = trace
sys.modules["canexus"] = sdk

script = sys.argv[1]
sys.argv = [script]
sys.path.insert(0, os.path.dirname(script))
runpy.run_path(script, run_name="__main__")
