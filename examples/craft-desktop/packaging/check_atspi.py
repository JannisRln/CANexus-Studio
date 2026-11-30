"""Exercise the CANexus Studio accessibility tree through AT-SPI."""

from time import monotonic, sleep

import pyatspi


def flatten(node):
    yield node
    for child in node:
        if child is not None:
            yield from flatten(child)


def observed_nodes(name, limit=20):
    matches = []
    sample = []
    for app in pyatspi.Registry.getDesktop(0):
        if app is None or app.name != "canexus-studio":
            continue
        for node in flatten(app):
            node_name = node.name or ""
            if not node_name:
                continue
            try:
                role = int(node.getRole())
                role_name = node.getRoleName()
            except Exception as error:
                description = f"{node_name!r} (role unavailable: {error})"
            else:
                description = f"{node_name!r} (role {role}: {role_name})"
            if node_name == name:
                matches.append(description)
            if len(sample) < limit:
                sample.append(description)
    return matches or sample


def find(name, role=None, timeout=6, *, absent=False):
    deadline = monotonic() + timeout
    while monotonic() < deadline:
        matches = [
            node
            for app in pyatspi.Registry.getDesktop(0)
            if app is not None and app.name == "canexus-studio"
            for node in flatten(app)
            if node.name == name and (role is None or node.getRole() == role)
        ]
        if absent and not matches:
            return
        if not absent and matches:
            return matches[0]
        sleep(0.05)
    expected = "disappear" if absent else "appear"
    observed = observed_nodes(name)
    details = "; ".join(observed) if observed else "no named nodes found in the application"
    expected_role = f" with role {int(role)}" if role is not None else ""
    raise AssertionError(
        f"AT-SPI element {name!r}{expected_role} did not {expected}; observed: {details}"
    )


def click(name, role=None):
    actions = find(name, role).queryAction()
    for index in range(actions.nActions):
        if actions.getName(index) == "click":
            if actions.doAction(index):
                return
            raise AssertionError(f"AT-SPI click action failed for {name!r}")
    raise AssertionError(f"No AT-SPI click action on {name!r}")


def main():
    find("CAN ID", pyatspi.ROLE_ENTRY)
    for theme in ("System theme", "Dark theme", "Light theme"):
        find(theme, pyatspi.ROLE_TOGGLE_BUTTON)
    click("Dark theme", pyatspi.ROLE_TOGGLE_BUTTON)
    click("Start", pyatspi.ROLE_PUSH_BUTTON)
    find("Capturing", pyatspi.ROLE_LABEL)
    click("1")
    find("DLC 15 · 64 payload bytes", pyatspi.ROLE_LABEL)
    click("Fixed", pyatspi.ROLE_TOGGLE_BUTTON)
    find("Cycle (ms)", pyatspi.ROLE_LABEL)
    find("DLC 15 · 64 payload bytes", pyatspi.ROLE_LABEL)
    click("Chronological", pyatspi.ROLE_TOGGLE_BUTTON)
    find("Cycle (ms)", pyatspi.ROLE_LABEL, absent=True)
    click("Stop", pyatspi.ROLE_PUSH_BUTTON)
    find("Stopped", pyatspi.ROLE_LABEL)
    print(
        "AT-SPI API check passed: named CAN ID and theme controls, Dark theme action, "
        "virtual capture, FD Inspector and both Trace modes"
    )


if __name__ == "__main__":
    main()
