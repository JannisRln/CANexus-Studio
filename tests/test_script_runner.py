"""Focused tests for the managed function-test worker."""
import gc
import os
import sys
import tempfile
import types
import unittest
from unittest.mock import patch
import warnings
from pathlib import Path


WORKER = Path(__file__).parents[1] / "crates/canexus-core/src/script_engine/test_worker.py"


class ScriptRunnerTests(unittest.TestCase):
    def run_worker(self, source):
        with tempfile.TemporaryDirectory() as directory:
            script = Path(directory) / "case.py"
            script.write_text(source, encoding="utf-8")
            calls = []

            def call(method, params):
                calls.append((method, params))
                if method == "test_plan":
                    return {"discover": False, "cases": None}

            namespace = {
                "os": os, "sys": sys, "types": types, "script": str(script),
                "sdk": types.SimpleNamespace(), "_call": call,
            }
            with patch.object(sys, "path", sys.path.copy()), patch.dict(sys.modules):
                exec(compile(WORKER.read_bytes(), str(WORKER), "exec"), namespace)
            return calls

    def test_returned_coroutine_is_closed_and_following_case_runs(self):
        source = """\
async def delayed():
    pass

def test_returns_coroutine():
    return delayed()

def test_following_case():
    pass
"""
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", RuntimeWarning)
            calls = self.run_worker(source)
            gc.collect()

        results = [params for method, params in calls if method == "test_result"]
        self.assertEqual([item["outcome"] for item in results], ["error", "passed"])
        self.assertIn("test functions must return None", results[0]["detail"])
        self.assertFalse(any(issubclass(item.category, RuntimeWarning) for item in caught))
        self.assertEqual(sum(method == "test_begin" for method, _ in calls), 2)
        self.assertIn(("test_finish", {}), calls)


if __name__ == "__main__":
    unittest.main()
