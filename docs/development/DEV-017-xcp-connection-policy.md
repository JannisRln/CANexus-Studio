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

## Increment 2 — host binding and virtual-ECU scenarios (2026-12-16)

`canexus_core::xcp::supervised::SupervisedEndpoint` executes supervisor actions through `CanHost::submit` (scheduler admission and live `TxAuthorization` unchanged), maps host notices (`Connected`, `Status`, `Rejected`, `Disconnected`, other traffic) and failures (tick timeout, receive/confirm/submit errors) back to the supervisor, and fences the host owner on Stop all, Measurement Stop, explicit disconnect and supervisor timeouts. A new generation replaces the invalidated owner with `CanHost::renew` (DEV-DEC-037): same route reservation and endpoint, current artifact, idle recovery-required owner, and one response budget without routed traffic since the last dispatch/confirmation/response.

Integration tests `crates/canexus-core/tests/xcp_supervised.rs` (real `CanHost`, `TxScheduler`, virtual ECU; partial A10–A12):

| Test | Scenario |
|---|---|
| `manual_default_sends_nothing_while_measurement_runs` | A10: manual default, passive hint, zero frames over 10 s |
| `unauthorized_or_listen_only_routes_never_transmit` | A11: no TX and no consumed attempts without authorization or in listen-only |
| `explicit_connect_then_bounded_health_checks` | A11: one CONNECT, at most one GET_STATUS per health interval |
| `auto_connect_joins_after_ecu_boot_with_fresh_generations` | A10/A11: ECU off → bounded backoff; ECU boots → renewed owner connects in a newer generation |
| `ecu_reset_is_detected_and_recovered_in_a_new_generation` | A12: reset → GET_STATUS timeout → loss → renewed CONNECT |
| `stop_all_fences_host_and_suppresses_until_new_measurement` | A12: Stop all fences the host owner, no frames until a new measurement |
| `explicit_disconnect_stops_retries_of_an_unreachable_ecu` | A11: explicit disconnect cancels retries |
| `renewal_requires_invalidated_owner_same_route_and_quiet_wire` | DEV-DEC-037 gates: `NotRecovering`, `RenewalMismatch`, `RouteNotQuiet` |

## Boundaries and remaining gaps

- Not yet wired into the desktop XCP widgets or the service dispatcher (the desktop does not yet run a production `CanHost`). Explicit disconnect sends one best-effort DISCONNECT only for an idle connected session under current gates (increment 3); otherwise it fences locally and reports `Step::LocalOnly` (remote state uncertain).
- Recording/plot gap provenance, identity/DAQ revalidation after renewal and passive capture independence on real capture remain open (A10/A12 remainder).
- Artifact change and ECU reset are reported by the runtime via `link_lost`; identity, address, capability and DAQ revalidation stay with the existing calibration owner.
- Default durations are design values from the lifecycle contract and are not qualified bounds. No virtual-ECU end-to-end run, native GUI, hardware or timing evidence is claimed.
- Next action: production desktop/service binding of `SupervisedEndpoint` to measurement Start/Stop/Stop all and the XCP Session Manager status.

## Evidence

Local Linux, Rust 1.100.0, base main `2a45bdd` (increment 2): `cargo fmt --all -- --check` and `cargo clippy --locked --workspace --all-targets -- -D warnings` passed; `cargo test --locked --workspace --all-targets` 2573 passed, 0 failed, 57 ignored (18 unit tests in `xcp::connection_policy`, 8 integration tests in `xcp_supervised`); `python scripts/check_project_state.py` valid. Windows CI pending.

## Increment 3 — best-effort explicit DISCONNECT (2026-12-16)

`SupervisedEndpoint::disconnect` now takes the TX context and gates. With an idle connected host session and all gates satisfied it admits exactly one XCP DISCONNECT through `CanHost::submit` (`Step::DisconnectSubmitted`); retries stay suppressed and a timeout only invalidates the owner. Without authorization, while a command is outstanding or when never connected it fences locally (`Step::LocalOnly`). Tests: `explicit_disconnect_of_connected_session_sends_one_disconnect`, `explicit_disconnect_without_authorization_fences_locally`, updated `explicit_disconnect_stops_retries_of_an_unreachable_ecu`.

## Increment 4 — multi-ECU sessions on one host (2026-12-16)

`canexus_core::xcp::sessions::Sessions` owns one `CanHost` and one `SupervisedEndpoint` per logical ECU (`EcuKey`: 1–64 ASCII letters/digits/`_-.`, the project identity, never an address or runtime handle). `add` assigns host endpoints and rejects duplicate keys and overlapping routes on the same channel (existing `RouteConflict`), bounded by `MAX_ECUS` = host capacity. Measurement Start/Stop, Stop all and `close` fan out; `connect`/`disconnect`/`passive_activity` address one ECU; `poll` evaluates gates and TX context per ECU (a missing or unarmed context only makes that ECU ineligible); `dispatch`/`receive`/`confirm`/`adapter_failed` attribute notices and failures to exactly one ECU (`CanHost::awaiting(request)`); `next_wake` is the earliest host deadline or supervisor wake (`ConnectionSupervisor::next_wake`). Renewal recreates the owner from the stored spec (`Definitions` is now `Clone`). No runtime state is persisted.

Integration tests `crates/canexus-core/tests/xcp_sessions.rs` (two virtual ECUs on one channel, shared scheduler):

| Test | Scenario |
|---|---|
| `registration_rejects_duplicates_and_overlapping_routes` | duplicate key, route overlap, unknown key |
| `opted_in_and_manual_ecus_are_independent` | A02/A10: auto ECU connects, manual ECU never probed; explicit connect leaves the other session untouched |
| `absent_ecu_does_not_block_or_disturb_the_other` | A10/A11: one ECU off with bounded retries while the other stays connected with one CONNECT; later boot connects |
| `reset_of_one_ecu_recovers_only_that_session` | A12: new generation only for the reset ECU |
| `disconnect_of_one_ecu_leaves_the_other_connected` | A02/A11: explicit disconnect is per ECU |
| `per_ecu_gates_and_stop_all_fan_out` | A11/A12: per-ECU endpoint ownership; Stop all fences both, no frames, no wake-up |
| `next_wake_tracks_the_earliest_session` | wake scheduling for a runtime loop |
| `adapter_failure_is_attributed_to_the_dispatching_ecu_only` | adapter TX failure backs off only the dispatching ECU |

Remaining: cross-process/worktree exclusive physical endpoint lease (A02), desktop/service binding replacing the single-session `send_engine::xcp` controller, DAQ start and identity revalidation after (re)connect.

## Increment 5 — typed ECU objects for the runtime (2026-12-16)

`canexus_project::xcp_ecu` interprets the storage contract's candidate provider fields of discovered ECU objects offline: `[transport]` with `kind = "xcp_can"` (logical `channel`, `master_id`/`slave_id` bounded by `extended`, distinct, `timeout_ms` 1–60000) and `[connection]` (`mode` manual/auto, `detection` passive/active/hybrid, `reconnect`, `retry_initial_ms` ≤ `retry_max_ms` in 1–600000, `health_check`). `ConnectionSettings::policy` yields the runtime `PolicyConfig`. Automatic active attempts require `mode = "auto"` with active or hybrid detection; passive detection never probes. The command budget is queue plus response. Unsupported transport kinds are reported before unknown fields. Unknown keys inside an interpreted table invalidate that ECU instead of being guessed, so no stored grant or adapter serial is possible. Other tables (`identity`, `daq`, …) are listed as uninterpreted and stay offline. `ecu_definitions(&loaded.objects)` parses each object independently. Reading never writes, creates files or grants TX; mapping the logical channel and runtime authorization remain separate.

Tests: 5 unit tests in `xcp_ecu` plus `crates/canexus-project/tests/xcp_ecu.rs` (two discovery roots, valid, baseline and unsupported Ethernet ECU objects; byte-identical files afterwards).

## Increment 6 — post-connect preparation per generation (2026-12-16)

`SupervisedEndpoint::with_preparation(Preparation{verify_identity, start_daq, require_match})` runs opt-in steps after every successful CONNECT, starting again from configuration in each new generation. Nothing of a previous generation is replayed. `readiness()` reports `Identifying`, `StartingDaq`, `Ready{compatibility}`, `Measuring{first_pid}` or `Blocked(..)`, and reports `NotConnected` for a lost or fenced generation. Identity uses the owner's identity contract (`Identify`/`ContinueIdentity`). A predefined list is started only after fresh GET_DAQ_PROCESSOR_INFO and GET_DAQ_LIST_MODE replies of the same generation confirm it (`ProcessorInfo::supports`, `ListMode::matches`). A list found running, selected or in a different mode is reported as `Blocked::DaqUnsupported` and never restarted. Dynamic DAQ is never started automatically. The following never count as link loss; the connection stays up:

- An ECU rejection (`Blocked::Rejected`).
- A local owner refusal, e.g. no DAQ resource in the CONNECT reply (`Blocked::Refused`).

Only host failures beyond a local protocol refusal mark loss. If a health check consumes the "immediately preceding" list-mode evidence, the mode is re-read at most twice. A due health check while the owner has a command in flight is deferred (`Step::Deferred`), so it no longer marks the session lost; that was a defect found here.

`VirtualEcu::with_predefined_daq_lists(n)` offers the DAQ resource and answers processor info, list mode (running flag) and start/stop. It verifies sequencing only, not acquisition.

New tests in `xcp_supervised` (module `preparation` plus one deferral test):

| Test | Scenario |
|---|---|
| `predefined_daq_starts_after_connect_and_restarts_in_each_new_generation` | A12: processor → mode → start; after an ECU reset exactly one start in the new generation |
| `missing_daq_resource_blocks_locally_but_keeps_the_connection` | Local refusal, nothing sent, still connected |
| `unsupported_list_is_never_started` | Processor evidence excludes the list |
| `already_running_list_blocks_instead_of_restarting` | Reconnect without ECU reset: the running list is reported, not restarted |
| `unknown_identity_blocks_daq_when_a_match_is_required` | `require_match` blocks DAQ |
| `identity_only_reports_ready_with_compatibility` | Readiness and Stop all |
| `preparation_waits_for_gates` | No preparation traffic without TX authorization |
| `due_health_check_defers_to_an_in_flight_command_of_the_same_owner` | Regression: busy owner is not lost |

Integration and remaining gaps:

- `EcuSpec::preparation` and `Sessions::readiness` carry this per ECU (test `preparation_is_per_ecu_and_repeated_only_for_the_reset_ecu` in `xcp_sessions`).
- `xcp_ecu` now interprets `[identity]`: `kind = "none"`, or `kind = "vendor_get_id_build_id"` with an explicit `get_id_type` of 128–255. The type is never guessed. `IdentityContract::build_id_contract()` gives the runtime `BuildIdContract`. Test: `identity_validation`. `[daq]` stays uninterpreted until events and predefined lists have a typed provider schema (no guessed events).
- Desktop binding and plot/recording gap provenance are open.

Local Linux evidence: fmt, Clippy (`-D warnings`) and `cargo test --locked --workspace --all-targets` passed: 2605 passed, 0 failed, 57 ignored.
