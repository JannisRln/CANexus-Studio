# DEV-024 — framework dependency qualification

Validation opt-in for `test/DEV-024-framework-dependency-gates`, based on [main deb01b783](https://github.com/JannisRln/CANexus-Studio/commit/deb01b783bbacc5f816bb70cc73359b53486f523). This increment strengthens existing deterministic CI checks and fixes source-identity collisions in packaging notices, without changing GUI runtime, manifests, Cargo.lock, widgets or renderer selection. [PR #396](https://github.com/JannisRln/CANexus-Studio/pull/396) is reconciled with main `f9e53520` (Inspector changes are disjoint). The project-state job already runs `tests/test_workspace_gui.py` on both OSes.

## Source inspection and acceptance boundaries

- All nine egui-family package identities in the lockfile are 0.37.0 from `c81dc5608eb54a4c3ab3894ac1bc4401a1c1befe`; winit uses the separately pinned fork. Test both source and version, not only crate names.
- Craft-next `09947505e1f81a1ad7c7be5297ca1de57ae8c405` is mandatory after #379. The old revision `249a41bd9306a1b34330ac94e596a1a8b881378a` contributes craft-ui, craft-i18n and craft-fonts-build. The temporary compatibility budget may shrink but must not grow. Legacy model/component consumers still exist; no deletion or migration is claimed.
- Locked transitive dependency closure is inspected for every non-desktop workspace member, including dev/target-dependent entries; it is a conservative lockfile-level check, not target-filtered cargo metadata. A synthetic regression tests source disambiguation and rejects unresolved/ambiguous dependency edges.
- Manifest contract: Windows WGPU/DX12; Linux Glow/X11/Wayland; common clipboard, AccessKit and default fonts. This is static feature evidence, not proof of actual backend capabilities.

## Required fresh evidence

Run exact-head workspace CI, including locked no-default-features desktop check, deterministic docking/theme tests, fmt, Clippy, build and all-target tests; run the existing full native suite on Windows and Linux including X11 and Weston Wayland. The main integration reconciliation records a previous Windows keyboard-input failure in [run 49022821197](https://github.com/JannisRln/CANexus-Studio/actions/runs/49022821197); its resolution is not established by this note. Do not waive applicable native gates.

## License collision regression

The old notice directory key was crate name/version. Active legacy/next Craft packages with equal versions can overwrite each other's files and produce ambiguous inventory entries. Duplicated name/version pairs now receive deterministic source-digest suffixes; unique packages retain their existing paths. The inventory records source and notice location and flags missing notice files for review. Directory-key collisions fail explicitly rather than overwriting. This is not a legal determination or full audit.

Local isolated Linux test: `python -m unittest -v test_verify_distribution` passed all six tests in 14.422 s. The four copied source files were verified against Git blob IDs `241851d6` (package.py), `d3761779` (test_verify_distribution.py), `581bd5df` (verify_distribution.py) and `5f88df28` (build_identity.py). The new test mocks Cargo metadata and proves distinct notice bytes, deterministic order, exclusion of inactive sources, unchanged singleton path and visibility of missing notice evidence. Real native distribution artifacts remain to be inspected.

## Remaining compatibility and qualification

No local Cargo or full checkout was available (DNS failure); no local Rust or display-backed execution claimed. DEV-024 remains In Progress. Remaining ADR-012 gates: target-filtered resolved dependency and feature evidence, complete license and native asset/runtime inventory at current pins, representative release Trace/Plot/workspace/docking benchmarks on the documented reference profile, native platform/focus/input evidence and explicit platform limits. DEV-022 retains physical cross-window drag, monitor hotplug and mixed-DPI acceptance; DEV-025 retains production widget and accessibility parity. This increment does not change those shared interfaces or promote requirements.

## Host-target graph evidence continuation

The existing workspace Rust matrix now exports `framework-evidence-<matrix.os>-attempt-<run_attempt>` after the pinned toolchain and cache setup. The report records the checked-out Git revision (PR merge revision when used by checkout), Cargo.lock and its Git blob identity, `rustc -vV`, Cargo version, native host target, target-filtered locked metadata and desktop normal/build, feature, duplicate and no-default-feature trees. Each headless workspace member is queried separately. Missing metadata or tree execution fails the step; no extra dependencies or alternative renderer. The metadata includes license/MSRV declarations, not independently established compatibility or legal completeness; feature unification/dev edges are not binary-linkage proof. Review both artifacts after exact-head CI and correlate with installed-package notices. No report has been generated locally because Cargo and a full checkout remain unavailable.
