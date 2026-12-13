# DEV-033 — fixture correlation and persistence validation

Ownership: DEV-033 test-only increment on `test/DEV-033-durable-fixture-correlation`, based on `377048b53c8f3af2c5ada03b568abe9877d12931`. Scope: `crates/canexus-core/tests/network_fixture_integration.rs`, `crates/canexus-core/tests/network_publication_comparison.rs` and this evidence note. DEV-017 (#398), DEV-028 and DEV-013 retain ownership of shared production contracts. No change to session identity, permission policy, capture hot path or production recording format. Coordination requests posted on #398 and #404; no agreement claimed. DEV-028 is already Done; its existing session generation API remains unchanged.

Request the full native Windows/Linux gate as this exercises the session/recording boundary. Exact-head workspace, native and post-merge evidence are pending. DEV-033 and REQ-NET-014 remain open.

## REQ-NET-014 traceability at the branch checkpoint

| Acceptance gate | Existing or added implementation and test | Evidence / remaining gap |
| --- | --- | --- |
| Common discovery and concurrent lifecycle | #134, #195, #198, #298; `registered_providers_replay_independent_clocks_into_trace_and_recorder` | Integrated fixture code; DEV-017 common logical measurement identity and authorized generic query remain open. |
| Variable payload and provenance | #99, #124, #138; generic Trace pagination with 60/1514/9014-byte frames | Existing fixture, no new payload representation. |
| Independent Trace and recording | #138 shared backing check; new `mixed_capture_persists_fixture_bytes_and_correlates_only_calibrated_epochs` | New test writes both transport types via one generic writer contract, calls `sync_all`, reopens and compares exact bytes including CAN ID, flags, DLC, channel, raw clock, sequence and Ethernet jumbo payload. Separate fixture files, not a production mixed-format writer or crash-recovery proof. |
| Bounded memory and independent progress | #99, #138, #298; `consumed_ethernet_loss_fences_recording_and_preserves_can_reserve` | Existing protected CAN headroom and loss/lease checks; new test checks all charges released after writer exit. |
| Clock uncertainty and generation invalidation | Existing `time::correlation`, new mixed fixture test | Rejects raw cross-domain delta, maps actual observations with explicit validity and uncertainty, rejects mismatched and restarted epochs. Calibration is synthetic, not a real synchronization claim. |
| Ethernet disabled / CAN compatibility | Extended `ethernet_capture_is_read_only_and_disabled_provider_never_gets_a_grant` | Full Classic/FD/remote/empty CAN fixture paginated through generic history with Ethernet disabled. |
| Comparison | Extended existing `network_publication_comparison` feature, #138 | Run both platforms; CAN-only and mixed 60/1514/9014-byte frames, 16,384 events per transport, 64 observations/batch; elapsed, throughput, publication histogram, total Ethernet payload bytes, managed peak and loss; managed bytes are not allocator call counts. Actual allocation evidence and production performance qualification remain open. |

Commands (from root; not executed locally):
```sh
cargo test --locked -p canexus-core --test network_fixture_integration
cargo test --locked -p canexus-core --features publication-benchmark --test network_publication_comparison -- --nocapture
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked --workspace
cargo test --locked --workspace --all-targets
python scripts/check_project_state.py
```

Local checkout unavailable (GitHub DNS resolution fails in the execution container); no Cargo executable. No local fmt, Clippy, build or test results. Full exact-head CI is required; do not merge on pending or failing checks. No change to canonical task or requirement status. The durable production recording contract needs agreement with DEV-013, including destination, versioning, bounded writer buffers, loss/finalization and recovery. No physical NIC or external SDK stabilization in scope.
