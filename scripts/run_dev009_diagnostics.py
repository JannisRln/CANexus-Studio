"""Run the existing paced capture benchmark and preserve diagnostic evidence."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import subprocess
from statistics import median
import time
from datetime import datetime, timezone

ROOT = Path(__file__).resolve().parents[1]
LOSS = (
    "producer_rejections", "session_rejected_events", "shared_budget_rejections",
    "receiver_overflow_events", "stop_discarded_events", "detached_overflow_events",
    "detached_discarded_events", "known_missing_events", "missing_sequence_events",
    "unaccounted_sequence_gap_events", "known_missing_without_sequence_gap",
    "sequence_order_errors", "payload_mismatches", "metadata_mismatches",
    "validation_mismatches", "clock_anomalies",
)


def parse_metrics(output):
    """Reject duplicate keys rather than silently replacing evidence."""
    result = {}
    for line in output.splitlines():
        key, sep, value = line.partition("=")
        if not sep or not key or key in result:
            raise ValueError(f"Invalid or duplicate metric: {line!r}")
        result[key] = value
    return result


REFERENCE_SEED = 0x43414E4558555309


def requested_events(rate, duration_ms, workload):
    extra_ms = 0
    if workload == "burst":
        extra_ms = duration_ms // 60000 * 1000 + min(duration_ms % 60000, 1000)
    return rate * (duration_ms + extra_ms) // 1000


def assess(metrics, rate, duration_ms, queue, check_rate, workload="legacy"):
    """Assess headless diagnostic checks, never product qualification."""
    failures = []
    def require(condition, label):
        if not condition:
            failures.append(label)

    def integer(key):
        value = int(metrics[key])
        if value < 0:
            raise ValueError(f"Negative metric: {key}")
        return value

    try:
        count = requested_events(rate, duration_ms, workload)
        require(metrics["workload"] == workload, "workload")
        if workload != "legacy":
            require(integer("fixture_seed") == REFERENCE_SEED, "fixture seed")
            require(integer("fixture_key_space") == 1024, "fixture key space")
            require(integer("fixture_verified_distinct_keys") == min(count, 1024),
                    "verified distinct keys")
            classic = integer("fixture_verified_classic_frames")
            fd = integer("fixture_verified_fd_frames")
            require(classic + fd == count and abs(classic - fd) <= 1, "verified frame mix")
        if workload == "burst":
            require(integer("burst_period_ms") == 60000, "burst period")
            require(integer("burst_duration_ms") == 1000, "burst duration")
            require(integer("burst_target_events_per_second") == rate * 2, "burst rate")
            windows = duration_ms // 60000 + int(duration_ms % 60000 >= 1000)
            burst_offered = windows * rate * 2
            remainder = duration_ms % 60000
            if 0 < remainder < 1000:
                burst_offered += rate * 2 * remainder // 1000
            require(integer("burst_events_offered") == burst_offered, "burst offered")
            require(integer("burst_full_windows") == windows, "burst full windows")
            burst_elapsed = integer("burst_window_max_elapsed_ns")
            cycle_elapsed = integer("burst_cycle_max_elapsed_ns")
            require((burst_elapsed > 0) == (windows > 0), "burst window evidence")
            require((cycle_elapsed > 0) == (duration_ms >= 60000), "burst cycle evidence")
            if check_rate:
                require(windows > 0 and burst_elapsed <= 1_000_000_000,
                        "actual burst window exceeded one second")
                require(cycle_elapsed <= 60_000_000_000, "actual burst cycle exceeded one minute")
        require(metrics["measurement"] == "paced_capture_session_trace_history", "measurement")
        require(metrics["build_profile"] == "optimized", "release build")
        require(integer("sources") == 4, "source count")
        require(integer("target_events_per_second") == rate, "configured rate")
        require(integer("duration_ms") == duration_ms, "configured duration")
        require(integer("receiver_queue_batches") == queue, "configured queue")
        for key in ("requested_events", "events_offered", "events_accepted",
                    "session_accepted_events", "events_delivered", "trace_history_admitted",
                    "latency_samples", "publication_latency_samples"):
            require(integer(key) == count, key)
        for key in LOSS:
            require(integer(key) == 0, key)
        require(metrics["checksum_matches"] == "true" and
                metrics["accepted_checksum"] == metrics["delivered_checksum"], "checksum")
        require(metrics["sequence_gaps_match_known_loss"] == "true", "loss reconciliation")
        require(integer("trace_history_retained") + integer("trace_history_evicted") == count,
                "history accounting")
        require(integer("shared_batch_budget_peak_bytes") <= integer("shared_batch_budget_bytes"),
                "batch ceiling")
        for source in range(1, 5):
            key = f"source_{source}_receiver_peak_pending_batches"
            require(integer(key) <= queue, key)
        require(metrics["publication_latency_boundary"] ==
                "submit_entry_to_session_batch_fanout_complete", "publication endpoint")
        if check_rate:
            require(integer("publication_latency_p99_upper_bound_us") <= 5000,
                    "publication p99 diagnostic target")
        elif "publication_latency_p99_upper_bound_us" in metrics:
            integer("publication_latency_p99_upper_bound_us")
        else:
            integer("publication_latency_p99_at_least_us")
        elapsed = float(metrics["submission_elapsed_seconds"])
        require(math.isfinite(elapsed) and elapsed > 0, "valid submission elapsed")
        if check_rate:
            require(math.isfinite(elapsed) and elapsed > 0 and count / elapsed >= count / (duration_ms / 1000),
                    "actual offered rate below requested rate")
    except (KeyError, ValueError, OverflowError) as error:
        failures.append(f"Missing or invalid evidence: {error}")
    return failures


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def command(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True, timeout=30).strip()


def summarize_memory_windows(samples):
    """Report sampled RSS medians, never infer missing time-window evidence."""
    windows = ((300, 600), (1500, 1800))
    values = [[], []]
    first = [None, None]
    last = [None, None]
    for elapsed, rss in samples:
        for index, (start, end) in enumerate(windows):
            if start <= elapsed < end:
                values[index].append(rss)
                first[index] = elapsed if first[index] is None else first[index]
                last[index] = elapsed
    summaries = []
    for index, (start, end) in enumerate(windows):
        # Allow one second of edge sampling jitter. Counts and covered span
        # remain visible; this does not assert continuous sampling.
        covered = (first[index] is not None and first[index] <= start + 1
                   and last[index] >= end - 1)
        summaries.append({
            "start_s": start, "end_s_exclusive": end,
            "samples": len(values[index]), "first_sample_s": first[index],
            "last_sample_s": last[index], "edge_coverage": covered,
            "median_rss_bytes": median(values[index]) if values[index] else None,
        })
    early, late = summaries
    growth = None
    if early["edge_coverage"] and late["edge_coverage"]:
        growth = late["median_rss_bytes"] - early["median_rss_bytes"]
    return {"early": early, "late": late, "sampled_median_growth_bytes": growth}


def run_trial(binary, directory, rate, duration_ms, queue, check_rate, workload):
    import psutil

    directory.mkdir()
    args = [str(binary), str(rate), str(duration_ms), "catch-up", str(queue), workload]
    started = time.monotonic()
    timed_out = False
    samples = 0
    peak_rss = None
    memory_samples = []
    last_cpu = None
    timeout = duration_ms / 1000 * 2 + 60
    with (directory / "stdout.txt").open("w") as out, (directory / "stderr.txt").open("w") as err, (directory / "resources.jsonl").open("w") as resource:
        process = subprocess.Popen(args, cwd=ROOT, stdout=out, stderr=err)
        try:
            monitor = psutil.Process(process.pid)
            while process.poll() is None:
                elapsed = time.monotonic() - started
                if elapsed >= timeout:
                    timed_out = True
                    break
                try:
                    memory = monitor.memory_info().rss
                    cpu = monitor.cpu_times()
                    last_cpu = cpu.user + cpu.system
                    peak_rss = max(peak_rss or 0, memory)
                    resource.write(json.dumps({"elapsed_s": elapsed, "rss_bytes": memory,
                                               "cpu_seconds": last_cpu}) + "\n")
                    samples += 1
                    if 300 <= elapsed < 600 or 1500 <= elapsed < 1800:
                        memory_samples.append((elapsed, memory))
                except psutil.NoSuchProcess:
                    break
                time.sleep(0.25)
        except psutil.NoSuchProcess:
            pass
        finally:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=10)
    elapsed = time.monotonic() - started
    metrics = {}
    failures = []
    if timed_out or process.returncode != 0:
        failures.append(f"Process exit {process.returncode}; timeout={timed_out}")
    try:
        metrics = parse_metrics((directory / "stdout.txt").read_text(encoding="utf-8"))
        failures.extend(assess(metrics, rate, duration_ms, queue, check_rate, workload))
    except (ValueError, UnicodeError) as error:
        failures.append(str(error))
    if not samples:
        failures.append("No resource samples")
    report = {
        "command": args, "exit_code": process.returncode, "timeout": timed_out,
        "elapsed_s": elapsed, "resource_samples": samples,
        "sampled_peak_rss_bytes": peak_rss, "last_sampled_cpu_seconds": last_cpu,
        "memory_windows": summarize_memory_windows(memory_samples),
        "metrics": metrics, "failures": failures,
        "diagnostic_pass": not failures, "reference_qualification": False,
    }
    (directory / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--profile", choices=("smoke", "sustained", "burst"), default="smoke")
    args = parser.parse_args()
    import psutil

    if command("git", "status", "--porcelain"):
        parser.error("Use a clean checkout for revision-attributed evidence")
    revision = command("git", "rev-parse", "HEAD")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    target = ROOT / "target" / "dev009-report"
    build = ["cargo", "build", "--locked", "--release", "-p", "canexus-core",
             "--features", "publication-benchmark", "--example", "capture_trace_latency",
             "--target-dir", str(target)]
    with (output / "build.log").open("w") as log:
        subprocess.run(build, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT,
                       check=True, timeout=1800)
    binary = target / "release" / "examples" / ("capture_trace_latency.exe" if os.name == "nt" else "capture_trace_latency")
    manifest = {
        "schema_version": 1, "scope": "headless diagnostic, not reference qualification",
        "started_utc": datetime.now(timezone.utc).isoformat(),
        "revision": revision, "profile": args.profile, "build": build,
        "rustc": command("rustc", "-vV"), "cargo": command("cargo", "--version"),
        "platform": platform.platform(), "machine": platform.machine(),
        "processor": platform.processor(), "logical_cpus": psutil.cpu_count(),
        "physical_cpus": psutil.cpu_count(logical=False), "ram_bytes": psutil.virtual_memory().total,
        "python": platform.python_version(), "psutil": psutil.__version__,
        "binary_sha256": sha256(binary), "cargo_lock_sha256": sha256(ROOT / "Cargo.lock"),
        "fixture_source_sha256": sha256(ROOT / "crates/canexus-core/examples/capture_trace_latency.rs"),
        "sampling_interval_s": 0.25,
        "limitations": ["sampled main-process RSS/working set, not OS lifetime peak",
                        "CPU samples exclude unsampled tail and child processes",
                        "no GUI, recording, script or hardware; nominal pacing may slip"],
    }
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    if args.profile == "smoke":
        profiles = [(1, 3000, False, "reference"), (5000, 1000, False, "reference"),
                    (5000, 1500, False, "burst")]
    else:
        workload = "burst" if args.profile == "burst" else "reference"
        profiles = [(50000, 1800000, True, workload)] * 3
    reports = []
    for index, (rate, duration, check_rate, workload) in enumerate(profiles, 1):
        reports.append(run_trial(binary, output / f"trial-{index}", rate, duration,
                                 256, check_rate, workload))
    passed = all(report["diagnostic_pass"] for report in reports)
    (output / "summary.json").write_text(json.dumps({"diagnostic_pass": passed,
        "reference_qualification": False, "trials": len(reports)}, indent=2) + "\n", encoding="utf-8")
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
