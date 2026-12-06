#!/usr/bin/env python3
"""ASC interoperability check of canexus-cli against python-can (DEV-040).

Direction A: a deterministic capture is converted with `canexus-cli convert`
(ASC -> ASC through the CANexus reader and writer, and the bundled virtual
PCAPNG capture -> ASC/CSV) and the ASC output is parsed with `can.ASCReader`.

Direction B: messages are written with `can.ASCWriter`, converted to CSV
(lossless 9-decimal times) with `canexus-cli convert`, and the CSV is compared.

Known format limits are listed in EXCEPTIONS and asserted explicitly: the run
fails if an exception stops occurring, so none can silently rot.

Usage: asc_interop.py --cli PATH_TO_canexus-cli
Requires python-can (see scripts/asc-interop-requirements.txt).
"""

import argparse
import csv
import io
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

import can

FD_LEN = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64]
TOLERANCE_S = 1e-6  # ASC carries microseconds

# Documented, asserted deviations. Each is checked in `check_exceptions`.
EXCEPTIONS = {
    "python-can-fd-len0-is-remote": (
        "python-can's ASCReader treats any CANFD line with data length 0 as a "
        "remote frame (CAN FD has no remote frames); CANexus keeps a normal "
        "zero-length FD data frame. Not a CANexus defect."
    ),
}
seen_exceptions = set()


@dataclass(frozen=True)
class Case:
    """One expected frame; channel is zero-based as in python-can."""

    ts_us: int
    channel: int
    arb_id: int
    ext: bool
    fd: bool
    rx: bool
    dlc_code: int  # wire DLC code
    data: bytes
    remote: bool = False
    brs: bool = False
    esi: bool = False

    @property
    def length(self) -> int:
        return 0 if self.remote else len(self.data)


def pattern(n: int, salt: int) -> bytes:
    return bytes((salt * 31 + i * 7 + 1) & 0xFF for i in range(n))


def build_cases() -> list[Case]:
    cases: list[Case] = []
    t = 1000
    ids_std = [0x000, 0x001, 0x123, 0x555, 0x7FF]
    ids_ext = [0x00000000, 0x18FF0001, 0x1ABCDEF0, 0x1FFFFFFF]

    def add(**kw):
        nonlocal t
        t += 137  # irregular but exactly representable microsecond steps
        cases.append(Case(ts_us=t, **kw))

    for dlc in range(9):
        for k, (ext, ids) in enumerate(((False, ids_std), (True, ids_ext))):
            add(channel=dlc % 3, arb_id=ids[dlc % len(ids)], ext=ext, fd=False,
                rx=(dlc + k) % 2 == 0, dlc_code=dlc, data=pattern(dlc, dlc + k))
    for dlc in (0, 1, 4, 8):
        for ext, arb in ((False, 0x2A0), (True, 0x1CEF00AA)):
            add(channel=1, arb_id=arb, ext=ext, fd=False, rx=dlc % 2 == 0,
                dlc_code=dlc, data=b"", remote=True)
    for code, n in enumerate(FD_LEN):
        for variant in range(4):
            if n == 0 and variant:
                continue
            ext = bool(variant & 1)
            add(channel=(code + variant) % 3,
                arb_id=(ids_ext if ext else ids_std)[code % 4],
                ext=ext, fd=True, rx=(code + variant) % 2 == 1,
                dlc_code=code, data=pattern(n, code + variant),
                brs=variant in (1, 2), esi=variant in (2, 3))
    # Same-microsecond neighbours and a large time value.
    add(channel=0, arb_id=0x100, ext=False, fd=False, rx=True, dlc_code=1, data=b"\x01")
    cases.append(Case(ts_us=cases[-1].ts_us, channel=0, arb_id=0x101, ext=False, fd=False,
                      rx=True, dlc_code=1, data=b"\x02"))
    cases.append(Case(ts_us=86_400_000_000 + 123_456, channel=2, arb_id=0x7FF, ext=False,
                      fd=False, rx=False, dlc_code=2, data=b"\xAA\xBB"))
    return cases


def run_cli(cli: str, *args: str) -> str:
    result = subprocess.run([cli, *args], capture_output=True, text=True, timeout=120)
    if result.returncode != 0:
        raise SystemExit(f"canexus-cli {' '.join(args)} failed:\n{result.stderr}")
    return result.stderr


def hex_bytes(data: bytes) -> str:
    return "".join(f" {b:02X}" for b in data)


def seed_asc(cases: list[Case]) -> str:
    """Hand-written ASC (microsecond times) used as input of the CANexus reader."""
    lines = ["date Thu Jan 01 12:00:00.000 am 1970", "base hex  timestamps absolute",
             "no internal events logged"]
    for c in cases:
        time = f"{c.ts_us // 1_000_000}.{c.ts_us % 1_000_000:06d}"
        direction = "Rx" if c.rx else "Tx"
        ident = f"{c.arb_id:X}{'x' if c.ext else ''}"
        if c.fd:
            lines.append(f"{time} CANFD {c.channel + 1} {direction} {ident} {int(c.brs)} "
                         f"{int(c.esi)} {c.dlc_code:X} {len(c.data)}{hex_bytes(c.data)} 0 0 0 0")
        elif c.remote:
            lines.append(f"{time} {c.channel + 1} {ident} {direction} r {c.dlc_code}")
        else:
            lines.append(f"{time} {c.channel + 1} {ident} {direction} d {c.dlc_code}"
                         f"{hex_bytes(c.data)}")
    return "\n".join(lines) + "\n"


def read_asc(path: Path) -> list[can.Message]:
    # relative_timestamp=True: do not add the epoch of the `date` header line.
    with can.ASCReader(path, relative_timestamp=True) as reader:
        return list(reader)


def fail(msg: str):
    raise SystemExit(f"FAIL: {msg}")


def expect(cond: bool, what: str):
    if not cond:
        fail(what)


def compare_message(index: int, c: Case, m: can.Message, origin_us: int, label: str):
    where = f"{label} #{index} ({c})"
    got_us = m.timestamp * 1e6
    expect(abs(got_us - (c.ts_us - origin_us)) <= TOLERANCE_S * 1e6, f"{where}: timestamp {m.timestamp}")
    expect(m.arbitration_id == c.arb_id, f"{where}: id {m.arbitration_id:X}")
    expect(m.is_extended_id == c.ext, f"{where}: is_extended_id")
    expect(m.is_fd == c.fd, f"{where}: is_fd")
    expect(m.channel == c.channel, f"{where}: channel {m.channel}")
    expect(m.is_rx == c.rx, f"{where}: is_rx")
    expect(not m.is_error_frame, f"{where}: error frame")
    if c.fd:
        expect(m.bitrate_switch == c.brs, f"{where}: bitrate_switch")
        expect(m.error_state_indicator == c.esi, f"{where}: error_state_indicator")
        if len(c.data) == 0:
            # python-can deviation, see EXCEPTIONS.
            expect(m.is_remote_frame, f"{where}: python-can FD len-0 behaviour changed")
            expect(m.dlc == c.dlc_code, f"{where}: dlc")
            seen_exceptions.add("python-can-fd-len0-is-remote")
            return
        expect(not m.is_remote_frame, f"{where}: remote")
        expect(m.dlc == len(c.data), f"{where}: dlc/len {m.dlc}")  # python-can stores the length
        expect(bytes(m.data) == c.data, f"{where}: data {bytes(m.data).hex()}")
    else:
        expect(m.is_remote_frame == c.remote, f"{where}: is_remote_frame")
        expect(not m.bitrate_switch and not m.error_state_indicator, f"{where}: FD flags on classic")
        expect(m.dlc == c.dlc_code, f"{where}: dlc {m.dlc}")
        expect(bytes(m.data) == c.data, f"{where}: data {bytes(m.data).hex()}")


def direction_a(cli: str, work: Path, cases: list[Case]) -> None:
    seed = work / "seed.asc"
    seed.write_text(seed_asc(cases))
    out = work / "canexus.asc"
    run_cli(cli, "convert", str(seed), str(out))
    messages = read_asc(out)
    expect(len(messages) == len(cases), f"A: {len(messages)} messages read, {len(cases)} expected")
    for i, (c, m) in enumerate(zip(cases, messages)):
        compare_message(i, c, m, 0, "A")
    print(f"A  CANexus ASC -> python-can: {len(cases)} frames verified")

    # Real recorder path: bundled virtual PCAPNG capture -> ASC and CSV.
    pcapng, asc, csv_path = work / "v.pcapng", work / "v.asc", work / "v.csv"
    run_cli(cli, "virtual-record", str(pcapng))
    run_cli(cli, "convert", str(pcapng), str(asc))
    run_cli(cli, "convert", str(pcapng), str(csv_path))
    rows = list(csv.DictReader(io.StringIO(csv_path.read_text(), newline="")))
    messages = read_asc(asc)
    expect(rows and len(rows) == len(messages), f"A: virtual capture {len(messages)} vs {len(rows)} rows")
    for i, (row, m) in enumerate(zip(rows, messages)):
        where = f"A virtual #{i}"
        expect(abs(m.timestamp - float(row["time_s"])) <= TOLERANCE_S, f"{where}: time")
        expect(m.channel == int(row["channel"]) - 1, f"{where}: channel")
        expect(m.arbitration_id == int(row["id_hex"], 16), f"{where}: id")
        expect(m.is_extended_id == (row["extended"] == "1"), f"{where}: extended")
        expect(m.is_fd == (row["format"] == "fd"), f"{where}: fd")
        expect(m.is_rx == (row["dir"] == "Rx"), f"{where}: rx")
        if row["format"] == "fd" and row["len"] == "0":
            expect(m.is_remote_frame, f"{where}: python-can FD len-0 behaviour changed")
            seen_exceptions.add("python-can-fd-len0-is-remote")
            continue
        expect(m.is_remote_frame == (row["remote"] == "1"), f"{where}: remote")
        expect(m.bitrate_switch == (row["brs"] == "1"), f"{where}: brs")
        expect(m.error_state_indicator == (row["esi"] == "1"), f"{where}: esi")
        expect(len(m.data) == int(row["len"]), f"{where}: len")
        expect(m.data.hex().upper() == row["data_hex"], f"{where}: data")
    print(f"A  virtual PCAPNG -> ASC vs CSV via python-can: {len(rows)} frames verified")


def direction_b(cli: str, work: Path, cases: list[Case]) -> None:
    path = work / "pycan.asc"
    origin_us = cases[0].ts_us
    base_s = 5000.0  # python-can writes times relative to the first message
    with can.ASCWriter(path) as writer:
        for c in cases:
            writer.on_message_received(can.Message(
                timestamp=base_s + (c.ts_us - origin_us) / 1e6, arbitration_id=c.arb_id,
                is_extended_id=c.ext, is_fd=c.fd, is_rx=c.rx, channel=c.channel,
                is_remote_frame=c.remote, bitrate_switch=c.brs, error_state_indicator=c.esi,
                dlc=len(c.data) if not c.remote else c.dlc_code, data=c.data))
    out = work / "pycan.csv"
    stderr = run_cli(cli, "convert", str(path), str(out))
    rows = list(csv.DictReader(io.StringIO(out.read_text(), newline="")))
    expect(len(rows) == len(cases), f"B: {len(rows)} rows, {len(cases)} expected ({stderr.strip()})")
    for i, (c, row) in enumerate(zip(cases, rows)):
        where = f"B #{i} ({c}) row={row}"
        expect(abs(float(row["time_s"]) - (c.ts_us - origin_us) / 1e6) <= TOLERANCE_S, f"{where}: time")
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
    print(f"B  python-can ASCWriter -> CANexus CSV: {len(cases)} frames verified")


def check_exceptions() -> None:
    missing = set(EXCEPTIONS) - seen_exceptions
    expect(not missing, f"documented exception(s) no longer observed: {sorted(missing)}")
    for name in sorted(seen_exceptions):
        print(f"EXCEPTION {name}: {EXCEPTIONS[name]}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--cli", required=True, help="path to the canexus-cli binary")
    args = parser.parse_args()
    print(f"python-can {can.__version__}")
    cases = build_cases()
    with tempfile.TemporaryDirectory(prefix="asc-interop-") as tmp:
        work = Path(tmp)
        direction_a(args.cli, work, cases)
        direction_b(args.cli, work, cases)
    check_exceptions()
    print("PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
