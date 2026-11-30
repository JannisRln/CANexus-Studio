"""Compare a staged package tree with its installed or extracted payload."""

import argparse
import hashlib
import json
from pathlib import Path
import sys


def files(root: Path) -> dict[str, Path]:
    return {
        path.relative_to(root).as_posix(): path
        for path in root.rglob("*")
        if path.is_file()
    }


def digest(path: Path) -> tuple[int, str]:
    hasher = hashlib.sha256()
    size = 0
    with path.open("rb") as source:
        while chunk := source.read(1024 * 1024):
            size += len(chunk)
            hasher.update(chunk)
    return size, hasher.hexdigest()


def verify(
    staged_root: Path, installed_root: Path
) -> tuple[list[str], list[dict[str, object]], list[dict[str, object]]]:
    staged = files(staged_root)
    installed = files(installed_root)
    errors: list[str] = []
    verified: list[dict[str, object]] = []
    extras: list[dict[str, object]] = []

    for relative in sorted(staged):
        installed_path = installed.get(relative)
        if installed_path is None:
            errors.append(f"missing installed file: {relative}")
            continue
        staged_size, staged_hash = digest(staged[relative])
        installed_size, installed_hash = digest(installed_path)
        if (staged_size, staged_hash) != (installed_size, installed_hash):
            errors.append(f"installed file differs from staged file: {relative}")
            continue
        verified.append({"path": relative, "size": staged_size, "sha256": staged_hash})

    for relative in sorted(installed.keys() - staged.keys()):
        size, sha256 = digest(installed[relative])
        extras.append({"path": relative, "size": size, "sha256": sha256})

    return errors, verified, extras


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("staged", type=Path, help="package input staging directory")
    parser.add_argument("installed", type=Path, help="installed or extracted package directory")
    parser.add_argument(
        "--json", action="store_true", help="write the sorted payload comparison as JSON"
    )
    args = parser.parse_args()

    for name, root in (("staged", args.staged), ("installed", args.installed)):
        if not root.is_dir():
            print(f"{name} directory does not exist: {root}", file=sys.stderr)
            return 2

    if not files(args.staged):
        print(f"staged directory contains no regular files: {args.staged}", file=sys.stderr)
        return 2

    errors, verified, extras = verify(args.staged, args.installed)
    if errors:
        for error in errors:
            print(error, file=sys.stderr)
    if args.json:
        print(
            json.dumps(
                {
                    "ok": not errors,
                    "verified_file_count": len(verified),
                    "verified_files": verified,
                    "extras": extras,
                    "errors": errors,
                },
                indent=2,
            )
        )
    else:
        print(f"Verified staged files: {len(verified)}")
        print(f"Installer-added files: {len(extras)}")
        if errors:
            for extra in extras:
                print(f"extra file: {extra['path']} sha256={extra['sha256']} size={extra['size']}")
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
