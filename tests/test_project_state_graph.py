import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "check_project_state.py"
SPEC = importlib.util.spec_from_file_location("check_project_state", SCRIPT)
CHECKER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(CHECKER)


class DependencyGraphTests(unittest.TestCase):
    def test_default_validation_output_is_unchanged(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT)],
            cwd=ROOT,
            check=False,
            capture_output=True,
            text=True,
        )

        self.assertEqual(result.returncode, 0)
        self.assertRegex(result.stdout, r"^Project state valid: \d+ tracked tasks\n$")
        self.assertEqual(result.stderr, "")

    def test_graph_shows_open_task_edges_and_named_prerequisites(self):
        backlog = """| ID | Milestone | Priority | Status | Dependencies | Acceptance criteria |
|---|---|---|---|---|---|
| DEV-001 | M0 | P0 | Done | None | completed |
| DEV-002 | M1 | P0 | Ready | DEV-001, DEV-003, project schema decision | next |
| DEV-003 | M1 | P0 | In Progress | command permission decision | current |
"""
        self.assertEqual(CHECKER.validate_dependencies(CHECKER.parse_tasks(backlog)), [])
        graph = CHECKER.render_dependency_graph(backlog)

        self.assertTrue(graph.startswith("flowchart TD\n"))
        self.assertIn('DEV_002["DEV-002 (M1, Ready)"]', graph)
        self.assertIn('DEV_003["DEV-003 (M1, In Progress)"]', graph)
        self.assertNotIn("DEV_001[", graph)
        self.assertIn("DEV_002 --> DEV_003", graph)
        self.assertNotIn("DEV_002 --> DEV_001", graph)
        self.assertIn('external_0["project schema decision"]', graph)
        self.assertIn('external_1["command permission decision"]', graph)
        self.assertIn("DEV_002 --> external_0", graph)
        self.assertIn("DEV_003 --> external_1", graph)

    def test_unknown_dependencies_are_reported_for_open_and_completed_tasks(self):
        backlog = """| DEV-001 | M0 | P0 | Done | DEV-099 baseline | complete |
| DEV-002 | M1 | P0 | Ready | DEV-098, DEV-098, project schema decision (DEV-DEC-015) | next |
"""
        self.assertEqual(
            CHECKER.validate_dependencies(CHECKER.parse_tasks(backlog)),
            ["Unknown dependency for DEV-001: DEV-099",
             "Unknown dependency for DEV-002: DEV-098"],
        )

    def test_shared_prerequisites_and_external_decisions_are_not_cycles(self):
        backlog = """| DEV-001 | M0 | P0 | Done | None | complete |
| DEV-002 | M1 | P0 | Ready | DEV-001 | left |
| DEV-003 | M1 | P0 | Ready | DEV-001 | right |
| DEV-004 | M1 | P0 | Planned | DEV-002; DEV-003, project schema decision (DEV-DEC-015) | next |
"""
        self.assertEqual(CHECKER.validate_dependencies(CHECKER.parse_tasks(backlog)), [])

    def test_self_dependency_is_a_cycle(self):
        backlog = "| DEV-001 | M0 | P0 | Ready | DEV-001 | invalid |"
        self.assertEqual(
            CHECKER.validate_dependencies(CHECKER.parse_tasks(backlog)),
            ["Dependency cycle: DEV-001 -> DEV-001"],
        )

    def test_cycle_diagnostic_follows_task_to_prerequisite_direction(self):
        backlog = """| DEV-001 | M0 | P0 | Ready | DEV-002 | first |
| DEV-002 | M1 | P0 | Done | DEV-003 | second |
| DEV-003 | M1 | P0 | Planned | DEV-001 | third |
"""
        errors = CHECKER.validate_dependencies(CHECKER.parse_tasks(backlog))
        self.assertEqual(len(errors), 1)
        self.assertIn(errors[0], [
            "Dependency cycle: DEV-001 -> DEV-002 -> DEV-003 -> DEV-001",
            "Dependency cycle: DEV-002 -> DEV-003 -> DEV-001 -> DEV-002",
            "Dependency cycle: DEV-003 -> DEV-001 -> DEV-002 -> DEV-003",
        ])

    def test_cli_rejects_invalid_dependencies_in_both_modes(self):
        cases = [
            ("DEV-099", "Unknown dependency for DEV-001: DEV-099"),
            ("DEV-001", "Dependency cycle: DEV-001 -> DEV-001"),
        ]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for required in CHECKER.REQUIRED:
                path = root / required
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("", encoding="utf-8")
            for dependency, diagnostic in cases:
                (root / "docs/development/BACKLOG.md").write_text(
                    f"| DEV-001 | M0 | P0 | Ready | {dependency} | invalid |\n",
                    encoding="utf-8",
                )
                for args in ([], ["--dependency-graph"]):
                    with self.subTest(dependency=dependency, args=args):
                        with patch.object(CHECKER, "ROOT", root), patch.object(sys, "argv", [str(SCRIPT), *args]):
                            with patch("sys.stdout") as stdout, patch("sys.stderr") as stderr:
                                self.assertEqual(CHECKER.main(), 1)
                        stdout.write.assert_not_called()
                        self.assertEqual(stderr.write.call_args_list[0].args[0], diagnostic)

    def test_mermaid_labels_escape_structural_characters(self):
        self.assertEqual(
            CHECKER.mermaid_label('Panel "A" [left] | 50% <ready> & safe'),
            "Panel #quot;A#quot; #91;left#93; #124; 50% &lt;ready&gt; &amp; safe",
        )

    def test_cli_graph_mode_and_unknown_option(self):
        graph = subprocess.run(
            [sys.executable, str(SCRIPT), "--dependency-graph"],
            cwd=ROOT,
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(graph.returncode, 0)
        self.assertTrue(graph.stdout.startswith("flowchart TD\n"))
        self.assertEqual(graph.stderr, "")

        unknown = subprocess.run(
            [sys.executable, str(SCRIPT), "--other"],
            cwd=ROOT,
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(unknown.returncode, 2)
        self.assertIn("Usage:", unknown.stderr)


if __name__ == "__main__":
    unittest.main()
