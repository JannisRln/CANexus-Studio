//! Bounded multi-node routing for ordinary SDO operations on one scheduler.
//!
//! Every dispatch must pass this router before the adapter is invoked. The
//! capture owner provides current permission, exclusive cross-protocol
//! reservations and generation-fenced observations. No hardware is opened.

use super::{Dispatch, Drive, Error as OwnerError, Live, Owner, Receive, Report, Status};
use crate::{
    can::{CanFrame, CanId},
    canopen::sdo::{
        client::{Completion, Config, Endpoint, Request},
        Object,
    },
    event::{ChannelId, EventDirection, Observed},
    time::TimestampOrigin,
    transmit::{JobId, RequestId, TxFailure, TxRequest, TxScheduler},
    SourceId,
};
use std::time::Duration;

/// Absolute route and payload capacity bounds per host.
pub const MAX_ROUTES: usize = 64;
pub const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Capacity,
    RouteConflict(Endpoint),
    UnknownEndpoint,
    RouteStillActive,
    InvalidReplacement,
    MissingContext,
    Owner(OwnerError),
}

/// Errors name the affected endpoint; unrelated routes are not cancelled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    pub endpoint: Endpoint,
    pub error: Error,
}

impl Failure {
    fn new(endpoint: Endpoint, error: Error) -> Self {
        Self { endpoint, error }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Routed<T> {
    Unrelated,
    Endpoint { endpoint: Endpoint, result: T },
}

/// One bounded lifetime of reservations. Finished and failed owners retain
/// their IDs and payload budget until explicit drained replacement or host
/// retirement. No implicit route reuse. Downloads may borrow immutable
/// caller-owned bytes or use an owned bounded snapshot.
pub struct Host<'a> {
    owners: Vec<Owner<'a>>,
    capacity: usize,
    payload_budget: usize,
    reserved_bytes: usize,
}

impl<'a> Host<'a> {
    pub fn new(capacity: usize, payload_budget: usize) -> Result<Self, Error> {
        if capacity == 0
            || capacity > MAX_ROUTES
            || payload_budget == 0
            || payload_budget > MAX_PAYLOAD_BYTES
        {
            return Err(Error::Capacity);
        }
        let mut owners = Vec::new();
        owners
            .try_reserve_exact(capacity)
            .map_err(|_| Error::Capacity)?;
        Ok(Self {
            owners,
            capacity,
            payload_budget,
            reserved_bytes: 0,
        })
    }

    /// Register a single exclusive transaction. The scheduler channel is
    /// global across sources, so same channel/node collisions are rejected
    /// even if the source or operation generation differs.
    pub fn register(
        &mut self,
        config: Config,
        object: Object,
        request: Request<'a>,
        live: Live<'_>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<(), Failure> {
        let bytes = self.registration_budget(config)?;
        let owner = Owner::new(config, object, request, live, scheduler, now)
            .map_err(|error| Failure::new(config.endpoint, Error::Owner(error)))?;
        self.owners.push(owner);
        self.reserved_bytes = bytes;
        Ok(())
    }

    fn registration_budget(&self, config: Config) -> Result<usize, Failure> {
        let endpoint = config.endpoint;
        if let Some(owner) = self.owners.iter().find(|owner| {
            let other = owner.endpoint();
            other.channel == endpoint.channel && other.node == endpoint.node
        }) {
            return Err(Failure::new(
                endpoint,
                Error::RouteConflict(owner.endpoint()),
            ));
        }
        self.reserved_bytes
            .checked_add(config.max_payload)
            .filter(|&bytes| bytes <= self.payload_budget && self.owners.len() < self.capacity)
            .ok_or_else(|| Failure::new(endpoint, Error::Capacity))
    }

    fn replacement_budget(
        &self,
        previous: Endpoint,
        config: Config,
    ) -> Result<(usize, usize), Failure> {
        let index = self
            .owners
            .iter()
            .position(|owner| owner.endpoint() == previous)
            .ok_or_else(|| Failure::new(previous, Error::UnknownEndpoint))?;
        let owner = &self.owners[index];
        if owner.active() {
            return Err(Failure::new(previous, Error::RouteStillActive));
        }
        let next = config.endpoint;
        if next.source != previous.source
            || next.channel != previous.channel
            || next.node != previous.node
            || next.generation <= previous.generation
        {
            return Err(Failure::new(previous, Error::InvalidReplacement));
        }
        let bytes = (self.reserved_bytes - owner.config.max_payload)
            .checked_add(config.max_payload)
            .filter(|bytes| *bytes <= self.payload_budget)
            .ok_or_else(|| Failure::new(previous, Error::Capacity))?;
        Ok((index, bytes))
    }

    /// Replace a terminal route after the external transport owner has
    /// verifiably drained/cancelled old requests and fenced all delayed RX.
    /// This method cannot establish that physical/adapter fence itself.
    /// The previous result remains intact if registration fails. Generation
    /// must strictly increase; old observations remain unrelated.
    #[allow(
        clippy::too_many_arguments,
        reason = "Explicit old/new route and current transport context"
    )]
    pub fn replace_drained(
        &mut self,
        previous: Endpoint,
        config: Config,
        object: Object,
        request: Request<'a>,
        live: Live<'_>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<(), Failure> {
        let (index, bytes) = self.replacement_budget(previous, config)?;
        let owner = Owner::new(config, object, request, live, scheduler, now)
            .map_err(|error| Failure::new(config.endpoint, Error::Owner(error)))?;
        self.owners[index] = owner;
        self.reserved_bytes = bytes;
        Ok(())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.owners.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }

    #[must_use]
    pub const fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
    }

    #[must_use]
    pub fn reserves(&self, channel: ChannelId, id: CanId) -> bool {
        self.owners.iter().any(|owner| owner.reserves(channel, id))
    }

    #[must_use]
    pub fn status(&self, endpoint: Endpoint) -> Option<Status> {
        self.owners
            .iter()
            .find(|owner| owner.endpoint() == endpoint)
            .map(Owner::status)
    }

    #[must_use]
    pub fn uploaded(&self, endpoint: Endpoint) -> Option<(Completion, &[u8])> {
        self.owners
            .iter()
            .find(|owner| owner.endpoint() == endpoint)?
            .uploaded()
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        self.owners.iter().filter_map(Owner::next_deadline).min()
    }

    fn context<'b>(
        owner: &mut Owner<'a>,
        live: Option<Live<'b>>,
        scheduler: &mut TxScheduler,
    ) -> Result<Live<'b>, Failure> {
        live.ok_or_else(|| {
            owner.cancel(scheduler);
            Failure::new(owner.endpoint(), Error::MissingContext)
        })
    }

    /// Drive every active owner once, forwarding the result immediately to
    /// the host without allocating an additional result queue. At most one
    /// new scheduler job per route. Failure of one route does not stop others.
    pub fn drive<'b>(
        &mut self,
        mut context_for: impl FnMut(Endpoint) -> Option<Live<'b>>,
        mut outcome: impl FnMut(Endpoint, Result<Drive, Failure>),
        scheduler: &mut TxScheduler,
        now: Duration,
    ) {
        for owner in &mut self.owners {
            if !owner.active() {
                continue;
            }
            let endpoint = owner.endpoint();
            let result = Self::context(owner, context_for(endpoint), scheduler).and_then(|live| {
                owner
                    .drive(live, scheduler, now)
                    .map_err(|error| Failure::new(endpoint, Error::Owner(error)))
            });
            outcome(endpoint, result);
        }
    }

    /// Whether a scheduler job is the current request of one of the owners.
    #[must_use]
    pub fn owns_job(&self, job: JobId) -> bool {
        self.owners
            .iter()
            .any(|owner| owner.flight.is_some_and(|flight| flight.job == job))
    }

    /// Route every original scheduler dispatch, including generic send jobs.
    /// A rejected reserved request must not fall through to ordinary TX.
    pub fn dispatch<'b>(
        &mut self,
        request: &TxRequest,
        context_for: impl FnOnce(Endpoint) -> Option<Live<'b>>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Routed<Dispatch>, Failure> {
        // Match job identity first, so a tampered frame cannot bypass its
        // actual owner's verification by matching a different reservation.
        if let Some(owner) = self
            .owners
            .iter_mut()
            .find(|owner| owner.flight.is_some_and(|flight| flight.job == request.job))
        {
            let endpoint = owner.endpoint();
            let live = Self::context(owner, context_for(endpoint), scheduler)?;
            let result = owner
                .dispatch(request, live, scheduler, now)
                .map_err(|error| Failure::new(endpoint, Error::Owner(error)))?;
            return Ok(Routed::Endpoint { endpoint, result });
        }
        if let Some(owner) = self
            .owners
            .iter()
            .find(|owner| owner.reserves(request.channel, request.frame.id()))
        {
            scheduler.withdraw_job(request.job);
            return Err(Failure::new(
                owner.endpoint(),
                Error::Owner(OwnerError::ReservedRoute),
            ));
        }
        Ok(Routed::Unrelated)
    }

    /// Route actual adapter reports by the original globally unique request
    /// ID. Unrelated or duplicate reports are not SDO confirmations.
    pub fn report<'b>(
        &mut self,
        request: RequestId,
        result: Result<TimestampOrigin, TxFailure>,
        context_for: impl FnOnce(Endpoint) -> Option<Live<'b>>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Routed<Report>, Failure> {
        let Some(owner) = self.owners.iter_mut().find(|owner| {
            owner.flight.is_some_and(
                |flight| matches!(flight.stage, super::Stage::Dispatched(id) if id == request),
            )
        }) else {
            return Ok(Routed::Unrelated);
        };
        let endpoint = owner.endpoint();
        let live = Self::context(owner, context_for(endpoint), scheduler)?;
        let result = owner
            .report(request, result, live, scheduler, now)
            .map_err(|error| Failure::new(endpoint, Error::Owner(error)))?;
        Ok(Routed::Endpoint { endpoint, result })
    }

    /// Route a response or heartbeat from the capture owner. The generation
    /// must come from the fenced transport boundary, not the current slot
    /// number inferred from a frame. Unrelated traffic is ignored.
    pub fn receive<'b>(
        &mut self,
        generation: u64,
        frame: &Observed<CanFrame>,
        context_for: impl FnOnce(Endpoint) -> Option<Live<'b>>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Routed<Receive>, Failure> {
        if frame.direction != EventDirection::Rx || frame.value.id().is_extended() {
            return Ok(Routed::Unrelated);
        }
        let raw = frame.value.id().raw();
        let Some(owner) = self.owners.iter_mut().find(|owner| {
            let endpoint = owner.endpoint();
            let node = u32::from(endpoint.node.get());
            owner.active()
                && endpoint.source == frame.id.source
                && endpoint.channel == frame.channel
                && endpoint.generation == generation
                && (raw == 0x580 + node || raw == 0x700 + node)
        }) else {
            return Ok(Routed::Unrelated);
        };
        let endpoint = owner.endpoint();
        let live = Self::context(owner, context_for(endpoint), scheduler)?;
        let result = owner
            .receive(generation, frame, live, scheduler, now)
            .map_err(|error| Failure::new(endpoint, Error::Owner(error)))?;
        Ok(Routed::Endpoint { endpoint, result })
    }

    /// Invalidate active transactions on the affected source/channel only.
    pub fn note_loss(&mut self, source: SourceId, channel: ChannelId, scheduler: &mut TxScheduler) {
        for owner in &mut self.owners {
            let endpoint = owner.endpoint();
            if endpoint.source == source && endpoint.channel == channel {
                owner.note_loss(scheduler);
            }
        }
    }

    pub fn cancel(
        &mut self,
        endpoint: Endpoint,
        scheduler: &mut TxScheduler,
    ) -> Result<(), Failure> {
        let owner = self
            .owners
            .iter_mut()
            .find(|owner| owner.endpoint() == endpoint)
            .ok_or_else(|| Failure::new(endpoint, Error::UnknownEndpoint))?;
        owner.cancel(scheduler);
        Ok(())
    }

    /// Explicit shutdown; does not release reservations or prove bus drain.
    pub fn cancel_all(&mut self, scheduler: &mut TxScheduler) {
        for owner in &mut self.owners {
            owner.cancel(scheduler);
        }
    }
}

impl Host<'static> {
    /// Register using operation-owned immutable payload storage.
    pub fn register_owned(
        &mut self,
        config: Config,
        object: Object,
        request: Request<'_>,
        live: Live<'_>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<(), Failure> {
        let bytes = self.registration_budget(config)?;
        let owner = Owner::new_owned(config, object, request, live, scheduler, now)
            .map_err(|error| Failure::new(config.endpoint, Error::Owner(error)))?;
        self.owners.push(owner);
        self.reserved_bytes = bytes;
        Ok(())
    }

    /// Owned counterpart of replace_drained. The external transport fence
    /// is a precondition, not an outcome of this method.
    #[allow(
        clippy::too_many_arguments,
        reason = "Explicit old/new route and current transport context"
    )]
    pub fn replace_drained_owned(
        &mut self,
        previous: Endpoint,
        config: Config,
        object: Object,
        request: Request<'_>,
        live: Live<'_>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<(), Failure> {
        let (index, bytes) = self.replacement_budget(previous, config)?;
        let owner = Owner::new_owned(config, object, request, live, scheduler, now)
            .map_err(|error| Failure::new(config.endpoint, Error::Owner(error)))?;
        self.owners[index] = owner;
        self.reserved_bytes = bytes;
        Ok(())
    }
}
