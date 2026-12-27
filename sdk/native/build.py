"""Build standalone experimental native examples and package exact artifact bytes."""
import argparse
import hashlib
import json
import platform
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent
KINDS = {"protocol": 1, "transport": 2, "format": 3, "panel": 4, "automation": 5}
EXAMPLES = {
    "protocol": ("protocol", True, [("sample.read", "Read sample", 0, 9)], 2),
    "measurement": ("protocol", False, [
        ("measurement.discover", "Discover passive measurements", 0, 65536),
        ("measurement.start", "Start virtual measurement", 8, 1),
        ("measurement.poll", "Poll bounded samples", 2, 8214),
        ("measurement.cancel", "Cancel virtual measurement", 8, 1)], 1),
    "panel": ("panel", False, [("panel.describe", "Describe panels", 0, 4096)], 1),
    "trace-view": ("panel", True, [
        ("trace_view.describe", "Describe Trace Views", 0, 4096),
        ("trace_view.rows", "Compute Trace columns", 8192, 65536)], 2),
    "trace-observer": ("panel", True, [
        ("trace_observer.describe", "Describe Trace observer", 0, 4096),
        ("trace_observer.observe", "Explain Trace frames", 8192, 65536)], 2),
    "format": ("format", False, [
        ("format.encode", "Encode bytes", 4096, 4096),
        ("format.decode", "Decode bytes", 4096, 4096)], 1),
    "fault-length": ("automation", False, [("fault.length", "Bad length", 0, 1)], 1),
    "fault-version": ("automation", False, [("fault.length", "Bad length", 0, 1)], 999),
    "fault-symbol": ("automation", False, [("fault.length", "Bad length", 0, 1)], 1),
}


def string(value):
    data = value.encode("utf-8")
    return struct.pack("<H", len(data)) + data


def metadata(example):
    kind, capture, actions, _ = EXAMPLES[example]
    return {
        "schema_version": 2, "id": "org.canexus.sdk." + example,
        "version": [0, 1, 0], "host_contract": 2, "kind": kind,
        "capabilities": {"discover_capture": False, "read_capture_health": False,
                         "receive_capture": capture},
        "actions": [dict(id=i, title=t, max_request_bytes=q, max_reply_bytes=r)
                    for i, t, q, r in actions],
    }


def descriptor(manifest):
    caps = manifest["capabilities"]
    flags = sum(int(caps[key]) << i for i, key in enumerate(
        ("discover_capture", "read_capture_health", "receive_capture")))
    result = string(manifest["id"]) + struct.pack(
        "<4HBBH", *manifest["version"], manifest["host_contract"],
        KINDS[manifest["kind"]], flags, len(manifest["actions"]))
    for action in manifest["actions"]:
        result += string(action["id"]) + string(action["title"])
        result += struct.pack("<II", action["max_request_bytes"], action["max_reply_bytes"])
    return result


def target():
    os_name = platform.system().lower()
    arch = {"amd64": "x86_64", "x86_64": "x86_64",
            "arm64": "aarch64", "aarch64": "aarch64"}.get(platform.machine().lower())
    if os_name not in ("linux", "windows") or arch is None:
        raise ValueError("Unsupported native target")
    return os_name + "-" + arch, ".dll" if os_name == "windows" else ".so"


def build(example, destination):
    destination = Path(destination).resolve()
    if destination.exists():
        raise FileExistsError(destination)
    manifest = metadata(example)
    target_name, suffix = target()
    with tempfile.TemporaryDirectory() as work:
        work = Path(work)
        encoded = ", ".join(str(byte) for byte in descriptor(manifest))
        defines = "#define CX_EXAMPLE_ABI %du\n#define CX_EXAMPLE_KIND %d\n" % (
            EXAMPLES[example][3], KINDS[manifest["kind"]])
        if example == "measurement":
            defines += "#define CX_EXAMPLE_MEASUREMENT 1\n"
        if example == "trace-view":
            defines += "#define CX_EXAMPLE_TRACE 1\n"
        if example == "trace-observer":
            defines += "#define CX_EXAMPLE_OBSERVER 1\n"
        if example == "fault-symbol":
            defines += "#define CX_OMIT_INVOKE 1\n"
        (work / "descriptor.h").write_text(
            defines + "static const uint8_t cx_descriptor_bytes[] = {" + encoded + "};\n",
            encoding="ascii")
        subprocess.run(["cmake", "-S", str(ROOT), "-B", str(work / "build"),
                        "-DCX_GENERATED=" + str(work), "-DCX_OUTPUT=" + str(work)],
                       check=True)
        subprocess.run(["cmake", "--build", str(work / "build"), "--config", "Release"],
                       check=True)
        binary = work / ("plugin" + suffix)
        payload = binary.read_bytes()
        if not 0 < len(payload) <= 64 * 1024 * 1024:
            raise ValueError("Artifact size outside host limits")
        manifest["artifacts"] = [dict(target=target_name, size=len(payload),
                                      sha256=hashlib.sha256(payload).hexdigest())]
        destination.mkdir(parents=True, exist_ok=False)
        shutil.copyfile(binary, destination / ("plugin-" + target_name + suffix))
        (destination / "plugin.json").write_text(
            json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    return destination


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("example", choices=EXAMPLES)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    print(build(args.example, args.destination))
