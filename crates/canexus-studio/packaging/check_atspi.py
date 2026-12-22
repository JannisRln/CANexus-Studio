"""Exercise the CANexus Studio accessibility tree through AT-SPI."""

import argparse
import json
import os
import re
from functools import partial
from pathlib import Path
from time import monotonic, sleep

import pyatspi
from gi.repository import GLib


class AppProcessExited(RuntimeError):
    """The wrapper-owned CANexus process exited during accessibility testing."""


class AppProcessIdentityError(RuntimeError):
    """The wrapper-provided PID no longer identifies the CANexus executable."""


class AppProcess:
    """Check a wrapper-owned child PID without reaping or confusing PID reuse."""

    def __init__(self, pid, executable):
        self.pid = pid
        self.executable = os.path.realpath(executable)

    def ensure_alive(self):
        stat_path = f"/proc/{self.pid}/stat"
        executable_path = f"/proc/{self.pid}/exe"
        try:
            with open(stat_path, encoding="ascii") as stream:
                process_stat = stream.read()
        except FileNotFoundError as error:
            raise AppProcessExited(f"CANexus process {self.pid} no longer exists") from error

        separator = process_stat.rfind(")")
        fields = process_stat[separator + 2:].split() if separator >= 0 else []
        if not fields:
            raise RuntimeError(f"Cannot read process state for CANexus PID {self.pid}")
        state = fields[0]
        if state in {"Z", "X"}:
            raise AppProcessExited(
                f"CANexus process {self.pid} exited while checking AT-SPI (state {state})"
            )

        try:
            executable = os.path.realpath(executable_path)
        except FileNotFoundError as error:
            raise AppProcessExited(f"CANexus process {self.pid} no longer exists") from error
        if executable != self.executable:
            raise AppProcessIdentityError(
                f"Process {self.pid} identifies {executable!r}, expected {self.executable!r}"
            )


def is_transient_stale_application_error(error):
    """Match only AccessKit AT-SPI's transient stale-application GError."""
    return (
        isinstance(error, GLib.Error)
        and error.domain == "atspi_error"
        and error.code == 0
        and error.message == "The application no longer exists"
    )


_RETRY_DEADLINE = object()


def query_with_transient_retry(query, deadline, app_process):
    """Retry fresh registry queries on the exact stale-tree GError only."""
    while True:
        app_process.ensure_alive()
        try:
            return query()
        except GLib.Error as error:
            if not is_transient_stale_application_error(error):
                raise
            # The shell owns this unreaped child PID, so it cannot be reused.
            # A dead or replaced process is a real test failure, not a retry.
            app_process.ensure_alive()
            remaining = deadline - monotonic()
            if remaining <= 0:
                return _RETRY_DEADLINE
            sleep(min(0.05, remaining))


def flatten(node):
    yield node
    for child in node:
        if child is not None:
            yield from flatten(child)


def query_nodes(name, role, app_process, actionable=False):
    """Walk one fresh registry snapshot and return matches plus diagnostic names.

    With ``actionable`` only nodes exposing the AT-SPI Action interface match,
    so a same-named static label cannot shadow the control a test clicks.
    """
    matches = []
    sample = []
    name_matches = name.match if isinstance(name, re.Pattern) else name.__eq__
    for app in pyatspi.Registry.getDesktop(0):
        if (
            app is None
            or app.name != "canexus-studio"
            or app.get_process_id() != app_process.pid
        ):
            continue
        for node in flatten(app):
            node_name = node.name or ""
            if not node_name:
                continue
            if len(sample) < 20:
                sample.append(node_name)
            if name_matches(node_name) and (role is None or node.getRole() == role):
                if actionable and node.get_action_iface() is None:
                    continue
                matches.append(node)
    return matches, sample


def find(name, role=None, timeout=6, *, absent=False, actionable=False, app_process):
    deadline = monotonic() + timeout
    last_sample = []
    transient_timeout = False
    while monotonic() < deadline:
        result = query_with_transient_retry(
            lambda: query_nodes(name, role, app_process, actionable),
            deadline,
            app_process,
        )
        if result is _RETRY_DEADLINE:
            transient_timeout = True
            break
        matches, last_sample = result
        if absent and not matches:
            return
        if not absent and matches:
            return matches[0]
        sleep(0.05)
    expected = "disappear" if absent else "appear"
    app_process.ensure_alive()
    if transient_timeout:
        details = "the accessible application tree kept being replaced during traversal"
    else:
        details = "; ".join(last_sample) if last_sample else "no named nodes found in the application"
    expected_role = f" with role {int(role)}" if role is not None else ""
    raise AssertionError(
        f"AT-SPI element {name!r}{expected_role} did not {expected}; observed: {details}"
    )


def click(name, role=None, *, app_process):
    node = find(name, role, actionable=True, app_process=app_process)
    actions = node.queryAction()
    for index in range(actions.nActions):
        if actions.getName(index) == "click":
            if actions.doAction(index):
                return
            raise AssertionError(f"AT-SPI click action failed for {name!r}")
    raise AssertionError(f"No AT-SPI click action on {name!r}")


def query_main_window_nodes(name, role, app_process, actionable=False):
    """Query named descendants of the sole process-owned top-level window."""
    windows = []
    for app in pyatspi.Registry.getDesktop(0):
        if (
            app is None
            or app.name != "canexus-studio"
            or app.get_process_id() != app_process.pid
        ):
            continue
        for child in app:
            if (
                child is not None
                and child.get_process_id() == app_process.pid
                and child.getRole() in (pyatspi.ROLE_FRAME, pyatspi.ROLE_WINDOW)
            ):
                windows.append(child)
    if len(windows) > 1:
        raise AssertionError(
            f"Expected one top-level CANexus window, found {len(windows)}"
        )
    if not windows:
        return None

    matches = []
    for node in flatten(windows[0]):
        if node.name == name and (role is None or node.getRole() == role):
            if actionable and node.get_action_iface() is None:
                continue
            matches.append(node)
    return matches


def find_main_window(name, role=None, timeout=6, *, absent=False, actionable=False, app_process):
    """Wait for a name within the one top-level app window, never another viewport."""
    deadline = monotonic() + timeout
    absent_since = None
    while monotonic() < deadline:
        matches = query_with_transient_retry(
            lambda: query_main_window_nodes(name, role, app_process, actionable),
            deadline,
            app_process,
        )
        if matches is _RETRY_DEADLINE:
            break
        if matches is None:
            absent_since = None
        elif absent and not matches:
            if absent_since is None:
                absent_since = monotonic()
            elif monotonic() - absent_since >= 0.25:
                return
        else:
            absent_since = None
        if not absent and matches:
            return matches[0]
        sleep(0.05)
    expected = "disappear" if absent else "appear"
    app_process.ensure_alive()
    raise AssertionError(
        f"AT-SPI element {name!r} did not {expected} in the main CANexus window"
    )


def click_main_window(name, role=None, *, app_process):
    node = find_main_window(name, role, actionable=True, app_process=app_process)
    actions = node.queryAction()
    for index in range(actions.nActions):
        if actions.getName(index) == "click":
            if actions.doAction(index):
                return
            raise AssertionError(f"AT-SPI click action failed for {name!r}")
    raise AssertionError(f"No AT-SPI click action on {name!r} in the main window")


def accepted_at_least(app_process, minimum, timeout=8):
    """Wait for a live capture counter to reach a bound on a fresh tree."""
    pattern = re.compile(r"^Accepted (\d+)\s+RAM rejected")
    deadline = monotonic() + timeout

    def query():
        nodes, _ = query_nodes(pattern, pyatspi.ROLE_LABEL, app_process)
        counts = [int(pattern.match(node.name).group(1)) for node in nodes]
        return max(counts, default=-1)

    while monotonic() < deadline:
        count = query_with_transient_retry(query, deadline, app_process)
        if count is _RETRY_DEADLINE:
            break
        if count >= minimum:
            return count
        sleep(0.05)
    raise AssertionError(f"Capture counter did not reach {minimum} during docking")


def verify_saved_floating_layout(path):
    data = path.read_bytes()
    layout = json.loads(data)
    assert layout["version"] == 2, layout
    floating = layout["floating"]
    assert len(floating) == 1, floating
    assert floating[0]["id"] == 72831, floating
    assert floating[0]["root"]["panels"] == ["inspector"], floating
    return data


def verify_floating_docking_fallback(app_process, restart=False):
    """Verify one-window Wayland fallback, layout roundtrip and live capture."""
    find_root = partial(find_main_window, app_process=app_process)
    click_root = partial(click_main_window, app_process=app_process)
    button = pyatspi.ROLE_PUSH_BUTTON
    label = pyatspi.ROLE_LABEL
    layout_path = Path(os.environ["XDG_STATE_HOME"]) / "canexus-studio" / "workspace-layout.json"

    def assert_floating():
        find_root("Following Trace", label)
        find_root("Dock floating panels", button, actionable=True)

    def redock():
        click_root("Dock floating panels", button)
        find_root("Dock floating panels", button, absent=True)
        click_root("Inspector", pyatspi.ROLE_PAGE_TAB)
        find_root("Following Trace", label)

    original = verify_saved_floating_layout(layout_path)
    assert_floating()
    assert layout_path.read_bytes() == original, "Startup rewrote the layout"

    if restart:
        redock()
        assert layout_path.read_bytes() == original, "Redocking rewrote saved layout"
        print("PASS Wayland restart: saved floating identity and usable embedded Inspector")
        return

    find_root("Stopped", label)
    click_root("Start", button)
    find_root("Capturing", label)
    accepted_at_least(app_process, 8)
    click_root("Save layout", button)
    find_root("Layout saved", label)
    saved = verify_saved_floating_layout(layout_path)

    before_dock = accepted_at_least(app_process, 8)
    redock()
    find_root("Capturing", label)
    after_dock = accepted_at_least(app_process, before_dock)
    accepted_at_least(app_process, after_dock + 2)
    assert layout_path.read_bytes() == saved, "Redocking rewrote saved layout"

    click_root("Restore layout", button)
    find_root("Layout restored", label)
    assert_floating()
    find_root("Capturing", label)
    after_restore = accepted_at_least(app_process, after_dock + 2)
    accepted_at_least(app_process, after_restore + 2)
    click_root("Stop", button)
    find_root("Stopped", label)
    assert layout_path.read_bytes() == saved, "Restore or capture stop rewrote saved layout"
    print("PASS Wayland fallback: single window, saved identity, capture continuity, redock, restore")


def verify_trace_control_names(find_app, click_app):
    """Keep primary and comparison Trace controls distinct in the accessible tree."""
    # Both Trace editors start closed; exercise the new toolbar before checking fields.
    find_app("CAN ID", pyatspi.ROLE_ENTRY, absent=True)
    click_app("Filters", pyatspi.ROLE_TOGGLE_BUTTON)
    click_app(
        re.compile(r"^Comparison Filters( \(\d+ active\))?$"), pyatspi.ROLE_TOGGLE_BUTTON
    )
    # Column filters take a row only once they are added.
    for prefix in ("", "Comparison "):
        click_app(f"{prefix}Add column filter", pyatspi.ROLE_PUSH_BUTTON)
        click_app("Add CAN ID filter", pyatspi.ROLE_PUSH_BUTTON)
        find_app(f"{prefix}CAN ID", pyatspi.ROLE_ENTRY)
    for name, role in (
        ("CAN ID", pyatspi.ROLE_ENTRY),
        ("Comparison CAN ID", pyatspi.ROLE_ENTRY),
        ("Fixed", pyatspi.ROLE_TOGGLE_BUTTON),
        ("Comparison Fixed", pyatspi.ROLE_TOGGLE_BUTTON),
    ):
        find_app(name, role)
    find_app("Columns", pyatspi.ROLE_TOGGLE_BUTTON)
    find_app("Comparison Columns", pyatspi.ROLE_TOGGLE_BUTTON)


def disable_follow(app_process):
    """Uncheck the "Follow" box of every Trace view (primary and comparison)."""
    find("Follow", pyatspi.ROLE_CHECK_BOX, actionable=True, app_process=app_process)
    matches, _sample = query_nodes("Follow", pyatspi.ROLE_CHECK_BOX, app_process, True)
    assert len(matches) == 2, f"Expected 2 Trace Follow checkboxes, found {len(matches)}"
    for node in matches:
        assert node.getState().contains(pyatspi.STATE_CHECKED), "Follow is not on by default"
        actions = node.queryAction()
        names = [actions.getName(index) for index in range(actions.nActions)]
        assert "click" in names, "Follow checkbox has no click action"
        assert actions.doAction(names.index("click")), "Follow click action failed"


def verify_capture_pressure(find_app):
    pattern = re.compile(r"^Receiver queue peak ([1-9][0-9]*)/([1-9][0-9]*) batches")
    label = find_app(pattern, pyatspi.ROLE_LABEL).name
    peak, capacity = map(int, pattern.match(label).groups())
    assert peak <= capacity, f"Reported queue peak exceeds capacity: {label}"
    return peak


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app-pid", type=int, required=True)
    parser.add_argument("--app-path", required=True)
    parser.add_argument("--floating-docking", action="store_true")
    parser.add_argument("--floating-docking-restart", action="store_true")
    args = parser.parse_args()
    app_process = AppProcess(args.app_pid, os.path.realpath(args.app_path))
    find_app = partial(find, app_process=app_process)
    click_app = partial(click, app_process=app_process)

    if args.floating_docking or args.floating_docking_restart:
        verify_floating_docking_fallback(app_process, restart=args.floating_docking_restart)
        return

    verify_trace_control_names(find_app, click_app)
    # Verify the compact menu and all three preferences via native accessibility.
    current_theme = "System"
    for next_theme in ("Dark", "Light", "System", "Dark"):
        click_app(f"Theme: {current_theme}")
        for theme in ("System theme", "Dark theme", "Light theme"):
            find_app(theme, pyatspi.ROLE_TOGGLE_BUTTON, actionable=True)
        click_app(f"{next_theme} theme", pyatspi.ROLE_TOGGLE_BUTTON)
        find_app(f"Theme: {next_theme}", actionable=True)
        current_theme = next_theme
    # Pin both Trace views to their first page so Follow cannot scroll row 1
    # out of the small Xvfb window before the click (CI race). Both panels
    # name the checkbox "Follow", so switch off every match, not the first.
    disable_follow(app_process)
    click_app("Start", pyatspi.ROLE_PUSH_BUTTON)
    find_app("Capturing", pyatspi.ROLE_LABEL)
    # Select the first FD row; Follow is off, so it stays visible.
    click_app("1")
    find_app("DLC 15 · 64 payload bytes", pyatspi.ROLE_LABEL)
    live_peak = verify_capture_pressure(find_app)
    click_app("Fixed", pyatspi.ROLE_TOGGLE_BUTTON)
    find_app("Cycle (ms)", pyatspi.ROLE_PUSH_BUTTON)
    find_app("DLC 15 · 64 payload bytes", pyatspi.ROLE_LABEL)
    # The single mode toggle returns to Chronological on a second press.
    click_app("Fixed", pyatspi.ROLE_TOGGLE_BUTTON)
    find_app("Cycle (ms)", absent=True)
    click_app("Stop", pyatspi.ROLE_PUSH_BUTTON)
    find_app("Stopped", pyatspi.ROLE_LABEL)
    assert verify_capture_pressure(find_app) >= live_peak, "Capture reset its queue peak on stop"
    print(
        "AT-SPI API check passed: distinct primary/comparison Trace controls, named theme "
        "menu, all theme actions, virtual capture with queue peak, FD Inspector and both Trace modes"
    )


if __name__ == "__main__":
    main()
