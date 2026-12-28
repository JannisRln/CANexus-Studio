"""The editor stub must describe exactly the API the worker injects."""
import ast
import unittest
from pathlib import Path

ENGINE = (Path(__file__).resolve().parents[1] / "crates" / "canexus-core"
          / "src" / "script_engine")


def parameters(function):
    args = function.args
    positional = [a.arg for a in args.args if a.arg != "self"]
    defaults = len(args.defaults)
    return (positional, defaults, [a.arg for a in args.kwonlyargs],
            [d is None for d in args.kw_defaults])


class StubTests(unittest.TestCase):
    def setUp(self):
        self.stub = ast.parse((ENGINE / "canexus.pyi").read_text(encoding="utf-8"))
        self.worker = ast.parse((ENGINE / "worker.py").read_text(encoding="utf-8"))
        self.functions = {n.name: n for n in self.stub.body if isinstance(n, ast.FunctionDef)}
        self.classes = {n.name for n in self.stub.body if isinstance(n, ast.ClassDef)}

    def exported(self):
        return {t.attr for n in self.worker.body if isinstance(n, ast.Assign)
                for t in n.targets if isinstance(t, ast.Attribute)
                and isinstance(t.value, ast.Name) and t.value.id == "sdk"
                and not t.attr.startswith("__")}

    def test_names_match_the_injected_module(self):
        types = {"Signal", "Frame", "BufferFrame", "Page", "AnyPage", "Channel", "Sample", "Value",
                 "UdsExchange", "CanopenState", "CanopenEmergency", "CanopenTransfer",
                 "CanopenSample"}
        described = set(self.functions) | {
            name for name in self.classes if not name.startswith("_")}
        # skip only exists in test runs.
        self.assertEqual(described - types - {"skip"}, self.exported())

    def test_parameters_match(self):
        actual = {n.name: n for n in self.worker.body if isinstance(n, ast.FunctionDef)}
        registry = next(n for n in self.worker.body
                        if isinstance(n, ast.ClassDef) and n.name == "_EventRegistry")
        actual.update({n.name: n for n in registry.body
                       if isinstance(n, ast.FunctionDef) and n.name.startswith("on_")})
        for name, described in self.functions.items():
            if name != "skip":
                with self.subTest(name):
                    self.assertEqual(parameters(described), parameters(actual[name]))


if __name__ == "__main__":
    unittest.main()
