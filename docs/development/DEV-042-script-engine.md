# DEV-042 — Python script engine, worker foundation

Status: In Progress. Owner: script-engine session. Branch: `feat/DEV-042-python-script-engine`. This is a first increment, not a released scripting SDK.

## Requirements and implementation

| Requirement | First increment | Evidence / remaining gate |
|---|---|---|
| REQ-SCR-019, REQ-SCR-022 | Explicit Python executable; one OS process per session | Two-process exception and cancellation fixture passed on both platforms at the first PR head; new exact-head CI required. Crash isolation with concurrent recording still open. |
| REQ-SCR-001, REQ-SCR-007, REQ-SCR-024 (proposed) | Bounded headless supervisor, process state, stdout/stderr, stop, removal | Rust and Python fixtures; GUI, CPU/RAM monitoring, crash classification and automatic lifecycle wiring open. |
| REQ-SCR-002, REQ-SCR-008 (proposed) | No capture integration; output readers drop on full queues and count bytes | Bounded-reader and noisy-script tests; live CAN subscription now implemented, independent-consumer loss fixture added; recording-under-load fixture still open. |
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

Integrate the script and test lifecycle with measurement stop/project close, add GUI test management, extend module-specific events, and qualify GUI/CLI parity. Coordinate active commands and revocation with the DEV-017 owner before exposing them. Keep native plugin and desktop changes outside this branch.

## Managed worker IPC — second increment

The existing plain launch remains available. A separately selected managed launch embeds a host-owned Python bootstrap via `include_str!`, uses isolated Python mode (`-I`), and makes `import canexus` available without installing anything into an ECU checkout. The bootstrap redirects ordinary stdout to stderr, including writes through file descriptor 1. The original stdout pipe and stdin are reserved for JSON-line IPC. No project file chooses the client identity, grants, or interpreter. Standard output is intentionally empty in managed mode; use stderr for logs.

- Request: `{"version":1,"id":1,"method":"ping","params":{}}`. The reply carries the same ID and version plus either `result` or `error: {"code": "..."}`. IDs strictly increase. Malformed, incomplete, duplicate-ID and oversized frames close the connection; unsupported methods/versions and invalid parameters yield typed errors.
- Request size at most 4096 bytes including newline, response size at most 65536 bytes, trace pages at most 64 rows. No unbounded request queue. The Python SDK serializes concurrent callers; the dedicated pipe worker processes one request at a time. Core service rate limits and authorization remain authoritative. If the shared service lock is busy, the script sees `unavailable`. Caller retry policy is not automatic.
- The owner provides the existing shared service, exact project and optional capture handle, expiry and explicit read-grant flags. Each launch connects a fresh `Origin::Script` client with only the requested read grants. IPC never accepts project/session/client identifiers from Python. Dispatch reuses the existing DEV-017 service; no alternate device path or new service interface. The pipe worker and supervisor disconnect on EOF/termination/stop; service expiry/project close remains an independent fence. Start/stop/drop must run on a control worker outside the application-service mutex. Keep an owning service Arc alive while scripts are running.
- The API is internal: `canexus.ping()`, `canexus.project_info()` (name, source IDs, generations, truncation), `canexus.trace(limit=64, after=None)` (generation, rows, cursor, truncation). The trace row kind/data are provider-defined, not decoded CAN identifiers. No TX, UDS, XCP, CANopen, arbitrary command dispatcher, resource editing, file/network isolation or test discovery is exposed.
- Managed mode adds one pipe worker per process; an inherited pipe can still keep the thread alive and prevent slot reuse. The direct child can be killed by the supervisor. There is no independent IPC wall-clock deadline or OS process-tree containment yet. A poisoned or dropped shared service fails closed. Host providers must remain bounded/nonblocking according to their existing contract.

Example (requires explicit owner-granted project and trace read access):

```python
import canexus

print(canexus.project_info()["name"])
for row in canexus.trace(limit=16)["rows"]:
    print(row["timestamp_ns"], row["data"])
```

Tests added: bounded/incomplete frames, extra envelope fields and duplicate JSON fields; real Python process round-trip with a virtual capture and a fixture trace provider; same project/capture with no grants must receive permission_denied; ordinary output remains separate, client is removed and audit records the disconnect. The managed Python round-trip and denial fixtures passed on both platforms at `af2e9d5`.

### CI evidence

PR #305 initial head `ca76c63`: [Python worker workflow](https://github.com/JannisRln/CANexus-Studio/actions/runs/48151937867) passed on Windows and Linux; [workspace workflow](https://github.com/JannisRln/CANexus-Studio/actions/runs/48151937675) project-state jobs passed, Rust jobs stopped at two formatting differences. Commit `32380fc` applied the exact CI-reported corrections; its [Python worker workflow](https://github.com/JannisRln/CANexus-Studio/actions/runs/48153134566) also passed. Its workspace workflow was superseded/cancelled. New IPC code requires exact-head formatting, Clippy, build, workspace tests and Python worker CI; no new requirement is Verified.

## Live CAN and callbacks — third increment (historical API)

Partial REQ-SCR-003/008/009/014, no change to requirement acceptance status.

- The trusted owner may select one exact source of a CAN capture when launching a managed worker (`ScriptAccess.can_source`). The binding grants only `ReceiveCapture(source)` on the exact session generation. An unavailable source or non-CAN capture fails startup. Python cannot choose another source or capture.
- Uses the existing typed capture subscription (one queued shared batch) rather than a parallel event pipeline. At most one partially consumed budgeted batch is retained per worker and one copied response of at most 32 CAN observations. No callback or JSON encoder runs in the capture hot path. The Python consumer reads cumulative overflow and pending counts, including the partially consumed batch. Dropped newest batches follow the core policy; producer-side loss and recording evidence remain separate.
- `poll_can(limit=32)` checks the existing service authorization for each dequeue under the service guard, rejects stale/expired/revoked access, and releases the subscription on authorization failure or worker close. Local polling is capped at one successful attempt per 10 ms; this is a script-specific limit, not a new service-wide rate policy. Busy service returns `unavailable`. The current integration uses the service's existing `verify_approval` check, not a new public dispatcher operation or per-poll audit record. No changes to the service itself. A permission revoked while a worker is idle is enforced at its next poll; automatic proactive teardown on project/measurement stop remains open.
- Frame records preserve source, sequence, channel, direction, standard/extended ID, Classic/FD flags, DLC, data, raw ticks, domain, resolution, origin and quality. Elapsed nanoseconds are not UTC. Numeric source IDs are process-local; portable logical channel binding remains open.
- `canexus.run(on_frame=..., on_timer=..., on_loss=..., interval_ms=100, poll_ms=20, stop=...)` invokes synchronous callbacks serially on the Python thread. It retries only busy/rate-limited poll results, reports cumulative subscription loss before delivering a page, skips missed timer periods, and propagates callback or permission errors. Timer scheduling uses host monotonic time, not deterministic simulation or replay time. It does not imply hard real-time timing or lossless delivery. A script that stops in the middle of a returned page voluntarily discards the remainder.
- Tests: a real Python process consumes a virtual CAN fixture while an independent core consumer receives every observation, verifies exact overflow, typed payload, timer callback and rejection after owner revocation. Existing no-grant fixture also checks live receive denial. Independent consumer is not a recorder, so recorder-under-load acceptance remains open. Signal callbacks are added in the fourth increment below; other module-specific events remain open.

```python
import canexus

def on_frame(frame):
    print(frame["can_id"], frame["data"])

def on_loss(total):
    print("Script subscriber lost", total, "events")

canexus.run(on_frame=on_frame, on_loss=on_loss)
```

Previous head `af2e9d5`: [Python worker CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48153963333) passed on Windows/Linux, including the read-only IPC round trip. [Workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48153963330) project-state jobs passed; Rust jobs failed at formatting. Commits `48a2ab1` and `354c922` apply the reported formatting changes. The new CAN callback increment needs fresh exact-head CI. No local Rust toolchain is installed; no merge or requirement completion is claimed.

## DBC signals and callbacks — fourth increment (historical API)

Partial REQ-SCR-003/017; no requirement status changes.

- Managed launches may receive an immutable, host-owned `Arc<DbcCatalog<DbcMessage>>` via `ScriptAccess.dbc`. The catalog must belong to the approved source; a mismatched catalog is rejected before connecting the script client. The catalog matches the exact source, channel and typed CAN ID. Its first enabled matching definition wins, just as in the existing DBC catalog; it is not loaded from a path supplied by Python.
- `canexus.poll_signals(limit=4)` returns live frames with per-frame `signals` and `signals_omitted`. The existing DBC decoder preserves multiplexor selection, integer/float raw values, physical scaling, units, labels and per-signal decode errors. Frame provenance is retained in the same record; unknown IDs, unrelated channels and remote frames produce no signals. DBC decoding runs outside the service mutex and capture thread. Raw CAN polling still supports up to 32 observations and does not decode signals. Both methods consume the same subscription cursor, not independent streams.
- Signal pages are limited to four frames, sixteen signal entries per frame and 768 serialized bytes per entry (plus bounded frame metadata). Entries exceeding these limits are explicitly counted; names and units above 128 bytes and labels above 256 bytes are also omitted, never silently truncated into ambiguous identities. This fits the existing 64 KiB response bound. The catalog itself is a trusted, already-imported shared snapshot; the existing importer limits still apply. No new parser or dependency.
- `canexus.run(on_signal=..., on_frame=..., on_signal_loss=...)` passes each signal and its parent frame to `on_signal(signal, frame)`. Signal errors appear in the signal dictionary; absent fields are not fabricated. When entries are omitted, `on_signal_loss(count, frame)` is called or the loop raises `ScriptApiError("signal_page_truncated")`. Capture overflow remains reported separately via `on_loss`. A launch without a catalog returns `missing_dbc`.
- Tests: real Python worker checks physical scaling, exact raw value, unit, value-table label, catalog identity, frame association and permission revocation; Rust fixture verifies default resource priority, disabled sources, typed standard/extended ID distinction, channel isolation and explicit omission. Dedicated CI now runs both IPC unit fixtures and process fixtures, including ignored Python-dependent tests, with `cargo test --locked -p canexus-core --lib script_ -- --include-ignored`.

Example:

```python
import canexus

def on_signal(signal, frame):
    if signal["name"] == "Speed" and "physical" in signal:
        print(frame["sequence"], signal["physical"], signal["unit"])

canexus.run(on_signal=on_signal)
```

Remaining: project/desktop catalog binding, named signal selection for high-signal-count messages, multiple source/channel mappings, alternate interpretation selection, hot reload of catalog snapshots, cached latest-value lookups, derived signals, signal-change semantics, measurement lifecycle integration, replay clock and full test runner. This increment delivers live decode callbacks, not a complete signal workspace.

Previous head `e16f224`: [Script engine workflow](https://github.com/JannisRln/CANexus-Studio/actions/runs/48155570600) passed on Windows and Linux including live CAN callback/overflow/revocation fixtures. [Workspace workflow](https://github.com/JannisRln/CANexus-Studio/actions/runs/48155570583) project-state jobs passed; Rust jobs stopped at a single formatting difference, corrected in `14e9a2c`. The fourth-increment dedicated worker/IPC tests subsequently passed on both platforms at `835cc6b`. No local Rust compiler, rustfmt or Clippy available. No merge or Verified status claimed.

## Named signal selection, latest-observed cache and logical channels — fifth increment

Partial REQ-SCR-003/004/008/013/017; requirement statuses remain unchanged. The internal API below replaces the historical single-source launch structure in increments three and four.

- The owner now supplies `ScriptAccess.can_channels: Vec<ScriptCanChannel>`, containing up to eight named mappings. Each mapping has a unique logical name, exact runtime source/channel pair and optional immutable DBC catalog matching both identifiers. Duplicate mappings/names, malformed names, mismatched catalogs and exceeded limits fail before client connection. All mappings belong to one capture generation. Grants remain `ReceiveCapture(source)` in DEV-017, deduplicated per source. Partial startup failures disconnect and drop all already-created subscriptions.
- Each mapped channel owns one bounded subscription (one queued shared batch plus at most one partially consumed budgeted batch). Polls copy at most 32 raw observations or four decoded frames, examine at most 128 observations and filter the exact runtime channel before delivery. A source may have multiple logical channels; the existing capture consumer capacity still applies. Source-level overflow/pending counters conservatively include other channels on that source. No additional unbounded queue, no callback or decoding on the capture thread.
- `canexus.channels()` lists only currently authorized mappings and DBC availability. `poll_can(channel=...)`, `poll_signals(channel=...)` and `run(channel=...)` consume the chosen logical channel's cursor. A worker launched with multiple channels must always name one; revocation never makes the default silently change. Revoking a source removes all its mapped subscriptions when a poll detects the revocation. Discovery excludes revoked mappings; proactive idle teardown remains open. The callback loop currently operates on one named channel; scripts can poll multiple cursors explicitly. Logical names must be supplied by the future project/desktop binding, not persisted as runtime source IDs.
- `signal_key(can_id, name, extended=False)` selects an exact typed arbitration ID and DBC signal name. `poll_signals(signals=[...])` and `run(signals=[...], on_signal=...)` accept one to sixteen distinct keys. Selection is validated against the first enabled resource defining the message; unknown names/IDs return an error before any observation is consumed. Filtering happens before the 16-entry response cap, allowing selection of signals near the end of large DBC messages. Entries not selected are not counted as lost; selected entries exceeding size limits still report omission.
- `SignalCache(keys, channel=...)` retains only one last-observed sample per selected key (maximum sixteen), with exact frame/generation provenance, age since local receipt, source-level overflow, pending observations and last poll error. It is driven by explicit `refresh()` or `run(cache=...)` on the same existing cursor. `get(key)` returns a defensive copy or None before an observation. A decode error replaces a previous valid value; fatal IPC/permission errors clear samples when detected, transient backpressure preserves historical values with an error indicator, and loss is sticky per generation. Multiplex-inactive signals retain their last observation, not an asserted current value. The cache is script-thread-local, not a synchronous ECU read, a guaranteed fresh global signal store, or an independently sampled second subscription.

Example:

```python
import canexus

speed = canexus.signal_key(0x123, "Speed")
cache = canexus.SignalCache([speed], channel="powertrain")

def on_timer():
    sample = cache.get(speed)
    if sample and not sample["incomplete"] and "physical" in sample["signal"]:
        print(sample["signal"]["physical"], sample["age_ms"])

canexus.run(cache=cache, on_timer=on_timer, interval_ms=100)
```

Tests extend the real Python virtual-CAN fixture for unknown signal rejection without dequeuing, cache provenance, loss and copy isolation, a subsequent truncated frame replacing a valid value, permission revocation clearing the cache, named channel discovery, independent same-ID sources, mismatched runtime channel filtering, missing DBC and no implicit channel switch after revocation. The Rust fixture selects signal S16 from a seventeen-signal message with no omission and rejects an unknown extended ID. Dedicated CI passed the cache/selection increment `1b22da1` on Windows/Linux ([run](https://github.com/JannisRln/CANexus-Studio/actions/runs/48159274275)). The subsequent named-channel code `119cf01` passed the Linux dedicated job; exact final-head qualification remains required.

Integration: merged main `9307ebd` into the feature branch as `25d59d2`, preserving concurrent BACKLOG and STATUS updates. A compare against that exact main confirmed only the eight owned PR files were changed, with no deletions. The prior DBC increment `835cc6b` passed both dedicated worker jobs and the full Linux workspace job; Windows workspace was superseded/cancelled by the branch integration. No merge to main, release claim, or Verified requirement status. Local Rust toolchain remains unavailable.

## Function-based Python testing and headless CLI — sixth increment

Partial REQ-TEST-001/002/003/004/005 and REQ-SCR-015/020/021/024. No requirement acceptance status changes.

- `ScriptEngine::start_tests(..., TestLaunch { access, limits })` uses the existing managed worker, project path containment, trusted-launch approval and exact service grants. Each file runs in a separate worker; ordinary script sessions cannot emit test-protocol messages. The project is never auto-executed on open. No pytest dependency or package installation.
- The worker reads at most 1 MiB of the chosen project-relative Python file, identifies 1–128 top-level ASCII `test_` functions (source order; unique names, at most 128 bytes), registers names and one-based source lines over IPC, and executes the same parsed source once in a named module after explicit approval. Imported functions are not collected. Synchronous undecorated functions accepting zero arguments or the single named `canexus` fixture are supported. Async/decorated/unsupported signatures and non-None return values yield case errors. All functions in the file share module state; individual case selection, discovery without execution, fixture reset and richer protocol fixtures remain open. The `canexus` fixture is the existing SDK with only host-selected grants.
- Results are structured by project-relative canonical file, function name and line, with host-observed duration, bounded 512-byte diagnostic tail and explicit outcome. AssertionError means failed; `canexus.skip(reason)` or unittest.SkipTest means skipped; other exceptions mean error. Normal failures do not prevent subsequent tests. Import errors, protocol interruptions and unexpected exits, including exit code zero without the completed protocol, cannot pass. Results remain provisional until process completion; timeout/cancellation marks the current case and unexecuted cases. The trusted worker is not an adversarial test-attestation mechanism.
- Host-side suite/case deadlines default to 300/30 seconds (nonzero, case <= suite <= 24 h); callers poll regularly on a control worker. Expiration kills/reaps the direct child and closes its binding. No deterministic replay-clock scheduling or OS process-tree containment is claimed. Normal output remains in the bounded worker log streams, separate from structured IPC. Per-case log correlation and explicit trace-reference reporting remain open.
- `TestReport::json()` exports a machine-readable snapshot. `junit_xml()` is available only for terminal reports, with escaped XML text/attributes and explicit suite diagnostics on abnormal termination. Exit codes: 0 pass/skip; 1 assertion failure; 2 test/worker error; 3 timeout; 4 owner cancellation. Test errors take precedence over assertion failures. The OS child exit is not itself the test verdict.
- Headless entry point: `canexus-cli project test <PROJECT_FILE> <RELATIVE_SCRIPT> --python <ABSOLUTE_PYTHON> --trust-script [--virtual-can] [--format json|junit] [--suite-timeout-ms N] [--case-timeout-ms N]`. The project must load without validation errors. The CLI uses the same Core worker, not a second test implementation, and drains bounded logs to stderr with explicit truncation reporting; reports go to stdout. Usage/setup errors exit 2. `--virtual-can` starts only the built-in virtual provider and publishes the fixed mixed Classic/FD fixture after subscriptions are installed, under logical names virtual0/virtual1. The fixture is shared across the suite, not reset per case. No hardware provider, TX grant, automatic device mapping or project DBC binding is enabled. Trusted Python still has OS user privileges.
- CLI dispatch is in the existing project subcommand, avoiding the CLI main file under parallel J1939 work. The dedicated workflow now includes Python-dependent CLI tests on Windows and Linux.

Example:

```python
def test_sdk(canexus):
    assert canexus.ping()["ipc_version"] == 1

def test_optional(canexus):
    canexus.skip("device fixture not selected")
```

```sh
canexus-cli project test canexus.toml tests/check.py --python /absolute/path/to/python --trust-script --format junit
```

Verification: previous exact head `90f33c5` passed [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48160053099) and [dedicated CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48160053133) on both platforms. Integrated main `6828bbe` as `64d9d63`; compare showed only the eight owned files and preserved all main project-state changes. Core function-runner tests at `87a9ff6` passed [dedicated CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48162692244) on Windows/Linux: pass/fail/skip/error, invalid fixtures, XML escaping, timeout, cancellation, import failure and unexpected worker exit. Core rustfmt diagnostics corrected in `2097faf`. CLI fixture/report and explicit trust tests added; prior CLI formatting diagnostics corrected in this increment. Full exact-head workspace, dedicated and affected format checks still required. GUI wiring and final acceptance remain open. No merge to main or requirement verification claimed.

Exact head `d688e71` passed [workspace CI](https://github.com/JannisRln/CANexus-Studio/actions/runs/48163688879), [script engine](https://github.com/JannisRln/CANexus-Studio/actions/runs/48163688892) and [recording format validation](https://github.com/JannisRln/CANexus-Studio/actions/runs/48163688872). Owner requested integration. Main `2a4a471` is integrated into the feature branch with all concurrent changes preserved; the new head requires fresh CI. No requirement acceptance claim.

## Test discovery/selection and managed worker lifetime — seventh increment

Follow-up to #305 on `feat/DEV-042-test-selection-lifecycle`. Partial REQ-TEST-002/004 and REQ-SCR-009/011/024. Requirement statuses remain unchanged.

- `TestLaunch.selection` is `TestSelection::All`, `Only(Vec<String>)`, or `Discover`. Names must be unique ASCII test function identities, at most 128 names of at most 128 bytes each. The host supplies the selection via bounded test IPC rather than command-line interpolation. The worker validates the complete selection against the parsed file before executing module code. Unknown names reject execution without import side effects. Selected functions run in source order; unselected functions are not called. The whole module is still executed once for an approved execution, so its top-level code/decorators are not isolated.
- Discovery uses the same bounded AST/parser and compilation path but does not insert the project into sys.path, import the project module, evaluate decorators, or execute project code. It may return an empty list. No capture, project-info or trace grants are permitted in discovery mode. The local interpreter remains trusted (its installed startup hooks may run). A completed discovery report has phase `discovered`, `discovery_only: true`, pending case identities and source lines, exit 0, and no JUnit verdict. Syntax/parse errors are structured worker errors. Discovery is not a Python sandbox.
- CLI: add `--discover` (JSON-only, no virtual capture or selection, no script-execution approval required) and repeatable `--case NAME` (explicit `--trust-script` required). Existing all-tests behavior remains the default. Tests verify no file side effects on discovery/unknown names, exact selected cases and source order.
- `ScriptEngine::poll_all()` drives every retained worker independently on the script-control worker. Managed worker polling now also checks the exact service/client/project/session lifetime even when a script is idle or never calls the SDK. Expired permission leases, a removed project/client, a stopped capture generation, and an unavailable service cancel/reap the direct child and close its IPC. Busy service locks defer the check to the next tick; a stale session is rejected before new connection. Cancellation reason is exposed via `stop_reason(id)` and included in test interruption diagnostics. Unrelated projects remain running; no automatic start or rerun is introduced. Plain workers without service bindings are unchanged.
- The fence observes the service's authoritative session removal. Device-disconnect paths that leave a session registered, proactive desktop scheduling of the control worker, GUI command wiring, and automatic measurement-start scripts are still open. Cancellation latency depends on caller polling and service availability; descendant process-tree containment remains open. This is a Core lifecycle contract, not complete desktop measurement integration. No active TX grants or protocol operations are added.

```sh
canexus-cli project test canexus.toml tests/check.py --python /absolute/python --discover
canexus-cli project test canexus.toml tests/check.py --python /absolute/python --trust-script --case test_connection --case test_channels
```

Tests added: report-state discovery cannot enter execution, duplicate/empty/invalid selection, real Python AST discovery without import, missing selection rejection without import, selected functions only in source order, independent measurement/project cancellation, stale session launch refusal and lease expiry; CLI discovery/selection fixture. Exact-head CI is required; local Rust toolchain remains unavailable. No requirement acceptance claim.

## CPython preparation and activation — eighth increment

Owner direction 2026-12-09: REQ-SCR-027–041 and the revised preparation contract in 15-python-tests-editor.md take precedence over the historical polling/start-at-measurement design. Current implementation is partial REQ-SCR-027/028/038, not verified qualification.

- All managed and plain bootstraps check CPython identity before executing project code. Explicit local interpreter selection remains supported. Reported runtime version/cache tag/platform are identity, not proof of an optimized or supported distribution. No new runtime dependency or compiler.
- `ScriptEngine::prepare` accepts explicit trust and a grant-free project binding, a bounded initialization deadline (up to 300 s), owner-provided configuration/environment revisions and optional warm-up authorization. It hashes at most 1 MiB source with the existing SHA-256 dependency. The isolated worker checks the same source hash, compiles to an in-memory CPython code object and initializes the module before Ready. `canexus.measurement.on_prepare`, `on_warmup` and `on_start` register at most 32 hooks per phase. Warm-up hooks run only on explicit host opt-in. The initialized module, code and registered hooks remain in the same process. No application session operations are available before activation; ordinary trusted Python top-level code/imports retain OS privileges.
- `preparation_status` exposes phase, CPython identity, source SHA-256, elapsed preparation time and bounded source-linked diagnostics. Ready waits on a condition variable in the IPC bridge without holding the capture/service lock. `activate_prepared` checks the same host service/project, nonexpired lease, exact live session, caller-supplied configuration/environment revisions and canonical source target/content before connecting a new scoped read binding and installing subscriptions. Only then does the barrier release and on_start run. The caller must establish the measurement's first-event barrier; this API does not yet orchestrate multi-worker or desktop measurement activation. Source and dependency mutation after the check are not an atomic filesystem freeze; host revision tracking is required.
- Stop and timeout terminate the direct child and wake the preparation gate; an invalid source/revision prevents activation. Existing test discovery still compiles without importing the project. Compile reuse is in-memory within a prepared run only; cross-run persistent bytecode reuse, separate ordinary-script compile-only command, dependency fingerprinting, runtime qualification and OS resource controls remain open. No project-side cache files or package installation are added. Normal GC remains unchanged.
- Added real CPython fixtures for pre-start import/prepare/warm-up, denial of preactivation SDK access, same-process activation with a live virtual channel, no generated bytecode in checkout, syntax and dependency errors, denied launch and cancellation before activation. Exact final-head Windows/Linux evidence required.

Next implementation order: separate event-driven bounded data/control transport and typed batches (REQ-SCR-036/037), reusable native job bindings to the existing scheduler (029/030), complete measurement orchestration/revision tracking and bytecode reuse (028), then runtime profiles/metrics and benchmark qualification (034/039–041). Full Python semantics are retained; optional plans are never required. Do not extend fixed-interval Python polling as the production delivery path. DEV-042 remains In Progress.

## Blocking event delivery and bounded batch callbacks — ninth increment

Follow-up to #313, partial REQ-SCR-030/036. The production direction is event-driven delivery, not a second polling scheduler.

- `wait_can(limit=32, channel=..., timeout_ms=1000)` and `wait_signals(limit=4, signals=..., channel=..., timeout_ms=1000)` wait on the existing capture subscription's publication condition variable for 1–1000 ms, or return an available bounded page immediately. The same cursor is used by snapshot polling. No service/event mutex is held during the blocking receive; the exact session/client/source authorization is rechecked before delivery. A received batch remains retained if the service is transiently busy on recheck. Subscription detach wakes the wait; supervisor cancellation is independent of Python handler execution.
- `run(on_batch=..., batch_size=...)` dispatches bounded pages, optionally alongside individual frame/signal callbacks. With explicit signal selectors, batches include decoded signals. `SignalCache.refresh(timeout_ms=...)` supports the same wait. The old `poll_ms` controls stop-predicate checks and transient contention retries only. Timer deadlines bound waits; ordinary Python timers remain orchestration, not native engineering timers. Explicit snapshot APIs retain their existing rate limit. No fixed-interval sleep after successful delivery.
- A batch contains at most 32 raw frames or 4 decoded frames. Optional `max_bytes` (raw 2560–65536, decoded 16384–65536) caps the entire JSON reply, including metadata and envelope. Conservative per-frame encoded bounds reduce the item count before dequeue, and the final serialization is checked again; existing DBC omission reporting, per-source subscription overflow/pending counters and timestamp provenance remain unchanged. Sparse capture flush is owned by the session configuration; per-worker total memory budget, independent configurable flush policy and typed buffer views are not implemented. Shared-source loss counts are conservative. Delivery is ordered within the selected logical channel.
- This is the bounded portable JSON baseline, still using the existing serialized request/reply pipe. A blocking wait occupies that worker's IPC request slot (up to 1 s); concurrent Python control calls wait for it. Independent data/control transport, multiple simultaneous channel subscriptions, native job scheduling, low-copy binary/shared-memory/NumPy views and benchmark qualification remain required. Do not claim REQ-SCR-036/037 verified. The native capture/recorder path is not changed.
- New real Python fixture checks empty deadline, sparse capture-owned flush, batch callback, independent consumer and stop during wait. Existing slow-consumer overflow, decoded callback/cache and revocation tests exercise the new default callback path. Windows/Linux CI must confirm the changes.

```python
import canexus

def handle_batch(page):
    for frame in page["frames"]:
        print(frame["sequence"], frame["data"])

canexus.run(channel="powertrain", on_batch=handle_batch, batch_size=16)
```

## Independent control/data transport — tenth increment

Partial REQ-SCR-032/036/037. The inherited stdin/stdout protocol is the control/result channel; a single separately authenticated IPv4 loopback connection carries all live CAN/DBC snapshot and wait requests. It is negotiated before importing project code or executing preparation. The worker's OS-backed `secrets.token_hex(32)` capability passes through the inherited control pipe; the host binds only 127.0.0.1 on an ephemeral port, accepts one matching capability, rejects wrong peers (at most eight attempts within five seconds), then closes the listener. No token in project files, command-line arguments, logs or environment. Local privileged processes and trusted user code are not sandboxed. This is not a remote access API.

The two streams have independent request IDs, locks, bounded JSON envelopes and host threads. The control stream rejects data methods; the data stream rejects control and test methods. Only one data reader owns the subscription cursor, preventing concurrent wait/poll consumption. Prepared workers may negotiate transport without any live grant; data methods are rejected until activation. Existing exact scope/lease/source checks, condition wake, page budgets and loss reporting remain in place. `canexus.transport_info()` reports the effective paths. An unavailable loopback endpoint fails explicitly; no silent downgrade or external network exposure. The supervisor shuts down the socket and detaches the subscription on stop; data thread termination is included in worker removal readiness. Authentication time is bounded separately; an unauthenticated peer can still delay handshake within the startup deadline.

Regression fixtures verify a control ping completes during an empty live-data wait, invalid capability rejection, single-use negotiation, wrong-transport command refusal and cleanup. This remains a portable JSON baseline, not a low-copy or qualified high-performance transport. Native fixed-width buffers, optional fallback policy, explicit multi-channel subscription registration, resource accounting and comparative benchmarks remain open. No new dependency or alternate interpreter.

Windows shutdown qualification: the accepted socket is explicitly blocking; a bounded idle-read timeout with an internal cancellation check prevents an indefinitely blocked reader if cloned-socket shutdown does not interrupt a pending Winsock read. Partial request bytes remain in the buffered reader across timeout retries. This is a socket cancellation deadline, not periodic CAN polling. Exact-head tests required.

## Typed CAN/FD buffer baseline — eleventh increment

REQ-SCR-037 partial implementation; the qualified split-stream architecture (#321, main `58283fb`, all three main workflows passed) remains intact. The optional `can_le_v1` capability is negotiated on the existing authenticated data stream. `wait_can_buffer()` requires it explicitly; unsupported hosts fail with `unsupported_can_buffer` rather than silently converting to JSON. Existing JSON CAN/DBC methods remain available and use the same authorized cursor. Prepared workers cannot receive buffers before activation. A compact versioned JSON metadata header is followed by exactly `binary_bytes` raw bytes, with no base64 or per-frame JSON construction. Request validation caps item count at 128 and total response at 1168–65536 bytes (1024-byte envelope allowance plus whole 144-byte records); malformed/truncated responses poison the Python wire. The Rust service reuses the established authorization/dequeue/wait logic, then encodes outside service locks. It sends copies, not shared native pointers.

### Wire layout can_le_v1

Little-endian, fixed record size 144 bytes; offsets aligned to field size, eight-byte record stride alignment. Transport/worker allocator base alignment is not guaranteed by the protocol; use explicit unaligned-safe decoding. All padding and unused payload bytes are zero.

| Offset | Type | Field |
|---:|---|---|
| 0, 8 | u64 each | Source ID, source-local sequence |
| 16, 24 | u64 each | Raw ticks, clock domain |
| 32, 40 | u64 each | Resolution numerator (ns), denominator |
| 48 | u64 | Elapsed ns; valid only if flag bit 6 set |
| 56, 60 | u32 each | Runtime channel, arbitration ID |
| 64 | u16 | Flags: bits 0 extended, 1 FD, 2 BRS, 3 ESI, 4 remote, 5 TX, 6 elapsed valid; other bits zero |
| 66, 67 | u8 each | Wire DLC, stored payload length |
| 68 | u8 | Origin: 0 hardware, 1 host, 2 synthetic, 3 imported |
| 69 | u8 | Quality: 0 uncorrelated, 1 estimated, 2 synchronized, 3 discontinuous |
| 70–79 | 10 bytes | Reserved zero |
| 80–143 | u8[64] | Payload (only stored length meaningful) |

Metadata includes generation, logical channel, cumulative overflow/pending counts, format, count and record size. Exact timestamp overflow is represented as invalid elapsed, not as zero elapsed. Per-source ordering and conservative shared-source loss accounting are unchanged.

```python
import canexus

def handle(batch):
    # No per-frame Python object creation unless explicitly requested.
    view = batch.buffer
    # Optional: records = batch.as_numpy()  # structured read-only view
    if len(batch):
        first = batch.frame(0)
        print(first["sequence"], first["data"].hex())

canexus.run_can_batches(handle, channel="powertrain", batch_size=128,
                        max_bytes=32768)
```

`CanBatch.buffer` and per-frame payload slices use immutable Python bytes, so views can safely outlive their batch and later receives. NumPy is imported only by `as_numpy()`; it uses explicit dtype offsets and byte order with no array data copy. Neither the core nor other consumers retain memory on behalf of held Python views. Retained Python allocations count against worker memory; enforced worker RSS limits remain REQ-SCR-041 follow-up. At most one bounded transfer is in flight on the serial data stream. No zero-copy claim for Rust encoding, kernel transport or worker receive; zero-copy view creation within the worker is the intended property. Previously delivered observations cannot be recalled on revocation. DBC/XCP typed buffers, shared-memory transport, runtime profile policy, exact per-consumer export-loss accounting and performance comparison remain open. No benchmark or full REQ-SCR-037 verification claim.

Tests: fixed-width serialization of full 64-byte FD, remote frame, exact u64 metadata and timestamp overflow; byte limits; real CPython empty wait, existing JSON cursor, FD and Classic typed batches, retained immutable view across receives, optional NumPy view, and stop with independent consumer. The dedicated Windows/Linux CI runs the normal fixtures first, then installs a pinned NumPy 2.2.6 wheel in the disposable runner environment and repeats the typed-buffer fixture with NumPy required. Runtime use never installs packages. Windows/Linux CI must confirm.

## Desktop Script Manager (DEV-042, twelfth increment)

> Approval, live mode, auto-start and saving of local settings are superseded by [scripts as measurement nodes](#scripts-as-measurement-nodes-2026-12-22).

Owner request 2026-12-09: implement desktop script integration, enable/disable and useful controls. The built-in catalog exposes `builtin.scripts` ("Script Manager"). The project-wide controller is owned by ProjectUi, not the widget. Multiple views refer to the same controller, and closing/moving/duplicating the widget does not start, stop, or duplicate a worker. No default page or widget is created. Source references come from the existing portable `[resources].scripts` array. The manager adds/removes references through the existing format-preserving WorkspaceEdit service, with exact manifest conflict checks and no source creation/deletion. Only existing project-local Python files can be added; reference edits are disabled while scripts or measurement run. Retained script selections/results survive reference changes. The source path is resolved from the opened project and checked on the background control thread before launch/editor invocation; unresolved or non-Python paths cannot execute. No filesystem scan automatically discovers/executes scripts.

- Enable/disable individual scripts or all scripts; disable and Stop all fence queued launches and request cancellation through per-run atomic flags, independent of bounded command queue capacity.
- Enable means eligible for explicit launch, not permission or auto-start. Opening/reloading/closing a project cancels prior workers and resets approval. The optional explicit Save local script preferences action persists enabled references and absolute interpreter/editor paths in a bounded, versioned per-project local record outside the ECU checkout. Opening restores matched selections only, never trust or execution. Missing/unavailable local storage leaves session-only settings; corrupt or foreign records are reported and not overwritten. No permissions, process identities, runtime state or logs in ECU files. Explicit approval is consumed for each launch action (including a deliberate batch launch).
- Run a normal SDK script offline, discover test functions without executing source, run all/selected tests through the existing ScriptEngine, and display outcomes, source line, timing, diagnostic, exit state, PID, dropped/trimmed output. Copy bounded output and JSON/JUnit reports. Open in a configured absolute external editor executable without shell or .py file association. No integrated Python editor.
- Explicit live virtual measurement mode binds to the same desktop AppService and exact running session, using known virtual0/virtual1 source/channel mapping. No separate acquisition or scheduler. No active-operation grants. Physical channel mapping and DBC/XCP selection are not wired; unsupported live mode is visibly unavailable. A live session change/stop cancels the bound scripts; offline tests are independent. There is no auto-run on Measurement Start or claim of prepared first-event barrier in this increment.
- One controller thread owns the ScriptEngine; starts/stops, filesystem checks, process waits and external editor launches run off the UI/capture threads. Command queue and engine slots are bounded (16); output tails retain at most 32 KiB per stream plus explicit loss counters; the UI reads immutable status snapshots without waiting on the worker. Core process isolation is not an OS sandbox, and enforced RSS/CPU caps and process-tree termination remain open.

Acceptance tests cover inert project load, enable/disable launch fencing, bounded logs and project close. Native GUI/runtime qualification and full measurement Prepare/Activate orchestration, hardware bindings, native jobs and resource monitoring remain open; no requirement is marked Verified.

## Write Console messages: `canexus.write`

Owner decision 2026-12-13. `canexus.write(text, level="info")` sends a message to the application's Write Console; level is `"info"`, `"warning"` or `"error"` (anything else raises `ValueError` in the worker). The text is converted with `str()`, bounded to 1024 UTF-8 bytes (further shortened if its JSON-escaped form would exceed the 4096-byte control request) and truncated with a `...[truncated]` marker instead of failing. The host re-validates level and length, stores messages in a bounded per-run queue (1024 messages; the newest message is dropped and counted when full) and replies immediately, so neither the worker nor acquisition blocks. Rust API: `ScriptEngine::read_messages(id, max)` drains in write order (`ScriptMessage { level, text, seq }`; `seq` gaps indicate drops) and `message_status(id)` returns `{ pending, dropped }`. The CLI test runner prints drained messages as `[LEVEL] text` on stderr (stdout carries the report). Optional mirroring of all `print` output is separate work. Test: `sdk_write_delivers_bounded_ordered_messages` (Python, `--ignored`).

## Cooperative callback stop boundary (2026-12-15)

Partial REQ-SCR-030/036 regression fix. In `canexus.run()`, the stop predicate is checked before invoking a frame callback after decoded signal or signal-loss callbacks. If the predicate requests stop, no subsequent frame callback is invoked; already consumed page data and cache updates are retained under the existing cursor semantics. This is cooperative dispatch cancellation, not forced interruption of an executing Python callback or revocation of a host permission. Raw CAN-only dispatch gains no additional predicate check. The existing real CPython virtual-CAN regression `sdk_can_callbacks_report_overflow_and_revoke` now stops from a decoded error sample and asserts that the pending frame callback is not invoked; cache provenance and subsequent revocation assertions remain intact. Exact-head workspace and script-engine CI are required; no requirement status changes.

### Follow-up: post-wait cancellation boundary (2026-12-15)

Partial REQ-SCR-030/036/037 regression fix on the same PR #443. Both `canexus.run()` and `canexus.run_can_batches()` now check the cooperative stop predicate immediately after a successful data wait and before dispatching loss or batch callbacks. A stop requested by `on_loss` still prevents subsequent batch dispatch. Normal delivery retains loss-before-batch ordering. The already consumed page and cumulative host loss counters are unchanged; cancellation does not restore dequeued data or interrupt an executing callback.

The `CallbackCancellationTests` in `tests/test_python_runtime_qualification.py` cover both JSON and typed batch dispatch with simulated successful waits, cancellation during a wait or loss callback, and ordinary callback order. Locally, copied SDK declarations and these three tests (six subcases) passed under CPython 3.13.5; restoring the preceding ordering reproduced both failures. The existing real CPython virtual CAN regression additionally exercises both IPC paths with cumulative host loss and checks that cancellation suppresses callbacks without hiding the loss from a subsequent run or subscription statistics. Full repository checkout, Cargo and Rustfmt were unavailable locally; exact-head Windows/Linux workspace, script, runtime qualification and applicable smoke workflows remain required. No requirement or task completion promotion.

### Follow-up: byte-bounded nonblocking snapshots (2026-12-15)

Partial REQ-SCR-030/036 regression fix on PR #443. `SignalCache.refresh(max_bytes=...)` previously discarded the requested budget when using its nonblocking snapshot path. `poll_can()` and `poll_signals()` now expose the same optional `max_bytes` parameter as the matching wait APIs (default 65536 bytes, minimum 2560 raw / 16384 decoded). `SignalCache.refresh()` forwards the limit on both paths. Invalid local budgets raise `ValueError` without IPC or cache changes; the host independently rejects invalid budgets before dequeue. The existing conservative page-size calculation and final serialized response bound (including envelope and newline) now apply to snapshots as well as waits. Nonblocking snapshot rate limits, permission checks, shared cursor and loss statistics remain unchanged. Older IPC requests without the optional field retain the default; no new wire version or public SDK stability claim.

Evidence: three `SnapshotBudgetTests` in `tests/test_python_runtime_qualification.py` check default/explicit raw requests, selected DBC/cache snapshot and wait forwarding, and twelve invalid-budget subcases. Copied SDK declarations and the three tests passed locally under CPython 3.13.5 with mocked IPC; restoring the preceding cache/poll dispatch reproduced the missing `max_bytes` request field. A new Rust virtual-CAN fixture `snapshot_budgets_preserve_unconsumed_events_and_wire_bounds` exercises real host serialization, rejects undersized raw/decoded budgets before dequeue, limits the returned page, and confirms ordered delivery of the retained events without independent consumer loss. The existing real CPython virtual-CAN regression also checks explicit/invalid budgets, pending events and cache provenance. Rust fixtures have not run locally; checkout DNS, Cargo and Rustfmt unavailable. Exact-head workspace, Script engine, Python runtime qualification and applicable smoke CI required before integration. No requirement or DEV status promotion.

### Follow-up: retain partial runtime qualification evidence (2026-12-15)

Partial REQ-SCR-034 (Proposed), REQ-SCR-040/041 (Accepted), on PR #443. The worker-local benchmark coordinator previously discarded every completed worker report in a candidate if one future failed. It now retains reports in submission order with a one-based `worker_index`. Failed worker entries contain an error and, for an exited child, its return code, but no invented CPU, RSS or wall-time metrics. A timeout, process/launch failure, malformed report or non-finite numeric data is isolated to that worker. Successful reports, including reports with explicit import/kernel diagnostics, retain their measured fields. Any failed worker or diagnostic still produces a nonzero coordinator exit; startup failures before worker submission retain the existing candidate-level error behavior. The smoke workflow writes emitted JSON before propagating the exit code, forwards stderr and attempts artifact upload even when qualification fails. This is additive internal evidence, not a released report API, live-capture qualification or a profile acceptance claim.

Local CPython 3.13.5 verification used copied coordinator functions and the two new regression methods: an eight-worker fixture (two completed reports, process exit, timeout, malformed JSON, invalid shape, NaN and overflowing exponent) plus three success/failure/diagnostic exit-status subcases. Both methods passed; the previous coordinator reproduced a `CalledProcessError` aborting report collection. The exact CI wrapper was executed against a synthetic failing child and retained its JSON with exit status 1. Full checkout and Rust tools remain unavailable locally; fresh exact-head Windows/Linux workspace, Script engine, Python runtime qualification and applicable smoke workflows remain required. No new edits to SDK event registration, callback dispatch, IPC, or native services in this increment; `feat/DEV-042-python-event-decorators` owns the separate decorator work. Reconcile earlier #443 worker deltas and shared STATUS before integrating that branch. No DEV or requirement status promotion.

## Multi-channel CAN/DBC wait and callbacks (2026-12-15)

Partial REQ-SCR-030/036. This increment stacks the native same-session readiness
primitive (#451), callback and byte-budget hardening (#443), and the reviewed
registered handler API (#448). The data stream accepts `wait_can_any` for one
raw or selectively decoded JSON page from an explicit
ordered set of 1–8 distinct authorized logical channels. It shares the existing
per-channel cursor with `wait_can`, `poll_can` and typed CAN batches.

```python
import canexus

def on_frame(frame):
    if frame["can_id"] == 0x123:
        canexus.write(f"{frame['logical_channel']}: {frame['data']}")

def on_loss(channel, total):
    canexus.write(f"{channel}: {total} lost observations", level="warning")

canexus.run_can_channels(
    ["CAN1", "CAN2"],
    on_frame=on_frame,
    on_loss=on_loss,
)
```

The low-level equivalent is
`wait_can_any(["CAN1", "CAN2"], start_index=0, timeout_ms=1000)`.
It returns `None` on an empty deadline or a page with the existing raw
frame metadata, channel-local overflow/pending counters, and
`next_start_index`. Pass that index to the next wait using the same ordered
channel set. `run_can_channels` performs this rotation automatically,
dispatches loss before batch/frame callbacks, and checks cooperative stop
after each wait and between callbacks. Callback exceptions and nontransient
IPC errors propagate. `timeout_ms=None` waits to publication/teardown/lease
expiry; bounded positive deadlines are supported as before. Stop predicates
bound the wait with `stop_check_ms`, not periodic polling of all channels.

All requested names and grants are validated before any dequeue. The host
rechecks the exact session/client/source grants after readiness wakeups.
Revocation of one selected source fails the entire request, not silent
removal from the selected set. Previously delivered observations cannot be
recalled. The existing session condition variable handles wakeups; no
extra subscription, queue, capture path, or polling thread is introduced.
A response is one channel's page (up to 32 raw frames, or up to four frames
when any selected channel requests DBC decoding; conservative pre-dequeue
and final wire byte bounds); ordering is per channel, not a total order
across unrelated hardware clock domains. Counters describe the selected
channel, not successful delivery of every Python callback. Timeouts carry
no channel counters; the independent subscription-stats control API
remains available. No fixed latency or lossless guarantee is made.

Pass `signals_by_channel={"CAN2": [canexus.signal_key(0x123, "VehicleSpeed")]}`
to either API to decode explicit signals using the authorized catalog of CAN2;
other selected channels remain raw. At most 16 distinct channel-specific
signal identities in total; duplicate, missing, unknown or ambiguous channel
selections fail before dequeue, as do missing DBC catalogs or invalid keys.
The existing 4096-byte request bound applies to encoded selectors. Mixed
requests use the conservative decoded response budget (16384..65536 bytes).
`run_can_channels` accepts `on_signal(signal, frame)`,
`on_signal_loss(count, frame)`, and optional worker-monotonic
`on_timer()`/`interval_ms`. Loss precedes batch, then decoded omission and
signal callbacks, then the frame callback; cancellation is checked between
these boundaries. All new callbacks share the reviewed synchronous handler
contract below. Signal omissions without a handler fail if signal callbacks
are requested. Typed multi-channel binary pages, bus-state/error-frame
subscriptions and deterministic native engineering jobs remain follow-ups.
The legacy single-channel callback, polling and batch APIs remain unchanged.
Do not run competing loops over the same subscription cursor.

Evidence authored: host wire test for rotation, byte bounds, independent
consumer loss isolation and revoked grants; Python runtime qualification
regressions for request validation, per-channel loss and callback order,
stop boundaries and nontransient errors. #451 tests the condition-variable
wake, detach, stop and drain behavior separately. Exact combined-head
workspace, Script engine, Python runtime qualification and applicable
performance smoke CI required. No local Rust toolchain or full checkout,
no requirement status promotion or physical/performance qualification.

## Registered Python event handlers (2026-12-15)

Owner requested a CAPL-like convenience API over the existing CPython event
loop. Partial REQ-SCR-003/017/036; no change to requirement status, authorization,
IPC, native jobs or measurement lifecycle. The legacy explicit
`canexus.run(on_frame=..., ...)` and typed batch APIs remain unchanged for
scripts without registered handlers.

```python
import canexus

@canexus.on_message(channel="CAN1", can_id=0x123)
def receive(frame):
    canexus.write(frame["data"])

@canexus.on_signal("VehicleSpeed", channel="CAN1", can_id=0x123)
def observe(signal, frame):
    canexus.write(signal.get("physical"))

@canexus.on_signal_change("VehicleSpeed", channel="CAN1", can_id=0x123)
def speed_changed(old, new):
    if old <= 120 < new:
        canexus.write("Speed threshold crossed", level="warning")

@canexus.on_timer(interval_ms=100)
def periodic():
    pass

@canexus.on_message_timeout(channel="CAN1", can_id=0x123, timeout_ms=500)
def missing():
    canexus.write("No matching message observed", level="warning")

canexus.run()
```

For a prepared script, register at module scope and call `canexus.run()` inside
an existing `canexus.measurement.on_start` hook; registering a decorator never
starts a worker, subscribes, activates a measurement or performs I/O.

- `on_message` and `on_message_timeout` match exact typed standard/extended
  IDs; `extended=True` selects extended IDs. Default direction is `"rx"`;
  use `"tx"` or `None` for both. Signal handlers select exact CAN ID and DBC
  signal name, including ID format, via the existing host-side signal selector.
  Bare ambiguous signal names are not accepted. The initial physical value
  establishes a baseline without firing a change callback. Decode failures,
  reported capture overflow and signal omissions invalidate the change
  baseline, so the first subsequent value is not a continuous change.
- One worker-thread loop for up to eight authorized logical channels per
  `run()`. Single-channel registrations may omit the channel when the
  host/default or `run(channel=...)` identifies it unambiguously. With
  multiple channels, every live registration must explicitly name its
  channel and `run(channel=...)` must not conflict with registrations.
  Timers are channel-independent. At most 64 handlers and 16 distinct
  channel-specific signal keys. Signal history and timeout rearm/reset
  are keyed by logical channel as well as typed message/signal identity.
  Routing indexes are worker-local; raw ID filtering is not yet a native
  subscription filter. The registry does not allocate another capture cursor.
- Callbacks are serial, in registration order for handlers of the same
  event kind/identity. For decoded pages the existing loop dispatches
  signals before the frame callback. The same observation dictionary is
  shared with matching handlers; handlers should treat it as read-only.
  Handler exceptions propagate; cooperative stop is checked between
  handlers. Registered handlers and their stop/loss/omission callbacks must
  execute synchronously. Coroutine, async-generator and generator functions
  (including callable objects) are rejected before dispatch; wrappers returning
  deferred execution fail explicitly rather than silently discarding work.
  Native coroutine objects are closed before raising. Ordinary Python async
  programming outside registered callbacks and the legacy API are unchanged.
  Register before entering the loop, not from a handler.
- Timers/timeout periods are integer milliseconds, 10..3600000. Timers use
  worker monotonic time, coalesce missed periods and do not provide hard
  real-time or replay-clock timing. Multiple periods use the existing loop
  timer with their GCD (minimum 10 ms) as the check interval. A timeout is a
  **worker-observed** absence, starting when the loop begins; it fires once
  until another matching frame is observed. Reported loss restarts pending
  timeout deadlines; processing delay/backlog can still cause timeouts.
  These callbacks are not evidence of actual bus silence or native
  deterministic triggers.
- `run(stop=..., on_loss=..., on_signal_loss=...)` supports the existing
  cooperative stop and loss reporting. Multi-channel mode calls
  `on_loss(channel, total)`; single-channel mode keeps `on_loss(total)`.
  Loss/omission resets only the affected channel's state. Without an explicit signal omission
  handler, an omission fails with `signal_page_truncated`. Do not mix
  registry handlers with explicit legacy event callbacks in the same loop;
  separate scripts or the legacy callback API remain available. No registry
  runs on the capture thread. Keep high-rate analytics on typed batches.

Evidence: dedicated `tests/test_script_event_decorators.py` tests actual
embedded declarations without starting IPC, including legacy delegation,
typed matching, signal selection and reset, bounded registry, two timers,
one-shot timeout/rearm, loss handling, callback stop/failure, and routing
through the existing callback loop with a deterministic synthetic wait.
The Script engine workflow runs these on Windows/Linux. Full managed-worker
IPC, GUI, performance and real hardware qualification remain separate.
Native ID filters, actual bus-state/error-frame events, multi-channel binary
batches, native timeout/trigger scheduling and replay time remain follow-up.
No tests, Rust formatting, Clippy or CI passes are claimed until observed.

Review follow-up (#448, comment 7723105133): add deterministic registration and
runtime rejection tests for deferred handlers, callable objects, partials,
hidden coroutine returns and registered-loop auxiliary callbacks. Exact-head
CI and combined integration with #443 still required.

### Combined multi-channel decorator and review evidence

```python
import canexus

@canexus.on_message(channel="CAN1", can_id=0x123)
def on_raw(frame):
    canexus.write(frame["data"])

@canexus.on_signal_change("VehicleSpeed", channel="CAN2", can_id=0x123)
def on_speed(old, new):
    canexus.write(f"CAN2: {old} -> {new}")

@canexus.on_message_timeout(channel="CAN2", can_id=0x123, timeout_ms=500)
def missing():
    canexus.write("CAN2 message missing", level="warning")

canexus.run(on_loss=lambda channel, total: canexus.write(f"{channel}: {total} lost"))
```

#448 review 7723105133 addressed: reject async/generator callback functions and
callable objects; explicitly fail wrappers returning deferred execution, close
native coroutine objects and preserve ordinary async Python outside callbacks.
The combined branch reuses the same validation for raw/DBC/timer/loss/stop
callbacks. Dedicated regression tests cover mixed raw and decoded channels,
selector and byte limits before dequeue, same-ID signal isolation, per-channel
loss/timeout rearm, async rejection and actual multi-loop cancellation.
Local isolated CPython 3.13.5 tests: four review checks and six multi-channel
checks passed with warnings treated as errors, using copied worker declarations
and synthetic IPC. Fingerprints: single registry eb44ceb0 (9802 chars),
combined registry d4d64bf0 (12072 chars), combined wait/loop 8dcb82cf (7457 chars).
No local full checkout/Cargo/Rustfmt, hardware, independent review or measured
performance claim. #453 remains draft and depends on #443, #448 and #451.
Fresh combined-head CI and integration reconciliation are required.

## Scripts as measurement nodes (2026-12-22)

[DEV-DEC-076](DECISIONS.md). A script listed in `[resources].scripts` behaves
like a CAPL node: it starts with the measurement, reacts to events, may send
and ends with the measurement. Opening a project starts nothing.

```python
import canexus

@canexus.on_message(can_id=0x123)
def received(frame):
    canexus.send(0x321, frame["data"], channel=frame["logical_channel"])

speed = canexus.send_signals_cyclic(0x200, {"Speed": 50}, period_ms=100, channel="CAN1")

@canexus.on_signal_change("Pedal", can_id=0x100)
def pedal(old, new):
    speed.update({"Speed": new * 2})

canexus.run()
```

**Channels.** `canexus.channels()` lists all channels of the measurement with
their logical project names (`CAN1`, `CAN2`, … without a project mapping),
whether a DBC is assigned and whether they can transmit. A handler without
`channel` observes every channel; a signal handler every channel whose DBC
defines the signal; a timeout handler reports a message seen on no channel.
`canexus.run(channel=...)` only narrows this. `on_loss(total)` is one sum
unless the script itself names several channels. A script sees the first
eight channels of a larger measurement.

**Sending.** `send(can_id, data)` and `send_signals(can_id, values)` queue one
frame. The channel may be omitted when exactly one can transmit. Hardware
channels need the mode "Receive + Transmit" in the measurement setup. The
frame passes three checks: the script's approval when it is queued, the same
approval again in the capture worker, and the ordinary transmit engine. It
is not refused because XCP, SDO or NMT is active; a script that sends on their
CAN IDs disturbs them ([DEV-DEC-083](DECISIONS.md)). All scripts share a queue of 256 frames
of their own, so they cannot block the Send panel; the worker starts at most
16 per pass. A frame refused by the engine is reported in the transmit log.

**Cyclic messages** ([DEV-DEC-108](DECISIONS.md)). `send_cyclic(can_id, data,
period_ms=...)` and `send_signals_cyclic(can_id, values, period_ms=...)` hand a
message to the transmit engine once. The engine keeps the period, so a busy
script neither delays nor drops frames, and no Python code runs per frame.
`count` limits the number of frames, `delay_ms` delays the first one.

- `update(...)` changes the content from the next frame on without moving the
  period. Data keeps its length; signals that are not named keep their value.
  Of several updates within one period only the newest is sent. An update
  needs no place in the queue.
- `stop()` ends the message. It also ends with its script, with Stop all, with
  disarm and with the measurement; nothing restarts it.
- `state` is `starting`, `running`, `finished` (count reached), `stopped` or
  `refused`. A refusal by the engine has its reason in the transmit log, for
  example CAN FD on a channel that runs as Classic CAN.
- Limits: 32 messages per script and 64 for all scripts together. They do not
  take jobs from the Transmit widget and are not listed there.
- A script that only sends ends its messages when it ends. `canexus.run()`
  without any handler keeps it running.

| `ScriptApiError.code` | Meaning |
|---|---|
| `too_many_cyclic` | The script already runs 32 cyclic messages |
| `cyclic_ended` | `update` of a message that has ended |
| `no_measurement` | The script runs without a measurement |
| `receive_only_channel` | The channel is not opened for transmission |
| `channel_required` | Several channels can transmit; name one |
| `tx_stopped` | Stop all or disarm; start the script again to send |
| `tx_queue_full` | Sending faster than the bus accepts |
| `missing_dbc`, `unknown_message`, `unknown_signal`, `invalid_signal_value` | `send_signals` cannot encode the message |

**Channel and recording state.** Rare changes of the measurement are events
like frames:

```python
@canexus.on_channel_state(channel="CAN1")
def state(channel, old, new):
    if new == "bus_off":
        canexus.write(f"{channel} left the bus", level="error")

@canexus.on_recording()
def recording(active):
    canexus.write("Recording started" if active else "Recording ended")
```

- `on_channel_state` reports the error state of the CAN controller:
  `error_active`, `error_warning`, `error_passive` or `bus_off`. Without
  `channel` it covers all channels. A virtual bus has no such changes.
- A handler gets the changes after the start of `canexus.run()`, at most about
  50 ms late. `canexus.channels()` has the current `state` of each channel.
- The host keeps the last 256 changes. A script that was blocked for longer
  than that gets a warning in the Write Console with the number it missed.

**Measured values.** A script can listen to the running XCP measurement:

```python
@canexus.on_value("motor.speed")
def speed(sample):
    if sample["value"] is not None and sample["value"] > 6000:
        canexus.write(f"{sample['value']} {sample['unit']}", level="warning")

@canexus.on_timer(interval_ms=1000)
def report():
    state = canexus.value("motor.state")
    if state:
        canexus.write(state["label"] or str(state["raw"]))
```

- The name is the full path of the variable, such as `motor.speed` or
  `fault_list->severity`; plots show only its last part. `canexus.values()`
  lists everything that is measured, each with its newest reading.
- The script only listens. It does not start, change or prolong an XCP
  measurement and causes no traffic. Without a measurement the list is empty and
  no handler is called; a handler stays registered until the measurement starts.
  A name the measurement does not contain gets a warning in the Write Console,
  with the full path if only the last part was given.
- `value` is the physical value, `None` if it could not be read or converted.
  `raw` is exact, `label` names an enumerator, `timestamp_ns` is the time of the
  frame that brought the value.
- A handler gets every sample from the start of `canexus.run()` on, at most about
  50 ms late if it keeps up. The host keeps the last 65 536 samples of all
  values. What a slower script misses is reported in the Write Console with an
  upper limit, because the samples in between can belong to other values.
- A name can exist in several ECUs or source files. The script then stops with
  `ambiguous_value` instead of mixing them up; `ecu="..."` and `file="..."`
  (last parts of the path suffice) name one.
- One script listens to at most 64 values, and only to those of channels it may
  receive.

**Computed signals** ([DEV-DEC-149](DECISIONS.md)). `on_value`, `value()` and
`values()` also know the [computed signals](DEV-044-computed-signals.md) of the
project by their name, for example `canexus.on_value("Battery power")`:

- No plot has to show the signal; it is computed while a handler listens to it.
  The first `value()` starts that too, so its `value` can still be `None`.
- `ecu` and `file` are `None`, and `raw` is the same as `value`. `value` is
  `None` while there is no valid one, also when the ECU variables behind the
  signal are no longer measured. The script does not start their measurement.
- If an ECU variable has the same name, the script stops with
  `ambiguous_value`; `ecu="..."` names the variable.
- A handler first gets the value of now, if there is one, then every new one, at
  most about 0.15 s late. In a replay
  it gets every value at every speed.
- A script that sets a signal and listens to a formula of it gets its own
  values back.

**Triggers.** A script that recognizes something sets a computed signal, for
example to 1 and back to 0. A [trigger](DEV-041-desktop-trigger-panel.md#measured-values-2026-12-29)
on this signal then bookmarks, records or sends. The rules for sending and
recording stay those of the trigger.

**Diagnostic requests.** A script can follow the UDS traffic of a measurement:

```python
@canexus.on_uds(service=0x22, did=0xF190)
def vin(exchange):
    if exchange["nrc"] is None:
        canexus.write(exchange["response"][3:].decode("ascii", "replace"))
    else:
        canexus.write(f"refused: {exchange['error']}", level="warning")
```

- The handler is called once for each request an ECU answered, with the final
  answer. Messages of several frames are complete; "response pending" (0x78) is
  counted in `pending`. `service`, `did` and `channel` select, each is optional.
- It observes every tester on the bus, also CANexus itself, and sends nothing.
  Requests of a script are ordinary `canexus.send` frames and need Receive +
  Transmit.
- `request` and `response` are bytes from the service identifier on. For
  SecurityAccess and Authentication both are `None`; seeds, keys and proofs stay
  out of the events.
- Recognized are all services of ISO 14229-1 on the identifiers 7E0–7EF and on the
  route chosen for a request in the Diagnostics panel. A request to all
  ECUs gives one event for each ECU that answers, with `request_id` 0x7DF or
  0x18DB33F1. The 29-bit identifiers 18DAxxF1 and 18DAF1xx need no setup. Exchanges
  with lost frames give no event.
- `canexus.on_uds_unanswered` takes the same selection and is called for a request
  without a final answer, 5 s after it or with the next one to the same ECU. The
  event has the same fields; `response`, `nrc` and `duration_ns` are `None`,
  `pending` tells whether the ECU asked for more time, and `timestamp_ns` is that
  of the request. `response_id` is `None` if nobody reacted to a request to all
  ECUs. Requests that ask for no answer are left out.
- The host keeps the last 1024 events of all protocols, at most 4 MiB. A script
  that was blocked for longer gets a warning in the Write Console with the number
  it missed.

**Sequences.** A script can hand over messages, waits and expected messages as one unit.
The application runs them and keeps the times, however busy the script is:

```python
wake = canexus.SendSequence(channel="body")
wake.send(0x100, [0x01]).wait(20)
wake.send_signals(0x120, {"Request": 1})
wake.expect(0x121, [0x80], mask=[0x80], timeout_ms=100)
if not wake.start(repeat=3).join():
    canexus.write(f"{wake.state}: {wake.error}", level="error")
```

- Nothing is sent before `start()`. The same sequence can be started again after its end.
- `expect` counts received messages from its own step on. Without one within `timeout_ms`
  the sequence fails; `error` names the step.
- A sequence needs its script: `join()` waits for the end, `canexus.run()` without handlers
  keeps the script running. `stop()`, Stop all, disarm, the end of the script and the
  end of the measurement end a sequence. "finished" means that every frame was handed to
  the adapter.
- A repeated sequence needs a wait or an expected message. A long burst continues when the
  adapter has sent the frames before it.
- Limits: 255 steps, 64 sequences per script, 16 running sequences of all scripts.

**Reading an ECU.** A script can ask an ECU itself, without building ISO-TP frames:

```python
try:
    vin = canexus.read_did(0xF190, channel="powertrain")
    codes = canexus.read_dtcs(channel="powertrain")
except canexus.UdsError as error:
    canexus.write(f"not read: {error}", level="warning")
```

- `read_did` returns the data of one identifier as bytes, `read_dtcs` a list of
  `(code, status)`, optionally only codes with a bit of `status_mask`.
- The application runs the request with the protocol of the Diagnostics panel. The
  channel needs Receive + Transmit, as for `canexus.send`; Stop all, disarm and the
  end of the measurement end the request with `tx_stopped`.
- Only these two reading services exist. Sessions, writing, routines, resets and
  SecurityAccess need the consent of a user and are not offered to scripts.
- `request_id` defaults to 7E0. The answer identifier follows for 7E0–7E7 and
  18DAxxF1; other pairs need `response_id`.
- `UdsError.nrc` is the code of a refusal, or `None` without a usable answer.
  `timeout_ms` limits the wait for the first answer; "response pending" extends it.
- The call waits, so the handlers of the script run afterwards. A script asks one ECU
  at a time. While the Diagnostics panel or another script asks the same ECU, the
  request is refused.

**CANopen nodes.** Boot-ups, state changes and emergencies of a node:

```python
@canexus.on_canopen_state(node=5)
def node_state(change):
    canexus.write(f"node 5: {change['old']} to {change['new']}")

@canexus.on_canopen_emergency()
def emergency(event):
    canexus.write(f"node {event['node']}: {event['code']:04X} {event['name']}",
                  level="warning" if event["code"] else "info")

@canexus.on_canopen_sdo(node=5, index=0x1017)
def heartbeat_time(transfer):
    if transfer["abort"] is None:
        canexus.write(f"{transfer['operation']}: {transfer['data'].hex()}")
    else:
        canexus.write(f"refused: {transfer['error']}", level="warning")
```

- States are `boot_up`, `pre_operational`, `operational` and `stopped`. Equal
  heartbeats in a row are no change, a repeated boot-up is one. For a heartbeat
  that stays away use `on_message_timeout(can_id=0x700 + node, ...)`.
- `code` 0 ends an error. `name` is the class of the code from CiA 301, not the
  cause; `data` holds the five manufacturer-specific bytes.
- The identifiers of CANopen are used by other buses too. A channel therefore
  reports only once it showed CANopen, by the same rule as the Trace
  (DEV-DEC-105). The last 64 events before that are held back and then delivered
  first, with their own times.
- `on_canopen_sdo` is called for each SDO transfer that ended, of any client on
  the bus; `node`, `index`, `subindex` and `channel` select. `operation` is `read`
  or `write`, seen from the client. `data` holds the contents as bytes in the order
  of the bus and `size` their length. For a block transfer and for more than 8 KiB
  `data` is `None`. If a short transfer does not state its length, `size` is `None`
  and `data` has all four bytes.
- An aborted transfer has its code in `abort`, a text in `error` and `client` or
  `node` in `aborted_by`. A node that does not answer gives no event, unless the
  client aborts. Transfers with lost frames give none.
- Only the default SDO connection (580h and 600h plus node) is observed.
- Frames CANexus sends itself count too and have `direction` `tx`; for an SDO
  transfer that is the direction of the request.

**Values of a PDO.** The EDS or DCF assigned to a node in the CANopen Network
Explorer gives the layout:

```python
@canexus.on_canopen_pdo(node=5, index=0x6041)
def statusword(sample):
    canexus.write(f"{sample['name']}: {sample['value']}")
```

- The handler is called for each frame that carries the object, received or sent.
  `node`, `index`, `subindex` and `channel` select; what is left out matches
  everything. `pdo` names the PDO, such as `TPDO1`; an object in two PDOs gives
  events for both.
- `value` is a number or a truth value as the description declares it. It is
  `None` if the length of the frame or its contents do not fit the description.
- The values come with the CAN frames of the script and are lost only together
  with them; `run(on_loss=...)` reports that, as for `on_message`.
- Without an assigned description of such an object the script stops with
  `unknown_object`. A script that starts with the measurement waits until the
  descriptions are read; a description assigned later counts from the next start of
  the script. Objects a PDO is mapped to at run time are not followed.
- All objects of one CAN identifier together are limited to 64 values and 16 PDOs
  (`too_many_objects`).

**Replay** ([DEV-DEC-118](DECISIONS.md)). With "Run scripts during replay" in the
Script Manager, the enabled scripts also run with an open recording. The switch
is off at every start of the application, and a measurement takes precedence.

- Scripts start when the recording is open and the switch is on, and end when
  one of the two ends. Wait for them to start before pressing Play.
- Handlers get the same messages, signals, PDO values, UDS and CANopen events as
  in a measurement, with the times of the recording. Channels have their project
  names and DBCs. UDS requests are recognized on the usual identifiers only.
- `canexus.set_signal` gives the values the times of the recording, at every
  speed.
- `on_value` gets the XCP values of a recording made by CANexus Studio, which
  contains the layout of the measurement.
- Nothing is sent: `send`, `send_cyclic`, sequences and requests to ECUs fail
  with `receive_only_channel`.
- At every speed a script gets everything in order. The replay waits for a
  script that is behind; one that reads nothing for 1 s no longer holds it and
  then loses messages or events, which is reported as in a measurement.
- After a seek or in a loop scripts keep running and the times jump back.
  Unfinished requests and the known node states are forgotten.
- `on_timer` and `on_message_timeout` follow the time of the recording, so they
  run equally often at every speed. The time moves with the messages of all
  channels: in a pause of the recording what is due runs with the next message.
  A jump forward counts as a pause; after a jump back or in a loop the timers
  start again. Between different channels the order is not fixed. `on_timer` of
  `run()` does the same; `on_batch` gets its page before the calls that are due
  within it.
- `on_channel_state` and `state` of `channels()` follow the recorded states of
  the CAN controllers, as far as their time can be compared with the messages:
  by the clock of the device or the saved calibration of an MDF4 recording.
  Other states are not reported. States after the last message count too. An
  open recording keeps its last 4096 bus events, including error frames. After a
  jump a script gets only the state that holds there.
- `on_recording` is not called. A request that is still open at the end of the
  recording is not reported as unanswered.
- A script can read the first eight channels of a recording.

**Resource use.** The Script Manager shows CPU and memory of every running
script, read every two seconds. A script is its Python process with the
programs it started. 100 % is one processor core. Nothing is read while no
script runs.

**Keeping up.** For the selected script the Script Manager also shows, read
every two seconds:

- the longest call of a handler in this run with its name, and the longest
  garbage collection of Python. A call that has not returned yet is not in it;
- how many events wait for the script, and how full its queue ever was;
- how long the script has not fetched data, from one second on. This also
  covers a handler that never returns;
- the events lost because the queue was full. A script that loses events is
  marked in the list as well.

Only channels the script receives count. Loss concerns this script alone, never
the measurement or a recording. The worker measures handlers of `canexus.run()`,
`run_can_channels()` and `run_can_batches()`, and reports at most once per
second, after a call of 100 ms or more, and at the end. The times stay visible
after the run. Loops of a script's own around `poll_can()` have no handlers;
for them only the queue is shown.

**Stopping.** Stop all and disarm discard queued frames and withdraw the
transmit approval of running scripts; receiving continues. `canexus.run()`
returns normally when the measurement ends.

**Editors.** The module `canexus` exists only inside a running script.
`canexus.pyi` describes it for VS Code (Pylance) and other editors. Studio
writes it to `canexus/scripts/` of a new project with standard folders, and
next to the scripts when the script list is saved or a script is opened in the
editor. With the project folder open, an editor takes `import canexus` for the
configuration folder `canexus/`; that folder therefore gets the same text as
`__init__.pyi`. Both contain no code and are never used by a run. A file
without the generated first line is the user's and is not touched.
`test_script_stub.py` keeps names and parameters equal to the worker's.

**Local settings.** Interpreter, editor and switched-off scripts are stored per
user and project, outside the project, half a second after a change.

**Limits.** Scripts are ordinary Python with the rights of the user, not a
sandbox. `on_timer` is a Python timer without a real-time guarantee; the period
of cyclic messages is as exact as that of the Transmit widget.
