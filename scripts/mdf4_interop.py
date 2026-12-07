#!/usr/bin/env python3
"""MDF4 interoperability check of canexus-cli against asammdf (DEV-040).

Direction A (CANexus -> asammdf): a deterministic capture (the frame set of
scripts/asc_interop.py: classic/extended, DLC 0..8, remote, CAN FD with all DLC
codes, BRS/ESI, three channels, Rx/Tx) is converted ASC -> MF4 with
`canexus-cli convert` and the file is opened with `asammdf.MDF`. The
CAN_DataFrame and CAN_RemoteFrame channel groups are read back and every field
is compared. asammdf's own bus-logging decoder (`extract_bus_logging` with a
small DBC) must decode the CANexus frames to the expected signal values. The
bundled virtual PCAPNG capture is converted to MF4 and CSV and cross-checked.

Direction B (asammdf -> CANexus): the same frames are written with asammdf as
bus-logging files (classic, FD and remote channel groups; single data block,
data-list fragments, MDF 4.1 and 4.2) and converted to CSV with
`canexus-cli convert`; every field is compared. A zlib-compressed file (##DZ)
must be rejected with a typed error and leave no output.

Usage: mdf4_interop.py --cli PATH_TO_canexus-cli
Requires asammdf and python-can (see scripts/mdf4-interop-requirements.txt).
"""

import argparse
import csv
import dataclasses
import io
import subprocess
import sys
import tempfile
from pathlib import Path

import numpy as np
from asammdf import MDF, Signal
from asammdf.blocks import v4_constants as v4c
from asammdf.blocks.source_utils import Source
import asammdf

import asc_interop as common
from asc_interop import Case, expect, run_cli

DBC = """VERSION ""

NS_ :

BS_:

BU_: ECU

BO_ 291 Test: 2 ECU
 SG_ A : 0|16@1+ (1,0) [0|65535] "" ECU

"""


REPEATS = 10
# Larger than the base capture's span (a little over one day) and small enough
# that the largest time stays below 10^15 ns, where f64 seconds are exact.
REPEAT_SHIFT_US = 100_000_000_000


def repeated_cases() -> list[Case]:
    base = common.build_cases()
    cases = []
    for rep in range(REPEATS):
        cases.extend(dataclasses.replace(c, ts_us=c.ts_us + rep * REPEAT_SHIFT_US) for c in base)
    return sorted(cases, key=lambda c: c.ts_us)  # stable: same-us neighbours keep their order


def ns_of(ts_us: int) -> int:
    return ts_us * 1000


def read_mdf(path: Path) -> list[dict]:
    """All frames of an MF4 as dicts ordered by (time, group order)."""
    frames = []
    with MDF(path) as mdf:
        for order, name in enumerate(("CAN_DataFrame", "CAN_RemoteFrame")):
            if name not in mdf.channels_db:
                continue
            sig = mdf.get(name)
            s = sig.samples
            for i, t in enumerate(sig.timestamps):
                length = int(s[f"{name}.DataLength"][i])
                frames.append({
                    "ns": round(float(t) * 1e9),
                    "order": order,
                    "bus": int(s[f"{name}.BusChannel"][i]),
                    "id": int(s[f"{name}.ID"][i]) & 0x1FFFFFFF,
                    "ide": int(s[f"{name}.IDE"][i]),
                    "dlc": int(s[f"{name}.DLC"][i]),
                    "length": length,
                    "data": bytes(int(b) for b in s[f"{name}.DataBytes"][i][:length]) if order == 0 else b"",
                    "dir": int(s[f"{name}.Dir"][i]),
                    "edl": int(s[f"{name}.EDL"][i]) if order == 0 else 0,
                    "brs": int(s[f"{name}.BRS"][i]) if order == 0 else 0,
                    "esi": int(s[f"{name}.ESI"][i]) if order == 0 else 0,
                    "remote": order == 1,
                })
    frames.sort(key=lambda f: (f["ns"], f["order"]))
    return frames


def compare_frame(index: int, c: Case, f: dict, label: str) -> None:
    where = f"{label} #{index} ({c}) frame={f}"
    expect(f["ns"] == ns_of(c.ts_us), f"{where}: time")
    expect(f["bus"] == c.channel + 1, f"{where}: BusChannel")
    expect(f["id"] == c.arb_id, f"{where}: ID")
    expect(f["ide"] == int(c.ext), f"{where}: IDE")
    expect(f["remote"] == c.remote, f"{where}: remote")
    expect(f["dlc"] == c.dlc_code, f"{where}: DLC")
    expect(f["length"] == c.length if not c.remote else f["length"] == c.dlc_code, f"{where}: DataLength")
    expect(f["data"] == (b"" if c.remote else c.data), f"{where}: DataBytes")
    expect(f["dir"] == (0 if c.rx else 1), f"{where}: Dir")
    expect(f["edl"] == int(c.fd), f"{where}: EDL")
    expect(f["brs"] == int(c.brs), f"{where}: BRS")
    expect(f["esi"] == int(c.esi), f"{where}: ESI")


def direction_a(cli: str, work: Path, cases: list[Case]) -> None:
    seed = work / "seed.asc"
    seed.write_text(common.seed_asc(cases))
    mf4 = work / "canexus.mf4"
    run_cli(cli, "convert", str(seed), str(mf4))
    frames = read_mdf(mf4)
    expect(len(frames) == len(cases), f"A: {len(frames)} frames read, {len(cases)} expected")
    for i, (c, f) in enumerate(zip(cases, frames)):
        compare_frame(i, c, f, "A")
    print(f"A  CANexus MF4 -> asammdf: {len(cases)} frames verified (data and remote groups)")

    # asammdf's bus-logging decoder must reproduce the signal values.
    dbc = work / "test.dbc"
    dbc.write_text(DBC)
    with MDF(mf4) as mdf:
        decoded = mdf.extract_bus_logging({"CAN": [(str(dbc), 0)]})
    want = [c for c in cases
            if c.arb_id == 0x123 and not c.ext and not c.remote and c.length >= 2]  # classic and FD
    # One output group per bus channel: merge them by time.
    got = []
    for group in range(len(decoded.groups)):
        sig = decoded.get(group=group, index=1)
        expect(sig.name.endswith("A"), f"A: unexpected decoded signal {sig.name}")
        got.extend(zip((round(float(t) * 1e9) for t in sig.timestamps), (int(v) for v in sig.samples)))
    got.sort()
    expect(len(want) > 0 and len(got) == len(want),
           f"A: extract_bus_logging gave {len(got)} values, {len(want)} expected")
    expected = sorted((ns_of(c.ts_us), int.from_bytes(c.data[:2], "little")) for c in want)
    expect(got == expected, f"A: decoded values differ: {got} vs {expected}")
    print(f"A  asammdf extract_bus_logging (DBC) decoded {len(want)} signal values")

    # Real recorder path: bundled virtual PCAPNG capture -> MF4 and CSV.
    pcapng, mf4v, csv_path = work / "v.pcapng", work / "v.mf4", work / "v.csv"
    run_cli(cli, "virtual-record", str(pcapng))
    run_cli(cli, "convert", str(pcapng), str(mf4v))
    run_cli(cli, "convert", str(pcapng), str(csv_path))
    rows = list(csv.DictReader(io.StringIO(csv_path.read_text(), newline="")))
    frames = read_mdf(mf4v)
    expect(rows and len(rows) == len(frames), f"A: virtual capture {len(frames)} vs {len(rows)} rows")
    rows.sort(key=lambda r: round(float(r["time_s"]) * 1e9))
    for i, (row, f) in enumerate(zip(rows, frames)):
        where = f"A virtual #{i}"
        expect(f["ns"] == round(float(row["time_s"]) * 1e9), f"{where}: time")
        expect(f["bus"] == int(row["channel"]), f"{where}: channel")
        expect(f["id"] == int(row["id_hex"], 16), f"{where}: id")
        expect(f["ide"] == int(row["extended"]), f"{where}: ide")
        expect(f["edl"] == (row["format"] == "fd"), f"{where}: edl")
        expect(f["dir"] == (row["dir"] == "Tx"), f"{where}: dir")
        expect(f["remote"] == (row["remote"] == "1"), f"{where}: remote")
        expect(f["brs"] == int(row["brs"]) and f["esi"] == int(row["esi"]), f"{where}: brs/esi")
        if row["remote"] != "1":
            expect(f["data"].hex().upper() == row["data_hex"], f"{where}: data")
    print(f"A  virtual PCAPNG -> MF4 vs CSV via asammdf: {len(rows)} frames verified")


def bus_source() -> Source:
    return Source(name="CAN", path="CAN", comment="", source_type=v4c.SOURCE_BUS, bus_type=v4c.BUS_TYPE_CAN)


def data_signal(cases: list[Case], width: int) -> Signal:
    dtype = np.dtype([
        ("CAN_DataFrame.BusChannel", "u1"), ("CAN_DataFrame.ID", "<u4"), ("CAN_DataFrame.IDE", "u1"),
        ("CAN_DataFrame.DLC", "u1"), ("CAN_DataFrame.DataLength", "u1"),
        ("CAN_DataFrame.DataBytes", "u1", (width,)), ("CAN_DataFrame.Dir", "u1"),
        ("CAN_DataFrame.EDL", "u1"), ("CAN_DataFrame.BRS", "u1"), ("CAN_DataFrame.ESI", "u1"),
    ])
    samples = np.zeros(len(cases), dtype)
    for i, c in enumerate(cases):
        samples[i]["CAN_DataFrame.BusChannel"] = c.channel + 1
        # Classic frames store the extended flag in bit 31 as well (Vector
        # style); FD frames only in IDE: the reader must accept both.
        samples[i]["CAN_DataFrame.ID"] = c.arb_id | (0x80000000 if c.ext and not c.fd else 0)
        samples[i]["CAN_DataFrame.IDE"] = int(c.ext)
        samples[i]["CAN_DataFrame.DLC"] = c.dlc_code
        samples[i]["CAN_DataFrame.DataLength"] = len(c.data)
        samples[i]["CAN_DataFrame.DataBytes"][: len(c.data)] = list(c.data)
        samples[i]["CAN_DataFrame.Dir"] = 0 if c.rx else 1
        samples[i]["CAN_DataFrame.EDL"] = int(c.fd)
        samples[i]["CAN_DataFrame.BRS"] = int(c.brs)
        samples[i]["CAN_DataFrame.ESI"] = int(c.esi)
    stamps = np.array([c.ts_us / 1e6 for c in cases])
    return Signal(samples=samples, timestamps=stamps, name="CAN_DataFrame", source=bus_source())


def remote_signal(cases: list[Case]) -> Signal:
    dtype = np.dtype([
        ("CAN_RemoteFrame.BusChannel", "u1"), ("CAN_RemoteFrame.ID", "<u4"), ("CAN_RemoteFrame.IDE", "u1"),
        ("CAN_RemoteFrame.DLC", "u1"), ("CAN_RemoteFrame.DataLength", "u1"), ("CAN_RemoteFrame.Dir", "u1"),
    ])
    samples = np.zeros(len(cases), dtype)
    for i, c in enumerate(cases):
        samples[i]["CAN_RemoteFrame.BusChannel"] = c.channel + 1
        samples[i]["CAN_RemoteFrame.ID"] = c.arb_id
        samples[i]["CAN_RemoteFrame.IDE"] = int(c.ext)
        samples[i]["CAN_RemoteFrame.DLC"] = c.dlc_code
        samples[i]["CAN_RemoteFrame.DataLength"] = c.dlc_code
        samples[i]["CAN_RemoteFrame.Dir"] = 0 if c.rx else 1
    stamps = np.array([c.ts_us / 1e6 for c in cases])
    return Signal(samples=samples, timestamps=stamps, name="CAN_RemoteFrame", source=bus_source())


def write_asammdf(path: Path, cases: list[Case], version: str, fragment: int, compression: int) -> None:
    mdf = MDF(version=version)
    mdf.configure(write_fragment_size=fragment)
    groups = [
        (data_signal([c for c in cases if not c.fd and not c.remote], 8)),
        (data_signal([c for c in cases if c.fd], 64)),
        (remote_signal([c for c in cases if c.remote])),
    ]
    for signal in groups:
        mdf.append(signal, common_timebase=True)
    for group in mdf.groups:
        group.channel_group.flags = v4c.FLAG_CG_BUS_EVENT | v4c.FLAG_CG_PLAIN_BUS_EVENT
    mdf.save(path, overwrite=True, compression=compression)
    mdf.close()


def block_ids(path: Path) -> set[bytes]:
    data = path.read_bytes()
    return {tag for tag in (b"##DT", b"##DL", b"##DZ", b"##HL") if tag in data}


def direction_b(cli: str, work: Path, cases: list[Case]) -> None:
    variants = [
        ("4.10-single-dt", "4.10", 4 * 1024 * 1024, 0, {b"##DT"}),
        ("4.10-data-list", "4.10", 4096, 0, {b"##DT", b"##DL"}),
        ("4.20-data-list", "4.20", 4096, 0, {b"##DT", b"##DL"}),
    ]
    for name, version, fragment, compression, blocks in variants:
        path = work / f"asammdf-{name}.mf4"
        write_asammdf(path, cases, version, fragment, compression)
        found = block_ids(path)
        expect(blocks <= found and b"##DZ" not in found, f"B {name}: unexpected blocks {found}")
        out = work / f"asammdf-{name}.csv"
        stderr = run_cli(cli, "convert", str(path), str(out))
        rows = list(csv.DictReader(io.StringIO(out.read_text(), newline="")))
        expect(len(rows) == len(cases), f"B {name}: {len(rows)} rows, {len(cases)} expected ({stderr.strip()})")
        expected = cases
        rows.sort(key=lambda r: int(r["time_s"].replace(".", "")))  # exact ns (nine decimals)
        for i, (c, row) in enumerate(zip(expected, rows)):
            where = f"B {name} #{i} ({c}) row={row}"
            expect(row["time_s"] == f"{c.ts_us // 1_000_000}.{c.ts_us % 1_000_000:06d}000", f"{where}: time")
            expect(int(row["channel"]) == c.channel + 1, f"{where}: channel")
            expect(int(row["id_hex"], 16) == c.arb_id, f"{where}: id")
            expect(row["extended"] == str(int(c.ext)), f"{where}: extended")
            expect(row["format"] == ("fd" if c.fd else "classic"), f"{where}: format")
            expect(row["dir"] == ("Rx" if c.rx else "Tx"), f"{where}: dir")
            expect(int(row["dlc"]) == c.dlc_code, f"{where}: dlc")
            expect(int(row["len"]) == c.length, f"{where}: len")
            expect(row["brs"] == str(int(c.brs)), f"{where}: brs")
            expect(row["esi"] == str(int(c.esi)), f"{where}: esi")
            expect(row["remote"] == str(int(c.remote)), f"{where}: remote")
            expect(row["data_hex"] == c.data.hex().upper(), f"{where}: data")
        print(f"B  asammdf {name} -> CANexus CSV: {len(cases)} frames verified")

    # A zlib-compressed file is outside the supported subset: typed error,
    # no output file left behind.
    path = work / "asammdf-compressed.mf4"
    write_asammdf(path, cases, "4.10", 4 * 1024 * 1024, 2)
    expect(b"##DZ" in block_ids(path), "B: compression=2 did not produce ##DZ")
    out = work / "asammdf-compressed.csv"
    result = subprocess.run([cli, "convert", str(path), str(out)], capture_output=True, text=True, timeout=120)
    expect(result.returncode != 0 and "compressed data block (##DZ)" in result.stderr and not out.exists(),
           f"B: compressed MF4 must fail with a typed error: {result.stderr}")
    print("B  asammdf compressed (##DZ) -> CANexus: rejected with a typed error, no output")


def recovery_interop(cli: str, work: Path, cases: list[Case]) -> None:
    """Independent read of a torn native record prefix with stale finish metadata."""
    seed = work / "recovery-seed.asc"
    seed.write_text(common.seed_asc(cases))
    complete = work / "recovery-complete.mf4"
    run_cli(cli, "convert", str(seed), str(complete))
    original = complete.read_bytes()
    # Model interruption after some header backpatches but before clearing
    # unfinalized flags, with a torn final record. The original source is
    # deliberately invalid; the native reader must not silently open it.
    damaged = bytearray(original[:-7])
    damaged[60:62] = (3).to_bytes(2, "little")
    source = work / "interrupted.mf4"
    source.write_bytes(damaged)
    target = work / "salvaged.mf4"
    result = subprocess.run(
        [cli, "recording-inspect-mdf4", str(source)],
        capture_output=True, text=True, timeout=120,
    )
    expect(result.returncode != 0 and "end=Truncated" in result.stdout,
           f"recovery inspect: {result.stdout} {result.stderr}")
    run_cli(cli, "recording-recover-mdf4", str(source), str(target))
    expect(source.read_bytes() == damaged, "recovery: original changed")
    frames = read_mdf(target)
    expected = cases[:-1]
    expect(len(frames) == len(expected),
           f"recovery: {len(frames)} frames, expected {len(expected)}")
    for i, (case, frame) in enumerate(zip(expected, frames)):
        compare_frame(i, case, frame, "recovery")
    result = subprocess.run(
        [cli, "recording-recover-mdf4", str(source), str(target)],
        capture_output=True, text=True, timeout=120,
    )
    expect(result.returncode != 0, "recovery: existing destination replaced")
    print(f"Recovery  native torn MF4 -> asammdf: {len(frames)} frames verified")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--cli", required=True, help="path to the canexus-cli binary")
    args = parser.parse_args()
    print(f"asammdf {asammdf.__version__}")
    cases = repeated_cases()
    with tempfile.TemporaryDirectory(prefix="mdf4-interop-") as tmp:
        work = Path(tmp)
        direction_a(args.cli, work, cases)
        direction_b(args.cli, work, cases)
        recovery_interop(args.cli, work, cases)
    print("PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
