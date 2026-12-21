"""Black-box checks for the offline preflight command."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

TOOL = Path(__file__).resolve().parents[1] / "scripts/script_preflight.py"
MESSAGE = """import canexus
@canexus.on_message(channel="CAN1", can_id=291)
def receive(frame):
    assert frame["data"] == [42]
canexus.run()
"""


class PreflightTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.fixture = {
            "channels": {"CAN1": None},
            "frames": [{"channel": "CAN1", "can_id": 291, "data": [42]}],
        }

    def check_script(self, source, error=None, flags=("--trusted",)):
        script = self.root / "example.py"
        script.write_text(source, encoding="utf-8")
        fixture = self.root / "frames.json"
        fixture.write_text(json.dumps(self.fixture), encoding="utf-8")
        result = subprocess.run(
            [sys.executable, TOOL, *flags, script, fixture],
            capture_output=True,
            text=True,
            timeout=15,
        )
        if error is None:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Preflight passed", result.stdout)
        else:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(error, result.stderr)

    def test_handler_and_prepare(self):
        self.check_script(MESSAGE)
        self.check_script(
            MESSAGE.replace(
                "canexus.run()",
                """
@canexus.measurement.on_start
def start():
    canexus.run()
""",
            )
        )
        self.check_script(MESSAGE.replace("[42]", "[43]"), "AssertionError")
        self.check_script(MESSAGE.replace("CAN1", "CAN2"), "unknown logical channel")
        self.check_script(MESSAGE.replace("291", "292"), "uncovered handlers")

    def test_channels_are_independent(self):
        self.fixture["channels"]["CAN2"] = None
        self.fixture["frames"].append({"channel": "CAN2", "can_id": 291, "data": [99]})
        self.check_script(
            MESSAGE.replace(
                "canexus.run()",
                """
@canexus.on_message(channel="CAN2", can_id=291)
def other(frame):
    assert frame["data"] == [99]
canexus.run()
""",
            )
        )

    def test_supervision(self):
        self.check_script("raise SystemExit(0)", "exited early")
        self.check_script(
            "while True: pass", "timed out", ("--trusted", "--timeout", "1")
        )
        self.check_script(MESSAGE, "--trusted", ())
        self.fixture["frames"][0]["data"] = [256]
        self.check_script(MESSAGE, "invalid frame payload")

    def test_dbc(self):
        if subprocess.call(
            [sys.executable, "-I", "-c", "import cantools"], stderr=subprocess.DEVNULL
        ):
            self.skipTest("requires cantools installed in the interpreter environment")
        (self.root / "test.dbc").write_text(
            'BO_ 291 Engine: 1 ECU\n SG_ Speed : 0|8@1+ (0.5,1) [0|128.5] "km/h" ECU\n',
            encoding="ascii",
        )
        self.fixture["channels"]["CAN1"] = "test.dbc"
        source = """import canexus
@canexus.on_signal("Speed", channel="CAN1", can_id=291)
def sample(signal, frame):
    assert signal["raw"] == 42 and signal["physical"] == 22
canexus.run()
"""
        self.check_script(source)
        self.check_script(source.replace("Speed", "Missing"), "uncovered handlers")
        self.fixture["frames"][0]["can_id"] = 292
        self.check_script(source, "unknown DBC frame")
