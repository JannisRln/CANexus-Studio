//! Read-only, generation-fenced ISO-TP monitoring of typed CAN capture batches.
//!
//! The owner supplies a full ordered source stream, monotonic capture-relative
//! time and out-of-band loss notifications. No queue, driver or transmit
//! capability is owned here. Completed payloads borrow preallocated storage.

use std::{collections::HashMap, time::Duration};

use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    plugin_host::capture::{Batch, Delivery},
    protocol_plugin::{Error as HostError, OpenError, ProtocolPlugin},
    session::{CaptureBatch, Generation, SubscriptionId},
    time::EventTimestamp,
    SourceId,
};

use crate::{
    plugin::{
        Config, Error as PluginError, Instance, Isotp, Mode, Observation, Route, MAX_PAYLOAD,
    },
    Addressing, Outcome, Progress, ReceiveError,
};

/// Hard stream count per source. The owner additionally selects a byte budget.
pub const MAX_STREAMS: usize = 128;

/// Stable index into the configured stream list for one monitor lifetime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamId(pub usize);

/// Explicitly configured stream; normal and prefixed addressing cannot overlap.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StreamConfig {
    pub channel: ChannelId,
    pub direction: EventDirection,
    pub id: CanId,
    pub addressing: Addressing,
    pub capacity: usize,
    /// Maximum idle interval between message data frames, inclusive.
    pub timeout: Duration,
}

/// Raw frame reference retaining the capture generation and timestamp.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Provenance {
    pub generation: Generation,
    pub id: RawEventId,
    pub timestamp: EventTimestamp,
}

impl Provenance {
    fn new(generation: Generation, event: &Observed<CanFrame>) -> Self {
        Self {
            generation,
            id: event.id,
            timestamp: event.timestamp,
        }
    }
}

/// Why an incomplete message was discarded before processing more data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResetReason {
    /// Explicit capture/consumer loss reported by the owner.
    CaptureLoss,
    /// A source-local sequence was skipped.
    SequenceGap {
        previous: u64,
        next: u64,
    },
    Timeout,
    /// Owner requested stop or detach.
    Stopped,
}

/// Borrowed monitor output. No completed message is retained by the monitor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Notice<'a> {
    Reset {
        stream: StreamId,
        first: Provenance,
        progress: Progress,
        reason: ResetReason,
    },
    Frame {
        stream: StreamId,
        current: Provenance,
        /// Message start for data outcomes; absent for FC and parse errors.
        first: Option<Provenance>,
        result: Result<Outcome<'a>, ReceiveError>,
    },
}

/// Setup, routing or ordering failures. Wire errors are per-stream notices.
#[derive(Debug, Eq, PartialEq)]
pub enum Error {
    InvalidLimits,
    PayloadBudget,
    AmbiguousStream,
    Registry(HostError),
    Open(OpenError<PluginError>),
    WrongGeneration,
    WrongSource,
    WrongTransport,
    WrongSubscription,
    LossCounterRegressed,
    InvalidLossWatermark,
    NonMonotonicTime,
    StaleObservation,
    UnexpectedPluginOutcome,
    Closed,
}

type Key = (ChannelId, EventDirection, CanId, Option<u8>);

fn prefix(addressing: Addressing) -> Option<u8> {
    match addressing {
        Addressing::Normal => None,
        Addressing::Prefix(value) => Some(value),
    }
}

struct Stream {
    instance: Instance,
    config: StreamConfig,
    first: Option<Provenance>,
    last_data: Duration,
}

/// One passive monitor for one source and capture generation.
///
/// Stream lookup uses the complete typed CAN identifier, channel, direction
/// and configured address byte. Only explicitly configured traffic is decoded.
/// The source sequence is checked before filtering so interleaved unrelated
/// frames do not create false discontinuities. Do not feed prefiltered input.
/// Each stream holds typed local state directly; the enclosing runtime owns
/// its lifecycle. No registry lookup or downcast occurs in the frame path.
/// Independent sources use independent monitors; no state crosses generations.
pub struct Monitor {
    generation: Generation,
    source: SourceId,
    streams: Vec<Stream>,
    index: HashMap<Key, usize>,
    /// What further streams may still allocate for payloads.
    unused_budget: usize,
    last_sequence: Option<u64>,
    last_time: Option<Duration>,
    subscription: Option<(SubscriptionId, u64)>,
    loss_through: Option<u64>,
    closed: bool,
}

impl Monitor {
    /// Allocates bounded receiver storage once, rejecting ambiguous routes.
    /// The budget covers the sum of configured payload buffers; the stream
    /// count separately bounds stream and routing metadata.
    pub fn new(
        generation: Generation,
        source: SourceId,
        configs: &[StreamConfig],
        payload_budget: usize,
    ) -> Result<Self, Error> {
        if configs.is_empty() || configs.len() > MAX_STREAMS || payload_budget == 0 {
            return Err(Error::InvalidLimits);
        }
        let mut monitor = Self {
            generation,
            source,
            streams: Vec::with_capacity(configs.len()),
            index: HashMap::with_capacity(configs.len()),
            unused_budget: payload_budget,
            last_sequence: None,
            last_time: None,
            subscription: None,
            loss_through: None,
            closed: false,
        };
        for config in configs {
            monitor.add(*config)?;
        }
        Ok(monitor)
    }

    /// Starts to follow one more stream from the next frame on, for owners
    /// that learn the identifiers from the traffic. The limits of
    /// [`Self::new`] hold for all streams together; an error changes nothing.
    pub fn add(&mut self, config: StreamConfig) -> Result<StreamId, Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if self.streams.len() == MAX_STREAMS
            || config.capacity == 0
            || config.capacity > MAX_PAYLOAD
            || config.timeout.is_zero()
        {
            return Err(Error::InvalidLimits);
        }
        let unused_budget = self
            .unused_budget
            .checked_sub(config.capacity)
            .ok_or(Error::PayloadBudget)?;
        if self.streams.iter().any(|Stream { config: other, .. }| {
            other.channel == config.channel
                && other.direction == config.direction
                && other.id == config.id
                && (other.addressing == config.addressing
                    || other.addressing == Addressing::Normal
                    || config.addressing == Addressing::Normal)
        }) {
            return Err(Error::AmbiguousStream);
        }
        let instance = Isotp::create(Config {
            route: Route {
                source: self.source,
                channel: config.channel,
                direction: config.direction,
            },
            mode: Mode::Passive {
                id: config.id,
                addressing: config.addressing,
                capacity: config.capacity,
            },
        })
        .map_err(|error| Error::Open(OpenError::Factory(error)))?;
        let i = self.streams.len();
        self.streams.push(Stream {
            instance,
            config,
            first: None,
            last_data: Duration::ZERO,
        });
        self.index.insert(
            (
                config.channel,
                config.direction,
                config.id,
                prefix(config.addressing),
            ),
            i,
        );
        self.unused_budget = unused_budget;
        Ok(StreamId(i))
    }

    /// Whether a stream with normal addressing has this identifier.
    #[must_use]
    pub fn follows(&self, channel: ChannelId, direction: EventDirection, id: CanId) -> bool {
        self.index.contains_key(&(channel, direction, id, None))
    }

    fn check(&self, generation: Generation, now: Duration) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if generation != self.generation {
            return Err(Error::WrongGeneration);
        }
        if self.last_time.is_some_and(|last| now < last) {
            return Err(Error::NonMonotonicTime);
        }
        Ok(())
    }

    fn reset_stream(&mut self, i: usize, reason: ResetReason, emit: &mut impl FnMut(Notice<'_>)) {
        let stream = &mut self.streams[i];
        let progress = stream.instance.abort_gap();
        if let (Some(first), Some(progress)) = (stream.first.take(), progress) {
            emit(Notice::Reset {
                stream: StreamId(i),
                first,
                progress,
                reason,
            });
        }
    }

    fn reset_all(&mut self, reason: ResetReason, emit: &mut impl FnMut(Notice<'_>)) {
        for i in 0..self.streams.len() {
            self.reset_stream(i, reason, emit);
        }
    }

    fn expire_stream(&mut self, i: usize, now: Duration, emit: &mut impl FnMut(Notice<'_>)) {
        let stream = &self.streams[i];
        if stream.first.is_some() && now.saturating_sub(stream.last_data) >= stream.config.timeout {
            self.reset_stream(i, ResetReason::Timeout, emit);
        }
    }

    /// Expires incomplete messages even when no frames arrive. The owner
    /// calls this on its worker using the same clock as observation delivery.
    pub fn expire(
        &mut self,
        generation: Generation,
        now: Duration,
        mut emit: impl FnMut(Notice<'_>),
    ) -> Result<(), Error> {
        self.check(generation, now)?;
        self.last_time = Some(now);
        for i in 0..self.streams.len() {
            self.expire_stream(i, now, &mut emit);
        }
        Ok(())
    }

    /// Conservatively invalidates incomplete state when capture health reports
    /// loss. The source sequence watermark is retained to reject stale input.
    pub fn notify_loss(
        &mut self,
        generation: Generation,
        mut emit: impl FnMut(Notice<'_>),
    ) -> Result<(), Error> {
        self.check(generation, self.last_time.unwrap_or_default())?;
        self.reset_all(ResetReason::CaptureLoss, &mut emit);
        Ok(())
    }

    /// Permanently fences this monitor and reports incomplete transfers.
    /// A new capture generation must construct a new monitor.
    pub fn close(&mut self, mut emit: impl FnMut(Notice<'_>)) -> Result<(), Error> {
        if !self.closed {
            self.reset_all(ResetReason::Stopped, &mut emit);
            self.streams.clear();
            self.index.clear();
            self.closed = true;
        }
        Ok(())
    }

    /// Consumes a source-scoped capture batch without copying frames. Time is
    /// the owner's monotonic delivery time for the whole batch; finer timing
    /// can use observe for each frame with correlated capture-relative time.
    /// Foreign generations/sources and stale batch ordering are rejected
    /// before processing any observations in the batch.
    pub fn consume_batch(
        &mut self,
        batch: &CaptureBatch,
        now: Duration,
        mut emit: impl FnMut(Notice<'_>),
    ) -> Result<(), Error> {
        let events = batch.batch.events();
        self.validate_events(batch.generation, events, now)?;
        self.process_events(batch.generation, events, now, &mut emit)
    }

    /// Consumes the application's authorized typed plugin capture callback.
    /// The first delivery binds this instance to one subscription. Replacing
    /// that feed requires closing and opening a fresh monitor. Increased
    /// consumer loss counters conservatively invalidate pending messages;
    /// queued frames through the latest loss watermark are discarded, and
    /// source sequences independently detect additional gaps.
    ///
    /// The host must additionally report upstream producer rejections and
    /// close the runtime when the feed is revoked, detached or stopped.
    pub fn consume_delivery(
        &mut self,
        delivery: Delivery<'_>,
        now: Duration,
        mut emit: impl FnMut(Notice<'_>),
    ) -> Result<(), Error> {
        let generation = delivery.session.generation();
        self.check(generation, now)?;
        if delivery.source != self.source || delivery.status.source != self.source {
            return Err(Error::WrongSource);
        }
        let Batch::Can(events) = delivery.batch else {
            return Err(Error::WrongTransport);
        };
        self.validate_events(generation, events, now)?;
        let id = delivery.status.id;
        let stats = delivery.status.delivery;
        let lost = stats.dropped_events;
        let previous = if let Some((bound, previous)) = self.subscription {
            if bound != id {
                return Err(Error::WrongSubscription);
            }
            previous
        } else {
            0
        };
        if lost < previous {
            return Err(Error::LossCounterRegressed);
        }
        if lost > previous {
            let loss = stats.last_loss.ok_or(Error::InvalidLossWatermark)?;
            if loss.source != self.source || loss.first_sequence > loss.last_sequence {
                return Err(Error::InvalidLossWatermark);
            }
            self.notify_loss(generation, &mut emit)?;
            self.loss_through = Some(
                self.loss_through
                    .map_or(loss.last_sequence, |old| old.max(loss.last_sequence)),
            );
        }
        self.subscription = Some((id, lost));
        let skip = self.loss_through.map_or(0, |fence| {
            events.partition_point(|event| event.id.sequence <= fence)
        });
        if skip != 0 {
            self.last_sequence = Some(events[skip - 1].id.sequence);
        }
        self.process_events(generation, &events[skip..], now, &mut emit)
    }

    fn validate_events(
        &self,
        generation: Generation,
        events: &[Observed<CanFrame>],
        now: Duration,
    ) -> Result<(), Error> {
        self.check(generation, now)?;
        let mut previous = self.last_sequence;
        for event in events {
            if event.id.source != self.source {
                return Err(Error::WrongSource);
            }
            if previous.is_some_and(|last| event.id.sequence <= last) {
                return Err(Error::StaleObservation);
            }
            previous = Some(event.id.sequence);
        }
        Ok(())
    }

    fn process_events(
        &mut self,
        generation: Generation,
        events: &[Observed<CanFrame>],
        now: Duration,
        emit: &mut impl FnMut(Notice<'_>),
    ) -> Result<(), Error> {
        self.expire(generation, now, &mut *emit)?;
        for event in events {
            self.observe(generation, event, now, &mut *emit)?;
        }
        Ok(())
    }

    /// Observes one ordered raw event, reporting decoded data and transport
    /// errors for its configured stream. No allocation occurs per frame.
    pub fn observe(
        &mut self,
        generation: Generation,
        event: &Observed<CanFrame>,
        now: Duration,
        mut emit: impl FnMut(Notice<'_>),
    ) -> Result<(), Error> {
        self.check(generation, now)?;
        if event.id.source != self.source {
            return Err(Error::WrongSource);
        }
        if let Some(previous) = self.last_sequence {
            if event.id.sequence <= previous {
                return Err(Error::StaleObservation);
            }
            if previous.checked_add(1) != Some(event.id.sequence) {
                self.reset_all(
                    ResetReason::SequenceGap {
                        previous,
                        next: event.id.sequence,
                    },
                    &mut emit,
                );
            }
        }
        self.last_sequence = Some(event.id.sequence);
        self.last_time = Some(now);
        let id = event.value.id();
        let normal = (event.channel, event.direction, id, None);
        let selected = self.index.get(&normal).or_else(|| {
            let address = *event.value.data().first()?;
            self.index
                .get(&(event.channel, event.direction, id, Some(address)))
        });
        let Some(i) = selected.copied() else {
            return Ok(());
        };
        self.expire_stream(i, now, &mut emit);
        let stream = &mut self.streams[i];
        let instance = &mut stream.instance;
        let current = Provenance::new(generation, event);
        let result = match instance.observe(event, now) {
            Ok(Observation::Passive(outcome)) => Ok(outcome),
            Ok(Observation::Ignored) => return Ok(()),
            Err(PluginError::Passive(error)) => Err(error),
            _ => return Err(Error::UnexpectedPluginOutcome),
        };
        let first = match result {
            Ok(Outcome::Ignored) => return Ok(()),
            Ok(Outcome::InProgress { interrupted, .. }) => {
                if interrupted || stream.first.is_none() {
                    stream.first = Some(current);
                }
                stream.last_data = now;
                stream.first
            }
            Ok(Outcome::Complete { interrupted, .. }) => {
                let previous = stream.first.take();
                Some(if interrupted {
                    current
                } else {
                    previous.unwrap_or(current)
                })
            }
            Ok(Outcome::FlowControl(_)) => None,
            Err(_) => {
                stream.first = None;
                None
            }
        };
        emit(Notice::Frame {
            stream: StreamId(i),
            current,
            first,
            result,
        });
        Ok(())
    }
}
