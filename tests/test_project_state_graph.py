import importlib.util
from pathlib import Path
import subprocess
import sys
import unittest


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
