"""Guard workspace crate boundaries and prevent reintroducing the retired GUI stack."""
from pathlib import Path
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[1]
DESKTOP = ROOT / "crates/canexus-studio"


def read_toml(path):
    with path.open("rb") as stream:
        return tomllib.load(stream)


def locked_dependency_closure(packages, root):
    """Walk Cargo.lock identities, including version/source disambiguators."""
    by_name = {}
    for package in packages:
        by_name.setdefault(package["name"], []).append(package)

    def identity(package):
        return (package["name"], package["version"], package.get("source", ""))

    pending = [root]
    seen = set()
    while pending:
        package = pending.pop()
        key = identity(package)
        if key in seen:
            continue
        seen.add(key)
        for dependency in package.get("dependencies", []):
            name_and_version, separator, source = dependency.partition(" (")
            name, _, version = name_and_version.partition(" ")
            candidates = [
                candidate for candidate in by_name.get(name, [])
                if (not version or candidate["version"] == version)
                and (not separator or candidate.get("source", "").split("#", 1)[0]
                     == source.removesuffix(")"))
            ]
            if len(candidates) != 1:
                raise ValueError(f"Unresolved or ambiguous locked dependency: {dependency}")
            pending.append(candidates[0])
    return seen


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
        self.assertIn("craft-ui-next", desktop["dependencies"])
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


    def test_pinned_egui_family_has_one_source_identity(self):
        manifest = read_toml(ROOT / "Cargo.toml")
        packages = read_toml(ROOT / "Cargo.lock")["package"]
        patches = manifest["patch"]["crates-io"]
        family = ("ecolor", "emath", "epaint", "epaint_default_fonts", "egui",
                  "egui-winit", "egui-wgpu", "egui_glow", "eframe")
        egui = patches["egui"]
        self.assertEqual(egui["git"], "https://github.com/storytold/egui.git")
        for name in family:
            with self.subTest(package=name):
                self.assertEqual(patches[name], egui)
                matches = [package for package in packages if package["name"] == name]
                self.assertEqual(len(matches), 1, matches)
                self.assertEqual(matches[0]["version"], "0.37.0")
                self.assertEqual(matches[0]["source"],
                                 f'git+{egui["git"]}?rev={egui["rev"]}#{egui["rev"]}')
        winit = patches["winit"]
        self.assertEqual(winit["git"], "https://github.com/storytold/winit.git")
        matches = [package for package in packages if package["name"] == "winit"]
        self.assertEqual(len(matches), 1, matches)
        self.assertEqual(matches[0]["source"],
                         f'git+{winit["git"]}?rev={winit["rev"]}#{winit["rev"]}')

    def test_craft_legacy_dependency_budget(self):
        desktop = read_toml(DESKTOP / "Cargo.toml")["dependencies"]
        packages = read_toml(ROOT / "Cargo.lock")["package"]
        selected = desktop["craft-ui-next"]
        self.assertEqual(selected["package"], "craft-ui")
        git, revision = selected["git"], selected["rev"]
        self.assertEqual(git, "https://github.com/storytold/craft-libs.git")
        for name in ("craft-behavior", "craft-host", "craft-dialogs", "craft-theme", "craft-window"):
            self.assertEqual((desktop[name]["git"], desktop[name]["rev"]), (git, revision))
        current = f"git+{git}?rev={revision}#{revision}"
        old_revision = "249a41bd9306a1b34330ac94e596a1a8b881378a"
        legacy = f"git+{git}?rev={old_revision}#{old_revision}"
        self.assertNotEqual(current, legacy)
        # Temporary compatibility budget from the mandatory Craft-next cutover.
        # Removing entries is allowed; adding another legacy package is not.
        allowed_legacy = {"craft-ui", "craft-i18n", "craft-fonts-build"}
        seen = set()
        for package in packages:
            name = package["name"]
            if not name.startswith("craft-"):
                continue
            with self.subTest(package=name, source=package.get("source")):
                source = package.get("source")
                self.assertIn(source, (current, legacy))
                if source == legacy:
                    self.assertIn(name, allowed_legacy)
                self.assertNotIn((name, source), seen)
                seen.add((name, source))
        self.assertIn(("craft-ui", current), seen)

    def test_headless_locked_dependency_closure_excludes_gui(self):
        manifest = read_toml(ROOT / "Cargo.toml")
        packages = read_toml(ROOT / "Cargo.lock")["package"]
        gui_prefixes = ("craft-", "egui", "eframe", "ecolor", "emath", "epaint",
                        "winit", "wgpu", "glutin", "accesskit", "slint", "pbslint")
        for member in manifest["workspace"]["members"]:
            name = read_toml(ROOT / member / "Cargo.toml")["package"]["name"]
            if name == "canexus-studio":
                continue
            with self.subTest(member=name):
                roots = [package for package in packages
                         if package["name"] == name and "source" not in package]
                self.assertEqual(len(roots), 1, roots)
                closure = locked_dependency_closure(packages, roots[0])
                forbidden = sorted(key for key in closure
                                   if key[0].lower().startswith(gui_prefixes)
                                   or key[0] == "canexus-studio")
                self.assertEqual(forbidden, [])

    def test_locked_dependency_closure_resolves_source_and_rejects_ambiguity(self):
        first = {"name": "example", "version": "1.0.0", "source": "git+example?rev=a#a"}
        second = {"name": "example", "version": "1.0.0", "source": "git+example?rev=b#b"}
        root = {"name": "root", "version": "1.0.0",
                "dependencies": ["example 1.0.0 (git+example?rev=b)"]}
        packages = [root, first, second]
        self.assertEqual(locked_dependency_closure(packages, root),
                         {("root", "1.0.0", ""), ("example", "1.0.0", second["source"])})
        for dependency in ("example", "example 1.0.0", "missing"):
            with self.subTest(dependency=dependency):
                root["dependencies"] = [dependency]
                with self.assertRaisesRegex(ValueError, "Unresolved or ambiguous"):
                    locked_dependency_closure(packages, root)

    def test_platform_renderer_feature_contract(self):
        manifest = read_toml(DESKTOP / "Cargo.toml")
        targets = manifest["target"]
        linux = targets['cfg(target_os = "linux")']["dependencies"]["eframe"]
        windows = targets["cfg(windows)"]["dependencies"]["eframe"]
        common = {"accesskit", "clipboard", "default_fonts"}
        for dependency in (linux, windows):
            self.assertEqual(dependency["version"], "=0.37.0")
            self.assertFalse(dependency["default-features"])
        self.assertEqual(set(linux["features"]), common | {"glow", "x11", "wayland"})
        self.assertEqual(set(windows["features"]), common | {"wgpu_no_default_features"})
        wgpu = targets["cfg(windows)"]["dependencies"]["wgpu"]
        self.assertFalse(wgpu["default-features"])
        self.assertEqual(set(wgpu["features"]), {"dx12"})


if __name__ == "__main__":
    unittest.main()
