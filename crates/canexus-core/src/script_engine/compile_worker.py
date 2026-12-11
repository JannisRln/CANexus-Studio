"""Compile one source with trusted CPython; never import or execute the project."""
import hashlib
import json
import sys

MAX_SOURCE = 1024 * 1024
script, expected_digest = sys.argv[1:3]
report = {"ok": False, "source": script[-4096:], "source_sha256": None,
          "line": None, "column": None, "kind": None, "message": None}


def read_source():
    with open(script, "rb") as source:
        data = source.read(MAX_SOURCE + 1)
    if len(data) > MAX_SOURCE:
        raise ValueError("script exceeds 1 MiB")
    return data


try:
    if sys.implementation.name != "cpython":
        raise RuntimeError("CANexus requires CPython")
    data = read_source()
    digest = hashlib.sha256(data).hexdigest()
    report["source_sha256"] = digest
    if digest != expected_digest:
        raise RuntimeError("script source changed before compilation")
    compile(data, script, "exec", dont_inherit=True, optimize=0)
    if hashlib.sha256(read_source()).hexdigest() != digest:
        raise RuntimeError("script source changed during compilation")
    report["ok"] = True
except Exception as error:
    report["kind"] = type(error).__name__
    report["message"] = str(getattr(error, "msg", error))[:512]
    if isinstance(error, SyntaxError):
        report["line"] = error.lineno
        report["column"] = error.offset

print(json.dumps(report, ensure_ascii=True), flush=True)
sys.exit(0 if report["ok"] else 1)
