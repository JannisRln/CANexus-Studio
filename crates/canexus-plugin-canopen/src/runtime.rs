//! Measurement-bound passive CANopen adapter for the shared plugin host.
//!
//! The owner supplies a full source feed, an elapsed measurement clock and a
//! synchronous bounded sink. No driver, scheduler, queue or grant is owned here.

use std::{convert::Infallible, time::Duration};

use canexus_core::{
    app_service::SessionHandle,
    can::CanFrame,
    event::Observed,
    plugin_host::{
        capture::{Batch, Delivery},
        Capabilities, Context, Fault, Kind, Manifest, Runtime, CONTRACT_VERSION,
    },
    protocol_plugin::ProtocolPlugin,
    session::SubscriptionId,
};

use crate::{
    canopen::{Message, NetworkMonitor, ObserveError},
    plugin::{Canopen, CanopenConfig},
};

/// Read-only capabilities for the common functional plugin host.
pub const MANIFEST: Manifest<'static> = Manifest {
    id: Canopen::MANIFEST.id,
    version: Canopen::MANIFEST.version,
    contract_version: CONTRACT_VERSION,
    kind: Kind::Protocol,
    capabilities: Capabilities {
        discover_capture: false,
        read_capture_health: false,
        receive_capture: true,
    },
    actions: &[],
};

/// Typed worker-side notifications, retaining the original observation identity.
/// Sinks must not block or retain borrowed data; any retained history is bounded
/// by the owner. Raw routed observations also permit existing PDO/SDO decoders
/// to consume the same frame without a second capture subscription.
pub enum Notice<'a> {
    Observation {
        event: &'a Observed<CanFrame>,
        elapsed: Duration,
        decoded: Result<Option<Message>, ObserveError>,
        network: &'a NetworkMonitor,
    },
    Loss {
        through: u64,
    },
    Closed,
}

/// A continuity or lifecycle violation, distinct from malformed wire data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeedError {
    Closed,
    WrongSession,
    WrongSource,
    WrongTransport,
    WrongSubscription,
    InvalidLoss,
    RegressingSequence,
    ClockRegression,
}

/// One passive network instance, independent of other channels and measurements.
/// The host invokes it once per immutable batch; frame processing is statically
/// dispatched. The owner must close it when the feed is detached or revoked.
pub struct Live<C, F> {
    session: SessionHandle,
    config: CanopenConfig,
    network: NetworkMonitor,
    clock: C,
    emit: F,
    subscription: Option<SubscriptionId>,
    sequence: Option<u64>,
    fence: Option<u64>,
    dropped: u64,
    last_time: Option<Duration>,
    closed: bool,
}

impl<C, F> Live<C, F>
where
    C: FnMut() -> Duration + Send,
    F: for<'a> FnMut(Notice<'a>) + Send,
{
    /// Constructs fresh local protocol state for an exact measurement route.
    /// The clock must follow a single monotonic measurement timeline.
    pub fn new(session: SessionHandle, config: CanopenConfig, clock: C, emit: F) -> Self {
        let network = Canopen::create(config).unwrap_or_else(|never: Infallible| match never {});
        Self {
            session,
            config,
            network,
            clock,
            emit,
            subscription: None,
            sequence: None,
            fence: None,
            dropped: 0,
            last_time: None,
            closed: false,
        }
    }

    /// Accesses the current network inventory on the owner worker.
    pub fn network(&self) -> &NetworkMonitor {
        &self.network
    }

    /// Reports an inclusive source sequence watermark for known upstream loss.
    /// Already queued older frames cannot make stale heartbeat evidence fresh.
    pub fn note_loss_through(&mut self, sequence: u64) {
        if self.closed || self.fence.is_some_and(|last| sequence <= last) {
            return;
        }
        self.fence = Some(sequence);
        self.network.note_loss_through(sequence);
        (self.emit)(Notice::Loss { through: sequence });
    }

    /// Processes borrowed data or permanently closes on a feed violation.
    pub fn consume(&mut self, delivery: Delivery<'_>) -> Result<(), FeedError> {
        let result = self.consume_inner(delivery);
        if result.is_err() {
            self.close();
        }
        result
    }

    fn consume_inner(&mut self, delivery: Delivery<'_>) -> Result<(), FeedError> {
        if self.closed {
            return Err(FeedError::Closed);
        }
        if delivery.session != self.session {
            return Err(FeedError::WrongSession);
        }
        if delivery.source != self.config.source || delivery.status.source != self.config.source {
            return Err(FeedError::WrongSource);
        }
        let Batch::Can(events) = delivery.batch else {
            return Err(FeedError::WrongTransport);
        };
        let id = delivery.status.id;
        if self.subscription.is_some_and(|bound| bound != id) {
            return Err(FeedError::WrongSubscription);
        }
        let stats = delivery.status.delivery;
        if stats.dropped_events < self.dropped {
            return Err(FeedError::InvalidLoss);
        }
        let loss = if stats.dropped_events > self.dropped {
            let loss = stats.last_loss.ok_or(FeedError::InvalidLoss)?;
            if loss.source != self.config.source || loss.first_sequence > loss.last_sequence {
                return Err(FeedError::InvalidLoss);
            }
            Some(loss.last_sequence)
        } else {
            None
        };
        let fence = match (self.fence, loss) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        // Validate the entire batch before publishing any observations.
        let mut previous = self.sequence;
        for event in events {
            if event.id.source != self.config.source {
                return Err(FeedError::WrongSource);
            }
            let sequence = event.id.sequence;
            if previous.is_some_and(|last| sequence <= last) {
                return Err(FeedError::RegressingSequence);
            }
            previous = Some(sequence);
        }
        let now = (self.clock)();
        if self.last_time.is_some_and(|last| now < last) {
            return Err(FeedError::ClockRegression);
        }

        self.subscription = Some(id);
        self.dropped = stats.dropped_events;
        self.last_time = Some(now);
        if let Some(loss) = loss {
            self.note_loss_through(loss);
        }
        for event in events {
            let sequence = event.id.sequence;
            let previous = match (self.sequence, self.fence) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            self.sequence = Some(sequence);
            if fence.is_some_and(|last| sequence <= last) {
                continue;
            }
            if previous.is_some_and(|last| sequence > last.saturating_add(1)) {
                self.note_loss_through(sequence - 1);
            }
            if event.channel != self.config.channel {
                continue;
            }
            let decoded = self.network.observe(event, now);
            (self.emit)(Notice::Observation {
                event,
                elapsed: now,
                decoded,
                network: &self.network,
            });
        }
        Ok(())
    }

    /// Discards all measurement-local evidence and permanently fences the sink.
    pub fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.network = NetworkMonitor::new(self.config.source, self.config.channel);
            (self.emit)(Notice::Closed);
        }
    }
}

impl<C, F> Runtime for Live<C, F>
where
    C: FnMut() -> Duration + Send,
    F: for<'a> FnMut(Notice<'a>) + Send,
{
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
        self.consume(delivery).map_err(|error| {
            Fault(match error {
                FeedError::Closed => 2,
                FeedError::WrongSession => 3,
                FeedError::WrongSource => 4,
                FeedError::WrongTransport => 5,
                FeedError::WrongSubscription => 6,
                FeedError::InvalidLoss => 7,
                FeedError::RegressingSequence => 8,
                FeedError::ClockRegression => 9,
            })
        })
    }

    fn shutdown(&mut self) -> Result<(), Fault> {
        self.close();
        Ok(())
    }
}
