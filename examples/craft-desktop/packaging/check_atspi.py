"""Exercise the CANexus Studio accessibility tree through AT-SPI."""

import argparse
import os
import re
from functools import partial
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


def verify_floating_docking_fallback(app_process):
    """Dock the saved floating Inspector through the Wayland in-window fallback."""
    following = find_main_window("Following Trace", pyatspi.ROLE_LABEL, app_process=app_process)
    dock = find_main_window(
        "Dock floating panels",
        pyatspi.ROLE_PUSH_BUTTON,
        actionable=True,
        app_process=app_process,
    )
    assert following is not None and dock is not None

    click_main_window("Dock floating panels", pyatspi.ROLE_PUSH_BUTTON, app_process=app_process)
    find_main_window(
        "Dock floating panels", pyatspi.ROLE_PUSH_BUTTON, absent=True, app_process=app_process
    )
    click_main_window("Inspector", pyatspi.ROLE_PAGE_TAB, app_process=app_process)
    find_main_window("Following Trace", pyatspi.ROLE_LABEL, app_process=app_process)
    print(
        "Wayland AT-SPI fallback passed: floating Inspector content and Dock action shared "
        "the main window; docking restored a usable Inspector tab"
    )


def verify_trace_control_names(find_app, click_app):
    """Keep primary and comparison Trace controls distinct in the accessible tree."""
    # The Comparison Trace starts with its filter row collapsed; open it first.
    click_app(
        re.compile(r"^Comparison Filters( \(\d+ active\))?$"), pyatspi.ROLE_TOGGLE_BUTTON
    )
    for name, role in (
        ("CAN ID", pyatspi.ROLE_ENTRY),
        ("Comparison CAN ID", pyatspi.ROLE_ENTRY),
        ("Chronological", pyatspi.ROLE_TOGGLE_BUTTON),
        ("Fixed", pyatspi.ROLE_TOGGLE_BUTTON),
        ("Comparison Chronological", pyatspi.ROLE_TOGGLE_BUTTON),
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
    args = parser.parse_args()
    app_process = AppProcess(args.app_pid, os.path.realpath(args.app_path))
    find_app = partial(find, app_process=app_process)
    click_app = partial(click, app_process=app_process)

    if args.floating_docking:
        verify_floating_docking_fallback(app_process)
        return

    verify_trace_control_names(find_app, click_app)
    for theme in ("System theme", "Dark theme", "Light theme"):
        find_app(theme, pyatspi.ROLE_TOGGLE_BUTTON)
    click_app("Dark theme", pyatspi.ROLE_TOGGLE_BUTTON)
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
    click_app("Chronological", pyatspi.ROLE_TOGGLE_BUTTON)
    find_app("Cycle (ms)", absent=True)
    click_app("Stop", pyatspi.ROLE_PUSH_BUTTON)
    find_app("Stopped", pyatspi.ROLE_LABEL)
    assert verify_capture_pressure(find_app) >= live_peak, "Capture reset its queue peak on stop"
    print(
        "AT-SPI API check passed: distinct primary/comparison Trace controls, named theme "
        "controls, Dark theme action, virtual capture with queue peak, FD Inspector and both Trace modes"
    )


if __name__ == "__main__":
    main()
