#!/usr/bin/env python3
"""Read Windows USBPcap captures without sending commands to a device.

The USBPcap header layout is described at:
https://github.com/desowin/usbpcap/blob/master/USBPcapDriver/include/USBPcap.h
(DLT_USBPCAP, link type 249). PCAP and PCAPNG container fields follow their
published specifications. No vendor firmware or CAN payload is printed by
default. Model/firmware interpretation is deliberately outside this parser.
"""

from __future__ import annotations

import argparse
from collections import Counter
import json
from pathlib import Path
import struct
import sys
from typing import BinaryIO, Iterator

USBPCAP = 249
MAX_BLOCK = 16 * 1024 * 1024
USB_HEADER = struct.Struct("<HQIHBHHBBI")
SHB = b"\x0a\x0d\x0d\x0a"
PCAP_ENDIAN = {
    b"\xd4\xc3\xb2\xa1": "<",
    b"\xa1\xb2\xc3\xd4": ">",
    b"\x4d\x3c\xb2\xa1": "<",
    b"\xa1\xb2\x3c\x4d": ">",
}


class CaptureError(ValueError):
    """Malformed, unsupported, or incomplete capture."""


def exact(stream: BinaryIO, size: int) -> bytes:
    data = stream.read(size)
    if len(data) != size:
        raise CaptureError("truncated capture container")
    return data


def bounded_size(size: int, minimum: int, aligned: bool = False) -> None:
    if size < minimum or size > MAX_BLOCK or (aligned and size % 4):
        raise CaptureError(f"invalid capture block length {size}")


def pcap_packets(
    stream: BinaryIO, magic: bytes, section: int, interface: int
) -> Iterator[tuple[int, bytes, int]]:
    if section != 0 or interface != 0:
        raise CaptureError("classic PCAP has only section 0/interface 0")
    endian = PCAP_ENDIAN[magic]
    major, minor, _, _, snaplen, linktype = struct.unpack(
        endian + "HHiiII", exact(stream, 20)
    )
    if (major, minor) != (2, 4) or linktype & 0xFFFF != USBPCAP:
        raise CaptureError("expected classic PCAP v2.4 with USBPcap link type 249")
    bounded_size(snaplen, 1)
    index = 0
    while header := stream.read(16):
        if len(header) != 16:
            raise CaptureError("truncated PCAP record header")
        _, _, captured, original = struct.unpack(endian + "IIII", header)
        if captured > snaplen or captured > original:
            raise CaptureError("invalid PCAP captured/original length")
        bounded_size(captured, 0)
        index += 1
        yield index, exact(stream, captured), original


def pcapng_packets(
    stream: BinaryIO, wanted_section: int, wanted_interface: int
) -> Iterator[tuple[int, bytes, int]]:
    """Read enhanced packet blocks for one explicit USBPcap interface.

    A section resets the byte order and interface namespace. Obsolete or
    simple packet blocks in the selected section are rejected: skipping them
    could silently splice an incomplete endpoint stream.
    """
    prefix = SHB
    endian = None
    section = -1
    interfaces: list[tuple[int, int]] = []
    matched = False
    index = 0
    while prefix:
        if len(prefix) != 4:
            raise CaptureError("truncated PCAPNG block type")
        raw_length = exact(stream, 4)
        if prefix == SHB:
            bom = exact(stream, 4)
            if bom == b"\x4d\x3c\x2b\x1a":
                endian = "<"
            elif bom == b"\x1a\x2b\x3c\x4d":
                endian = ">"
            else:
                raise CaptureError("invalid PCAPNG section byte order")
            length = struct.unpack(endian + "I", raw_length)[0]
            bounded_size(length, 28, aligned=True)
            rest = exact(stream, length - 12)
            if struct.unpack_from(endian + "HH", rest) != (1, 0):
                raise CaptureError("unsupported PCAPNG section version")
            section += 1
            interfaces = []
            if struct.unpack_from(endian + "I", rest, len(rest) - 4)[0] != length:
                raise CaptureError("PCAPNG section length mismatch")
        else:
            if endian is None:
                raise CaptureError("missing PCAPNG section header")
            block_type = struct.unpack(endian + "I", prefix)[0]
            length = struct.unpack(endian + "I", raw_length)[0]
            bounded_size(length, 12, aligned=True)
            rest = exact(stream, length - 8)
            if struct.unpack_from(endian + "I", rest, len(rest) - 4)[0] != length:
                raise CaptureError("PCAPNG block length mismatch")
            body = rest[:-4]
            if block_type == 1:  # Interface Description Block
                if len(body) < 8:
                    raise CaptureError("short PCAPNG interface description")
                linktype, _, snaplen = struct.unpack_from(endian + "HHI", body)
                interfaces.append((linktype, snaplen))
                if section == wanted_section and len(interfaces) - 1 == wanted_interface:
                    if linktype != USBPCAP:
                        raise CaptureError("selected PCAPNG interface is not USBPcap")
                    matched = True
            elif block_type == 6:  # Enhanced Packet Block
                if len(body) < 20:
                    raise CaptureError("short PCAPNG packet header")
                interface, _, _, captured, original = struct.unpack_from(
                    endian + "IIIII", body
                )
                if interface >= len(interfaces):
                    raise CaptureError("unknown PCAPNG packet interface")
                _, snaplen = interfaces[interface]
                if (
                    captured > original
                    or (snaplen and captured > snaplen)
                    or 20 + ((captured + 3) & ~3) > len(body)
                ):
                    raise CaptureError("invalid PCAPNG packet length")
                index += 1
                if section == wanted_section and interface == wanted_interface:
                    yield index, body[20 : 20 + captured], original
            elif block_type in (2, 3) and section == wanted_section:
                raise CaptureError("selected PCAPNG section has unsupported packet blocks")
        prefix = stream.read(4)
    if not matched:
        raise CaptureError("selected PCAPNG section/interface not found")


def packets(
    stream: BinaryIO, section: int, interface: int
) -> Iterator[tuple[int, bytes, int]]:
    magic = exact(stream, 4)
    if magic in PCAP_ENDIAN:
        yield from pcap_packets(stream, magic, section, interface)
    elif magic == SHB:
        yield from pcapng_packets(stream, section, interface)
    else:
        raise CaptureError("expected PCAP or PCAPNG file")


def command_metadata(
    payload: bytes, phase: str, endpoint: int, timing_words: bool = False
) -> dict:
    """Candidate VN1640A header only, not a VN1630 protocol assertion."""
    if endpoint not in (0x01, 0x82) or len(payload) < 16:
        return {}
    if (endpoint == 0x01 and phase != "submit") or (
        endpoint == 0x82 and phase != "complete"
    ):
        return {}
    declared, command, _, status = struct.unpack_from("<IIII", payload)
    if declared != len(payload) or declared % 4:
        return {}
    result = {"candidate_command": f"0x{command:08x}"}
    if endpoint == 0x82:
        result["candidate_device_status"] = f"0x{status:08x}"
    if timing_words and command == 0x30010 and endpoint == 0x01 and len(payload) == 104:
        words = struct.unpack("<26I", payload)
        # Only the reference's nominal timing fields are named. The other
        # words, including potential FD data-phase parameters, are not.
        result["candidate_nominal_timing"] = {
            "channel": words[4],
            "bitrate": words[5],
            "sjw": words[6],
            "tseg1": words[7],
            "tseg2": words[8],
        }
        result["timing_words"] = {
            f"0x{index * 4:02x}": f"0x{word:08x}"
            for index, word in enumerate(words[4:], start=4)
        }
    return result


def analyze(
    stream: BinaryIO,
    report,
    *,
    bus: int,
    address: int,
    section: int = 0,
    interface: int = 0,
    event_endpoint: int | None = None,
    event_output: BinaryIO | None = None,
    timing_words: bool = False,
) -> dict:
    """Emit bounded metadata records and optionally extract one IN endpoint.

    OUT payload belongs to submit; IN payload belongs to completion. Both
    stages are listed, but only the payload-bearing stage is interpreted.
    No packet bytes are put in the JSON report by default. Optional timing
    words are restricted to exact 104-byte candidate configuration requests.
    Extraction preserves packet
    order and rejects truncated or failed selected endpoint completions.
    """
    if (event_endpoint is None) != (event_output is None):
        raise CaptureError("event endpoint and output must be supplied together")
    if event_endpoint is not None and not 0x81 <= event_endpoint <= 0x8F:
        raise CaptureError("event endpoint must be a nonzero USB IN endpoint")
    endpoints: Counter[str] = Counter()
    failed = incomplete = matched = extracted = 0
    for index, packet, original in packets(stream, section, interface):
        if len(packet) < USB_HEADER.size:
            raise CaptureError(f"USBPcap header truncated at packet {index}")
        (
            header_len,
            irp,
            status,
            function,
            info,
            packet_bus,
            packet_address,
            endpoint,
            transfer,
            data_len,
        ) = USB_HEADER.unpack_from(packet)
        if (packet_bus, packet_address) != (bus, address):
            continue
        if transfer != 3:  # bulk only; descriptors/control are not commands
            continue
        if header_len < USB_HEADER.size or header_len > len(packet):
            raise CaptureError(f"invalid USBPcap header length at packet {index}")
        matched += 1
        phase = "complete" if info & 1 else "submit"
        direction_in = bool(endpoint & 0x80)
        carries_data = (direction_in and phase == "complete") or (
            not direction_in and phase == "submit"
        )
        payload = packet[header_len:]
        truncated = len(packet) != original or len(payload) != data_len
        bad_status = phase == "complete" and status != 0
        incomplete += int(truncated)
        failed += int(bad_status)
        endpoint_name = f"0x{endpoint:02x}"
        endpoints[endpoint_name] += 1
        record = {
            "packet": index,
            "irp": f"0x{irp:016x}",
            "endpoint": endpoint_name,
            "phase": phase,
            "urb_function": f"0x{function:04x}",
            "usb_status": f"0x{status:08x}",
            "declared_data_bytes": data_len,
            "captured_data_bytes": len(payload),
            "truncated": truncated,
        }
        if carries_data and not truncated and not bad_status:
            record.update(command_metadata(payload, phase, endpoint, timing_words))
        report(record)
        if endpoint == event_endpoint and phase == "complete":
            if truncated or bad_status:
                raise CaptureError(f"incomplete event stream at packet {index}")
            assert event_output is not None
            event_output.write(payload)
            extracted += len(payload)
    if matched == 0:
        raise CaptureError("no bulk traffic for selected USB location")
    return {
        "bulk_records": matched,
        "endpoint_records": dict(sorted(endpoints.items())),
        "failed_completions": failed,
        "incomplete_records": incomplete,
        "extracted_event_bytes": extracted,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("--bus", required=True, type=int)
    parser.add_argument("--address", required=True, type=int)
    parser.add_argument("--section", type=int, default=0)
    parser.add_argument("--interface", type=int, default=0)
    parser.add_argument("--event-endpoint", type=lambda value: int(value, 0))
    parser.add_argument("--events", type=Path, help="new raw event output file")
    parser.add_argument("--timing-words", action="store_true",
                        help="include raw 0x30010 timing configuration words; review before sharing")
    args = parser.parse_args()
    if not 0 <= args.bus <= 65535 or not 1 <= args.address <= 127:
        parser.error("invalid USB bus/address")
    if args.section < 0 or args.interface < 0:
        parser.error("section/interface must be nonnegative")
    if (args.event_endpoint is None) != (args.events is None):
        parser.error("--events and --event-endpoint must be supplied together")
    created = False
    try:
        with args.capture.open("rb") as stream:
            options = dict(
                bus=args.bus,
                address=args.address,
                section=args.section,
                interface=args.interface,
                event_endpoint=args.event_endpoint,
                timing_words=args.timing_words,
            )
            report = lambda record: print(json.dumps(record, sort_keys=True))
            if args.events is not None:
                with args.events.open("xb") as event_output:
                    created = True
                    summary = analyze(stream, report, event_output=event_output, **options)
                    if summary["extracted_event_bytes"] == 0:
                        raise CaptureError("no event bytes on selected endpoint")
            else:
                summary = analyze(stream, report, **options)
        print(json.dumps(summary, sort_keys=True), file=sys.stderr)
        return 0
    except (OSError, CaptureError) as error:
        if created:
            try:
                args.events.unlink()
            except OSError as cleanup:
                print(f"cannot remove incomplete extraction: {cleanup}", file=sys.stderr)
        print(f"USB capture error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
