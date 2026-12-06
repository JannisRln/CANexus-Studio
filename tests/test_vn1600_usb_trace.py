"""Synthetic USBPcap files; no device data or firmware."""

import io
import struct
import unittest

from scripts import vn1600_usb_trace as trace


def usb(endpoint, phase, data=b"", *, bus=1, address=7, status=0, declared=None):
    if declared is None:
        declared = len(data)
    return trace.USB_HEADER.pack(
        27, 0x1234, status, 9, phase, bus, address, endpoint, 3, declared
    ) + data


def command(value, status=0):
    return struct.pack("<IIII", 16, value, 0, status)


def pcap(records, endian="<"):
    output = io.BytesIO()
    output.write(struct.pack(endian + "IHHiiII", 0xA1B2C3D4, 2, 4, 0, 0, 65535, 249))
    for record in records:
        original = len(record)
        output.write(struct.pack(endian + "IIII", 0, 0, len(record), original))
        output.write(record)
    output.seek(0)
    return output


def block(block_type, body, endian="<"):
    size = 12 + len(body)
    assert size % 4 == 0
    return struct.pack(endian + "II", block_type, size) + body + struct.pack(endian + "I", size)


def section_header(endian="<"):
    return block(0x0A0D0D0A, struct.pack(endian + "IHHq", 0x1A2B3C4D, 1, 0, -1), endian)


def idb(linktype, endian="<"):
    return block(1, struct.pack(endian + "HHI", linktype, 0, 65535), endian)


def epb(interface, data, endian="<"):
    body = struct.pack(endian + "IIIII", interface, 0, 0, len(data), len(data))
    return block(6, body + data + b"\0" * ((-len(data)) % 4), endian)


class UsbTraceTests(unittest.TestCase):
    def analyze(self, stream, **options):
        records = []
        output = io.BytesIO()
        summary = trace.analyze(
            stream, records.append, bus=1, address=7,
            event_endpoint=0x85, event_output=output, **options
        )
        return records, output.getvalue(), summary

    def test_pcap_directions_filter_and_fragment_order(self):
        packets = [
            usb(0x01, 0, command(0x10041)),
            usb(0x01, 1),
            usb(0x82, 0),
            usb(0x82, 1, command(0x10041, 12)),
            usb(0x85, 0, b"not-in"),
            usb(0x85, 1, b"\x34\x00\x00"),
            usb(0x85, 1, b"ignored", address=8),
            usb(0x85, 1, b"\x04\x00"),
            usb(0x83, 1, b"other-endpoint"),
        ]
        for endian in ("<", ">"):
            records, extracted, summary = self.analyze(pcap(packets, endian))
            self.assertEqual(len(records), 8)
            self.assertEqual(records[0]["candidate_command"], "0x00010041")
            self.assertEqual(records[3]["candidate_device_status"], "0x0000000c")
            self.assertNotIn("candidate_command", records[1])
            self.assertEqual(extracted, b"\x34\x00\x00\x04\x00")
            self.assertEqual(summary["extracted_event_bytes"], 5)
            self.assertEqual(summary["endpoint_records"]["0x85"], 3)
            self.assertEqual(summary["incomplete_records"], 0)

    def test_pcapng_sections_interfaces_and_big_endian(self):
        data = (
            section_header() + idb(249) + epb(0, usb(0x85, 1, b"first"))
            + section_header(">") + idb(1, ">") + idb(249, ">")
            + epb(0, b"\0" * 60, ">")
            + epb(1, usb(0x85, 1, b"selected"), ">")
        )
        records, extracted, _ = self.analyze(io.BytesIO(data), section=1, interface=1)
        self.assertEqual(len(records), 1)
        self.assertEqual(extracted, b"selected")
        with self.assertRaisesRegex(trace.CaptureError, "not USBPcap"):
            self.analyze(io.BytesIO(data), section=1, interface=0)

    def test_failed_or_truncated_event_is_not_concatenated(self):
        for bad in (
            usb(0x85, 1, b"short", declared=10),
            usb(0x85, 1, b"failed", status=0xC0000001),
        ):
            with self.assertRaisesRegex(trace.CaptureError, "incomplete event stream"):
                self.analyze(pcap([usb(0x85, 1, b"ok"), bad]))
        records = []
        summary = trace.analyze(
            pcap([usb(0x85, 1, b"short", declared=10)]),
            records.append, bus=1, address=7,
        )
        self.assertTrue(records[0]["truncated"])
        self.assertEqual(summary["incomplete_records"], 1)

    def test_timing_words_are_opt_in_and_only_from_complete_nominal_requests(self):
        words = [104, 0x30010, 0, 0, 2, 500000, 16, 127, 32] + [0] * 17
        words[10] = 2000000
        timing = struct.pack("<26I", *words)
        firmware = struct.pack("<26I", 104, 0x10040, *([123] * 24))
        records, _, _ = self.analyze(pcap([usb(0x01, 0, timing)]))
        self.assertNotIn("timing_words", records[0])
        records, _, _ = self.analyze(
            pcap([
                usb(0x01, 0, timing),
                usb(0x01, 0, firmware),
                usb(0x01, 0, timing, declared=108),
                usb(0x82, 1, timing),
            ]),
            timing_words=True,
        )
        self.assertEqual(records[0]["candidate_nominal_timing"]["bitrate"], 500000)
        self.assertEqual(records[0]["timing_words"]["0x28"], "0x001e8480")
        for record in records[1:]:
            self.assertNotIn("timing_words", record)

    def test_bad_container_and_absent_location_fail(self):
        with self.assertRaisesRegex(trace.CaptureError, "no bulk traffic"):
            self.analyze(pcap([usb(0x85, 1, b"x", address=8)]))
        broken = pcap([usb(0x85, 1, b"x")]).getvalue()[:-1]
        with self.assertRaisesRegex(trace.CaptureError, "truncated"):
            self.analyze(io.BytesIO(broken))
        ng = section_header() + idb(249) + epb(0, usb(0x85, 1, b"x"))
        broken = ng[:-4] + b"\0" * 4
        with self.assertRaisesRegex(trace.CaptureError, "length mismatch"):
            self.analyze(io.BytesIO(broken))
        with self.assertRaisesRegex(trace.CaptureError, "not found"):
            self.analyze(io.BytesIO(ng), section=3, interface=0)


if __name__ == "__main__":
    unittest.main()
