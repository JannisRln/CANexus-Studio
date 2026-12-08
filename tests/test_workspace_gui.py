"""Guard the active Cargo workspace against reintroducing the retired GUI stack."""
from pathlib import Path
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
DESKTOP = ROOT / "crates/canexus-studio"


def read_toml(path):
    with path.open("rb") as stream:
        return tomllib.load(stream)


class WorkspaceGuiTests(unittest.TestCase):
    def test_single_desktop_member_and_lockfile(self):
        manifest = read_toml(ROOT / "Cargo.toml")
        self.assertIn("crates/canexus-studio", manifest["workspace"]["members"])
        self.assertNotIn("examples/craft-desktop", manifest["workspace"]["members"])
        self.assertFalse((ROOT / "examples/craft-desktop").exists())
        self.assertNotIn("crates/canexus-gui", manifest["workspace"]["members"])
        desktop = read_toml(DESKTOP / "Cargo.toml")
        self.assertNotIn("workspace", desktop)
        self.assertNotIn("patch", desktop)
        self.assertEqual(desktop["package"]["name"], "canexus-studio")
        self.assertIn("craft-ui", desktop["dependencies"])
        for name, dependency in desktop["dependencies"].items():
            if isinstance(dependency, dict) and "path" in dependency:
                self.assertEqual((DESKTOP / dependency["path"]).resolve(), ROOT / "crates" / name)
                self.assertTrue((DESKTOP / dependency["path"] / "Cargo.toml").is_file())
        self.assertFalse((DESKTOP / "Cargo.lock").exists())
        self.assertFalse((ROOT / "crates/canexus-gui").exists())

    def test_locked_graph_excludes_retired_toolkit(self):
        lock = read_toml(ROOT / "Cargo.lock")
        names = {package["name"] for package in lock["package"]}
        self.assertTrue({"canexus-core", "canexus-cli", "canexus-studio",
                         "craft-ui", "egui", "eframe"}.issubset(names))
        retired = sorted(name for name in names if "slint" in name.lower())
        self.assertEqual(retired, [])
        workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        self.assertNotIn("PBSLINTDOCK_ROOT", workflow)
        self.assertNotIn("pbSlintDock", workflow)


if __name__ == "__main__":
    unittest.main()
