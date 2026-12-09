"""Guard workspace crate boundaries and prevent reintroducing the retired GUI stack."""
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
        self.assertFalse((ROOT / "examples/craft-desktop/Cargo.toml").exists())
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

    def test_desktop_build_entry_points_use_production_crate(self):
        old_paths = ("examples/craft-desktop", "examples\\craft-desktop")
        active_files = [ROOT / "Cargo.toml", ROOT / "README.md", ROOT / "AGENTS.md"]
        for directory in (ROOT / ".github/workflows", ROOT / "scripts",
                          DESKTOP / "packaging"):
            active_files.extend(
                path for path in directory.rglob("*")
                if path.is_file() and path.suffix in {".yml", ".yaml", ".py", ".sh", ".ps1", ".iss"}
            )
        for path in active_files:
            content = path.read_text(encoding="utf-8-sig")
            for old_path in old_paths:
                self.assertNotIn(old_path, content, str(path.relative_to(ROOT)))
        for relative in ("src/main.rs", "examples/dock_proof.rs",
                         "examples/native_viewport_proof.rs", "examples/component_showcase.rs",
                         "packaging/package.py", "packaging/test_x11_workflow.py",
                         "packaging/test_windows_accessibility.ps1",
                         "packaging/test_windows_layout_recovery.ps1"):
            self.assertTrue((DESKTOP / relative).is_file(), relative)

    def test_isotp_plugin_dependency_direction(self):
        manifest = read_toml(ROOT / "Cargo.toml")
        core = ROOT / "crates/canexus-core"
        plugin = ROOT / "crates/canexus-plugin-isotp"
        self.assertIn("crates/canexus-plugin-isotp", manifest["workspace"]["members"])
        self.assertNotIn("canexus-plugin-isotp", read_toml(core / "Cargo.toml")["dependencies"])
        self.assertEqual(read_toml(plugin / "Cargo.toml")["dependencies"],
                         {"canexus-core": {"path": "../canexus-core"}})
        self.assertIn("canexus-plugin-isotp", read_toml(DESKTOP / "Cargo.toml")["dependencies"])
        packages = {p["name"]: p for p in read_toml(ROOT / "Cargo.lock")["package"]
                    if p["name"].startswith("canexus-")}
        self.assertNotIn("canexus-plugin-isotp", packages["canexus-core"]["dependencies"])
        self.assertEqual(packages["canexus-plugin-isotp"]["dependencies"], ["canexus-core"])
        self.assertIn("canexus-plugin-isotp", packages["canexus-studio"]["dependencies"])
        for relative in ("src/can/isotp.rs", "src/can/isotp",
                         "src/protocol_plugin/builtin/isotp.rs"):
            self.assertFalse((core / relative).exists(), relative)
        for path in (core / "src").rglob("*.rs"):
            content = path.read_text(encoding="utf-8-sig")
            self.assertNotIn("canexus_plugin_isotp", content, str(path.relative_to(ROOT)))
            self.assertNotIn("pub mod isotp;", content, str(path.relative_to(ROOT)))
        for relative in ("src/codec.rs", "src/reassembly.rs", "src/receive.rs",
                         "src/transmit.rs", "src/plugin.rs", "src/virtual_link.rs",
                         "tests/isotp.rs", "tests/isotp_receive.rs", "tests/isotp_transmit.rs",
                         "tests/isotp_plugin.rs", "tests/uds_isotp_loop.rs",
                         "tests/virtual_link.rs"):
            self.assertTrue((plugin / relative).is_file(), relative)

    def test_canopen_plugin_dependency_direction(self):
        manifest = read_toml(ROOT / "Cargo.toml")
        core = ROOT / "crates/canexus-core"
        plugin = ROOT / "crates/canexus-plugin-canopen"
        self.assertIn("crates/canexus-plugin-canopen", manifest["workspace"]["members"])
        self.assertNotIn("canexus-plugin-canopen", read_toml(core / "Cargo.toml")["dependencies"])
        self.assertEqual(read_toml(plugin / "Cargo.toml")["dependencies"],
                         {"canexus-core": {"path": "../canexus-core"}})
        packages = {p["name"]: p for p in read_toml(ROOT / "Cargo.lock")["package"]
                    if p["name"].startswith("canexus-")}
        self.assertNotIn("canexus-plugin-canopen", packages["canexus-core"]["dependencies"])
        self.assertEqual(packages["canexus-plugin-canopen"]["dependencies"], ["canexus-core"])
        for name in ("canexus-studio", "canexus-cli", "canexus-hardware"):
            self.assertIn("canexus-plugin-canopen", packages[name]["dependencies"])
        for relative in ("src/canopen.rs", "src/canopen"):
            self.assertFalse((core / relative).exists(), relative)
        for path in (core / "src").rglob("*.rs"):
            content = path.read_text(encoding="utf-8-sig")
            self.assertNotIn("canexus_plugin_canopen", content, str(path.relative_to(ROOT)))
            self.assertNotIn("pub mod canopen;", content, str(path.relative_to(ROOT)))
        for relative in ("src/canopen.rs", "src/canopen/dictionary.rs", "src/canopen/eds.rs",
                         "src/canopen/pdo.rs", "src/canopen/sdo.rs",
                         "src/canopen/sdo/scheduler.rs", "src/canopen/sdo/block.rs",
                         "src/canopen/tools/live_read/physical.rs", "src/plugin.rs",
                         "src/monitor.rs", "src/monitor/transfer.rs",
                         "tests/protocol_plugin.rs", "tests/canopen_monitor.rs",
                         "tests/fixtures/virtual_canopen.eds"):
            self.assertTrue((plugin / relative).is_file(), relative)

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
