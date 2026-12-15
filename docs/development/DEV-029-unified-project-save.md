# DEV-029 / DEV-025 — Unified project save

Status: In Progress, core and desktop increment, not yet integrated or qualified.
PR: #374. Branch: feat/DEV-029-unified-project-save.
Current integrated base: 81e10718735f26d3d8f561a10004fce4aa37e4bf
(merged #370 launcher/page navigation; #371 native V2 and #378 Craft foundation).

## Scope and contract

ADR-013 and ADR-014 are authoritative. Reuse `WorkspaceEdit`, the existing
format-preserving manifest editors and `PageStore`; no new storage layout.
User-local mapping/navigation stores remain outside this operation. No new
plugin format or measurement-fragment schema is invented.

- One `ProjectSaveDraft` contains a complete workspace and optional logical
  channel and Python-reference edits. `saved_draft` returns the retained
  baseline; `dirty_state` reports changed page and channel identities,
  page order and the script-reference list. Active page/tab selection is
  excluded.
- `save_project` is a synchronous headless worker API, not a GUI-thread
  operation. Reuses one cooperating lock across root and page edits, prepares
  both changed manifest sections and preflights page changes before publishing.
  Root writes precede deterministic page publication. No global atomicity.
- `ProjectSaveReport.files` lists actual per-file publication attempts
  (Created/Updated/Removed or error) in publication order. No-op and external
  refresh entries are not reported as writes. An outer error occurs before
  page publication; a page error may follow completed manifest/page writes.
  Prepared script metadata is returned even if later page publication fails.
- Retain the mutated editor and submitted page draft on every result.
  Successful root edits update their baselines; partial page retries reuse the
  original submitted snapshot without overwriting newer in-memory GUI edits.
  Disconnected workers and root conflicts require explicit reload before retry.
- `discard_draft` reloads the current disk baseline; failed reload preserves
  the editor. It cannot undo files published in an earlier partial save.
- Root-manifest conflicts are conservatively refused by exact byte comparison;
  existing page three-way merge and partial-retry behavior are reused.
  Unknown fields that cannot be safely patched remain a refusal rather than
  data loss. No-op does not create project directories.

## Desktop / shared design-system integration

- `ProjectUi` replaces its independent workspace, channel and script-save
  workers with one portable-project worker. Configuration edits stage in
  memory; the Script Manager supports editing multiple staged references
  and discarding the script draft independently. Script execution remains
  gated while references are dirty, with committed authorization/runtime
  boundaries preserved.
- The existing checked `CommandId::SaveLayout` is retained internally for
  standalone layout fixtures; File > Save Project, Ctrl+S, toolbar and
  project command palette route to the same project-save operation. There
  is no separate regular project Save Layout or Save Measurement Channels
  action. Standalone layout presets remain independent.
- Root-only saves and last-page removal use `None` for the portable graph;
  the private empty host sentinel is never persisted. Nonempty page removal
  requires existing explicit confirmation.
- The close guard includes configuration drafts and interrupted saves, with
  Save/Discard/Cancel. Project switching is blocked until save/discard; cancel
  leaves the project open. Discard after partial/conflicted publication reloads
  the disk on a worker; no blind rollback of already published files.
- Running measurement/replay blocks dirty configuration saves; layout-only
  saves preserve the existing runtime. The X11 startup workflow checks one
  save for both channels and pages, then Ctrl+S no-op during capture.
- V2 native adapters are used for save/discard buttons, modal dialog, scoped
  measurement configuration and semantic status/error feedback. The existing
  legacy docking host remains in place. Do not mount Craft-next components
  before the actual RootEnv/runtime from #379 is installed; no independent
  token palette, icons, density or docking library is introduced.
- #377 (application shell) and #379 (Craft host) have overlapping shell files.
  Coordination comments posted; merge/reconcile the precise save/close
  command changes before either branch is integrated. Native title/dirty
  indicator and full Craft-next production migration remain shell/host work.

## Traceability and evidence

| Requirement | This increment | Evidence |
| --- | --- | --- |
| REQ-PROJ-011 / ADR-013 | Portable pages, final-page deletion, no local selection changes | Existing PageStore tests and final-page regressions; new execution pending |
| REQ-GIT-003/004 | Scoped TOML patchers, one manifest publication, no-op | Root-only and combined-save regressions |
| REQ-GIT-005/006 | Existing page validation/merge; manifest conflict refusal | Invalid participant, page conflict, external root tests |
| REQ-GIT-007 | Shared cooperating lock; per-file outcomes; retry and reload | Combined injected failure and existing partial-page failure regressions |
| REQ-GIT-008/009 | Existing worktree isolation and local state separation retained | Existing regressions; combined worktree and native qualification pending |
| REQ-UX-023 (accepted via #370) | Single checked desktop save, dirty configuration, close guard | New desktop worker regressions and amended X11 workflow; pending execution |

Previous exact PR head `827bb3d4` passed [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48717977508)
and [script engine](https://github.com/JannisRln/CANexus-Studio/actions/runs/48717977496).
These are evidence for the earlier core increment only, not for current
desktop integration or the new file-outcome API. Later intermediate runs
were superseded by branch updates. The current head requires fresh
Windows/Linux Rustfmt, Clippy, locked builds/tests and native desktop checks.

## Remaining acceptance gaps

- Unified portable Undo/Redo across workspace, channels and scripts (existing
  bounded channel history remains; no runtime/engineering action is undone).
- Per-widget dirty detail, native title indicator, finer phase progress,
  modal project-switch intent and independent
  root-manifest field merge.
- Additional Git-worktree, process-interruption/recovery, multi-file injected
  fault, plugin/provider persistence and native theme/density/DPI/accessibility
  qualification. Plugin-specific schemas need their authoritative owners.
- Native actual Craft-next host integration and reconciliation with #377/#379.

No requirement status changes. No local Git checkout, Rust toolchain or
network access from the execution container. No local test or native screenshot
claim. Do not merge until required exact-revision CI and integration review succeed.

## Desktop integration checkpoint (2026-12-12)

The previous exact head `2a882f58` passed [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/48817210174), [desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/48817210215), [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/48817210322) and [script](https://github.com/JannisRln/CANexus-Studio/actions/runs/48817210384). Main subsequently advanced via #373 and #379 to `268b8015`. The two-parent reconciliation `ded98e6e074b8bf447406f460e9df9b96acffb03` preserves all 20 exact save hunks in main.rs, project_pages.rs and the X11 workflow and the six other save blobs unchanged. The patch also reproduces the old PR head exactly on its old base. Verified the full tree delta is confined to the nine original PR paths, then updated the existing branch without force. The new renderer and Inspector/selection contracts coexist with the save worker and its close guard; no alternate renderer or storage system reintroduced. Combined-code CI was initiated but still pending at inspection; the final documentation-inclusive head needs its own checks. Keep draft until exact-revision qualification and main health are verified.

Remaining gates above are still applicable, except that the actual Craft-next production host is now integrated on main and reconciled into this branch; native qualification of the combined save path is not yet complete. DEV-029/025 remain In Progress.

## Post-merge regression follow-up (2026-12-12)

#374 is integrated as `9ba85e6e` (see BACKLOG). This follow-up starts
from main `deb01b783bbacc5f816bb70cc73359b53486f523` and retains the
existing `WorkspaceEdit::save_project` contract and native Craft host.

- Fixed a validation bypass: a previously referenced script could be added
  again because retained references skipped duplicate validation. Changed
  reference lists now reject duplicate entries before publication. An
  unchanged missing reference remains recoverable and is not deleted or
  opened merely because another configuration participant is saved.
- Added combined-save regression fixtures for duplicate retained references
  (no manifest or page publication), malformed external manifest and failed
  reload (retained baseline and draft, explicit repair/reload/retry), and
  two actual Git worktrees with distinct resource contents and independent
  root/page saves, reopen and clean no-op Git status. A further fixture
  retains an unavailable widget's opaque configuration and version through
  a channel-only manifest save and reopen without rewriting its page.
- Traceability: REQ-PROJ-011/012, accepted REQ-UX-023; proposed
  REQ-GIT-003/005/006/008, REQ-PATH-003/010 and REQ-SCR-012. The DBC
  fixture tests resource path isolation, not DBC parsing or hardware.
  No requirement status is promoted.
- Local Git 2.47.3 fixture command smoke test passed (init, worktree add,
  separate resource commits and clean status). Local repository checkout
  failed DNS; no Cargo, Rustfmt, Clippy, Rust build/test or native GUI
  run. Exact-head workspace/native CI and review remain required.
- Remaining: independent root-field three-way merge, full multi-file
  interruption recovery, native dirty/switch/reopen/monitor acceptance,
  provider-specific configuration and portable IG sequence/trigger
  references with DEV-012/025; script activation belongs to DEV-042.
  Non-page fragment schemas are not approved; no alternate persistence
  mechanism introduced. Physical and platform-specific acceptance open.

## CI repair and conservative root formatting rebase (2026-12-12)

- Exact previous head `fe9c782f`: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/49027430442) passed both project-state jobs and failed both Rust formatting jobs. Clippy, build and tests did not run. [Script engine](https://github.com/JannisRln/CANexus-Studio/actions/runs/49027430445) passed. Applied the two exact rustfmt hunks in `e66a6a32`. Main `2b3fa56d` reconciled without source overlap.
- The combined save now rebases a root text-only change if the **entire**
  parsed TOML table, including unknown data, is equal. Existing disk text
  is the patch base. A no-op refresh publishes nothing; an edited root
  still checks exact disk bytes before replacement. Failed preflight leaves
  the original baseline and draft unchanged. Existing separate compatibility
  helpers keep their conservative byte-conflict behavior.
- Semantic root changes remain conflicts, including independent known-field
  edits: desktop currently applies submitted channels rather than a merged
  root snapshot. Full three-way typed merge requires that coordinated GUI
  contract; no stale measurement definitions or resource revisions are
  silently accepted. No new schema, command, or writer.
- Added deterministic fixtures for text-only refresh/rebase, preflight refusal
  without baseline advance, and opening a fresh editor after injected
  manifest-only publication. The latter proves explicit recovery from a
  consistent on-disk prefix when executed, not a process-kill/power-loss test
  or durable unsaved-draft recovery.
- REQ-UX-023; proposed REQ-GIT-003/006/007 and REQ-PATH-010: additional
  coverage only. Native validation explicitly opted in per CI.md. No local
  Rust toolchain or checkout (DNS failure reconfirmed); fresh exact-head
  workspace, script and native desktop evidence required. No status promoted.

## CI repair checkpoint

Exact head `72abcfe4` passed both project-state jobs and the script-engine workflow ([49029357926](https://github.com/JannisRln/CANexus-Studio/actions/runs/49029357926)). Both workspace Rust jobs stopped at two formatting differences ([49029358600](https://github.com/JannisRln/CANexus-Studio/actions/runs/49029358600)); fixed exactly in `353bd353`. Native desktop ([49029357867](https://github.com/JannisRln/CANexus-Studio/actions/runs/49029357867)) passed Linux; Windows was cancelled. No full Rust or native qualification claim. Main `377048b5` contains a disjoint DEV-025 documentation update; reconcile without overwriting it. Fresh exact-head checks remain required.

## Missing ELF / externally edited project regression (2026-12-15)

Scope: DEV-029/025, REQ-PROJ-007 (Proposed), REQ-GIT-003–007 (existing
requirements), REQ-GIT-014/015 (Accepted), ADR-013/014. The existing
`WorkspaceEdit` and `PageStore` remain authoritative. No new writer,
resource search policy, hardware authorization, or persistence format.

Static root-cause findings against main d17ee937:

- A missing regular resource is an item-level error in `resolve_lists`.
  It remains in the manifest and does not by itself reject an explicit
  page save. Do not equate `is_clean_of_errors` with save eligibility.
- Legacy Trace time-filter preferences are normalized by the renderer
  after the original projection baseline is encoded. An unchanged page
  can therefore acquire a false portable change. Normalize the projected
  preferences using the same restore path before capturing the baseline;
  retain the original WidgetInstance payload until an actual edit.
- The GUI marked every outer save conflict as recovery-required, even
  when the submission matched the retained baseline. Keep the reload gate
  for stale disk bytes but do not manufacture a dirty draft. A real draft,
  existing incomplete save or failed dirty-state comparison remains guarded.

Regression tests added (not yet executed in this session):

| Test | Contract |
| --- | --- |
| `missing_elf_is_not_a_dirty_draft_or_workspace_save_blocker` | Missing resource diagnostic, byte-identical no-op, page-only save, external root conflict preserves draft and bytes, explicit reload |
| `elf_filesystem_changes_do_not_modify_the_portable_draft` | Existing metadata watcher observes create, replace, rename and delete; no project writes |
| `legacy_trace_projection_with_missing_elf_is_clean_until_edited` | Actual Trace restore/capture round trip; preserve old widget payload; explicit edit saves only page |
| `missing_elf_and_clean_root_conflict_do_not_prevent_reload_or_close` | Desktop ProjectUi worker, clean no-op, stale baseline separated from dirty state, reload and close |

The synthetic ELF files in the watcher test are filesystem fixtures, not
valid firmware or ECU authorization evidence. The reported user's exact
TOML/YAML and native application state are unavailable; the two defects
above are confirmed by source inspection, not a reproduction of that
specific workspace. Root semantic merge remains conservatively refused.
There is no automatic config-directory/YAML merge in this increment.
The current XCP modular contract uses TOML; do not assume arbitrary YAML
is a supported project object. #462 and #466 own overlapping symbol and
artifact lifetime work. Retain their revision gates and reconcile the
narrow ProjectUi/ProjectPages changes before integration.

Verification: no local checkout (DNS failure), Rust toolchain, native
GUI, UNC share or ECU fixture. Require locked exact-revision Windows/Linux
workspace CI, native desktop and layout recovery where triggered, plus
the remaining external edit, network and XCP authorization acceptance
tests. No requirement or DEV status promoted.

### Continuation: root manifest observation

PR #469 initial head ddc3c9c8: [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/49575202955) passed both project-state jobs and failed both Rust jobs at Formatting (two differences in tests). Applied the exact rustfmt corrections in 73d7f3d8 and 7d27afd7. [Native desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/49575211740), [Windows recovery](https://github.com/JannisRln/CANexus-Studio/actions/runs/49575203341), and [Script engine](https://github.com/JannisRln/CANexus-Studio/actions/runs/49575202916) passed that initial head only. Clippy, workspace build and Rust tests were not reached in the failed workspace jobs.

`WorkspaceEdit::manifest_watch` snapshots the retained exact root bytes (bounded to 1 MiB by the existing reader). The existing single in-flight project-resource scan checks the manifest even for root-only projects, at its existing two-second cadence after completion. No extra thread per resource, no GUI-thread filesystem access, no implicit writes or dirty-state mutation. A missing, unreadable, linked or oversized manifest produces an error observation. A change produces a reload warning; local drafts and the save-time optimistic check remain authoritative. After an explicit successful save, reload or open, the baseline is replaced. Scan results are fenced both by the open-project generation and the exact baseline Arc identity; stale results from a prior save cannot replace a new root observation.

Conservative safety: a known changed or unavailable root blocks new XCP artifact selection and revokes tracked snapshot monitors, including when the old ELF itself is unchanged. Byte changes include comments; this intentionally errs on the side of requiring reload. The existing per-resource monitor and TX/measurement gates remain in place. This is asynchronous detection, not instantaneous or atomic ECU fencing; existing host wakeup, complete in-flight request handling and #466/#462 integration still require qualification.

Four additional tests (not yet run locally) cover exact root edits/deletion/reappearance and immutable baselines, root-only desktop scanning, old baseline scan result rejection after save, and tracked snapshot revocation after external ELF reference change. Existing previous-project scan fixture also covers stale manifest result rejection. No valid ELF or ECU traffic is used in the snapshot fixture.

Remaining: automatic clean-object adoption, discovery and exact per-object modular TOML change observation, supported YAML resource semantics, independent root three-way merge, explicit conflict actions, interactive resource resolution, network interruption/UNC qualification. The existing scanner is serialized and bounded in bytes and worker count, not in OS I/O latency; an unavailable network share can delay completion. Do not claim real-time detection or a full native user-workflow pass from unit tests. No requirement or DEV status promoted.

### Fix-and-merge checkpoint (2026-12-15)

The second workspace CI run [49585385601](https://github.com/JannisRln/CANexus-Studio/actions/runs/49585385601), head ff4e2eeb, passed project-state on both OSes but stopped at the import layout in project_ui.rs. Applied the exact rustfmt output in b98e46fb; Clippy, workspace build and tests did not run in that CI. Native [49585385570](https://github.com/JannisRln/CANexus-Studio/actions/runs/49585385570) passed Windows and failed Linux in the CANopen descriptions fixture: expected SDO write/readback 42, actual Unauthorized. This fixture uses a virtual network without an opened project; no root observation runs in that case. The exact cause is unconfirmed; require a fresh native pass, do not relax authorization or assertions. Windows recovery and script engine passed at ff4e2eeb. Main d0933079 incorporated, preserving unrelated Trace work and all STATUS entries. Local Git DNS and Rust toolchain still unavailable. Review and exact-current-revision gates remain mandatory before integration.
