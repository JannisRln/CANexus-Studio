"""Direct ABI smoke tests for binaries built outside the Rust workspace."""
import ctypes as C
from pathlib import Path
import struct
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import build


class Examples(unittest.TestCase):
    def load(self, root, name):
        path = build.build(name, root / name)
        target, suffix = build.target()
        lib = C.CDLL(str(path / ("plugin-" + target + suffix)))
        lib.cx_plugin_abi_version.restype = C.c_uint32
        lib.cx_plugin_descriptor.argtypes = [C.c_void_p, C.c_uint32, C.POINTER(C.c_uint32)]
        lib.cx_plugin_create.argtypes = [C.POINTER(C.c_uint64)]
        lib.cx_plugin_destroy.argtypes = [C.c_uint64]
        lib.cx_plugin_capture.argtypes = [C.c_uint64, C.c_void_p, C.c_uint32]
        for symbol in ("cx_plugin_descriptor", "cx_plugin_create", "cx_plugin_destroy",
                       "cx_plugin_capture"):
            getattr(lib, symbol).restype = C.c_uint32
        if name != "fault-symbol":
            lib.cx_plugin_invoke.argtypes = [
                C.c_uint64, C.c_void_p, C.c_uint32, C.c_void_p, C.c_uint32,
                C.c_void_p, C.c_uint32, C.POINTER(C.c_uint32)]
            lib.cx_plugin_invoke.restype = C.c_uint32
        return lib

    def invoke(self, lib, handle, action, request=b"", capacity=4096):
        result = C.create_string_buffer(capacity)
        written = C.c_uint32()
        status = lib.cx_plugin_invoke(handle, action, len(action), request,
                                      len(request), result, capacity, C.byref(written))
        return status, written.value, result.raw[:written.value]

    def test_examples(self):
        # Windows locks loaded DLLs until process exit. Do not fail cleanup
        # on that platform; CI removes the temporary directory after the job.
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as temp:
            root = Path(temp)
            for name in build.EXAMPLES:
                with self.subTest(name=name):
                    lib = self.load(root, name)
                    self.assertEqual(lib.cx_plugin_abi_version(), build.EXAMPLES[name][3])
                    expected = build.descriptor(build.metadata(name))
                    output = C.create_string_buffer(len(expected))
                    n = C.c_uint32()
                    self.assertEqual(lib.cx_plugin_descriptor(output, len(expected), C.byref(n)), 0)
                    self.assertEqual(output.raw[:n.value], expected)
                    if name == "fault-symbol":
                        with self.assertRaises(AttributeError):
                            lib.cx_plugin_invoke
                        continue
                    a, b = C.c_uint64(), C.c_uint64()
                    self.assertEqual(lib.cx_plugin_create(C.byref(a)), 0)
                    self.assertEqual(lib.cx_plugin_create(C.byref(b)), 0)
                    self.assertNotEqual(a.value, b.value)
                    if name == "protocol":
                        header = struct.pack("<4sB3x3Q4I9Q", b"CXB2", 1, 1, 1, 1,
                                             1, 0, 1, 0, *([0] * 9))
                        record = struct.pack("<QI4B4Q2I4B", 1, 1, 0, 2, 0, 0,
                                             1, 1, 1, 1, 1, 0x123, 0, 1, 0, 0)
                        chunk = header + record + b"\x2a"
                        self.assertEqual(lib.cx_plugin_capture(a, chunk[:-1], len(chunk)-1), 1)
                        self.assertEqual(lib.cx_plugin_capture(a, chunk, len(chunk)), 0)
                        self.assertEqual(self.invoke(lib, a, b"sample.read")[2],
                                         struct.pack("<QB", 1, 42))
                        self.assertEqual(self.invoke(lib, b, b"sample.read")[2], bytes(9))
                    elif name == "panel":
                        import json
                        status, _, reply = self.invoke(lib, a, b"panel.describe")
                        self.assertEqual(status, 0)
                        self.assertEqual(len(json.loads(reply)["panels"]), 2)
                    elif name == "trace-view":
                        import json
                        status, _, reply = self.invoke(lib, a, b"trace_view.describe")
                        self.assertEqual(status, 0)
                        view = json.loads(reply)["views"][0]
                        self.assertEqual(view["id"], "checksum")
                        frames = [(0x123, bytes([0xB0, 0x04, 0xB4])),
                                  (0x200, b"\x01\x02\x04"), (0x123, b"")]
                        chunk = struct.pack("<4sB3x3Q4I9Q", b"CXB2", 1, 0, 0, 0,
                                            len(frames), 0, len(frames), 0, *([0] * 9))
                        for sequence, (can_id, data) in enumerate(frames):
                            chunk += struct.pack(
                                "<QI4B4Q2I4B", sequence, 1, 0, 2, 0, 0, 1, 1, 1, 1,
                                len(data), can_id, 0, len(data), 0, 0) + data
                        request = struct.pack("<H", 8) + b"checksum" + chunk
                        status, _, reply = self.invoke(lib, a, b"trace_view.rows", request)
                        self.assertEqual(status, 0)
                        self.assertEqual(json.loads(reply)["rows"], [
                            ["OK", 12.0], [{"invalid": "expected 03"}, None], [None, None]])
                        for bad in (request[:-1], request[:5], b"",
                                    struct.pack("<H", 5) + b"other" + chunk):
                            self.assertEqual(self.invoke(lib, a, b"trace_view.rows", bad)[0], 1)
                        self.assertEqual(
                            self.invoke(lib, a, b"trace_view.rows", request, capacity=20)[:2], (2, 0))
                    elif name == "trace-observer":
                        import json
                        status, _, reply = self.invoke(lib, a, b"trace_observer.describe")
                        self.assertEqual(status, 0)
                        self.assertEqual(json.loads(reply)["title"], "SDK commands")

                        def observe(handle, restart, frames, **options):
                            chunk = struct.pack("<4sB3x3Q4I9Q", b"CXB2", 1, 0, 0, 0,
                                                len(frames), 0, len(frames), 0, *([0] * 9))
                            for sequence, (can_id, data) in enumerate(frames):
                                chunk += struct.pack(
                                    "<QI4B4Q2I4B", sequence, 1, 0, 2, 0, 0, 1, 1, 1, 1,
                                    len(data), can_id, 0, len(data), 0, 0) + data
                            return self.invoke(lib, handle, b"trace_observer.observe",
                                               struct.pack("<I", restart) + chunk, **options)

                        def results(handle, restart, frames):
                            status, _, reply = observe(handle, restart, frames)
                            self.assertEqual(status, 0)
                            return [(one["index"], one["name"], one.get("status"))
                                    for one in json.loads(reply)["frames"]]

                        command, good, bad = ((0x240, b"\x11"), (0x241, b"\x00\x11"),
                                              (0x241, b"\x07\x11"))
                        self.assertEqual(
                            results(a, 1, [(0x100, b""), command, good, good, command, bad]),
                            [(1, "Command 11", None), (2, "Answer 11", "good"),
                             (3, "Answer 11", "caution"), (4, "Command 11", None),
                             (5, "Answer 11", "bad")])
                        # The command is remembered until the stream is interrupted.
                        results(a, 0, [command])
                        self.assertEqual(results(b, 0, [good])[0][2], "caution")
                        self.assertEqual(results(a, 0, [good])[0][2], "good")
                        results(a, 0, [command])
                        self.assertEqual(results(a, 1, [good])[0][2], "caution")
                        self.assertEqual(observe(a, 2, [good])[0], 1)
                        self.assertEqual(observe(a, 0, [good] * 65)[0], 1)
                        self.assertEqual(observe(a, 0, [good], capacity=20)[:2], (2, 0))
                    elif name == "format":
                        status, _, encoded = self.invoke(lib, a, b"format.encode", b"test")
                        self.assertEqual(status, 0)
                        self.assertEqual(self.invoke(lib, a, b"format.decode", encoded)[2], b"test")
                    elif name == "fault-length":
                        self.assertEqual(self.invoke(lib, a, b"fault.length", capacity=1)[:2], (0, 2))
                    self.assertEqual(lib.cx_plugin_destroy(a), 0)
                    self.assertEqual(lib.cx_plugin_destroy(a), 3)
                    self.assertEqual(self.invoke(lib, a, b"unknown")[0], 3)
                    self.assertEqual(lib.cx_plugin_destroy(b), 0)
