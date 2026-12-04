#!/usr/bin/env python3
"""Check named controls in the standalone component showcase on Linux/X11.

Run inside a private X11 and D-Bus session with a built or extracted
component_showcase executable. This opt-in check does not exercise the main app.
"""

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib

TITLE = r"^CANexus Studio \| Component showcase$"
THRESHOLD = "Alarm threshold (mV, 0–5000)"


def walk(node):
    yield node
    try:
        count = node.get_child_count()
    except GLib.Error:
        return
    for index in range(count):
        try:
            child = node.get_child_at_index(index)
        except GLib.Error:
            continue
        if child is not None:
            yield from walk(child)


def attr(node, method, fallback=""):
    try:
        value = getattr(node, method)()
        return value or fallback
    except GLib.Error:
        return fallback


def desktop_nodes():
    return list(walk(Atspi.get_desktop(0)))


def pid_nodes(nodes, pid):
    return [node for node in nodes if attr(node, "get_process_id", None) == pid]


def wait_for(description, predicate, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        nodes = desktop_nodes()
        result = predicate(nodes)
        if result:
            return nodes, result
        time.sleep(0.08)
    raise AssertionError(f"timed out waiting for {description}")


def key(window, *keys):
    for key_name in keys:
        subprocess.run(
            ["xdotool", "key", "--clearmodifiers", "--window", window, key_name],
            check=True,
            timeout=5,
        )
        time.sleep(0.12)


def select_empty_state_by_keyboard(window, pid):
    focused = None
    for _ in range(16):
        nodes = desktop_nodes()
        focused = next(
            (
                (attr(node, "get_role_name"), attr(node, "get_name"))
                for node in pid_nodes(nodes, pid)
                if node.get_state_set().contains(Atspi.StateType.FOCUSED)
            ),
            None,
        )
        if focused == ("combo box", "Synthetic state"):
            break
        key(window, "Tab")
    else:
        raise AssertionError(
            f"Tab navigation did not focus the Synthetic state combo box; last focus was {focused}"
        )

    # The combo options are ordered Ready, Active, Error, Empty. Opening the
    # focused combo leaves focus on the combo; four Down presses enter the
    # first option and advance to Empty without a click.
    key(window, "Return", "Down", "Down", "Down", "Down", "Return")
    time.sleep(0.5)
    wait_for(
        "keyboard-selected Empty state rendered through AT-SPI",
        lambda nodes: (
            nodes
            if all(
                any(
                    attr(node, "get_role_name") == "label"
                    and attr(node, "get_name") == expected
                    for node in pid_nodes(nodes, pid)
                )
                for expected in (
                    "No matching samples",
                    "No sample is available in the empty state.",
                )
            )
            else None
        ),
    )


def check(binary):
    for command in ("gdbus", "xdotool"):
        if shutil.which(command) is None:
            raise RuntimeError(f"required command is unavailable: {command}")
    if not os.environ.get("DISPLAY") or not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
        raise RuntimeError("run this check inside an X11 display and dbus-run-session")

    for method, args in (
        ("org.a11y.Bus.GetAddress", ()),
        ("org.freedesktop.DBus.Properties.Set", ("org.a11y.Status", "IsEnabled", "<true>")),
        ("org.freedesktop.DBus.Properties.Set", ("org.a11y.Status", "ScreenReaderEnabled", "<true>")),
    ):
        subprocess.run(
            ["gdbus", "call", "--session", "--dest", "org.a11y.Bus",
             "--object-path", "/org/a11y/bus", "--method", method, *args],
            check=True, stdout=subprocess.DEVNULL, timeout=10,
        )
    Atspi.init()

    with tempfile.TemporaryDirectory(prefix="canexus-showcase-atspi-") as state:
        env = os.environ.copy()
        env.update(XDG_STATE_HOME=state, XDG_CONFIG_HOME=state,
                   XDG_CACHE_HOME=state, TMPDIR=state, GSETTINGS_BACKEND="memory")
        with tempfile.TemporaryFile() as log:
            app = subprocess.Popen([str(binary)], env=env, stdout=log, stderr=subprocess.STDOUT)
            try:
                windows = subprocess.check_output(
                    ["xdotool", "search", "--sync", "--onlyvisible", "--all",
                     "--pid", str(app.pid), "--name", TITLE],
                    text=True, timeout=15,
                ).splitlines()
                if len(windows) != 1:
                    raise AssertionError(f"expected one window for PID {app.pid}; found {windows}")
                window = windows[0]
                subprocess.run(["xdotool", "windowfocus", window], check=True, timeout=5)
                title = subprocess.check_output(
                    ["xdotool", "getwindowname", window], text=True, timeout=5
                ).strip()

                nodes, application = wait_for(
                    f"AT-SPI application node for PID {app.pid}",
                    lambda ns: next((n for n in pid_nodes(ns, app.pid)
                                     if attr(n, "get_role_name") == "application"), None),
                )
                if attr(application, "get_process_id", None) != app.pid:
                    raise AssertionError("AT-SPI application PID does not match launched process")
                try:
                    nodes, _ = wait_for(
                        f"named controls for PID {app.pid}",
                        lambda ns: ns if (
                            any(attr(n, "get_role_name") == "combo box"
                                and attr(n, "get_name") == "Synthetic state" for n in pid_nodes(ns, app.pid))
                            and any(attr(n, "get_role_name") == "entry"
                                    and attr(n, "get_name") == THRESHOLD for n in pid_nodes(ns, app.pid))
                        ) else None,
                    )
                except AssertionError as error:
                    observed = [(attr(n, "get_role_name"), attr(n, "get_name"))
                                for n in pid_nodes(desktop_nodes(), app.pid)
                                if attr(n, "get_role_name") in ("combo box", "entry")]
                    raise AssertionError(f"{error}; observed controls {observed}") from error
                controls = (
                    ("combo box", "Synthetic state"),
                    ("entry", THRESHOLD),
                )
                for expected_role, expected_name in controls:
                    found = [n for n in pid_nodes(nodes, app.pid)
                             if attr(n, "get_role_name") == expected_role
                             and attr(n, "get_name") == expected_name]
                    if len(found) != 1:
                        raise AssertionError(f"expected one {expected_role} named {expected_name!r}")
                    control = found[0]
                    states = control.get_state_set()
                    for state_type in (Atspi.StateType.VISIBLE, Atspi.StateType.SHOWING):
                        if not states.contains(state_type):
                            raise AssertionError(f"{expected_role} {expected_name!r} is not showing")

                labels = {attr(n, "get_name"): n for n in pid_nodes(nodes, app.pid)
                          if attr(n, "get_role_name") == "label"}
                for text in ("Synthetic state", THRESHOLD):
                    if text not in labels:
                        raise AssertionError(f"visible label {text!r} is missing")
                    if not labels[text].get_state_set().contains(Atspi.StateType.SHOWING):
                        raise AssertionError(f"visible label {text!r} is not showing")

                print(f"AT-SPI identity: PID {app.pid}, app {attr(application, 'get_name')!r}, "
                      f"window {window} {title!r}")
                print(f"Showing controls: {controls[0][0]} {controls[0][1]!r}; "
                      f"{controls[1][0]} {controls[1][1]!r}; separate visible labels remain.")
                subprocess.run(["xdotool", "key", "--window", window, "Tab"], check=True, timeout=5)
                _, focus = wait_for(
                    "Tab focus on a theme control",
                    lambda ns: next(((attr(n, "get_role_name"), attr(n, "get_name"))
                                     for n in pid_nodes(ns, app.pid)
                                     if n.get_state_set().contains(Atspi.StateType.FOCUSED)
                                     and (attr(n, "get_role_name"), attr(n, "get_name"))
                                     in {("toggle button", "System"),
                                         ("toggle button", "Light"), ("toggle button", "Dark")}), None),
                )
                print(f"Tab focus reached {focus[0]} {focus[1]!r}.")
                select_empty_state_by_keyboard(window, app.pid)
                print(
                    "Keyboard navigation selected Synthetic state > Empty; AT-SPI exposed "
                    "the empty table and Inspector messages."
                )
            finally:
                if app.poll() is None:
                    app.terminate()
                    try:
                        app.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        app.kill()
                        app.wait(timeout=3)
                if os.fstat(log.fileno()).st_size:
                    log.seek(0)
                    print(log.read().decode("utf-8", errors="replace"), file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="built or extracted component_showcase executable")
    binary = parser.parse_args().binary.resolve(strict=True)
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(f"not an executable file: {binary}")
    check(binary)
    print("Standalone showcase AT-SPI check passed.")


if __name__ == "__main__":
    main()
