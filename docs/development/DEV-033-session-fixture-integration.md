# DEV-033 — Session fixture integration

Status: In Progress. Branch: `feat/DEV-033-session-fixture-integration`.
Parents: #134 `4d1be35` and #124 `045fcca`, both workspace and native
Windows/Linux CI successful. Both parent PRs are now integrated on main. The follow-up tree is refreshed
against `7c5940d`, preserving all unrelated main changes.
Scope: extract a shared borrowed fixture scheduler from #124 and route it
through #134's generation-scoped Ethernet input, retaining the original
checked-producer proof driver as a compatibility test harness.
Add end-to-end provider/Trace/Recorder evidence and loss tests. No GUI,
Trace storage or recording format changes; do not edit shared status
files while other PRs are active. DEV-017 remains a prerequisite.

## Implemented

The two parent revisions are real ordered Git parents, not copied parallel
implementations. Their verified runs are #124 workspace [47493365467](https://github.com/JannisRln/CANexus-Studio/actions/runs/47493365467)
and native [47493365515](https://github.com/JannisRln/CANexus-Studio/actions/runs/47493365515);
#134 workspace [47500314582](https://github.com/JannisRln/CANexus-Studio/actions/runs/47500314582)
and native [47500314579](https://github.com/JannisRln/CANexus-Studio/actions/runs/47500314579).
Those runs do not establish the combined revision's acceptance.

`VirtualEthernetAdapter` borrows validated chronological fixtures, advances
a source-local synthetic clock and emits exactly one due borrowed observation.
The original direct checked-ingest harness delegates scheduling to this
adapter. `EthernetCaptureInput::poll_virtual` checks generation, lifecycle
and configured source under the same ordered session lock used by CAN
before advancing the script. It then uses the direct Ethernet admission
path. Parsing and copying run outside the session lock, and admission
rechecks the lifecycle. If stop wins before admission, the payload charge is
returned and the fixture clock and cursor are restored. Byte-budget or ingest
rejections consume their sequence and appear in session health.

## Evidence

Four end-to-end integration tests in `network_fixture_integration.rs`:

- Both registered providers start concurrently, replay independent clock
  domains, preserve raw event IDs, ticks, direction and Ethernet bytes
  (60, 1514 and 9014 octets). Paginated generic Trace shares batch backing
  with the real format-independent Recorder worker. The writer is a test
  sink, not a durable Ethernet format.
- Stale, stopped and unknown-source polls cannot advance the fixture or
  allocate backing; backwards ticks are rejected.
- Borrowed adapter preserves fixture pointers and equal-tick ordering.
- A stalled Ethernet receiver exhausts its common budget, a fixture loss
  consumes the sequence, CAN continues in explicitly protected capture
  headroom, Ethernet recovers after release, and recorder loss fencing
  prevents a false complete outcome. All managed credits are returned.

The opt-in `network_publication_comparison.rs` test measures 16,384
identical CAN observations alone and interleaved with 16,384 Ethernet
observations (1514 bytes each) at 64 observations/batch. Both scenarios
check exact counts, zero loss, full publication latency sample coverage,
managed peak and release. It reports elapsed time, CAN and total event
rates, p95/p99 100-us publication histogram bounds, overflow samples and
managed peak bytes. CI explicitly prints the report on Windows and Linux.

Run locally:

```sh
cargo test --locked -p canexus-core --features publication-benchmark --test network_publication_comparison -- --nocapture
```

This sequential interleaved debug test is a comparative smoke measurement,
not a native hardware or production throughput benchmark. Fixture
allocation and validation are outside the measured interval; the peak
tracks managed batch and backing charges, not allocator call counts or RSS.
No timing threshold is enforced on variable shared CI runners.

## Remaining acceptance

The full common logical session/group identity and app-service permission
model of DEV-017 remain open. Provider enablement is internal selection,
not external SDK authorization. Typed sessions still have independent
generation IDs and timer workers. No physical NIC, TX, malformed capture
retention, durable Ethernet recording format or production line-rate claim.
REQ-NET-014 and DEV-033 remain open. The refreshed branch passed targeted
Linux formatting, Clippy and capture tests with and without the publication
feature. The deterministic stop-after-allocation test verifies cursor
restoration and refund. Exact workspace and native CI on both platforms are
required before integration.

## Shared application-service and plugin gate (follow-up)

Branch `feat/DEV-033-shared-service-admission`, based on main `2abaaedf`.

- Both fixture providers now start concurrently inside one project through
  the versioned AppService dispatcher, with explicit provider grants and
  independent generation handles. The existing typed Trace and Recorder
  evidence uses those sessions instead of bypassing service authorization.
- `AppService::with_resource_manager` keeps the existing capture and flexible
  pools in one admission domain. Synthetic Ethernet cannot consume protected
  CAN capture headroom. The legacy single-budget constructor retains its
  existing behavior for callers without a ResourceManager.
- Active virtual TX, diagnostic and calibration grants are rejected for
  Ethernet capture sessions. The synthetic source is capture-only.
- A protocol-plugin fixture uses one Host and the same AppService to receive
  borrowed CAN and Ethernet batches, rejects ungranted subscriptions, drops a
  queued Ethernet observation on revoke, continues CAN independently, and
  refuses reuse of a stopped generation's grant after restart.
- REQ-NET-014: common lifecycle, bounded admission and shared typed consumer
  evidence is exercised by `network_fixture_integration.rs`. This is not a
  stable public SDK, real NIC support or durable Ethernet format. The accepted
  requirement explicitly calls for a recording-contract test sink; durable
  Ethernet interoperability is a separate scope.
- DEV-017: these fixtures cover the shared host boundary, not the native
  desktop plugin manager's integration with the live capture owner. The
  remaining desktop, runner and external adapter gaps in the service contract
  must not be reported as verified by these tests.

Verification: local Rust tooling and a direct Git checkout are unavailable in
the connector environment. The changes require exact-head Windows/Linux
formatting, Clippy, build, tests and comparison evidence through CI. No
requirement status or task completion is asserted until integrated evidence
exists.

## Budget ownership across capture restart (REQ-NET-014)

Run `cargo test --locked -p canexus-core --test network_fixture_integration restarted_capture`.
Two subscribers take the same 128-byte observation while a third leaves it
queued. Stop discards the queued delivery. The remaining checked-out batch
still consumes the single-batch budget after restart. A stale generation
cannot consume input, while the current generation records a payload loss.
Releasing the final old delivery admits the next 96-byte observation at
sequence 1. The test checks the new charge and full refund after stop.
