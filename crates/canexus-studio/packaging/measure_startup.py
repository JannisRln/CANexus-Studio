#!/usr/bin/env python3
"""Sample packaged Linux startup, main-process RSS, and short virtual capture."""

import argparse
import json
import os
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


CAPTURE_STATUS = re.compile(
    r"Accepted (\d+)\s+RAM rejected (\d+)\s+Queue lost (\d+)\s+Trace evicted (\d+)"
)
READY_CONTROLS = {
    ("button", "Start"),
    ("label", "Stopped"),
    ("entry", "CAN ID"),
}


def walk(node):
    yield node
    for index in range(node.get_child_count()):
        child = node.get_child_at_index(index)
        if child is not None:
            yield from walk(child)


def nodes():
    try:
        return list(walk(Atspi.get_desktop(0)))
    except GLib.Error:
        return []


def node_label(node):
    try:
        return node.get_role_name(), node.get_name() or ""
    except GLib.Error:
        return "", ""


def wait_for(predicate, description, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        current = nodes()
        for node in current:
            if predicate(*node_label(node)):
                return node, current
        time.sleep(0.05)
    raise RuntimeError(f"Timed out waiting for {description} ({timeout:g}s)")


def process_rss_kib(pid):
    with open(f"/proc/{pid}/status", encoding="ascii") as status:
        for line in status:
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    raise RuntimeError(f"Could not read VmRSS for process {pid}")


def capture_counters(current):
    for node in current:
        role, name = node_label(node)
        match = CAPTURE_STATUS.fullmatch(name) if role == "label" else None
        if match:
            return {
                "accepted": int(match.group(1)),
                "ram_rejected": int(match.group(2)),
                "queue_lost": int(match.group(3)),
                "trace_evicted": int(match.group(4)),
            }
    return None


def visible_window(pid, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = subprocess.run(
            ["xdotool", "search", "--onlyvisible", "--all", "--pid", str(pid),
             "--name", "^CANexus Studio$"],
            capture_output=True, check=False, text=True, timeout=2,
        )
        if result.stdout.strip():
            return result.stdout.splitlines()[0]
        time.sleep(0.025)
    raise RuntimeError(f"No visible CANexus Studio window for process {pid} within {timeout:g}s")


def run_sample(binary, index, timeout, capture_seconds):
    start_ns = time.monotonic_ns()
    app = subprocess.Popen([str(binary), "--demo-workspace"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        window = visible_window(app.pid, timeout)
        visible_ns = time.monotonic_ns()
        subprocess.run(["xdotool", "windowfocus", window], check=True, timeout=3,
                       stdout=subprocess.DEVNULL)

        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            current = nodes()
            if READY_CONTROLS.issubset({node_label(node) for node in current}):
                break
            if app.poll() is not None:
                raise RuntimeError(f"Application exited before native-ready: {app.returncode}")
            time.sleep(0.05)
        else:
            raise RuntimeError(f"AT-SPI native-ready controls did not appear within {timeout:g}s")
        ready_ns = time.monotonic_ns()
        time.sleep(2.0)
        idle_rss = process_rss_kib(app.pid)

        start = next(node for node in current if node_label(node) == ("button", "Start"))
        if not start.do_action(0):
            raise RuntimeError("AT-SPI could not invoke Start")
        wait_for(lambda role, name: (role, name) == ("label", "Capturing"),
                 "Capturing status", timeout)
        capture_start = time.monotonic()
        capture_deadline = capture_start + capture_seconds
        capture_rss_max = process_rss_kib(app.pid)
        while time.monotonic() < capture_deadline:
            capture_rss_max = max(capture_rss_max, process_rss_kib(app.pid))
            time.sleep(min(0.1, max(0.0, capture_deadline - time.monotonic())))
        capture_elapsed = time.monotonic() - capture_start
        capture_rss_end = process_rss_kib(app.pid)
        counters = capture_counters(nodes())
        if not counters or counters["accepted"] == 0:
            raise RuntimeError(f"Virtual capture produced no accepted events: {counters}")
        losses = ("ram_rejected", "queue_lost", "trace_evicted")
        if any(counters[name] != 0 for name in losses):
            raise RuntimeError(f"Virtual capture reported losses: {counters}")

        stop, _ = wait_for(lambda role, name: (role, name) == ("button", "Stop"),
                           "Stop control", timeout)
        if not stop.do_action(0):
            raise RuntimeError("AT-SPI could not invoke Stop")
        wait_for(lambda role, name: (role, name) == ("label", "Stopped"),
                 "Stopped status", timeout)
        result = {
            "sample": index,
            "pid": app.pid,
            "startup_visible_ms": round((visible_ns - start_ns) / 1e6, 3),
            "startup_native_ready_ms": round((ready_ns - start_ns) / 1e6, 3),
            "rss_idle_kib": idle_rss,
            "rss_capture_max_kib": capture_rss_max,
            "rss_capture_end_kib": capture_rss_end,
            "capture_seconds": round(capture_elapsed, 3),
            "capture_counters": counters,
            "capture_stopped_verified": True,
        }
        print(json.dumps(result, sort_keys=True), flush=True)
        return result
    finally:
        if app.poll() is None:
            app.terminate()
            try:
                app.wait(timeout=3)
            except subprocess.TimeoutExpired:
                app.kill()
                app.wait(timeout=3)


def worker(args):
    global Atspi, GLib
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib

    subprocess.run(
        ["gdbus", "call", "--session", "--dest", "org.a11y.Bus", "--object-path",
         "/org/a11y/bus", "--method", "org.freedesktop.DBus.Properties.Set",
         "org.a11y.Status", "IsEnabled", "<true>"],
        check=True, timeout=10, stdout=subprocess.DEVNULL,
    )
    Atspi.init()
    rows = [run_sample(args.binary, index, args.timeout, args.capture_seconds)
            for index in range(1, args.runs + 1)]
    summaries = {}
    for field in ("startup_visible_ms", "startup_native_ready_ms", "rss_idle_kib",
                  "rss_capture_max_kib", "rss_capture_end_kib"):
        values = [row[field] for row in rows]
        summaries[field] = {
            "median": statistics.median(values),
            "min": min(values),
            "max": max(values),
        }
    print(json.dumps({"summary": summaries}, sort_keys=True), flush=True)
    print(f"Completed {len(rows)} fresh-process samples.", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="packaged canexus-studio executable")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--capture-seconds", type=float, default=2.5)
    parser.add_argument("--timeout", type=float, default=15.0,
                        help="per-window and per-accessibility-state timeout")
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    if not os.access(args.binary, os.X_OK):
        parser.error(f"not executable: {args.binary}")
    if not 1 <= args.runs <= 10:
        parser.error("--runs must be between 1 and 10")
    if not 0.5 <= args.capture_seconds <= 10:
        parser.error("--capture-seconds must be between 0.5 and 10")
    if not 2 <= args.timeout <= 60:
        parser.error("--timeout must be between 2 and 60")
    if args.worker:
        worker(args)
        return

    required = ("xvfb-run", "dbus-run-session", "gdbus", "xdotool")
    missing = [name for name in required if shutil.which(name) is None]
    if missing:
        parser.error("required command(s) missing: " + ", ".join(missing))
    environment = os.environ.copy()
    for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
        environment.pop(name, None)
    environment["LIBGL_ALWAYS_SOFTWARE"] = "1"
    environment["WINIT_X11_SCALE_FACTOR"] = "1"
    environment["XDG_SESSION_TYPE"] = "x11"
    environment["GSETTINGS_BACKEND"] = "memory"
    with tempfile.TemporaryDirectory(prefix="canexus-startup-") as temporary:
        root = Path(temporary)
        environment["HOME"] = str(root)
        runtime = root / "runtime"
        runtime.mkdir(mode=0o700)
        environment["XDG_RUNTIME_DIR"] = str(runtime)
        for variable, leaf in (("XDG_CACHE_HOME", "cache"),
                               ("XDG_CONFIG_HOME", "config"),
                               ("XDG_STATE_HOME", "state"),
                               ("MESA_SHADER_CACHE_DIR", "mesa-cache")):
            path = root / leaf
            path.mkdir()
            environment[variable] = str(path)
        command = [
            "xvfb-run", "-a", "-s", "-screen 0 1440x900x24",
            "dbus-run-session", "--", sys.executable, str(Path(__file__).resolve()),
            str(args.binary), "--worker", "--runs", str(args.runs),
            "--capture-seconds", str(args.capture_seconds), "--timeout", str(args.timeout),
        ]
        run_timeout = args.runs * (5 * args.timeout + args.capture_seconds + 10) + 20
        process = subprocess.Popen(command, env=environment, start_new_session=True)
        try:
            return_code = process.wait(timeout=run_timeout)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGTERM)
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)
            raise SystemExit(f"startup sample exceeded {run_timeout:g}s overall timeout")
        if return_code:
            raise SystemExit(return_code)


if __name__ == "__main__":
    main()
