#!/usr/bin/env python3
"""Verify the virtual capture path with X11 keyboard events only.

Run with the system Python and pass an installed or extracted canexus-studio
binary. Each run creates a private Xvfb display and D-Bus session. AT-SPI is
used to read names, states and visible rows; all interaction uses Tab, Space,
Ctrl+A, Backspace and typed characters sent through xdotool.

Requires PyGObject, the Atspi typelib, D-Bus, Xvfb, xauth and xdotool.
"""

import argparse
import os
import signal
import subprocess
import sys
import time
from pathlib import Path
from tempfile import TemporaryDirectory, TemporaryFile


MAX_TAB_STEPS = 100
POLL_INTERVAL = 0.08


def walk(node):
    """Yield the node and its accessible descendants."""
    yield node
    for index in range(node.get_child_count()):
        child = node.get_child_at_index(index)
        if child is not None:
            yield from walk(child)


def accessible_nodes():
    """Return the current desktop tree, tolerating brief AT-SPI rebuilds."""
    try:
        return list(walk(Atspi.get_desktop(0)))
    except GLib.Error:
        return []


def label(node):
    try:
        return node.get_role_name(), node.get_name() or ""
    except GLib.Error:
        # AccessKit can replace a node between tree enumeration and inspection.
        return "", ""


def focused_node():
    for node in accessible_nodes():
        try:
            if node.get_state_set().contains(Atspi.StateType.FOCUSED):
                return node
        except GLib.Error:
            continue
    return None


def wait_for(predicate, description, timeout=10):
    """Poll the accessible tree until a bounded condition becomes true."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        nodes = accessible_nodes()
        if predicate(nodes):
            return nodes
        time.sleep(POLL_INTERVAL)
    raise AssertionError(f"Timed out waiting for {description}")


def key(name):
    subprocess.run(["xdotool", "key", name], check=True, timeout=5)


def focus_by_tab(predicate, description):
    """Move focus with real Tab key events, stopping at a named accessible."""
    last_focus = None
    for _ in range(MAX_TAB_STEPS):
        key("Tab")
        time.sleep(POLL_INTERVAL)
        node = focused_node()
        if node is None:
            continue
        last_focus = label(node)
        if predicate(*last_focus):
            print(f"Tab reached {last_focus} while looking for {description}")
            return node
    raise AssertionError(
        f"Tab did not reach {description} in {MAX_TAB_STEPS} steps; "
        f"last focus was {last_focus}"
    )


def visible_sequence_rows(nodes):
    """Read visible sequence and CAN ID pairs from the flat accessibility tree."""
    result = []
    names = [label(node) for node in nodes]
    for index, (role, name) in enumerate(names):
        if role != "toggle button" or not name.isdigit():
            continue
        row_labels = []
        for next_role, next_name in names[index + 1:]:
            if next_role == "toggle button" and next_name.isdigit():
                break
            if next_role == "label":
                row_labels.append(next_name)
        if len(row_labels) >= 3:
            result.append((name, row_labels[2]))
    return result


def verify_keyboard_workflow(binary):
    global Atspi, GLib
    import gi

    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib

    subprocess.run(
        [
            "gdbus", "call", "--session", "--dest", "org.a11y.Bus",
            "--object-path", "/org/a11y/bus", "--method",
            "org.freedesktop.DBus.Properties.Set", "org.a11y.Status",
            "IsEnabled", "<true>",
        ],
        check=True,
        timeout=10,
        stdout=subprocess.DEVNULL,
    )
    Atspi.init()

    with TemporaryFile(mode="w+b") as output:
        app = subprocess.Popen([str(binary), "--demo-workspace"], stdout=output, stderr=subprocess.STDOUT)
        try:
            windows = subprocess.check_output(
                [
                    "xdotool", "search", "--sync", "--onlyvisible", "--all",
                    "--pid", str(app.pid), "--name", "^CANexus Studio$",
                ],
                timeout=15,
                text=True,
            ).splitlines()
            if len(windows) != 1:
                raise AssertionError(f"Expected one app window, got {windows}")
            # Set the X11 window focus; no pointer action or accessibility focus API.
            subprocess.run(["xdotool", "windowfocus", windows[0]], check=True, timeout=5)

            wait_for(lambda nodes: any(label(node) == ("button", "Start") for node in nodes),
                     "initial app window")
            focus_by_tab(lambda role, name: (role, name) == ("button", "Start"), "Start")
            key("space")
            wait_for(
                lambda nodes: any(label(node) == ("label", "Capturing") for node in nodes),
                "virtual capture to start",
            )
            wait_for(
                lambda nodes: any(
                    role == "label" and name.startswith("Accepted ")
                    and int(name.split()[1]) >= 8
                    for role, name in map(label, nodes)
                ),
                "at least eight captured frames",
            )
            print("Space started virtual capture")

            focus_by_tab(
                lambda role, name: (role, name) == ("button", "Freeze view"),
                "Freeze view",
            )
            key("space")
            wait_for(
                lambda nodes: any(label(node) == ("button", "Resume view") for node in nodes),
                "view to freeze",
            )
            print("Space froze the view")

            focus_by_tab(
                lambda role, name: (role, name) == ("toggle button", "Filters"),
                "Filters toolbar action",
            )
            key("space")
            focus_by_tab(
                lambda role, name: (role, name) == ("button", "Add column filter"),
                "column filter menu",
            )
            key("space")
            focus_by_tab(
                lambda role, name: (role, name) == ("button", "Add CAN ID filter"),
                "CAN ID filter item",
            )
            key("space")
            # Adding the filter moves the keyboard focus into its field.
            wait_for(
                lambda nodes: any(
                    label(node) == ("entry", "CAN ID")
                    and node.get_state_set().contains(Atspi.StateType.FOCUSED)
                    for node in nodes
                ),
                "focused CAN ID filter",
            )
            subprocess.run(["xdotool", "key", "ctrl+a", "BackSpace"], check=True, timeout=5)
            subprocess.run(["xdotool", "type", "123"], check=True, timeout=5)
            nodes = wait_for(
                lambda items: bool(visible_sequence_rows(items))
                and {identifier for _, identifier in visible_sequence_rows(items)} == {"123"},
                "CAN ID filter to show only ID 123",
            )
            rows = visible_sequence_rows(nodes)
            print(f"CAN ID filter shows visible rows {rows}")

            selected_row = focus_by_tab(
                lambda role, name: role == "toggle button" and name.isdigit(),
                "visible Trace frame",
            )
            selected_sequence = label(selected_row)[1]
            if not selected_sequence.isdigit():
                raise AssertionError(f"Focused Trace row has no sequence number: {selected_sequence!r}")
            key("space")
            inspector = wait_for(
                lambda items: (
                    any(label(node) == ("label", "0x123") for node in items)
                    and any(
                        role == "label" and name.startswith(f"Sequence {selected_sequence} ·")
                        for role, name in map(label, items)
                    )
                ),
                f"Inspector to show 0x123 sequence {selected_sequence}",
            )
            details = [
                name for role, name in map(label, inspector)
                if role == "label" and (name.startswith("Sequence ") or name.startswith("CAN "))
            ]
            if not any(
                name.startswith(f"Sequence {selected_sequence} ·") for name in details
            ):
                raise AssertionError(
                    f"Inspector does not show selected sequence {selected_sequence}: {details}"
                )
            print(f"Space selected sequence {selected_sequence}; Inspector shows {details}")

            focus_by_tab(lambda role, name: (role, name) == ("button", "Stop"), "Stop")
            key("space")
            wait_for(
                lambda nodes: any(label(node) == ("label", "Stopped") for node in nodes),
                "virtual capture to stop",
            )
            print("Space stopped virtual capture; keyboard workflow passed")
        except Exception:
            output.seek(0)
            log = output.read().decode(errors="replace")
            if log:
                print(log, file=sys.stderr)
            print(
                "Accessible focus at failure:",
                label(focused_node()) if focused_node() else None,
                file=sys.stderr,
            )
            raise
        finally:
            if app.poll() is None:
                app.terminate()
                try:
                    app.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    app.kill()
                    app.wait(timeout=3)


def run_isolated(binary, state_path):
    environment = dict(os.environ)
    for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
        environment.pop(name, None)
    environment.update(
        XDG_STATE_HOME=str(state_path),
        XDG_SESSION_TYPE="x11",
        GSETTINGS_BACKEND="memory",
        LIBGL_ALWAYS_SOFTWARE="1",
        WINIT_X11_SCALE_FACTOR="1",
    )
    process = subprocess.Popen(
        [
            "xvfb-run", "-a", "-s", "-screen 0 1440x900x24",
            "dbus-run-session", "--", sys.executable,
            str(Path(__file__).resolve()), str(binary), "--in-session",
        ],
        env=environment,
        start_new_session=True,
    )
    try:
        process.communicate(timeout=90)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait(timeout=5)
        raise TimeoutError("Private Xvfb/D-Bus keyboard workflow exceeded 90 seconds")
    if process.returncode:
        raise subprocess.CalledProcessError(process.returncode, process.args)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--in-session", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    if not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error(f"not an executable binary: {binary}")
    if args.in_session:
        verify_keyboard_workflow(binary)
        return
    with TemporaryDirectory(prefix="canexus-x11-keyboard-") as directory:
        run_isolated(binary, Path(directory))


if __name__ == "__main__":
    main()
