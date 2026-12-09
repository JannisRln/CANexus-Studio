"""Plain trusted CPython launch without an application SDK."""
import os
import runpy
import sys

if sys.implementation.name != "cpython":
    raise RuntimeError("CANexus requires CPython")

script = sys.argv[1]
sys.argv = [script]
sys.path.insert(0, os.path.dirname(script))
runpy.run_path(script, run_name="__main__")
