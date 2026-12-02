"""Regression tests for transient AT-SPI tree replacement handling."""

import os
import sys
import unittest
from time import monotonic
from unittest.mock import patch

from gi.repository import GLib

from check_atspi import (
    AppProcess,
    AppProcessExited,
    AppProcessIdentityError,
    find,
    query_nodes,
    query_with_transient_retry,
)


def atspi_error(domain, message, code=0):
    return GLib.Error.new_literal(GLib.quark_from_string(domain), message, code)


class LiveProcess:
    def __init__(self):
        self.pid = 4242
        self.checks = 0

    def ensure_alive(self):
        self.checks += 1


class DiesAfterTransient:
    def __init__(self):
        self.checks = 0

    def ensure_alive(self):
        self.checks += 1
        if self.checks == 2:
            raise AppProcessExited("test app exited")


class StaleApp:
    name = "canexus-studio"

    def get_process_id(self):
        raise atspi_error("atspi_error", "The application no longer exists")


class FreshNode:
    name = "Target control"

    def __iter__(self):
        return iter(())

    def getRole(self):
        return 42


class FreshApp:
    name = "canexus-studio"

    def __init__(self, child, pid=4242):
        self.child = child
        self.pid = pid

    def get_process_id(self):
        return self.pid

    def __iter__(self):
        return iter((self.child,))


class AtspiRetryTests(unittest.TestCase):
    def test_stale_registry_tree_requeries_and_returns_fresh_node(self):
        process = LiveProcess()
        fresh_node = FreshNode()
        with patch(
            "check_atspi.pyatspi.Registry.getDesktop",
            side_effect=((StaleApp(),), (FreshApp(fresh_node),)),
        ) as registry:
            result = find("Target control", 42, app_process=process)

        self.assertIs(result, fresh_node)
        self.assertEqual(registry.call_count, 2)
        self.assertEqual(process.checks, 3)

    def test_same_name_application_is_bound_to_wrapper_pid(self):
        process = LiveProcess()
        wrong_node = FreshNode()
        correct_node = FreshNode()
        with patch(
            "check_atspi.pyatspi.Registry.getDesktop",
            return_value=(
                FreshApp(wrong_node, pid=9999),
                FreshApp(correct_node, pid=process.pid),
            ),
        ):
            matches, _sample = query_nodes("Target control", 42, process)

        self.assertEqual(matches, [correct_node])

    def test_other_gerrors_propagate_without_retry(self):
        cases = (
            atspi_error("atspi_error", "Another AT-SPI error"),
            atspi_error("other_error", "The application no longer exists"),
            atspi_error("atspi_error", "The application no longer exists", code=1),
        )
        for error in cases:
            with self.subTest(error=str(error)):
                query_count = 0

                def query():
                    nonlocal query_count
                    query_count += 1
                    raise error

                with self.assertRaises(GLib.Error):
                    query_with_transient_retry(query, monotonic() + 1, LiveProcess())
                self.assertEqual(query_count, 1)

    def test_app_exit_after_stale_error_propagates_instead_of_retrying(self):
        query_count = 0

        def query():
            nonlocal query_count
            query_count += 1
            raise atspi_error("atspi_error", "The application no longer exists")

        with self.assertRaises(AppProcessExited):
            query_with_transient_retry(query, monotonic() + 1, DiesAfterTransient())
        self.assertEqual(query_count, 1)

    def test_process_guard_checks_executable_identity(self):
        AppProcess(os.getpid(), sys.executable).ensure_alive()
        with self.assertRaises(AppProcessIdentityError):
            AppProcess(os.getpid(), "/bin/sh").ensure_alive()


if __name__ == "__main__":
    unittest.main()
