# DEV-029 — Project-backed XCP ELF lifetime

Status: implementation in progress on PR #236. Partial REQ-XCP-ELF-001, REQ-MEAS-002/020, REQ-PATH-003/007/012 and REQ-UX-011; no requirement promotion.

## Contract

- A trusted project resource worker selects one configured ELF index from `LoadedProject`, reads exactly its scoped load-time revision with a caller-provided byte budget (absolute per-artifact ceiling 256 MiB), and returns `ElfArtifact` with immutable bytes. The XCP host validates ELF/DWARF on registration. No addresses, cache or generated files are written into the checkout.
- `ElfRevisionMonitor` owns only the path/revision and shared irreversible validity token; no duplicate ELF allocation. Call `check` on a resource worker to observe metadata changes, or `invalidate` on reload/project close. Use `verify_contents` for explicit byte-for-byte checks with a 64 KiB scratch buffer (worker only). Any failure revokes the same token; restoring a file never resurrects the old session.
- The host binds the immutable snapshot using `CanHost::register_guarded`. Each endpoint checks the token before admitting, dispatching, processing RX and accepting adapter reports, and at tick. Revocation clears pending/prepared writes and buffered replies, withdraws scheduler work, and retains route reservations until a fresh transport boundary. Other endpoints remain independent. `SessionView::artifact_current` is false immediately on revocation, even before tick. Affected views must not interpret old state/evidence as current.
- Worker-to-host handoff: the worker must wake the capture/adapter host promptly on revocation; the host serializes final dispatch with context changes, revalidates the live TX authorization and withdraws adapter-queued requests using the existing scheduler cancellation mechanism. The guard does not authorize TX, retract driver-accepted frames or lock files against concurrent mutation. An already dispatched write may have reached the ECU.

## Verification

Headless cross-crate integration tests construct a valid stripped ELF in a project, register the actual XCP host, queue a CONNECT and revoke via the changed file's monitor, verify cancellation and recovery, and check independent project scopes, limits and byte-check failure. Core virtual ECU tests cover revoked queued dispatch, buffered RX before adapter confirmation, independent owners and a prepared calibration write whose DOWNLOAD is denied after revocation.

## Remaining scope

No desktop XCP worker or A2L/metadata-file schema is introduced in this increment. The existing host's unguarded registration remains for explicitly supplied immutable fixtures and trusted non-project hosts; production project binding must use the guarded path. Callers must budget aggregate snapshots and run indexing/content checks off the GUI/capture thread. Metadata polling cannot detect every equal-metadata write; byte verification is explicit and not an atomic security boundary. The actual desktop worker, wake-up scheduling, A2L/metadata dependency binding, physical adapter-queue cancellation integration, DAQ, hardware and native XCP UX remain open. No new dependencies or capture-hot-path file I/O.
