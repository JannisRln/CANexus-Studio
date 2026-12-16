//! Binds one [`ConnectionSupervisor`] to its owner in the shared [`CanHost`].
//!
//! The bridge executes supervisor actions only through the host's normal
//! submit path (scheduler admission and live TX authorization still apply),
//! translates host notices and failures back into supervisor results and
//! fences the host owner on stop, disconnect and loss. It owns no worker,
//! timer, adapter or permission; the caller drives it with the monotonic
//! host clock and current gates.
//!
//! A new connection generation after a fenced or lost session replaces the
//! invalidated host owner through [`CanHost::renew`], which refuses renewal
//! until the route has been quiet for a full response budget. Pending
//! commands, writes, DAQ layouts and protected consent are never carried
//! over or replayed.

use std::time::Duration;

use crate::transmit::{JobId, TxAuthorization, TxScheduler};

use super::{
    calibration::TxContext,
    can_host::{CanHost, Failure, Notice, Outcome},
    can_lifecycle::Operation,
    connection_policy::{
        Action, Command, ConnectionSupervisor, Eligibility, Error as PolicyError, Generation,
        Status,
    },
    CommandKind, State as SessionState,
};

/// Outcome of one bridge step, for status and diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Step {
    /// Nothing to do now.
    Idle,
    /// A CONNECT or GET_STATUS was admitted to the scheduler.
    Submitted {
        generation: Generation,
        command: Command,
        job: JobId,
    },
    /// Outstanding work of `generation` was fenced in the host.
    Fenced(Generation),
    /// A due health check was skipped because another command of the same
    /// owner is in flight; that command's own deadline detects a loss.
    Deferred(Generation),
    /// One best-effort DISCONNECT was admitted after an explicit disconnect.
    DisconnectSubmitted { job: JobId },
    /// Explicit disconnect fenced the owner without a DISCONNECT command;
    /// the remote session state is uncertain.
    LocalOnly,
    /// The host refused the action; the supervisor recorded the failure.
    Refused {
        generation: Generation,
        failure: Failure,
    },
}

/// Bridge error: either a supervisor input error or a host failure that is
/// not attributable to an outstanding supervised command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Policy(PolicyError),
    Host(Failure),
}

impl From<PolicyError> for Error {
    fn from(value: PolicyError) -> Self {
        Self::Policy(value)
    }
}

/// Supervised XCP session of one logical endpoint.
#[derive(Clone, Debug)]
pub struct SupervisedEndpoint {
    endpoint: u64,
    supervisor: ConnectionSupervisor,
}

impl SupervisedEndpoint {
    pub fn new(endpoint: u64, supervisor: ConnectionSupervisor) -> Self {
        Self {
            endpoint,
            supervisor,
        }
    }

    pub fn endpoint(&self) -> u64 {
        self.endpoint
    }

    pub fn status(&self) -> Status {
        self.supervisor.status()
    }

    /// Earliest host time this session needs another drive, if any.
    pub fn next_wake(&self) -> Option<Duration> {
        self.supervisor.next_wake()
    }

    /// Advance deadlines and execute at most one supervisor action.
    ///
    /// `renew` is called only when a new generation must replace an
    /// invalidated host owner; it typically calls [`CanHost::renew_guarded`]
    /// with the project's current artifact. Its refusal (for example an
    /// unquiet route or a revoked artifact) counts as a failed attempt.
    #[allow(clippy::too_many_arguments, reason = "Explicit host boundary inputs")]
    pub fn drive<'a>(
        &mut self,
        host: &mut CanHost<'a>,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        context: TxContext,
        gates: &Eligibility,
        now: Duration,
        renew: impl FnOnce(&mut CanHost<'a>) -> Result<(), Failure>,
    ) -> Result<Step, Error> {
        let action = self.supervisor.poll(now, gates)?;
        self.execute(action, host, scheduler, auth, context, now, renew)
    }

    /// Explicit user Connect; denied gates leave everything unchanged.
    #[allow(clippy::too_many_arguments, reason = "Explicit host boundary inputs")]
    pub fn connect<'a>(
        &mut self,
        host: &mut CanHost<'a>,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        context: TxContext,
        gates: &Eligibility,
        now: Duration,
        renew: impl FnOnce(&mut CanHost<'a>) -> Result<(), Failure>,
    ) -> Result<Step, Error> {
        let action = self.supervisor.request_connect(now, gates)?;
        self.execute(action, host, scheduler, auth, context, now, renew)
    }

    /// Explicit user Disconnect. Suppresses retries in every case. When the
    /// host session is connected and idle and all current gates hold, one
    /// best-effort XCP DISCONNECT is admitted through the ordinary submit
    /// path; otherwise the owner is fenced locally and the remote session
    /// state is uncertain ([`Step::LocalOnly`]). A DISCONNECT is never
    /// retried and never revives a session.
    #[allow(clippy::too_many_arguments, reason = "Explicit host boundary inputs")]
    pub fn disconnect(
        &mut self,
        host: &mut CanHost<'_>,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        context: TxContext,
        gates: &Eligibility,
        now: Duration,
    ) -> Result<Step, Error> {
        let was_idle_connected = self.supervisor.status().outstanding.is_none()
            && self.supervisor.state() == super::connection_policy::State::Connected;
        let action = self.supervisor.request_disconnect(now)?;
        let host_idle_connected = host.view(self.endpoint).is_some_and(|view| {
            matches!(view.state, SessionState::Connected(_))
                && view.phase == super::can_lifecycle::Phase::Idle
        });
        if was_idle_connected
            && host_idle_connected
            && action == Action::None
            && gates.blocker().is_none()
            && context.endpoint == self.endpoint
        {
            if let Ok(job) = host.submit(Operation::Disconnect, context, scheduler, auth, now) {
                return Ok(Step::DisconnectSubmitted { job });
            }
        }
        self.fence(action, host, scheduler)?;
        Ok(Step::LocalOnly)
    }

    /// Measurement start; with opt-in auto-connect the next drive may connect.
    pub fn measurement_started(&mut self, now: Duration) -> Result<(), Error> {
        Ok(self.supervisor.measurement_started(now)?)
    }

    /// Measurement Stop: revoke and fence, even without outstanding work.
    pub fn measurement_stopped(
        &mut self,
        host: &mut CanHost<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Step, Error> {
        let action = self.supervisor.measurement_stopped(now)?;
        self.fence(action, host, scheduler)
    }

    /// Global Stop all: fence and latch automatic suppression.
    pub fn stop_all(
        &mut self,
        host: &mut CanHost<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Step, Error> {
        let action = self.supervisor.stop_all(now)?;
        self.fence(action, host, scheduler)
    }

    /// Passive matching traffic without a session (presentation hint only).
    pub fn passive_activity(&mut self, now: Duration) -> Result<(), Error> {
        Ok(self.supervisor.passive_activity(now)?)
    }

    /// Feed a host notice. Notices of other endpoints return `false`.
    pub fn on_notice(&mut self, notice: &Notice, now: Duration) -> Result<bool, Error> {
        if notice.endpoint != self.endpoint {
            return Ok(false);
        }
        let status = self.supervisor.status();
        let outstanding = status.outstanding;
        match (notice.outcome, outstanding) {
            (Outcome::Connected(_), Some(o)) if o.command == Command::Connect => {
                // GET_STATUS is a mandatory XCP command.
                self.supervisor.connect_succeeded(o.generation, now, true)?;
            }
            (
                Outcome::Rejected {
                    command: CommandKind::Connect,
                    ..
                },
                Some(o),
            ) if o.command == Command::Connect => {
                self.supervisor.connect_failed(o.generation, now)?;
            }
            (Outcome::Status(_), Some(o)) if o.command == Command::HealthCheck => {
                self.supervisor.health_ok(o.generation, now)?;
            }
            (
                Outcome::Rejected {
                    command: CommandKind::GetStatus,
                    ..
                },
                Some(o),
            ) if o.command == Command::HealthCheck => {
                self.supervisor.health_failed(o.generation, now)?;
            }
            (Outcome::Disconnected, _) => {
                self.supervisor.link_lost(now)?;
            }
            _ => {
                if let (Some(generation), None) = (status.generation, outstanding) {
                    if status.state == super::connection_policy::State::Connected {
                        self.supervisor.traffic(generation, now)?;
                    }
                }
            }
        }
        Ok(true)
    }

    /// Feed a host failure (from tick, receive, confirm, dispatch or submit).
    /// A failure of this endpoint fails the outstanding command or, if none,
    /// marks the connected session lost. Other endpoints return `false`.
    pub fn on_failure(&mut self, failure: &Failure, now: Duration) -> Result<bool, Error> {
        if failure.endpoint != Some(self.endpoint) {
            return Ok(false);
        }
        self.record_failure(now)?;
        Ok(true)
    }

    fn record_failure(&mut self, now: Duration) -> Result<(), Error> {
        match self.supervisor.status().outstanding {
            Some(o) if o.command == Command::Connect => {
                self.supervisor.connect_failed(o.generation, now)?;
            }
            Some(o) => self.supervisor.health_failed(o.generation, now)?,
            None => {
                self.supervisor.link_lost(now)?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments, reason = "Explicit host boundary inputs")]
    fn execute<'a>(
        &mut self,
        action: Action,
        host: &mut CanHost<'a>,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        context: TxContext,
        now: Duration,
        renew: impl FnOnce(&mut CanHost<'a>) -> Result<(), Failure>,
    ) -> Result<Step, Error> {
        match action {
            Action::None => Ok(Step::Idle),
            Action::Fence(generation) => {
                host.invalidate_endpoint(self.endpoint, scheduler)
                    .map_err(Error::Host)?;
                Ok(Step::Fenced(generation))
            }
            Action::Connect(generation) => {
                let view = host.view(self.endpoint).ok_or(Error::Host(Failure {
                    endpoint: Some(self.endpoint),
                    error: super::can_host::Error::UnknownEndpoint,
                }))?;
                if view.state != SessionState::Disconnected {
                    // Any previous owner (connected, stale or invalid) must be
                    // fenced; a fresh generation never reuses it.
                    host.invalidate_endpoint(self.endpoint, scheduler)
                        .map_err(Error::Host)?;
                    if let Err(failure) = renew(host) {
                        self.supervisor.connect_failed(generation, now)?;
                        return Ok(Step::Refused {
                            generation,
                            failure,
                        });
                    }
                }
                self.submit(
                    Operation::Connect,
                    Command::Connect,
                    generation,
                    host,
                    scheduler,
                    auth,
                    context,
                    now,
                )
            }
            Action::HealthCheck(generation)
                if host
                    .view(self.endpoint)
                    .is_some_and(|view| view.phase != super::can_lifecycle::Phase::Idle) =>
            {
                // Another authorized command of this owner is in flight. Its
                // own deadline detects a loss; it counts as activity here
                // instead of a failed health check.
                self.supervisor.health_ok(generation, now)?;
                Ok(Step::Deferred(generation))
            }
            Action::HealthCheck(generation) => self.submit(
                Operation::Status,
                Command::HealthCheck,
                generation,
                host,
                scheduler,
                auth,
                context,
                now,
            ),
        }
    }

    #[allow(clippy::too_many_arguments, reason = "Explicit host boundary inputs")]
    fn submit(
        &mut self,
        operation: Operation<'_>,
        command: Command,
        generation: Generation,
        host: &mut CanHost<'_>,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        context: TxContext,
        now: Duration,
    ) -> Result<Step, Error> {
        if context.endpoint != self.endpoint {
            let failure = Failure {
                endpoint: Some(self.endpoint),
                error: super::can_host::Error::MissingContext,
            };
            self.record_failure(now)?;
            return Ok(Step::Refused {
                generation,
                failure,
            });
        }
        match host.submit(operation, context, scheduler, auth, now) {
            Ok(job) => Ok(Step::Submitted {
                generation,
                command,
                job,
            }),
            Err(failure)
                if command == Command::HealthCheck
                    && failure.error
                        == super::can_host::Error::Lifecycle(super::can_lifecycle::Error::Busy) =>
            {
                self.supervisor.health_ok(generation, now)?;
                Ok(Step::Deferred(generation))
            }
            Err(failure) => {
                self.record_failure(now)?;
                Ok(Step::Refused {
                    generation,
                    failure,
                })
            }
        }
    }

    fn fence(
        &mut self,
        action: Action,
        host: &mut CanHost<'_>,
        scheduler: &mut TxScheduler,
    ) -> Result<Step, Error> {
        host.invalidate_endpoint(self.endpoint, scheduler)
            .map_err(Error::Host)?;
        Ok(match action {
            Action::Fence(generation) => Step::Fenced(generation),
            _ => Step::Idle,
        })
    }
}
