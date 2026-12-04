# DEV-007 follow-up — bounded Trace scan chunks

Status: implementation candidate; review and CI pending. Branch: `fix/DEV-007-bounded-trace-scan`; base: `387bbc54d0e39f591a56df2c809bcdbaf8d5b537`. Ownership: `trace_history.rs`, `tests/trace_history.rs` and this note only. No desktop, session, ingest, Cargo or shared backlog changes.

## Requirements and implementation

- REQ-TRACE-047 (Proposed): `TraceHistory::page_with_scan_limit` bounds result references and predicate evaluations independently. It preserves capture sequence, borrowed rows and history-version cursor identity.
- REQ-TRACE-048 / REQ-ARCH-016 (Proposed): sparse queries can yield between finite chunks; the caller can discard a continuation or reject stale results. This is a cooperative query primitive, not an asynchronous scheduler, cancellation latency proof or GUI integration.
- Existing `page_with` retains its existing row-limit behavior and delegates with the maximum scan budget. A chunk may be empty even when a continuation exists. The caller must keep filter semantics constant while resuming and bound its own predicate cost. No raw-data mutation or capture/recording filter changes.

## Verification

Three integration tests exercise sparse traversal across batch boundaries (including empty chunks), row-limit precedence, exact final scan boundary, stale cursor rejection, invalid limits and empty history. Existing Trace tests remain unchanged. No local Rust toolchain or clone is available; local Rustfmt, Clippy, build and test are not run. Exact-head Windows/Linux CI and independent review are required before merge. Requirement statuses are unchanged. GUI worker integration and cancellation timing remain open.
