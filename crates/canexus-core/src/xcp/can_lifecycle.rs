//! Owned calibration session with an explicit CAN scheduler lifecycle.
//!
//! The host supplies one exclusive route and scheduler for the owner's
//! lifetime, serializes dispatch/report/RX, and drives monotonic deadlines.
//! No worker, physical bus, retry, or implicit permission is introduced.

use std::time::Duration;

use crate::{
    can::CanFrame,
    event::Observed,
    time::TimestampOrigin,
    transmit::{
        JobId, RequestId, TxAuthorization, TxError, TxFailure, TxJobSpec, TxRequest, TxScheduler,
    },
};

use super::{
    calibration::{self, CalibrationSession, Event, TxContext},
    can_transport::{self, CanEndpoint},
    identity::Compatibility,
    metadata::{Definitions, SymbolRef},
    scalar::RawValue,
    CommandKind, State,
};

/// Queue admission and dispatch-to-terminal-response budgets. The latter
/// includes the adapter confirmation; unsolicited packets never extend it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Timeouts {
    pub queue: Duration,
    pub response: Duration,
}

/// A single explicitly requested calibration action.
#[derive(Clone, Copy, Debug)]
pub enum Operation<'a> {
    Connect,
    Identify,
    ContinueIdentity,
    Status,
    Daq(super::daq::Control),
    BeginDynamicDaq {
        spec: super::daq::ListSpec,
        signals: &'a [super::dynamic_daq::Signal<'a>],
        exclusive: bool,
    },
    ContinueDynamicDaq,
    Read(&'a SymbolRef),
    PrepareRawWrite {
        symbol: &'a SymbolRef,
        value: RawValue,
    },
    PreparePhysicalWrite {
        symbol: &'a SymbolRef,
        value: f64,
    },
    CommitWrite,
    Disconnect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Idle,
    Queued,
    AwaitingConfirmation,
    AwaitingResponse,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidTimeouts,
    DeadlineOverflow,
    ClockMovedBackwards,
    Busy,
    RecoveryRequired,
    ContextChanged,
    SchedulerLost,
    UnexpectedDispatch,
    ResponseBeforeConfirmation,
    Timeout(Phase),
    Adapter(TxFailure),
    Calibration(calibration::Error),
    Framing(can_transport::Error),
    Scheduler(TxError),
}

impl From<calibration::Error> for Error {
    fn from(value: calibration::Error) -> Self {
        Self::Calibration(value)
    }
}

#[derive(Clone, Copy, Debug)]
enum Stage {
    Queued,
    Dispatched(RequestId),
    Confirmed,
}

#[derive(Clone, Copy, Debug)]
struct Flight {
    job: JobId,
    frame: CanFrame,
    context: TxContext,
    deadline: Duration,
    stage: Stage,
}

impl Flight {
    const fn phase(self) -> Phase {
        match self.stage {
            Stage::Queued => Phase::Queued,
            Stage::Dispatched(_) => Phase::AwaitingConfirmation,
            Stage::Confirmed => Phase::AwaitingResponse,
        }
    }
}

/// Exclusive protocol owner. The host must route original scheduler
/// requests and adapter reports to this owner before processing RX from
/// that dispatch. If the adapter reports asynchronously, buffer its RX at
/// the host boundary until the report arrives (bounded, with loss detection).
/// A terminal response arriving before confirmation is rejected, not guessed.
/// The owner must be explicitly invalidated before dropping/replacing it.
/// Cancellation cannot retract a frame already delivered to hardware.
#[derive(Debug)]
pub struct CanCalibration<'a> {
    endpoint: CanEndpoint,
    calibration: CalibrationSession<'a>,
    timeouts: Timeouts,
    now: Duration,
    flight: Option<Flight>,
    bound_context: Option<TxContext>,
    stop_generation: Option<u64>,
    logical_endpoint: u64,
}

impl<'a> CanCalibration<'a> {
    /// Transport capacity and padding are derived from the validated endpoint,
    /// replacing the caller's calibration transport-limit fields.
    pub fn new(
        endpoint: CanEndpoint,
        artifact: &'a [u8],
        definitions: Definitions,
        mut config: calibration::Config<'a>,
        timeouts: Timeouts,
    ) -> Result<Self, Error> {
        if timeouts.queue.is_zero() || timeouts.response.is_zero() {
            return Err(Error::InvalidTimeouts);
        }
        let limits = endpoint.limits();
        config.max_cto = limits.max_cto;
        config.max_dto = limits.max_dto;
        config.padding = limits.padding;
        let logical_endpoint = config.endpoint;
        Ok(Self {
            endpoint,
            calibration: CalibrationSession::new(artifact, definitions, config)?,
            timeouts,
            now: Duration::ZERO,
            flight: None,
            bound_context: None,
            stop_generation: None,
            logical_endpoint,
        })
    }

    #[must_use]
    pub const fn state(&self) -> State {
        self.calibration.state()
    }

    #[must_use]
    pub const fn compatibility(&self) -> Compatibility {
        self.calibration.compatibility()
    }

    #[must_use]
    pub fn pending_command(&self) -> Option<CommandKind> {
        self.calibration.pending_command()
    }

    #[must_use]
    pub fn phase(&self) -> Phase {
        self.flight.map_or(Phase::Idle, Flight::phase)
    }

    #[must_use]
    pub fn deadline(&self) -> Option<Duration> {
        self.flight.map(|flight| flight.deadline)
    }

    pub(super) fn dynamic_layout(&self) -> Option<super::dynamic_daq::Layout> {
        if self.phase() != Phase::Idle {
            return None;
        }
        self.calibration.dynamic_layout(self.endpoint)
    }

    /// The currently admitted job, including its response-wait phase.
    #[must_use]
    pub(super) fn job(&self) -> Option<JobId> {
        self.flight.map(|flight| flight.job)
    }

    /// The dispatched request awaiting its adapter report.
    #[must_use]
    pub(super) fn awaiting_report(&self) -> Option<RequestId> {
        match self.flight.map(|flight| flight.stage) {
            Some(Stage::Dispatched(request)) => Some(request),
            _ => None,
        }
    }

    /// Withdraw this owner's work only. Permanently invalidate correlation,
    /// including any prepared write. Invoke on capture loss, adapter
    /// disconnect, project close, global stop, or ownership change.
    pub fn invalidate(&mut self, scheduler: &mut TxScheduler) {
        if let Some(flight) = self.flight.take() {
            scheduler.withdraw_job(flight.job);
        }
        self.calibration.invalidate();
    }

    fn fail<T>(&mut self, scheduler: &mut TxScheduler, error: Error) -> Result<T, Error> {
        self.invalidate(scheduler);
        Err(error)
    }

    /// Drive deadlines and scheduler cancellation even in the absence of RX.
    /// A deadline is inclusive. Time must be the same monotonic host clock
    /// across all calls (not an ECU/hardware timestamp).
    pub fn tick(&mut self, scheduler: &mut TxScheduler, now: Duration) -> Result<(), Error> {
        if now < self.now {
            return self.fail(scheduler, Error::ClockMovedBackwards);
        }
        self.now = now;
        if scheduler.is_disposed()
            || self
                .stop_generation
                .is_some_and(|generation| generation != scheduler.stop_generation())
        {
            return self.fail(scheduler, Error::SchedulerLost);
        }
        if let Some(flight) = self.flight {
            if now > flight.deadline {
                return self.fail(scheduler, Error::Timeout(flight.phase()));
            }
            if !matches!(flight.stage, Stage::Confirmed) && !scheduler.has_job_work(flight.job) {
                return self.fail(scheduler, Error::SchedulerLost);
            }
        }
        Ok(())
    }

    /// Revoke stale live authorization between host callbacks. The host must
    /// increment its revision on any arm/binding/ownership replacement and
    /// notify owners on adapter or route changes. Central scheduler stop
    /// and disposal are also checked by tick, including after confirmation.
    pub fn update_context(
        &mut self,
        context: TxContext,
        scheduler: &mut TxScheduler,
    ) -> Result<(), Error> {
        if !context.armed
            || context.endpoint != self.logical_endpoint
            || self.bound_context.is_some_and(|bound| bound != context)
        {
            return self.fail(scheduler, Error::ContextChanged);
        }
        Ok(())
    }

    /// Admit exactly one operation. A failure after generating a CTO
    /// invalidates the session; no abandoned pending command is reusable.
    pub fn submit(
        &mut self,
        operation: Operation<'_>,
        context: TxContext,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<JobId, Error> {
        self.tick(scheduler, now)?;
        if self.state() == State::RecoveryRequired {
            return Err(Error::RecoveryRequired);
        }
        if self.bound_context.is_some_and(|bound| bound != context) {
            return self.fail(scheduler, Error::ContextChanged);
        }
        if self.flight.is_some() {
            return Err(Error::Busy);
        }
        let deadline = now
            .checked_add(self.timeouts.queue)
            .ok_or(Error::DeadlineOverflow)?;
        let command = match operation {
            Operation::Connect => self.calibration.connect(context),
            Operation::Identify => self.calibration.identify(context),
            Operation::ContinueIdentity => self.calibration.continue_identity(context),
            Operation::Status => self.calibration.get_status(context),
            Operation::Daq(control) => self.calibration.daq_control(control, context),
            Operation::BeginDynamicDaq {
                spec,
                signals,
                exclusive,
            } => self
                .calibration
                .begin_dynamic_daq(spec, signals, exclusive, context),
            Operation::ContinueDynamicDaq => self.calibration.continue_dynamic_daq(context),
            Operation::Read(symbol) => self.calibration.read(symbol, context),
            Operation::PrepareRawWrite { symbol, value } => {
                self.calibration.prepare_raw_write(symbol, value, context)
            }
            Operation::PreparePhysicalWrite { symbol, value } => self
                .calibration
                .prepare_physical_write(symbol, value, context),
            Operation::CommitWrite => self.calibration.commit_write(context),
            Operation::Disconnect => self.calibration.disconnect(context),
        }?;
        let frame = match self.endpoint.encode(&command, self.state()) {
            Ok(frame) => frame,
            Err(error) => return self.fail(scheduler, Error::Framing(error)),
        };
        let job = match scheduler.start(
            TxJobSpec::OneShot {
                channel: self.endpoint.config().channel,
                frame,
            },
            auth,
            now,
        ) {
            Ok(job) => job,
            Err(error) => return self.fail(scheduler, Error::Scheduler(error)),
        };
        self.bound_context = Some(context);
        self.stop_generation = Some(scheduler.stop_generation());
        self.flight = Some(Flight {
            job,
            frame,
            context,
            deadline,
            stage: Stage::Queued,
        });
        Ok(job)
    }

    /// Match and authorize the original scheduler request immediately before
    /// sending it. False means it belongs to another owner. True is one
    /// dispatch permit, not a bus confirmation. A second permit is refused.
    pub fn authorize_dispatch(
        &mut self,
        request: &TxRequest,
        context: TxContext,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<bool, Error> {
        let Some(flight) = self.flight else {
            return Ok(false);
        };
        if flight.job != request.job {
            return Ok(false);
        }
        self.tick(scheduler, now)?;
        if !matches!(flight.stage, Stage::Queued)
            || request.channel != self.endpoint.config().channel
            || request.frame != flight.frame
        {
            return self.fail(scheduler, Error::UnexpectedDispatch);
        }
        if flight.context != context || !context.armed {
            return self.fail(scheduler, Error::ContextChanged);
        }
        if let Err(error) = scheduler.validate_dispatch(request, auth) {
            return self.fail(scheduler, Error::Scheduler(error));
        }
        let Some(deadline) = now.checked_add(self.timeouts.response) else {
            return self.fail(scheduler, Error::DeadlineOverflow);
        };
        self.flight = Some(Flight {
            stage: Stage::Dispatched(request.request),
            deadline,
            ..flight
        });
        Ok(true)
    }

    /// Report adapter success before delivering the corresponding RX.
    /// Keep the original dispatch deadline; confirmation is not an ECU ACK.
    pub fn confirm(
        &mut self,
        request: RequestId,
        scheduler: &mut TxScheduler,
        now: Duration,
        at: Duration,
        origin: TimestampOrigin,
    ) -> Result<bool, Error> {
        let Some(flight) = self.flight else {
            return Ok(false);
        };
        if !matches!(flight.stage, Stage::Dispatched(id) if id == request) {
            return Ok(false);
        }
        self.tick(scheduler, now)?;
        if let Err(error) = scheduler.confirm(request, at, origin) {
            return self.fail(scheduler, Error::Scheduler(error));
        }
        self.flight = Some(Flight {
            stage: Stage::Confirmed,
            ..flight
        });
        Ok(true)
    }

    /// Report failure for the exact dispatched request. Even if the adapter
    /// reports a failure, a write may already have reached the ECU.
    pub fn adapter_failed(
        &mut self,
        request: RequestId,
        failure: TxFailure,
        scheduler: &mut TxScheduler,
    ) -> Result<bool, Error> {
        if !self
            .flight
            .is_some_and(|flight| matches!(flight.stage, Stage::Dispatched(id) if id == request))
        {
            return Ok(false);
        }
        if let Err(error) = scheduler.fail(request, failure) {
            return self.fail(scheduler, Error::Scheduler(error));
        }
        self.fail(scheduler, Error::Adapter(failure))
    }

    /// Route an RX observation and decode it only after dispatch confirmation.
    /// Unsolicited DTO/event/service packets do not complete the command.
    pub fn receive<'p>(
        &mut self,
        observation: &'p Observed<CanFrame>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Option<Event<'p>>, Error> {
        self.tick(scheduler, now)?;
        let packet = match self.endpoint.receive(observation, self.state()) {
            Ok(Some(packet)) => packet,
            Ok(None) => return Ok(None),
            Err(error) => return self.fail(scheduler, Error::Framing(error)),
        };
        let terminal = packet[0] >= 0xfe;
        if terminal
            && !self
                .flight
                .is_some_and(|flight| matches!(flight.stage, Stage::Confirmed))
        {
            return self.fail(scheduler, Error::ResponseBeforeConfirmation);
        }
        let event = match self.calibration.receive(self.logical_endpoint, packet) {
            Ok(event) => event,
            Err(error) => return self.fail(scheduler, Error::Calibration(error)),
        };
        if self.state() == State::RecoveryRequired {
            self.invalidate(scheduler);
        } else if terminal {
            self.flight = None;
        }
        Ok(Some(event))
    }

    pub fn acknowledge_mismatch(&mut self) -> Result<(), Error> {
        if self.flight.is_some() {
            return Err(Error::Busy);
        }
        Ok(self.calibration.acknowledge_mismatch()?)
    }

    pub fn discard_write(&mut self) -> Result<(), Error> {
        if self.flight.is_some() {
            return Err(Error::Busy);
        }
        Ok(self.calibration.discard_write()?)
    }
}
