"""Unit tests for screenshot provenance; these bytes are not product screenshots."""

import hashlib
import struct
import unittest

from screenshot_evidence import evidence


class ScreenshotEvidenceTests(unittest.TestCase):
    def setUp(self):
        self.sha = "a" * 40
        self.identity = {"commit": self.sha, "os": "linux"}
        self.png = (b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
                    + struct.pack(">II", 1260, 760) + b"\x00" * 9)

    def describe(self, **overrides):
        args = dict(png=self.png, identity=self.identity, checkout=self.sha,
                    display=[1440, 900], scale=1.5, mode="--preview-fixed", theme="light")
        args.update(overrides)
        return evidence(**args)

    def test_records_observed_and_requested_metadata_separately(self):
        result = self.describe()
        self.assertEqual(result["commit"], self.sha)
        self.assertEqual(result["image_resolution_px"], [1260, 760])
        self.assertEqual(result["display_resolution_px"], [1440, 900])
        self.assertEqual(result["image_sha256"], hashlib.sha256(self.png).hexdigest())
        self.assertEqual(result["requested_dpi_scale"], 1.5)
        self.assertIsNone(result["observed_dpi_scale"])
        self.assertIsNone(result["density"])
        self.assertEqual(result["widget_state"]["mode"], "fixed")
        self.assertEqual(result["qualification"], "capture_only")

    def test_rejects_mismatched_build(self):
        for identity in ({}, {"commit": "b" * 40, "os": "linux"},
                         {"commit": self.sha, "os": "windows"}):
            with self.subTest(identity=identity), self.assertRaises(ValueError):
                self.describe(identity=identity)

    def test_rejects_invalid_fixture_inputs(self):
        for overrides in ({"checkout": "a"}, {"png": b"not a PNG"},
                          {"scale": float("nan")}, {"scale": 0},
                          {"display": [0, 900]}, {"display": [1440]},
                          {"mode": "--smoke"}, {"theme": "system"}):
            with self.subTest(overrides=overrides), self.assertRaises(ValueError):
                self.describe(**overrides)

    def test_chronological_mode(self):
        result = self.describe(mode="--preview", theme="dark")
        self.assertEqual(result["widget_state"]["mode"], "chronological")
        self.assertEqual(result["theme"], "dark")


if __name__ == "__main__":
    unittest.main()
