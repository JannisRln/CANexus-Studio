"""Verify pinned egui font blobs in a built app and staged font notices."""
import argparse
import hashlib
import json
import subprocess
import sys
from pathlib import Path

REQUIRED_FONTS = ("Hack-Regular.ttf", "Ubuntu-Light.ttf", "egui-icons.ttf")
OPTIONAL_FONTS = ("NotoEmoji-Regular.ttf", "emoji-icon-font.ttf")


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path, help="built application executable")
    parser.add_argument("--notices-root", type=Path, required=True,
                        help="packaged licenses directory")
    parser.add_argument("--target", required=True, help="Cargo target triple")
    args = parser.parse_args()

    executable = args.executable.resolve()
    notices_root = args.notices_root.resolve()
    if not executable.is_file():
        parser.error(f"application executable does not exist: {executable}")
    if not notices_root.is_dir():
        parser.error(f"notices directory does not exist: {notices_root}")

    app = Path(__file__).resolve().parents[1]
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1",
         "--filter-platform", args.target], cwd=app, text=True))
    package = next((p for p in metadata["packages"]
                    if p["name"] == "epaint_default_fonts"), None)
    if package is None:
        raise SystemExit("locked Cargo metadata has no epaint_default_fonts package")
    source_fonts = Path(package["manifest_path"]).parent / "fonts"
    notice_dirs = list(notices_root.glob(f"epaint_default_fonts-{package['version']}/fonts"))
    if len(notice_dirs) != 1:
        raise SystemExit(
            f"expected one staged epaint_default_fonts-{package['version']}/fonts notice directory, "
            f"found {len(notice_dirs)} under {notices_root}")
    notice_dir = notice_dirs[0]

    image = executable.read_bytes()
    for name in REQUIRED_FONTS:
        source = source_fonts / name
        if not source.is_file():
            raise SystemExit(f"locked font source is missing: {source}")
        data = source.read_bytes()
        occurrences = image.count(data)
        if occurrences == 0:
            raise SystemExit(f"required upstream font not found in executable: {name}")
        print(f"embedded {name}: exact byte match, {len(data)} bytes, SHA-256 {sha256(data)}")

    notice_files = sorted(source_fonts.glob("*.txt"))
    if not notice_files:
        raise SystemExit(f"locked font source has no text notices: {source_fonts}")
    for source in notice_files:
        staged = notice_dir / source.name
        if not staged.is_file():
            raise SystemExit(f"packaged font notice is missing: {staged}")
        expected = source.read_bytes()
        actual = staged.read_bytes()
        if actual != expected:
            raise SystemExit(f"packaged font notice differs from locked source: {staged}")
        print(f"notice {source.name}: exact byte match, {len(actual)} bytes, SHA-256 {sha256(actual)}")

    for name in OPTIONAL_FONTS:
        data = (source_fonts / name).read_bytes()
        occurrences = image.count(data)
        state = f"present ({occurrences} exact occurrence(s))" if occurrences else "not found"
        print(f"optional {name}: {state}; SHA-256 {sha256(data)}")
    print(f"source package: epaint_default_fonts {package['version']} ({package['source']})")
    print(f"font notices verified: {len(notice_files)}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except subprocess.CalledProcessError as error:
        print(f"cargo metadata failed with exit code {error.returncode}", file=sys.stderr)
        raise SystemExit(error.returncode)
