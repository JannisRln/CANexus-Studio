# DEV-013/030/032 — desktop recording integration

Base `143d662`; #243, #238 and #258 already integrated. PCAPNG remains the default (original source/clock metadata); native MDF4 is selectable, with a relative capture clock and explicit metadata limitation. This is not a final product-wide format decision.

- Manual/trigger start uses the same immutable per-run format, exact ID (11/29-bit), channel, CAN format and direction filter and optional size/age rollover. The UI locks edits while a run is starting, running or finalizing. Invalid selections fail before disk creation.
- Native MDF4 uses actual CaptureBatch generation, source/channel routes and nominal capture tick mapping, the existing bounded rolling writer, and an independent completion marker. Cross-session deliveries cannot enter an existing writer. No hardware synchronization claim.
- Committed native MDF4 directories open via the sparse index, with no intermediate PCAPNG. Incomplete/unordered runs explicitly fail instead of being called complete; existing CLI recovery remains available.
- Recorder counters expose intentional filter exclusions; final capture drain reports final main-session loss.

## Traceability and verification

| Requirement | Implementation | Evidence requested |
|---|---|---|
| REQ-LOG-001/002/003/004 | Native format selection and existing rolling workers | Desktop virtual MDF4 record/reopen test; prior independent asammdf and 8 GiB headless runs |
| REQ-LOG-005 | Independent size/time rollover controls | Existing PCAPNG/MDF4 rolling tests |
| REQ-LOG-006, REQ-TX-014/015 | Separate capture/Trace and immutable recording selection, counters | Desktop filter validation and native filtered recording test; existing capture/record/replay tests |
| REQ-TX-016 | Native MDF4 index-backed replay | Existing index tests and desktop record/reopen test |

No local Rust toolchain or checkout/network access. Hosted exact-head workspace fmt, Clippy, build, tests and native Windows/Linux gates are required. No test result or Done status claimed in advance. Remaining: real hardware/Windows large-volume and near-full filesystem, persistent recording settings and original MDF4 source/clock provenance, bus-state event recording, full cross-device clock policy and pre-trigger recording. No shared backlog edits to avoid concurrent-agent conflicts.

Follow-up: exact hosted Rustfmt diagnostics applied; existing UI lifecycle test now binds a real session generation. Capture error and final main/relay loss prevent misleading healthy completion; counters distinguish unacknowledged observations from known loss. The new capture-failure regression test verifies that no completion marker is published.

Desktop recovery follow-up: a separate worker supports non-destructive PCAPNG and unfinished native MDF4 file salvage. It requires explicit confirmation the source is inactive, a matching new file outside the original run directory, and offers cancellation; it never creates a completion marker. Three regression tests cover both formats, source preservation, no overwrite, cancellation and path isolation. Recovered single files can be opened through the existing offline paths. Directory-wide salvage and external concurrent mutation remain unsupported.
