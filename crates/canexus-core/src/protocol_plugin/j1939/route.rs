//! A [`Monitor`] with the time base of its route.

use super::{Config, Error, Monitor, Outcome, BAM_TIMEOUT};
use crate::{
    can::CanFrame,
    event::{ChannelId, Observed},
    time::EventTimestamp,
    SourceId,
};
use std::time::Duration;

/// Monitor of one source and channel that takes the elapsed time from the
/// timestamps of the frames.
pub struct Route {
    source: SourceId,
    channel: ChannelId,
    pub monitor: Monitor,
    max_transfers: usize,
    first: EventTimestamp,
    now: Duration,
    sequence: Option<u64>,
}

impl Route {
    /// Starts the route of `event` without observing it. `max_transfers` is
    /// limited to 1..=254.
    #[must_use]
    pub fn new(event: &Observed<CanFrame>, max_transfers: usize) -> Self {
        let max_transfers = max_transfers.clamp(1, 254);
        let config = Config {
            source: event.id.source,
            channel: event.channel,
            max_transfers,
        };
        Self {
            source: event.id.source,
            channel: event.channel,
            monitor: Monitor::new(config).expect("valid transfer limit"),
            max_transfers,
            first: event.timestamp,
            now: Duration::ZERO,
            sequence: None,
        }
    }

    #[must_use]
    pub const fn source(&self) -> SourceId {
        self.source
    }

    #[must_use]
    pub const fn channel(&self) -> ChannelId {
        self.channel
    }

    #[must_use]
    pub fn matches(&self, event: &Observed<CanFrame>) -> bool {
        event.id.source == self.source && event.channel == self.channel
    }

    /// Sequence of the last observed frame.
    #[must_use]
    pub const fn sequence(&self) -> Option<u64> {
        self.sequence
    }

    /// Time since the first frame, never decreasing. `None` after a clock
    /// discontinuity; received and transmitted frames may overlap slightly.
    fn elapsed(&mut self, timestamp: EventTimestamp) -> Option<Duration> {
        let ticks = u128::try_from(timestamp.delta_ticks(self.first)?).ok()?;
        let resolution = self.first.resolution;
        let nanos =
            ticks * u128::from(resolution.numerator_ns()) / u128::from(resolution.denominator());
        let elapsed = Duration::from_nanos(u64::try_from(nanos).ok()?);
        if elapsed + BAM_TIMEOUT < self.now {
            return None;
        }
        self.now = self.now.max(elapsed);
        Some(self.now)
    }

    /// Observes the next frame of the route. If a replay started again or the
    /// clock jumped, everything before is forgotten: it must not be joined
    /// with this frame.
    pub fn observe<'a>(&mut self, event: &'a Observed<CanFrame>) -> Result<Outcome<'a>, Error> {
        let sequence = event.id.sequence;
        let now = match self.elapsed(event.timestamp) {
            Some(now) if self.sequence.is_none_or(|last| sequence > last) => now,
            _ => {
                *self = Self::new(event, self.max_transfers);
                Duration::ZERO
            }
        };
        self.sequence = Some(sequence);
        self.monitor.observe(event, now)
    }

    /// Ends transfers whose next frame is overdue at `timestamp`. Returns
    /// whether the time could be compared.
    pub fn expire(&mut self, timestamp: EventTimestamp) -> bool {
        self.elapsed(timestamp)
            .is_some_and(|now| self.monitor.expire(now).is_ok())
    }

    /// Ends all transfers because frames after the last observed one were
    /// lost. Returns whether there was one.
    pub fn note_loss(&mut self) -> bool {
        self.sequence
            .map(|sequence| self.monitor.note_loss_through(sequence))
            .is_some()
    }
}
