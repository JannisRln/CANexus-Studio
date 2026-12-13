"""Pure metric definitions for the opt-in Linux startup diagnostic."""

import math
import statistics


def cpu_ticks(stat_line):
    """Read Linux /proc/PID/stat utime + stime, including names with spaces or ') '."""
    _, separator, tail = stat_line.rpartition(")")
    fields = tail.split()
    if not separator or len(fields) < 13:
        raise ValueError("Malformed process stat")
    user, system = int(fields[11]), int(fields[12])
    if min(user, system) < 0:
        raise ValueError("Negative process CPU ticks")
    return user + system


def host_cpu_percent(start_ticks, end_ticks, ticks_per_second, elapsed, logical_cpus):
    """Share of total logical-CPU capacity, not percentage of a single core."""
    if (start_ticks < 0 or end_ticks < start_ticks or ticks_per_second <= 0
            or not math.isfinite(elapsed) or elapsed <= 0 or logical_cpus <= 0):
        raise ValueError("Invalid CPU sample")
    return 100 * (end_ticks - start_ticks) / ticks_per_second / elapsed / logical_cpus


def summarize(values):
    """Report observed range, median and nearest-rank p95 without extrapolation."""
    ordered = sorted(values)
    if not ordered or any(not math.isfinite(value) for value in ordered):
        raise ValueError("Missing or non-finite samples")
    return {
        "count": len(ordered),
        "median": statistics.median(ordered),
        "min": ordered[0],
        "max": ordered[-1],
        "p95": ordered[math.ceil(0.95 * len(ordered)) - 1],
    }
