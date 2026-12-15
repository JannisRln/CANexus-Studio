#!/usr/bin/env python3
"""Validate repository-backed chat implementation state."""
from graphlib import CycleError, TopologicalSorter
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
REQUIRED = ["AGENTS.md", "LICENSE", "docs/requirements/README.md", "docs/development/README.md", "docs/development/STATUS.md", "docs/development/BACKLOG.md", "docs/development/DECISIONS.md"]
VALID = {"Planned", "Ready", "In Progress", "Blocked", "Done"}
TASK_ID = re.compile(r"DEV-\d{3}")


def backlog_rows(backlog):
    """Yield each task row with its pipe-delimited fields."""
    for row in backlog.splitlines():
        if re.match(r"^\| DEV-\d{3} \|", row):
            fields = [value.strip() for value in row.strip().strip("|").split("|")]
            yield row, fields


def parse_tasks(backlog):
    """Return backlog tasks keyed by ID, with parsed dependencies."""
    tasks = {}
    for _, fields in backlog_rows(backlog):
        if len(fields) == 6:
            tasks[fields[0]] = {
                "milestone": fields[1],
                "status": fields[3],
                "dependency_clauses": [
                    clause.strip()
                    for clause in re.split(r"[,;]", fields[4])
                    if clause.strip()
                ],
            }
    return tasks


def validate_dependencies(tasks):
    """Report unknown task prerequisites and dependency cycles."""
    errors = []
    dependencies = {}
    for task_id, task in tasks.items():
        references = dict.fromkeys(
            dependency
            for clause in task["dependency_clauses"]
            for dependency in TASK_ID.findall(clause)
        )
        dependencies[task_id] = []
        for dependency in references:
            if dependency not in tasks:
                errors.append(f"Unknown dependency for {task_id}: {dependency}")
            else:
                dependencies[task_id].append(dependency)

    try:
        TopologicalSorter(dependencies).prepare()
    except CycleError as exc:
        # graphlib reports prerequisite-to-dependent edges; match the graph's direction.
        errors.append("Dependency cycle: " + " -> ".join(reversed(exc.args[1])))
    return errors


def mermaid_label(value):
    """Escape text for a quoted Mermaid node label."""
    value = " ".join(value.split())
    return (value.replace("&", "&amp;")
            .replace('"', "#quot;")
            .replace("[", "#91;")
            .replace("]", "#93;")
            .replace("|", "#124;")
            .replace("<", "&lt;")
            .replace(">", "&gt;"))


def render_dependency_graph(backlog):
    tasks = parse_tasks(backlog)
    open_tasks = {
        task_id: task
        for task_id, task in tasks.items()
        if task["status"] != "Done"
    }
    external_nodes = {}
    edges = []

    for task_id, task in open_tasks.items():
        for clause in task["dependency_clauses"]:
            dependencies = TASK_ID.findall(clause)
            if dependencies:
                edges.extend(
                    (task_id, dependency)
                    for dependency in dependencies
                    if dependency in open_tasks
                )
            else:
                external = " ".join(clause.split())
                if external.lower() != "none":
                    external_nodes.setdefault(external, f"external_{len(external_nodes)}")
                    edges.append((task_id, external_nodes[external]))

    lines = ["flowchart TD"]
    for task_id, task in open_tasks.items():
        node_id = task_id.replace("-", "_")
        label = f'{task_id} ({task["milestone"]}, {task["status"]})'
        lines.append(f'    {node_id}["{mermaid_label(label)}"]')
    for label, node_id in external_nodes.items():
        lines.append(f'    {node_id}["{mermaid_label(label)}"]')
    lines.extend(
        f"    {task_id.replace('-', '_')} --> {dependency.replace('-', '_') if dependency.startswith('DEV-') else dependency}"
        for task_id, dependency in edges
    )
    return "\n".join(lines)


def main():
    graph_only = sys.argv[1:] == ["--dependency-graph"]
    if sys.argv[1:] and not graph_only:
        print("Usage: check_project_state.py [--dependency-graph]", file=sys.stderr)
        return 2
    errors = [f"Missing {p}" for p in REQUIRED if not (ROOT / p).is_file()]
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    backlog = (ROOT / "docs/development/BACKLOG.md").read_text(encoding="utf-8")
    status = (ROOT / "docs/development/STATUS.md").read_text(encoding="utf-8")
    ids = []
    for row, fields in backlog_rows(backlog):
        if len(fields) != 6:
            errors.append(f"Expected 6 task columns: {row}")
            continue
        ids.append(fields[0])
        if fields[3] not in VALID:
            errors.append(f"Invalid status for {fields[0]}: {fields[3]}")
    if not ids or len(ids) != len(set(ids)):
        errors.append("Task IDs missing or duplicated")
    for task in re.findall(r"DEV-\d{3}", status):
        if task not in ids:
            errors.append(f"Unknown status task: {task}")
    if not errors:
        errors.extend(validate_dependencies(parse_tasks(backlog)))
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    if graph_only:
        print(render_dependency_graph(backlog))
        return 0
    print(f"Project state valid: {len(ids)} tracked tasks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
