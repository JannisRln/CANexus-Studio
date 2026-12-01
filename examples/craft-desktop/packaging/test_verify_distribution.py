"""Focused tests for installed package tree verification."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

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


if __name__ == "__main__":
    unittest.main()
