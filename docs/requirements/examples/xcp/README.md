# Reference project fixtures (offline)

These small files target the storage baseline documented by in-progress DEV-029 PR #456 at d9b250c0. They are syntactically complete TOML examples, not real firmware, hardware configuration or claim of current main CLI support. Provider extension contracts are documented separately. No ECU write, no actual .elf, no script execution on load.

- [minimal/canexus.toml](minimal/canexus.toml): root-only project, no optional directories.
- [multi-ecu/canexus.toml](multi-ecu/canexus.toml): two ECU fragments, aliases, metadata, datasets, requested measurement profiles, separate empty named pages; one custom ECU root in addition to the conventional root. Empty pages intentionally avoid invented provider widget schema.
- [worktrees.md](worktrees.md): reproducible external Git collaboration procedure, including missing-symbol fixture expectations. Git is the test harness, never required by application.
- [scripts](multi-ecu/canexus/scripts/) and [tests](multi-ecu/canexus/tests/) are inert examples of the target directory convention; explicit [resources].scripts currently selects the script. Test source discovery uses the existing CLI parser, with explicit execution approval if ever executed.

Once #456 or equivalent compatible storage is integrated, use `canexus-cli project check <fixture>/canexus.toml` on both examples; absent build artifacts are expected resource diagnostics (never fallback). To test actual symbol/DAQ semantics use bounded real ELF/DWARF fixtures and virtual ECU, not fake addresses. Syntax check via Python 3.11+ `python -c "import pathlib,tomllib; [tomllib.loads(p.read_text()) for p in pathlib.Path('docs/requirements/examples/xcp').rglob('*.toml')]"`. These commands are verification instructions, not evidence that they have run.
