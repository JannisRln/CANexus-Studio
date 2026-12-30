#!/usr/bin/env python3
"""Exercise the Linux desktop through Xvfb, AT-SPI, and actual X11 key input.

Run with the system Python and pass a built canexus-studio binary:
    /usr/bin/python3 packaging/test_x11_workflow.py target/debug/canexus-studio

Requires PyGObject and the Atspi typelib (python3-gi and gir1.2-atspi-2.0 on
Debian/Ubuntu), D-Bus and AT-SPI services, Xvfb, xauth, and xdotool.
Each launch runs in a private display and D-Bus session.
"""

import argparse
import json
import os
import re
import select
import shutil
import subprocess
import sys
import time
from pathlib import Path
from tempfile import TemporaryDirectory, TemporaryFile


current_app = None
comparison_tab_y = None


def walk(node):
    yield node
    for i in range(node.get_child_count()):
        child = node.get_child_at_index(i)
        if child is not None:
            yield from walk(child)


def normalized_role(node):
    """Use AT-SPI enum values rather than version-dependent localized role names."""
    role = node.get_role()
    names = {
        Atspi.Role.PUSH_BUTTON: "button",
        Atspi.Role.TOGGLE_BUTTON: "toggle button",
        Atspi.Role.LABEL: "label",
        Atspi.Role.ENTRY: "entry",
        Atspi.Role.PAGE_TAB: "page tab",
    }
    return names.get(role, node.get_role_name())


def poll(check, label, process=None, timeout=8):
    global comparison_tab_y
    process = process or current_app
    deadline = time.monotonic() + timeout
    last_nodes = []
    last_error = None
    while time.monotonic() < deadline:
        if process is not None and process.poll() is not None:
            raise AssertionError(f"{label}; application exited with status {process.returncode}")
        try:
            desktop = Atspi.get_desktop(0)
            nodes = []
            for index in range(desktop.get_child_count()):
                app_node = desktop.get_child_at_index(index)
                if app_node is None:
                    continue
                if process is not None and app_node.get_process_id() != process.pid:
                    continue
                nodes.extend((normalized_role(node), node.get_name() or "", node)
                             for node in walk(app_node))
            # Include the dock subtree, not just the first global toolbar nodes.
            last_nodes = [(role, name) for role, name, _ in nodes if name][:300]
            comparison_tab_y = None
            for role, name, node in nodes:
                if role == "page tab" and name == "Comparison Trace":
                    rect = node.get_extents(Atspi.CoordType.SCREEN)
                    if rect.width > 0 and rect.height > 0:
                        comparison_tab_y = rect.y
                        break
            result = check(nodes)
            if result is not None:
                return result
        except GLib.Error as error:
            last_error = str(error)
        time.sleep(0.08)
    raise AssertionError(f"{label}; observed {last_nodes!r}; last AT-SPI error={last_error!r}")


def find(name, role):
    return poll(lambda nodes: next((node for r, n, node in nodes if (r, n) == (role, name)), None),
                f"{role} {name!r} missing")


def click(name, role="button"):
    assert find(name, role).do_action(0), f"cannot click {name}"


def accepted(nodes):
    for r, n, _ in nodes:
        m = re.match(r"Accepted (\d+)", n)
        if m:
            return int(m.group(1))


def fixed_rows(nodes):
    names = [(r, n) for r, n, _ in nodes]
    headings = [
        index for index, (role, name) in enumerate(names)
        if role == "button" and name in ("Data", "Data ↑", "Data ↓")
    ]
    if not headings:
        return []
    start = headings[0] + 1
    stop = next(
        (index for index, item in enumerate(names) if item == ("page tab", "Inspector")),
        len(names),
    )
    rows = names[start:stop]
    # A Fixed row exposes sequence, time, channel, ID, format and count in order.
    return [
        (rows[index + 3][1], rows[index + 4][1], rows[index + 5][1])
        for index, (role, name) in enumerate(rows[:-5])
        if role == "toggle button" and name.isdigit()
    ]


def entry_focused(nodes, label):
    for role, name, node in nodes:
        if (role, name) != ("entry", label):
            continue
        try:
            return node.get_state_set().contains(Atspi.StateType.FOCUSED)
        except (AttributeError, GLib.Error):
            return False
    return False


# Entry name of each column filter row and its item in the add filter menu.
COLUMN_FILTER_ITEMS = {
    "CAN ID": "Add CAN ID filter",
    "Comparison CAN ID": "Add CAN ID filter",
    "Sequence filter": "Add Sequence filter",
    "Time (ms) filter": "Add Time (ms) filter",
    "Channel filter": "Add Channel filter",
    "Data filter": "Add Data filter",
    "Count filter": "Add Count filter",
    "Cycle (ms) filter": "Add Cycle (ms) filter",
}


def show_column_filter(label):
    """Open the row of a column filter; the editor only lists used filters."""
    if label not in COLUMN_FILTER_ITEMS:
        return
    # The tuple keeps "absent" distinct from "poll again".
    shown = poll(
        lambda nodes: (any((r, n) == ("entry", label) for r, n, _ in nodes),) if nodes else None,
        "application accessibility tree is empty",
    )
    if shown[0]:
        return
    prefix = "Comparison " if label.startswith("Comparison ") else ""
    click(f"{prefix}Add column filter")
    click(COLUMN_FILTER_ITEMS[label])
    find(label, "entry")


def enter(label, value):
    """Replace an entry's text and confirm it, instead of assuming focus moved.

    AT-SPI focus takes effect in the next egui frame. Keys sent before that
    went to the previously focused field, leaving the target with only the
    tail of the typed value (seen as an intermittent folder picker failure).
    """
    show_column_filter(label)
    for attempt in range(3):
        assert find(label, "entry").grab_focus(), f"cannot focus {label}"
        poll(lambda nodes: True if entry_focused(nodes, label) else None,
             f"entry {label!r} did not take focus")
        subprocess.run(["xdotool", "key", "Ctrl+a", "BackSpace"], check=True, timeout=5)
        subprocess.run(["xdotool", "type", value], check=True, timeout=5)
        try:
            poll(lambda nodes: True if trace_entry_value(nodes, label) == value else None,
                 f"entry {label!r} does not contain {value!r}", timeout=3)
            return
        except AssertionError:
            if attempt == 2:
                raise


def ids(expected):
    poll(lambda nodes: True if {i for i, _, _ in fixed_rows(nodes)} == expected else None,
         f"fixed identities should be {expected}")


def verify_workflow():
    # Find is reachable directly, even with no captured frames.
    click("Find", "toggle button")
    find("Find in loaded rows", "entry")
    click("Close search")
    click("Filters", "toggle button")
    # The compact shell hides panel-management controls until requested.
    poll(
        lambda nodes: True if not any(name == "Hide Inspector" for _, name, _ in nodes) else None,
        "panel management was expanded on startup",
    )
    click("Workspace panels")
    find("Hide Inspector", "button")
    click("Start")
    find("Capturing", "label")
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n >= 8 else None), "fewer than eight captured frames")
    click("Fixed", "toggle button")
    find("First retained ↑", "button")
    poll(lambda nodes: True if {i for i, _, _ in fixed_rows(nodes)} == {"123", "1ABCDE", "456", "0"} else None,
         "unexpected fixed identity grouping")
    click("Freeze view")
    find("Resume view", "button")
    paused_count, paused_rows = poll(lambda nodes: (accepted(nodes), fixed_rows(nodes)), "missing frozen rows")
    time.sleep(0.55)
    count, rows = poll(lambda nodes: (accepted(nodes), fixed_rows(nodes)), "missing frozen rows")
    assert rows == paused_rows, (rows, paused_rows)
    assert count > paused_count, (count, paused_count)
    find("Capturing", "label")
    click("Resume view")
    click("Stop")
    find("Stopped", "label")
    click("Add column filter")
    click("Add Format filter")
    click("FD", "toggle button")
    poll(lambda nodes: True if [(i, fmt) for i, fmt, _ in fixed_rows(nodes)] == [("1ABCDE", "FD")] else None,
         "FD format filter should leave only 1ABCDE")
    click("All", "toggle button")
    enter("CAN ID", "123")
    poll(lambda nodes: True if [(i, fmt) for i, fmt, _ in fixed_rows(nodes)] == [("123", "Classic")] else None,
         "CAN ID filter should leave 123 Classic")
    click("Fixed", "toggle button")  # single mode toggle: back to Chronological
    find("Sequence ↑", "button")
    find("Clear filters", "button")
    click("Fixed", "toggle button")
    ids({"123"})
    click("Clear filters")
    ids({"123", "1ABCDE", "456", "0"})
    enter("Channel filter", "2")
    ids({"1ABCDE", "0"})
    click("Clear filters")
    enter("Sequence filter", "1")
    ids({"1ABCDE"})
    click("Clear filters")
    enter("CAN ID", "100..1FF")
    ids({"123"})
    click("Clear filters")

    ids({"123", "1ABCDE", "456", "0"})
    tracked_rows = poll(lambda nodes: fixed_rows(nodes) or None, "no fixed rows")
    selected_count = min(int(count) for _, _, count in tracked_rows)
    counted_ids = {identifier for identifier, _, count in tracked_rows if int(count) == selected_count}
    enter("Count filter", str(selected_count))
    ids(counted_ids)
    click("Clear filters")
    enter("Cycle (ms) filter", "299..301")
    ids({"123", "1ABCDE", "456", "0"})
    enter("Cycle (ms) filter", "301")
    find("Data", "button")
    find("First retained ↑", "button")
    ids(set())
    click("Clear filters")
    enter("Data filter", "12 34")
    ids({"123"})
    enter("Data filter", "A5A5")
    ids({"1ABCDE"})
    click("Clear filters")
    for header in ("Count", "Cycle (ms)", "Data"):
        click(header)
        find(f"{header} ↑", "button")
        click(f"{header} ↑")
        find(f"{header} ↓", "button")

    click("Fixed", "toggle button")  # single mode toggle: back to Chronological
    enter("Time (ms) filter", "0..0")
    find("0", "toggle button")
    visible = poll(lambda nodes: [n for r, n, _ in nodes if r == "toggle button" and n.isdigit()],
                   "no chronological rows")
    assert visible == ["0"], visible

    click("Hide Inspector")
    find("Show Inspector", "button")
    click("Save layout")
    path = Path(os.environ["XDG_STATE_HOME"]) / "canexus-studio" / "workspace-layout.json"
    find("Layout saved", "label")
    saved = json.loads(path.read_text(encoding="utf-8"))
    assert saved["root"]["panels"] == ["trace"], saved

    click("Reset panels")
    find("Trace", "page tab")
    find("Inspector", "page tab")
    click("Restore layout")
    find("Trace", "page tab")
    find("Show Inspector", "button")
    click("Show Inspector")
    find("Inspector", "page tab")
    click("Hide Trace")
    find("Show Trace", "button")
    click("Show Trace")
    find("Trace", "page tab")
    click("Restore layout")
    find("Show Inspector", "button")
    print("Passed capture, Trace filters and sorting, and layout save/reset/restore")


def click_at_screen_position(name, role, mouse_button=1):
    """Use actual X11 pointer input at freshly queried accessibility bounds."""
    def position(nodes):
        for r, n, node in nodes:
            if (r, n) != (role, name):
                continue
            try:
                rect = node.get_extents(Atspi.CoordType.SCREEN)
            except GLib.Error:
                continue
            if rect.width > 0 and rect.height > 0:
                return rect.x + rect.width // 2, rect.y + rect.height // 2

    x, y = poll(position, f"no screen position for {name!r}")
    # --sync waits for a motion event, which never arrives when the pointer
    # already occupies this position (e.g. consecutive filter expressions).
    # X11 requests on this connection are ordered; click after a short settle.
    print(f"Click {name!r} ({role}) at {x},{y}, button {mouse_button}", flush=True)
    subprocess.run(
        ["xdotool", "mousemove", str(x), str(y), "sleep", "0.1",
         "click", str(mouse_button)],
        check=True, timeout=5,
    )


def clipboard_text():
    """Read the real X11 clipboard without replacing its selection owner."""
    try:
        result = subprocess.run(
            ["xclip", "-selection", "clipboard", "-o"], capture_output=True,
            text=True, timeout=3, check=False,
        )
    except subprocess.TimeoutExpired:
        return None
    return result.stdout if result.returncode == 0 else None


def wait_for_clipboard(check, description, timeout=5):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = clipboard_text()
        if value is not None and check(value):
            return value
        time.sleep(0.08)
    raise AssertionError(f"Clipboard did not contain {description}")


def enter_at_screen_position(label, value):
    print(f"Enter {value!r} in {label!r}", flush=True)
    show_column_filter(label)
    click_at_screen_position(label, "entry")
    subprocess.run(["xdotool", "key", "ctrl+a", "BackSpace"], check=True, timeout=5)
    subprocess.run(["xdotool", "type", value], check=True, timeout=5)


def focused_accessibles(nodes):
    result = []
    for role, name, node in nodes:
        try:
            if node.get_state_set().contains(Atspi.StateType.FOCUSED):
                result.append((role, name))
        except (AttributeError, GLib.Error):
            continue
    return result


def focused_in_panel(nodes, role, name, panel):
    """Whether the focused (role, name) node lies inside the given Trace panel."""
    for node_role, node_name, node in nodes:
        if (node_role, node_name) != (role, name):
            continue
        try:
            if not node.get_state_set().contains(Atspi.StateType.FOCUSED):
                continue
            rect = node.get_extents(Atspi.CoordType.SCREEN)
        except (AttributeError, GLib.Error):
            continue
        if trace_panel_contains_y(panel, rect.y):
            return True
    return False


def tab_to_accessible(anchor_name, target_name, role="button", max_tabs=24, panel=None):
    def matching_anchor(nodes):
        for role, name, node in nodes:
            if (role, name) != ("button", anchor_name):
                continue
            if panel is not None:
                try:
                    rect = node.get_extents(Atspi.CoordType.SCREEN)
                except (AttributeError, GLib.Error):
                    continue
                if not trace_panel_contains_y(panel, rect.y):
                    continue
            return node

    # Toolbar and settings actions can occur in multiple Trace views. Focus
    # the anchor in the requested pane, not whichever is enumerated first.
    anchor = poll(matching_anchor, f"Tab anchor {anchor_name!r} missing in {panel or 'view'}")
    assert anchor.grab_focus(), f"cannot focus Tab anchor {anchor_name!r}"
    # Wait for the focused anchor to survive another accessibility snapshot.
    # A live view can publish a replacement tree immediately after grab_focus.
    # Do not send Tab while the focus change is still being propagated.
    anchor_observations = 0

    def anchor_settled(nodes):
        nonlocal anchor_observations
        focused = (
            focused_in_panel(nodes, "button", anchor_name, panel)
            if panel is not None else ("button", anchor_name) in focused_accessibles(nodes)
        )
        anchor_observations = anchor_observations + 1 if focused else 0
        return True if anchor_observations >= 2 else None

    poll(anchor_settled, f"Tab anchor {anchor_name!r} did not retain focus", timeout=3)
    find(target_name, role)
    last_focus = [("button", anchor_name)]
    focus_history = []
    for step in range(1, max_tabs + 1):
        previous_focus = list(last_focus)
        subprocess.run(["xdotool", "key", "--clearmodifiers", "Tab"], check=True, timeout=5)

        # A live view can publish the accessibility tree later than 0.4 s
        # after a Tab. Wait (bounded) until the reported focus has moved from
        # the previous step, so one slow snapshot cannot make the next Tab
        # skip the target. A widget without an accessible focus report still
        # advances after the short grace period.
        moved_deadline = time.monotonic() + 2.0

        def reached_target(nodes):
            nonlocal last_focus
            last_focus = focused_accessibles(nodes)
            if (role, target_name) in last_focus and (
                panel is None or focused_in_panel(nodes, role, target_name, panel)
            ):
                return True
            if last_focus and last_focus != previous_focus:
                return False
            if time.monotonic() >= moved_deadline:
                return False
            return None

        try:
            reached = poll(reached_target, f"Tab did not focus {target_name!r}", timeout=2.5)
        except AssertionError:
            if current_app is not None and current_app.poll() is not None:
                raise
            reached = False
        if reached:
            print(f"Reached {target_name!r} with {step} Tab key(s)", flush=True)
            return
        focus_history.append((step, last_focus))
    raise AssertionError(
        f"Tab did not reach {target_name!r} after {max_tabs} keys; "
        f"focus history was {focus_history!r}"
    )


def verify_keyboard_column_filter(assert_ids, all_ids):
    """Check column help and validation in a keyboard-opened filter popover."""
    tab_to_accessible("Clear filters", "CAN ID")
    subprocess.run(["xdotool", "key", "shift+F10"], check=True, timeout=5)
    poll(
        lambda nodes: True if ("entry", "Column filter expression")
        in focused_accessibles(nodes) else None,
        "Shift+F10 did not open the column filter editor with keyboard focus",
    )
    find("Hex examples: 123, 100..1FF, 120/7F0, !123", "label")
    subprocess.run(["xdotool", "type", "123/"], check=True, timeout=5)
    id_error = (
        "Enter a hex ID, range (100..1FF), mask (120/7F0), list (123,456), "
        "or prefix ! to exclude."
    )
    poll(
        lambda nodes: True if sum(
            role == "label" and name == id_error for role, name, _ in nodes
        ) >= 2 else None,
        "invalid CAN ID should show inline guidance as well as the table error",
    )
    subprocess.run(["xdotool", "key", "ctrl+a"], check=True, timeout=5)
    subprocess.run(["xdotool", "type", "120/7F0"], check=True, timeout=5)
    assert_ids({"123"})
    subprocess.run(["xdotool", "key", "Escape"], check=True, timeout=5)
    poll(
        lambda nodes: True if ("button", "CAN ID") in focused_accessibles(nodes) else None,
        "Escape did not return keyboard focus to the CAN ID header",
    )
    assert_ids({"123"})
    click("Clear filters")
    assert_ids(all_ids)

    # The add filter menu works by keyboard and hands the focus to the new row.
    tab_to_accessible("Add filter group", "Add column filter")
    for item in ("button", "Add CAN ID filter"), ("entry", "CAN ID"):
        subprocess.run(["xdotool", "key", "space"], check=True, timeout=5)
        if item[0] == "button":
            find(item[1], "button")
            subprocess.run(["xdotool", "key", "Tab"], check=True, timeout=5)
        poll(lambda nodes: True if item in focused_accessibles(nodes) else None,
             f"keyboard did not reach {item}")
    subprocess.run(["xdotool", "type", "456"], check=True, timeout=5)
    assert_ids({"456"})
    click("Clear filters")
    assert_ids(all_ids)
    print("Passed column syntax help, inline validation, keyboard filter apply and Escape focus restore")


def verify_trace_filters():
    """Exercise all new filter forms and cell actions with stopped virtual capture."""
    def assert_ids(expected):
        # Use the same row structure as the keyboard-only fixture. Ignore
        # accessibility containers rather than depending on flat node offsets.
        def visible_ids(nodes):
            names = [(role, name) for role, name, _ in nodes]
            result = set()
            for index, (role, name) in enumerate(names):
                if role != "toggle button" or not name.isdigit():
                    continue
                labels = []
                for next_role, next_name in names[index + 1:]:
                    if next_role == "toggle button" and next_name.isdigit():
                        break
                    if next_role == "label":
                        labels.append(next_name)
                    if len(labels) == 3:
                        result.add(labels[2])
                        break
            return result
        poll(lambda nodes: True if visible_ids(nodes) == expected else None,
             f"fixed identities should be {expected}")

    # Keep one Trace visible so the ID and count assertions cannot read the
    # independently filtered Comparison Trace. The Rust suite tests isolation.
    click("Workspace panels")
    click_at_screen_position("Hide Comparison Trace", "button")
    find("Show Comparison Trace", "button")
    click("Filters", "toggle button")
    click_at_screen_position("Start", "button")
    find("Capturing", "label")
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n >= 8 else None),
         "fewer than eight accepted events")
    click_at_screen_position("Stop", "button")
    find("Stopped", "label")
    click_at_screen_position("Fixed", "toggle button")
    all_ids = {"123", "1ABCDE", "456", "0"}
    assert_ids(all_ids)

    # Unused filters take no space; their row opens from the add filter menu.
    poll(lambda nodes: True if nodes and not any(r == "entry" and n == "CAN ID"
                                                 for r, n, _ in nodes) else None,
         "an unused column filter is listed")
    show_column_filter("CAN ID")
    # Commands must stay above the filter form even in the short dock.
    def filter_commands_above_form(nodes):
        bounds = {}
        for role, name, node in nodes:
            if (role, name) in (("button", "Clear filters"),
                                ("button", "Add column filter"), ("entry", "CAN ID")):
                rect = node.get_extents(Atspi.CoordType.SCREEN)
                if rect.width > 0 and rect.height > 0:
                    bounds[name] = rect
        if len(bounds) != 3:
            return None
        entry_y = bounds["CAN ID"].y
        return True if all(bounds[name].y + bounds[name].height <= entry_y
                           for name in ("Clear filters", "Add column filter")) else None

    poll(filter_commands_above_form, "filter commands must be above the scrolling form")

    for query, expected in (
        ("120/7F0", {"123"}),
        ("123,456", {"123", "456"}),
        ("!123", all_ids - {"123"}),
    ):
        enter_at_screen_position("CAN ID", query)
        assert_ids(expected)
    enter_at_screen_position("CAN ID", "123/")
    find("Enter a hex ID, range (100..1FF), mask (120/7F0), list (123,456), or prefix ! to exclude.",
         "label")
    click_at_screen_position("Clear filters", "button")
    assert_ids(all_ids)

    for query, expected in (
        ("A? A?", {"1ABCDE"}),
        ("A0 A0/F0 F0", {"1ABCDE"}),
        ("=12 34", {"123"}),
        ("=", {"456", "0"}),
        ("!=", {"123", "1ABCDE"}),
    ):
        enter_at_screen_position("Data filter", query)
        assert_ids(expected)
    click_at_screen_position("Clear filters", "button")
    enter_at_screen_position("Channel filter", "!2")
    assert_ids({"123", "456"})
    click_at_screen_position("Clear filters", "button")
    enter_at_screen_position("Channel filter", "1,2")
    assert_ids(all_ids)
    click_at_screen_position("Clear filters", "button")

    # Right-click the ID header and edit its shared filter state.
    click_at_screen_position("CAN ID", "button", 3)
    enter_at_screen_position("Column filter expression", "120/7F0")
    click_at_screen_position("Done", "button")
    assert_ids({"123"})
    click_at_screen_position("Clear filters", "button")
    assert_ids(all_ids)

    # The header menu also reaches filters without a header, here hidden DLC,
    # and opens the editor for them.
    click("Filters", "toggle button")
    poll(lambda nodes: True if nodes and not any(n == "Add column filter" for _, n, _ in nodes)
         else None, "the filter editor did not close")
    click_at_screen_position("CAN ID", "button", 3)
    click_at_screen_position("Other filter", "button")
    click_at_screen_position("Add DLC filter", "button")
    poll(lambda nodes: True if ("entry", "DLC filter") in focused_accessibles(nodes) else None,
         "the DLC filter did not open with keyboard focus")
    enter_at_screen_position("DLC filter", "2")
    assert_ids({"123"})
    click_at_screen_position("Clear filters", "button")
    assert_ids(all_ids)

    # Real pointer input targets the ID cell, not a row index or toolbar.
    click_at_screen_position("123", "label", 3)
    click_at_screen_position("Copy cell", "button")
    wait_for_clipboard(lambda value: value == "123", "the numeric CAN ID")

    click_at_screen_position("123", "label", 3)
    click_at_screen_position("Copy displayed row (TSV)", "button")
    def expected_row(value):
        cells = value.split("\t")
        return (len(cells) == 8 and cells[0].isdigit()
                and cells[2:6] == ["CAN 1", "123", "Classic", "12 34"])
    wait_for_clipboard(expected_row, "eight displayed cells in column order")

    click_at_screen_position("123", "label", 3)
    click_at_screen_position("Select for Inspector", "button")
    find("0x123", "label")

    click_at_screen_position("123", "label", 3)
    click_at_screen_position("Filter to value", "button")
    assert_ids({"123"})
    click_at_screen_position("123", "label", 3)
    click_at_screen_position("Clear column filter", "button")
    assert_ids(all_ids)
    click_at_screen_position("123", "label", 3)
    click_at_screen_position("Exclude value", "button")
    assert_ids(all_ids - {"123"})

    # Clear one active filter without clearing another active column.
    enter_at_screen_position("Channel filter", "1")
    assert_ids({"456"})
    find("Clear CAN ID filter", "button")
    find("Clear Channel filter", "button")
    click_at_screen_position("Clear CAN ID filter", "button")
    assert_ids({"123", "456"})
    click_at_screen_position("Clear filters", "button")
    assert_ids(all_ids)
    verify_keyboard_column_filter(assert_ids, all_ids)

    # The filter icon already opened the side editor. Geometry and actual
    # filtering must both work; changing tabs may not clear a filter.
    enter("CAN ID", "123")
    assert_ids({"123"})
    def dock_geometry(nodes, edge):
        entry = next((node for role, name, node in nodes
                      if role == "entry" and name == "CAN ID"), None)
        header = next((node for role, name, node in nodes
                       if role == "button" and name in
                       ("Sequence", "Sequence ↑", "Sequence ↓",
                        "First retained", "First retained ↑", "First retained ↓")), None)
        if entry is None or header is None:
            return None
        e = entry.get_extents(Atspi.CoordType.SCREEN)
        h = header.get_extents(Atspi.CoordType.SCREEN)
        placed = {
            "left": e.x + e.width <= h.x,
            "right": e.x >= h.x + h.width,
            "above trace": e.y + e.height <= h.y,
            "below trace": e.y >= h.y + h.height,
        }
        return True if e.width > 0 and h.width > 0 and placed[edge] else None
    poll(lambda nodes: dock_geometry(nodes, "left"), "initial left filter dock missing")
    for edge in ("right", "above trace", "below trace", "left"):
        click_at_screen_position(f"Dock filters {edge}", "toggle button")
        poll(lambda nodes: dock_geometry(nodes, edge), f"filter dock not {edge}")
        assert_ids({"123"})
    click_at_screen_position("Clear CAN ID filter", "button")
    assert_ids(all_ids)
    # One group holds a Pass and a Stop list and is switched as a whole.
    for kind, expected in (("Pass", {"123"}), ("Stop", all_ids - {"123"})):
        enter_at_screen_position(f"Add {kind} ID, message or signal", "123")
        subprocess.run(["xdotool", "key", "Return"], check=True, timeout=5)
        find("Remove rule", "button")
        assert_ids(all_ids)
        click_at_screen_position("Enable Filter 1", "check box")
        assert_ids(expected)
        click_at_screen_position("Enable Filter 1", "check box")
        assert_ids(all_ids)
        click_at_screen_position("Remove rule", "button")
        poll(lambda nodes: True if not any(n == "Remove rule" for _, n, _ in nodes) else None,
             f"{kind} rule was not removed")
    enter_at_screen_position("CAN ID", "123")
    click_at_screen_position("Add filter group", "button")
    find("Enable Filter 2", "check box")
    assert_ids({"123"})
    # The collapsed shortcuts distinguish column filters from bypassed groups.
    click_at_screen_position("Bypass", "check box")
    click("Filters", "toggle button")
    find("Column filters (1)", "button")
    click_at_screen_position("Pass / Stop · Off", "button")
    click_at_screen_position("Bypass", "check box")
    click("Filters", "toggle button")
    click_at_screen_position("Column filters (1)", "button")
    assert_ids({"123"})
    poll(lambda nodes: True if trace_entry_value(nodes, "CAN ID") == "123" else None,
         "reopening from the summary lost the expression")
    # Closing is presentation-only: the active query and marker must survive.
    click("Filters", "toggle button")
    poll(lambda nodes: True if not any(r == "entry" and n == "CAN ID" for r, n, _ in nodes)
         else None, "closing Filters did not hide the editor")
    find("Filters (1 active)", "toggle button")
    assert_ids({"123"})
    click("Filters (1 active)", "toggle button")
    poll(lambda nodes: True if trace_entry_value(nodes, "CAN ID") == "123" else None,
         "reopening the filter editor lost its expression")
    click("Columns", "toggle button")
    find("Reset columns", "button")
    assert_ids({"123"})
    poll(lambda nodes: True if not any(r == "entry" and n == "CAN ID" for r, n, _ in nodes)
         else None, "Filters and Columns should be exclusive side tabs")
    click("Filters (1 active)", "toggle button")
    poll(lambda nodes: True if trace_entry_value(nodes, "CAN ID") == "123" else None,
         "switching the side editor cleared its filter")
    click("Clear filters", "button")
    click("Filters", "toggle button")
    assert_ids(all_ids)
    print("Passed native Trace filters, table headers, side tabs and independent clear")


def verify_restart():
    find("Trace", "page tab")
    click("Workspace panels")
    find("Show Inspector", "button")
    click("Show Inspector")
    find("Inspector", "page tab")
    print("Passed layout loading across process restarts")


def verify_corruption():
    find("Trace", "page tab")
    find("Inspector", "page tab")
    poll(
        lambda nodes: True if any(
            role == "label" and name.startswith("Unable to load saved layout:")
            for role, name, _ in nodes
        ) else None,
        "expected startup corruption notice",
    )
    click("Start")
    find("Capturing", "label")
    click("Stop")
    find("Stopped", "label")
    print("Passed corrupt-layout fallback, diagnostic and continued capture")


def trace_headers(nodes, panel):
    """Return Trace header buttons from one panel in their on-screen order."""
    rows = []
    for role, name, node in nodes:
        if role != "button":
            continue
        label = name.split(" ", 1)[0] if name.startswith("Sequence ") else name
        if label not in {"Sequence", "Time (s)", "Channel", "CAN ID", "Format", "Data"}:
            continue
        try:
            rect = node.get_extents(Atspi.CoordType.SCREEN)
            if trace_panel_contains_y(panel, rect.y):
                rows.append((rect.x, rect.y, rect.width, rect.height, label, node))
        except (AttributeError, GLib.Error):
            continue
    return sorted(rows, key=lambda row: row[0])


def trace_order_from_nodes(nodes, panel):
    """Return one panel's header order from an already queried AT-SPI snapshot."""
    return [row[4] for row in trace_headers(nodes, panel)]


def wait_for_trace_orders(expected_primary, expected_comparison, label, timeout=5):
    """Poll both panel orders from the same fresh AT-SPI tree on each attempt."""
    deadline = time.monotonic() + timeout
    last_observed = {"primary": [], "comparison": []}
    last_error = None
    while time.monotonic() < deadline:
        try:
            nodes = [(normalized_role(node), node.get_name() or "", node)
                     for node in walk(Atspi.get_desktop(0))]
            last_observed = {
                "primary": trace_order_from_nodes(nodes, "primary")[:6],
                "comparison": trace_order_from_nodes(nodes, "comparison")[:6],
            }
        except GLib.Error as error:
            last_error = str(error)
            time.sleep(0.08)
            continue
        if (last_observed["primary"] == expected_primary
                and last_observed["comparison"] == expected_comparison):
            return last_observed
        time.sleep(0.08)
    details = (
        f"{label}; expected primary={expected_primary!r}, comparison={expected_comparison!r}; "
        f"last observed primary={last_observed['primary']!r}, "
        f"comparison={last_observed['comparison']!r}"
    )
    if last_error is not None:
        details += f"; last AT-SPI error={last_error}"
    raise AssertionError(details)


def trace_spins(panel, attempts=5):
    """Width spin buttons of one pane in reading order.

    egui rebuilds the accessibility tree while it is walked, so a stale node
    restarts the query instead of failing the run.
    """
    for _ in range(attempts - 1):
        try:
            return _trace_spins_once(panel)
        except GLib.Error:
            time.sleep(0.1)
    return _trace_spins_once(panel)


def _trace_spins_once(panel):
    result = []
    for node in walk(Atspi.get_desktop(0)):
        if normalized_role(node) != "spin button":
            continue
        try:
            rect = node.get_extents(Atspi.CoordType.SCREEN)
            if trace_panel_contains_y(panel, rect.y):
                result.append((rect.x, node.get_current_value(), node, rect.y))
        except (AttributeError, GLib.Error):
            continue
    # Reading order: the width editors wrap over several rows in a narrow side editor.
    return [row[:3] for row in sorted(result, key=lambda row: (row[3] // 8, row[0]))]


def trace_panel_contains_y(panel, y):
    if comparison_tab_y is None:
        return panel == "primary"
    return ((panel == "primary" and y < comparison_tab_y)
            or (panel == "comparison" and y >= comparison_tab_y))


def trace_sort_from_nodes(nodes, panel):
    """Return the active sort column and direction for one Trace pane."""
    active = []
    for role, name, node in nodes:
        if role != "button":
            continue
        parts = name.rsplit(" ", 1)
        if len(parts) != 2 or parts[1] not in ("↑", "↓"):
            continue
        column = parts[0]
        if column == "First retained":
            column = "Sequence"
        if column not in {
            "Sequence", "Time (s)", "Channel", "CAN ID",
            "Format", "Data", "Count", "Cycle (ms)",
        }:
            continue
        try:
            rect = node.get_extents(Atspi.CoordType.SCREEN)
        except (AttributeError, GLib.Error):
            continue
        if trace_panel_contains_y(panel, rect.y):
            active.append((column, parts[1]))
    return active[0] if len(active) == 1 else None


def trace_entry_value(nodes, name):
    for role, label, node in nodes:
        if role != "entry" or label != name:
            continue
        try:
            text = node.get_text_iface()
            count = Atspi.Text.get_character_count(text)
            return Atspi.Text.get_text(text, 0, count)
        except (AttributeError, GLib.Error):
            return None


def trace_panel_is_fixed(nodes, panel):
    for role, name, node in nodes:
        if role != "button" or name not in ("First retained", "First retained ↑", "First retained ↓"):
            continue
        try:
            rect = node.get_extents(Atspi.CoordType.SCREEN)
        except (AttributeError, GLib.Error):
            continue
        if trace_panel_contains_y(panel, rect.y):
            return True
    return False


def trace_header_position(panel, column):
    def position(nodes):
        for role, name, node in nodes:
            if role != "button":
                continue
            base = name.rsplit(" ", 1)[0] if name.endswith((" ↑", " ↓")) else name
            if base == "First retained":
                base = "Sequence"
            if base != column:
                continue
            try:
                rect = node.get_extents(Atspi.CoordType.SCREEN)
            except (AttributeError, GLib.Error):
                continue
            if rect.width > 0 and rect.height > 0 and trace_panel_contains_y(panel, rect.y):
                return rect.x + rect.width // 2, rect.y + rect.height // 2

    return poll(position, f"no visible {column!r} sort header in {panel} Trace")


def trace_row_sequences(nodes, panel):
    sequences = []
    for role, name, node in nodes:
        if role != "toggle button" or not name.isdigit():
            continue
        try:
            rect = node.get_extents(Atspi.CoordType.SCREEN)
        except (AttributeError, GLib.Error):
            continue
        if rect.width > 0 and rect.height > 0 and trace_panel_contains_y(panel, rect.y):
            sequences.append(int(name))
    return sequences


def trace_follow_node(nodes, panel):
    for role, name, node in nodes:
        if name != "Follow":
            continue
        try:
            if node.get_role() != Atspi.Role.CHECK_BOX:
                continue
            rect = node.get_extents(Atspi.CoordType.SCREEN)
            if rect.width > 0 and rect.height > 0 and trace_panel_contains_y(panel, rect.y):
                return node
        except (AttributeError, GLib.Error):
            continue


def trace_follow_checked(nodes, panel):
    node = trace_follow_node(nodes, panel)
    if node is not None:
        return node.get_state_set().contains(Atspi.StateType.CHECKED)


def trace_follow_position(panel):
    def position(nodes):
        node = trace_follow_node(nodes, panel)
        if node is not None:
            rect = node.get_extents(Atspi.CoordType.SCREEN)
            return rect.x + rect.width // 2, rect.y + rect.height // 2

    return poll(position, f"no visible Follow checkbox in {panel} Trace")


def click_trace_header(panel, column, times=1):
    for _ in range(times):
        before = poll(
            lambda nodes: trace_sort_from_nodes(nodes, panel),
            f"no active sort in {panel} Trace",
        )
        direction = "↓" if before == (column, "↑") else "↑"
        # A wide Data column or open sidebar can clip Count at the right
        # edge. Focus the actual header and activate it with a native key;
        # coordinate clicks on its unclipped accessibility bounds can hit
        # another panel instead. Pointer coverage remains in trace-filters
        # and the dedicated column drag/reorder tests.
        def header_node(nodes):
            for role, name, node in nodes:
                if role != "button":
                    continue
                base = name.rsplit(" ", 1)[0] if name.endswith((" ↑", " ↓")) else name
                if base == "First retained":
                    base = "Sequence"
                if base != column:
                    continue
                rect = node.get_extents(Atspi.CoordType.SCREEN)
                if trace_panel_contains_y(panel, rect.y):
                    return node
        node = poll(header_node, f"no {column!r} header in {panel} Trace")
        assert node.grab_focus(), f"cannot focus {panel} {column!r} header"
        def header_focused(nodes):
            target = header_node(nodes)
            return True if target is not None and target.get_state_set().contains(
                Atspi.StateType.FOCUSED) else None
        poll(header_focused, f"{panel} {column!r} header did not receive focus")
        subprocess.run(["xdotool", "key", "space"], check=True, timeout=5)
        poll(
            lambda nodes: (
                True
                if trace_sort_from_nodes(nodes, panel) == (column, direction)
                else None
            ),
            f"{panel} Trace sort should be {column} {direction}",
        )


def trace_preferences_match(nodes, primary_filter, comparison_filter,
                            primary_sort, comparison_sort, primary_fixed,
                            comparison_fixed):
    return (
        trace_entry_value(nodes, "CAN ID") == primary_filter
        and trace_entry_value(nodes, "Comparison CAN ID") == comparison_filter
        and trace_sort_from_nodes(nodes, "primary") == primary_sort
        and trace_sort_from_nodes(nodes, "comparison") == comparison_sort
        and trace_panel_is_fixed(nodes, "primary") is primary_fixed
        and trace_panel_is_fixed(nodes, "comparison") is comparison_fixed
    )


def wait_for_trace_preferences(primary_filter, comparison_filter,
                               primary_sort, comparison_sort,
                               primary_fixed=True, comparison_fixed=False):
    poll(
        lambda nodes: True if trace_preferences_match(
            nodes, primary_filter, comparison_filter, primary_sort,
            comparison_sort, primary_fixed, comparison_fixed,
        ) else None,
        "Trace filter, sort or mode preferences did not match the saved values",
    )


def verify_trace_preferences(app):
    """Save independent filters/sorts for both modes and prove explicit Restore reapplies them."""
    find("Trace", "page tab")
    find("Comparison Trace", "page tab")
    click("Start")
    find("Capturing", "label")
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n >= 8 else None),
         "fewer than eight accepted events")
    click("Stop")
    find("Stopped", "label")

    # Both Trace filters start collapsed.
    click("Filters", "toggle button")
    assert poll(
        lambda nodes: next(
            (n for r, name, n in nodes
             if r == "toggle button"
             and re.fullmatch(r"Comparison Filters( \(\d+ active\))?", name)),
            None),
        "Comparison Filters toggle missing",
    ).do_action(0), "cannot click Comparison Filters"
    enter("CAN ID", "123")
    enter("Comparison CAN ID", "1ABCDE")
    click_trace_header("primary", "CAN ID")
    click_trace_header("comparison", "Channel", times=2)
    chronological = ("123", "1ABCDE", ("CAN ID", "↑"), ("Channel", "↓"), False, False)
    wait_for_trace_preferences(*chronological)

    click("Fixed", "toggle button")
    click("Comparison Fixed", "toggle button")
    enter("CAN ID", "456")
    enter("Comparison CAN ID", "0")
    click_trace_header("primary", "Count")
    click_trace_header("comparison", "Data", times=2)
    fixed = ("456", "0", ("Count", "↑"), ("Data", "↓"), True, True)
    wait_for_trace_preferences(*fixed)

    click("Save layout")
    find("Layout saved", "label")
    saved_layout = Path(os.environ["XDG_STATE_HOME"]) / "canexus-studio" / "workspace-layout.json"
    assert saved_layout.is_file(), f"saved layout was not created at {saved_layout}"

    enter("CAN ID", "1ABCDE")
    enter("Comparison CAN ID", "123")
    click_trace_header("primary", "Count")
    click_trace_header("comparison", "Data")
    click("Restore layout")
    wait_for_trace_preferences(*fixed)

    click("Fixed", "toggle button")  # single mode toggle: back to Chronological
    click("Comparison Fixed", "toggle button")  # back to Chronological
    wait_for_trace_preferences(*chronological)
    print("Passed Trace preference save/restore across independent panels")

    # Exercise the new live-navigation action without modifying the saved
    # fixture. Both panels begin in Fixed, with independent persisted filters.
    click("Fixed", "toggle button")
    click("Comparison Fixed", "toggle button")
    wait_for_trace_preferences(*fixed)
    click("Start")
    find("Capturing", "label")
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n >= 8 else None),
         "fewer than eight accepted events before freeze")
    click("Freeze view")
    find("Resume view", "button")
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n >= 64 else None),
         "capture did not continue while frozen", timeout=12)

    # Real Space key activates the named comparison panel button.
    target = find("Comparison Jump to Live", "button")
    assert target.grab_focus(), "cannot focus Comparison Jump to Live"
    # AT-SPI focus requests are asynchronous, as for primary Jump to Live.
    poll(lambda nodes: True if focused_in_panel(
        nodes, "button", "Comparison Jump to Live", "comparison") else None,
        "Comparison Jump to Live did not receive focus", timeout=3)
    print("Confirmed comparison Jump to Live keyboard focus", flush=True)
    subprocess.run(["xdotool", "key", "--clearmodifiers", "space"], check=True, timeout=5)
    # Freeze is per view: Jump to Live on the comparison view leaves the frozen
    # primary view alone. Give the click time to take effect, then require the
    # primary to still be frozen; resume it explicitly.
    time.sleep(0.5)
    find("Resume view", "button")
    click("Resume view")
    find("Freeze view", "button")
    find("Capturing", "label")
    wait_for_trace_preferences("456", "1ABCDE", ("Count", "↑"),
                               ("Sequence", "↑"), True, False)

    def comparison_near_live(nodes):
        for role, name, node in nodes:
            if role != "toggle button" or not name.isdigit() or int(name) < 48:
                continue
            try:
                rect = node.get_extents(Atspi.CoordType.SCREEN)
            except (AttributeError, GLib.Error):
                continue
            if trace_panel_contains_y("comparison", rect.y):
                return True
        return None

    poll(comparison_near_live, "comparison Trace did not jump near the live end")

    live_sequence = poll(
        lambda nodes: (
            max(sequences)
            if (sequences := trace_row_sequences(nodes, "comparison"))
            and max(sequences) >= 48
            else None
        ),
        "no comparison rows near the live end",
    )
    poll(
        lambda nodes: True if trace_follow_checked(nodes, "comparison") is True else None,
        "comparison Trace should initially follow live",
    )

    comparison_sequence_x, comparison_header_y = trace_header_position(
        "comparison", "Sequence",
    )

    def comparison_row_position(nodes):
        for role, name, node in nodes:
            if role != "toggle button" or not name.isdigit():
                continue
            try:
                rect = node.get_extents(Atspi.CoordType.SCREEN)
            except (AttributeError, GLib.Error):
                continue
            row_y = rect.y + rect.height // 2
            if (
                rect.width > 0
                and rect.height > 0
                and trace_panel_contains_y("comparison", row_y)
                and row_y >= comparison_header_y + 25
            ):
                return comparison_sequence_x, row_y

    scroll_x, scroll_y = poll(
        comparison_row_position,
        "no visible comparison row for manual scroll",
    )
    subprocess.run(
        ["xdotool", "mousemove", str(scroll_x), str(scroll_y),
         "click", "--repeat", "6", "--delay", "80", "4"],
        check=True, timeout=5,
    )
    poll(
        lambda nodes: True if trace_follow_checked(nodes, "comparison") is False else None,
        "manual comparison scroll should clear Follow",
    )
    find("Capturing", "label")
    # While paused, capture continues but the scrolled-away view must not move.
    def paused_view_is_stable(_nodes):
        first = poll(
            lambda nodes: max(trace_row_sequences(nodes, "comparison") or [0]) or None,
            "no visible comparison rows after manual scroll",
        )
        time.sleep(0.6)
        second = poll(
            lambda nodes: max(trace_row_sequences(nodes, "comparison") or [0]) or None,
            "no visible comparison rows after manual scroll",
        )
        return first if first == second else None

    scrolled_sequence = poll(
        paused_view_is_stable,
        "paused comparison Trace kept moving after manual scroll",
        timeout=20,
    )

    follow_x, follow_y = trace_follow_position("comparison")
    subprocess.run(
        ["xdotool", "mousemove", str(follow_x), str(follow_y), "click", "1"],
        check=True, timeout=5,
    )
    poll(
        lambda nodes: True if trace_follow_checked(nodes, "comparison") is True else None,
        "comparison Follow checkbox did not re-enable",
    )
    find("Capturing", "label")
    poll(
        lambda nodes: (
            True
            if (sequences := trace_row_sequences(nodes, "comparison"))
            and max(sequences) > max(live_sequence, scrolled_sequence)
            else None
        ),
        "comparison Follow did not return to the live rows",
    )

    click("Stop")
    find("Stopped", "label")
    print("Passed keyboard Jump to Live, scroll Follow, and capture isolation")


UNSEEN_LABEL = re.compile(r"(Up to )?\d+ new since pause")


def unseen_labels(nodes, panel):
    """Return unseen-count labels drawn inside one Trace panel."""
    found = []
    for role, name, node in nodes:
        if role != "label" or not UNSEEN_LABEL.match(name):
            continue
        try:
            rect = node.get_extents(Atspi.CoordType.SCREEN)
        except (AttributeError, GLib.Error):
            continue
        if rect.width > 0 and rect.height > 0 and trace_panel_contains_y(panel, rect.y):
            found.append(name)
    return found


def wait_unseen(panel, present, description, timeout=12):
    return poll(
        lambda nodes: (
            labels or True
            if bool(labels := unseen_labels(nodes, panel)) == present
            else None
        ),
        description,
        timeout=timeout,
    )


def verify_trace_live():
    """Per-view freeze, scroll-away pause, unseen counts, Jump to Live and keyboard sort.

    REQ-TRACE-018/023/054: every step watches the accepted count so capture
    continuing is proven, and both Trace views are observed independently.
    """
    click("Start")
    find("Capturing", "label")
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n >= 16 else None),
         "fewer than sixteen accepted events")

    # --- Independent freeze: the views freeze and resume separately. ---
    click("Freeze view")
    find("Resume view", "button")
    find("Freeze comparison view", "button")
    wait_unseen("primary", True, "frozen primary view shows no unseen count")
    wait_unseen("comparison", False, "unfrozen comparison view must not show unseen count")
    click("Freeze comparison view")
    find("Resume comparison view", "button")
    find("Comparison view frozen", "label")
    frozen_count = poll(lambda nodes: accepted(nodes), "no accepted count while frozen")
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n > frozen_count + 4 else None),
         "capture stopped while both views were frozen", timeout=12)
    click("Resume view")
    find("Freeze view", "button")
    find("Resume comparison view", "button")
    wait_unseen("primary", False, "resumed primary view still shows unseen count")
    wait_unseen("comparison", True, "frozen comparison view lost its unseen count")
    click("Resume comparison view")
    find("Freeze comparison view", "button")
    wait_unseen("comparison", False, "resumed comparison view still shows unseen count")
    find("Capturing", "label")
    print("Passed independent per-view freeze with continuing capture", flush=True)

    # --- Scroll-away pause on the comparison view only. ---
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n >= 64 else None),
         "fewer than sixty-four accepted events", timeout=20)
    poll(lambda nodes: True if trace_follow_checked(nodes, "comparison") is True else None,
         "comparison Trace should initially follow live")
    sequence_x, header_y = trace_header_position("comparison", "Sequence")

    def row_position(nodes):
        for role, name, node in nodes:
            if role != "toggle button" or not name.isdigit():
                continue
            try:
                rect = node.get_extents(Atspi.CoordType.SCREEN)
            except (AttributeError, GLib.Error):
                continue
            row_y = rect.y + rect.height // 2
            if (rect.width > 0 and rect.height > 0
                    and trace_panel_contains_y("comparison", row_y)
                    and row_y >= header_y + 25):
                return sequence_x, row_y

    scroll_x, scroll_y = poll(row_position, "no visible comparison row for manual scroll")
    before_scroll = poll(lambda nodes: accepted(nodes), "no accepted count before scroll")
    subprocess.run(
        ["xdotool", "mousemove", str(scroll_x), str(scroll_y),
         "click", "--repeat", "6", "--delay", "80", "4"],
        check=True, timeout=5,
    )
    poll(lambda nodes: True if trace_follow_checked(nodes, "comparison") is False else None,
         "scrolling away should pause comparison Follow")
    # The pause is per view and capture continues: accepted grows, the
    # comparison view shows an unseen count, the primary view keeps following.
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n > before_scroll + 4 else None),
         "capture stopped while the comparison view was scrolled away", timeout=12)
    wait_unseen("comparison", True, "no unseen count after scrolling away")
    wait_unseen("primary", False, "scrolling the comparison view paused the primary view")
    poll(lambda nodes: True if trace_follow_checked(nodes, "primary") is True else None,
         "comparison scroll cleared primary Follow")
    scrolled = poll(
        lambda nodes: max(trace_row_sequences(nodes, "comparison") or [0]) or None,
        "no comparison rows after scrolling away",
    )
    find("Capturing", "label")

    # --- Jump to Live resumes the paused view and clears its count. ---
    click("Comparison Jump to Live")
    poll(lambda nodes: True if trace_follow_checked(nodes, "comparison") is True else None,
         "Jump to Live did not resume comparison Follow")
    wait_unseen("comparison", False, "Jump to Live left the unseen count visible")
    poll(
        lambda nodes: (
            True if (rows := trace_row_sequences(nodes, "comparison"))
            and max(rows) > scrolled else None
        ),
        "comparison view did not return to the live rows", timeout=12,
    )
    find("Capturing", "label")
    print("Passed scroll-away pause, unseen count and Jump to Live", flush=True)

    # --- Keyboard sort pauses only the sorted view; Jump to Live resumes it. ---
    # The filter editor starts closed. Use the always-present toolbar action
    # as a Tab anchor, rather than opening settings just to reach the table.
    find("Filters", "toggle button")
    poll(lambda nodes: True if not any(r == "entry" and n == "CAN ID" for r, n, _ in nodes)
         else None, "primary filter editor should remain closed during live navigation")
    tab_to_accessible("More Trace actions", "Sequence ↑", panel="primary")
    subprocess.run(["xdotool", "key", "space"], check=True, timeout=5)
    poll(lambda nodes: True if trace_sort_from_nodes(nodes, "primary") == ("Sequence", "↓") else None,
         "Space on the focused Sequence header did not sort descending")
    poll(lambda nodes: True if trace_follow_checked(nodes, "primary") is False else None,
         "keyboard sort should pause primary Follow")
    wait_unseen("primary", True, "no unseen count after keyboard sort")
    # AT-SPI focus requests are asynchronous. Sending Space to the old
    # Sequence header can restore ascending sort without resuming Follow.
    jump = find("Jump to Live", "button")
    assert jump.grab_focus(), "cannot request primary Jump to Live focus"
    poll(lambda nodes: True if focused_in_panel(nodes, "button", "Jump to Live", "primary")
         else None, "primary Jump to Live did not receive focus", timeout=3)
    print("Confirmed primary Jump to Live keyboard focus", flush=True)
    subprocess.run(["xdotool", "key", "space"], check=True, timeout=5)
    poll(lambda nodes: True if trace_sort_from_nodes(nodes, "primary") == ("Sequence", "↑") else None,
         "keyboard Jump to Live did not restore chronological ascending order")
    poll(lambda nodes: True if trace_follow_checked(nodes, "primary") is True else None,
         "keyboard Jump to Live did not resume primary Follow")
    wait_unseen("primary", False, "keyboard Jump to Live left the unseen count visible")
    click("Stop")
    find("Stopped", "label")
    print("Passed keyboard header sort pause and Jump to Live", flush=True)


EVICTED = re.compile(r"Trace evicted (\d+)")


def evicted(nodes):
    for role, name, _ in nodes:
        if role == "label" and (match := EVICTED.search(name)):
            return int(match.group(1))


def verify_trace_loss():
    """Eviction is visible: tiny retention shows counters and a distinct unseen label.

    Runs with CANEXUS_TEST_RETENTION_BATCHES set (REQ-TRACE-024/050).
    """
    click("Start")
    find("Capturing", "label")
    poll(lambda nodes: (n if (n := evicted(nodes)) else None),
         "tiny retention never reported a non-zero Trace evicted counter", timeout=20)
    click("Freeze view")
    find("Resume view", "button")
    label = poll(
        lambda nodes: next(
            (name for name in unseen_labels(nodes, "primary") if "some evicted" in name),
            None,
        ),
        "the unseen label did not distinguish evicted frames", timeout=20,
    )
    print(f"Unseen label with eviction: {label!r}", flush=True)
    final = poll(lambda nodes: evicted(nodes), "eviction counter disappeared")
    assert final > 0, final
    click("Resume view")
    click("Stop")
    find("Stopped", "label")
    print("Passed visible eviction counters and unseen loss distinction", flush=True)


def verify_trace_preferences_restart():
    """Verify saved panel preferences load after restart without capture or selection."""
    find("Trace", "page tab")
    find("Comparison Trace", "page tab")
    find("Inspector", "page tab")
    poll(lambda nodes: True if accepted(nodes) == 0 else None,
         "a prior capture was unexpectedly restored", timeout=8)
    assert not any(role == "toggle button" and name.isdigit()
                   for role, name, _ in poll(lambda nodes: nodes or None,
                                             "application accessibility tree is empty")), \
        "capture rows were unexpectedly restored"
    find("No frame selected. Select a sequence in Trace to inspect it.", "label")
    wait_for_trace_preferences(
        "123", "1ABCDE", ("CAN ID", "↑"), ("Channel", "↓"), False, False,
    )
    click("Fixed", "toggle button")
    click("Comparison Fixed", "toggle button")
    wait_for_trace_preferences("456", "0", ("Count", "↑"), ("Data", "↓"), True, True)
    print("Passed independent Trace filter and sort preferences for both modes across restart")


def visible_x11_windows(process_id):
    result = subprocess.run(
        ["xdotool", "search", "--onlyvisible", "--pid", str(process_id)],
        check=False, capture_output=True, text=True, timeout=5,
    )
    if result.returncode not in (0, 1):
        raise AssertionError(f"xdotool could not list app windows: {result.stderr}")
    return {window for window in result.stdout.splitlines() if window}


def verify_floating_panels(app):
    find("Trace", "page tab")
    find("Comparison Trace", "page tab")
    find("Inspector", "page tab")
    main_windows = poll(
        lambda _nodes: visible_x11_windows(app.pid) or None,
        "no visible CANexus X11 window",
        process=app,
    )
    if len(main_windows) != 1:
        raise AssertionError(f"expected one root window before floating, found {main_windows}")

    click("Start")
    find("Capturing", "label")
    poll(lambda nodes: (n if (n := accepted(nodes)) is not None and n >= 8 else None),
         "fewer than eight captured frames")
    click("Stop")
    find("Stopped", "label")

    sequence_x, comparison_header_y = trace_header_position("comparison", "Sequence")

    def comparison_row_position(nodes):
        for role, name, node in nodes:
            if role != "toggle button" or not name.isdigit():
                continue
            try:
                rect = node.get_extents(Atspi.CoordType.SCREEN)
            except (AttributeError, GLib.Error):
                continue
            row_y = rect.y + rect.height // 2
            if (
                rect.width > 0
                and rect.height > 0
                and trace_panel_contains_y("comparison", row_y)
                and row_y >= comparison_header_y + 25
            ):
                return sequence_x, row_y

    row_x, row_y = poll(comparison_row_position, "no visible Comparison Trace row to select")
    subprocess.run(
        ["xdotool", "mousemove", str(row_x), str(row_y), "click", "1"],
        check=True, timeout=5,
    )

    def selected_sequence(nodes):
        return next(
            (name for role, name, _ in nodes
             if role == "label" and re.fullmatch(r"Sequence \d+ · \d+ ms", name)),
            None,
        )

    selection = poll(selected_sequence, "Inspector did not show a selected Trace row")

    click_at_screen_position("Comparison Trace", "page tab", 3)
    click_at_screen_position("Float", "menu item")
    def one_floating_window(_nodes):
        windows = visible_x11_windows(app.pid)
        if len(windows) == len(main_windows) + 1 and main_windows <= windows:
            return windows

    floating_windows = poll(
        one_floating_window,
        "Floating Comparison Trace did not create its own visible X11 window",
        process=app,
    )
    if len(floating_windows - main_windows) != 1:
        raise AssertionError(f"expected one native floating window, found {floating_windows}")
    poll(
        lambda nodes: True if selection in [name for role, name, _ in nodes] else None,
        "Inspector selection changed while Comparison Trace floated",
    )

    click("Save layout")
    find("Layout saved", "label")
    saved_layout = Path(os.environ["XDG_STATE_HOME"]) / "canexus-studio" / "workspace-layout.json"
    assert saved_layout.is_file(), f"saved layout was not created at {saved_layout}"

    click("Dock floating panels", "button")
    poll(
        lambda _nodes: True if visible_x11_windows(app.pid) == main_windows else None,
        "floating X11 window did not disappear after redocking into Trace",
        process=app,
    )
    find("Comparison Trace", "page tab")
    find("Inspector", "page tab")
    click("Restore layout")
    find("Layout restored", "label")
    restored_windows = poll(
        one_floating_window,
        "restoring the saved floating layout did not recreate its X11 window",
        process=app,
    )
    if len(restored_windows - main_windows) != 1:
        raise AssertionError(f"expected one restored native floating window, found {restored_windows}")
    poll(
        lambda nodes: True if selection in [name for role, name, _ in nodes] else None,
        "Inspector selection changed after restoring the floating layout",
    )
    click("Dock floating panels", "button")
    poll(
        lambda _nodes: True if visible_x11_windows(app.pid) == main_windows else None,
        "restored floating X11 window did not redock",
        process=app,
    )
    click("Trace", "page tab")
    poll(
        lambda nodes: True if selection in [name for role, name, _ in nodes] else None,
        "root Trace/Inspector state did not survive redocking",
    )
    # Keep the existing mouse and saved-layout coverage. Exercise the new
    # per-panel command path using real keyboard events in the root window.
    root_window = next(iter(main_windows))

    def keyboard_command(label):
        subprocess.run(
            ["xdotool", "windowfocus", root_window, "key", "ctrl+k"],
            check=True, timeout=5,
        )
        find("Search commands - Up/Down to select - Enter to run - Esc to close", "label")

        def focused_search_text(nodes):
            for role, name, node in nodes:
                if role != "entry" or (role, name) not in focused_accessibles(nodes):
                    continue
                try:
                    if not node.get_state_set().contains(Atspi.StateType.FOCUSED):
                        continue
                    text = node.get_text_iface()
                    count = Atspi.Text.get_character_count(text)
                    return Atspi.Text.get_text(text, 0, count)
                except (AttributeError, GLib.Error):
                    continue
            return None

        poll(
            lambda nodes: True if focused_search_text(nodes) == "" else None,
            "command palette did not focus its empty search entry",
            process=app,
        )
        subprocess.run(["xdotool", "type", "--clearmodifiers", label], check=True, timeout=5)
        poll(
            lambda nodes: True if focused_search_text(nodes) == label else None,
            f"command search did not receive {label!r}",
            process=app,
        )

        def available_command(nodes):
            # egui's selected Button is exposed as a toggle button by AT-SPI.
            for role, name, node in nodes:
                if name == label and role in ("button", "toggle button"):
                    if node.get_state_set().contains(Atspi.StateType.ENABLED):
                        return True
            return None

        poll(available_command, f"enabled command {label!r} missing", process=app)
        subprocess.run(["xdotool", "key", "Return"], check=True, timeout=5)

    # Open the Trace editor explicitly before testing external input focus.
    click("Filters", "toggle button")
    show_column_filter("CAN ID")
    # The added field takes the focus, and text fields keep Ctrl+K.
    assert find("Clear filters", "button").grab_focus(), "cannot leave the filter field"
    poll(lambda nodes: True if ("button", "Clear filters") in focused_accessibles(nodes) else None,
         "focus did not leave the filter field", process=app)

    # Escape must dismiss the palette even after an unrelated widget receives focus.
    hint = "Search commands - Up/Down to select - Enter to run - Esc to close"
    subprocess.run(
        ["xdotool", "windowfocus", root_window, "key", "ctrl+k"],
        check=True, timeout=5,
    )
    find(hint, "label")
    # The compact theme menu can be behind the centered command palette.
    # Focus a real Trace input outside it and prove that focus actually moved.
    click_at_screen_position("CAN ID", "entry")
    poll(
        lambda nodes: True if ("entry", "CAN ID") in focused_accessibles(nodes) else None,
        "external Trace input did not receive focus while the palette was open",
        process=app,
    )
    find(hint, "label")
    subprocess.run(["xdotool", "key", "Escape"], check=True, timeout=5)
    poll(
        lambda nodes: True if not any(name == hint for _, name, _ in nodes) else None,
        "Escape failed to dismiss the palette after external focus",
        process=app,
    )
    # Theme changes are independently exercised with the palette closed.
    click("Theme: System", "button")
    click("Light theme", "toggle button")
    find("Theme: Light", "button")
    click("Theme: Light", "button")
    click("Dark theme", "toggle button")
    find("Theme: Dark", "button")

    keyboard_command("Float Comparison Trace")
    poll(
        one_floating_window,
        "keyboard float did not create its own visible X11 window",
        process=app,
    )
    keyboard_command("Dock Comparison Trace")
    poll(
        lambda _nodes: True if visible_x11_windows(app.pid) == main_windows else None,
        "keyboard redock did not close the native X11 window",
        process=app,
    )
    find("Comparison Trace docked.", "label")
    find("Comparison Trace", "page tab")
    poll(
        lambda nodes: True if ("button", "Commands (Ctrl+K)") in focused_accessibles(nodes) else None,
        "keyboard redock did not restore root toolbar focus",
        process=app,
    )
    poll(
        lambda nodes: True if selection in [name for role, name, _ in nodes] else None,
        "Inspector selection changed during keyboard float/redock",
        process=app,
    )
    print("Passed Craft panel float/redock, keyboard commands, layout save/restore, and Inspector selection")


def choose_project_folder(directory):
    """Answer Studio's native folder request on the test's private D-Bus."""
    from gi.repository import Gio

    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    name = "org.freedesktop.portal.Desktop"
    path = "/org/freedesktop/portal/desktop"
    interface = Gio.DBusNodeInfo.new_for_xml("""
        <node><interface name="org.freedesktop.portal.FileChooser">
          <method name="OpenFile">
            <arg type="s" direction="in"/><arg type="s" direction="in"/>
            <arg type="a{sv}" direction="in"/><arg type="o" direction="out"/>
          </method>
        </interface></node>
    """)
    requests = []
    pending_responses = {}
    responses = []

    def respond(connection, sender, _path, _interface, _method, parameters, invocation):
        parent, title, options = parameters.unpack()
        requests.append((parent, title, options))
        client = sender[1:].replace(".", "_")
        handle = f"{path}/request/{client}/{options['handle_token']}"
        invocation.return_value(GLib.Variant("(o)", (handle,)))
        # A portal returns its request handle before the user chooses a folder.
        # Do not emit Response in the method callback: rfd 0.17.2 uses a
        # blocking method reply followed by read_write(-1) before popping the
        # signal queue, so an already queued response can stall the fixture.
        # Model a single asynchronous user response, not a second request or
        # an injected path in the application.
        def complete():
            pending_responses.pop(handle)
            results = {"uris": GLib.Variant("as", [directory.as_uri()])}
            sent = connection.emit_signal(
                sender, handle, "org.freedesktop.portal.Request", "Response",
                GLib.Variant("(ua{sv})", (0, results)),
            )
            connection.flush_sync(None)
            responses.append((handle, sent))
            return GLib.SOURCE_REMOVE

        pending_responses[handle] = GLib.timeout_add(500, complete)

    registration = bus.register_object(path, interface.interfaces[0], respond)
    acquired = []
    owner = Gio.bus_own_name_on_connection(
        bus, name, Gio.BusNameOwnerFlags.DO_NOT_QUEUE,
        lambda *_: acquired.append(True), lambda *_: acquired.append(False),
    )

    def dispatch():
        context = GLib.MainContext.default()
        while context.pending():
            context.iteration(False)
        return acquired or None

    try:
        assert poll(lambda _: dispatch(), "test portal did not start") == [True]
        click("Browse folders…")

        def requested(_nodes):
            dispatch()
            return True if requests else None

        # The AT-SPI action can be dropped while the window is still settling
        # after startup; repeat it only if the portal saw no request at all,
        # so a second chooser is never opened.
        try:
            poll(requested, "Browse folders… sent no portal request", timeout=4)
        except AssertionError:
            click("Browse folders…")
            poll(requested, "Browse folders… sent no portal request after a repeated action")

        def selected(nodes):
            dispatch()
            if len(requests) != 1:
                raise AssertionError(f"expected exactly one native portal request: {requests!r}")
            if responses and not responses[0][1]:
                raise AssertionError(f"test portal could not emit Response: {responses!r}")
            if responses and trace_entry_value(nodes, "Project folder") == str(directory):
                return True

        poll(selected, "native chooser did not populate Project folder after portal response")
        assert len(requests) == 1, requests
        assert len(responses) == 1 and responses[0][1], responses
        parent, title, options = requests[0]
        assert parent.startswith("x11:") and title == "Choose project folder", requests
        assert options["directory"] and not options.get("multiple"), requests
    finally:
        for source in pending_responses.values():
            GLib.source_remove(source)
        Gio.bus_unown_name(owner)
        bus.unregister_object(registration)


def key(name):
    subprocess.run(["xdotool", "key", "--clearmodifiers", name], check=True, timeout=5)


def verify_widget_lifecycle_keyboard(title, tab_present):
    """Minimize, restore and the delete confirmation are reachable by keyboard."""
    tab_to_accessible("Save Project", f"Minimize widget {title}", max_tabs=40)
    key("space")
    tab_present(title, False)
    tab_to_accessible("Save Project", title, max_tabs=40)
    key("space")
    tab_present(title, True)
    tab_to_accessible("Save Project", f"More actions for {title}", max_tabs=40)
    key("space")
    tab_to_accessible(f"More actions for {title}", "Delete widget…", max_tabs=8)
    key("space")
    find("Delete widget?", "label")
    # Focus starts on the safe choice, so Enter or Space would also cancel.
    poll(lambda nodes: True if ("button", "Cancel") in focused_accessibles(nodes) else None,
         "the delete confirmation did not focus Cancel")
    key("Escape")
    poll(lambda nodes: True if not any(n == "Delete widget?" for _, n, _ in nodes) else None,
         "Escape did not cancel the delete confirmation")
    tab_present(title, True)
    print("Passed keyboard-only widget minimize, restore and cancelled delete", flush=True)


def page_text(page):
    """The page file and the file of each widget."""
    return "".join(f"# {path.name}\n{path.read_text(encoding='utf-8')}"
                   for path in sorted(page.glob("*.toml")))


def verify_text_size(page):
    """Neighbours without room are shown as tabs, and nothing of that is stored."""
    personal = page.parents[1] / "local" / "pages" / f"{page.name}.toml"
    window = subprocess.check_output(
        ["xdotool", "getwindowfocus"], text=True, timeout=5).strip()
    size = dict(line.split("=") for line in subprocess.check_output(
        ["xdotool", "getwindowgeometry", "--shell", window], text=True, timeout=5).split())
    saved = page_text(page)

    def shown(count):
        # Only the front widget of a group has a title bar with actions.
        poll(lambda nodes: True if sum(
            n.startswith("Minimize widget ") for _, n, _ in nodes) == count else None,
             f"the page does not show {count} widget(s) at once")

    shown(2)
    for _ in range(5):
        key("ctrl+equal")
    subprocess.run(["xdotool", "windowsize", window, "800", "600"], check=True, timeout=5)
    shown(1)
    for title in ("Measurement Configuration", "Trace"):
        # A tab without room in the strip is in the menu beside it. How many
        # fit depends on the fonts of the machine.
        present = poll(
            lambda nodes: {(r, n) for r, n, _ in nodes}
            & {("page tab", title), ("button", "More tabs")} or None,
            f"{title} is neither a tab nor in the menu")
        if ("page tab", title) not in present:
            click("More tabs")
            item = poll(lambda nodes: next(
                (node for r, n, node in nodes if n == title and "menu item" in r), None),
                f"{title} is not in the menu of tabs")
            assert item.do_action(0), f"cannot choose {title}"
        else:
            click(title, "page tab")
        find(f"Minimize widget {title}", "button")
    key("ctrl+s")
    find("Project unchanged", "label")
    key("ctrl+0")
    subprocess.run(["xdotool", "windowsize", window, size["WIDTH"], size["HEIGHT"]],
                   check=True, timeout=5)
    shown(2)
    assert page_text(page) == saved, "the adaptation was written to the project"
    assert not personal.exists(), "the adaptation was taken for a personal change"
    print("Passed larger text and a smaller window without a stored change", flush=True)


def verify_widget_lifecycle(page):
    """Minimize keeps a widget and its settings; only a confirmed Delete removes it."""
    # Where a widget is belongs to the person and is kept without a save.
    personal = page.parents[1] / "local" / "pages" / f"{page.name}.toml"

    def tab_present(name, present):
        poll(lambda nodes: True if any(
            r == "page tab" and n == name for r, n, _ in nodes) == present else None,
             f"{name!r} page tab presence is not {present}")

    title = "Measurement Configuration"
    saved = page_text(page)
    click(f"Minimize widget {title}")
    tab_present(title, False)
    find("Minimized", "label")
    find("Engine | 2 widgets", "label")
    poll(lambda _: True if personal.is_file()
         and "minimized = true" in personal.read_text(encoding="utf-8") else None,
         "minimized widget was not saved in the personal view")
    assert page_text(page) == saved, "a personal change was written to the project"
    assert (personal.parents[1] / ".gitignore").read_text(encoding="utf-8").endswith("*\n")

    # The toolbar entry restores the same instance next to its former neighbour.
    click(title, "button")
    tab_present(title, True)
    poll(lambda nodes: True if not any(n == "Minimized" for _, n, _ in nodes) else None,
         "minimized toolbar stayed visible after restoring the last widget")
    poll(lambda _: True if not personal.exists() else None,
         "the personal view was kept although the page shows the default")

    verify_widget_lifecycle_keyboard(title, tab_present)

    # Delete is explicit: the More menu opens a confirmation first.
    click(title, "page tab")
    click(f"More actions for {title}")
    click("Delete widget…")
    find("Delete widget?", "label")
    find("Engine | 2 widgets", "label")
    click("Cancel")
    tab_present(title, True)
    click(f"More actions for {title}")
    click("Delete widget…")
    click("Delete widget")
    tab_present(title, False)
    find("Engine | 1 widget", "label")
    click("Save Project")
    poll(lambda _: True if "builtin.measurement_configuration"
         not in page_text(page) else None,
         "deleted widget remained in the page file")
    print("Passed widget minimize, save, restore, cancelled and confirmed delete")


def verify_project_start(restart=False):
    """Normal desktop startup must require explicit project and page creation."""
    state = Path(os.environ["XDG_STATE_HOME"])
    directory = state / "new-ecu"
    manifest = directory / "canexus.toml"
    page = directory / "canexus" / "pages" / "engine"

    def absent(name):
        poll(lambda nodes: True if not any(n == name for _, n, _ in nodes) else None,
             f"{name!r} unexpectedly visible")

    def absent_tab(name):
        poll(lambda nodes: True if not any(
            r == "page tab" and n == name for r, n, _ in nodes) else None,
             f"{name!r} page tab unexpectedly visible")

    find("Open project", "button")
    absent("Start")
    absent("Trace")
    if restart:
        enter("Search recent projects", "nonexistent-fixture-name")
        find("No matching projects.", "label")
        absent("Startup fixture")
        enter("Search recent projects", "Startup fixture")
        click("Pin", "button")
        find("Unpin", "button")
        click("Unpin", "button")
        find("Pin", "button")
        click("Startup fixture")
        find("Engine | 2 widgets", "label")
        find("Trace", "page tab")
        click("Measurement Configuration", "page tab")
        find("Drive", "label")
        assert (page / "page.toml").is_file()
        verify_text_size(page)
        verify_widget_lifecycle(page)
        return

    directory.mkdir()
    (directory / "firmware.c").write_text("unchanged", encoding="utf-8")
    click("New project", "toggle button")
    enter("Project name", "Startup fixture")
    choose_project_folder(directory)
    click("Create project")
    find("No project pages yet", "label")
    assert not find("Widgets", "button").get_state_set().contains(
        Atspi.StateType.ENABLED), "widget catalog enabled without an active page"
    absent("Add widget")
    absent("Trace")
    assert manifest.is_file()
    assert sorted(p.name for p in directory.iterdir()) == [
        "canexus", "canexus.toml", "firmware.c"]
    # Standard folders plus "eds", registered by the built-in CANopen plugin.
    assert sorted(p.name for p in (directory / "canexus").iterdir()) == [
        "__init__.pyi", "calibration", "computed", "dbc", "diagnostics", "ecus", "eds",
        "macros", "measurements",
        "metadata", "pages", "scripts", "symbols", "tests",
        "trace-presets", "triggers"]
    assert sorted(p.relative_to(directory).as_posix()
                  for p in (directory / "canexus").rglob("*") if p.is_file()) == [
        "canexus/__init__.pyi", "canexus/scripts/canexus.pyi"]

    click_at_screen_position("+", "button")
    # The file name follows the title.
    enter("Display title", "Engine")
    click("Create page")
    find("Engine | 0 widgets", "label")
    # No widget is inserted implicitly; the empty page only offers first actions.
    absent_tab("Trace")
    find("Engine is empty", "label")
    # The empty-page first action uses the same catalog command as Widgets.
    click_at_screen_position("Trace", "button")
    find("Engine | 1 widget", "label")
    absent("Engine is empty")
    find("Trace", "page tab")
    click_at_screen_position("Widgets", "button")
    click("Measurement Configuration")
    find("Engine | 2 widgets", "label")
    click("Measurement Configuration", "page tab")
    original_manifest = manifest.read_bytes()
    # AT-SPI focus requests are asynchronous. Verify the actual editor focus
    # and entered value before invoking the channel action.
    click_at_screen_position("New logical channel", "entry")
    poll(lambda nodes: True if any(
        role == "entry" and name == "New logical channel"
        and node.get_state_set().contains(Atspi.StateType.FOCUSED)
        for role, name, node in nodes
    ) else None, "logical channel editor did not receive focus")
    subprocess.run(["xdotool", "key", "Ctrl+a", "BackSpace"], check=True, timeout=5)
    subprocess.run(["xdotool", "type", "Drive"], check=True, timeout=5)
    poll(lambda nodes: True if trace_entry_value(nodes, "New logical channel") == "Drive"
         else None, "logical channel editor did not contain the requested name")
    click("Add channel")
    find("Unsaved measurement channels; save or discard before physical capture.", "label")
    assert manifest.read_bytes() == original_manifest, "channel edit was written implicitly"
    click("Trace", "page tab")
    click("Measurement Configuration", "page tab")
    find("Drive", "label")
    # The single Save Project operation publishes both the portable channel
    # draft and the page. A separate layout save must not be required.
    click("Save Project")
    find("Measurement channels saved in canexus.toml", "label")
    assert b"Drive" in manifest.read_bytes()
    poll(lambda _: True if (page / "page.toml").is_file() else None, "page file not saved")
    saved_page = page_text(page)
    assert "builtin.measurement_configuration" in saved_page, saved_page
    assert "Drive" not in saved_page, "measurement draft was copied into the page file"
    click("Start")
    find("Capturing", "label")
    find("Stop measurement and recording, and close replay before editing.", "label")
    assert not find("New logical channel", "entry").get_state_set().contains(
        Atspi.StateType.ENABLED), "measurement configuration remained editable during capture"
    saved_manifest = manifest.read_bytes()
    saved_page_files = page_text(page)
    subprocess.run(["xdotool", "key", "ctrl+s"], check=True, timeout=5)
    find("Project unchanged", "label")
    find("Capturing", "label")
    assert manifest.read_bytes() == saved_manifest
    assert page_text(page) == saved_page_files
    click("Stop")
    find("Stopped", "label")
    poll(lambda nodes: True if any(
        role == "entry" and name == "New logical channel"
        and node.get_state_set().contains(Atspi.StateType.ENABLED)
        for role, name, node in nodes) else None,
        "measurement configuration was not unlocked after stopping")
    assert (directory / "firmware.c").read_text(encoding="utf-8") == "unchanged"
    print("Passed project-first startup, explicit widgets, measurement configuration save, lock and restart fixture")


def verify_setup_workflow(binary):
    """Configuration changes must not interrupt measurement or recording."""
    state = Path(os.environ["XDG_STATE_HOME"])
    output = state / "recordings"
    output.mkdir()
    project_dir = state / "fixture-project"
    project_dir.mkdir()
    project_file = project_dir / "canexus.toml"
    project_file.write_text('schema_version = 1\n[project]\nname = "Setup fixture"\n',
                            encoding="utf-8")

    def absent(name):
        poll(lambda nodes: True if not any(n == name for _, n, _ in nodes) else None,
             f"{name!r} remained in the compact shell")

    for name in ("Project file", "Record to", "Temporary disk history", "Close setup"):
        absent(name)
    # The menu uses the same checked setup command as the toolbar.
    click_at_screen_position("File", "button")
    click("Open recording setup")
    find("Close setup", "button")
    # A successful AT-SPI grab_focus request only queues the focus action.
    # Use real pointer input and verify the actual editor value before
    # closing setup; otherwise a recording can start in the default folder.
    click_at_screen_position("Record to", "entry")
    poll(lambda nodes: True if any(
        role == "entry" and name == "Record to"
        and node.get_state_set().contains(Atspi.StateType.FOCUSED)
        for role, name, node in nodes
    ) else None, "recording directory editor did not receive focus")
    subprocess.run(["xdotool", "key", "Ctrl+a", "BackSpace"], check=True, timeout=5)
    subprocess.run(["xdotool", "type", str(output)], check=True, timeout=5)
    poll(lambda nodes: True if trace_entry_value(nodes, "Record to") == str(output)
         else None, "recording directory editor did not contain the requested path")
    click("Close setup")
    absent("Record to")

    click("Start")
    find("Capturing", "label")
    before = poll(lambda nodes: n if (n := accepted(nodes)) is not None and n >= 8 else None,
                  "capture did not begin")
    click("Record")
    find("Stop recording", "button")
    poll(lambda nodes: True if any(re.match(r"Recording: [1-9]\d* frames", n)
                                   for _, n, _ in nodes) else None,
         "recording did not receive frames", timeout=15)

    # Verify About against the actual installed binary while recording.
    info = json.loads(subprocess.check_output([binary, "--build-info"], text=True, timeout=15))
    version_label = "Version: " + info["version"]
    click_at_screen_position("About", "button")
    find(version_label, "label")
    find("Git commit: " + info["commit"], "label")
    find("Build channel: " + info["channel"], "label")
    find("Copy build information", "button")
    # Capture continues even while the root modal blocks interaction.
    modal_before = poll(accepted, "capture count missing while About is open")
    poll(lambda nodes: n if (n := accepted(nodes)) is not None and n > modal_before else None,
         "About interrupted capture")
    subprocess.run(["xdotool", "key", "Escape"], check=True, timeout=5)
    absent(version_label)
    click_at_screen_position("About", "button")
    find(version_label, "label")
    click("Close About")
    absent(version_label)

    click("Project setup")
    enter("Project file", str(project_file))
    click("Open project")
    click("Close setup")
    poll(lambda nodes: True if any(n.startswith("Project: Setup fixture") for _, n, _ in nodes)
         else None, "project load did not finish with its editor closed", timeout=15)
    absent("Project file")
    click("Disk history setup")
    history = poll(lambda nodes: next((node for _, name, node in nodes
                                       if name == "Temporary disk history"), None),
                   "history settings missing")
    assert not history.get_state_set().contains(Atspi.StateType.ENABLED), \
        "disk history setup must remain locked while capturing"
    click("Device", "toggle button")
    find("Virtual CAN / CAN FD (demo) needs no physical channel setup.", "label")
    click("Close setup")
    absent("Close setup")
    poll(lambda nodes: n if (n := accepted(nodes)) is not None and n > before else None,
         "capture stopped while switching setup tabs")
    find("Stop recording", "button")
    click("Stop recording")
    poll(lambda nodes: True if any(n.startswith("Recording complete:") for _, n, _ in nodes)
         else None, "recording did not finalize", timeout=15)
    find("Capturing", "label")
    final_status = poll(lambda nodes: next(
        (name for _, name, _ in nodes if name.startswith("Recording complete:")), None),
        "recording completion status missing")
    assert any(p.is_file() and p.stat().st_size > 0 for p in output.rglob("*.pcapng")), (
        f"no finalized PCAPNG file under {output}; {final_status}"
    )
    click("Stop")
    find("Stopped", "label")
    assert list(project_dir.iterdir()) == [project_file], "project checkout was modified"
    print("Passed compact shell, setup tabs, background project load and recording continuity")


def verify_missing_monitor_recovery(app, root_window, restart=False):
    """Recover a missing display, then verify the saved placement in a fresh process."""
    state_path = Path(os.environ["XDG_STATE_HOME"])
    layout_path = state_path / "canexus-studio" / "workspace-layout.json"
    baseline = json.loads(layout_path.read_text(encoding="utf-8"))["floating"][0]
    screen_width, screen_height = map(
        int, subprocess.check_output(["xdotool", "getdisplaygeometry"], text=True, timeout=5).split()
    )

    scale = float(os.environ["WINIT_X11_SCALE_FACTOR"])

    def recovered_window(_nodes):
        children = visible_x11_windows(app.pid) - {root_window}
        if len(children) != 1:
            return None
        child = next(iter(children))
        output = subprocess.check_output(
            ["xdotool", "getwindowgeometry", "--shell", child], text=True, timeout=5
        )
        geometry = dict(line.split("=", 1) for line in output.splitlines() if "=" in line)
        x, y, width, height = (int(geometry[key]) for key in ("X", "Y", "WIDTH", "HEIGHT"))
        if x >= 0 and y >= 0 and width > 0 and height > 0 and (
            x + width <= screen_width and y + height <= screen_height
            and abs(width - 480 * scale) <= 2
            and abs(height - 360 * scale) <= 2
        ):
            return child
        return None

    child = poll(
        recovered_window,
        "saved native Inspector was not recovered onto the connected X11 screen",
        process=app,
        timeout=15,
    )
    # Verify the separate OS window directly. The root accessibility tree
    # covers capture/redock; inspect the panel when it returns to root.
    title = subprocess.check_output(
        ["xdotool", "getwindowname", child], text=True, timeout=5
    ).strip()
    assert title == "Inspector", f"unexpected recovered window title: {title!r}"
    subprocess.run(["xdotool", "windowfocus", root_window], check=True, timeout=5)
    find("Trace", "page tab")
    click("Start")
    find("Capturing", "label")
    before = poll(lambda nodes: n if (n := accepted(nodes)) is not None and n >= 8 else None,
                  "capture did not advance with the recovered native Inspector")
    click("Save layout")
    find("Layout saved", "label")
    saved = json.loads(layout_path.read_text(encoding="utf-8"))
    floating = saved["floating"][0]
    assert floating["id"] == 72831, "recovery changed the floating window identity"
    assert floating["root"]["panels"] == ["inspector"], "recovery changed panel ownership"
    logical_width = screen_width / scale
    logical_height = screen_height / scale
    assert floating["monitor"]["rect"] == [0, 0, logical_width, logical_height], floating
    assert floating["monitor"]["scale"] == scale, floating
    assert floating["monitor"]["name"] != "removed-display", floating
    x, y, width, height = floating["native"]
    assert x >= 0 and y >= 0 and x + width <= logical_width and y + height <= logical_height, floating
    assert abs(width - 480) <= 2 / scale and abs(height - 360) <= 2 / scale, floating
    if restart:
        assert baseline["monitor"]["name"] != "removed-display", baseline
        assert floating["root"] == baseline["root"], "restart changed the floating tree"
        assert all(abs(a - b) <= 2 / scale for a, b in zip(
            floating["native"], baseline["native"], strict=True
        )), (baseline["native"], floating["native"])
    else:
        # Preserve the explicit save before redock in a separate state directory.
        restart_layout = state_path / "restart" / "canexus-studio" / layout_path.name
        restart_layout.parent.mkdir(parents=True)
        shutil.copyfile(layout_path, restart_layout)
    evidence_dir = os.environ.get("CANEXUS_DOCKING_EVIDENCE_DIR")
    if evidence_dir:
        from screenshot_evidence import capture_recovery

        capture_recovery(app.args[0], child, Path(evidence_dir), scale,
                         [screen_width, screen_height], floating, restart)
    click("Dock floating panels", "button")
    poll(lambda _nodes: True if child not in visible_x11_windows(app.pid) else None,
         "recovered native window did not redock", process=app)
    poll(lambda nodes: True if (n := accepted(nodes)) is not None and n > before else None,
         "redocking the recovered window stopped the independent capture")
    # Stop only after proving the independent capture advanced across redock.
    # Virtualized live rows may scroll away between lookup and activation.
    click("Stop")
    find("Stopped", "label")
    click("Trace", "page tab")
    # The saved layout uses the default columns without Sequence, so the first
    # visible column selects a row and is named "Frame <sequence>: <text>".
    row = poll(
        lambda nodes: next(
            (match for role, name, _ in nodes
             if role == "toggle button" and (match := re.match(r"Frame (\d+): ", name))),
            None,
        ),
        "Trace rows unavailable after recovery and redock",
    )
    sequence = row[1]
    click(row.string, "toggle button")
    click("Inspector", "page tab")
    find("Following Trace", "label")
    poll(
        lambda nodes: True if any(
            role == "label" and re.match(rf"Sequence {sequence} · ", name)
            for role, name, _ in nodes
        ) else None,
        "redocked Inspector did not show the selected Trace sequence",
    )
    phase = "restart" if restart else "missing-monitor restore"
    print(f"Passed native X11 {phase} at {scale:g}x DPI, "
          "monitor metadata, redock and capture continuity")


def trace_drag(source, target):
    sx, sy, sw, sh = source[:4]
    tx, ty, tw, th = target[:4]
    subprocess.run(["xdotool", "mousemove", "--sync", str(sx + sw // 2), str(sy + sh // 2),
                    "mousedown", "1", "sleep", ".35", "mousemove", "--sync",
                    str(tx + tw // 2), str(ty + th // 2), "sleep", ".25", "mouseup", "1"],
                   check=True, timeout=10)
    time.sleep(.5)


def reveal_trace_width_editors():
    """Scroll each side editor so its column width editors are on screen.

    They are at the end of the editor, below its visible area when two Trace
    panes share the window, and off-screen spin buttons report coordinates
    that fall into the other pane.
    """
    for toggle in ("Columns", "Comparison Columns"):
        # The pane's Columns toolbar toggle is always visible; the side editor
        # starts just below it at the left edge of the pane.
        rect = find(toggle, "toggle button").get_extents(Atspi.CoordType.SCREEN)
        subprocess.run(["xdotool", "mousemove", "--sync", "60", str(rect.y + rect.height + 120),
                        "click", "--repeat", "12", "--delay", "40", "5"],
                       check=True, timeout=10)
        time.sleep(.3)


def verify_trace_columns(app):
    find("Trace", "page tab")
    find("Comparison Trace", "page tab")
    click("Columns", "toggle button")
    click("Comparison Columns", "toggle button")
    click("Column widths", "toggle button")
    click("Comparison Column widths", "toggle button")

    default = ["Sequence", "Time (s)", "Channel", "CAN ID", "Format", "Data"]
    wait_for_trace_orders(default, default, "initial Trace headers should match defaults")

    reveal_trace_width_editors()

    def set_width(panel, index, value):
        spins = trace_spins(panel)
        assert len(spins) == 6, (panel, [(x, v) for x, v, _ in spins])
        x, current, node = spins[index]
        rect = node.get_extents(Atspi.CoordType.SCREEN)
        delta = round(value - current)
        subprocess.run(["xdotool", "mousemove", "--sync", str(rect.x + 24), str(rect.y + 10),
                        "mousedown", "1", "sleep", ".25", "mousemove", "--sync",
                        str(rect.x + 24 + delta), str(rect.y + 10), "sleep", ".35", "mouseup", "1"],
                       check=True, timeout=10)
        time.sleep(.3)
        return trace_spins(panel)[index][1]

    assert set_width("primary", 0, 160) == 160
    assert set_width("comparison", 5, 180) == 180
    assert set_width("comparison", 0, 130) == 130

    primary = trace_headers([(normalized_role(n), n.get_name() or "", n)
                             for n in walk(Atspi.get_desktop(0))], "primary")
    time_header = next(row for row in primary if row[4] == "Time (s)")
    channel_header = next(row for row in primary if row[4] == "Channel")
    trace_drag(time_header, channel_header)
    expected_primary = ["Sequence", "Channel", "Time (s)", "CAN ID", "Format", "Data"]
    expected_comparison = default
    wait_for_trace_orders(expected_primary, expected_comparison,
                          "Trace orders after primary column reorder")

    comparison = trace_headers([(normalized_role(n), n.get_name() or "", n)
                                for n in walk(Atspi.get_desktop(0))], "comparison")
    trace_drag(next(row for row in comparison if row[4] == "CAN ID"),
               next(row for row in comparison if row[4] == "Time (s)"))
    expected_comparison = ["Sequence", "CAN ID", "Channel", "Time (s)", "Format", "Data"]
    wait_for_trace_orders(expected_primary, expected_comparison,
                          "Trace orders after comparison column reorder")

    click("Start")
    find("Capturing", "label")
    def frame_position(nodes):
        for role, name, node in nodes:
            if role == "toggle button" and name.isdigit():
                try:
                    rect = node.get_extents(Atspi.CoordType.SCREEN)
                except GLib.Error:
                    continue
                return rect.x + rect.width // 2, rect.y + rect.height // 2

    x, y = poll(frame_position, "no selectable frame appeared after capture", process=app)
    # AT-SPI exposes the selectable row, but its action proxy can become stale as egui
    # refreshes the accessibility tree. Click its freshly queried screen bounds instead.
    subprocess.run(["xdotool", "mousemove", "--sync", str(x), str(y), "click", "1"],
                   check=True, timeout=5)
    poll(lambda nodes: True if any(role == "label" and name.startswith("Sequence ")
                                  for role, name, _ in nodes) else None,
         "selection did not update Inspector after column reorder", process=app)

    click("Reset columns", "button")
    # Sequence is off by default; the fixture workspace starts with it shown.
    wait_for_trace_orders(default[1:], expected_comparison,
                          "Trace orders after resetting primary columns")
    click("Sequence", "check box")
    wait_for_trace_orders(default, expected_comparison,
                          "Trace orders after showing Sequence again")
    reveal_trace_width_editors()
    assert trace_spins("primary")[0][1] == 112
    assert trace_spins("comparison")[0][1] == 130
    assert trace_spins("comparison")[5][1] == 180
    click("Save layout")
    find("Layout saved", "label")
    print("Passed Trace width/reorder isolation, post-reorder row selection, per-pane reset and save")


def verify_trace_columns_restart():
    click("Columns", "toggle button")
    click("Comparison Columns", "toggle button")
    click("Column widths", "toggle button")
    click("Comparison Column widths", "toggle button")
    default = ["Sequence", "Time (s)", "Channel", "CAN ID", "Format", "Data"]
    expected_comparison = ["Sequence", "CAN ID", "Channel", "Time (s)", "Format", "Data"]
    wait_for_trace_orders(default, expected_comparison,
                          "saved Trace orders after process restart")
    reveal_trace_width_editors()
    assert trace_spins("primary")[0][1] == 112
    assert trace_spins("comparison")[0][1] == 130
    assert trace_spins("comparison")[5][1] == 180
    print("Passed Trace column widths and order across process restart")


def verify_canopen_virtual_network():
    """Exercise authorization, independent nodes, real virtual SDO, and fault UI."""
    find("CANopen", "page tab")
    click("Back to network")
    click("Network")
    click("Simulation")
    find("Node 1", "toggle button")
    find("Node 2", "toggle button")
    click("Node 1", "toggle button")
    enter("Virtual object filter", "2000:00")

    def enabled(name):
        return find(name, "button").get_state_set().contains(Atspi.StateType.SENSITIVE)

    # The NMT buttons have a leading icon gutter, distinguishing their
    # accessible names from the main measurement Start/Stop buttons.
    nmt_buttons = ("    Start", "    Stop", "    Pre-op", "    Reset node", "    Reset comm.")
    assert all(not enabled(name) for name in nmt_buttons), "NMT enabled without measurement"
    assert not enabled("Read SDO"), "disarmed SDO read was enabled"
    find("Measurement stopped — start a measurement to send NMT", "label")
    click("Start")
    # Starting a measurement clears the previous NMT selection.
    find("Select a channel or node below", "label")
    assert all(not enabled(name) for name in nmt_buttons), "NMT enabled without destination"
    click("Node 1", "toggle button")
    find("CAN 1 / Node 1", "label")
    poll(lambda nodes: True if any(
        name == "Read SDO" and node.get_state_set().contains(Atspi.StateType.SENSITIVE)
        for role, name, node in nodes if role == "button"
    ) else None, "SDO did not become enabled")
    click("    Start")
    find("Operational", "label")
    click("Send EMCY")
    poll(lambda nodes: True if any(
        name.startswith("0x2310") for role, name, _ in nodes if role == "label"
    ) else None, "virtual EMCY was not reported")
    enter("New value", "42")
    click("Write and verify")
    find("Node 1 2000:00: before 1, requested 42, verified 42", "label")
    click("Read SDO")
    find("SDO upload verified: 42", "label")
    click("Node 2", "toggle button")
    click("Read SDO")
    find("SDO upload verified: 2", "label")

    click("Read 2999:00")
    poll(lambda nodes: True if any(
        name.startswith("Not verified: device aborted with 0x06020000")
        for role, name, _ in nodes if role == "label"
    ) else None, "server abort not shown")
    click("Lost ACK", "toggle button")
    enter("New value", "55")
    click("Write and verify")
    find("Not verified: no response from the node", "label")
    click("Read SDO")
    find("SDO upload verified: 55", "label")

    click("Disconnect", "toggle button")
    enter("New value", "56")
    click("Write and verify")
    find("Not verified: node disconnected during the transfer", "label")
    find("Disconnected", "label")
    poll(lambda nodes: True if any(
        name == "Read SDO" and not node.get_state_set().contains(Atspi.StateType.SENSITIVE)
        for role, name, node in nodes if role == "button"
    ) else None, "SDO stayed enabled for a disconnected node")
    for _ in range(3):
        click("Advance 100 ms")
        time.sleep(0.1)
    poll(lambda nodes: True if any(
        name.startswith("Timeout (") for role, name, _ in nodes if role == "label"
    ) else None, "disconnected node heartbeat did not time out")
    poll(lambda nodes: True if any(
        "Write 56 not verified (simulated disconnect)" in name
        for role, name, _ in nodes
    ) else None, "failed disconnect write missing from audit")
    click("Node 1", "toggle button")
    click("Read SDO")
    find("SDO upload verified: 42", "label")
    click("Stop")
    poll(lambda nodes: True if any(
        name == "Read SDO" and not node.get_state_set().contains(Atspi.StateType.SENSITIVE)
        for role, name, node in nodes if role == "button"
    ) else None, "capture stop did not revoke virtual SDO")
    find("Measurement stopped — start a measurement to send NMT", "label")
    assert all(not enabled(name) for name in nmt_buttons), "NMT enabled after measurement stop"
    print("Passed CANopen native virtual capture, click-approved NMT, EMCY, verified SDO, abort, timeout, disconnect, independent node values and stop revocation", flush=True)


def verify_canopen_descriptions():
    """Drive the installed CANopen workbench and inspect the real UI output."""
    find("CANopen", "page tab")
    click("Network")
    click("EDS / DCF setup")
    path = Path(os.environ["XDG_STATE_HOME"]) / "device.eds"
    original = path.read_bytes()
    enter("EDS/DCF file", str(path))
    enter("Node ID", "3")
    click("Import description")
    poll(lambda nodes: True if any(
        name.startswith("Loaded: ") and "node 3" in name and "0 errors" in name
        for role, name, _ in nodes if role == "label"
    ) else None, "EDS import did not produce the expected node and diagnostics")
    enter("Filter object address/name", "position")
    find("2 matching objects", "label")
    click("PDO mapping", "toggle button")
    click("Load configured mapping")
    find("Original mapping: 32 bits, 4 bytes", "label")
    enter("Test payload (hex)", "2A000000")
    click("Decode test payload")
    find("Decoded 1 values (synthetic payload)", "label")
    find("1  2000:00 = 42", "label")
    enter("Test payload (hex)", "00")
    click("Decode test payload")
    poll(lambda nodes: True if any(
        "PDO decode: Length" in name for role, name, _ in nodes if role == "label"
    ) else None, "short PDO payload was not rejected")
    poll(lambda nodes: True if not any(
        name == "1  2000:00 = 42" for _, name, _ in nodes
    ) else None, "previous decoded sample survived failed decode")
    assert path.read_bytes() == original, "read-only workbench changed the EDS"
    print("Passed CANopen native EDS import, filtering, PDO decode, bad-length rejection and read-only input", flush=True)
    verify_canopen_virtual_network()
    click("Back to network")
    find("Measurement stopped · start one to observe the network", "label")
    find("No nodes yet", "label")
    print("Passed CANopen live view does not expose virtual fixture nodes as hardware", flush=True)
    click("History", "toggle button")
    find("No matching events.", "label")
    click("EMCY", "toggle button")
    find("No capture history available.", "label")
    click("Errors / aborts only", "check box")
    poll(lambda nodes: True if any(
        name == "Errors / aborts only" and node.get_state_set().contains(Atspi.StateType.CHECKED)
        for role, name, node in nodes if role == "check box"
    ) else None, "EMCY history error filter did not activate")
    click("SDO", "toggle button")
    find("No capture history available.", "label")
    assert not find("Errors / aborts only", "check box").get_state_set().contains(Atspi.StateType.CHECKED), "EMCY filter leaked into SDO history"
    click("EMCY", "toggle button")
    assert find("Errors / aborts only", "check box").get_state_set().contains(Atspi.StateType.CHECKED), "EMCY history lost filter"
    click("Reset history filters")
    poll(lambda nodes: True if any(
        name == "Errors / aborts only" and not node.get_state_set().contains(Atspi.StateType.CHECKED)
        for role, name, node in nodes if role == "check box"
    ) else None, "history filter reset failed")
    click("Overview", "toggle button")
    find("No nodes yet", "label")
    print("Passed CANopen native diagnostic tabs, independent filters and empty-capture state", flush=True)


def create_database_fixture(state, theme, comfortable):
    """Create real portable files; no preview-only application renderer."""
    project = state / "database-fixture"
    page = project / "canexus" / "pages" / "database"
    page.mkdir(parents=True)
    state_dir = state / "canexus-studio"
    state_dir.mkdir()
    manifest = project / "canexus.toml"
    manifest.write_text("""schema_version = 1
[project]
name = "Database qualification"
[resources]
dbc = ["Powertrain.dbc", "Diagnostics.dbc", "Body.dbc", "Spare.dbc", "Missing.dbc"]
[channels.CAN1]
type = "can"
bitrate = 500000
dbc = ["Powertrain.dbc", "Diagnostics.dbc"]
[channels.CAN2]
type = "canfd"
bitrate = 500000
data_bitrate = 2000000
dbc = ["Body.dbc", "Diagnostics.dbc"]
[channels.CAN3]
type = "can"
bitrate = 500000
dbc = ["Powertrain.dbc", "Missing.dbc"]
[channels.CAN4]
type = "can"
bitrate = 500000
""", encoding="utf-8")
    for database in ("Powertrain", "Diagnostics", "Body", "Spare"):
        (project / f"{database}.dbc").write_text(
            f'VERSION ""\nBO_ 291 {database}: 8 ECU\n'
            ' SG_ Speed : 0|16@1+ (0.1,0) [0|100] "km/h" ECU\n',
            encoding="utf-8",
        )
    (page / "page.toml").write_text('schema_version = 1\nname = "Databases"\n', encoding="utf-8")
    (page / "database.toml").write_text("""schema_version = 1
id = "database-widget"
type = "builtin.database"
title = "Database"
configuration_version = 1
configuration = ""
""", encoding="utf-8")
    (state_dir / "recent-projects.json").write_text(json.dumps({
        "schema_version": 1,
        "projects": [{"name": "Database qualification", "path": str(manifest), "pinned": False}],
    }), encoding="utf-8")
    (state_dir / "shell-preferences.json").write_text(json.dumps({
        "version": 1,
        "groups": [{"group": group, "visible": True}
                   for group in ("project", "measurement", "recording")],
        "comfortable": comfortable,
        "theme": theme,
    }), encoding="utf-8")
    return manifest


def database_action(name):
    """Click a visible, enabled native accessible by its semantic name."""
    node = poll(lambda nodes: next((
        node for role, label, node in nodes
        if label == name and role in ("button", "toggle button", "check box", "page tab")
        and node.get_state_set().contains(Atspi.StateType.ENABLED)
    ), None), f"database action {name!r} missing")
    rect = node.get_extents(Atspi.CoordType.SCREEN)
    assert rect.width > 0 and rect.height > 0, name
    subprocess.run(["xdotool", "mousemove", str(rect.x + rect.width // 2),
                    str(rect.y + rect.height // 2), "click", "1"], check=True, timeout=5)


def database_assert_vertical(names):
    """Reject overlapping or horizontally laid-out navigation/table rows."""
    def geometry(nodes):
        rects = []
        for name in names:
            node = next((node for role, label, node in nodes
                         if label == name and role in ("button", "toggle button", "check box")), None)
            if node is None:
                return None
            rect = node.get_extents(Atspi.CoordType.SCREEN)
            if rect.width <= 0 or rect.height <= 0:
                return None
            rects.append(rect)
        return rects if all(a.y + a.height <= b.y and abs(a.x - b.x) <= 8
                            for a, b in zip(rects, rects[1:])) else None

    poll(geometry, f"database rows must be separate, aligned and visible: {names}")


def capture_database_evidence(binary, window, scenario):
    """Capture the real installed app, bind the PNG to exact build and fixture."""
    import hashlib

    destination = Path(os.environ["CANEXUS_DATABASE_EVIDENCE_DIR"])
    destination.mkdir(parents=True, exist_ok=True)
    variant = os.environ["CANEXUS_DATABASE_VARIANT"]
    png = destination / f"{variant}-{scenario}.png"
    time.sleep(0.25)
    subprocess.run(["import", "-window", window, str(png)], check=True, timeout=10)
    dimensions = subprocess.check_output(
        ["identify", "-format", "%w %h %k", str(png)], text=True, timeout=5,
    ).split()
    width, height, colors = map(int, dimensions)
    assert width >= 740 and height >= 420 and colors >= 32, dimensions
    identity = json.loads(subprocess.check_output([binary, "--build-info"], text=True, timeout=5))
    checkout = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True, timeout=5).strip()
    assert identity["commit"] == checkout, (identity, checkout)
    record = {
        "schema_version": 1, "commit": checkout, "build": identity,
        "backend": "X11/Xvfb", "platform": "linux",
        "scale": float(os.environ["WINIT_X11_SCALE_FACTOR"]),
        "theme": os.environ["CANEXUS_DATABASE_THEME"],
        "density": os.environ["CANEXUS_DATABASE_DENSITY"],
        "fixture": "database-fixture", "scenario": scenario,
        "physical_size": [width, height],
        "logical_size": [width / float(os.environ["WINIT_X11_SCALE_FACTOR"]),
                         height / float(os.environ["WINIT_X11_SCALE_FACTOR"])],
        "png_sha256": hashlib.sha256(png.read_bytes()).hexdigest(),
    }
    png.with_suffix(".json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")


def verify_database_workbench(binary, window):
    state = Path(os.environ["XDG_STATE_HOME"])
    manifest = state / "database-fixture" / "canexus.toml"
    original = manifest.read_bytes()
    theme = os.environ["CANEXUS_DATABASE_THEME"].title()
    density = os.environ["CANEXUS_DATABASE_DENSITY"].title()
    find(f"{theme} · {density}", "label")
    database_action("Database qualification")
    find("Database", "page tab")
    find("Configuration saved", "label")
    # The unassigned Spare file must be imported for inspection, not decoding.
    poll(lambda nodes: True if any(n == "5 databases · 6 assignments" for _, n, _ in nodes)
         and any(n == "Available" for _, n, _ in nodes)
         and any(n == "missing" for _, n, _ in nodes) else None,
         "database library did not settle with an unassigned and a missing resource", timeout=15)
    capture_database_evidence(binary, window, "library")
    if os.environ["CANEXUS_DATABASE_VARIANT"] == "dark-compact-narrow":
        assert manifest.read_bytes() == original
        return
    database_assert_vertical(["CAN1", "CAN2", "CAN3", "CAN4"])
    database_assert_vertical(["Globally activate Powertrain.dbc",
                              "Globally activate Diagnostics.dbc",
                              "Globally activate Body.dbc",
                              "Globally activate Spare.dbc",
                              "Globally activate Missing.dbc"])
    database_action("CAN1")
    find("1 shadowed", "label")
    database_assert_vertical(["Activate Powertrain.dbc on CAN1",
                              "Activate Diagnostics.dbc on CAN1"])
    capture_database_evidence(binary, window, "channel")
    database_action("Powertrain")
    find("Speed", "label")
    capture_database_evidence(binary, window, "signal-details")
    database_action("Activate Powertrain.dbc on CAN1")
    find("Disabled", "label")
    poll(lambda nodes: True if not any(n == "1 shadowed" for _, n, _ in nodes) else None,
         "disabling higher priority database did not update conflict plan")
    capture_database_evidence(binary, window, "disabled")
    database_action("CAN3")
    find("missing", "label")
    database_action("Missing.dbc")
    find("Unavailable", "label")
    capture_database_evidence(binary, window, "missing")
    assert manifest.read_bytes() == original, "runtime activation wrote portable project file"
    database_action("Database library")
    database_action("Globally activate Diagnostics.dbc")
    find("Globally disabled", "label")
    assert manifest.read_bytes() == original, "global activation wrote portable project file"
    database_action("CAN4")
    find("No database assigned", "label")
    capture_database_evidence(binary, window, "empty-channel")
    print("Passed native Database navigation, conflict analysis and temporary activation")


def run_on_display(binary, phase):
    global Atspi, GLib, current_app
    import gi

    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi, GLib

    for method, args in (
        ("org.a11y.Bus.GetAddress", ()),
        ("org.freedesktop.DBus.Properties.Set", ("org.a11y.Status", "IsEnabled", "<true>")),
        ("org.freedesktop.DBus.Properties.Set", ("org.a11y.Status", "ScreenReaderEnabled", "<true>")),
    ):
        subprocess.run(
            ["gdbus", "call", "--session", "--dest", "org.a11y.Bus",
             "--object-path", "/org/a11y/bus", "--method", method, *args],
            check=True, timeout=10, stdout=subprocess.DEVNULL,
        )
    Atspi.init()
    with TemporaryFile(mode="w+b") as output:
        command = [binary] if phase in ("project-start", "project-start-restart", "database") else [binary, "--demo-workspace"]
        app = subprocess.Popen(command, stdout=output, stderr=subprocess.STDOUT)
        current_app = app
        try:
            windows = subprocess.check_output(
                ["xdotool", "search", "--sync", "--onlyvisible", "--all",
                 "--pid", str(app.pid), "--name", "^CANexus Studio$"],
                timeout=15, text=True,
            ).splitlines()
            if len(windows) != 1:
                raise AssertionError(f"expected one application window, got {windows}")
            subprocess.run(["xdotool", "windowfocus", windows[0]], check=True, timeout=5)
            if phase == "database":
                scale = float(os.environ["WINIT_X11_SCALE_FACTOR"])
                width = int(os.environ.get("CANEXUS_DATABASE_WIDTH", "1260"))
                height = int(os.environ.get("CANEXUS_DATABASE_HEIGHT", "760"))
                subprocess.run(["xdotool", "windowsize", windows[0], str(round(width * scale)),
                                str(round(height * scale))], check=True, timeout=5)
                verify_database_workbench(binary, windows[0])
            elif phase in ("project-start", "project-start-restart"):
                verify_project_start(restart=phase == "project-start-restart")
            elif phase == "trace-columns":
                verify_trace_columns(app)
            elif phase == "trace-preferences":
                verify_trace_preferences(app)
            elif phase == "floating-panels":
                verify_floating_panels(app)
            elif phase == "setup-workflow":
                verify_setup_workflow(binary)
            elif phase in ("monitor-recovery", "monitor-recovery-restart"):
                verify_missing_monitor_recovery(app, windows[0],
                                                restart=phase == "monitor-recovery-restart")
            elif phase == "trace-live":
                verify_trace_live()
            elif phase == "trace-loss":
                verify_trace_loss()
            else:
                {"workflow": verify_workflow, "restart": verify_restart,
                 "trace-filters": verify_trace_filters, "corruption": verify_corruption,
                 "trace-columns-restart": verify_trace_columns_restart,
                 "trace-preferences-restart": verify_trace_preferences_restart,
                 "canopen-descriptions": verify_canopen_descriptions}[phase]()
        except Exception:
            output.seek(0)
            print(output.read().decode(errors="replace"), file=sys.stderr)
            raise
        finally:
            if app.poll() is None:
                app.terminate()
                try:
                    app.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    app.kill()
                    app.wait(timeout=3)


def run_isolated(binary, phase, state_path, extra_env=None, scale=1.0):
    environment = dict(os.environ)
    for name in ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "AT_SPI_BUS_ADDRESS"):
        environment.pop(name, None)
    environment.update(
        XDG_STATE_HOME=str(state_path),
        XDG_SESSION_TYPE="x11",
        LIBGL_ALWAYS_SOFTWARE="1",
        WINIT_X11_SCALE_FACTOR=str(scale),
    )
    environment.update(extra_env or {})
    screen = f"{round(1440 * scale)}x{round(900 * scale)}x24"
    # trace-live and trace-loss wait for capture growth several times.
    # Trace filters also drive all four docks and both editor tabs over AT-SPI.
    phase_timeout = 150 if phase in ("trace-live", "trace-loss", "trace-filters") else 60
    command = [sys.executable, str(Path(__file__).resolve()), str(binary), "--phase", phase]
    xvfb_run = shutil.which("xvfb-run")
    if xvfb_run:
        isolated = [xvfb_run, "-a", "-s", f"-screen 0 {screen}", "dbus-run-session", "--", *command]
    else:
        sysroot = Path("/workspace/work/toolchain/apt/sysroot")
        tool_dir = Path("/workspace/work/dual-trace-native/x11-tools/usr")
        environment.update(
            PATH=f"{tool_dir / 'bin'}:{environment.get('PATH', '')}",
            LD_LIBRARY_PATH=f"{tool_dir / 'lib/x86_64-linux-gnu'}:{environment.get('LD_LIBRARY_PATH', '')}",
            PYTHONPATH=str(sysroot / "usr/lib/python3/dist-packages"),
            GI_TYPELIB_PATH=str(sysroot / "usr/lib/x86_64-linux-gnu/girepository-1.0"),
            GSETTINGS_BACKEND="memory",
        )
        isolated = [str(sysroot / "usr/bin/Xvfb"), "-displayfd", "1", "-screen", "0",
                    screen, "-nolisten", "tcp"]
        xvfb = subprocess.Popen(isolated, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                text=True, env=environment)
        try:
            display_number = read_display_number(xvfb, timeout=5)
            environment["DISPLAY"] = f":{display_number}"
            subprocess.run(["dbus-run-session", "--", *command], check=True,
                           timeout=phase_timeout, env=environment)
        finally:
            stop_process(xvfb)
        return
    subprocess.run(isolated, check=True, timeout=phase_timeout, env=environment)


def read_display_number(process, timeout):
    """Read Xvfb's displayfd line without blocking on a partial pipe line."""
    descriptor = process.stdout.fileno()
    poller = select.poll()
    poller.register(descriptor, select.POLLIN | select.POLLHUP | select.POLLERR)
    deadline = time.monotonic() + timeout
    result = bytearray()
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise AssertionError(
                f"private Xvfb did not allocate a display within {timeout:g} seconds"
            )
        events = poller.poll(max(1, int(remaining * 1000)))
        if not events:
            raise AssertionError(
                f"private Xvfb did not allocate a display within {timeout:g} seconds"
            )
        try:
            byte = os.read(descriptor, 1)
        except InterruptedError:
            continue
        if not byte:
            raise AssertionError("private Xvfb exited before allocating a display")
        if byte == b"\n":
            display_number = result.decode("ascii", errors="strict").strip()
            if not display_number.isdecimal():
                raise AssertionError(f"private Xvfb returned invalid display number {display_number!r}")
            return display_number
        result.extend(byte)
        if len(result) > 10:
            raise AssertionError("private Xvfb returned an oversized display number")


def stop_process(process):
    """Terminate a child with bounded waits and a kill fallback."""
    if process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=3)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=3)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--phase", choices=("workflow", "restart", "corruption",
                                             "trace-columns", "trace-columns-restart", "trace-filters",
                                             "trace-preferences", "trace-preferences-restart",
                                             "floating-panels", "monitor-recovery", "monitor-recovery-restart",
                                             "setup-workflow", "trace-live", "trace-loss", "canopen-descriptions",
                                             "project-start", "project-start-restart", "database"),
                        help=argparse.SUPPRESS)
    parser.add_argument("--trace-columns", action="store_true",
                        help="run opt-in Trace width, reorder, isolation, reset, and persistence UI E2E")
    parser.add_argument("--trace-filters", action="store_true",
                        help="run native Trace filter expressions and cell actions")
    parser.add_argument("--trace-preferences", action="store_true",
                        help="run Trace filter, sort, and mode preference save/restore UI E2E")
    parser.add_argument("--trace-live", action="store_true",
                        help="run per-view freeze, scroll-away pause, unseen count and eviction acceptance")
    parser.add_argument("--floating-panels", action="store_true",
                        help="run Craft native X11 panel float/redock acceptance")
    parser.add_argument("--project-start", action="store_true",
                        help="exercise production startup, project creation, and recent reopening")
    parser.add_argument("--setup-workflow", action="store_true",
                        help="exercise compact shell setup during capture and recording")
    parser.add_argument("--monitor-recovery", action="store_true",
                        help="restore an offscreen native layout on a connected X11 display")
    parser.add_argument("--monitor-scale", type=float, choices=(1.0, 1.5), default=1.0,
                        help="uniform X11 scale for --monitor-recovery (default 1.0)")
    parser.add_argument("--canopen-descriptions", action="store_true",
                        help="run native CANopen EDS/PDO workbench acceptance")
    parser.add_argument("--database-evidence", type=Path,
                        help="exercise production Database and capture native screenshot evidence")
    args = parser.parse_args()
    if args.monitor_scale != 1.0 and not args.monitor_recovery:
        parser.error("--monitor-scale requires --monitor-recovery")
    binary = args.binary.resolve(strict=True)
    if args.phase:
        run_on_display(binary, args.phase)
        return

    if args.database_evidence:
        evidence = args.database_evidence.resolve()
        for variant, theme, comfortable, scale, width, height in (
            ("dark-compact", "dark", False, 1.0, 1260, 760),
            ("light-comfortable", "light", True, 1.0, 1260, 760),
            ("dark-compact-narrow", "dark", False, 1.0, 780, 640),
            ("light-compact-hidpi", "light", False, 1.5, 1260, 760),
        ):
            with TemporaryDirectory(prefix="canexus-x11-database-") as directory:
                state = Path(directory)
                create_database_fixture(state, theme, comfortable)
                run_isolated(binary, "database", state, {
                    "CANEXUS_DATABASE_EVIDENCE_DIR": str(evidence),
                    "CANEXUS_DATABASE_VARIANT": variant,
                    "CANEXUS_DATABASE_THEME": theme,
                    "CANEXUS_DATABASE_DENSITY": "comfortable" if comfortable else "compact",
                    "CANEXUS_DATABASE_WIDTH": str(width),
                    "CANEXUS_DATABASE_HEIGHT": str(height),
                }, scale=scale)
        return

    if args.canopen_descriptions:
        with TemporaryDirectory(prefix="canexus-x11-canopen-") as directory:
            state_path = Path(directory)
            layout = state_path / "canexus-studio" / "workspace-layout.json"
            layout.parent.mkdir(parents=True)
            layout.write_text(json.dumps({
                "version": 1,
                "root": {"kind": "tabs", "panels": ["canopen"], "active": "canopen"},
            }), encoding="utf-8")
            (state_path / "device.eds").write_text(
                "[FileInfo]\nFileName=native-test.eds\n[DeviceInfo]\nGranularity=8\n[2000]\nParameterName=Position\nDataType=7\nAccessType=rw\nPDOMapping=1\nDefaultValue=$NODEID\nLowLimit=0\nHighLimit=1000\n[2001]\nParameterName=Node identity\nDataType=7\nAccessType=ro\nDefaultValue=$NODEID\n[1800]\nParameterName=TPDO communication\nObjectType=9\nSubNumber=2\n[1800sub0]\nParameterName=Highest subindex\nDataType=5\nAccessType=ro\nDefaultValue=1\n[1800sub1]\nParameterName=COB-ID\nDataType=7\nAccessType=rw\nDefaultValue=$NODEID+0x180\n[1A00]\nParameterName=TPDO mapping\nObjectType=9\nSubNumber=2\n[1A00sub0]\nParameterName=Count\nDataType=5\nAccessType=rw\nDefaultValue=1\n[1A00sub1]\nParameterName=Position mapping\nDataType=7\nAccessType=rw\nDefaultValue=0x20000020\n", encoding="utf-8")
            run_isolated(binary, "canopen-descriptions", state_path)
        return

    if args.trace_filters:
        with TemporaryDirectory(prefix="canexus-x11-trace-filters-") as directory:
            run_isolated(binary, "trace-filters", Path(directory))
        return

    if args.trace_preferences:
        with TemporaryDirectory(prefix="canexus-x11-trace-preferences-") as directory:
            state_path = Path(directory)
            run_isolated(binary, "trace-preferences", state_path)
            run_isolated(binary, "trace-preferences-restart", state_path)
        return

    if args.trace_live:
        with TemporaryDirectory(prefix="canexus-x11-trace-live-") as directory:
            run_isolated(binary, "trace-live", Path(directory))
        with TemporaryDirectory(prefix="canexus-x11-trace-loss-") as directory:
            run_isolated(binary, "trace-loss", Path(directory),
                         {"CANEXUS_TEST_RETENTION_BATCHES": "4"})
        return

    if args.project_start:
        with TemporaryDirectory(prefix="canexus-x11-project-start-") as directory:
            state_path = Path(directory)
            run_isolated(binary, "project-start", state_path)
            run_isolated(binary, "project-start-restart", state_path)
        return

    if args.setup_workflow:
        with TemporaryDirectory(prefix="canexus-x11-setup-") as directory:
            run_isolated(binary, "setup-workflow", Path(directory))
        return

    if args.monitor_recovery:
        with TemporaryDirectory(prefix="canexus-x11-monitor-recovery-") as directory:
            state_path = Path(directory)
            layout = state_path / "canexus-studio" / "workspace-layout.json"
            layout.parent.mkdir(parents=True)
            layout.write_text(json.dumps({
                "version": 2,
                "root": {"kind": "tabs", "panels": ["trace"], "active": "trace"},
                "floating": [{
                    "id": 72831,
                    "root": {"kind": "tabs", "panels": ["inspector"], "active": "inspector"},
                    "rect": [80, 80, 480, 360],
                    "native": [4080, 100, 480, 360],
                    "monitor": {"name": "removed-display", "rect": [4000, 0, 1920, 1080],
                                "scale": 1.0},
                }],
            }), encoding="utf-8")
            run_isolated(binary, "monitor-recovery", state_path, scale=args.monitor_scale)
            run_isolated(binary, "monitor-recovery-restart", state_path / "restart",
                         scale=args.monitor_scale)
        return

    if args.floating_panels:
        with TemporaryDirectory(prefix="canexus-x11-floating-panels-") as directory:
            run_isolated(binary, "floating-panels", Path(directory))
        return

    if args.trace_columns:
        with TemporaryDirectory(prefix="canexus-x11-trace-columns-") as directory:
            state_path = Path(directory)
            run_isolated(binary, "trace-columns", state_path)
            run_isolated(binary, "trace-columns-restart", state_path)
        return

    with TemporaryDirectory(prefix="canexus-x11-test-") as directory:
        state_path = Path(directory)
        run_isolated(binary, "workflow", state_path)
        run_isolated(binary, "restart", state_path)
        corrupt_path = state_path / "corrupt" / "canexus-studio" / "workspace-layout.json"
        corrupt_path.parent.mkdir(parents=True)
        corrupt_path.write_text("{invalid JSON", encoding="utf-8")
        run_isolated(binary, "corruption", state_path / "corrupt")


if __name__ == "__main__":
    main()
