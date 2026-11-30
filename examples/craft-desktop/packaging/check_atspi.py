"""Exercise the CANexus Studio accessibility tree through AT-SPI."""

from time import monotonic, sleep

import pyatspi


def flatten(node):
    yield node
    for child in node:
        if child is not None:
            yield from flatten(child)


def find(name, role=None, timeout=6, *, absent=False):
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        matches = [
            node
            for app in pyatspi.Registry.getDesktop(0)
            if app is not None and app.name == "canexus-studio"
            for node in flatten(app)
            if node.name == name and (role is None or node.getRoleName() == role)
        ]
        if absent and not matches:
            return
        if not absent and matches:
            return matches[0]
        sleep(0.05)
    expected = "disappear" if absent else "appear"
    raise AssertionError(f"AT-SPI element {name!r} in role {role!r} did not {expected}")


def click(name, role=None):
    actions = find(name, role).queryAction()
    for index in range(actions.nActions):
        if actions.getName(index) == "click":
            if actions.doAction(index):
                return
            raise AssertionError(f"AT-SPI click action failed for {name!r}")
    raise AssertionError(f"No AT-SPI click action on {name!r}")


def main():
    find("CAN ID", "entry")
    for theme in ("System theme", "Dark theme", "Light theme"):
        find(theme, "toggle button")
    click("Dark theme", "toggle button")
    click("Start", "button")
    find("Capturing", "label")
    click("1")
    find("DLC 15 · 64 payload bytes", "label")
    click("Fixed", "toggle button")
    find("Cycle (ms)", "label")
    find("DLC 15 · 64 payload bytes", "label")
    click("Chronological", "toggle button")
    find("Cycle (ms)", "label", absent=True)
    click("Stop", "button")
    find("Stopped", "label")
    print(
        "AT-SPI API check passed: named CAN ID and theme controls, Dark theme action, "
        "virtual capture, FD Inspector and both Trace modes"
    )


if __name__ == "__main__":
    main()
