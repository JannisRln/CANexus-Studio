"""Read the build identity from the actual executable; refuse mismatched packages."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib

APP = Path(__file__).resolve().parents[1]


def validate_identity(info, base, expected):
    if not isinstance(info, dict) or info.get("name") != "CANexus Studio":
        raise ValueError("Not a CANexus Studio build identity")
    version = info.get("version")
    if not isinstance(version, str) or not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){3}", version):
        raise ValueError("Expected MAJOR.MINOR.PATCH.BUILD")
    *release, build = version.split(".")
    if ".".join(release) != base or info.get("build") != build:
        raise ValueError("Binary version does not match Cargo release or build number")
    channel = info.get("channel")
    if channel not in ("main-ci", "validation", "local") or (build != "0") != (channel == "main-ci"):
        raise ValueError("Invalid build channel or number")
    commit = info.get("commit")
    if not isinstance(commit, str) or not (
        (channel == "local" and commit == "unknown") or re.fullmatch(r"[a-f0-9]{40}", commit)
    ):
        raise ValueError("Invalid embedded Git commit")
    for field, variable in (
        ("build", "CANEXUS_BUILD_NUMBER"),
        ("channel", "CANEXUS_BUILD_CHANNEL"),
        ("commit", "CANEXUS_BUILD_COMMIT"),
    ):
        if variable in expected and info.get(field) != expected[variable]:
            raise ValueError(f"Binary {field} does not match {variable}")
    return version


def read_identity(binary):
    base = tomllib.loads((APP / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    binary = Path(binary).resolve()
    info = json.loads(subprocess.check_output([str(binary), "--build-info"], text=True, timeout=15))
    version = validate_identity(info, base, os.environ)
    reported = subprocess.check_output([str(binary), "--version"], text=True, timeout=15).strip()
    if reported != f"CANexus Studio {version}":
        raise ValueError("--version and --build-info disagree")
    return info


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    print(read_identity(args.binary)["version"])
