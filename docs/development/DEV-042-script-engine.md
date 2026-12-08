# DEV-042 — Python script engine, worker foundation

Status: In Progress. Owner: script-engine session. Branch: `feat/DEV-042-python-script-engine`. This is a first increment, not a released scripting SDK.

## Requirements and implementation

| Requirement | First increment | Evidence / remaining gate |
|---|---|---|
| REQ-SCR-019, REQ-SCR-022 | Explicit Python executable; one OS process per session | Two-process exception and cancellation fixture; CI required. Crash isolation with concurrent recording still open. |
| REQ-SCR-001, REQ-SCR-007, REQ-SCR-024 (proposed) | Bounded headless supervisor, process state, stdout/stderr, stop, removal | Rust and Python fixtures; GUI, CPU/RAM monitoring, crash classification and automatic lifecycle wiring open. |
| REQ-SCR-002, REQ-SCR-008 (proposed) | No capture integration; output readers drop on full queues and count bytes | Bounded-reader and noisy-script tests; typed event queue and recording-under-load fixture still open. |
| REQ-SCR-011, REQ-SCR-012 (proposed) | Explicit approval; inert construction; project-relative literal resolver and canonical containment | Denied launch and relative working-directory fixtures; project configuration wiring and clone acceptance open. |
| REQ-SCR-004/005/006/009/010/025, DEV-DEC-021 | No CANexus command/device access | Versioned IPC, exact client/session permission binding, revocation of jobs and real OS restrictions open. |
| REQ-SCR-020, REQ-SCR-023, REQ-TEST-001 | Not implemented | Shared GUI/CLI function discovery and structured results, external editor integration open. |

No requirement status changes. Existing proposed requirements remain proposed.

## Internal design

Use the standard-library process API, with an absolute interpreter path selected by a trusted local entry point and explicit user approval for every launch. No shell, package installation, implicit execution, public SDK, or service command path. Preserve the interpreter path (including virtual environment symlinks); working directory is the canonical project root. Script paths are checked lexically and canonically. These checks are not a security boundary or protection against concurrent filesystem replacement.

The supervisor owns at most 16 sessions, including completed sessions. Each has two independent reader threads and a 64 by 1024-byte queue per stream (128 KiB queued payload per session, excluding channel overhead, OS pipes, thread stacks and interpreter memory). Readers drain independently of consumers; overflow drops chunks and counts bytes. Output is raw bytes, not necessarily complete UTF-8 lines. Finished slots are explicitly removed after both readers exit. Polling is nonwaiting; launching, stopping and dropping the engine belong on a control worker, not a capture or GUI thread. No interpreter startup or dependency installation occurs during project load.

**Trust boundary:** only run trusted local Python. The process inherits OS user access; it can access files, network and subprocesses. No CANexus API is exposed, but this does not prevent direct access to hardware or other OS resources. Stop/drop kills and reaps the direct child only; descendants can survive and retain pipes. Removal refuses while readers are active to prevent unlimited slot reuse. OS process-tree containment, stricter resource limits, runtime packaging and sandbox design remain open before untrusted execution. The caller must not construct new engines to bypass the instance limit.

The local interpreter and bounded raw output are implementation defaults, not a decision on Python distribution or the future versioned IPC. Python 3.12 is the initial CI fixture runtime only. No new Rust dependency or Cargo lockfile change.

## Verification

The local ChatGPT environment has no Rust toolchain or Git checkout connectivity. Rustfmt, Clippy, build and tests have not run locally. Standard workspace CI plus the new Script engine workflow must pass on both Windows and Linux at the exact PR head before merge. The Python-dependent tests are ignored in ordinary workspace tests and explicitly exercised by the dedicated workflow. No main integration or requirement acceptance is claimed.

## Next increment

Define versioned bounded IPC with DEV-017 owner, use exact script client/project/session grants, add typed event subscriptions and revocation on stop. Then add function discovery/execution and GUI/CLI parity. Keep native plugin and desktop changes outside this branch.
