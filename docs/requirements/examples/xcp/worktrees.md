# Parallel external Git worktrees — acceptance recipe

Use disposable copies of [minimal](minimal/) and [multi-ecu](multi-ecu/) (not a real ECU checkout). Start Git externally:
```sh
git init -b main
git add canexus.toml
git commit -m root
git worktree add -b feature/battery ../battery-worktree
git switch -c feature/motor
```
In motor worktree copy the motor ECU, alias, metadata, dataset, profile and page from the multi-ECU fixture into default directories. In battery worktree copy equivalent battery files, placing its ECU under canexus/ecus for this root-only baseline (the full fixture demonstrates custom roots). Commit separately; expect six added files per branch and no root-manifest change. Merge externally on main and expect both catalogs discoverable. Repeat editing separate groups, compare git diff, no-op save byte equality. Build different real fixture ELFs in each worktree; vary addresses and remove engine.rpm from one. Keep build output outside version control (fixture harness may ignore build/ via .git/info/exclude or external settings). Assert unresolved selector retained in one worktree, resolved in other, no cross-root fallback or config diff. Rebuild with reintroduced compatible symbol; re-resolve exact reference. Rename actual source symbol and explicitly change only motor alias mapping; inspect one-file diff. Exercise external change with dirty page, conflicting same-field edit, delete-versus-edit, and personal publish with missing dependency. These are instructions, not executed results. Separate endpoint ownership test uses virtual runtime; no physical ECU required.
