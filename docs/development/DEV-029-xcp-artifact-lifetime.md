# DEV-029 — Project-backed XCP ELF lifetime

Status: implementation in progress on PR #236. Partial REQ-XCP-ELF-001, REQ-MEAS-002/020, REQ-PATH-003/007/012 and REQ-UX-011; no requirement promotion.

## Contract

- A trusted project resource worker selects one configured ELF index from `LoadedProject`, reads exactly its scoped load-time revision with an optional caller-provided byte budget (ordinary project use has no fixed per-artifact ceiling per REQ-XCP-UX-019), and returns `ElfArtifact` with immutable bytes. The XCP host validates ELF/DWARF on registration. No addresses, cache or generated files are written into the checkout.
- `ElfRevisionMonitor` owns only the path/revision and shared irreversible validity token; no duplicate ELF allocation. Call `check` on a resource worker to observe metadata changes, or `invalidate` on reload/project close. Use `verify_contents` for explicit byte-for-byte checks with a 64 KiB scratch buffer (worker only). Any failure revokes the same token; restoring a file never resurrects the old session.
- The host binds the immutable snapshot using `CanHost::register_guarded`. Each endpoint checks the token before admitting, dispatching, processing RX and accepting adapter reports, and at tick. Revocation clears pending/prepared writes and buffered replies, withdraws scheduler work, and retains route reservations until a fresh transport boundary. Other endpoints remain independent. `SessionView::artifact_current` is false immediately on revocation, even before tick. Affected views must not interpret old state/evidence as current.
- Worker-to-host handoff: the worker must wake the capture/adapter host promptly on revocation; the host serializes final dispatch with context changes, revalidates the live TX authorization and withdraws adapter-queued requests using the existing scheduler cancellation mechanism. The guard does not authorize TX, retract driver-accepted frames or lock files against concurrent mutation. An already dispatched write may have reached the ECU.

## Background monitoring and wake handoff

`ElfWatchWorker` owns at most 64 explicitly selected snapshot monitors and one OS thread. The first metadata scan runs immediately, then after a caller-selected interval of 10 ms to 2 s. Tokens are revoked before nonblocking host notification; the worker sends at most one scan notification per newly revoked snapshot and does not queue resource payloads. A caller supplies the positive-capacity host command queue and a cheap wake-only message constructor. A full queue is safe only when the host ticks on every iteration and services normal timers regardless of notification. A notification never authorizes TX. The worker does not own the scheduler, adapter or ELF byte buffers.

Stopping/dropping the worker scope synchronously revokes all tokens without joining a thread or waiting for filesystem I/O. Worker exit and failed startup also revoke the supplied tokens. Close and worker exit may send duplicate wake messages; they carry no endpoint or project identity and cannot apply stale data. One worker belongs to one explicitly controlled binding scope; callers must retain it while using the bindings. A new project/reload requires fresh artifacts, not reactivation of old tokens. Metadata scans may block on a slow filesystem, so the interval is not a guaranteed maximum detection delay. The capture worker should continue driving deadlines and cancellation independently of filesystem activity.

## Verification

Headless cross-crate integration tests construct a valid stripped ELF in a project, register the actual XCP host, queue a CONNECT and revoke via the changed file's monitor, verify cancellation and recovery, and check independent project scopes, limits and byte-check failure. Core virtual ECU tests cover revoked queued dispatch, buffered RX before adapter confirmation, independent owners and a prepared calibration write whose DOWNLOAD is denied after revocation.

Five additional worker regressions cover automatic detection and cancellation through a real two-endpoint host, queue saturation, external revocation, invalid configuration and dropping the scope with a closed receiver. No manual filesystem check is needed by the host in the automatic detection test.

## Remaining scope

No desktop XCP worker or A2L/metadata-file schema is introduced in this increment. The existing host's unguarded registration remains for explicitly supplied immutable fixtures and trusted non-project hosts; production project binding must use the guarded path. Callers must budget aggregate snapshots and run indexing/content checks off the GUI/capture thread. Metadata polling cannot detect every equal-metadata write; byte verification is explicit and not an atomic security boundary. The actual desktop worker and command-loop hookup, A2L/metadata dependency binding, physical adapter-queue cancellation integration, DAQ, hardware and native XCP UX remain open. No new dependencies or capture-hot-path file I/O.

## Resident resource follow-up (2026-12-15)

Shared immutable bytes and the prepared borrowed catalog are retained by one opened project instance; cloned project values share the cache, independent opens do not. Each `ElfArtifact` owns a locally closable revocation token linked to the shared firmware generation. A detected file change or failed content comparison revokes every consumer of that generation. Work is on-demand and worker-side; no disk index or checkout writes. Existing explicit byte verification remains mandatory before sensitive use. The desktop adopts ELF metadata observations independently of DBC/script changes and drafts; the default-enabled session toggle can retain manual reload behavior. A visible configured consumer prepares the new generation asynchronously. Unchanged-content deduplication, in-flight cancellation, full provider integration and native qualification remain separate gates.

Combined integration: manifest observation is part of the existing project scan. A stale or unavailable root prevents adopting new ELF revisions and withdraws tracked bindings. Shared catalog preparation is used by the hierarchical Symbol Explorer and DAQ type checks. Symbol edit conflicts preserve drafts; no implicit save or ECU operation.
