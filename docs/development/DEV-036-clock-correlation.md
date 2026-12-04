# DEV-036 — Bounded clock-correlation foundation

Status: implementation integrated by [PR #87](https://github.com/JannisRln/CANexus-Studio/pull/87) at `387bbc5`. See [current verification](STATUS.md#integrated-core-foundations-2026-12-04).
Owner: independent clock-correlation task; branch `feat/DEV-036-clock-correlation`.
Base: `82d9b822bd6b7a4f0663393af5dccc5431516603`. The implementation is isolated from GUI, ingest, session, DBC, statistics, Cargo and CI. DEV-004 and DEV-028 are Done.

## Scope and requirements

- Accepted REQ-TIME-001: conservative comparison across explicitly correlated clock domains; raw hardware/host provenance remains unchanged. This is partial coverage only, not hardware timestamp selection or a synchronization implementation.
- Proposed REQ-TIME-002/003 and REQ-MEAS-023: explicit epoch identity, calibrated rational tick rate and offset, bounded uncertainty and a validity interval; reject discontinuity, stale epochs, extrapolation and unrepresentable arithmetic. Requirement statuses are unchanged.

`time::correlation` consumes existing `EventTimestamp` values. It maps only when the caller provides a matching source epoch and a validated calibration. The caller must supply unique epoch identities, roll the generation on resets/reconnects, and obtain calibration and a conservative uncertainty bound from a trusted provider. The reference epoch is not UTC. No inference of synchronization, automatic drift fitting, or session wiring occurs here. Integer arithmetic rounds fractional nanoseconds outward, using checked signed/unsigned arithmetic across the full representable range; unrepresentable final bounds return an error. Bounds that touch or overlap do not establish strict ordering. Comparison is not a total order.

The mapping and comparison perform constant work with no heap allocations or dependencies. The raw capture/Trace fast path remains untouched.

## Verification

Public API regression tests in `crates/canexus-core/tests/clock_correlation.rs` cover calibrated drift and offset, original hardware/host provenance, signed fractional rounding, two-source uncertainty and exact-point comparisons, distinct reference epochs, stale source epochs, domain/resolution mismatch, discontinuity, validity boundaries overflow, large offset-compensated deltas and 8,036 signed rational oracle cases. The initial CI formatting check failed and its exact diagnostics were applied. A separate local Python Fraction oracle (100,000 cases) confirmed the rounding formula and exposed avoidable intermediate conversion refusals; the signed/unsigned checked arithmetic removes that restriction. This was arithmetic-model verification, not Rust execution. GitHub Actions passed [workspace](https://github.com/JannisRln/CANexus-Studio/actions/runs/47277944483) and [desktop](https://github.com/JannisRln/CANexus-Studio/actions/runs/47277944487) checks for PR #87. The local Rust 1.100.0 Core and CLI all-target tests passed on the merge commit.

## Capture-session clock identity

`Generation::clock_epoch` derives a clock epoch from the generation carried by a capture delivery and its raw timestamp domain. It applies to counters that stay uninterrupted for the entire session. A reconnect that starts a new session produces a different epoch, even when the adapter reuses its source, domain, tick and event sequence.

| Requirement | Implementation | Test and status |
|---|---|---|
| REQ-TIME-001 (accepted), REQ-TIME-002/003 (proposed) | [Capture generation](../../crates/canexus-core/src/session.rs) can scope the existing affine correlation to the capture that produced the observation. | [Capture session integration fixture](../../crates/canexus-core/tests/capture_session.rs) maps a real virtual delivery and rejects a later capture's reused clock reading. All 12 capture-session tests passed locally on Linux with Rust 1.100.0. Coverage remains partial. |

A caller must distinguish clock identities, track resets within a session and keep session-derived epochs separate from those from independently assigned namespaces. Session generations are process-local. Persisted observations need a separately chosen identity and metadata model.

## Exclusions

Clock calibration acquisition/estimation, timestamp source selection, epoch lifecycle integration, synchronization quality assessment, real-device or cross-network accuracy, GUI display and recorder serialization remain open. No external API or plugin SDK is stabilized.
