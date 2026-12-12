"""Unit tests for screenshot provenance; these bytes are not product screenshots."""

import hashlib
import struct
import unittest

from screenshot_evidence import evidence, recovery_evidence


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


class RecoveryEvidenceTests(unittest.TestCase):
    def describe(self, **overrides):
        sha = "a" * 40
        png = (b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
               + struct.pack(">II", 720, 540) + b"\x00" * 9)
        args = dict(png=png, identity={"commit": sha, "os": "linux"}, checkout=sha,
                    display=[2160, 1350], scale=1.5, geometry=[120, 90, 720, 540],
                    floating={"id": 72831, "monitor": {"name": "connected", "scale": 1.5},
                              "native": [80, 60, 480, 360]}, restart=False)
        args.update(overrides)
        return recovery_evidence(**args)

    def test_records_geometry_without_claiming_physical_qualification(self):
        result = self.describe()
        self.assertEqual(result["native_client_rect_px"], [120, 90, 720, 540])
        self.assertEqual(result["floating_id"], 72831)
        self.assertEqual(result["persisted_native_rect_points"], [80, 60, 480, 360])
        self.assertIsNone(result["observed_dpi_scale"])
        self.assertEqual(result["qualification"], "capture_only_uniform_dpi")
        self.assertEqual(self.describe(restart=True)["test_case"],
                         "native-x11-monitor-recovery-restart")

    def test_rejects_stale_or_unreachable_capture(self):
        for overrides in ({"identity": {"commit": "b" * 40, "os": "linux"}},
                          {"geometry": [-1, 0, 720, 540]},
                          {"geometry": [1600, 0, 720, 540]},
                          {"geometry": [120, 90, 721, 540]},
                          {"png": b"invalid"}, {"scale": float("inf")}):
            with self.subTest(overrides=overrides), self.assertRaises(ValueError):
                self.describe(**overrides)


if __name__ == "__main__":
    unittest.main()
