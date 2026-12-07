#!/usr/bin/env python3
"""BLF interoperability check of canexus-cli against python-can (DEV-040).

Direction A: a deterministic capture (repeated until it spans several 128 KiB
containers) is converted with `canexus-cli convert` (ASC -> BLF) and the
CANexus-written BLF is read with `can.BLFReader`; the bundled virtual PCAPNG
capture is converted to BLF and CSV and cross-checked the same way.

Direction B: the same frames are written with `can.BLFWriter` (default
compression, small containers so objects span container boundaries, and stored
containers), converted to CSV with `canexus-cli convert` and compared field by
field.

Usage: blf_interop.py --cli PATH_TO_canexus-cli
Requires python-can (see scripts/asc-interop-requirements.txt, reused).
"""

import argparse
import csv
import dataclasses
import io
import re
import sys
import tempfile
from pathlib import Path

import can

import asc_interop as common
from asc_interop import Case, expect, run_cli

TOLERANCE_S = 1e-7  # BLF written by CANexus carries nanoseconds
REPEATS = 30
REPEAT_SHIFT_US = 2_000_000


def repeated_cases() -> list[common.Case]:
    base = common.build_cases()
    cases = []
    for rep in range(REPEATS):
        cases.extend(dataclasses.replace(c, ts_us=c.ts_us + rep * REPEAT_SHIFT_US) for c in base)
    return cases


def compare_message(index: int, c: Case, m: can.Message, origin_us: int, label: str, tol: float):
    where = f"{label} #{index} ({c})"
    expect(abs(m.timestamp - (c.ts_us - origin_us) / 1e6) <= tol, f"{where}: timestamp {m.timestamp}")
    expect(m.arbitration_id == c.arb_id, f"{where}: id {m.arbitration_id:X}")
    expect(m.is_extended_id == c.ext, f"{where}: is_extended_id")
    expect(m.is_fd == c.fd, f"{where}: is_fd")
    expect(m.channel == c.channel, f"{where}: channel {m.channel}")
    expect(m.is_rx == c.rx, f"{where}: is_rx")
    expect(not m.is_error_frame, f"{where}: error frame")
    expect(m.is_remote_frame == c.remote, f"{where}: is_remote_frame")
    expect(m.bitrate_switch == c.brs, f"{where}: bitrate_switch")
    expect(m.error_state_indicator == c.esi, f"{where}: error_state_indicator")
    if c.fd:
        expect(m.dlc == len(c.data), f"{where}: dlc/len {m.dlc}")  # python-can maps DLC to length
        expect(bytes(m.data) == c.data, f"{where}: data {bytes(m.data).hex()}")
    else:
        expect(m.dlc == c.dlc_code, f"{where}: dlc {m.dlc}")
        if not c.remote:  # python-can pads remote frames with zero bytes
            expect(bytes(m.data) == c.data, f"{where}: data {bytes(m.data).hex()}")


def read_blf(path: Path) -> list[can.Message]:
    with can.BLFReader(path) as reader:
        return list(reader)


def direction_a(cli: str, work: Path, cases: list[Case]) -> None:
    seed = work / "seed.asc"
    seed.write_text(common.seed_asc(cases))
    blf = work / "canexus.blf"
    run_cli(cli, "convert", str(seed), str(blf))
    messages = read_blf(blf)
    expect(len(messages) == len(cases), f"A: {len(messages)} messages read, {len(cases)} expected")
    for i, (c, m) in enumerate(zip(cases, messages)):
        compare_message(i, c, m, 0, "A", TOLERANCE_S)
    # CANexus' own reader must see several containers (objects span them).
    log = run_cli(cli, "convert", str(blf), str(work / "back.csv"))
    containers = int(re.search(r"blf containers=(\d+)", log).group(1))
    expect(containers >= 2, f"A: only {containers} container(s); spanning not exercised")
    print(f"A  CANexus BLF -> python-can: {len(cases)} frames in {containers} containers verified")

    # Real recorder path: bundled virtual PCAPNG capture -> BLF and CSV.
    pcapng, blf, csv_path = work / "v.pcapng", work / "v.blf", work / "v.csv"
    run_cli(cli, "virtual-record", str(pcapng))
    run_cli(cli, "convert", str(pcapng), str(blf))
    run_cli(cli, "convert", str(pcapng), str(csv_path))
    rows = list(csv.DictReader(io.StringIO(csv_path.read_text(), newline="")))
    messages = read_blf(blf)
    expect(rows and len(rows) == len(messages), f"A: virtual capture {len(messages)} vs {len(rows)} rows")
    for i, (row, m) in enumerate(zip(rows, messages)):
        where = f"A virtual #{i}"
        expect(abs(m.timestamp - float(row["time_s"])) <= TOLERANCE_S, f"{where}: time")
        expect(m.channel == int(row["channel"]) - 1, f"{where}: channel")
        expect(m.arbitration_id == int(row["id_hex"], 16), f"{where}: id")
        expect(m.is_extended_id == (row["extended"] == "1"), f"{where}: extended")
        expect(m.is_fd == (row["format"] == "fd"), f"{where}: fd")
        expect(m.is_rx == (row["dir"] == "Rx"), f"{where}: rx")
        expect(m.is_remote_frame == (row["remote"] == "1"), f"{where}: remote")
        expect(m.bitrate_switch == (row["brs"] == "1"), f"{where}: brs")
        expect(m.error_state_indicator == (row["esi"] == "1"), f"{where}: esi")
        if row["remote"] != "1":
            expect(len(m.data) == int(row["len"]), f"{where}: len")
            expect(m.data.hex().upper() == row["data_hex"], f"{where}: data")
    print(f"A  virtual PCAPNG -> BLF vs CSV via python-can: {len(rows)} frames verified")


def direction_b(cli: str, work: Path, cases: list[Case]) -> None:
    origin_us = cases[0].ts_us
    base_s = 5000.0  # python-can writes times relative to the first message
    variants = {
        "default": {},
        "small-containers": {"max_container_size": 700},
        "stored": {"compression_level": 0, "max_container_size": 1500},
    }
    for name, kwargs in variants.items():
        path = work / f"pycan-{name}.blf"
        with can.BLFWriter(path, **kwargs) as writer:
            for c in cases:
                writer.on_message_received(can.Message(
                    timestamp=base_s + (c.ts_us - origin_us) / 1e6, arbitration_id=c.arb_id,
                    is_extended_id=c.ext, is_fd=c.fd, is_rx=c.rx, channel=c.channel,
                    is_remote_frame=c.remote, bitrate_switch=c.brs, error_state_indicator=c.esi,
                    dlc=len(c.data) if not c.remote else c.dlc_code, data=c.data))
        out = work / f"pycan-{name}.csv"
        stderr = run_cli(cli, "convert", str(path), str(out))
        rows = list(csv.DictReader(io.StringIO(out.read_text(), newline="")))
        expect(len(rows) == len(cases), f"B {name}: {len(rows)} rows, {len(cases)} expected ({stderr.strip()})")
        for i, (c, row) in enumerate(zip(cases, rows)):
            where = f"B {name} #{i} ({c}) row={row}"
            expect(abs(float(row["time_s"]) - (c.ts_us - origin_us) / 1e6) <= 1e-6, f"{where}: time")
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
        print(f"B  python-can BLFWriter ({name}) -> CANexus CSV: {len(cases)} frames verified")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--cli", required=True, help="path to the canexus-cli binary")
    args = parser.parse_args()
    print(f"python-can {can.__version__}")
    with tempfile.TemporaryDirectory(prefix="blf-interop-") as tmp:
        work = Path(tmp)
        direction_a(args.cli, work, repeated_cases())
        direction_b(args.cli, work, common.build_cases())
    print("PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
