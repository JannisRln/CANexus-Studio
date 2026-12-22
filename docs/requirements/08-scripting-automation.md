# Scripting and Automation

> **Owner review 2026-12-16 ([DEV-DEC-043](../development/DECISIONS.md)):** Requirements in this document that were Proposed are Accepted with their listed priorities, except those still marked Proposed, which await discussion. Acceptance implies no Implemented or Verified status. References to Slint read as the production egui/eframe/Craft desktop (ADR-012).

**Revision:** 0.7 · **Status:** Proposed architecture, confirmed need for a scripting system

## Purpose

A scripting system complements the native **plugin system**. Native plugins provide high-performance adapters, protocol stacks, codecs and optional UI features. Scripts provide project-level analysis, test sequencing, automation and quick experimentation **without compiling a plugin**. The two extension paths share versioned service contracts but not necessarily the same runtime or trust model.

**Confirmed:** CANexus-Studio needs scripting and plugins; module-specific APIs must be possible.

**Accepted:** Python is the primary scripting language. **Accepted execution model:** CPython in an isolated worker process per script session, with precompiled bytecode, authorized pre-initialization and native Rust execution of typed engineering jobs (owner direction 2026-12-09; REQ-SCR-027–030). No alternative Python interpreter is in scope. Runtime distribution, dependency resolution, transport details and the exact native plan interface remain open. A bounded declarative expression/plan representation may be added for deterministic filtering and automation; it is not a second general-purpose scripting language.

## Requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-SCR-001 | P1 | Accepted | Scripts can be loaded, started, stopped, inspected and rerun from a dedicated Script Console/Manager. |
| REQ-SCR-002 | P1 | Accepted | Script execution cannot block the UI event loop or core receive/recording pipeline. |
| REQ-SCR-003 | P1 | Accepted | Scripts subscribe to typed events: CAN frame RX/TX, signal update, timer, channel state, recording state and module-specific events. |
| REQ-SCR-004 | P1 | Accepted | Core services expose versioned APIs for channel discovery, receive subscriptions, safe send, logging, time and configuration. |
| REQ-SCR-005 | P1 | Accepted | Module plugins may register additional script namespaces, types, events and commands (UDS, XCP, CANopen, future Ethernet). |
| REQ-SCR-006 | P1 | Accepted | Scripts can send one-shot/cyclic frames, manage sequences and evaluate triggers through a shared transmission service when authorized. |
| REQ-SCR-007 | P1 | Accepted | Script Manager shows running state, current tasks, outputs, error traces, cancellation and resource usage. |
| REQ-SCR-008 | P1 | Accepted | Subscriptions use bounded queues with explicit overflow/drop reporting; slow scripts do not stall capture. |
| REQ-SCR-009 | P1 | Accepted | Script timers, async operations and cancellation have documented lifecycle behavior on measurement stop, project close and device disconnect. |
| REQ-SCR-010 | P1 | Accepted | An explicit permission model covers active transmission, calibration writes, ECU diagnostic writes, filesystem and network access. |
| REQ-SCR-011 | P1 | Accepted | Script execution and auto-run are opt-in; project files never silently execute untrusted scripts on open. Listing a script in the project configuration is the opt-in for running it with a measurement, including sending on its transmit channels; a user can switch it off locally ([DEV-DEC-074](../development/DECISIONS.md)). |
| REQ-SCR-012 | P1 | Accepted | Script paths in the ECU project configuration are relative to the single CANexus project file; no mandatory CANexus script directory. |
| REQ-SCR-013 | P1 | Accepted | Scripts use portable logical channel names, not machine-specific hardware paths. |
| REQ-SCR-014 | P2 | Accepted | Scripts can run against virtual adapters/replay for deterministic regression tests without hardware. |
| REQ-SCR-015 | P2 | Accepted | Test scripts can emit assertions, structured results and CI-compatible reports with source trace references. |
| REQ-SCR-016 | P2 | Superseded | An optional full in-app editor was proposed but is superseded by external editor integration (REQ-SCR-023); only external editing is required. |
| REQ-SCR-017 | P2 | Accepted | User scripts can subscribe to decoded signal updates and create user-defined signal calculations or triggers. |
| REQ-SCR-018 | P2 | Accepted | A script API can register scoped commands/context menu actions; full custom UI widgets remain governed by the plugin SDK. |

## Two extension layers

| | Native Plugin SDK | Script Runtime |
|---|---|---|
| Primary intent | Hardware, protocols, codecs, extensible panels | Automation, tests, event handling, quick transformations |
| Packaging | Versioned plugin manifest/library or isolated service | Referenced script/source and runtime environment |
| Execution | Native in-process for trusted performance-critical modules, optional isolated process | CPython in an isolated worker per script session |
| Realtime RX | Core-defined bounded subscription / ABI | Event queue / async callback, **never** direct receive hot-path execution |
| Module API | Defines capabilities and services | Consumes advertised services and module namespaces |
| Safety | Declared capabilities/permissions; in-process crash isolation not guaranteed | Untrusted Python requires process/OS isolation; ordinary Python embedding is **not** a secure sandbox |

## Illustrative API (not a frozen interface)

```python
# Illustrative pseudocode, not an approved API.
async def on_frame(frame):
    if frame.channel == "powertrain" and frame.can_id == 0x100:
        log.info("Received powertrain frame")

subscribe_can(on_frame, channel="powertrain", can_id=0x100)
await canexus.uds.read_did("ecu_1", 0xF190)  # namespace and syntax TBD
```

## Acceptance tests

1. Receive a virtual CAN stream while running a deliberately slow event handler. Recording remains uninterrupted; any script backlog is observable.
2. Start a script that sends periodically, stop it, and prove all of its scheduled TX jobs are cancelled.
3. Try to transmit without permission and verify a clear rejection; reading trace data remains available.
4. Load a project from a different checkout and resolve its script path locally.
5. With a UDS plugin installed, its API is visible; without it, script execution produces an explicit missing-capability diagnostic.
6. Opening an unfamiliar ECU project does not automatically execute its scripts.

## Open decisions

Supported CPython version/build and runtime packaging, exact cache representation, worker startup budgets, optimized IPC contracts, host API versioning, tracing/debugger integration with external editors, scheduling determinism, permission persistence and OS-level isolation. The interpreter choice and preparation/native-execution direction are decided; see below.

## v0.6 accepted scripting decisions

| ID | Status | Requirement |
|---|---|---|
| REQ-SCR-019 | Accepted | Python is the primary scripting language. |
| REQ-SCR-020 | Accepted | Test automation supports both GUI execution and a headless CLI using the same core capabilities. |
| REQ-SCR-021 | Accepted | CLI returns deterministic exit codes, machine-readable results and uses virtual hardware without opening Slint. |

Acceptance: equivalent virtual-CAN script tests run in GUI and CLI with comparable outputs and matching pass/fail; slow Python callbacks cannot delay recording; opening an ECU project never executes untrusted scripts automatically. CPython version, dependencies and distribution remain design decisions; per-session process isolation and CPython are accepted.

## v0.7 implementation links

- [Python workers, external editor and function-based tests](15-python-tests-editor.md) are the canonical v0.7 requirements. REQ-SCR-022/023 and REQ-TEST-001 are Accepted.
- No full integrated Python editing environment is required; opening scripts in VS Code or another external editor is sufficient.
- No graphical test-case editor is required. GUI and CLI run test functions from Python files using the same execution service.


## Owner decision 2026-12-09 — CPython preparation and native execution

**Status:** Accepted direction; proposed implementation details are marked separately. Applies to DEV-042, coordinated with DEV-012 (scheduler), DEV-017 (service permissions), DEV-029 (project wiring), DEV-041 (triggers) and the central measurement engine (ADR-008). No implementation or verification status is implied.

### Requirements

| ID | Priority | Status | Requirement |
|---|---|---|---|
| REQ-SCR-027 | P1 | Accepted | CPython is the sole supported Python runtime. Preserve process-per-session isolation (REQ-SCR-022), Windows/Linux portability and GUI/CLI parity. Do not introduce RustPython, another Python interpreter, or a parallel general-purpose scripting runtime. |
| REQ-SCR-028 | P1 | Accepted | Validate and compile script sources to reusable CPython bytecode before measurement start; prepare authorized workers, imports, callbacks, dependencies, bounded buffers and logical bindings before activation. Measurement-bound code must not require source compilation or interpreter startup on the measurement hot path. |
| REQ-SCR-029 | P1 | Accepted | Python submits typed engineering jobs to existing Rust services; native Rust owns cyclic transmission, sequences, timers, filters, triggers, protocol timing and acquisition/recording operations. A submitted native job must not require a Python callback for each step or period. Use hardware scheduling when supported and qualified. |
| REQ-SCR-030 | P1 | Accepted | Support CAPL-like typed event registration, with core-side subscription/filter preparation, batching, bounded delivery and explicit loss accounting. Script processing must not block acquisition or recording, and active jobs remain session-, client- and endpoint-authorized. |
| REQ-SCR-031 | P1 | Accepted | A versioned, bounded native execution plan can express send, wait/deadline, typed event/signal conditions, bounded loops, branches, assertions, permitted protocol operations, logging and result reporting; validate and bind it before activation, without executing arbitrary Python in Rust. |
| REQ-SCR-032 | P1 | Accepted | Separate command/control transport from a batched typed data transport behind stable service contracts; retain bounded JSON control initially and qualify binary IPC or shared memory only if benchmarks justify the complexity. |
| REQ-SCR-033 | P1 | Accepted | Optimize supported numeric expressions, reductions and derived signals using native Rust kernels over typed batches; offer optional native Python extensions for isolated compute-only functions where profiling justifies them. |
| REQ-SCR-034 | P1 | Accepted | Qualify preparation, native job scheduling, IPC and callback throughput/latency, cancellation and memory/CPU isolation with reproducible Windows/Linux measurements; publish reference workloads, configurations and results. |
| REQ-SCR-035 | P1 | Accepted | Full standard Python programming semantics remain available in the supported CPython environment. A normal Python SDK is the primary authoring interface; native execution plans and declarative expressions are strictly optional optimizations, never prerequisites for scripts or tests. |
| REQ-SCR-036 | P1 | Accepted | Provide event-driven, bounded script delivery without requiring periodic polling during live measurement. Support both individual callbacks and opt-in typed batches, with configurable maximum batch size/bytes and maximum flush delay, explicit ordering, timestamp provenance and consumer-specific loss. |
| REQ-SCR-037 | P1 | Accepted | Design a low-copy typed buffer path for high-rate CAN, signal, XCP and future transport streams; support read-only buffer views and optional NumPy interoperability. Qualify binary IPC/shared memory and worker-local native SDK acceleration against a bounded baseline before making them required. |
| REQ-SCR-038 | P1 | Accepted | Provide explicit, authorized pre-measurement warm-up and a preparation extension point for optional native compilation of user computations. Supported Python scripts remain executable without a compiler or acceleration package. |
| REQ-SCR-039 | P1 | Accepted | Provide a qualified optimized CPython distribution or supported runtime configuration for Windows/Linux, with reproducible runtime identity and compatibility checks. Keep JIT, free-threaded builds, alternate compiler toolchains and optional native modules opt-in until qualified. |
| REQ-SCR-040 | P1 | Accepted | Provide Standard, Performance and High Performance script resource/optimization profiles without restricting Python semantics or weakening session isolation, authorization or capture safety; expose effective settings, capabilities, limitations and per-worker metrics. |
| REQ-SCR-041 | P1 | Accepted | Bound script transport memory and worker resource use, minimize allocation/conversion overhead and observe CPU, RSS, callback latency, queue depth, GC pauses and loss. Any optional GC or runtime tuning must be explicit, bounded and reversible. |


### Execution boundary

The primary SDK must expose ordinary Python functions, objects and documented synchronous/asynchronous operations, independent of optional plan builders. Users may freely combine normal Python functions, classes, control flow, exceptions, callbacks, asyncio and compatible third-party packages within the selected environment and applicable resource/permission policies. Do not restrict Python to a DSL or an AST subset, require a transpiler, or silently translate arbitrary user code. The underlying Rust service owns engineering operations regardless of whether they are invoked directly or through an optional plan. Security controls and timing limits remain in force; full language semantics do not imply unrestricted OS or hardware permissions or guaranteed compatibility with every package.

Acceptance (REQ-SCR-035): on Windows and Linux, run an ordinary CPython script and a test using functions, classes, loops, exceptions, a local module, async operations and a supported external package in a preconfigured environment. Exercise direct SDK calls, callbacks and a native cyclic job without importing or constructing any execution plan. Verify equivalent authorized service effects, structured errors, GUI/CLI parity and job cancellation. Separately test mixing ordinary Python logic with an optional plan in the same session. No automatic dependency installation or timing guarantee is implied.

Python is the orchestration and user-extension language. Rust is the execution owner for typed engineering operations, not a transpiler for unrestricted Python. A direct API call can submit a one-shot command, register a persistent cyclic job or submit a complete plan. Core-native timers and condition evaluation do not poll Python. A Python callback remains suitable for arbitrary user logic, test control flow or external libraries; code that depends on a Python result still incurs interpreter/IPC latency. Do not silently change its semantics or execute it on the capture thread.

Reuse the existing central scheduler, trigger engine, measurement subscription planner and versioned application-service/plugin capability registry. Do not introduce a second TX scheduler, protocol state machine, unbounded event queue or direct hardware access path. A plan stores typed operations, validated parameters, logical channels, capability requirements and explicit dependencies, rather than Python closures or raw pointers. At activation the host resolves exact runtime identities and generation, authorizes each operation and assigns an owned job handle. Pre-resolve immutable signal identifiers and reusable conditions; share compatible acquisition subscriptions rather than multiply physical sampling.

For proposed REQ-SCR-031, construct the plan through an explicit Python builder, validate operation types and units, bounded counts/loops, timeouts, branches and resource costs, then run the validated representation on the existing Rust services. All actions must retain their individual service checks; validation is not authorization. Reject unsupported operations and wait-free unbounded cycles before activation. Expose status, source location/step, timestamped results, error/timeout/cancellation and completion; never report success solely because a job was queued. Plans may be built in Prepare or submitted at runtime without interpreting source in the native execution path. No custom JIT is needed for this design.

Illustrative future API (not implemented or frozen):

```python
from canexus import can, measurement, plan, signals

@measurement.on_prepare
def prepare():
    # Declare a job; the Rust scheduler runs it only after authorized activation.
    can.register_cyclic(channel="powertrain", can_id=0x123,
                        data=b"\x01\x02", period_ms=10,
                        start="measurement_start")

    # Native conditions and operations, not Python callbacks for each frame.
    sequence = plan.create("wait_for_speed")
    sequence.wait_until(signals.ref("VehicleSpeed") > 30, timeout_ms=1000)
    sequence.send(channel="powertrain", can_id=0x124, data=b"\x01")
    sequence.submit(start="measurement_start")
```

Arbitrary Python callbacks remain in isolated workers. A callback can create or cancel jobs via the same API. Measurement-time and replay-time operations use the engine's declared clock and time domain; replay pause/seek invalidates or resets affected plans under the documented policy. No real-time guarantee beyond host OS, driver and adapter capability (DEV-DEC-018).

### Performance strategy and acceptance

- Separate preparation latency from activation latency, callback latency from native deadline jitter, and capture/recorder loss from script-specific loss. Bytecode caching removes compilation work, not the execution cost of Python instructions; do not assume faster steady-state execution.
- Reuse typed batches, prefilter before IPC, minimize object creation, avoid per-signal round trips and permit latest-value or lossless-within-budget subscriptions with explicit semantics. Keep control messages versioned and bounded. A binary/shared-memory data path must preserve versioning, bounded ownership, lifetime fences, loss accounting and permission isolation; no raw writable core pointers. Benchmark before selecting a transport.
- Native numeric kernels or optional PyO3 worker-local extensions may accelerate compute; detach from the GIL only while operating on owned native data. Native extensions do not bypass the service for hardware/active operations. Free-threaded CPython, JIT, Numba/Cython and native modules are optional optimizations, not baseline dependencies. Qualify runtime/package compatibility, performance and failure isolation before adopting any.
- Proposed initial budgets (REQ-SCR-034): zero additional capture/recorder loss attributable to scripts under the defined sustainable reference load; prepared-worker activation overhead below 10 ms and callback delivery P99 below 1 ms under a specified normal-load profile. These are engineering targets, not hard realtime or validated results. Report cold/warm startup separately, event enqueue-to-handler-entry, native scheduling lateness/skips, throughput, queue depth, CPU, RSS and loss by consumer. Fix reference CPU/OS/adapter, batch sizes, event rates, script count and measurement duration before accepting numerical targets; report overload behavior independently and do not conceal missed deadlines.
- Compare Python-per-period/per-event control with native cyclic/condition/sequence execution under identical virtual CAN/CAN FD workloads and concurrent recording. Suspend or overload the worker and verify an already authorized native job needs no interpreter wakeup while the worker is healthy and its ownership lease is valid; on worker death, cancellation, expiry or revocation cancel all its remaining jobs rather than orphaning them. Include signal-derived and plugin-backed operation fixtures, stale generation and fault injections, stop-all, slow callbacks, resource saturation and Windows/Linux GUI/CLI parity.

### Python execution acceleration (owner clarification 2026-12-09)

The goal is to accelerate normal CPython scripts and user calculations without requiring native plans, a restricted language or extra dependencies. The following implementation choices and qualification steps refine REQ-SCR-030/032–035 and REQ-SCR-036–041. They are not a claim that a particular compiler, transport or runtime build is already selected or faster.

**Event path (REQ-SCR-036/037).** Replace fixed-interval live polling with host-driven wakeups or a blocking event wait on the script side, with a separate bounded control/result path and cancellation independent of the Python handler. Polling may remain for explicit snapshot/query operations and as a diagnostic baseline. Wakeups are coalesced safely; no spin loop, lost wakeup or per-event request/reply is required. Prefilter and bind typed signal/channel IDs in Rust. Provide individual and batch callbacks, with explicit order within a subscription, sequence/clock/generation metadata, configurable item/byte limits and a time-based flush for sparse traffic. Never delay capture for a full batch or a slow callback; report per-consumer loss and backlog independently of recorder health. A batch callback need not receive a Python object per sample: expose typed contiguous or column-oriented read-only views with documented dtype, alignment, endianness and lifetime; use Python's buffer protocol/memoryview and optional NumPy views where supported. Bound leases, slots and bytes; immutable data must not be overwritten while a valid view exists. A slow reader may exhaust its own quota and lose subsequent events, never pin unbounded core memory. Do not reuse stale generation mappings. Isolate shared data to the exact authorized worker/source, prevent new deliveries on revocation, release or invalidate mappings on worker teardown and document that data already delivered cannot be recalled. No writable core buffers, raw cross-process pointers or direct hardware access. Shared memory may require a copy into an export buffer; claim zero-copy only for the measured transfer stages. Retain a bounded portable transport fallback if the optimized path is unavailable; report the actual path and never silently downgrade an explicitly required capability.

**Runtime and computation (REQ-SCR-038/039).** Qualify an optimized, versioned CPython build first (PGO/LTO where supported; evaluate tail-call interpreter variants if available). Preserve ordinary CPython compatibility, project environment selection and existing process-per-session boundaries. Evaluate optional Numba/LLVM for supported numeric kernels, Cython or mypyc for selected prebuilt modules, and a PyO3 worker-local SDK extension for batch views or native compute where profiling justifies it. These are optional capabilities, not mandatory dependencies or alternative Python interpreters. Native extension code remains in the isolated worker, subject to resource and trust controls; active operations must use the existing authenticated service. Use explicit signatures and synthetic/local test inputs for precompilation or warm-up; do not silently invoke arbitrary user functions or change their state. Avoid first-use compilation in a configured measurement-critical accelerated path; expose unprepared signatures as a clear diagnostic or an explicitly configured ordinary Python fallback. Compilation, builds and dependency preparation are bounded, cancellable, authorized and outside the capture path; no implicit package install/download, no generated runtime artifacts in ECU checkouts. Key compiled artifacts by source, compiler/runtime ABI, dependency versions, flags, target architecture/CPU features and relevant signature; invalidate incompatible artifacts, enforce cache quotas and keep trusted local caches outside the ECU tree. Preserve source-linked errors. Experimentally evaluate JIT and free-threaded CPython separately against the supported baseline; do not assume speedups, thread safety or package compatibility. Never require experimental builds or disable the GIL globally as a default optimization. SIMD, parallel native kernels and release of the GIL are permitted only with correct buffer ownership, thread-safety and bounded resource usage.

**Profiles (REQ-SCR-040/041).** Profiles are machine-local execution preferences, independent of script source and permission grants. Project-portable declarations may express required SDK features or latency/resource constraints; local resolution must expose incompatible settings before activation. Exact presets and budgets remain proposed until measured. All profiles retain full Python, native job access, preparation, event batching and isolation. No profile grants more hardware privileges, changes Python semantics, silently changes loss policy or claims hard realtime.

| Profile | Intended defaults (proposed, benchmark-gated) |
|---|---|
| Standard | Qualified CPython, pre-start bytecode/initialization, native engineering jobs, bounded event/batch delivery; optional optimized transport and explicit warm-up. No mandatory external acceleration package. |
| Performance | Same Python SDK; prefer qualified typed-buffer/low-copy transport, explicit pre-start warm-up and tuned batch/flush settings for high-rate measurement. Optional precompiled numeric kernels. |
| High Performance | Same Python SDK; Performance capabilities plus explicit machine-local CPU/RAM limits, optional affinity/priority and qualified runtime/native compiler options for specific workloads. Never starve capture/recorder; fall back only according to explicit capability policy. |

Reserve and reuse bounded buffers, reduce temporary Python objects and track allocation/GC costs. Default to normal GC; optional tuning must be opt-in per worker, monitor retained memory, restore settings on stop/reset, and never globally disable GC as a default. Process supervision must report per-worker limits and actual usage; OS resource isolation and priority controls need platform-specific validation. A worker exceeding its budget is throttled, failed or cancelled per documented policy without blocking capture or losing native-job cancellation.

**Qualification matrix (REQ-SCR-034/036–041).** Compare identical workloads on Windows/Linux with capture and recording active: polling versus event-driven delivery, per-event versus batch callbacks (vary batch size and maximum flush delay), JSON versus typed binary versus shared-memory views, cold/warm startup and first-call latency, ordinary Python numeric loops versus NumPy/optional precompiled kernels, and baseline versus candidate CPython builds. Measure P50/P95/P99/max callback latency, CPU, RSS/peak retained buffers, allocation/GC metrics, throughput, copies/bytes where measurable, scheduler jitter, drops and preparation time; record OS, CPU, interpreter/compiler versions, signatures, dependencies, workload and duration. Verify equivalent numeric results with documented tolerances, no additional capture/recording loss at sustainable reference load, sparse flush, wakeup/cancellation races, slow or crashed workers, stale/revoked mappings, held views, resource caps, incompatible cache/runtime/package revisions and GUI/CLI behavior. Exercise all three profiles, optional packages absent, explicitly required acceleration unavailable, and a conventional Python script with no optimization annotations. Include warm-up side-effect prevention, no preparation-time active operations, and no new project files. Publish measured evidence before enabling optional fast paths by default or promoting requirements to Verified.

### Lifecycle and safety

See [Python workers](15-python-tests-editor.md) for preparation, caching and activation gates. Preparation may declare jobs but never transmit, write calibration, flash, or perform active diagnostics on behalf of the application. Runtime permissions follow DEV-DEC-021 as amended by DEV-DEC-027 and REQ-TX-020: measurement start establishes ordinary channel readiness, not a grant to scripts or permission for protected operations. Active job intent and scoped script approval remain mandatory. No job survives measurement stop, project close, worker cancellation/crash/disconnect, lease expiry, owner revocation or invalid session generation; affected operations stop on endpoint faults. The scheduler/adapter rechecks authority and withdraws pending work where possible. Already accepted driver frames may not be recallable; report this explicitly. Stop all must remain available outside the Python event queue. Native jobs must have bounded resources, deadlines and observable ownership; a stalled worker cannot indefinitely retain permission. Worker-local computation, script loss and failure are visible without compromising the recorder.
