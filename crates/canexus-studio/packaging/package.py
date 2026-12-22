"""Stage a release binary and its notices, then build the native package."""
import argparse
from collections import Counter
import hashlib
import json
import shutil
import struct
import subprocess
from build_identity import read_identity
from pathlib import Path

APP = Path(__file__).resolve().parents[1]
REPO = APP.parents[1]
ICONS = APP / "assets" / "icon"

# These registry releases omit their upstream license files. The notice
# directory names are shared across packages from the same source revision.
UPSTREAM_NOTICE_DIRS = {
    "accesskit-0.25.2": "accesskit",
    "accesskit_atspi_common-0.21.1": "accesskit",
    "accesskit_consumer-0.39.2": "accesskit",
    "accesskit_unix-0.24.1": "accesskit",
    "accesskit_windows-0.35.2": "accesskit",
    "accesskit_winit-0.34.2": "accesskit",
    "clipboard-win-5.4.3": "clipboard-win",
    "gl_generator-0.14.0": "gl_generator",
    "khronos_api-3.1.0": "khronos_api",
    "profiling-1.0.18": "profiling",
}


def notices(destination, target):
    raw = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target],
        cwd=APP,
    )
    metadata = json.loads(raw)
    active = {node["id"] for node in metadata["resolve"]["nodes"]}
    packages = [package for package in metadata["packages"]
                if package["id"] in active and package["source"]]
    counts = Counter((package["name"], package["version"]) for package in packages)
    lines = ["CANexus Studio third-party license notices", ""]
    staged_names = set()
    for package in sorted(packages, key=lambda item: (item["name"], item["version"], item["source"])):
        name = f"{package['name']}-{package['version']}"
        # Different Git revisions can publish the same crate name and version.
        # Keep the existing directory names for unambiguous packages, but never
        # let one Cargo source identity overwrite another's notices.
        directory = name
        if counts[(package["name"], package["version"])] > 1:
            source_digest = hashlib.sha256(package["source"].encode("utf-8")).hexdigest()
            directory = f"{name}--source-{source_digest[:16]}"
        if directory.casefold() in staged_names:
            raise ValueError(f"colliding license directory: {directory}")
        staged_names.add(directory.casefold())
        root = Path(package["manifest_path"]).parent
        files = {p for p in root.iterdir() if p.is_file() and
                 p.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "ATTRIBUTION"))}
        if package["source"].startswith("git+"):
            checkout = next((directory for directory in (root, *root.parents)
                             if (directory / ".git").exists()), root)
            files.update(p for p in checkout.iterdir() if p.is_file() and
                         p.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "ATTRIBUTION")))
        if package["license_file"]:
            files.add(root / package["license_file"])
        if package["name"] == "epaint_default_fonts":
            files.update((root / "fonts").glob("*.txt"))
        upstream_dir = UPSTREAM_NOTICE_DIRS.get(name)
        if upstream_dir and package["source"] == "registry+https://github.com/rust-lang/crates.io-index":
            upstream_root = APP / "packaging" / "upstream-notices" / upstream_dir
            files.update(p for p in upstream_root.iterdir() if p.is_file())
        license_text = package["license"] or ("See included license file" if files else "Undeclared")
        notice_location = f"licenses/{directory}" if files else "No notice files located; review required"
        lines.append(f"{name}: {license_text}")
        lines.append(f"  Source: {package['source']}")
        lines.append(f"  Notices: {notice_location}")
        for file in sorted(files):
            origin = "package" if file.parent == root else ("fonts" if file.parent.name == "fonts" else "upstream")
            target_dir = destination / "licenses" / directory / origin
            target_dir.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(file, target_dir / file.name)
    (destination / "THIRD-PARTY.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    shutil.copyfile(REPO / "LICENSE", destination / "LICENSE.txt")


def require_embedded_icon(binary):
    """Fail when the executable lacks an image of the application icon."""
    icon = (ICONS / "canexus-studio.ico").read_bytes()
    payload = Path(binary).read_bytes()
    for index in range(int.from_bytes(icon[4:6], "little")):
        size, offset = struct.unpack_from("<II", icon, 6 + 16 * index + 8)
        if icon[offset:offset + size] not in payload:
            raise ValueError(f"application icon image {index} is not embedded in {binary}")


def linux(binary, output, version):
    staging = output / "linux-stage"
    control = staging / "DEBIAN"
    docs = staging / "usr/share/doc/canexus-studio"
    desktop = staging / "usr/share/applications"
    icons = staging / "usr/share/icons/hicolor/scalable/apps"
    bin_dir = staging / "usr/bin"
    for directory in (control, docs, desktop, icons, bin_dir):
        directory.mkdir(parents=True)
    installed = bin_dir / "canexus-studio"
    shutil.copyfile(binary, installed)
    shutil.copyfile(ICONS / "canexus-studio.svg", icons / "canexus-studio.svg")
    notices(docs, "x86_64-unknown-linux-gnu")
    (control / "control").write_text(
        "Package: canexus-studio\n"
        f"Version: {version}\n"
        "Section: utils\nPriority: optional\nArchitecture: amd64\n"
        "Maintainer: CANexus Studio contributors\n"
        "Depends: libc6 (>= 2.39), libgcc-s1, libegl1, libgl1, libgl1-mesa-dri, libx11-6, "
        "libx11-xcb1, libxcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0, "
        "libwayland-client0\n"
        "Description: CANexus Studio virtual CAN and CAN FD analyzer\n", encoding="utf-8",
    )
    (desktop / "canexus-studio.desktop").write_text(
        "[Desktop Entry]\nType=Application\nName=CANexus Studio\n"
        "Exec=canexus-studio\nIcon=canexus-studio\nStartupWMClass=canexus-studio\nTerminal=false\nCategories=Development;Engineering;\n", encoding="utf-8",
    )
    # Archive modes must make the application and notices readable after a
    # root-owned install, even when the builder uses a private umask.
    staging.chmod(0o755)
    for entry in staging.rglob("*"):
        entry.chmod(0o755 if entry.is_dir() or entry == installed else 0o644)
    subprocess.run(
        ["dpkg-deb", "--root-owner-group", "--build", str(staging),
         str(output / f"CANexus-Studio-{version}-linux-amd64.deb")], check=True,
    )


def windows(binary, output, iscc, version):
    require_embedded_icon(binary)
    staging = output / "windows-stage"
    staging.mkdir()
    shutil.copyfile(binary, staging / "canexus-studio.exe")
    notices(staging, "x86_64-pc-windows-msvc")
    subprocess.run(
        [iscc, f"/DAppVersion={version}", f"/DStage={staging}", f"/O{output}",
         str(APP / "packaging/windows.iss")], check=True,
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("platform", choices=["linux", "windows"])
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--iscc", default="ISCC.exe")
    args = parser.parse_args()
    version = read_identity(args.binary)["version"]
    args.output.mkdir(exist_ok=True, parents=True)
    if args.platform == "linux":
        linux(args.binary.resolve(), args.output.resolve(), version)
    else:
        windows(args.binary.resolve(), args.output.resolve(), args.iscc, version)
