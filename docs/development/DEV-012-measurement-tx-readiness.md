# DEV-012 / DEV-010 / DEV-017 — measurement TX readiness

Branch: `feat/DEV-012-measurement-tx-readiness`; base `7e14697`. Scope: desktop owner measurement lifecycle (REQ-TX-020, DEV-DEC-027).

- Successful virtual or Vector measurement startup establishes the existing exact session/endpoint GUI grants and adapter readiness once, before scheduler dispatch. Opening a project, loading a send list or establishing readiness alone does not enqueue a frame.
- Remove Send checkbox and Arm/Disarm commands from the desktop; present worker-reported readiness. Listen-only, unavailable and faulted endpoints remain blocked. Fault/revocation is not recoverable through a queued arm command.
- Stop all first cancels scheduler jobs and withdraws unclaimed adapter requests. The owner service records the stop, cancels active operations and revokes protected operation approvals without restoring or revoking healthy ordinary channel readiness. Existing external service emergency-stop/disarm contracts remain conservative.
- CANopen per-operation consent remains required; the virtual SDO client now requires existing measurement readiness and cannot re-enable it; script/plugin/MCP grants, hardware probe CLI and public service API migration are outside this increment. Native adapter acceptance remains pending.

Authored capture/GUI regressions cover readiness with no arm command, idle start, explicit send after Stop all, refusal after revocation and Vector mock open/stop. Local Rust toolchain and Git network unavailable; no local fmt, Clippy, build or test results claimed. Exact-head workspace, native desktop and hardware mock CI required. Do not mark DEV-012/010/017 Done.
