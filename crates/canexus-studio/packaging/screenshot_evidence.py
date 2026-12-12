"""Bind an existing native X11 preview capture to the exact executable revision."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import struct
import subprocess


def evidence(png, identity, checkout, display, scale, mode, theme):
    """Describe observed evidence separately from requested fixture settings."""
    if not re.fullmatch(r"[0-9a-f]{40}", checkout):
        raise ValueError("Expected a complete checkout SHA")
    if identity.get("commit") != checkout or identity.get("os") != "linux":
        raise ValueError("Captured executable identity does not match Linux checkout")
    if mode not in ("--preview", "--preview-fixed") or theme not in ("light", "dark"):
        raise ValueError("Unsupported native preview fixture")
    if len(display) != 2 or any(value <= 0 for value in display):
        raise ValueError("Invalid X11 display geometry")
    if not math.isfinite(scale) or scale <= 0:
        raise ValueError("Invalid requested X11 scale")
    if (len(png) < 33 or png[:8] != b"\x89PNG\r\n\x1a\n"
            or png[8:16] != b"\x00\x00\x00\rIHDR"):
        raise ValueError("Expected PNG header")
    width, height = struct.unpack(">II", png[16:24])
    if not width or not height:
        raise ValueError("Empty PNG dimensions")
    return {
        "schema_version": 1,
        "evidence_kind": "native_application_window",
        "commit": checkout,
        "build_identity": identity,
        "platform": "linux",
        "window_system": "X11",
        "display_resolution_px": list(display),
        "image_resolution_px": [width, height],
        "image_sha256": hashlib.sha256(png).hexdigest(),
        "requested_dpi_scale": scale,
        "observed_dpi_scale": None,
        "theme": theme,
        "density": None,
        "density_note": "Effective density is not instrumented by this fixture",
        "widget_type": "builtin.trace",
        "widget_state": {
            "mode": "fixed" if mode == "--preview-fixed" else "chronological",
            "capture": "stopped_after_preview_ready",
        },
        "dataset": "standalone_virtual_capture_preview",
        "dataset_determinism": "timed_capture_not_exact_frame_count",
        "test_case": "native-x11-trace-preview",
        "related_requirements": ["REQ-UX-019", "REQ-UX-027"],
        "qualification": "capture_only",
    }


def command(*args):
    return subprocess.check_output(args, text=True).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app")
    parser.add_argument("image", type=Path)
    parser.add_argument("mode", choices=["--preview", "--preview-fixed"])
    parser.add_argument("theme", choices=["light", "dark"])
    args = parser.parse_args()
    result = evidence(
        args.image.read_bytes(),
        json.loads(command(args.app, "--build-info")),
        command("git", "rev-parse", "HEAD"),
        [int(value) for value in command("xdotool", "getdisplaygeometry").split()],
        float(os.environ["WINIT_X11_SCALE_FACTOR"]),
        args.mode,
        args.theme,
    )
    result["image_file"] = args.image.name
    result["ci_run_id"] = os.environ.get("GITHUB_RUN_ID")
    result["ci_run_attempt"] = os.environ.get("GITHUB_RUN_ATTEMPT")
    sidecar = args.image.with_suffix(".json")
    temporary = sidecar.with_suffix(".json.tmp")
    temporary.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    temporary.replace(sidecar)


if __name__ == "__main__":
    main()
