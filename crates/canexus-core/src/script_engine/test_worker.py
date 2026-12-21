"""Internal function-test harness, appended only to a managed test worker."""
import ast
import inspect
import traceback
import unittest

_MAX_TEST_SOURCE = 1024 * 1024
_MAX_TEST_CASES = 128
_MAX_DETAIL = 512


def _detail(error):
    # Limit structured IPC independently of the bounded ordinary log stream.
    value = "".join(traceback.format_exception(error, limit=8))
    return value.encode("utf-8", errors="replace")[-_MAX_DETAIL:].decode(
        "utf-8", errors="ignore"
    )


def skip(reason="skipped"):
    """Skip the current test function with a reason."""
    raise unittest.SkipTest(reason)


def _execute_tests():
    sdk.skip = skip
    try:
        plan = _call("test_plan", {})
        with open(script, "rb") as source:
            data = source.read(_MAX_TEST_SOURCE + 1)
        if len(data) > _MAX_TEST_SOURCE:
            raise ValueError("test file exceeds 1 MiB")
        tree = ast.parse(data, filename=script)
        nodes = [
            node for node in tree.body
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef))
            and node.name.startswith("test_")
        ]
        if len(nodes) > _MAX_TEST_CASES:
            raise ValueError("expected at most 128 top-level test_ functions")
        if not nodes and not plan["discover"]:
            raise ValueError("no top-level test_ functions")
        names = [node.name for node in nodes]
        if len(set(names)) != len(names):
            raise ValueError("duplicate test function name")
        if any(not name.isascii() or len(name) > 128 for name in names):
            raise ValueError("test names must be ASCII and at most 128 bytes")
        code = compile(tree, script, "exec")
        if plan["cases"] is not None:
            requested = set(plan["cases"])
            missing = requested.difference(names)
            if missing:
                raise ValueError("unknown selected tests: " + ", ".join(sorted(missing)))
            nodes = [node for node in nodes if node.name in requested]
        for node in nodes:
            _call("test_register", {"name": node.name, "line": node.lineno})
        if plan["discover"]:
            _call("test_discovered", {})
            return
        sys.path.insert(0, os.path.dirname(script))
        module = types.ModuleType("__canexus_test__")
        module.__file__ = script
        sys.modules[module.__name__] = module
        exec(code, module.__dict__)
        _call("test_ready", {})
    except BaseException as error:
        _call("test_abort", {"detail": _detail(error)})
        return

    for node in nodes:
        _call("test_begin", {"name": node.name})
        detail = ""
        try:
            function = module.__dict__.get(node.name)
            if (not isinstance(node, ast.FunctionDef) or node.decorator_list
                    or not inspect.isfunction(function)
                    or function.__code__.co_filename != script
                    or function.__code__.co_firstlineno != node.lineno):
                raise TypeError("expected an undecorated synchronous test function")
            parameters = list(inspect.signature(function).parameters.values())
            if not parameters:
                result = function()
            elif (len(parameters) == 1 and parameters[0].name == "canexus"
                  and parameters[0].kind in (
                      inspect.Parameter.POSITIONAL_OR_KEYWORD,
                      inspect.Parameter.KEYWORD_ONLY,
                  )):
                result = function(canexus=sdk)
            else:
                raise TypeError("test must accept no arguments or the canexus fixture")
            if inspect.iscoroutine(result):
                result.close()
            if result is not None:
                raise TypeError("test functions must return None")
            outcome = "passed"
        except unittest.SkipTest as error:
            outcome, detail = "skipped", _detail(error)
        except AssertionError as error:
            outcome, detail = "failed", _detail(error)
        except BaseException as error:
            outcome, detail = "error", _detail(error)
        _call("test_result", {"name": node.name, "outcome": outcome, "detail": detail})
    _call("test_finish", {})


_execute_tests()
