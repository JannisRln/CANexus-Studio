# DEV-025 — Professional desktop UX increment (2026-12-10)

Base: `b6699af6e14499d0ee8128d8f6812e4ce643676f`. Owner requested the professional desktop redesign and approved the UX concepts. Scope of this increment: project launcher, human-readable path fields with original-path preservation, fallback folder list, and colocated page creation. Existing Craft UI, project storage and capture architecture remain unchanged.

| Requirement | Delivery | Evidence / remaining |
|---|---|---|
| REQ-UX-020 | Partial | Centered launcher, recent project readability, display/actual path separation, expanded folder list. New path regression test. Recent project name/path search added; native OS dialog and native screenshot verification remain open. |
| REQ-UX-021 | Partial | Create page (+) moved into the page strip, including root-only workspace. Context menu consolidation, detached window parity and full shell hierarchy remain open. |
| REQ-UX-019/022–027 | Specification only | Existing design and command infrastructure retained; additional implementation and qualification required. |

The native dialog needs an audited cross-platform dependency and locked Cargo resolution; do not introduce a shell-command workaround. No local Rust toolchain or checkout/network available in this connector-only session. Rustfmt, Clippy, workspace build/test and native desktop checks must be verified against the actual PR head; native manual acceptance remains pending.

Parallel work: #364 changes adjacent desktop/project files for script integration and #369 changes Trace behavior; keep the launcher/page changes separate, reconcile before merge, and do not overwrite either branch. No requirement promoted to Implemented/Verified or DEV-025 marked Done.

Initial exact-head `2c5587c` [CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48583557999): project-state passed on Windows/Linux, Rust jobs stopped at formatting (one multiline assertion). Corrected the reported formatting diff and updated the native X11 project-start/restart workflow for the changed labels and recent-project filtering. Recheck the new head; no passing Rust/native result claimed yet.

## Follow-up — 2026-12-11

PR #370 was synchronized with main at `b677ec2b` (including #372). Use DESIGN.md and the paths in docs/design/README.md. Visual references inspected: png_welcome_launcher, png_empty_workspace, png_pages_widgets_menus and png_detached_floating_windows, each under docs/design/reference-screens/ with screen.png. Example hardware, counts and dates are not authoritative project data. No separate palette or shell was introduced.

| Requirement | Implementation evidence | Remaining acceptance |
|---|---|---|
| REQ-UX-019 | Existing shared egui/Craft styling; responsive vertical launcher scroll | Shared action/page-strip primitives from #371, visual parity, density and DPI qualification |
| REQ-UX-020 | Persistent user-local pin/unpin, removal and unavailable-state indication on asynchronous history reads; actual build version; existing name/path search and manual/folder fallback retained. Rust tests for pinned retention, removal and availability; X11 restart scenario extends pin/unpin | Native Windows file/folder and Linux desktop portal dialogs, cancellation and failure qualification, additional project metadata, Settings/Docs shell routes |
| REQ-UX-021 | Shared page context menu in root/detached windows, explicit duplicate file identity, fresh widget identities and remapped dock graph, safe confirmation, retained window ownership on file rename; model regression tests | Bottom placement with shell owner, detached page creation, overflow and keyboard qualification, final page deletion with unified save |
| REQ-UX-022–026 | Existing widget/catalog, persistence and capture boundaries retained | Owned by adjacent work; no completion claim |
| REQ-UX-027 | Added regression coverage; CI required | Native Windows and Linux execution, keyboard/accessibility, high DPI and screenshot comparison remain unqualified |

Duplication currently creates the new page in the main window, preserves page-local node IDs, resets dock selection and remaps widget references. GUI duplication is disabled for unknown providers or unsupported configuration versions; provider-specific opaque configuration is not rewritten. The existing model requires at least one page, and the shell save path rejects an empty workspace, so deleting the final page remains disabled pending coordinated persistence work.

Native dialog dependency decision remains open: RFD 0.15.4's Linux portal backend can fall back to invoking zenity; do not adopt that fallback. Evaluate a direct typed portal backend on Linux and an audited native Windows backend, resolve Cargo.lock using Cargo, and qualify actual OS cancellation/failure. No dependency or lockfile change was made without resolution.

Coordination requests were posted on #370 and #371; no agreement or integration of the requested shared primitives is claimed. No requirement or DEV-025 promoted to complete.

CI for `bc9900d` ([run](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718082678)): project-state passed on Windows and Linux, Rust formatting failed on two reported differences; corrected those differences in the follow-up. Rust compilation, Clippy and tests still require exact-head evidence. No local Rust toolchain or native desktop session was available.

## Stitch V2 integration after #371 — 2026-12-11

The previous #370 head `0832241d` passed [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718592087), [native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718592115), [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718592164) and [script engine](https://github.com/JannisRln/CANexus-Studio/actions/runs/48718592104). These results predate the integrated Craft and design-system changes.

Main `89325ab6` includes the qualified staged #371 foundation and Craft dependency update #378. Merged into #370 with both parents retained; the file changes were disjoint. The launcher now uses the shared native V2 theme scope, canonical typography/spacing/radii, standard primary and quiet actions, labelled fields, semantic status, a responsive two-column form/history layout, pinned/recent grouping and the actual build version. Folder fallback uses shared controls and logical density sizing. Root and detached strips use shared PageStrip chrome and draggable page tabs; root creation remains adjacent to the tabs and outside their horizontal scrolling area. Existing stable page IDs, typed DnD, commands, recent persistence and measurement ownership are unchanged.

The new shared native_scope helper projects the existing canonical theme and density onto an individual subtree, not global legacy host state; page_tab_with_sense reuses the shared tab presentation while retaining host-owned drag behavior. Both keep the staged Craft runtime boundary: actual Craft-next components require the installed runtime/root environment, which #379 owns. Do not mount them in legacy views. #377 owns bottom-panel placement/global Widgets menu; #374 owns unified save. Coordination posted on #377 and #379. No separate theme, icon palette, dependency bump or project storage implementation added.

Renderer-less tests exercise the local style boundary, Light/Dark, Compact/Comfortable and three logical widths for launcher and page controls, and check read-only rendering. These tests are not native DPI or screenshot evidence. CI for `84223d71` ([run](https://github.com/JannisRln/CANexus-Studio/actions/runs/48742329770)) passed project-state on both platforms and script engine, but Rustfmt failed; the reported differences are corrected in the next commit. Clippy/build/tests/native acceptance must still be checked on the current head. Actual native dialog integration and the other open gates above remain outstanding.

### Originating-window Page creation

The shared V2 creation form is now available from both root and detached page strips. Detached creation uses one WindowCommand transaction over the existing validated workspace and local window placement: the new user-named empty Page joins and becomes active in the originating window; the main window retains its selection. Redocking preserves it. Invalid name, duplicate identity and stale window requests leave both models unchanged. Added a transaction regression test. The last-page deletion/save gate remains coordinated with #374. Native qualification of detached creation and tab overflow remains pending.

## Launcher V2 layout — 2026-12-13

Two-pane launcher, launcher menu/status bars, Ctrl+N/Ctrl+O, empty work-area guidance and the form-menu text-field input repair are recorded in the [validation note](native-validation/DEV-025-launcher-v2.md). REQ-UX-020 native OS dialogs remain open.
