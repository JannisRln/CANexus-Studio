# DEV-017 / DEV-012 — Headless XCP connection policy supervisor

2026-12-15 · Increment of the [XCP lifecycle contract](../requirements/xcp-session-lifecycle.md) for REQ-XCP-UX-010, REQ-XCP-UX-011 and REQ-XCP-UX-012 (all Accepted; no status promoted). Acceptance scenarios A10–A12 in [xcp-acceptance.md](../requirements/xcp-acceptance.md) remain open.

## Scope

`canexus_core::xcp::connection_policy::ConnectionSupervisor` is a deterministic, I/O-free per-ECU policy that decides when an active CONNECT or GET_STATUS may be *attempted*. It emits `Action::Connect`/`HealthCheck`/`Fence` with a session generation. Every action still passes the existing TX authorization and dispatch path (`can_lifecycle::CanCalibration`, `can_host`, TX scheduler). It owns no worker, timer, endpoint or permission. The runtime supplies monotonic time and current `Eligibility` gates on each call.

| Contract rule | Implementation | Test |
|---|---|---|
| Manual connection default; passive activity is only a hint | `PolicyConfig::default().auto_connect == false`; `passive_activity` sets `Status::passive_hint` only | `manual_default_never_emits_requests` |
| Active requests need running measurement, TX authorization, owned endpoint, healthy route, not listen-only; denied probes do not consume attempts | `Eligibility::blocker`; denied `request_connect` leaves the state unchanged; `poll` records `blocked_by` | `ineligible_requests_are_denied_without_state_change`, `auto_connect_waits_for_eligibility_without_consuming_attempts`, `connected_session_emits_no_health_check_when_gates_close` |
| Fresh generation per attempt; stale results never revive a session | strictly increasing `Generation`; `StaleGeneration` / `UnexpectedResult` errors | `explicit_connect_opens_generation_and_rejects_stale_results`, `health_timeout_loses_session_and_auto_recovery_uses_new_generation` |
| At most one outstanding control command | `Busy`; `poll` emits nothing while a command is outstanding | `retries_back_off_exponentially_and_are_capped`, `health_checks_are_suppressed_by_fresh_traffic_and_bounded` |
| Opt-in auto-connect, bounded exponential backoff 1 s → 10 s (design values) | `retry_delay`, `next_attempt` in status | `retries_back_off_exponentially_and_are_capped`, `negative_connect_response_backs_off` |
| Explicit disconnect suppresses retries until deliberate reconnect, also across a new measurement | `Suppression::ExplicitDisconnect` | `explicit_disconnect_suppresses_retries_until_deliberate_connect` |
| Stop all latches suppression for the measurement; Measurement Stop revokes; both fence outstanding work | `Suppression::StopAll` / `MeasurementStopped`, `Action::Fence` | `stop_all_latches_suppression_until_new_measurement`, `stop_all_fences_outstanding_health_check`, `measurement_stop_revokes_and_does_not_resume_without_new_start` |
| Health check only when connected and supported; suppressed by fresh traffic; timeout means loss | `health_interval`, `traffic`, `health_supported` | `health_checks_are_suppressed_by_fresh_traffic_and_bounded`, `health_unsupported_or_disabled_emits_nothing`, `manual_session_loss_is_not_retried` |
| Recovery only when opted in; otherwise Lost/manual | `auto_reconnect`, `State::Lost` | `loss_without_auto_reconnect_stays_lost` |
| Status instead of repeated modal errors | `Status` snapshot (`last_timeout`, `failed_attempts`, `next_attempt`, `blocked_by`) | covered by the tests above |

## Boundaries and remaining gaps

- Not yet wired into the desktop XCP widgets, the service dispatcher or the CAN host; open PRs #462/#466/#475 own the XCP UI and artifact paths and are not touched.
- Artifact change and ECU reset are reported by the runtime via `link_lost`; identity, address, capability and DAQ revalidation stay with the existing calibration owner.
- Default durations are design values from the lifecycle contract and are not qualified bounds. No virtual-ECU end-to-end run, native GUI, hardware or timing evidence is claimed.
- Next action: bind the supervisor to the shared XCP host and measurement Start/Stop/Stop all events, then run A10–A12 against the virtual ECU.

## Evidence

Local Linux, Rust 1.100.0, base main `3a1ed57`: `cargo fmt --all -- --check` and `cargo clippy --locked --workspace --all-targets -- -D warnings` passed; `cargo test --locked --workspace --all-targets` 2547 passed, 0 failed, 57 ignored (18 new unit tests in `xcp::connection_policy`); `python scripts/check_project_state.py` valid. Windows CI pending.
