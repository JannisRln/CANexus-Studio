//! Bounded, consumer-side timing statistics for explicitly selected CAN messages.
//!
//! Periods use original source-local timestamps, never UI or host arrival time.
//! The caller owns session identity, ordered delivery, and loss notifications.
//! Create a new monitor on session change or replay seek. This is observation
//! evidence, not proof that an unobserved frame was never transmitted.

use std::{collections::HashMap, time::Duration};

use crate::{
    can::{CanFormat, CanFrame, CanId},
    event::{EventDirection, Observed},
    statistics::traffic::TrafficChannel,
    time::{EventTimestamp, TimestampQuality},
};

/// Identity of one observed message stream within a measurement session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MessageKey {
    pub channel: TrafficChannel,
    pub id: CanId,
    pub direction: EventDirection,
    pub format: CanFormat,
    pub remote: bool,
}

impl MessageKey {
    /// Preserves source, channel, direction and wire-level message identity.
    #[must_use]
    pub fn from_observation(event: &Observed<CanFrame>) -> Self {
        Self {
            channel: TrafficChannel {
                source: event.id.source,
                channel: event.channel,
            },
            id: event.value.id(),
            direction: event.direction,
            format: event.value.flags().format,
            remote: event.value.flags().remote,
        }
    }
}

/// Optional expected period and observation timeout, supplied by the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimingConfig {
    pub key: MessageKey,
    pub expected_period: Option<Duration>,
    pub timeout: Option<Duration>,
}

/// Invalid monitor configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimingError {
    EmptyConfiguration,
    DuplicateKey(MessageKey),
    ZeroDuration(MessageKey),
}

/// Aggregated periods between consecutive comparable observations, in ns.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeriodStatistics {
    pub count: u64,
    pub minimum_ns: f64,
    pub maximum_ns: f64,
    pub mean_ns: f64,
    squared_deviation: f64,
}

impl PeriodStatistics {
    fn first(ns: f64) -> Self {
        Self {
            count: 1,
            minimum_ns: ns,
            maximum_ns: ns,
            mean_ns: ns,
            squared_deviation: 0.0,
        }
    }

    fn add(&mut self, ns: f64) {
        if self.count == u64::MAX {
            return;
        }
        self.count += 1;
        self.minimum_ns = self.minimum_ns.min(ns);
        self.maximum_ns = self.maximum_ns.max(ns);
        let delta = ns - self.mean_ns;
        self.mean_ns += delta / self.count as f64;
        self.squared_deviation += delta * (ns - self.mean_ns);
    }

    /// Population standard deviation of observed periods.
    #[must_use]
    pub fn jitter_stddev_ns(self) -> f64 {
        (self.squared_deviation / self.count as f64).max(0.0).sqrt()
    }

    /// Peak-to-peak period variation.
    #[must_use]
    pub fn jitter_peak_to_peak_ns(self) -> f64 {
        self.maximum_ns - self.minimum_ns
    }
}

/// Timeout evidence is only meaningful with a comparable source clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeoutState {
    Disabled,
    Unknown,
    WithinLimit,
    Exceeded,
}

/// One stream's current statistics; previous valid periods survive gap fences.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MessageTiming {
    pub config: TimingConfig,
    pub observations: u64,
    pub discontinuities: u64,
    pub periods: Option<PeriodStatistics>,
    last: Option<EventTimestamp>,
}

impl MessageTiming {
    /// Signed mean period deviation from the configured nominal period.
    #[must_use]
    pub fn mean_error_ns(self) -> Option<f64> {
        Some(self.periods?.mean_ns - self.config.expected_period?.as_nanos() as f64)
    }

    /// Tests elapsed time since the last comparable observation.
    ///
    /// The caller must pass a current timestamp from this stream's own clock,
    /// not an unrelated host clock. Unknown after loss, before the first
    /// observation, or when clocks cannot be compared. Equality is on time.
    #[must_use]
    pub fn timeout_state(self, now: EventTimestamp) -> TimeoutState {
        let Some(limit) = self.config.timeout else {
            return TimeoutState::Disabled;
        };
        let Some(age) = self.last.and_then(|last| delta_ns(now, last)) else {
            return TimeoutState::Unknown;
        };
        if age > limit.as_nanos() as f64 {
            TimeoutState::Exceeded
        } else {
            TimeoutState::WithinLimit
        }
    }

    fn fence(&mut self) {
        self.last = None;
        self.discontinuities = self.discontinuities.saturating_add(1);
    }

    fn observe(&mut self, timestamp: EventTimestamp) {
        self.observations = self.observations.saturating_add(1);
        if timestamp.quality == TimestampQuality::Discontinuous {
            self.fence();
            return;
        }
        if let Some(last) = self.last {
            if let Some(ns) = delta_ns(timestamp, last) {
                match &mut self.periods {
                    Some(periods) => periods.add(ns),
                    None => self.periods = Some(PeriodStatistics::first(ns)),
                }
            } else {
                self.fence();
            }
        }
        self.last = Some(timestamp);
    }
}

fn delta_ns(now: EventTimestamp, earlier: EventTimestamp) -> Option<f64> {
    if now.origin != earlier.origin {
        return None;
    }
    let ticks = now.delta_ticks(earlier)?;
    if ticks < 0 {
        return None;
    }
    Some(ticks as f64 * now.resolution.numerator_ns() as f64 / now.resolution.denominator() as f64)
}

/// Message monitor for one analysis consumer, sized by its configured keys.
///
/// Only construction and [`add`](Self::add) allocate. Observing an unselected ID does
/// not insert a key, and observing a selected message neither allocates nor
/// copies its payload. Counts saturate at u64::MAX.
pub struct MessageTimingMonitor {
    indices: HashMap<MessageKey, usize>,
    rows: Vec<MessageTiming>,
}

impl MessageTimingMonitor {
    /// Constructs a monitor in configuration order.
    pub fn new(configs: &[TimingConfig]) -> Result<Self, TimingError> {
        if configs.is_empty() {
            return Err(TimingError::EmptyConfiguration);
        }
        let mut monitor = Self {
            indices: HashMap::with_capacity(configs.len()),
            rows: Vec::with_capacity(configs.len()),
        };
        for &config in configs {
            monitor.add(config)?;
        }
        Ok(monitor)
    }

    /// Adds one stream after the existing ones, which keep their statistics.
    /// The caller bounds the number of streams; an error changes nothing.
    pub fn add(&mut self, config: TimingConfig) -> Result<(), TimingError> {
        if config.expected_period.is_some_and(|value| value.is_zero())
            || config.timeout.is_some_and(|value| value.is_zero())
        {
            return Err(TimingError::ZeroDuration(config.key));
        }
        if self.indices.contains_key(&config.key) {
            return Err(TimingError::DuplicateKey(config.key));
        }
        self.indices.insert(config.key, self.rows.len());
        self.rows.push(MessageTiming {
            config,
            observations: 0,
            discontinuities: 0,
            periods: None,
            last: None,
        });
        Ok(())
    }

    /// Observes one ordered, unique frame; returns whether it was selected.
    pub fn observe(&mut self, event: &Observed<CanFrame>) -> bool {
        let Some(&index) = self.indices.get(&MessageKey::from_observation(event)) else {
            return false;
        };
        self.rows[index].observe(event.timestamp);
        true
    }

    /// Invalidates pending periods and timeout anchors on a lossy channel.
    /// Use the session-wide fence if the affected channel is unknown.
    pub fn mark_channel_gap(&mut self, channel: TrafficChannel) {
        for row in &mut self.rows {
            if row.config.key.channel == channel {
                row.fence();
            }
        }
    }

    /// Invalidates pending periods and timeout anchors for all streams.
    pub fn mark_gap(&mut self) {
        for row in &mut self.rows {
            row.fence();
        }
    }

    /// Returns current statistics in configuration order, without allocation.
    #[must_use]
    pub fn rows(&self) -> &[MessageTiming] {
        &self.rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        can::CanFrameFlags,
        event::{ChannelId, RawEventId},
        time::{ClockDomainId, TimestampOrigin, TimestampResolution},
        SourceId,
    };

    fn timestamp(ticks: u64) -> EventTimestamp {
        EventTimestamp::new(
            ticks,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        )
    }

    fn event(ticks: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: ticks,
            },
            channel: ChannelId::new(2),
            direction: EventDirection::Rx,
            timestamp: timestamp(ticks),
            value: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            )
            .unwrap(),
        }
    }

    fn config() -> TimingConfig {
        TimingConfig {
            key: MessageKey::from_observation(&event(0)),
            expected_period: Some(Duration::from_millis(10)),
            timeout: Some(Duration::from_millis(15)),
        }
    }

    #[test]
    fn known_periods_jitter_and_timeout() {
        let mut monitor = MessageTimingMonitor::new(&[config()]).unwrap();
        assert_eq!(
            monitor.rows()[0].timeout_state(timestamp(0)),
            TimeoutState::Unknown
        );
        for ticks in [0, 8, 20, 30] {
            assert!(monitor.observe(&event(ticks)));
        }
        let row = monitor.rows()[0];
        let periods = row.periods.unwrap();
        assert_eq!(row.observations, 4);
        assert_eq!(periods.count, 3);
        assert_eq!(periods.minimum_ns, 8_000_000.0);
        assert_eq!(periods.maximum_ns, 12_000_000.0);
        assert_eq!(periods.mean_ns, 10_000_000.0);
        assert_eq!(periods.jitter_peak_to_peak_ns(), 4_000_000.0);
        assert!((periods.jitter_stddev_ns() - (8e12_f64 / 3.0).sqrt()).abs() < 1e-8);
        assert_eq!(row.mean_error_ns(), Some(0.0));
        assert_eq!(row.timeout_state(timestamp(45)), TimeoutState::WithinLimit);
        assert_eq!(row.timeout_state(timestamp(46)), TimeoutState::Exceeded);
        assert_eq!(row.timeout_state(timestamp(29)), TimeoutState::Unknown);
    }

    #[test]
    fn an_added_stream_keeps_the_statistics_of_the_others() {
        let mut monitor = MessageTimingMonitor::new(&[config()]).unwrap();
        monitor.observe(&event(0));
        monitor.observe(&event(10));
        let mut other = config();
        other.key.id = CanId::standard(0x124).unwrap();
        monitor.add(other).unwrap();
        assert_eq!(
            monitor.add(config()),
            Err(TimingError::DuplicateKey(config().key))
        );
        other.key.id = CanId::standard(0x125).unwrap();
        other.timeout = Some(Duration::ZERO);
        assert_eq!(
            monitor.add(other),
            Err(TimingError::ZeroDuration(other.key))
        );
        assert_eq!(monitor.rows().len(), 2);
        monitor.observe(&event(20));
        assert_eq!(monitor.rows()[0].observations, 3);
        assert_eq!(monitor.rows()[0].periods.unwrap().count, 2);
        assert_eq!(monitor.rows()[1].observations, 0);
    }

    #[test]
    fn gap_does_not_invent_a_period_or_timeout() {
        let mut monitor = MessageTimingMonitor::new(&[config()]).unwrap();
        monitor.observe(&event(0));
        monitor.observe(&event(10));
        monitor.mark_channel_gap(config().key.channel);
        assert_eq!(
            monitor.rows()[0].timeout_state(timestamp(99)),
            TimeoutState::Unknown
        );
        monitor.observe(&event(100));
        monitor.observe(&event(110));
        let row = monitor.rows()[0];
        assert_eq!(row.discontinuities, 1);
        assert_eq!(row.periods.unwrap().count, 2);
        assert_eq!(row.periods.unwrap().maximum_ns, 10_000_000.0);
    }

    #[test]
    fn clock_changes_and_regressions_fence_periods() {
        let mut monitor = MessageTimingMonitor::new(&[config()]).unwrap();
        monitor.observe(&event(100));
        monitor.observe(&event(90));
        let mut changed = event(100);
        changed.timestamp.domain = ClockDomainId::new(2);
        monitor.observe(&changed);
        changed.timestamp.quality = TimestampQuality::Discontinuous;
        monitor.observe(&changed);
        assert_eq!(monitor.rows()[0].discontinuities, 3);
        assert!(monitor.rows()[0].periods.is_none());
        assert_eq!(
            monitor.rows()[0].timeout_state(timestamp(101)),
            TimeoutState::Unknown
        );
    }

    #[test]
    fn source_channel_direction_and_wire_identity_are_distinct() {
        let mut monitor = MessageTimingMonitor::new(&[config()]).unwrap();
        let original = event(0);
        let mut other = original;
        other.id.source = SourceId::new(9);
        assert!(!monitor.observe(&other));
        other = original;
        other.channel = ChannelId::new(9);
        assert!(!monitor.observe(&other));
        other = original;
        other.direction = EventDirection::Tx;
        assert!(!monitor.observe(&other));
        other = original;
        other.value = CanFrame::new(
            CanId::extended(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            0,
            &[],
        )
        .unwrap();
        assert!(!monitor.observe(&other));
        other.value =
            CanFrame::new(CanId::standard(0x123).unwrap(), CanFrameFlags::FD, 0, &[]).unwrap();
        assert!(!monitor.observe(&other));
        assert_eq!(monitor.rows()[0].observations, 0);
    }

    #[test]
    fn invalid_config_and_bounded_storage() {
        let config = config();
        assert!(matches!(
            MessageTimingMonitor::new(&[]),
            Err(TimingError::EmptyConfiguration)
        ));
        assert!(matches!(
            MessageTimingMonitor::new(&[config, config]),
            Err(TimingError::DuplicateKey(_))
        ));
        assert!(matches!(
            MessageTimingMonitor::new(&[TimingConfig {
                timeout: Some(Duration::ZERO),
                ..config
            }]),
            Err(TimingError::ZeroDuration(_))
        ));
        let mut monitor = MessageTimingMonitor::new(&[config]).unwrap();
        let capacity = monitor.rows.capacity();
        let index_capacity = monitor.indices.capacity();
        for ticks in 0..100_000 {
            monitor.observe(&event(ticks));
        }
        assert_eq!(monitor.rows.capacity(), capacity);
        assert_eq!(monitor.indices.capacity(), index_capacity);
        assert_eq!(monitor.rows()[0].periods.unwrap().count, 99_999);
    }

    #[test]
    fn fractional_ticks_preserve_subnanosecond_periods() {
        let mut monitor = MessageTimingMonitor::new(&[config()]).unwrap();
        let mut first = event(u64::MAX - 1);
        first.timestamp.resolution = TimestampResolution::new(1, 2).unwrap();
        let mut second = first;
        second.timestamp.ticks += 1;
        second.id.sequence += 1;
        monitor.observe(&first);
        monitor.observe(&second);
        assert_eq!(monitor.rows()[0].periods.unwrap().mean_ns, 0.5);
    }
}
