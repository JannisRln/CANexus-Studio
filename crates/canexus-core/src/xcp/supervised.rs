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
    calibration::{Error as CalError, TxContext},
    can_host::{CanHost, Error as HostError, Failure, Notice, Outcome},
    can_lifecycle::{Error as LifecycleError, Operation},
    connection_policy::{
        Action, Command, ConnectionSupervisor, Eligibility, Error as PolicyError, Generation,
        Status,
    },
    daq::{Control, ListSpec, Reply},
    identity::Compatibility,
    CommandKind, State as SessionState,
};

/// Opt-in steps run after every successful CONNECT of a new generation.
/// Nothing is carried over from a previous generation: each connection
/// starts again from this configuration, never from pending work.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Preparation {
    /// Compare the ECU build identity (GET_ID) through the owner's
    /// configured identity contract before reporting readiness.
    pub verify_identity: bool,
    /// Start this predefined, already configured DAQ list when ready. The
    /// list is started only after fresh GET_DAQ_PROCESSOR_INFO and
    /// GET_DAQ_LIST_MODE replies of the same generation confirm it.
    /// Dynamic allocation (FREE_DAQ) is never started automatically.
    pub start_daq: Option<ListSpec>,
    /// Start DAQ only after a confirmed identity match.
    pub require_match: bool,
}

/// Per-generation readiness, separate from the connection state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Readiness {
    NotConnected,
    Identifying,
    StartingDaq,
    Ready {
        compatibility: Option<Compatibility>,
    },
    Measuring {
        first_pid: u8,
    },
    Blocked(Blocked),
}

/// Why preparation stopped; the connection itself stays up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Blocked {
    /// DAQ requires a confirmed match; the identity is unknown or differs.
    Identity(Compatibility),
    /// The ECU rejected a preparation command.
    Rejected { command: CommandKind, code: u8 },
    /// Processor or list-mode evidence does not support the configured
    /// predefined list (unsupported, running, selected or different mode).
    DaqUnsupported,
    /// The owner refused the command locally, e.g. DAQ is not offered by
    /// the CONNECT resources; nothing was sent.
    Refused(PrepCommand),
}

/// Preparation command admitted by [`SupervisedEndpoint::drive`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrepCommand {
    Identify,
    ContinueIdentity,
    DaqProcessor,
    DaqMode(u16),
    StartDaq(ListSpec),
}

/// Predefined DAQ start sequence within one generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DaqStage {
    Processor,
    Mode,
    Start,
}

/// Bounded re-verification of the list mode when another command (e.g. a
/// health check) consumed the "immediately preceding" evidence.
const MAX_MODE_REFRESH: u8 = 2;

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
    /// A preparation command was admitted for the current generation.
    Preparing {
        generation: Generation,
        command: PrepCommand,
        job: JobId,
    },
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
    preparation: Preparation,
    readiness: Readiness,
    /// Generation the readiness belongs to.
    prepared: Option<Generation>,
    /// Next identity request after a progress notice.
    identity_started: bool,
    awaiting: Option<PrepCommand>,
    daq_stage: DaqStage,
    mode_refreshes: u8,
}

impl SupervisedEndpoint {
    pub fn new(endpoint: u64, supervisor: ConnectionSupervisor) -> Self {
        Self {
            endpoint,
            supervisor,
            preparation: Preparation::default(),
            readiness: Readiness::NotConnected,
            prepared: None,
            identity_started: false,
            awaiting: None,
            daq_stage: DaqStage::Processor,
            mode_refreshes: 0,
        }
    }

    /// Configures opt-in post-connect preparation for future generations.
    #[must_use]
    pub fn with_preparation(mut self, preparation: Preparation) -> Self {
        self.preparation = preparation;
        self
    }

    /// Readiness of the current generation; `NotConnected` after any loss,
    /// stop or disconnect.
    pub fn readiness(&self) -> Readiness {
        let status = self.supervisor.status();
        if status.state != super::connection_policy::State::Connected
            || self.prepared != status.generation
        {
            return Readiness::NotConnected;
        }
        self.readiness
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
        let step = self.execute(action, host, scheduler, auth, context, now, renew)?;
        if step != Step::Idle {
            return Ok(step);
        }
        self.prepare(host, scheduler, auth, context, gates, now)
    }

    /// Admits the next preparation command when the current generation is
    /// connected, the owner is idle and all gates hold.
    fn prepare(
        &mut self,
        host: &mut CanHost<'_>,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        context: TxContext,
        gates: &Eligibility,
        now: Duration,
    ) -> Result<Step, Error> {
        let status = self.supervisor.status();
        let Some(generation) = status.generation else {
            return Ok(Step::Idle);
        };
        if status.state != super::connection_policy::State::Connected
            || status.outstanding.is_some()
            || self.prepared != Some(generation)
            || self.awaiting.is_some()
            || gates.blocker().is_some()
            || context.endpoint != self.endpoint
            || !host
                .view(self.endpoint)
                .is_some_and(|view| view.phase == super::can_lifecycle::Phase::Idle)
        {
            return Ok(Step::Idle);
        }
        let command = match self.readiness {
            Readiness::Identifying if self.identity_started => PrepCommand::ContinueIdentity,
            Readiness::Identifying => PrepCommand::Identify,
            Readiness::StartingDaq => match (self.preparation.start_daq, self.daq_stage) {
                (Some(_), DaqStage::Processor) => PrepCommand::DaqProcessor,
                (Some(spec), DaqStage::Mode) => PrepCommand::DaqMode(spec.list),
                (Some(spec), DaqStage::Start) => PrepCommand::StartDaq(spec),
                (None, _) => return Ok(Step::Idle),
            },
            _ => return Ok(Step::Idle),
        };
        let operation = match command {
            PrepCommand::Identify => Operation::Identify,
            PrepCommand::ContinueIdentity => Operation::ContinueIdentity,
            PrepCommand::DaqProcessor => Operation::Daq(Control::ProcessorInfo),
            PrepCommand::DaqMode(list) => Operation::Daq(Control::ListMode(list)),
            PrepCommand::StartDaq(spec) => Operation::Daq(Control::StartList(spec)),
        };
        match host.submit(operation, context, scheduler, auth, now) {
            Ok(job) => {
                self.awaiting = Some(command);
                Ok(Step::Preparing {
                    generation,
                    command,
                    job,
                })
            }
            Err(failure) => {
                match &failure.error {
                    // A local protocol refusal leaves the owner idle and
                    // connected: block preparation, never count it as loss.
                    HostError::Lifecycle(LifecycleError::Calibration(CalError::Protocol(
                        protocol,
                    ))) => {
                        if matches!(command, PrepCommand::StartDaq(_))
                            && *protocol == super::Error::DaqConfigurationUnverified
                            && self.mode_refreshes < MAX_MODE_REFRESH
                        {
                            self.mode_refreshes += 1;
                            self.daq_stage = DaqStage::Mode;
                        } else {
                            self.readiness = Readiness::Blocked(Blocked::Refused(command));
                        }
                    }
                    _ => self.record_failure(now)?,
                }
                Ok(Step::Refused {
                    generation,
                    failure,
                })
            }
        }
    }

    fn begin_preparation(&mut self) {
        self.prepared = self.supervisor.status().generation;
        self.identity_started = false;
        self.awaiting = None;
        self.daq_stage = DaqStage::Processor;
        self.mode_refreshes = 0;
        self.readiness = if self.preparation.verify_identity {
            Readiness::Identifying
        } else if self.preparation.start_daq.is_some() {
            Readiness::StartingDaq
        } else {
            Readiness::Ready {
                compatibility: None,
            }
        };
    }

    fn identity_done(&mut self, compatibility: Compatibility) {
        self.readiness = match self.preparation.start_daq {
            Some(_) if self.preparation.require_match && compatibility != Compatibility::Match => {
                Readiness::Blocked(Blocked::Identity(compatibility))
            }
            Some(_) => Readiness::StartingDaq,
            None => Readiness::Ready {
                compatibility: Some(compatibility),
            },
        };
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
                self.begin_preparation();
            }
            (Outcome::IdentityProgress { .. }, None)
                if matches!(
                    self.awaiting,
                    Some(PrepCommand::Identify | PrepCommand::ContinueIdentity)
                ) =>
            {
                self.awaiting = None;
                self.identity_started = true;
                self.prep_traffic(now)?;
            }
            (Outcome::IdentityComplete(compatibility), None)
                if matches!(
                    self.awaiting,
                    Some(PrepCommand::Identify | PrepCommand::ContinueIdentity)
                ) =>
            {
                self.awaiting = None;
                self.identity_done(compatibility);
                self.prep_traffic(now)?;
            }
            (Outcome::Daq(Reply::Processor(processor)), None)
                if self.awaiting == Some(PrepCommand::DaqProcessor) =>
            {
                self.awaiting = None;
                match self.preparation.start_daq {
                    Some(spec) if processor.supports(spec) => self.daq_stage = DaqStage::Mode,
                    _ => self.readiness = Readiness::Blocked(Blocked::DaqUnsupported),
                }
                self.prep_traffic(now)?;
            }
            (Outcome::Daq(Reply::Mode(mode)), None)
                if matches!(self.awaiting, Some(PrepCommand::DaqMode(_))) =>
            {
                self.awaiting = None;
                match self.preparation.start_daq {
                    Some(spec) if mode.matches(spec) => self.daq_stage = DaqStage::Start,
                    _ => self.readiness = Readiness::Blocked(Blocked::DaqUnsupported),
                }
                self.prep_traffic(now)?;
            }
            (Outcome::Daq(Reply::Started { first_pid, .. }), None)
                if matches!(self.awaiting, Some(PrepCommand::StartDaq(_))) =>
            {
                self.awaiting = None;
                self.readiness = Readiness::Measuring { first_pid };
                self.prep_traffic(now)?;
            }
            (Outcome::Rejected { command, code }, None) if self.awaiting.is_some() => {
                self.awaiting = None;
                self.readiness = Readiness::Blocked(Blocked::Rejected { command, code });
                self.prep_traffic(now)?;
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

    fn prep_traffic(&mut self, now: Duration) -> Result<(), Error> {
        if let Some(generation) = self.supervisor.status().generation {
            self.supervisor.traffic(generation, now)?;
        }
        Ok(())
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
        self.awaiting = None;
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
