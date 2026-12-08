"""Build identity validation prevents stale binaries from being labeled as new builds."""

import unittest

from build_identity import validate_identity


class BuildIdentityTests(unittest.TestCase):
    def setUp(self):
        self.info = {
            "name": "CANexus Studio",
            "version": "0.1.0.42",
            "build": "42",
            "channel": "main-ci",
            "commit": "a" * 40,
        }

    def test_exact_main_build(self):
        self.assertEqual(validate_identity(self.info, "0.1.0", {
            "CANEXUS_BUILD_NUMBER": "42",
            "CANEXUS_BUILD_CHANNEL": "main-ci",
            "CANEXUS_BUILD_COMMIT": "a" * 40,
        }), "0.1.0.42")

    def test_refuses_stale_binary(self):
        for variable, value in [
            ("CANEXUS_BUILD_NUMBER", "43"),
            ("CANEXUS_BUILD_CHANNEL", "validation"),
            ("CANEXUS_BUILD_COMMIT", "b" * 40),
        ]:
            with self.subTest(variable=variable), self.assertRaises(ValueError):
                validate_identity(self.info, "0.1.0", {variable: value})

    def test_local_and_validation_builds_are_zero(self):
        for channel, commit in [("local", "unknown"), ("validation", "b" * 40)]:
            info = dict(self.info, version="0.1.0.0", build="0", channel=channel, commit=commit)
            self.assertEqual(validate_identity(info, "0.1.0", {}), "0.1.0.0")
            with self.assertRaises(ValueError):
                validate_identity(info, "0.2.0", {})

    def test_rejects_invalid_versions_or_channels(self):
        for changes in [
            {"version": "0.1.0"},
            {"version": "0.1.0.042"},
            {"build": "43"},
            {"channel": "local"},
            {"commit": "unknown"},
            {"commit": "z" * 40},
            {"version": "0.1.0.0", "build": "0"},
        ]:
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                validate_identity(dict(self.info, **changes), "0.1.0", {})


if __name__ == "__main__":
    unittest.main()
