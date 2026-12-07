//! Bind an ordinary SDO client transaction to the shared CAN TX scheduler.
//!
//! The capture/adapter owner must reserve the exact default SDO connection
//! across protocols, route every scheduler dispatch through the owner, apply
//! cancellation IDs to the adapter queue, and fence delayed RX/reports before
//! creating a new owner. This module owns no hardware or permission grants.

use super::{
    client::{
        self, Authorization, Completion, Config, Endpoint, Poll, Proposal, Request, Transfer,
        Update,
    },
    Direction, Object, Side,
};
use crate::{
    can::{CanFrame, CanId},
    canopen::{self, Heartbeat},
    event::{EventDirection, Observed},
    time::TimestampOrigin,
    transmit::{
        JobId, RequestId, TxAuthorization, TxError, TxFailure, TxJobSpec, TxRequest, TxScheduler,
    },
};
use std::time::Duration;

/// Current authorization, supplied by the owning measurement service.
/// A changed ownership/arming/resource revision invalidates the transaction.
#[derive(Clone, Copy)]
pub struct Live<'a> {
    /// Fresh device state, exact endpoint generation and operation permission.
    pub device: Authorization,
    /// Host-managed authorization/ownership revision.
    pub revision: u64,
    /// Current shared scheduler permission.
    pub transmit: &'a TxAuthorization,
}

/// Terminal errors. An adapter failure or lost acknowledgement does not
/// prove that a write did not take effect.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Client(client::Error),
    Scheduler(TxError),
    Adapter(TxFailure),
    ContextChanged,
    SchedulerLost,
    UnexpectedDispatch,
    ReservedRoute,
    UnexpectedResponse,
    DuplicateEarlyResponse,
    StaleObservation,
    DeadlineOverflow,
    TimeRegression,
}

/// Visible state; a queued proposal or adapter confirmation is not completion.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    Ready,
    Queued,
    AwaitingConfirmation,
    AwaitingResponse,
    Complete(Completion),
    Failed(Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Drive {
    Queued(JobId),
    Pending,
    Complete(Completion),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dispatch {
    Unrelated,
    Authorized,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Receive {
    Ignored,
    Buffered,
    Progress,
    Complete(Completion),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Report {
    Unrelated,
    Confirmed(Receive),
}

#[derive(Clone, Copy)]
enum Stage {
    Queued,
    Dispatched(RequestId),
    Confirmed,
}

#[derive(Clone, Copy)]
struct Flight {
    proposal: Proposal,
    job: JobId,
    stage: Stage,
    deadline: Duration,
}

/// One exclusive transaction, bound to one scheduler for its whole lifetime.
/// Downloads borrow immutable caller-owned bytes. Neither a successful
/// transfer nor a terminal failure allows implicit route reuse. The host
/// must explicitly cancel/drain the old owner before creating another one.
pub struct Owner<'a> {
    config: Config,
    direction: Direction,
    transfer: Transfer<'a>,
    revision: u64,
    physical_granted: bool,
    stop_generation: u64,
    now: Duration,
    deadline: Duration,
    flight: Option<Flight>,
    early: Option<Observed<CanFrame>>,
    last_sequence: Option<u64>,
    error: Option<Error>,
}

impl<'a> Owner<'a> {
    pub fn new(
        config: Config,
        object: Object,
        request: Request<'a>,
        live: Live<'_>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<Self, Error> {
        let direction = request.direction();
        let transfer =
            Transfer::new(config, object, request, live.device, now).map_err(Error::Client)?;
        Self::from_transfer(config, direction, transfer, live, scheduler, now)
    }

    fn from_transfer(
        config: Config,
        direction: Direction,
        transfer: Transfer<'a>,
        live: Live<'_>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<Self, Error> {
        if scheduler.is_disposed() {
            return Err(Error::SchedulerLost);
        }
        if !live.transmit.covers(config.endpoint.channel) {
            return Err(Error::ContextChanged);
        }
        let deadline = now
            .checked_add(config.transfer_timeout)
            .ok_or(Error::DeadlineOverflow)?;
        Ok(Self {
            config,
            direction,
            transfer,
            revision: live.revision,
            physical_granted: live.transmit.allow_physical(),
            stop_generation: scheduler.stop_generation(),
            now,
            deadline,
            flight: None,
            early: None,
            last_sequence: None,
            error: None,
        })
    }

    #[must_use]
    pub const fn endpoint(&self) -> Endpoint {
        self.config.endpoint
    }

    #[must_use]
    pub fn status(&self) -> Status {
        if let Some(error) = &self.error {
            return Status::Failed(error.clone());
        }
        match self.transfer.status() {
            client::Status::Ready => Status::Ready,
            client::Status::WaitingConfirmation => match self.flight.map(|flight| flight.stage) {
                Some(Stage::Dispatched(_)) => Status::AwaitingConfirmation,
                _ => Status::Queued,
            },
            client::Status::WaitingResponse => Status::AwaitingResponse,
            client::Status::Complete(done) => Status::Complete(done),
            client::Status::Failed(error) => Status::Failed(Error::Client(error)),
        }
    }

    #[must_use]
    pub fn uploaded(&self) -> Option<(Completion, &[u8])> {
        if self.error.is_some() {
            None
        } else {
            self.transfer.uploaded()
        }
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        match self.status() {
            Status::Complete(_) | Status::Failed(_) => None,
            Status::Ready => Some(self.now),
            _ => Some(
                self.flight
                    .map_or(self.deadline, |flight| flight.deadline.min(self.deadline)),
            ),
        }
    }

    /// The caller must route dispatches for both these IDs through this
    /// owner, even if they belong to an ordinary Send job. TX channels are
    /// scheduler-wide and do not contain a separate source ID.
    #[must_use]
    pub fn reserves(&self, channel: crate::event::ChannelId, id: CanId) -> bool {
        let node = u32::from(self.config.endpoint.node.get());
        channel == self.config.endpoint.channel
            && !id.is_extended()
            && (id.raw() == 0x600 + node || id.raw() == 0x580 + node)
    }

    fn fail<T>(&mut self, scheduler: &mut TxScheduler, error: Error) -> Result<T, Error> {
        if let Some(flight) = self.flight.take() {
            scheduler.withdraw_job(flight.job);
        }
        self.early = None;
        self.transfer.cancel();
        if self.error.is_none() {
            self.error = Some(error);
        }
        Err(self.error.clone().expect("terminal failure recorded"))
    }

    fn active(&self) -> bool {
        !matches!(self.status(), Status::Complete(_) | Status::Failed(_))
    }

    /// Stops only this owner's queued scheduler work. Adapter-accepted frames
    /// cannot be recalled; a cancelled write must not be reported as verified.
    pub fn cancel(&mut self, scheduler: &mut TxScheduler) {
        if self.active() {
            let _ = self.fail::<()>(scheduler, Error::Client(client::Error::Cancelled));
        }
    }

    /// A reported loss invalidates correlation, even after TX confirmation.
    pub fn note_loss(&mut self, scheduler: &mut TxScheduler) {
        if self.active() {
            let _ = self.fail::<()>(scheduler, Error::Client(client::Error::CaptureLoss));
        }
    }

    fn guard(
        &mut self,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<(), Error> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        if matches!(self.transfer.status(), client::Status::Complete(_)) {
            return Ok(());
        }
        if now < self.now {
            return self.fail(scheduler, Error::TimeRegression);
        }
        self.now = now;
        if scheduler.is_disposed() || scheduler.stop_generation() != self.stop_generation {
            return self.fail(scheduler, Error::SchedulerLost);
        }
        if live.revision != self.revision
            || !live.device.allows(self.config.endpoint, self.direction)
            || !live.transmit.covers(self.config.endpoint.channel)
            || self.physical_granted != live.transmit.allow_physical()
        {
            return self.fail(scheduler, Error::ContextChanged);
        }
        if let Some(flight) = self.flight {
            if !matches!(flight.stage, Stage::Confirmed) && !scheduler.has_job_work(flight.job) {
                return self.fail(scheduler, Error::SchedulerLost);
            }
        }
        // Poll while waiting only to evaluate the client's inclusive
        // deadlines. A Ready proposal is produced exclusively by drive.
        if !matches!(self.transfer.status(), client::Status::Ready) {
            if let Err(error) = self.transfer.poll(now, live.device) {
                return self.fail(scheduler, Error::Client(error));
            }
        }
        Ok(())
    }

    /// Drive deadlines and admit at most one frame into the central scheduler.
    /// No adapter may be called directly from the proposal.
    pub fn drive(
        &mut self,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Drive, Error> {
        self.guard(live, scheduler, now)?;
        let poll = match self.transfer.poll(now, live.device) {
            Ok(poll) => poll,
            Err(error) => return self.fail(scheduler, Error::Client(error)),
        };
        match poll {
            Poll::Complete(done) => Ok(Drive::Complete(done)),
            Poll::Pending => Ok(Drive::Pending),
            Poll::Frame(proposal) => {
                let Some(deadline) = now.checked_add(self.config.confirmation_timeout) else {
                    return self.fail(scheduler, Error::DeadlineOverflow);
                };
                let job = match scheduler.start(
                    TxJobSpec::OneShot {
                        channel: self.config.endpoint.channel,
                        frame: proposal.frame,
                    },
                    live.transmit,
                    now,
                ) {
                    Ok(job) => job,
                    Err(error) => return self.fail(scheduler, Error::Scheduler(error)),
                };
                self.flight = Some(Flight {
                    proposal,
                    job,
                    stage: Stage::Queued,
                    deadline,
                });
                Ok(Drive::Queued(job))
            }
        }
    }

    /// Recheck the exact scheduler-produced frame and live permission at
    /// dispatch. A rejected request MUST NOT fall through to normal TX.
    pub fn dispatch(
        &mut self,
        request: &TxRequest,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Dispatch, Error> {
        if self.flight.is_none_or(|flight| flight.job != request.job) {
            if self.reserves(request.channel, request.frame.id()) {
                scheduler.withdraw_job(request.job);
                return Err(Error::ReservedRoute);
            }
            return Ok(Dispatch::Unrelated);
        }
        self.guard(live, scheduler, now)?;
        let flight = self.flight.expect("matching flight");
        if !matches!(flight.stage, Stage::Queued)
            || request.channel != self.config.endpoint.channel
            || request.frame != flight.proposal.frame
        {
            return self.fail(scheduler, Error::UnexpectedDispatch);
        }
        if let Err(error) = scheduler.validate_dispatch(request, live.transmit) {
            return self.fail(scheduler, Error::Scheduler(error));
        }
        self.flight = Some(Flight {
            stage: Stage::Dispatched(request.request),
            ..flight
        });
        Ok(Dispatch::Authorized)
    }

    /// Consumes the actual adapter result once. Successful admission or
    /// dispatch is never treated as successful transmission. If RX preceded
    /// this report, its original timestamp/sequence is retained; the client
    /// processes it at the current monotonic host time.
    pub fn report(
        &mut self,
        request: RequestId,
        result: Result<TimestampOrigin, TxFailure>,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Report, Error> {
        let Some(flight) = self.flight else {
            return Ok(Report::Unrelated);
        };
        if !matches!(flight.stage, Stage::Dispatched(id) if id == request) {
            return Ok(Report::Unrelated);
        }
        self.guard(live, scheduler, now)?;
        let origin = match result {
            Ok(origin) => origin,
            Err(error) => {
                if let Err(error) = scheduler.fail(request, error) {
                    return self.fail(scheduler, Error::Scheduler(error));
                }
                return self.fail(scheduler, Error::Adapter(error));
            }
        };
        let Some(deadline) = now.checked_add(self.config.response_timeout) else {
            return self.fail(scheduler, Error::DeadlineOverflow);
        };
        if let Err(error) = scheduler.confirm(request, now, origin) {
            return self.fail(scheduler, Error::Scheduler(error));
        }
        if let Err(error) = self
            .transfer
            .confirm(flight.proposal.token, true, now, live.device)
        {
            return self.fail(scheduler, Error::Client(error));
        }
        self.flight = Some(Flight {
            stage: Stage::Confirmed,
            deadline,
            ..flight
        });
        let response = match self.early.take() {
            Some(frame) => self.process(&frame, live, scheduler, now)?,
            None => Receive::Ignored,
        };
        Ok(Report::Confirmed(response))
    }

    fn process(
        &mut self,
        frame: &Observed<CanFrame>,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Receive, Error> {
        let update =
            match self
                .transfer
                .on_rx(self.config.endpoint.generation, frame, now, live.device)
            {
                Ok(update) => update,
                Err(error) => return self.fail(scheduler, Error::Client(error)),
            };
        match update {
            Update::Ignored => self.fail(scheduler, Error::UnexpectedResponse),
            Update::Progress => {
                self.flight = None;
                Ok(Receive::Progress)
            }
            Update::Complete(done) => {
                self.flight = None;
                Ok(Receive::Complete(done))
            }
        }
    }

    /// Receives original observations with the capture/connection epoch.
    /// Only one early response after dispatch can be retained. Responses
    /// before dispatch, repeated observations and duplicate early responses
    /// invalidate correlation instead of being assigned to a later proposal.
    pub fn receive(
        &mut self,
        generation: u64,
        frame: &Observed<CanFrame>,
        live: Live<'_>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Receive, Error> {
        let endpoint = self.config.endpoint;
        if generation != endpoint.generation
            || frame.id.source != endpoint.source
            || frame.channel != endpoint.channel
            || frame.direction != EventDirection::Rx
            || !self.active()
        {
            return Ok(Receive::Ignored);
        }
        let heartbeat = match canopen::decode(&frame.value) {
            Ok(Some(canopen::Message::Heartbeat(node, state))) if node == endpoint.node => {
                Some(state)
            }
            _ => None,
        };
        let response_id = !frame.value.id().is_extended()
            && frame.value.id().raw() == 0x580 + u32::from(endpoint.node.get());
        if heartbeat.is_none() && !response_id {
            return Ok(Receive::Ignored);
        }
        self.guard(live, scheduler, now)?;
        if self
            .last_sequence
            .is_some_and(|last| frame.id.sequence <= last)
        {
            return self.fail(scheduler, Error::StaleObservation);
        }
        self.last_sequence = Some(frame.id.sequence);
        if heartbeat == Some(Heartbeat::BootUp) {
            return self.fail(scheduler, Error::Client(client::Error::ServerRestarted));
        }
        if heartbeat == Some(Heartbeat::Stopped) {
            return self.fail(scheduler, Error::ContextChanged);
        }
        if !response_id {
            return Ok(Receive::Ignored);
        }
        if super::endpoint(&frame.value) != Some((endpoint.node, Side::Server)) {
            return self.fail(scheduler, Error::UnexpectedResponse);
        }
        match self.flight.map(|flight| flight.stage) {
            Some(Stage::Dispatched(_)) => {
                if self.early.is_some() {
                    return self.fail(scheduler, Error::DuplicateEarlyResponse);
                }
                self.early = Some(*frame);
                Ok(Receive::Buffered)
            }
            Some(Stage::Confirmed) => self.process(frame, live, scheduler, now),
            _ => self.fail(scheduler, Error::UnexpectedResponse),
        }
    }
}

impl Owner<'static> {
    /// Snapshot a bounded request so the capture worker need not borrow a
    /// command message or hold self-referential buffers between callbacks.
    pub fn new_owned(
        config: Config,
        object: Object,
        request: Request<'_>,
        live: Live<'_>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<Self, Error> {
        let direction = request.direction();
        let transfer = Transfer::new_owned(config, object, request, live.device, now)
            .map_err(Error::Client)?;
        Self::from_transfer(config, direction, transfer, live, scheduler, now)
    }
}

/// Bounded multi-node SDO routing on the common scheduler.
pub mod host;
