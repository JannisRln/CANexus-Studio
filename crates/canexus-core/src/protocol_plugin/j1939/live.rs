//! Owner-worker adapter for the authorized plugin host's typed CAN feed.
//!
//! The application owner chooses one session and route, grants capture access
//! through the existing service and destroys this runtime at session close.
//! No subscription, device, scheduler or TX permission is created here.

use super::{Config, Error, Message, Monitor, Outcome, J1939};
use crate::{
    app_service::SessionHandle,
    plugin_host::{
        capture::{Batch, Delivery},
        Capabilities, Context, Fault, Kind, Manifest, Runtime, CONTRACT_VERSION,
    },
    protocol_plugin::ProtocolPlugin,
    time::EventTimestamp,
};
use std::time::Duration;

/// Discovery metadata for the existing functional plugin host.
pub const MANIFEST: Manifest<'static> = Manifest {
    id: J1939::MANIFEST.id,
    version: J1939::MANIFEST.version,
    contract_version: CONTRACT_VERSION,
    kind: Kind::Protocol,
    capabilities: Capabilities {
        discover_capture: false,
        read_capture_health: false,
        receive_capture: true,
    },
    actions: &[],
};

/// Per-delivery counters, not a retained message queue.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub selected: usize,
    pub messages: usize,
    pub malformed: usize,
    /// Queue loss watermark may fence already queued earlier observations.
    pub fenced: usize,
    /// Newly reported subscriber losses, not a claim about producer loss.
    pub dropped: u64,
    /// Unexplained source-sequence gaps are conservatively fenced.
    pub gaps: usize,
}

/// Delivery continuity failures requiring owner intervention.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeedError {
    WrongSession,
    WrongSource,
    WrongTransport,
    InvalidLoss,
    RegressingSequence,
    ClockDiscontinuity,
}

/// One synchronous, worker-owned sink. It must not block capture producers or
/// retain borrowed message bytes. UI consumers should publish bounded state.
pub trait Sink: Send {
    /// Called only with complete messages on the explicitly selected route.
    fn message(&mut self, _message: &Message<'_>) {}

    /// Called after the monitor has updated the inventory for this message.
    /// Existing sinks can continue implementing only `message`.
    fn observed(&mut self, message: &Message<'_>, _monitor: &Monitor) {
        self.message(message);
    }

    /// Called at the loss fence before any subsequent observation is delivered.
    fn loss(&mut self, _sequence: u64) {}

    /// Called for a malformed route observation that could not be decoded.
    fn malformed(&mut self, _sequence: u64) {}

    /// Called once per accepted delivery, after all diagnostic state updates.
    fn batch(&mut self, _monitor: &Monitor, _report: Report) {}

    /// Called on explicit owner close after prior evidence is invalidated.
    fn closed(&mut self, _monitor: &Monitor) {}
}

/// Session-bound bridge; one runtime per configured route and capture epoch.
pub struct Live<S> {
    session: SessionHandle,
    config: Config,
    monitor: Monitor,
    sink: S,
    first: Option<EventTimestamp>,
    sequence: Option<u64>,
    dropped: u64,
    fence: Option<u64>,
}

impl<S: Sink> Live<S> {
    /// Constructs local state only. The host owner must attach the authorized
    /// CAN subscription separately, then call poll_capture on its worker.
    pub fn new(session: SessionHandle, config: Config, sink: S) -> Result<Self, Error> {
        Ok(Self {
            session,
            config,
            monitor: J1939::create(config)?,
            sink,
            first: None,
            sequence: None,
            dropped: 0,
            fence: None,
        })
    }

    /// Accesses the retained diagnostic/network inventory for owner snapshots.
    pub fn monitor(&self) -> &Monitor {
        &self.monitor
    }

    fn elapsed(&mut self, timestamp: EventTimestamp) -> Result<Duration, FeedError> {
        let first = *self.first.get_or_insert(timestamp);
        let ticks = timestamp
            .delta_ticks(first)
            .and_then(|ticks| u128::try_from(ticks).ok())
            .ok_or(FeedError::ClockDiscontinuity)?;
        let nanos = ticks * u128::from(first.resolution.numerator_ns())
            / u128::from(first.resolution.denominator());
        let seconds =
            u64::try_from(nanos / 1_000_000_000).map_err(|_| FeedError::ClockDiscontinuity)?;
        Ok(Duration::new(seconds, (nanos % 1_000_000_000) as u32))
    }

    /// Explicit owner-side loss notification, including producer loss if
    /// the owner has a qualified source sequence watermark.
    pub fn note_loss_through(&mut self, sequence: u64) {
        self.fence = Some(self.fence.map_or(sequence, |last| last.max(sequence)));
        self.monitor.note_loss_through(sequence);
        self.sink.loss(sequence);
    }

    fn invalidate(&mut self) {
        self.monitor.note_loss_through(self.sequence.unwrap_or(0));
    }

    /// Processes borrowed batches, preserving route and generation fences.
    /// On loss, queued events at/before the latest lost sequence are discarded
    /// rather than letting an older partial message cross the loss boundary.
    pub fn consume(&mut self, delivery: Delivery<'_>) -> Result<Report, FeedError> {
        let result = self.consume_inner(delivery);
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    fn consume_inner(&mut self, delivery: Delivery<'_>) -> Result<Report, FeedError> {
        if delivery.session != self.session {
            return Err(FeedError::WrongSession);
        }
        if delivery.source != self.config.source || delivery.status.source != self.config.source {
            return Err(FeedError::WrongSource);
        }
        let Batch::Can(events) = delivery.batch else {
            return Err(FeedError::WrongTransport);
        };
        let mut report = Report::default();
        let stats = delivery.status.delivery;
        if stats.dropped_events < self.dropped {
            return Err(FeedError::InvalidLoss);
        }
        if stats.dropped_events > self.dropped {
            let loss = stats.last_loss.ok_or(FeedError::InvalidLoss)?;
            if loss.source != self.config.source || loss.first_sequence > loss.last_sequence {
                return Err(FeedError::InvalidLoss);
            }
            report.dropped = stats.dropped_events - self.dropped;
            self.dropped = stats.dropped_events;
            self.note_loss_through(loss.last_sequence);
        }
        for event in events {
            if event.id.source != self.config.source {
                return Err(FeedError::WrongSource);
            }
            let sequence = event.id.sequence;
            if self.fence.is_some_and(|last| sequence <= last) {
                report.fenced += 1;
                continue;
            }
            // This feed contains all channels of the source; unlike the
            // route-local monitor, it can conservatively detect source gaps.
            let previous = match (self.sequence, self.fence) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            if previous.is_some_and(|last| sequence <= last) {
                return Err(FeedError::RegressingSequence);
            }
            if previous.is_some_and(|last| sequence > last.saturating_add(1)) {
                report.gaps += 1;
                self.note_loss_through(sequence - 1);
            }
            self.sequence = Some(sequence);
            if event.channel != self.config.channel {
                continue;
            }
            report.selected += 1;
            let now = self.elapsed(event.timestamp)?;
            match self.monitor.observe(event, now) {
                Ok(Outcome::Message(message)) => {
                    report.messages += 1;
                    self.sink.observed(&message, &self.monitor);
                }
                Ok(Outcome::Ignored | Outcome::Pending) => {}
                Err(Error::NonMonotonicTime) => return Err(FeedError::ClockDiscontinuity),
                Err(Error::StaleObservation) => return Err(FeedError::RegressingSequence),
                Err(_) => {
                    report.malformed += 1;
                    self.sink.malformed(sequence);
                }
            }
        }
        self.sink.batch(&self.monitor, report);
        Ok(report)
    }
}

impl<S: Sink> Runtime for Live<S> {
    fn invoke(
        &mut self,
        _: &str,
        _: &[u8],
        _: &mut [u8],
        _: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        Err(Fault(1))
    }

    fn on_capture(&mut self, delivery: Delivery<'_>) -> Result<(), Fault> {
        self.consume(delivery).map(|_| ()).map_err(|error| {
            Fault(match error {
                FeedError::WrongSession => 2,
                FeedError::WrongSource => 3,
                FeedError::WrongTransport => 4,
                FeedError::InvalidLoss => 5,
                FeedError::RegressingSequence => 6,
                FeedError::ClockDiscontinuity => 7,
            })
        })
    }

    fn shutdown(&mut self) -> Result<(), Fault> {
        self.invalidate();
        self.sink.closed(&self.monitor);
        Ok(())
    }
}
