#!/usr/bin/env python3
"""Read the actual direct asynchronous MDF4 recorder output with asammdf."""

import os
import subprocess
import tempfile
from pathlib import Path

from mdf4_interop import read_mdf
from asc_interop import expect


def main() -> None:
    with tempfile.TemporaryDirectory(prefix="canexus-direct-mdf4-") as directory:
        env = os.environ.copy()
        env["CANEXUS_MDF4_LIVE_INTEROP_DIR"] = directory
        subprocess.run(
            [
                "cargo", "test", "--locked", "-p", "canexus-core",
                "--test", "mdf4_recording", "third_party_live_capture",
                "--", "--ignored", "--exact", "--nocapture",
            ],
            env=env, check=True, timeout=300,
        )
        files = list(Path(directory).iterdir())
        expect(len(files) == 1 and files[0].name == "direct-live.mf4",
               f"unexpected intermediate files: {files}")
        actual = read_mdf(files[0])
        expected = [
            # ns, bus, id, IDE, DLC, length, data, Dir, EDL, BRS, ESI, remote
            (100, 6, 0x123, 0, 2, 2, b"\x12\x34", 0, 0, 0, 0, False),
            (725, 7, 0x1ABCDE, 1, 15, 64, b"\xa5" * 64, 0, 1, 1, 0, False),
            (725, 6, 0x456, 0, 8, 8, b"", 1, 0, 0, 0, True),
            (1662, 7, 0, 0, 0, 0, b"", 0, 0, 0, 0, False),
        ]
        fields = ("ns", "bus", "id", "ide", "dlc", "length", "data", "dir",
                  "edl", "brs", "esi", "remote")
        expect(len(actual) == len(expected), f"frame count: {len(actual)}")
        for index, (frame, wanted) in enumerate(zip(actual, expected)):
            got = tuple(frame[key] for key in fields)
            expect(got == wanted, f"frame {index}: {got} vs {wanted}")
        print("PASS: direct asynchronous MDF4 capture, 4 frames verified by asammdf")
        subprocess.run(
            [
                "cargo", "test", "--locked", "-p", "canexus-core",
                "--test", "mdf4_recording", "third_party_rolling_capture",
                "--", "--ignored", "--exact", "--nocapture",
            ],
            env=env, check=True, timeout=300,
        )
        rolling = Path(directory) / "rolling"
        segments = sorted(rolling.glob("segment-*.mf4"))
        expect(len(segments) == 4, f"rolling segment count: {len(segments)}")
        total = 0
        for index, (segment, wanted) in enumerate(zip(segments, expected), start=1):
            expect(segment.name == f"segment-{index:020}.mf4", f"name: {segment}")
            records = read_mdf(segment)
            expect(len(records) == 1, f"records in {segment}: {len(records)}")
            got = tuple(records[0][key] for key in fields)
            expect(got == wanted, f"rolling record {index}: {got} vs {wanted}")
            total += segment.stat().st_size
        marker = rolling / "mdf4-recording.complete"
        expect(marker.read_text() == (
            f"canexus-mdf4-recording-v1\nsegments=4\nrecorded=4\nfiltered=0\nbytes={total}\n"
        ), "rolling completion counters")
        expect(len(list(rolling.iterdir())) == 5, "unexpected rolling artifacts")
        print("PASS: 4 independently readable MDF4 rollover segments verified by asammdf")


if __name__ == "__main__":
    main()
