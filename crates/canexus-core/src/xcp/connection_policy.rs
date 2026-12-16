//! Deterministic per-ECU XCP connection policy (REQ-XCP-UX-010/011/012).
//!
//! The supervisor decides *when* an explicitly configured ECU session may
//! issue an active CONNECT or GET_STATUS health command. It never performs
//! I/O, owns no worker or timer and grants no permission: every emitted
//! [`Action`] still has to pass the existing TX authorization and dispatch
//! path (for example [`super::can_lifecycle::CanCalibration`]).
//!
//! Invariants enforced here:
//! - Manual connection is the default; auto-connect is an explicit opt-in.
//! - Passive bus activity is a hint only and never marks a session connected.
//! - At most one control command is outstanding per session.
//! - Every connection attempt opens a fresh, strictly increasing generation;
//!   results of older generations are rejected and never revive a session.
//! - Ineligible routes (measurement stopped, no authorization, foreign or
//!   listen-only endpoint, unhealthy route) never consume an attempt.
//! - Explicit disconnect suppresses retries for that ECU, and Stop all latches
//!   suppression for the measurement, until a deliberate new start.
//! - Retries use bounded exponential backoff; timeouts produce status, not
//!   repeated errors.

use std::time::Duration;

/// Opaque, strictly increasing session generation of one supervisor.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Generation(u64);

impl Generation {
    /// Returns the raw counter value, for diagnostics and provenance only.
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Connection policy values. Defaults follow the accepted design values of
/// the XCP lifecycle contract and remain subject to qualification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PolicyConfig {
    /// Join a running authorized measurement automatically (default off).
    pub auto_connect: bool,
    /// Reconnect after loss while auto-connect is enabled (default on).
    pub auto_reconnect: bool,
    /// First retry delay (default 1 s).
    pub initial_retry: Duration,
    /// Upper bound of the exponential retry delay (default 10 s).
    pub max_retry: Duration,
    /// Send GET_STATUS health checks while connected and supported.
    pub health_check: bool,
    /// Minimum silence before a health check (default 1 s).
    pub health_interval: Duration,
    /// Dispatch-to-response budget of one control command (default 1 s).
    pub command_timeout: Duration,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            auto_connect: false,
            auto_reconnect: true,
            initial_retry: Duration::from_secs(1),
            max_retry: Duration::from_secs(10),
            health_check: true,
            health_interval: Duration::from_secs(1),
            command_timeout: Duration::from_secs(1),
        }
    }
}

/// Rejected configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigError {
    ZeroDuration,
    RetryBoundsInverted,
}

impl PolicyConfig {
    /// Validates that all durations are non-zero and the retry bounds ordered.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.initial_retry.is_zero()
            || self.max_retry.is_zero()
            || self.health_interval.is_zero()
            || self.command_timeout.is_zero()
        {
            return Err(ConfigError::ZeroDuration);
        }
        if self.initial_retry > self.max_retry {
            return Err(ConfigError::RetryBoundsInverted);
        }
        Ok(())
    }
}

/// Current gates supplied by the runtime on every decision. The supervisor
/// only reads them; it cannot create or extend any of them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Eligibility {
    pub measurement_running: bool,
    pub tx_authorized: bool,
    pub endpoint_owned: bool,
    pub route_healthy: bool,
    pub listen_only: bool,
}

impl Eligibility {
    /// Returns the first failing gate, if any.
    pub fn blocker(&self) -> Option<Ineligible> {
        if !self.measurement_running {
            Some(Ineligible::MeasurementNotRunning)
        } else if self.listen_only {
            Some(Ineligible::ListenOnly)
        } else if !self.tx_authorized {
            Some(Ineligible::NotAuthorized)
        } else if !self.endpoint_owned {
            Some(Ineligible::EndpointNotOwned)
        } else if !self.route_healthy {
            Some(Ineligible::RouteUnavailable)
        } else {
            None
        }
    }
}

/// Why an active request may not be sent now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ineligible {
    MeasurementNotRunning,
    ListenOnly,
    NotAuthorized,
    EndpointNotOwned,
    RouteUnavailable,
}

/// Observable connection state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// Manual/initial state; no request is ever emitted from here.
    Disconnected,
    /// Opted-in profile waiting for an eligible route or the next attempt.
    WaitingForEcu,
    /// CONNECT dispatched for the current generation.
    Connecting,
    /// CONNECT acknowledged for the current generation.
    Connected,
    /// Loss detected without an eligible automatic recovery.
    Lost,
}

/// Why automatic work is currently suppressed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Suppression {
    /// The user disconnected this ECU explicitly.
    ExplicitDisconnect,
    /// Global Stop all latched suppression for the measurement.
    StopAll,
    /// The measurement stopped; a new one is required for automatic work.
    MeasurementStopped,
}

/// Kind of the single outstanding control command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    Connect,
    HealthCheck,
}

/// Single outstanding control command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Outstanding {
    pub command: Command,
    pub generation: Generation,
    pub deadline: Duration,
}

/// Work the runtime should attempt through its authorized dispatch path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    None,
    Connect(Generation),
    HealthCheck(Generation),
    /// An outstanding command was cancelled or fenced; the runtime must
    /// discard any queued frame or late response of this generation.
    Fence(Generation),
}

/// Rejected supervisor input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    ClockMovedBackwards,
    Ineligible(Ineligible),
    /// Another control command is still outstanding.
    Busy,
    /// The result belongs to an older or unknown generation.
    StaleGeneration,
    /// The result does not match the outstanding command kind.
    UnexpectedResult,
    /// The generation counter is exhausted.
    GenerationOverflow,
}

/// Read-only snapshot for status presentation (no modal errors).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    pub state: State,
    pub generation: Option<Generation>,
    pub suppression: Option<Suppression>,
    pub outstanding: Option<Outstanding>,
    /// Consecutive failed attempts since the last success.
    pub failed_attempts: u32,
    pub next_attempt: Option<Duration>,
    /// Last gate that prevented an automatic attempt.
    pub blocked_by: Option<Ineligible>,
    /// Passive activity was observed; this is not proof of reachability.
    pub passive_hint: bool,
    /// The last command of the current generation timed out.
    pub last_timeout: bool,
}

/// Per-ECU connection supervisor.
#[derive(Clone, Debug)]
pub struct ConnectionSupervisor {
    config: PolicyConfig,
    state: State,
    next_generation: u64,
    current: Option<Generation>,
    suppression: Option<Suppression>,
    outstanding: Option<Outstanding>,
    failed_attempts: u32,
    next_attempt: Option<Duration>,
    blocked_by: Option<Ineligible>,
    passive_hint: bool,
    last_timeout: bool,
    health_supported: bool,
    last_activity: Option<Duration>,
    now: Duration,
}

impl ConnectionSupervisor {
    /// Creates a disconnected supervisor; nothing is sent until an explicit
    /// connect or an opted-in measurement start.
    pub fn new(config: PolicyConfig) -> Result<Self, ConfigError> {
        config.validate()?;
        Ok(Self {
            config,
            state: State::Disconnected,
            next_generation: 1,
            current: None,
            suppression: None,
            outstanding: None,
            failed_attempts: 0,
            next_attempt: None,
            blocked_by: None,
            passive_hint: false,
            last_timeout: false,
            health_supported: false,
            last_activity: None,
            now: Duration::ZERO,
        })
    }

    pub fn config(&self) -> PolicyConfig {
        self.config
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn status(&self) -> Status {
        Status {
            state: self.state,
            generation: self.current,
            suppression: self.suppression,
            outstanding: self.outstanding,
            failed_attempts: self.failed_attempts,
            next_attempt: self.next_attempt,
            blocked_by: self.blocked_by,
            passive_hint: self.passive_hint,
            last_timeout: self.last_timeout,
        }
    }

    /// Explicit user Connect. Clears explicit-disconnect and Stop-all
    /// suppression only when every current gate is satisfied; a denied
    /// request changes nothing.
    pub fn request_connect(&mut self, now: Duration, gates: &Eligibility) -> Result<Action, Error> {
        self.advance(now)?;
        if self.outstanding.is_some() {
            return Err(Error::Busy);
        }
        if let Some(blocker) = gates.blocker() {
            return Err(Error::Ineligible(blocker));
        }
        if self.state == State::Connected {
            return Ok(Action::None);
        }
        self.suppression = None;
        self.failed_attempts = 0;
        self.dispatch_connect(now)
    }

    /// Explicit user Disconnect: fences outstanding work and suppresses
    /// retries until a deliberate reconnect or new opted-in start.
    pub fn request_disconnect(&mut self, now: Duration) -> Result<Action, Error> {
        self.advance(now)?;
        Ok(self.halt(Suppression::ExplicitDisconnect))
    }

    /// A measurement started. With auto-connect enabled and no explicit
    /// disconnect, the ECU waits for an eligible attempt immediately.
    pub fn measurement_started(&mut self, now: Duration) -> Result<(), Error> {
        self.advance(now)?;
        if matches!(
            self.suppression,
            Some(Suppression::StopAll | Suppression::MeasurementStopped)
        ) {
            self.suppression = None;
        }
        if self.config.auto_connect
            && self.suppression.is_none()
            && matches!(self.state, State::Disconnected | State::Lost)
        {
            self.state = State::WaitingForEcu;
            self.failed_attempts = 0;
            self.next_attempt = Some(now);
        }
        Ok(())
    }

    /// The measurement stopped: authorization is revoked and all work fenced.
    pub fn measurement_stopped(&mut self, now: Duration) -> Result<Action, Error> {
        self.advance(now)?;
        let keep_explicit = self.suppression == Some(Suppression::ExplicitDisconnect);
        let action = self.halt(Suppression::MeasurementStopped);
        if keep_explicit {
            self.suppression = Some(Suppression::ExplicitDisconnect);
        }
        Ok(action)
    }

    /// Global Stop all: fences work and latches suppression of automatic
    /// connect/reconnect for this measurement.
    pub fn stop_all(&mut self, now: Duration) -> Result<Action, Error> {
        self.advance(now)?;
        let keep_explicit = self.suppression == Some(Suppression::ExplicitDisconnect);
        let action = self.halt(Suppression::StopAll);
        if keep_explicit {
            self.suppression = Some(Suppression::ExplicitDisconnect);
        }
        Ok(action)
    }

    /// Passive observation of matching traffic without a session. It is a
    /// hint for presentation and never changes the connection state.
    pub fn passive_activity(&mut self, now: Duration) -> Result<(), Error> {
        self.advance(now)?;
        self.passive_hint = true;
        Ok(())
    }

    /// Fresh valid traffic (for example DTOs) of the current connected
    /// generation; it suppresses redundant health checks.
    pub fn traffic(&mut self, generation: Generation, now: Duration) -> Result<(), Error> {
        self.advance(now)?;
        if self.state != State::Connected || self.current != Some(generation) {
            return Err(Error::StaleGeneration);
        }
        self.last_activity = Some(now);
        Ok(())
    }

    /// Positive CONNECT response of `generation`. `health_supported` states
    /// whether GET_STATUS may be used for this session.
    pub fn connect_succeeded(
        &mut self,
        generation: Generation,
        now: Duration,
        health_supported: bool,
    ) -> Result<(), Error> {
        self.advance(now)?;
        self.take_outstanding(Command::Connect, generation)?;
        self.state = State::Connected;
        self.failed_attempts = 0;
        self.next_attempt = None;
        self.blocked_by = None;
        self.last_timeout = false;
        self.health_supported = health_supported;
        self.last_activity = Some(now);
        Ok(())
    }

    /// Negative CONNECT response or dispatch failure of `generation`.
    pub fn connect_failed(&mut self, generation: Generation, now: Duration) -> Result<(), Error> {
        self.advance(now)?;
        self.take_outstanding(Command::Connect, generation)?;
        self.last_timeout = false;
        self.after_failure(now);
        Ok(())
    }

    /// Positive GET_STATUS response of the current generation.
    pub fn health_ok(&mut self, generation: Generation, now: Duration) -> Result<(), Error> {
        self.advance(now)?;
        self.take_outstanding(Command::HealthCheck, generation)?;
        self.last_activity = Some(now);
        Ok(())
    }

    /// Failed GET_STATUS of the current generation: the session is lost.
    pub fn health_failed(&mut self, generation: Generation, now: Duration) -> Result<(), Error> {
        self.advance(now)?;
        self.take_outstanding(Command::HealthCheck, generation)?;
        self.lose(now);
        Ok(())
    }

    /// Reset, bus-off, artifact change or another proven loss of the current
    /// session. Outstanding work is fenced; recovery needs a new generation.
    pub fn link_lost(&mut self, now: Duration) -> Result<Action, Error> {
        self.advance(now)?;
        let fenced = self.outstanding.take().map(|o| o.generation);
        if matches!(self.state, State::Connected | State::Connecting) {
            self.lose(now);
        }
        Ok(fenced.map_or(Action::None, Action::Fence))
    }

    /// Advances deadlines and returns at most one action. Must be called by
    /// the runtime with the current gates; it never emits while a command is
    /// outstanding or while suppressed.
    pub fn poll(&mut self, now: Duration, gates: &Eligibility) -> Result<Action, Error> {
        self.advance(now)?;
        if let Some(outstanding) = self.outstanding {
            if now < outstanding.deadline {
                return Ok(Action::None);
            }
            self.outstanding = None;
            self.last_timeout = true;
            match outstanding.command {
                Command::Connect => self.after_failure(now),
                Command::HealthCheck => self.lose(now),
            }
            return Ok(Action::Fence(outstanding.generation));
        }
        if self.suppression.is_some() {
            return Ok(Action::None);
        }
        match self.state {
            State::WaitingForEcu => {
                if self.next_attempt.is_some_and(|due| now < due) {
                    return Ok(Action::None);
                }
                if let Some(blocker) = gates.blocker() {
                    self.blocked_by = Some(blocker);
                    return Ok(Action::None);
                }
                self.dispatch_connect(now)
            }
            State::Connected => {
                if let Some(blocker) = gates.blocker() {
                    self.blocked_by = Some(blocker);
                    return Ok(Action::None);
                }
                if !self.config.health_check || !self.health_supported {
                    return Ok(Action::None);
                }
                let since = self.last_activity.unwrap_or(Duration::ZERO);
                if now.saturating_sub(since) < self.config.health_interval {
                    return Ok(Action::None);
                }
                let generation = self.current.ok_or(Error::StaleGeneration)?;
                self.outstanding = Some(Outstanding {
                    command: Command::HealthCheck,
                    generation,
                    deadline: self.deadline(now)?,
                });
                Ok(Action::HealthCheck(generation))
            }
            State::Disconnected | State::Connecting | State::Lost => Ok(Action::None),
        }
    }

    /// Earliest host time at which [`Self::poll`] may produce an action
    /// with unchanged gates, or `None` when it can only react to new input.
    /// Suppressed and manual idle sessions need no wake-up.
    pub fn next_wake(&self) -> Option<Duration> {
        if let Some(outstanding) = self.outstanding {
            return Some(outstanding.deadline);
        }
        if self.suppression.is_some() {
            return None;
        }
        match self.state {
            State::WaitingForEcu => Some(self.next_attempt.unwrap_or(self.now)),
            State::Connected if self.config.health_check && self.health_supported => Some(
                self.last_activity
                    .unwrap_or(self.now)
                    .saturating_add(self.config.health_interval),
            ),
            _ => None,
        }
    }

    /// Retry delay after `failed` consecutive failures (1-based), bounded.
    pub fn retry_delay(&self, failed: u32) -> Duration {
        let shift = failed.saturating_sub(1).min(31);
        self.config
            .initial_retry
            .checked_mul(1u32 << shift)
            .map_or(self.config.max_retry, |d| d.min(self.config.max_retry))
    }

    fn advance(&mut self, now: Duration) -> Result<(), Error> {
        if now < self.now {
            return Err(Error::ClockMovedBackwards);
        }
        self.now = now;
        Ok(())
    }

    fn deadline(&self, now: Duration) -> Result<Duration, Error> {
        now.checked_add(self.config.command_timeout)
            .ok_or(Error::ClockMovedBackwards)
    }

    fn dispatch_connect(&mut self, now: Duration) -> Result<Action, Error> {
        let deadline = self.deadline(now)?;
        let generation = Generation(self.next_generation);
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or(Error::GenerationOverflow)?;
        self.current = Some(generation);
        self.state = State::Connecting;
        self.next_attempt = None;
        self.blocked_by = None;
        self.health_supported = false;
        self.last_activity = None;
        self.outstanding = Some(Outstanding {
            command: Command::Connect,
            generation,
            deadline,
        });
        Ok(Action::Connect(generation))
    }

    fn take_outstanding(&mut self, command: Command, generation: Generation) -> Result<(), Error> {
        match self.outstanding {
            Some(o) if o.generation != generation => Err(Error::StaleGeneration),
            Some(o) if o.command != command => Err(Error::UnexpectedResult),
            Some(_) => {
                self.outstanding = None;
                Ok(())
            }
            None => Err(Error::StaleGeneration),
        }
    }

    fn automatic(&self) -> bool {
        self.config.auto_connect && self.suppression.is_none()
    }

    fn after_failure(&mut self, now: Duration) {
        self.failed_attempts = self.failed_attempts.saturating_add(1);
        if self.automatic() {
            self.state = State::WaitingForEcu;
            self.next_attempt = Some(now.saturating_add(self.retry_delay(self.failed_attempts)));
        } else {
            self.state = State::Disconnected;
            self.next_attempt = None;
        }
    }

    fn lose(&mut self, now: Duration) {
        self.health_supported = false;
        self.last_activity = None;
        if self.automatic() && self.config.auto_reconnect {
            self.state = State::WaitingForEcu;
            self.failed_attempts = 0;
            self.next_attempt = Some(now.saturating_add(self.config.initial_retry));
        } else {
            self.state = State::Lost;
            self.next_attempt = None;
        }
    }

    fn halt(&mut self, reason: Suppression) -> Action {
        let fenced = self.outstanding.take().map(|o| o.generation);
        self.suppression = Some(reason);
        self.state = State::Disconnected;
        self.next_attempt = None;
        self.blocked_by = None;
        self.health_supported = false;
        self.last_activity = None;
        fenced.map_or(Action::None, Action::Fence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn s(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    const fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    const READY: Eligibility = Eligibility {
        measurement_running: true,
        tx_authorized: true,
        endpoint_owned: true,
        route_healthy: true,
        listen_only: false,
    };

    fn auto() -> ConnectionSupervisor {
        ConnectionSupervisor::new(PolicyConfig {
            auto_connect: true,
            ..PolicyConfig::default()
        })
        .unwrap()
    }

    fn connect_action(action: Action) -> Generation {
        match action {
            Action::Connect(generation) => generation,
            other => panic!("expected connect, got {other:?}"),
        }
    }

    #[test]
    fn defaults_follow_design_values_and_validate() {
        let config = PolicyConfig::default();
        assert!(!config.auto_connect);
        assert!(config.auto_reconnect);
        assert_eq!(config.initial_retry, s(1));
        assert_eq!(config.max_retry, s(10));
        assert_eq!(config.command_timeout, s(1));
        assert_eq!(config.validate(), Ok(()));
        let inverted = PolicyConfig {
            initial_retry: s(11),
            ..config
        };
        assert_eq!(inverted.validate(), Err(ConfigError::RetryBoundsInverted));
        let zero = PolicyConfig {
            command_timeout: Duration::ZERO,
            ..config
        };
        assert!(ConnectionSupervisor::new(zero).is_err());
    }

    #[test]
    fn manual_default_never_emits_requests() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig::default()).unwrap();
        sup.measurement_started(s(0)).unwrap();
        sup.passive_activity(s(0)).unwrap();
        for t in 0..60 {
            assert_eq!(sup.poll(s(t), &READY).unwrap(), Action::None);
        }
        let status = sup.status();
        assert_eq!(status.state, State::Disconnected);
        assert!(status.passive_hint, "hint is recorded");
        assert_eq!(status.generation, None, "passive hint is not a session");
    }

    #[test]
    fn ineligible_requests_are_denied_without_state_change() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig::default()).unwrap();
        let cases = [
            (
                Eligibility {
                    measurement_running: false,
                    ..READY
                },
                Ineligible::MeasurementNotRunning,
            ),
            (
                Eligibility {
                    listen_only: true,
                    ..READY
                },
                Ineligible::ListenOnly,
            ),
            (
                Eligibility {
                    tx_authorized: false,
                    ..READY
                },
                Ineligible::NotAuthorized,
            ),
            (
                Eligibility {
                    endpoint_owned: false,
                    ..READY
                },
                Ineligible::EndpointNotOwned,
            ),
            (
                Eligibility {
                    route_healthy: false,
                    ..READY
                },
                Ineligible::RouteUnavailable,
            ),
        ];
        for (gates, expected) in cases {
            assert_eq!(
                sup.request_connect(s(0), &gates),
                Err(Error::Ineligible(expected))
            );
        }
        assert_eq!(sup.status().generation, None);
        assert_eq!(sup.state(), State::Disconnected);
    }

    #[test]
    fn explicit_connect_opens_generation_and_rejects_stale_results() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig::default()).unwrap();
        let g1 = connect_action(sup.request_connect(s(0), &READY).unwrap());
        assert_eq!(sup.state(), State::Connecting);
        assert_eq!(sup.request_connect(s(0), &READY), Err(Error::Busy));
        // Manual timeout falls back to Disconnected without retry.
        assert_eq!(sup.poll(s(1), &READY).unwrap(), Action::Fence(g1));
        assert_eq!(sup.state(), State::Disconnected);
        assert!(sup.status().last_timeout);
        assert_eq!(sup.poll(s(30), &READY).unwrap(), Action::None);
        // A late response of the fenced generation cannot revive the session.
        assert_eq!(
            sup.connect_succeeded(g1, s(30), true),
            Err(Error::StaleGeneration)
        );
        let g2 = connect_action(sup.request_connect(s(31), &READY).unwrap());
        assert!(g2 > g1);
        assert_eq!(
            sup.connect_succeeded(g1, s(31), true),
            Err(Error::StaleGeneration)
        );
        sup.connect_succeeded(g2, s(31), true).unwrap();
        assert_eq!(sup.state(), State::Connected);
        assert_eq!(sup.request_connect(s(31), &READY).unwrap(), Action::None);
    }

    #[test]
    fn auto_connect_waits_for_eligibility_without_consuming_attempts() {
        let mut sup = auto();
        assert_eq!(
            sup.poll(s(0), &READY).unwrap(),
            Action::None,
            "no measurement"
        );
        sup.measurement_started(s(0)).unwrap();
        let unauthorized = Eligibility {
            tx_authorized: false,
            ..READY
        };
        for t in 0..5 {
            assert_eq!(sup.poll(s(t), &unauthorized).unwrap(), Action::None);
        }
        let status = sup.status();
        assert_eq!(status.state, State::WaitingForEcu);
        assert_eq!(status.blocked_by, Some(Ineligible::NotAuthorized));
        assert_eq!(status.failed_attempts, 0);
        assert_eq!(status.generation, None);
        let g = connect_action(sup.poll(s(5), &READY).unwrap());
        sup.connect_succeeded(g, ms(5_100), false).unwrap();
        assert_eq!(sup.status().blocked_by, None);
    }

    #[test]
    fn retries_back_off_exponentially_and_are_capped() {
        let mut sup = auto();
        assert_eq!(
            (1..=6).map(|n| sup.retry_delay(n)).collect::<Vec<_>>(),
            [s(1), s(2), s(4), s(8), s(10), s(10)]
        );
        assert_eq!(sup.retry_delay(u32::MAX), s(10));
        sup.measurement_started(s(0)).unwrap();
        let mut now = s(0);
        let mut generations = Vec::new();
        for expected_delay in [s(1), s(2), s(4), s(8), s(10), s(10)] {
            let g = connect_action(sup.poll(now, &READY).unwrap());
            generations.push(g);
            // Only one outstanding command: no second attempt before timeout.
            assert_eq!(sup.poll(now + ms(500), &READY).unwrap(), Action::None);
            let timeout = now + s(1);
            assert_eq!(sup.poll(timeout, &READY).unwrap(), Action::Fence(g));
            assert_eq!(sup.status().next_attempt, Some(timeout + expected_delay));
            assert_eq!(
                sup.poll(timeout + expected_delay - ms(1), &READY).unwrap(),
                Action::None
            );
            now = timeout + expected_delay;
        }
        assert!(generations.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(sup.status().failed_attempts, 6);
    }

    #[test]
    fn explicit_disconnect_suppresses_retries_until_deliberate_connect() {
        let mut sup = auto();
        sup.measurement_started(s(0)).unwrap();
        let g = connect_action(sup.poll(s(0), &READY).unwrap());
        assert_eq!(sup.request_disconnect(ms(100)).unwrap(), Action::Fence(g));
        let status = sup.status();
        assert_eq!(status.state, State::Disconnected);
        assert_eq!(status.suppression, Some(Suppression::ExplicitDisconnect));
        for t in 1..30 {
            assert_eq!(sup.poll(s(t), &READY).unwrap(), Action::None);
        }
        // A new measurement start keeps the explicit disconnect.
        sup.measurement_stopped(s(30)).unwrap();
        sup.measurement_started(s(31)).unwrap();
        assert_eq!(
            sup.status().suppression,
            Some(Suppression::ExplicitDisconnect)
        );
        assert_eq!(sup.poll(s(40), &READY).unwrap(), Action::None);
        // Deliberate reconnect clears suppression and opens a fresh generation.
        let g2 = connect_action(sup.request_connect(s(41), &READY).unwrap());
        assert!(g2 > g);
        assert_eq!(sup.status().suppression, None);
    }

    #[test]
    fn stop_all_latches_suppression_until_new_measurement() {
        let mut sup = auto();
        sup.measurement_started(s(0)).unwrap();
        let g = connect_action(sup.poll(s(0), &READY).unwrap());
        sup.connect_succeeded(g, ms(10), true).unwrap();
        assert_eq!(sup.stop_all(s(1)).unwrap(), Action::None);
        assert_eq!(sup.status().suppression, Some(Suppression::StopAll));
        assert_eq!(sup.state(), State::Disconnected);
        for t in 1..20 {
            assert_eq!(sup.poll(s(t), &READY).unwrap(), Action::None);
        }
        assert_eq!(sup.traffic(g, s(20)), Err(Error::StaleGeneration));
        sup.measurement_started(s(21)).unwrap();
        assert_eq!(sup.status().suppression, None);
        let g2 = connect_action(sup.poll(s(21), &READY).unwrap());
        assert!(g2 > g, "recovery never reuses the stopped generation");
    }

    #[test]
    fn stop_all_fences_outstanding_health_check() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig::default()).unwrap();
        let g = connect_action(sup.request_connect(s(0), &READY).unwrap());
        sup.connect_succeeded(g, s(0), true).unwrap();
        assert_eq!(sup.poll(s(1), &READY).unwrap(), Action::HealthCheck(g));
        assert_eq!(sup.stop_all(ms(1_200)).unwrap(), Action::Fence(g));
        assert_eq!(sup.health_ok(g, ms(1_300)), Err(Error::StaleGeneration));
        assert_eq!(sup.status().outstanding, None);
    }

    #[test]
    fn measurement_stop_revokes_and_does_not_resume_without_new_start() {
        let mut sup = auto();
        sup.measurement_started(s(0)).unwrap();
        let g = connect_action(sup.poll(s(0), &READY).unwrap());
        assert_eq!(sup.measurement_stopped(ms(200)).unwrap(), Action::Fence(g));
        assert_eq!(
            sup.status().suppression,
            Some(Suppression::MeasurementStopped)
        );
        assert_eq!(sup.poll(s(5), &READY).unwrap(), Action::None);
        assert_eq!(
            sup.connect_succeeded(g, s(5), true),
            Err(Error::StaleGeneration)
        );
    }

    #[test]
    fn health_checks_are_suppressed_by_fresh_traffic_and_bounded() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig::default()).unwrap();
        let g = connect_action(sup.request_connect(s(0), &READY).unwrap());
        sup.connect_succeeded(g, s(0), true).unwrap();
        assert_eq!(sup.poll(ms(900), &READY).unwrap(), Action::None);
        sup.traffic(g, ms(900)).unwrap();
        assert_eq!(sup.poll(ms(1_800), &READY).unwrap(), Action::None);
        assert_eq!(sup.poll(ms(1_900), &READY).unwrap(), Action::HealthCheck(g));
        // Only one outstanding command.
        assert_eq!(sup.poll(ms(1_950), &READY).unwrap(), Action::None);
        assert_eq!(sup.health_ok(g, ms(2_000)), Ok(()));
        assert_eq!(sup.poll(ms(2_500), &READY).unwrap(), Action::None);
        assert_eq!(sup.poll(ms(3_000), &READY).unwrap(), Action::HealthCheck(g));
        assert_eq!(
            sup.connect_succeeded(g, ms(3_000), true),
            Err(Error::UnexpectedResult)
        );
    }

    #[test]
    fn health_unsupported_or_disabled_emits_nothing() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig::default()).unwrap();
        let g = connect_action(sup.request_connect(s(0), &READY).unwrap());
        sup.connect_succeeded(g, s(0), false).unwrap();
        for t in 1..10 {
            assert_eq!(sup.poll(s(t), &READY).unwrap(), Action::None);
        }
        let mut disabled = ConnectionSupervisor::new(PolicyConfig {
            health_check: false,
            ..PolicyConfig::default()
        })
        .unwrap();
        let g = connect_action(disabled.request_connect(s(0), &READY).unwrap());
        disabled.connect_succeeded(g, s(0), true).unwrap();
        assert_eq!(disabled.poll(s(5), &READY).unwrap(), Action::None);
    }

    #[test]
    fn health_timeout_loses_session_and_auto_recovery_uses_new_generation() {
        let mut sup = auto();
        sup.measurement_started(s(0)).unwrap();
        let g1 = connect_action(sup.poll(s(0), &READY).unwrap());
        sup.connect_succeeded(g1, s(0), true).unwrap();
        assert_eq!(sup.poll(s(1), &READY).unwrap(), Action::HealthCheck(g1));
        assert_eq!(sup.poll(s(2), &READY).unwrap(), Action::Fence(g1));
        assert_eq!(sup.state(), State::WaitingForEcu);
        assert_eq!(sup.status().next_attempt, Some(s(3)));
        assert_eq!(sup.traffic(g1, s(2)), Err(Error::StaleGeneration));
        assert_eq!(sup.poll(ms(2_999), &READY).unwrap(), Action::None);
        let g2 = connect_action(sup.poll(s(3), &READY).unwrap());
        assert!(g2 > g1);
    }

    #[test]
    fn loss_without_auto_reconnect_stays_lost() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig {
            auto_connect: true,
            auto_reconnect: false,
            ..PolicyConfig::default()
        })
        .unwrap();
        sup.measurement_started(s(0)).unwrap();
        let g = connect_action(sup.poll(s(0), &READY).unwrap());
        sup.connect_succeeded(g, s(0), true).unwrap();
        assert_eq!(sup.link_lost(ms(500)).unwrap(), Action::None);
        assert_eq!(sup.state(), State::Lost);
        for t in 1..20 {
            assert_eq!(sup.poll(s(t), &READY).unwrap(), Action::None);
        }
        // Manual recovery still possible with a fresh generation.
        assert!(connect_action(sup.request_connect(s(20), &READY).unwrap()) > g);
    }

    #[test]
    fn manual_session_loss_is_not_retried() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig::default()).unwrap();
        let g = connect_action(sup.request_connect(s(0), &READY).unwrap());
        sup.connect_succeeded(g, s(0), true).unwrap();
        assert_eq!(sup.poll(s(1), &READY).unwrap(), Action::HealthCheck(g));
        sup.health_failed(g, ms(1_100)).unwrap();
        assert_eq!(sup.state(), State::Lost);
        assert_eq!(sup.poll(s(30), &READY).unwrap(), Action::None);
    }

    #[test]
    fn connected_session_emits_no_health_check_when_gates_close() {
        let mut sup = ConnectionSupervisor::new(PolicyConfig::default()).unwrap();
        let g = connect_action(sup.request_connect(s(0), &READY).unwrap());
        sup.connect_succeeded(g, s(0), true).unwrap();
        let listen_only = Eligibility {
            listen_only: true,
            ..READY
        };
        assert_eq!(sup.poll(s(5), &listen_only).unwrap(), Action::None);
        assert_eq!(sup.status().blocked_by, Some(Ineligible::ListenOnly));
    }

    #[test]
    fn negative_connect_response_backs_off() {
        let mut sup = auto();
        sup.measurement_started(s(0)).unwrap();
        let g = connect_action(sup.poll(s(0), &READY).unwrap());
        sup.connect_failed(g, ms(50)).unwrap();
        assert_eq!(sup.state(), State::WaitingForEcu);
        assert_eq!(sup.status().next_attempt, Some(ms(1_050)));
        assert!(!sup.status().last_timeout);
        assert_eq!(sup.connect_failed(g, ms(60)), Err(Error::StaleGeneration));
    }

    #[test]
    fn next_wake_reports_deadlines_attempts_and_health_due() {
        let mut sup = auto();
        assert_eq!(sup.next_wake(), None, "manual idle: no wake-up");
        sup.measurement_started(s(2)).unwrap();
        assert_eq!(sup.next_wake(), Some(s(2)));
        let g = connect_action(sup.poll(s(2), &READY).unwrap());
        assert_eq!(sup.next_wake(), Some(s(3)), "command deadline");
        sup.connect_succeeded(g, ms(2_100), true).unwrap();
        assert_eq!(sup.next_wake(), Some(ms(3_100)), "health due");
        sup.stop_all(s(3)).unwrap();
        assert_eq!(sup.next_wake(), None);
    }

    #[test]
    fn clock_must_be_monotonic() {
        let mut sup = auto();
        sup.measurement_started(s(5)).unwrap();
        assert_eq!(sup.poll(s(4), &READY), Err(Error::ClockMovedBackwards));
        assert_eq!(sup.status().generation, None);
    }
}
