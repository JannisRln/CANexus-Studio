//! Physical SDO upload evidence gate over the existing scheduler host.
//!
//! The transport owner must establish an exclusive, quiet, drained default
//! SDO route before starting. It supplies current permission, original
//! generation-fenced capture events and a real final drain fence. This module
//! owns no adapter, driver, worker thread, or additional TX scheduler.

use super::{ReadOperation, ReadPlan, ReadResult, ReadState, StartError};
use crate::canopen::tools::live_write::WritePlan;
use crate::{
    can::CanFrame,
    canopen::{
        self,
        sdo::{
            client::{Completion, Config, Permission},
            scheduler::{
                host::{self, Host, Routed},
                Dispatch, Error as OwnerError, Live, Receive, Report, Status,
            },
        },
        Heartbeat, Message,
    },
    event::{EventDirection, Observed},
    time::{EventTimestamp, TimestampOrigin, TimestampQuality},
    transmit::{JobId, RequestId, TxFailure, TxRequest, TxScheduler},
};
use std::time::Duration;

/// Conservative bound for the first physical ordinary SDO read path.
pub const MAX_READ_BYTES: usize = 4096;

/// Failure of the physical evidence gate. A protocol completion is not
/// verified physical evidence until the final capture fence is established.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Capacity,
    PhysicalPermission,
    ContextChanged,
    Deadline,
    TimeRegression,
    Start(StartError),
    HostInit(host::Error),
    Host(host::Failure),
    Owner(OwnerError),
    Adapter(TxFailure),
    DuplicateReport,
    UnexpectedEcho,
    UnexpectedResponse,
    DuplicateResponse,
    CompetingMaster,
    StaleObservation,
    InvalidTimestamp,
    ResponseBeforeEcho,
    CaptureLoss,
    Cancelled,
    NotComplete,
    DrainIncomplete,
}

#[derive(Clone, Copy)]
struct Flight {
    request: TxRequest,
    accepted: bool,
    echo: Option<Observed<CanFrame>>,
    response: Option<EventTimestamp>,
    confirmed: bool,
}

/// Presentation state; even a complete SDO upload remains provisional until
/// the transport owner supplies the final drained observation boundary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum State<'a> {
    InProgress(Status),
    AwaitingDrain(Completion),
    Verified(ReadResult<'a>),
    /// A download acknowledgement after the final drain, not a readback.
    Acknowledged {
        plan: WritePlan,
        completion: Completion,
    },
    Failed(Error),
}

/// A validated immutable SDO selection. Downloads cannot be constructed
/// from unchecked raw bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Plan {
    Read(ReadPlan),
    Write(WritePlan),
}

impl From<ReadPlan> for Plan {
    fn from(plan: ReadPlan) -> Self {
        Self::Read(plan)
    }
}

impl Plan {
    #[must_use]
    pub const fn endpoint(&self) -> crate::canopen::sdo::client::Endpoint {
        match self {
            Self::Read(plan) => plan.endpoint(),
            Self::Write(plan) => plan.endpoint(),
        }
    }

    #[must_use]
    pub const fn address(&self) -> crate::canopen::dictionary::Address {
        match self {
            Self::Read(plan) => plan.address(),
            Self::Write(plan) => plan.address(),
        }
    }

    #[must_use]
    pub const fn data_type(&self) -> Option<crate::canopen::dictionary::DataType> {
        match self {
            Self::Read(plan) => plan.data_type(),
            Self::Write(plan) => Some(plan.data_type()),
        }
    }

    #[must_use]
    pub const fn with_generation(self, generation: u64) -> Self {
        match self {
            Self::Read(plan) => Self::Read(plan.with_generation(generation)),
            Self::Write(plan) => Self::Write(plan.with_generation(generation)),
        }
    }

    #[must_use]
    pub const fn is_write(&self) -> bool {
        matches!(self, Self::Write(_))
    }

    fn allows(&self, live: Live<'_>) -> bool {
        if self.is_write() {
            live.device.permission == Permission::ReadWrite
                && live.device.state == Some(Heartbeat::PreOperational)
        } else {
            live.device.permission != Permission::Denied
                && matches!(
                    live.device.state,
                    Some(Heartbeat::Operational | Heartbeat::PreOperational)
                )
        }
    }
}

/// One operation and its exclusive reservation. The owner must retain this
/// object for the connection lifetime or explicitly establish a new route
/// fence. There is deliberately no in-place route reuse or automatic retry.
pub struct PhysicalRead {
    host: Host<'static>,
    plan: Plan,
    operation: Option<ReadOperation>,
    revision: u64,
    stop_generation: u64,
    now: Duration,
    deadline: Duration,
    last_sequence: u64,
    max_requests: usize,
    requests: Vec<RequestId>,
    flight: Option<Flight>,
    last_echo: Option<Observed<CanFrame>>,
    failure: Option<Error>,
    verified: bool,
}

impl PhysicalRead {
    /// Registers one upload without submitting an adapter request.
    ///
    /// The caller must have exclusive ownership of the route, no other SDO
    /// master, and an actual transport drain through `baseline_sequence`.
    /// An idle scheduler alone is not a physical drain fence; jobs of other
    /// senders on other routes may be active.
    pub fn start(
        plan: impl Into<Plan>,
        config: Config,
        live: Live<'_>,
        scheduler: &TxScheduler,
        now: Duration,
        baseline_sequence: u64,
    ) -> Result<Self, Error> {
        let plan = plan.into();
        if config.max_payload == 0 || config.max_payload > MAX_READ_BYTES {
            return Err(Error::Capacity);
        }
        if !live.transmit.allow_physical() || !plan.allows(live) {
            return Err(Error::PhysicalPermission);
        }
        let deadline = now
            .checked_add(config.transfer_timeout)
            .ok_or(Error::Deadline)?;
        // A non-final ordinary upload segment must contain at least one
        // byte. The extra slots cover initiation and a zero-byte final segment.
        let max_requests = config.max_payload + 2;
        let mut requests = Vec::new();
        requests
            .try_reserve_exact(max_requests)
            .map_err(|_| Error::Capacity)?;
        let mut host = Host::new(1, config.max_payload).map_err(Error::HostInit)?;
        let operation = match plan {
            Plan::Read(read) => Some(
                read.start(config, live, &mut host, scheduler, now)
                    .map_err(Error::Start)?,
            ),
            Plan::Write(write) => {
                write
                    .start(config, live, &mut host, scheduler, now)
                    .map_err(Error::Start)?;
                None
            }
        };
        Ok(Self {
            host,
            plan,
            operation,
            revision: live.revision,
            stop_generation: scheduler.stop_generation(),
            now,
            deadline,
            last_sequence: baseline_sequence,
            max_requests,
            requests,
            flight: None,
            last_echo: None,
            failure: None,
            verified: false,
        })
    }

    #[must_use]
    pub const fn plan(&self) -> &Plan {
        &self.plan
    }

    #[must_use]
    pub fn state(&self) -> State<'_> {
        if let Some(error) = &self.failure {
            return State::Failed(error.clone());
        }
        if let Plan::Write(plan) = self.plan {
            return match self.host.status(plan.endpoint()) {
                Some(Status::Complete(_)) => match plan.acknowledged(&self.host) {
                    Some(completion) if self.verified => State::Acknowledged { plan, completion },
                    Some(completion) => State::AwaitingDrain(completion),
                    None => State::Failed(Error::UnexpectedResponse),
                },
                Some(Status::Failed(error)) => State::Failed(Error::Owner(error)),
                Some(status) => State::InProgress(status),
                None => State::Failed(Error::UnexpectedResponse),
            };
        }
        let Some(operation) = &self.operation else {
            return State::Failed(Error::UnexpectedResponse);
        };
        match operation.state(&self.host) {
            ReadState::InProgress(status) => State::InProgress(status),
            ReadState::Complete(result) if self.verified => State::Verified(result),
            ReadState::Complete(result) => State::AwaitingDrain(result.completion),
            ReadState::Failed(error) => State::Failed(Error::Owner(error)),
            ReadState::Missing | ReadState::UnexpectedCompletion => {
                State::Failed(Error::UnexpectedResponse)
            }
        }
    }

    /// The last actual hardware TX echo is retained with its original
    /// provenance. It is not a synthesized scheduler timestamp.
    #[must_use]
    pub const fn final_echo(&self) -> Option<Observed<CanFrame>> {
        if self.verified {
            self.last_echo
        } else {
            None
        }
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        if self.finished() {
            None
        } else {
            Some(
                self.host
                    .next_deadline()
                    .map_or(self.deadline, |due| due.min(self.deadline)),
            )
        }
    }

    fn finished(&self) -> bool {
        self.verified || self.failure.is_some()
    }

    fn fail<T>(&mut self, scheduler: &mut TxScheduler, error: Error) -> Result<T, Error> {
        if self.failure.is_none() && !self.verified {
            let endpoint = self.plan().endpoint();
            let _ = self.host.cancel(endpoint, scheduler);
            self.flight = None;
            self.failure = Some(error.clone());
        }
        Err(self.failure.clone().unwrap_or(error))
    }

    fn guard(
        &mut self,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<(), Error> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if self.verified {
            return Ok(());
        }
        if now < self.now {
            return self.fail(scheduler, Error::TimeRegression);
        }
        self.now = now;
        if now >= self.deadline {
            return self.fail(scheduler, Error::Deadline);
        }
        let endpoint = self.plan().endpoint();
        if live.revision != self.revision
            || scheduler.is_disposed()
            || scheduler.stop_generation() != self.stop_generation
            || live.device.endpoint != endpoint
            || !self.plan.allows(live)
            || !live.transmit.allow_physical()
            || !live.transmit.covers(endpoint.channel)
        {
            return self.fail(scheduler, Error::ContextChanged);
        }
        Ok(())
    }

    /// Drive the existing host's deadlines and scheduler admission. At most
    /// one new ordinary upload frame can be queued per call.
    pub fn drive(
        &mut self,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<(), Error> {
        self.guard(live, scheduler, now)?;
        if self.verified {
            return Ok(());
        }
        let mut failure = None;
        self.host.drive(
            |_| Some(live),
            |_, result| {
                if let Err(error) = result {
                    failure = Some(error);
                }
            },
            scheduler,
            now,
        );
        if let Some(error) = failure {
            return self.fail(scheduler, Error::Host(error));
        }
        Ok(())
    }

    /// Route every original scheduler emission, including generic Send jobs.
    /// An error is a refusal, never permission to fall back to ordinary TX.
    /// Reservations also remain effective after terminal completion/failure.
    pub fn dispatch(
        &mut self,
        request: &TxRequest,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Routed<Dispatch>, Error> {
        // Revoke any active owner first; unrelated ordinary TX is still
        // subject to the normal scheduler/bridge checks.
        if !self.finished() {
            let _ = self.guard(live, scheduler, now);
        }
        match self.host.dispatch(request, |_| Some(live), scheduler, now) {
            Ok(Routed::Endpoint {
                endpoint,
                result: Dispatch::Authorized,
            }) => {
                if self.finished() || self.flight.is_some() {
                    return self.fail(scheduler, Error::UnexpectedEcho);
                }
                if self.requests.len() >= self.max_requests {
                    return self.fail(scheduler, Error::Capacity);
                }
                self.requests.push(request.request);
                self.flight = Some(Flight {
                    request: *request,
                    accepted: false,
                    echo: None,
                    response: None,
                    confirmed: false,
                });
                Ok(Routed::Endpoint {
                    endpoint,
                    result: Dispatch::Authorized,
                })
            }
            Ok(result) => Ok(result),
            Err(error) if error.error == host::Error::Owner(OwnerError::ReservedRoute) => {
                Err(Error::Host(error))
            }
            Err(error) => self.fail(scheduler, Error::Host(error)),
        }
    }

    /// Whether a scheduler job is the operation's current request.
    #[must_use]
    pub fn owns_job(&self, job: JobId) -> bool {
        self.host.owns_job(job)
    }

    /// Whether a report belongs to this operation, including retired
    /// requests. The ordinary TX bridge must not confirm these a second time.
    #[must_use]
    pub fn owns_request(&self, request: RequestId) -> bool {
        self.requests.contains(&request)
    }

    /// Consume driver acceptance/refusal. Acceptance alone never confirms
    /// the scheduler or advances the SDO client.
    pub fn driver_report(
        &mut self,
        request: RequestId,
        result: Result<(), TxFailure>,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<bool, Error> {
        if !self.owns_request(request) {
            return Ok(false);
        }
        if self.finished()
            || self
                .flight
                .is_none_or(|flight| flight.request.request != request)
        {
            return Ok(true);
        }
        self.guard(live, scheduler, now)?;
        if let Err(fault) = result {
            let _ = self
                .host
                .report(request, Err(fault), |_| Some(live), scheduler, now);
            return self.fail(scheduler, Error::Adapter(fault));
        }
        let flight = self.flight.as_mut().expect("matching flight");
        if flight.accepted {
            return self.fail(scheduler, Error::DuplicateReport);
        }
        flight.accepted = true;
        self.confirm_if_ready(live, scheduler, now)?;
        Ok(true)
    }

    fn confirm_if_ready(
        &mut self,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<(), Error> {
        let Some(flight) = self.flight else {
            return Ok(());
        };
        let Some(echo) = flight.echo else {
            return Ok(());
        };
        if !flight.accepted || flight.confirmed {
            return Ok(());
        }
        if let Some(response) = flight.response {
            if let Err(error) = after_echo(response, echo.timestamp) {
                return self.fail(scheduler, error);
            }
        }
        self.last_echo = Some(echo);
        self.flight.as_mut().expect("matching flight").confirmed = true;
        // The scheduler's timestamp is monotonic host time at processing;
        // the actual hardware clock and source sequence are retained in echo.
        match self.host.report(
            flight.request.request,
            Ok(TimestampOrigin::Host),
            |_| Some(live),
            scheduler,
            now,
        ) {
            Ok(Routed::Endpoint {
                result: Report::Confirmed(result),
                ..
            }) => {
                self.advance_response(result);
                Ok(())
            }
            Ok(_) => self.fail(scheduler, Error::UnexpectedEcho),
            Err(error) => self.fail(scheduler, Error::Host(error)),
        }
    }

    fn advance_response(&mut self, result: Receive) {
        if matches!(result, Receive::Progress | Receive::Complete(_)) {
            self.flight = None;
        }
    }

    /// Consume a generation-fenced observation from the actual capture
    /// stream. Unrelated source/channel/node traffic is ignored. A received
    /// client request is evidence of a competing master, never our echo.
    /// A reply delivered before its echo may be buffered by the SDO host,
    /// but its original hardware clock must not precede the matching echo.
    pub fn observe(
        &mut self,
        generation: u64,
        event: &Observed<CanFrame>,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<bool, Error> {
        let endpoint = self.plan().endpoint();
        if self.finished()
            || generation != endpoint.generation
            || event.id.source != endpoint.source
            || event.channel != endpoint.channel
            || event.value.id().is_extended()
        {
            return Ok(false);
        }
        let node = u32::from(endpoint.node.get());
        let id = event.value.id().raw();
        let client = id == 0x600 + node;
        let server = id == 0x580 + node;
        let heartbeat = id == 0x700 + node && event.direction == EventDirection::Rx;
        if !client && !server && !heartbeat {
            return Ok(false);
        }
        self.guard(live, scheduler, now)?;
        if event.id.sequence <= self.last_sequence {
            return self.fail(scheduler, Error::StaleObservation);
        }
        self.last_sequence = event.id.sequence;
        if event.timestamp.origin != TimestampOrigin::Hardware
            || event.timestamp.quality == TimestampQuality::Discontinuous
        {
            return self.fail(scheduler, Error::InvalidTimestamp);
        }
        if heartbeat {
            match canopen::decode(&event.value) {
                Ok(Some(Message::Heartbeat(
                    _,
                    Heartbeat::Operational | Heartbeat::PreOperational,
                ))) => {}
                _ => return self.fail(scheduler, Error::ContextChanged),
            }
        } else if client {
            if event.direction == EventDirection::Rx {
                return self.fail(scheduler, Error::CompetingMaster);
            }
            let Some(flight) = self.flight.as_mut() else {
                return self.fail(scheduler, Error::UnexpectedEcho);
            };
            if flight.echo.is_some() || flight.request.frame != event.value {
                return self.fail(scheduler, Error::UnexpectedEcho);
            }
            flight.echo = Some(*event);
            self.confirm_if_ready(live, scheduler, now)?;
            return Ok(true);
        } else {
            if event.direction != EventDirection::Rx {
                return self.fail(scheduler, Error::UnexpectedResponse);
            }
            let Some(flight) = self.flight.as_mut() else {
                return self.fail(scheduler, Error::UnexpectedResponse);
            };
            if flight.response.is_some() {
                return self.fail(scheduler, Error::DuplicateResponse);
            }
            if let Some(echo) = flight.echo {
                if let Err(error) = after_echo(event.timestamp, echo.timestamp) {
                    return self.fail(scheduler, error);
                }
            }
            flight.response = Some(event.timestamp);
        }
        match self
            .host
            .receive(generation, event, |_| Some(live), scheduler, now)
        {
            Ok(Routed::Endpoint { result, .. }) => {
                self.advance_response(result);
            }
            Ok(Routed::Unrelated) if heartbeat => {}
            Ok(Routed::Unrelated) => return self.fail(scheduler, Error::UnexpectedResponse),
            Err(error) => return self.fail(scheduler, Error::Host(error)),
        }
        Ok(true)
    }

    /// A loss reported before verification invalidates even a candidate
    /// completed upload. The transport must withdraw stale adapter queue work.
    pub fn note_loss(&mut self, scheduler: &mut TxScheduler) {
        if !self.finished() {
            let _ = self.fail::<()>(scheduler, Error::CaptureLoss);
        }
    }

    pub fn cancel(&mut self, scheduler: &mut TxScheduler) {
        if !self.finished() {
            let _ = self.fail::<()>(scheduler, Error::Cancelled);
        }
    }

    /// Finalize only after the actual hardware worker and capture pipeline
    /// have drained all observations through this sequence, checked loss and
    /// fault counters, and excluded competing route traffic. This method
    /// validates the boundary but cannot establish it from a number alone.
    /// Never use the latest UI snapshot sequence as a substitute for a drain.
    pub fn verify_drained(
        &mut self,
        through_sequence: u64,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<(), Error> {
        self.guard(live, scheduler, now)?;
        if self.verified {
            return Ok(());
        }
        if !matches!(self.state(), State::AwaitingDrain(_)) {
            return Err(Error::NotComplete);
        }
        if self.flight.is_some() || self.last_echo.is_none() {
            return self.fail(scheduler, Error::UnexpectedEcho);
        }
        if through_sequence < self.last_sequence {
            return Err(Error::DrainIncomplete);
        }
        self.verified = true;
        Ok(())
    }
}

fn after_echo(response: EventTimestamp, echo: EventTimestamp) -> Result<(), Error> {
    match response.delta_ticks(echo) {
        Some(delta) if delta >= 0 => Ok(()),
        Some(_) => Err(Error::ResponseBeforeEcho),
        None => Err(Error::InvalidTimestamp),
    }
}
