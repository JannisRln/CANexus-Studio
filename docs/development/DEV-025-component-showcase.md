# DEV-025 component showcase proof

Run the standalone native showcase from the repository root:

```sh
cargo run --release --manifest-path examples/craft-desktop/Cargo.toml --example component_showcase
```

Use `-- --smoke` after the Cargo target to close after the theme/state controls,
threshold editor, synthetic sample table, and Inspector are visible. The smoke
is capped at 120 rendered frames and reports only regions confirmed visible.

This increment demonstrates three component families with deterministic sample
values: theme and semantic ready/active/error/empty states, an editable alarm
threshold in millivolts with a 0–5000 range check, and a selectable sample table
with an Inspector. The initial window is 1120×660 logical pixels; vertical
scrolling keeps the full content reachable in shorter windows. It is an isolated
egui/Craft-host showcase, not a production component library, a complete workspace
catalog, a live data path, or production cutover evidence. The merged PR #59 package
workflow smoke-tested the showcase on Ubuntu X11, Weston/Wayland, and native Windows
(exact-main desktop run
[46860032258](https://github.com/JannisRln/CANexus-Studio/actions/runs/46860032258)).
Snapshot baselines, full screen-reader review, and additional scale/platform checks
remain separate evidence gates.
