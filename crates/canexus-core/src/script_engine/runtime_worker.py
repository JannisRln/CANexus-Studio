"""Worker-local opt-in observations and reversible GC tuning.

Embedded by the trusted host before the SDK is installed. No packages,
process privileges, or native service capabilities are changed.
"""


def _install_runtime_support(sdk_module):
    import types

    runtime = types.ModuleType("canexus.runtime")

    def observe(*, gc_thresholds=None):
        """Return a context manager for explicit worker-local instrumentation.

        Threshold changes apply to the entire interpreter for the context's
        lifetime. Only one observation may be active; no automatic tuning or
        GC disable is performed. A killed worker has no surviving GC state.
        """
        import contextlib
        import gc
        import time

        if gc_thresholds is not None:
            if (not isinstance(gc_thresholds, tuple)
                    or len(gc_thresholds) != 3
                    or any(type(value) is not int or not 1 <= value <= 100000
                           for value in gc_thresholds)):
                raise ValueError("GC thresholds must be three integers in 1..100000")

        @contextlib.contextmanager
        def scope():
            if not observation_lock.acquire(blocking=False):
                raise RuntimeError("runtime observation already active")
            original = gc.get_threshold()
            starts = {}
            metrics = {"gc_collections": 0, "gc_total_pause_ns": 0,
                       "gc_max_pause_ns": 0, "cpu_ns": 0,
                       "elapsed_ns": 0}
            cpu_start = time.process_time_ns()
            wall_start = time.perf_counter_ns()

            def callback(phase, info):
                now = time.perf_counter_ns()
                generation = info["generation"]
                if phase == "start":
                    starts[generation] = now
                elif generation in starts:
                    pause = now - starts.pop(generation)
                    metrics["gc_collections"] += 1
                    metrics["gc_total_pause_ns"] += pause
                    metrics["gc_max_pause_ns"] = max(metrics["gc_max_pause_ns"], pause)

            try:
                gc.callbacks.append(callback)
                if gc_thresholds is not None:
                    gc.set_threshold(*gc_thresholds)
                yield metrics
            finally:
                try:
                    if callback in gc.callbacks:
                        gc.callbacks.remove(callback)
                    if gc_thresholds is not None:
                        gc.set_threshold(*original)
                    metrics["cpu_ns"] = time.process_time_ns() - cpu_start
                    metrics["elapsed_ns"] = time.perf_counter_ns() - wall_start
                finally:
                    observation_lock.release()

        return scope()

    # Lock creation and SDK registration are the only default costs.
    import threading
    import sys

    observation_lock = threading.Lock()
    runtime.observe = observe
    sdk_module.runtime = runtime
    sys.modules[runtime.__name__] = runtime
