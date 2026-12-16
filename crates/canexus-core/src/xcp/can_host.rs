//! Bounded multi-ECU routing for the common CAN capture/adapter host.
//!
//! Every dispatch must pass this router before an adapter is called. The
//! host supplies one shared scheduler, live authorization and a synchronized
//! receive boundary. This module owns no thread, socket or hardware handle.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use crate::{
    can::CanFrame,
    event::{EventDirection, Observed},
    time::TimestampOrigin,
    transmit::{JobId, RequestId, TxAuthorization, TxFailure, TxRequest, TxScheduler},
    SourceId,
};

use super::{
    calibration::{self, Event, Observation, TxContext},
    can_lifecycle::{self, CanCalibration, Operation, Phase, Timeouts},
    can_transport::CanEndpoint,
    identity::Compatibility,
    metadata::Definitions,
    CommandKind, ConnectionInfo, State, Status, UnsolicitedKind,
};

/// Absolute bound on the number of registered routes and early RX buffers.
pub const MAX_SESSIONS: usize = 64;

/// Shared validity of one immutable firmware generation. Observing a change
/// revokes every consumer of that generation, without executing TX.
#[derive(Clone, Debug)]
pub struct ArtifactGeneration(Arc<AtomicBool>);

impl Default for ArtifactGeneration {
    fn default() -> Self {
        Self::new()
    }
}

impl ArtifactGeneration {
    /// Create a fresh generation; revoked generations are never reused.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(true)))
    }

    /// Whether this generation remains current.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Revoke all owners of this generation.
    pub fn invalidate(&self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Shared, irreversible validity of one immutable artifact binding.
/// A local owner can close independently of other consumers. A resource
/// revision invalidates every binding in the shared firmware generation.
#[derive(Clone, Debug)]
pub struct ArtifactValidity {
    local: Arc<AtomicBool>,
    generation: Option<ArtifactGeneration>,
}

impl Default for ArtifactValidity {
    fn default() -> Self {
        Self::new()
    }
}

impl ArtifactValidity {
    /// Creates a fresh, independent validity token.
    #[must_use]
    pub fn new() -> Self {
        Self {
            local: Arc::new(AtomicBool::new(true)),
            generation: None,
        }
    }

    /// Create an independently closable binding to a shared generation.
    #[must_use]
    pub fn for_generation(generation: &ArtifactGeneration) -> Self {
        Self {
            local: Arc::new(AtomicBool::new(true)),
            generation: Some(generation.clone()),
        }
    }

    /// True until the owner closes its scope or the generation is revoked.
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.local.load(Ordering::Acquire)
            && self
                .generation
                .as_ref()
                .is_none_or(ArtifactGeneration::is_current)
    }

    /// Permanently revoke this binding, including every cloned token.
    /// The caller must wake the host to withdraw outstanding work promptly.
    pub fn invalidate(&self) {
        self.local.store(false, Ordering::Release);
    }
}

/// Immutable artifact bytes and their owner-managed validity token.
/// Construct only from the same trusted snapshot; this is not TX permission.
pub struct GuardedArtifact<'a> {
    bytes: &'a [u8],
    validity: ArtifactValidity,
}

impl<'a> GuardedArtifact<'a> {
    /// Associates immutable bytes with their resource owner's token.
    #[must_use]
    pub fn new(bytes: &'a [u8], validity: ArtifactValidity) -> Self {
        Self { bytes, validity }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Capacity,
    DuplicateEndpoint,
    RouteConflict {
        endpoint: u64,
    },
    UnknownEndpoint,
    ReservedRoute,
    MissingContext,
    /// A project resource owner revoked the immutable artifact snapshot.
    ArtifactChanged,
    DuplicateTerminal,
    /// Renewal needs an invalidated (recovery-required) owner.
    NotRecovering,
    /// Renewal needs the same route reservation and logical endpoint.
    RenewalMismatch,
    /// The route carried traffic too recently to exclude a stale response.
    RouteNotQuiet {
        until: Duration,
    },
    Lifecycle(can_lifecycle::Error),
}

/// An error is attributed to the affected owner, if any.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    pub endpoint: Option<u64>,
    pub error: Error,
}

impl Failure {
    fn at(endpoint: u64, error: Error) -> Self {
        Self {
            endpoint: Some(endpoint),
            error,
        }
    }

    fn lifecycle(endpoint: u64, error: can_lifecycle::Error) -> Self {
        Self::at(endpoint, Error::Lifecycle(error))
    }
}

/// Owned event, with packet bytes and timestamp retained in Notice.frame.
/// No borrowed temporary survives an asynchronous adapter report.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    Connected(ConnectionInfo),
    Disconnected,
    Status(Status),
    IdentityProgress { remaining: usize },
    IdentityComplete(Compatibility),
    Read(Observation),
    WritePrepared,
    Written,
    Daq(super::daq::Reply),
    Rejected { command: CommandKind, code: u8 },
    Unsolicited(UnsolicitedKind),
}

impl From<Event<'_>> for Outcome {
    fn from(value: Event<'_>) -> Self {
        match value {
            Event::Connected(info) => Self::Connected(info),
            Event::Disconnected => Self::Disconnected,
            Event::Status(status) => Self::Status(status),
            Event::IdentityProgress { remaining } => Self::IdentityProgress { remaining },
            Event::IdentityComplete(result) => Self::IdentityComplete(result),
            Event::Read(observation) => Self::Read(observation),
            Event::WritePrepared => Self::WritePrepared,
            Event::Written => Self::Written,
            Event::Daq(reply) => Self::Daq(reply),
            Event::Rejected { command, code } => Self::Rejected { command, code },
            Event::Unsolicited { kind, .. } => Self::Unsolicited(kind),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Notice {
    pub endpoint: u64,
    pub outcome: Outcome,
    pub frame: Observed<CanFrame>,
}

// Keep the bounded original CAN observation inline instead of allocating
// for every received or confirmed packet on the capture path.
#[allow(
    clippy::large_enum_variant,
    reason = "Bounded inline observation; no per-packet heap allocation"
)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Receive {
    Unrelated,
    Buffered { endpoint: u64 },
    Event(Notice),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dispatch {
    /// Not owned by XCP. The normal host authorization path still applies.
    Unrelated,
    /// Exactly one XCP dispatch was authorized. The caller must immediately
    /// execute it on the reserved adapter and report the result.
    Xcp { endpoint: u64 },
}

// Keep the bounded original CAN observation inline instead of allocating
// for every received or confirmed packet on the capture path.
#[allow(
    clippy::large_enum_variant,
    reason = "Bounded inline observation; no per-packet heap allocation"
)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Report {
    /// Not a currently dispatched XCP request. Never treat this as an XCP
    /// success; the ordinary scheduler must still validate its request ID.
    Unrelated,
    Confirmed {
        endpoint: u64,
        response: Option<Notice>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionView {
    pub endpoint: u64,
    pub state: State,
    pub phase: Phase,
    pub pending: Option<CommandKind>,
    pub compatibility: Compatibility,
    /// False after a guarded artifact has been revoked, even before tick.
    pub artifact_current: bool,
    pub deadline: Option<Duration>,
}

struct Slot<'a> {
    id: u64,
    route: CanEndpoint,
    owner: CanCalibration<'a>,
    validity: Option<ArtifactValidity>,
    timeouts: Timeouts,
    // Last host time an authorized request or a routed response touched the
    // wire. Renewal waits one response budget after it (no transaction ID).
    last_wire: Option<Duration>,
    // At most one terminal packet can precede its adapter report. A second
    // is a correlation failure, not another queue entry.
    early: Option<Observed<CanFrame>>,
}

impl Slot<'_> {
    fn artifact_current(&self) -> bool {
        self.validity
            .as_ref()
            .is_none_or(ArtifactValidity::is_current)
    }

    fn require_artifact(&self) -> Result<(), Failure> {
        if self.artifact_current() {
            Ok(())
        } else {
            Err(Failure::at(self.id, Error::ArtifactChanged))
        }
    }

    fn check_artifact(&mut self, scheduler: &mut TxScheduler) -> Result<(), Failure> {
        if let Err(error) = self.require_artifact() {
            self.invalidate(scheduler);
            return Err(error);
        }
        Ok(())
    }

    fn touch(&mut self, now: Duration) {
        self.last_wire = Some(self.last_wire.map_or(now, |last| last.max(now)));
    }

    fn invalidate(&mut self, scheduler: &mut TxScheduler) {
        self.early = None;
        self.owner.invalidate(scheduler);
    }

    fn rx(
        &mut self,
        frame: Observed<CanFrame>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Option<Notice>, Failure> {
        self.check_artifact(scheduler)?;
        let event = match self.owner.receive(&frame, scheduler, now) {
            Ok(event) => event,
            Err(error) => {
                self.invalidate(scheduler);
                return Err(Failure::lifecycle(self.id, error));
            }
        };
        self.check_artifact(scheduler)?;
        let notice = event.map(|event| Notice {
            endpoint: self.id,
            outcome: event.into(),
            frame,
        });
        if self.owner.state() == State::RecoveryRequired {
            self.early = None;
        }
        Ok(notice)
    }
}

/// Session-scoped routing table. The caller owns the immutable input
/// artifacts, the scheduler and the physical route reservation. There is
/// deliberately no route removal API. A new session generation on the same
/// reserved route is only possible through [`CanHost::renew`] after the old
/// owner was invalidated and the route stayed quiet for a response budget.
/// Explicitly invalidate this host before dropping it.
#[derive(Default)]
pub struct CanHost<'a> {
    slots: Vec<Slot<'a>>,
}

impl<'a> CanHost<'a> {
    #[must_use]
    pub const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    /// Register a fresh calibration owner. Since scheduler TX requests name
    /// only a channel, IDs on that channel are reserved across all sources,
    /// including the response ID. RX still matches the exact source.
    pub fn register(
        &mut self,
        route: CanEndpoint,
        artifact: &'a [u8],
        definitions: Definitions,
        config: calibration::Config<'a>,
        timeouts: Timeouts,
    ) -> Result<(), Failure> {
        self.register_inner(route, artifact, None, definitions, config, timeouts)
    }

    /// Registers project-backed bytes whose validity is checked at each
    /// host boundary. The owner must wake/tick the host after revocation.
    pub fn register_guarded(
        &mut self,
        route: CanEndpoint,
        artifact: GuardedArtifact<'a>,
        definitions: Definitions,
        config: calibration::Config<'a>,
        timeouts: Timeouts,
    ) -> Result<(), Failure> {
        self.register_inner(
            route,
            artifact.bytes,
            Some(artifact.validity),
            definitions,
            config,
            timeouts,
        )
    }

    fn register_inner(
        &mut self,
        route: CanEndpoint,
        artifact: &'a [u8],
        validity: Option<ArtifactValidity>,
        definitions: Definitions,
        config: calibration::Config<'a>,
        timeouts: Timeouts,
    ) -> Result<(), Failure> {
        let id = config.endpoint;
        if validity.as_ref().is_some_and(|token| !token.is_current()) {
            return Err(Failure::at(id, Error::ArtifactChanged));
        }
        if self.slots.len() == MAX_SESSIONS {
            return Err(Failure::at(id, Error::Capacity));
        }
        for slot in &self.slots {
            if slot.id == id {
                return Err(Failure::at(id, Error::DuplicateEndpoint));
            }
            let a = slot.route.config();
            let b = route.config();
            if a.channel == b.channel
                && (a.request_id == b.request_id
                    || a.request_id == b.response_id
                    || a.response_id == b.request_id
                    || a.response_id == b.response_id)
            {
                return Err(Failure::at(id, Error::RouteConflict { endpoint: slot.id }));
            }
        }
        self.slots
            .try_reserve(1)
            .map_err(|_| Failure::at(id, Error::Capacity))?;
        let owner = CanCalibration::new(route, artifact, definitions, config, timeouts)
            .map_err(|error| Failure::lifecycle(id, error))?;
        if validity.as_ref().is_some_and(|token| !token.is_current()) {
            return Err(Failure::at(id, Error::ArtifactChanged));
        }
        self.slots.push(Slot {
            id,
            route,
            owner,
            validity,
            timeouts,
            last_wire: None,
            early: None,
        });
        Ok(())
    }

    /// Fence and permanently invalidate one owner, withdrawing its queued
    /// work. Other owners and route reservations are unaffected.
    pub fn invalidate_endpoint(
        &mut self,
        endpoint: u64,
        scheduler: &mut TxScheduler,
    ) -> Result<(), Failure> {
        self.slot(endpoint)?.invalidate(scheduler);
        Ok(())
    }

    /// Replace an invalidated owner with a fresh one on the identical route
    /// reservation, for an explicit or opted-in new session generation.
    /// Requires one full response budget without routed traffic since the
    /// last dispatch or response, so a late reply of the old generation
    /// cannot be correlated with the new one. No pending command, write,
    /// DAQ layout or consent of the old owner is carried over.
    pub fn renew(
        &mut self,
        route: CanEndpoint,
        artifact: &'a [u8],
        definitions: Definitions,
        config: calibration::Config<'a>,
        timeouts: Timeouts,
        now: Duration,
    ) -> Result<(), Failure> {
        self.renew_inner(route, artifact, None, definitions, config, timeouts, now)
    }

    /// Guarded variant of [`Self::renew`]; a revoked artifact is refused.
    #[allow(
        clippy::too_many_arguments,
        reason = "Mirrors register_guarded plus time"
    )]
    pub fn renew_guarded(
        &mut self,
        route: CanEndpoint,
        artifact: GuardedArtifact<'a>,
        definitions: Definitions,
        config: calibration::Config<'a>,
        timeouts: Timeouts,
        now: Duration,
    ) -> Result<(), Failure> {
        self.renew_inner(
            route,
            artifact.bytes,
            Some(artifact.validity),
            definitions,
            config,
            timeouts,
            now,
        )
    }

    #[allow(clippy::too_many_arguments, reason = "Shared renewal path")]
    fn renew_inner(
        &mut self,
        route: CanEndpoint,
        artifact: &'a [u8],
        validity: Option<ArtifactValidity>,
        definitions: Definitions,
        config: calibration::Config<'a>,
        timeouts: Timeouts,
        now: Duration,
    ) -> Result<(), Failure> {
        let id = config.endpoint;
        let slot = self.slot(id)?;
        if slot.route != route {
            return Err(Failure::at(id, Error::RenewalMismatch));
        }
        if slot.owner.state() != State::RecoveryRequired || slot.owner.phase() != Phase::Idle {
            return Err(Failure::at(id, Error::NotRecovering));
        }
        if let Some(last) = slot.last_wire {
            let quiet = slot.timeouts.response.max(timeouts.response);
            let until = last.checked_add(quiet).ok_or(Failure::lifecycle(
                id,
                can_lifecycle::Error::DeadlineOverflow,
            ))?;
            if now < until {
                return Err(Failure::at(id, Error::RouteNotQuiet { until }));
            }
        }
        if validity.as_ref().is_some_and(|token| !token.is_current()) {
            return Err(Failure::at(id, Error::ArtifactChanged));
        }
        let owner = CanCalibration::new(route, artifact, definitions, config, timeouts)
            .map_err(|error| Failure::lifecycle(id, error))?;
        if validity.as_ref().is_some_and(|token| !token.is_current()) {
            return Err(Failure::at(id, Error::ArtifactChanged));
        }
        slot.owner = owner;
        slot.validity = validity;
        slot.timeouts = timeouts;
        slot.early = None;
        Ok(())
    }

    fn slot(&mut self, endpoint: u64) -> Result<&mut Slot<'a>, Failure> {
        self.slots
            .iter_mut()
            .find(|slot| slot.id == endpoint)
            .ok_or_else(|| Failure::at(endpoint, Error::UnknownEndpoint))
    }

    #[must_use]
    pub fn view(&self, endpoint: u64) -> Option<SessionView> {
        let slot = self.slots.iter().find(|slot| slot.id == endpoint)?;
        Some(SessionView {
            endpoint,
            state: slot.owner.state(),
            phase: slot.owner.phase(),
            pending: slot.owner.pending_command(),
            compatibility: slot.owner.compatibility(),
            artifact_current: slot.artifact_current(),
            deadline: slot.owner.deadline(),
        })
    }

    /// Retrieve the exact acknowledged layout before starting acquisition.
    /// This is not a reusable permission or an ECU recovery guarantee.
    #[must_use]
    pub fn configured_dynamic_daq(&self, endpoint: u64) -> Option<super::dynamic_daq::Layout> {
        let slot = self
            .slots
            .iter()
            .find(|slot| slot.id == endpoint && slot.artifact_current())?;
        slot.owner.dynamic_layout()
    }

    /// The endpoint whose dispatched request awaits this adapter report.
    #[must_use]
    pub fn awaiting(&self, request: RequestId) -> Option<u64> {
        self.slots
            .iter()
            .find(|slot| slot.owner.awaiting_report() == Some(request))
            .map(|slot| slot.id)
    }

    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        self.slots
            .iter()
            .filter_map(|slot| slot.owner.deadline())
            .min()
    }

    pub fn submit(
        &mut self,
        operation: Operation<'_>,
        context: TxContext,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<JobId, Failure> {
        let slot = self.slot(context.endpoint)?;
        slot.check_artifact(scheduler)?;
        let result = slot.owner.submit(operation, context, scheduler, auth, now);
        slot.check_artifact(scheduler)?;
        if slot.owner.state() == State::RecoveryRequired {
            slot.early = None;
        }
        result.map_err(|error| Failure::lifecycle(slot.id, error))
    }

    /// Apply a live context change even while no CTO is outstanding.
    pub fn update_context(
        &mut self,
        context: TxContext,
        scheduler: &mut TxScheduler,
    ) -> Result<(), Failure> {
        let slot = self.slot(context.endpoint)?;
        slot.check_artifact(scheduler)?;
        if let Err(error) = slot.owner.update_context(context, scheduler) {
            slot.invalidate(scheduler);
            return Err(Failure::lifecycle(slot.id, error));
        }
        Ok(())
    }

    pub fn acknowledge_mismatch(&mut self, endpoint: u64) -> Result<(), Failure> {
        let slot = self.slot(endpoint)?;
        slot.require_artifact()?;
        slot.owner
            .acknowledge_mismatch()
            .map_err(|error| Failure::lifecycle(endpoint, error))
    }

    pub fn discard_write(&mut self, endpoint: u64) -> Result<(), Failure> {
        self.slot(endpoint)?
            .owner
            .discard_write()
            .map_err(|error| Failure::lifecycle(endpoint, error))
    }

    /// Route all original scheduler requests, including normal send jobs.
    /// A rejected request MUST NOT fall back to the ordinary TX path.
    /// A foreign job using a reserved ID is withdrawn as a whole.
    pub fn dispatch(
        &mut self,
        request: &TxRequest,
        context_for: impl FnOnce(u64) -> Option<TxContext>,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<Dispatch, Failure> {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.owner.job() == Some(request.job))
        {
            slot.check_artifact(scheduler)?;
            let Some(context) = context_for(slot.id) else {
                slot.invalidate(scheduler);
                return Err(Failure::at(slot.id, Error::MissingContext));
            };
            return match slot
                .owner
                .authorize_dispatch(request, context, scheduler, auth, now)
            {
                Ok(true) => {
                    slot.touch(now);
                    slot.check_artifact(scheduler)?;
                    Ok(Dispatch::Xcp { endpoint: slot.id })
                }
                Ok(false) => {
                    slot.invalidate(scheduler);
                    Err(Failure::at(slot.id, Error::ReservedRoute))
                }
                Err(error) => {
                    slot.invalidate(scheduler);
                    Err(Failure::lifecycle(slot.id, error))
                }
            };
        }
        if let Some(slot) = self.slots.iter().find(|slot| {
            let cfg = slot.route.config();
            cfg.channel == request.channel
                && (cfg.request_id == request.frame.id() || cfg.response_id == request.frame.id())
        }) {
            scheduler.withdraw_job(request.job);
            return Err(Failure::at(slot.id, Error::ReservedRoute));
        }
        Ok(Dispatch::Unrelated)
    }

    /// Route an RX observation. One early terminal packet after the dispatch
    /// permit is buffered until successful confirmation. The caller must
    /// establish a clean route before dispatch and preserve capture order;
    /// XCP CAN has no transaction ID to distinguish a stale wire response.
    pub fn receive(
        &mut self,
        frame: Observed<CanFrame>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Receive, Failure> {
        let Some(slot) = self.slots.iter_mut().find(|slot| {
            let cfg = slot.route.config();
            frame.id.source == cfg.source
                && frame.channel == cfg.channel
                && frame.direction == EventDirection::Rx
                && frame.value.id() == cfg.response_id
        }) else {
            return Ok(Receive::Unrelated);
        };
        slot.touch(now);
        slot.check_artifact(scheduler)?;
        if let Err(error) = slot.owner.tick(scheduler, now) {
            slot.invalidate(scheduler);
            return Err(Failure::lifecycle(slot.id, error));
        }
        let packet = match slot.route.receive(&frame, slot.owner.state()) {
            Ok(Some(packet)) => packet,
            Ok(None) => return Ok(Receive::Unrelated),
            Err(error) => {
                slot.invalidate(scheduler);
                return Err(Failure::lifecycle(
                    slot.id,
                    can_lifecycle::Error::Framing(error),
                ));
            }
        };
        if packet[0] >= 0xfe && slot.owner.phase() == Phase::AwaitingConfirmation {
            if slot.early.is_some() {
                slot.invalidate(scheduler);
                return Err(Failure::at(slot.id, Error::DuplicateTerminal));
            }
            slot.early = Some(frame);
            return Ok(Receive::Buffered { endpoint: slot.id });
        }
        Ok(slot
            .rx(frame, scheduler, now)?
            .map_or(Receive::Unrelated, Receive::Event))
    }

    /// A successful adapter report releases at most one buffered response.
    /// The original observation, not the report time, is retained in Notice.
    pub fn confirm(
        &mut self,
        request: RequestId,
        scheduler: &mut TxScheduler,
        now: Duration,
        at: Duration,
        origin: TimestampOrigin,
    ) -> Result<Report, Failure> {
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.owner.awaiting_report() == Some(request))
        else {
            return Ok(Report::Unrelated);
        };
        slot.touch(now);
        slot.check_artifact(scheduler)?;
        match slot.owner.confirm(request, scheduler, now, at, origin) {
            Ok(true) => {}
            Ok(false) => {
                slot.invalidate(scheduler);
                return Err(Failure::at(slot.id, Error::ReservedRoute));
            }
            Err(error) => {
                slot.invalidate(scheduler);
                return Err(Failure::lifecycle(slot.id, error));
            }
        }
        let response = if let Some(frame) = slot.early.take() {
            slot.rx(frame, scheduler, now)?
        } else {
            None
        };
        slot.check_artifact(scheduler)?;
        Ok(Report::Confirmed {
            endpoint: slot.id,
            response,
        })
    }

    /// Route a negative adapter report. Buffered RX never establishes
    /// success if the send report failed.
    pub fn adapter_failed(
        &mut self,
        request: RequestId,
        failure: TxFailure,
        scheduler: &mut TxScheduler,
    ) -> Result<bool, Failure> {
        let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.owner.awaiting_report() == Some(request))
        else {
            return Ok(false);
        };
        slot.check_artifact(scheduler)?;
        let result = slot.owner.adapter_failed(request, failure, scheduler);
        slot.invalidate(scheduler);
        result.map_err(|error| Failure::lifecycle(slot.id, error))
    }

    /// Drive every owner even without incoming traffic. One failure does
    /// not suppress the other owners' deadlines. At most MAX_SESSIONS
    /// failures are returned, and a failed owner is not reported repeatedly.
    pub fn tick(&mut self, scheduler: &mut TxScheduler, now: Duration) -> Vec<Failure> {
        let mut failures = Vec::new();
        for slot in &mut self.slots {
            if slot.owner.state() == State::RecoveryRequired {
                continue;
            }
            if let Err(error) = slot.check_artifact(scheduler) {
                failures.push(error);
                continue;
            }
            if let Err(error) = slot.owner.tick(scheduler, now) {
                slot.invalidate(scheduler);
                failures.push(Failure::lifecycle(slot.id, error));
            }
        }
        failures
    }

    /// On loss of any part of a captured source's sequence, invalidate
    /// all owners routed through that source, retaining route reservations.
    pub fn invalidate_source(&mut self, source: SourceId, scheduler: &mut TxScheduler) {
        for slot in &mut self.slots {
            if slot.route.config().source == source {
                slot.invalidate(scheduler);
            }
        }
    }

    /// On capture stop, adapter disposal or unknown-source loss.
    pub fn invalidate_all(&mut self, scheduler: &mut TxScheduler) {
        for slot in &mut self.slots {
            slot.invalidate(scheduler);
        }
    }
}
