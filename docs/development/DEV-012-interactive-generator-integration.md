# DEV-012/025 — Interactive Generator integration contract

Status: requirements and integration handoff only; no new runtime, renderer or persistence implementation in this branch. No tests marked passed for IG. Owner direction 2026-12-09; REQ-TX-021–028. The post-v1 waveform/XCP generator (DEV-014/015) is not promoted or replaced by this interactive editor.

## Package H checkpoint (2026-12-12)

The original handoff below is historical. #349 portable configuration and #359 measurement-scoped runtime are integrated on baseline `268b8015`; the current provider uses `builtin.send`. The standalone renderer is present but is not instantiated by the production shell. Draft [#384](https://github.com/JannisRln/CANexus-Studio/pull/384) improves the reachable legacy editors and standalone renderer without changing shared TX, project or selection contracts. No acceptance gate for REQ-TX-020–028 is promoted. Existing standalone runtime fixtures are not a production-shell end-to-end test. Remaining gates include generation-scoped instance/row mapping, owner removal and acknowledged cancellation, exact DBC revision binding, portable sequence/trigger references, group and event-driven UI dispatch, lossless configuration clipboard, and Save/Restore without TX. The legacy list-load pending-command race documented in `send_panel.rs` and bounded row-stop queue failure are not corrected by this UI increment. Native theme/DPI, screenshots, timing and performance evidence remain open. No physical transmission performed.

## Verified baseline and integration blockers

Main at `de2bab66bbd97f2825fbbd94330a343874074ad3`: the desktop has one global `SendPanel` in main.rs; project_pages.rs lists `builtin.send` as Transmit; SendPanel initializes row IDs from 1, owns sequence drafts, and publishes a complete row registry. Trigger selection consumes its row names. A second uncoordinated SendPanel would collide and overwrite the registry. send_list_file.rs exports DBC rows as literal encoded frames and resolves sequence references by name, so it is not a suitable lossless widget codec. Existing tx_service.rs and TxLink own session authorization and cancellation; the Send panel already displays measurement-bound readiness instead of a separate Arm button. Reuse and verify REQ-TX-020 across producers rather than bypassing internal arm gates. Existing waveform generator is a separate incremental scope.

All six observed open PRs touch main.rs; #342/#343/#344/#346/#347 also touch project_pages.rs. #344's combined head `670f8335` is based on older feature snapshots, with Windows/Linux formatting failure and Linux Wayland AT-SPI failure. #342 exact head workspace passed; #343 had no exact-head Actions run returned; #345 exact-head CI passed; #346 was running at first inspection; #347 draft was updated during review. These are prerequisite observations, not IG acceptance. Do not edit the existing integration branch or merge a subset of its parents without coordinating its owner.

## Shared contract and ownership

| Workstream | Owns | Handoff |
|---|---|---|
| IG integration lead | main.rs, project_pages.rs, common widget catalog and shared workspace transaction hooks in IG scope | one reconciled integration base after native window/catalog/configuration PRs; exact-head and exact-main gates |
| TX runtime (DEV-012/017/010) | tx_service, send_engine, capture TX worker, scheduler and cancellation tests | stable instance/row/job ownership; aggregate versioned registry; owner removal, global barrier, live validated payload revision; preserve protocol-specific authorization |
| IG UI (DEV-012/025) | send_panel, sequence and trigger editor integration | render independent IG states through shared service; commands and status only; no local scheduler/arming; keep existing Send features |
| DBC editor (DEV-011/035) | send_model, DBC resolution and encoder tests | exact resource revision, logical channel, message/format identity, signal ranges/values and encoded bytes; no silent substitution |
| Persistence (DEV-029) | portable IG configuration codec, project storage validation, legacy send-list adapter | stable opaque widget payload; round-trip definitions and references, no runtime state; atomic explicit save through ADR-014 |
| Independent QA | native scripts, deterministic fixtures and review | exact source SHA, OS/backend, raw artifacts, requested/observed TX counts, failures and limitations |

These are work boundaries, not claims that separate agents have been started. Cross-owned interfaces require agreement and the integrator owns shared-file edits. Branches may proceed independently on non-overlapping modules after contract review. Re-read current PR heads and check active branch ownership before committing.

## Parallel implementation handoffs (2026-12-09)

- [#349](https://github.com/JannisRln/CANexus-Studio/pull/349) is Agent 4's persistence draft, using `GeneratorConfig` and `builtin.interactive_generator`. Adopt the canonical key and legacy compatibility alias below. Review legacy sequence preservation, DBC revision validation and exact-head CI before adoption. Initial `38aa80d` source contains duplicated definitions/trailing fragments; reported to the owner, not merged.
- [#350](https://github.com/JannisRln/CANexus-Studio/pull/350) independently implemented atomic DBC payload replacement (REQ-TX-023), but is **closed, superseded and not merged**: Agent 1's runtime branch `feat/DEV-012-interactive-generator-runtime` at `7484cffe` implements the same replacement plus frame/on-change support and deterministic tests. Avoid duplicate patches; transfer useful regression scenarios (valid+invalid same-set edit, invalid mux switch, unchanged job identity) into the runtime review. CI still unverified.
- [#351](https://github.com/JannisRln/CANexus-Studio/pull/351) is Agent 2's standalone UI draft: stable per-instance renderer, virtual rows and explicit intent output; host binding and DBC/sequence integration are not implemented. Review exact head and use the authoritative runtime/portable model; no independent scheduler.

## Design choices to implement and review

- Use Agent 4's canonical type ID `builtin.interactive_generator` (see #349), title Interactive Generator; do not expose a parallel Send widget. Resolve legacy `builtin.send` as a compatibility alias with the same renderer; preserve saved widget identity and custom title. Convert explicitly on save only with validated portable definitions; preserve recoverable opaque legacy data if conversion fails. Keep standalone send-list import/export for interchange, not as the page storage codec. Preserve sequence and trigger editor functionality, including their explicit start conditions and reference integrity. Do not repurpose the post-v1 waveform feature as a requirement for this integration.
- Use project widget instance ID plus stable row/sequence definition ID as portable identity; runtime maps to generation-scoped job IDs. Preserve across moves and restores; never use page, viewport, label or position as ownership key. A single authoritative registry publishes combined bounded definitions with revision fencing. Duplicate with fresh instance identity, remap internal references, retain explicitly external references only when valid, and never copy jobs or permissions. Missing/deleted references remain visible, invalid and non-executable; no name-based retarget.
- TX runtime lives with measurement service, not rendering; hidden and moved views must not be required for worker progress. Require explicit validated row/sequence start, logical channel resolution and current endpoint/client/session grant. Measurement readiness alone does not start IG rows. Explicitly configured measurement-start automation follows REQ-TX-020; restore itself never fires it. Keep protected operation-specific and external-client authorization. No additional GUI arm action.
- Validate a live signal edit as a complete candidate payload off the scheduling hot path; atomically install at next eligible dispatch boundary for the same running job and session. No period/phase reset, partial bytes or unrelated job changes. Invalid user input leaves the last validated effective payload unchanged and clearly labeled; a missing/revoked binding or stale resource generation stops affected dispatch rather than continuing stale data. Report pending, effective revision and request/confirmation provenance. No promises to recall driver-accepted frames.
- Persist only versioned portable definitions: logical channel key, manual ID/format/DLC/bytes, or project-relative DBC resource identity/revision and message identity, signal values and timing, stable definition identities and allowed trigger/sequence references. Validate size/count limits; resolve channel and DBC only on load/use. Unknown version or missing source is recoverable and non-transmitting; preserve opaque data. Never persist runtime IDs, readiness, enabled automation latch, active/pending jobs or native absolute geometry. Configured row eligibility is not a start command. No-op save preserves bytes; no ECU runtime files.
- Global Stop all is a measurement-owned barrier, available from shell without an IG, unaffected by full normal command queue. It fences previously queued starts and stops current/pending work and any automatic producer capable of re-enqueuing that work until explicit new intent. New ordinary explicit starts may use still-ready endpoints; Measurement Stop instead revokes readiness and generation. Await completion/ack or show outstanding/uncertain state and fail closed. Report driver-accepted requests separately. No auto-resume on reconnect, re-open or new session.
- Single capture observation path drives Trace, recorder, Signal Explorer and Bus Statistics. Use confirmed TX observation as available, retain request/failed events as status rather than fabricating bus traffic, and do not double count an adapter echo. Offline/replay views do not send on physical hardware without separate authorization.

### Lifecycle transaction semantics

| Action | Definition / identity | TX effect |
|---|---|---|
| Add widget / open project / restore layout | new or restored identity, idle validated draft | no command, permission or job |
| Move page / dock / float / maximize / hide tab | same identity and state | no stop/restart |
| Close detached native window and reattach surviving widgets | same identity and state | no stop/restart |
| Duplicate | fresh identity, copy portable definitions, remap internal refs | idle; original jobs untouched |
| Explicitly close/remove IG or remove containing page | invalidate instance definitions, cancel via service before releasing state; deletion pending until acknowledgement | owned active/pending jobs stop; other instances continue; refuse dangling trigger starts |
| Cancel a single row | definition retained | only owned job stopped; stale starts fenced |
| Global Stop all | definitions retained | all TX producers fenced/cancelled; ready channels can accept new explicit intent |
| Measurement Stop / project close / disconnect / bus-off | invalidate affected session generation/endpoints | reject stale commands, withdraw pending dispatch and no automatic restart |

## End-to-end acceptance matrix

Run with a temporary portable project, fixed DBC golden vectors (including signed, multiplexed and CAN FD values), at least two unique manual frame IDs, two distinct IG IDs, virtual measurement and independent recording destination. Record exact checked-out SHA, OS/backend, source data/fixture hashes, observed counts, timestamps and any gaps. These are required tests, **not executed results**.

| Case | Action and acceptance oracle | Current evidence |
|---|---|---|
| IG-E2E-01 | Open root-only project; no measurement, frames, jobs or driver operations; create named pages explicitly | Open |
| IG-E2E-02 | Add two IGs via same catalog; distinct instance/row identities, independent edits and no second Transmit entry | Open |
| IG-E2E-03 | Configure manual Classic/FD and DBC messages; compare known encoded bytes; invalid raw/physical/mux input blocked | Open |
| IG-E2E-04 | Start virtual measurement; readiness only; no IG frame until explicit send; listen-only refused | Open |
| IG-E2E-05 | Send one-shot and cyclic jobs in both widgets; verify per-owner counts, deterministic period policy and sequence/trigger preservation | Open |
| IG-E2E-06 | Edit active DBC signal; assert last validated old revision before boundary and complete new bytes after it, unchanged job identity/phase and other IG; invalid edit visible | Open |
| IG-E2E-07 | Compare confirmed TX observations against Trace, recording independently reopened, decoded signals and per-channel TX counters; replay passive or explicitly virtual; no duplicate observations | Open |
| IG-E2E-08 | Move between pages and native windows; float/maximize/redock and hide while cycling; no missing or extra job starts due to workspace action. Duplicate idle. Remove one IG and assert only its jobs stop | Open |
| IG-E2E-09 | Global Stop all with hidden widgets, saturated normal queue and a pending trigger/sequence/protocol start; no later new dispatch until explicit intent. Then Measurement Stop revokes readiness, acknowledges shutdown and rejects stale generation; distinguish already driver-accepted requests | Open |
| IG-E2E-10 | Save project, close and reopen; compare stable IDs/definitions/DBC refs, dock intent and no-op bytes; zero automatic IG TX at restore and at new measurement until explicit intent; missing/changed DBC is recoverable, blocked | Open |
| IG-E2E-11 | Saturate commands/outbox, reject invalid edit, disconnect/bus-off mid-cycle and race pending start with remove/stop; bounded queues, visible loss/error, no stale dispatch or auto-resume; other eligible consumers unaffected per service policy | Open |

Run headless deterministic scheduler/registry tests and native Windows HWND/UIA and Linux X11/Wayland tests where supported; record unsupported native operations as capability limits, not passes. Native cross-window drag, monitor topology and accessibility require actual native evidence. Use existing CI with formatting, Clippy -D warnings, workspace build/test, native desktop and project-state checks. Require independent code review if agents are available, exact PR revision and merge-base reconciliation, then exact main verification. Virtual and mock fixtures do not qualify physical hardware; track physical disconnect, bus-off and timing qualification separately.
