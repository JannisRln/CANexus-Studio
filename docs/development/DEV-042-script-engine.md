# DEV-042 — Python script engine, worker foundation

Status: In Progress. Owner: script-engine session. Branch: `feat/DEV-042-python-script-engine`. This is a first increment, not a released scripting SDK.

## Requirements and implementation

| Requirement | First increment | Evidence / remaining gate |
|---|---|---|
| REQ-SCR-019, REQ-SCR-022 | Explicit Python executable; one OS process per session | Two-process exception and cancellation fixture passed on both platforms at the first PR head; new exact-head CI required. Crash isolation with concurrent recording still open. |
| REQ-SCR-001, REQ-SCR-007, REQ-SCR-024 (proposed) | Bounded headless supervisor, process state, stdout/stderr, stop, removal | Rust and Python fixtures; GUI, CPU/RAM monitoring, crash classification and automatic lifecycle wiring open. |
| REQ-SCR-002, REQ-SCR-008 (proposed) | No capture integration; output readers drop on full queues and count bytes | Bounded-reader and noisy-script tests; typed event queue and recording-under-load fixture still open. |
| REQ-SCR-011, REQ-SCR-012 (proposed) | Explicit approval; inert construction; project-relative literal resolver and canonical containment | Denied launch and relative working-directory fixtures; project configuration wiring and clone acceptance open. |
| REQ-SCR-004/005/006/009/010/025, DEV-DEC-021 | Versioned read-only IPC with a dedicated Origin::Script client and exact project/capture grants | Python round-trip and denial fixtures added; active operations, plugin namespaces, revocation of TX jobs and real OS restrictions open. |
| REQ-SCR-020, REQ-SCR-023, REQ-TEST-001 | Not implemented | Shared GUI/CLI function discovery and structured results, external editor integration open. |

No requirement status changes. Existing proposed requirements remain proposed.

## Internal design

Use the standard-library process API, with an absolute interpreter path selected by a trusted local entry point and explicit user approval for every launch. No shell, package installation, implicit execution or public SDK. The optional managed worker has a read-only service path. Preserve the interpreter path (including virtual environment symlinks); working directory is the canonical project root. Script paths are checked lexically and canonically. These checks are not a security boundary or protection against concurrent filesystem replacement.

The supervisor owns at most 16 sessions, including completed sessions. Each has two independent reader threads and a 64 by 1024-byte queue per stream (128 KiB queued payload per session, excluding channel overhead, OS pipes, thread stacks and interpreter memory). Readers drain independently of consumers; overflow drops chunks and counts bytes. Output is raw bytes, not necessarily complete UTF-8 lines. Finished slots are explicitly removed after both readers exit. Polling is nonwaiting; launching, stopping and dropping the engine belong on a control worker, not a capture or GUI thread. No interpreter startup or dependency installation occurs during project load.

**Trust boundary:** only run trusted local Python. The process inherits OS user access; it can access files, network and subprocesses. The managed Python API exposes only read queries; this does not prevent direct access to hardware or other OS resources. Stop/drop kills and reaps the direct child only; descendants can survive and retain pipes. Removal refuses while readers are active to prevent unlimited slot reuse. OS process-tree containment, stricter resource limits, runtime packaging and sandbox design remain open before untrusted execution. The caller must not construct new engines to bypass the instance limit.

The local interpreter, bounded raw output and internal IPC revision 1 are implementation defaults, not a decision on Python distribution or a stabilized public SDK. Python 3.12 is the initial CI fixture runtime only. No new Rust dependency or Cargo lockfile change.

## Verification

The local ChatGPT environment has no Rust toolchain or Git checkout connectivity. Rustfmt, Clippy, build and tests have not run locally. Standard workspace CI plus the new Script engine workflow must pass on both Windows and Linux at the exact PR head before merge. The Python-dependent tests are ignored in ordinary workspace tests and explicitly exercised by the dedicated workflow. No main integration or requirement acceptance is claimed.

## Next increment

Add typed bounded event subscriptions, a deterministic test runner, lifecycle integration with measurement stop/project close, and GUI/CLI parity. Coordinate active commands and revocation with the DEV-017 owner before exposing them. Keep native plugin and desktop changes outside this branch.

## Managed worker IPC — second increment

The existing plain launch remains available. A separately selected managed launch embeds a host-owned Python bootstrap via `include_str!`, uses isolated Python mode (`-I`), and makes `import canexus` available without installing anything into an ECU checkout. The bootstrap redirects ordinary stdout to stderr, including writes through file descriptor 1. The original stdout pipe and stdin are reserved for JSON-line IPC. No project file chooses the client identity, grants, or interpreter. Standard output is intentionally empty in managed mode; use stderr for logs.

- Request: `{"version":1,"id":1,"method":"ping","params":{}}`. The reply carries the same ID and version plus either `result` or `error: {"code": "..."}`. IDs strictly increase. Malformed, incomplete, duplicate-ID and oversized frames close the connection; unsupported methods/versions and invalid parameters yield typed errors.
- Request size at most 4096 bytes including newline, response size at most 65536 bytes, trace pages at most 64 rows. No unbounded request queue. The Python SDK serializes concurrent callers; the dedicated pipe worker processes one request at a time. Core service rate limits and authorization remain authoritative. If the shared service lock is busy, the script sees `unavailable`. Caller retry policy is not automatic.
- The owner provides the existing shared service, exact project and optional capture handle, expiry and explicit read-grant flags. Each launch connects a fresh `Origin::Script` client with only the requested read grants. IPC never accepts project/session/client identifiers from Python. Dispatch reuses the existing DEV-017 service; no alternate device path or new service interface. The pipe worker and supervisor disconnect on EOF/termination/stop; service expiry/project close remains an independent fence. Start/stop/drop must run on a control worker outside the application-service mutex. Keep an owning service Arc alive while scripts are running.
- The API is internal: `canexus.ping()`, `canexus.project_info()` (name, source IDs, generations, truncation), `canexus.trace(limit=64, after=None)` (generation, rows, cursor, truncation). The trace row kind/data are provider-defined, not decoded CAN identifiers. No TX, UDS, XCP, CANopen, event subscription, arbitrary command dispatcher, resource editing, file/network isolation or test discovery is exposed.
- Managed mode adds one pipe worker per process; an inherited pipe can still keep the thread alive and prevent slot reuse. The direct child can be killed by the supervisor. There is no independent IPC wall-clock deadline or OS process-tree containment yet. A poisoned or dropped shared service fails closed. Host providers must remain bounded/nonblocking according to their existing contract.

Example (requires explicit owner-granted project and trace read access):

```python
import canexus

print(canexus.project_info()["name"])
for row in canexus.trace(limit=16)["rows"]:
    print(row["timestamp_ns"], row["data"])
```

Tests added: bounded/incomplete frames, extra envelope fields and duplicate JSON fields; real Python process round-trip with a virtual capture and a fixture trace provider; same project/capture with no grants must receive permission_denied; ordinary output remains separate, client is removed and audit records the disconnect. These new fixtures are not yet verified.

### CI evidence

PR #305 initial head `ca76c63`: [Python worker workflow](https://github.com/JannisRln/CANexus-Studio/actions/runs/48151937867) passed on Windows and Linux; [workspace workflow](https://github.com/JannisRln/CANexus-Studio/actions/runs/48151937675) project-state jobs passed, Rust jobs stopped at two formatting differences. Commit `32380fc` applied the exact CI-reported corrections; its [Python worker workflow](https://github.com/JannisRln/CANexus-Studio/actions/runs/48153134566) also passed. Its workspace workflow was superseded/cancelled. New IPC code requires exact-head formatting, Clippy, build, workspace tests and Python worker CI; no new requirement is Verified.
