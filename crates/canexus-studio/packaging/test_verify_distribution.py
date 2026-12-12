"""Focused tests for license staging and installed package tree verification."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from package import notices

SCRIPT = Path(__file__).with_name("verify_distribution.py")


class DistributionVerificationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        root = Path(self.temporary.name)
        self.staged = root / "package input with spaces"
        self.installed = root / "installed app with spaces"
        self.staged.mkdir()
        self.installed.mkdir()

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def write_both(self, relative: str, content: bytes) -> None:
        for root in (self.staged, self.installed):
            path = root / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)

    def run_verifier(self, *options: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SCRIPT), str(self.staged), str(self.installed), *options],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_reports_missing_and_changed_files(self) -> None:
        self.write_both("bin/canexus-studio", b"application")
        (self.installed / "bin/canexus-studio").write_bytes(b"changed executable")
        (self.staged / "share/THIRD-PARTY.txt").parent.mkdir(parents=True)
        (self.staged / "share/THIRD-PARTY.txt").write_text("notices")

        result = self.run_verifier()

        self.assertEqual(result.returncode, 1)
        self.assertIn("installed file differs from staged file: bin/canexus-studio", result.stderr)
        self.assertIn("missing installed file: share/THIRD-PARTY.txt", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_reports_windows_uninstaller_as_a_sorted_json_extra(self) -> None:
        self.write_both("canexus-studio.exe", b"application")
        (self.installed / "unins000.exe").write_bytes(b"uninstaller")

        result = self.run_verifier("--json")

        uninstaller = self.installed / "unins000.exe"
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        self.assertTrue(payload["ok"])
        self.assertEqual(
            payload["verified_files"],
            [
                {
                    "path": "canexus-studio.exe",
                    "size": len(b"application"),
                    "sha256": hashlib.sha256(b"application").hexdigest(),
                }
            ],
        )
        self.assertEqual(payload["verified_file_count"], 1)
        self.assertEqual(
            payload["extras"],
            [
                {
                    "path": "unins000.exe",
                    "size": len(b"uninstaller"),
                    "sha256": hashlib.sha256(b"uninstaller").hexdigest(),
                }
            ],
        )
        self.assertEqual(payload["errors"], [])

    def test_nonexistent_directory_has_useful_nonzero_diagnostic(self) -> None:
        result = subprocess.run(
            [sys.executable, str(SCRIPT), str(self.staged), str(self.installed / "missing")],
            capture_output=True,
            text=True,
            check=False,
        )

        self.assertEqual(result.returncode, 2)
        self.assertIn("installed directory does not exist:", result.stderr)

    def test_default_output_succeeds_and_reports_counts(self) -> None:
        self.write_both("bin/canexus-studio", b"application")
        (self.installed / "unins000.exe").write_bytes(b"uninstaller")

        result = self.run_verifier()

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("Traceback", result.stderr)
        self.assertIn("Verified staged files: 1", result.stdout)
        self.assertIn("Installer-added files: 1", result.stdout)

    def test_empty_staging_directory_fails_without_vacuous_success(self) -> None:
        result = self.run_verifier("--json")

        self.assertEqual(result.returncode, 2)
        self.assertIn("staged directory contains no regular files:", result.stderr)
        self.assertNotIn("Traceback", result.stderr)


class LicenseStagingTests(unittest.TestCase):
    def test_distinct_cargo_sources_preserve_notices_and_inventory(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / "LICENSE").write_text("application license", encoding="utf-8")
            packages = []
            for name, revision, text in (
                ("craft-ui", "old", "old revision terms"),
                ("craft-ui", "new", "new revision terms"),
                ("craft-ui", "inactive", "inactive revision terms"),
                ("unique", "one", "unique terms"),
            ):
                checkout = root / revision
                checkout.mkdir()
                (checkout / ".git").mkdir()
                (checkout / "LICENSE").write_text(text, encoding="utf-8")
                package_root = checkout / "crate"
                package_root.mkdir()
                (package_root / "NOTICE").write_text(text + " notice", encoding="utf-8")
                source = f"git+https://example.invalid/{name}?rev={revision}#{revision}"
                packages.append({
                    "id": revision,
                    "name": name,
                    "version": "0.1.0",
                    "source": source,
                    "manifest_path": str(package_root / "Cargo.toml"),
                    "license": "MIT",
                    "license_file": None,
                })

            # An active package without a located notice must be visible as an
            # audit gap, not described as having an included license file.
            empty_root = root / "empty"
            empty_root.mkdir()
            packages.append({
                "id": "empty",
                "name": "no-notices",
                "version": "0.1.0",
                "source": "registry+https://example.invalid",
                "manifest_path": str(empty_root / "Cargo.toml"),
                "license": None,
                "license_file": None,
            })
            nodes = [{"id": package["id"]} for package in packages
                     if package["id"] != "inactive"]

            def stage(order, destination):
                destination.mkdir()
                metadata = {"packages": order, "resolve": {"nodes": nodes}}
                with patch("package.REPO", root), patch(
                    "package.subprocess.check_output", return_value=json.dumps(metadata).encode()
                ):
                    notices(destination, "x86_64-pc-windows-msvc")
                return {path.relative_to(destination).as_posix(): path.read_bytes()
                        for path in destination.rglob("*") if path.is_file()}

            staged = stage(packages, root / "staged")
            reversed_staged = stage(list(reversed(packages)), root / "reversed")
            self.assertEqual(staged, reversed_staged)
            inventory = staged["THIRD-PARTY.txt"].decode()
            for package, text in zip(packages[:2], ("old revision terms", "new revision terms")):
                digest = hashlib.sha256(package["source"].encode()).hexdigest()[:16]
                directory = f"licenses/craft-ui-0.1.0--source-{digest}"
                self.assertEqual(staged[f"{directory}/upstream/LICENSE"], text.encode())
                self.assertEqual(staged[f"{directory}/package/NOTICE"], (text + " notice").encode())
                self.assertIn(f"Source: {package['source']}", inventory)
                self.assertIn(f"Notices: {directory}", inventory)
            self.assertEqual(staged["licenses/unique-0.1.0/upstream/LICENSE"], b"unique terms")
            self.assertNotIn("inactive", inventory)
            self.assertIn("no-notices-0.1.0: Undeclared", inventory)
            self.assertIn("No notice files located; review required", inventory)
            self.assertEqual(staged["LICENSE.txt"], b"application license")


if __name__ == "__main__":
    unittest.main()
