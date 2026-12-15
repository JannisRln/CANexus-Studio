#!/usr/bin/env python3
"""Opt-in DEV-042 CPython qualification microbenchmarks (no package installs).

This measures isolated worker-local computation, not live IPC or measurement.
Invoke the coordinator with explicit absolute interpreter paths. Results are
JSON on stdout; keep reports and candidate environments outside ECU projects.
"""
import argparse
import concurrent.futures
import gc
import importlib
import importlib.metadata
import json
import math
import os
import platform
import statistics
import struct
import subprocess
import sys
import sysconfig
import tempfile
import time
from pathlib import Path


def distribution_version(name):
    """Report a version only after an explicitly requested import succeeds."""
    module = importlib.import_module(name)
    return importlib.metadata.version("mypy" if name == "mypyc" else name), getattr(module, "__file__", None)


def identity(packages):
    versions, errors = {}, {}
    for name in packages:
        try:
            versions[name], _ = distribution_version(name)
        except Exception as error:
            errors[name] = f"{type(error).__name__}: {error}"
    jit = getattr(sys, "_jit", None)
    return {
        "implementation": sys.implementation.name,
        "version": sys.version,
        "cache_tag": sys.implementation.cache_tag or "",
        "soabi": sysconfig.get_config_var("SOABI")
        or sysconfig.get_config_var("EXT_SUFFIX") or "",
        "platform": sys.platform,
        "machine": platform.machine(),
        "pointer_bits": struct.calcsize("P") * 8,
        "free_threaded": bool(sysconfig.get_config_var("Py_GIL_DISABLED")),
        "jit_enabled": bool(jit and jit.is_enabled()),
        "packages": versions,
    }, errors


def build_info():
    keys = ("CONFIG_ARGS", "CC", "CFLAGS", "PY_CFLAGS", "LDFLAGS",
            "PGO_PROF_USE_FLAG", "Py_GIL_DISABLED", "Py_TAIL_CALL_INTERP",
            "EXT_SUFFIX", "SOABI")
    jit = getattr(sys, "_jit", None)
    return {
        "executable": sys.executable,
        "prefix": sys.prefix,
        "base_prefix": sys.base_prefix,
        "compiler": platform.python_compiler(),
        "os": platform.platform(),
        "cpu": platform.processor(),
        "logical_cpus": os.cpu_count(),
        "jit_available": bool(jit and jit.is_available()),
        "gil_enabled": getattr(sys, "_is_gil_enabled", lambda: True)(),
        "build_variables": {key: sysconfig.get_config_var(key) for key in keys},
    }


def summarize(samples):
    ordered = sorted(samples)
    if not ordered:
        return None

    def percentile(p):
        return ordered[max(0, math.ceil(len(ordered) * p) - 1)]

    return {
        "count": len(ordered),
        "min_ns": ordered[0],
        "p50_ns": percentile(.50),
        "p95_ns": percentile(.95),
        "p99_ns": percentile(.99),
        "max_ns": ordered[-1],
        "mean_ns": statistics.fmean(ordered),
    }


def timed(function):
    start = time.perf_counter_ns()
    result = function()
    return result, time.perf_counter_ns() - start


def memory():
    """Report process RSS/peak when the operating system exposes them."""
    if sys.platform == "linux":
        try:
            fields = {}
            with open("/proc/self/status", encoding="ascii") as source:
                for line in source:
                    if line.startswith(("VmRSS:", "VmHWM:")):
                        name, value = line.split(":", 1)
                        fields[name] = int(value.split()[0]) * 1024
            return {"rss_bytes": fields.get("VmRSS"),
                    "peak_rss_bytes": fields.get("VmHWM")}
        except (OSError, ValueError):
            pass
    if sys.platform == "win32":
        try:
            import ctypes
            from ctypes import wintypes

            class Counters(ctypes.Structure):
                _fields_ = [
                    ("cb", wintypes.DWORD),
                    ("PageFaultCount", wintypes.DWORD),
                ] + [(name, ctypes.c_size_t) for name in (
                    "PeakWorkingSetSize", "WorkingSetSize",
                    "QuotaPeakPagedPoolUsage", "QuotaPagedPoolUsage",
                    "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage",
                    "PagefileUsage", "PeakPagefileUsage")]

            kernel = ctypes.WinDLL("kernel32", use_last_error=True)
            kernel.GetCurrentProcess.restype = wintypes.HANDLE
            psapi = ctypes.WinDLL("psapi", use_last_error=True)
            query = psapi.GetProcessMemoryInfo
            query.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters),
                              wintypes.DWORD]
            query.restype = wintypes.BOOL
            counters = Counters()
            counters.cb = ctypes.sizeof(counters)
            if query(kernel.GetCurrentProcess(), ctypes.byref(counters), counters.cb):
                return {"rss_bytes": counters.WorkingSetSize,
                        "peak_rss_bytes": counters.PeakWorkingSetSize}
        except (OSError, AttributeError):
            pass
    return {"rss_bytes": None, "peak_rss_bytes": None}


def python_kernel(values):
    total = 0
    for value in values:
        total += value * value
    return total


def measure_kernel(function, expected, repeats):
    actual, first = timed(function)
    if actual != expected:
        raise ValueError(f"incorrect result: {actual!r} != {expected!r}")
    samples = []
    for _ in range(repeats):
        actual, duration = timed(function)
        if actual != expected:
            raise ValueError("inconsistent numeric result")
        samples.append(duration)
    return {"first_call_ns": first, "steady_state": summarize(samples)}


def callbacks(items, batch_size, repeats):
    """Synthetic dispatch only; excludes queue, IPC and actual capture."""
    expected = sum(items)
    def individual():
        total = 0
        def handler(value):
            nonlocal total
            total += value
        for item in items:
            handler(item)
        return total

    batches = [items[i:i + batch_size] for i in range(0, len(items), batch_size)]
    def batched():
        total = 0
        def handler(batch):
            nonlocal total
            total += sum(batch)
        for batch in batches:
            handler(batch)
        return total

    return {"individual": measure_kernel(individual, expected, repeats),
            "batch": measure_kernel(batched, expected, repeats),
            "items": len(items), "batch_size": batch_size}


def child(args):
    started = time.perf_counter_ns()
    cpu_start = time.process_time_ns()
    # Observe GC without modifying thresholds or disabling the collector.
    gc_stats = {"collections": 0, "total_pause_ns": 0, "max_pause_ns": 0}
    starts = {}

    def on_gc(phase, info):
        now = time.perf_counter_ns()
        generation = info["generation"]
        if phase == "start":
            starts[generation] = now
        elif generation in starts:
            pause = now - starts.pop(generation)
            gc_stats["collections"] += 1
            gc_stats["total_pause_ns"] += pause
            gc_stats["max_pause_ns"] = max(gc_stats["max_pause_ns"], pause)

    gc.callbacks.append(on_gc)
    try:
        runtime, errors = identity(args.package)
        if runtime["implementation"] != "cpython":
            raise ValueError("only CPython is supported")
        source = "def compute(values):\n    return sum(x*x for x in values)\n"
        code, compile_ns = timed(lambda: compile(source, "<fixture>", "exec",
                                                 dont_inherit=True, optimize=0))
        namespace = {}
        _, prepare_ns = timed(lambda: exec(code, namespace))
        values = list(range(args.items))
        expected = args.items * (args.items - 1) * (2 * args.items - 1) // 6
        kernels = {"python": measure_kernel(lambda: python_kernel(values),
                                             expected, args.repeats)}
        if "numpy" in runtime["packages"]:
            try:
                np = importlib.import_module("numpy")
                array, convert = timed(lambda: np.asarray(values, dtype=np.int64))
                kernels["numpy"] = measure_kernel(
                    lambda: int(np.sum(array * array)), expected, args.repeats)
                kernels["numpy"]["prepare_input_ns"] = convert
            except Exception as error:
                errors["numpy_kernel"] = f"{type(error).__name__}: {error}"
        if "numba" in runtime["packages"]:
            try:
                np = importlib.import_module("numpy")
                numba = importlib.import_module("numba")
                array, convert = timed(lambda: np.asarray(values, dtype=np.int64))
                compiled, setup = timed(lambda: numba.njit(cache=False)(python_kernel))
                kernels["numba"] = measure_kernel(lambda: int(compiled(array)),
                                                   expected, args.repeats)
                kernels["numba"]["prepare_input_ns"] = convert
                kernels["numba"]["dispatcher_setup_ns"] = setup
            except Exception as error:
                errors["numba_kernel"] = f"{type(error).__name__}: {error}"
        # Optional trusted prebuilt modules (Cython, mypyc, PyO3 or Rust).
        # The callable accepts the identical list and returns an exact integer.
        for spec in args.kernel:
            try:
                module, name = spec.split(":", 1)
                function, import_ns = timed(
                    lambda: getattr(importlib.import_module(module), name))
                kernels[spec] = measure_kernel(lambda: function(values),
                                               expected, args.repeats)
                kernels[spec]["import_ns"] = import_ns
            except Exception as error:
                errors[spec] = f"{type(error).__name__}: {error}"
        dispatch = callbacks(values, args.batch_size, args.repeats)
        return {
            "identity": runtime, "build": build_info(), "diagnostics": errors,
            "compile_ns": compile_ns, "fixture_prepare_ns": prepare_ns,
            "activation_ns": None, "native_job_jitter_ns": None,
            "kernels": kernels, "synthetic_dispatch": dispatch,
            "gc": gc_stats, "gc_thresholds": list(gc.get_threshold()),
            "memory": memory(), "cpu_ns": time.process_time_ns() - cpu_start,
            "cpu_clock_resolution_ns": max(1, math.ceil(
                time.get_clock_info("process_time").resolution * 1_000_000_000)),
            "worker_elapsed_ns": time.perf_counter_ns() - started,
        }
    finally:
        gc.callbacks.remove(on_gc)


def candidate(spec):
    label, separator, executable = spec.partition("=")
    path = Path(executable)
    if not separator or not label or not path.is_absolute() or not path.is_file():
        raise ValueError("candidate must be LABEL=ABSOLUTE_EXECUTABLE")
    return label, str(path)


def run_process(executable, arguments, directory, timeout):
    start = time.perf_counter_ns()
    result = subprocess.run([executable, "-I", "-B", *arguments],
                            cwd=directory, capture_output=True,
                            timeout=timeout, check=True)
    elapsed = time.perf_counter_ns() - start
    return result.stdout, elapsed


def run_candidate(label, executable, args, directory):
    # Repeated new processes, not a cold operating-system page cache.
    startup = []
    for _ in range(args.repeats):
        _, duration = run_process(executable, ["-c", "pass"], directory,
                                  args.timeout)
        startup.append(duration)
    command = [str(Path(__file__).resolve()), "--child",
               "--items", str(args.items), "--repeats", str(args.repeats),
               "--batch-size", str(args.batch_size)]
    for package in args.package:
        command.extend(["--package", package])
    for kernel in args.kernel:
        command.extend(["--kernel", kernel])

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futures = [pool.submit(run_process, executable, command, directory,
                               args.timeout) for _ in range(args.workers)]
        workers = []
        for index, future in enumerate(futures, start=1):
            try:
                output, duration = future.result()
                report = json.loads(output)
                if (not isinstance(report, dict)
                        or not isinstance(report.get("diagnostics"), dict)):
                    raise ValueError("invalid worker report")
                # Reject non-finite values before combining worker reports.
                # json.loads alone accepts NaN and overflowing exponents.
                json.dumps(report, allow_nan=False)
                report["worker_index"] = index
                report["process_wall_ns"] = duration
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                # A failed worker has no qualified metrics. Keep its failure
                # alongside the completed reports from this same candidate.
                report = {"worker_index": index,
                          "error": f"{type(error).__name__}: {error}"}
                if isinstance(error, subprocess.CalledProcessError):
                    report["returncode"] = error.returncode
            workers.append(report)
    return {"label": label, "executable": executable,
            "first_fresh_process_ns": startup[0],
            "subsequent_fresh_processes": summarize(startup[1:]),
            "workers": workers}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--python", action="append", default=[],
                        metavar="LABEL=ABSOLUTE_EXECUTABLE")
    parser.add_argument("--package", action="append", default=[],
                        choices=["numpy", "numba", "Cython", "mypyc"])
    parser.add_argument("--kernel", action="append", default=[],
                        metavar="MODULE:FUNCTION")
    parser.add_argument("--items", type=int, default=16384)
    parser.add_argument("--repeats", type=int, default=30)
    parser.add_argument("--batch-size", type=int, default=32)
    parser.add_argument("--workers", type=int, default=1)
    parser.add_argument("--timeout", type=int, default=120)
    parser.add_argument("--probe", action="store_true",
                        help="report current interpreter identity and requested imports")
    parser.add_argument("--child", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not (1 <= args.items <= 1_000_000 and 2 <= args.repeats <= 1000
            and 1 <= args.batch_size <= 128 and 1 <= args.workers <= 16
            and 1 <= args.timeout <= 600):
        parser.error("workload outside bounded configuration")
    if args.probe:
        runtime, errors = identity(args.package)
        print(json.dumps({"identity": runtime, "build": build_info(),
                          "diagnostics": errors}, indent=2, allow_nan=False))
        return int(bool(errors) or runtime["implementation"] != "cpython")
    if args.child:
        print(json.dumps(child(args), allow_nan=False))
        return 0
    if not args.python:
        parser.error("explicit --python selection required")
    results = []
    failed = False
    with tempfile.TemporaryDirectory(prefix="canexus-runtime-") as directory:
        for spec in args.python:
            try:
                label, executable = candidate(spec)
                report = run_candidate(label, executable, args, directory)
                failed |= any("error" in worker or bool(worker["diagnostics"])
                              for worker in report["workers"])
                results.append(report)
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                results.append({"candidate": spec,
                                "error": f"{type(error).__name__}: {error}"})
                failed = True
    print(json.dumps({
        "schema": 1, "scope": "worker_local_microbenchmark",
        "capture_active": False, "recording_active": False,
        "workload": {"items": args.items, "repeats": args.repeats,
                     "batch_size": args.batch_size, "workers": args.workers},
        "candidates": results,
    }, indent=2, allow_nan=False))
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
