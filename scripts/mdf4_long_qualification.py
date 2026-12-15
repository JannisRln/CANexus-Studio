"""Independent per-record verification of the native MDF4 qualification fixture.

Uses asammdf (not CANexus) and NumPy, one capped segment at a time.
The binary owns a fresh run directory; this script owns its temporary root.
"""
import argparse
import json
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

import asammdf
import numpy as np
from asammdf import MDF


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def verify_segment(path, first):
    groups = []
    with MDF(path) as mdf:
        for remote, name in ((False, "CAN_DataFrame"), (True, "CAN_RemoteFrame")):
            if name not in mdf.channels_db:
                continue
            signal = mdf.get(name)
            samples = signal.samples
            ns = np.rint(signal.timestamps * 1e9).astype(np.int64)
            check(np.all(ns >= 100) and np.all((ns - 100) % 1000 == 0), f"{path}: time axis")
            ordinals = ((ns - 100) // 1000).astype(np.uint64)
            check(np.all(ordinals[1:] > ordinals[:-1]), f"{path}: group order")
            groups.append(ordinals)
            for start in range(0, len(samples), 16384):
                stop = start + 16384
                k = ordinals[start:stop]
                s = samples[start:stop]
                phase = k % 4
                fields = {
                    "BusChannel": phase + 1,
                    "ID": np.where(k % 2 == 0, k & 0x7ff, 0x10000 | (k & 0xffff)),
                    "IDE": k % 2,
                    "DLC": np.select([phase == 1, phase == 2], [15, 9], default=8),
                    "DataLength": np.select([phase == 1, phase == 2], [64, 12], default=8),
                    "Dir": (k // 4) % 2,
                }
                check(np.all((phase == 3) == remote), f"{path}: group kind")
                if not remote:
                    fields.update(EDL=phase != 0, BRS=phase == 1, ESI=phase == 2)
                for field, expected in fields.items():
                    actual = s[f"{name}.{field}"]
                    if field == "ID":
                        check(np.all((actual >> 31) == fields["IDE"]), f"{path}: extended flag")
                        actual = actual & 0x1fffffff
                    check(np.array_equal(actual, expected), f"{path}: {field} at {start}")
                if not remote:
                    lanes = np.arange(64, dtype=np.uint64)
                    wanted = ((k[:, None] + lanes) & 255).astype(np.uint8)
                    wanted[lanes >= fields["DataLength"][:, None]] = 0
                    check(np.array_equal(s[f"{name}.DataBytes"], wanted), f"{path}: payload at {start}")
            del signal, samples, ns
    check(bool(groups), f"{path}: no frame group")
    merged = np.sort(np.concatenate(groups))
    check(len(merged) > 0, f"{path}: empty segment")
    check(np.array_equal(merged, np.arange(first, first + len(merged), dtype=np.uint64)), f"{path}: gaps or duplicates")
    return len(merged)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--bytes", type=int, required=True)
    parser.add_argument("--segment-bytes", type=int, required=True)
    parser.add_argument("--seeks", type=int, default=128)
    parser.add_argument("--summary", type=Path, required=True)
    parser.add_argument("--temp-root", type=Path, required=True)
    args = parser.parse_args()
    summary = {"ok": False}
    try:
        check(0 < args.bytes <= 16 * 2**30, "invalid target")
        check(2**20 <= args.segment_bytes <= 64 * 2**20, "invalid segment size")
        check(2 <= args.seeks <= 100_000, "invalid seek count")
        free = shutil.disk_usage(args.temp_root).free
        need = args.bytes + 3 * 2**30
        print(f"Free disk: {free / 2**30:.2f} GiB; required: {need / 2**30:.2f} GiB", flush=True)
        check(free >= need, "insufficient disk space")
        with tempfile.TemporaryDirectory(prefix="canexus-mdf4-", dir=args.temp_root) as root:
            work = Path(root) / "run"
            result = subprocess.run(
                [str(args.binary.resolve()), str(work), str(args.bytes), str(args.segment_bytes), str(args.seeks)],
                stdout=subprocess.PIPE, text=True, check=False,
            )
            summary = json.loads(result.stdout)
            check(result.returncode == 0 and summary["ok"], f"Rust qualification failed: {summary.get('error', result.returncode)}")
            summary["ok"] = False
            check(summary["target_bytes"] == args.bytes, "target mismatch")
            check(summary["segment_limit_bytes"] == args.segment_bytes, "segment limit mismatch")
            directory = work / "recording"
            segments = sorted(directory.glob("segment-*.mf4"))
            check(len(segments) == summary["segments"], "segment count")
            count = 0
            total = 0
            started = time.monotonic()
            for index, path in enumerate(segments, start=1):
                check(path.name == f"segment-{index:020}.mf4", "segment order")
                size = path.stat().st_size
                check(size <= args.segment_bytes, "strict rollover exceeded")
                total += size
                count += verify_segment(path, count)
            check(count == summary["records"], "independent record count")
            check(total == summary["recorded_bytes"] and total >= args.bytes, "independent byte count")
            marker = (directory / "mdf4-recording.complete").read_text()
            check(marker == f"canexus-mdf4-recording-v1\nsegments={len(segments)}\nrecorded={count}\nfiltered=0\nbytes={total}\n", "completion marker")
            check(len(list(directory.iterdir())) == len(segments) + 1, "unexpected recording artifacts")
            summary.update(
                ok=True,
                independent_reader=f"asammdf {asammdf.__version__}",
                independent_records=count,
                independent_read_ms=round((time.monotonic() - started) * 1000),
            )
            print(json.dumps(summary, sort_keys=True))
    except Exception as error:
        summary.update(ok=False, error=f"{type(error).__name__}: {error}")
        raise
    finally:
        args.summary.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
