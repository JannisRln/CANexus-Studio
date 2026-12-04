//! Bounded statistics for CAN observations delivered to an analysis consumer.
//!
//! This counts observations, not physical bus utilization or missing frames.
//! The caller owns session lifetime, interval timing and upstream loss reporting.

use std::{collections::HashMap, time::Duration};

use crate::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, EventDirection, Observed},
    SourceId,
};

/// A logical channel qualified by its source within one session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TrafficChannel {
    /// Source that delivered the observation.
    pub source: SourceId,
    /// Logical channel within that source.
    pub channel: ChannelId,
}

/// Counts for one direction during one observation interval.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameCounts {
    /// All delivered frames, including remote frames.
    pub frames: u64,
    /// CAN FD frames (a subset of all frames).
    pub fd_frames: u64,
    /// Classic CAN remote frames (a subset of all frames).
    pub remote_frames: u64,
    /// Actual payload bytes, excluding requested remote-frame bytes and overhead.
    pub payload_bytes: u64,
}

impl FrameCounts {
    /// Calculates an observed frame rate for a nonzero elapsed interval.
    #[must_use]
    pub fn frames_per_second(self, elapsed: Duration) -> Option<f64> {
        if elapsed.is_zero() {
            None
        } else {
            Some(self.frames as f64 / elapsed.as_secs_f64())
        }
    }

    fn with_frame(self, frame: &CanFrame) -> Option<Self> {
        let flags = frame.flags();
        Some(Self {
            frames: self.frames.checked_add(1)?,
            fd_frames: self
                .fd_frames
                .checked_add(u64::from(flags.format == CanFormat::Fd))?,
            remote_frames: self.remote_frames.checked_add(u64::from(flags.remote))?,
            payload_bytes: self
                .payload_bytes
                .checked_add(u64::from(frame.data_len()))?,
        })
    }
}

/// A snapshot of traffic on one configured source/channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelTraffic {
    /// Identity of the channel within the current session.
    pub channel: TrafficChannel,
    /// Received observations.
    pub rx: FrameCounts,
    /// Transmitted observations.
    pub tx: FrameCounts,
}

/// One completed observation interval.
#[derive(Debug, PartialEq, Eq)]
pub struct TrafficInterval {
    elapsed: Duration,
    channels: Vec<ChannelTraffic>,
}

impl TrafficInterval {
    /// Elapsed time supplied by the analysis caller.
    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    /// Counts in configuration order, including channels with no traffic.
    #[must_use]
    pub fn channels(&self) -> &[ChannelTraffic] {
        &self.channels
    }
}

/// Configuration and accounting failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrafficError {
    /// No channels were configured.
    EmptyConfiguration,
    /// A source/channel appeared twice in the configuration.
    DuplicateChannel(TrafficChannel),
    /// An observation did not belong to a configured source/channel.
    UnknownChannel(TrafficChannel),
    /// A count would exceed the representable range; no counts were modified.
    CounterOverflow(TrafficChannel),
    /// The caller attempted to finish a zero-duration interval.
    ZeroDuration,
}

/// Fixed-channel counter set owned by a single analysis consumer.
///
/// Construction and completed snapshots allocate in proportion to the
/// configured channels. Observing a frame does not allocate, lock, copy its
/// payload, grow the channel set or derive time from unrelated device clocks.
/// Construct a fresh window when the session or channel configuration changes.
pub struct TrafficWindow {
    indices: HashMap<TrafficChannel, usize>,
    channels: Vec<ChannelTraffic>,
}

impl TrafficWindow {
    /// Configures the complete set of source-qualified channels.
    pub fn new(channels: &[TrafficChannel]) -> Result<Self, TrafficError> {
        if channels.is_empty() {
            return Err(TrafficError::EmptyConfiguration);
        }
        let mut indices = HashMap::with_capacity(channels.len());
        let mut counters = Vec::with_capacity(channels.len());
        for &channel in channels {
            if indices.insert(channel, counters.len()).is_some() {
                return Err(TrafficError::DuplicateChannel(channel));
            }
            counters.push(ChannelTraffic {
                channel,
                rx: FrameCounts::default(),
                tx: FrameCounts::default(),
            });
        }
        Ok(Self {
            indices,
            channels: counters,
        })
    }

    /// Counts one delivered frame in its original direction and channel.
    ///
    /// Unknown channels and overflow leave all counters unchanged. The caller
    /// must deliver each observation at most once if unique counts are needed.
    pub fn observe(&mut self, observation: &Observed<CanFrame>) -> Result<(), TrafficError> {
        let channel = TrafficChannel {
            source: observation.id.source,
            channel: observation.channel,
        };
        let index = *self
            .indices
            .get(&channel)
            .ok_or(TrafficError::UnknownChannel(channel))?;
        let counters = &mut self.channels[index];
        let counts = match observation.direction {
            EventDirection::Rx => &mut counters.rx,
            EventDirection::Tx => &mut counters.tx,
        };
        *counts = counts
            .with_frame(&observation.value)
            .ok_or(TrafficError::CounterOverflow(channel))?;
        Ok(())
    }

    /// Returns and resets the interval counters without changing channel order.
    ///
    /// The caller supplies elapsed monotonic time spanning exactly the
    /// observations in this interval. Zero duration is rejected without reset.
    pub fn finish_interval(&mut self, elapsed: Duration) -> Result<TrafficInterval, TrafficError> {
        if elapsed.is_zero() {
            return Err(TrafficError::ZeroDuration);
        }
        let channels = self.channels.clone();
        for counters in &mut self.channels {
            counters.rx = FrameCounts::default();
            counters.tx = FrameCounts::default();
        }
        Ok(TrafficInterval { elapsed, channels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        can::{CanFrameFlags, CanId},
        event::RawEventId,
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
    };

    fn channel(source: u64, channel: u32) -> TrafficChannel {
        TrafficChannel {
            source: SourceId::new(source),
            channel: ChannelId::new(channel),
        }
    }

    fn observation(
        channel: TrafficChannel,
        direction: EventDirection,
        flags: CanFrameFlags,
        dlc: u8,
        payload: &[u8],
    ) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: channel.source,
                sequence: 0,
            },
            channel: channel.channel,
            timestamp: EventTimestamp::new(
                0,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value: CanFrame::new(CanId::standard(0x123).unwrap(), flags, dlc, payload).unwrap(),
        }
    }

    #[test]
    fn mixed_frames_preserve_source_channel_and_direction() {
        let a = channel(1, 0);
        let b = channel(2, 0);
        let c = channel(1, 1);
        let mut window = TrafficWindow::new(&[b, a, c]).unwrap();
        let rx = EventDirection::Rx;
        let tx = EventDirection::Tx;
        for event in [
            observation(a, rx, CanFrameFlags::CLASSIC, 2, &[1, 2]),
            observation(a, rx, CanFrameFlags::FD, 15, &[0; 64]),
            observation(
                a,
                tx,
                CanFrameFlags {
                    remote: true,
                    ..CanFrameFlags::CLASSIC
                },
                8,
                &[],
            ),
            observation(b, tx, CanFrameFlags::CLASSIC, 1, &[3]),
        ] {
            window.observe(&event).unwrap();
        }
        let result = window.finish_interval(Duration::from_millis(500)).unwrap();
        assert_eq!(result.channels()[0].channel, b);
        assert_eq!(result.channels()[0].tx.frames, 1);
        assert_eq!(result.channels()[0].rx, FrameCounts::default());
        let a_counts = result.channels()[1];
        assert_eq!(a_counts.channel, a);
        assert_eq!(
            a_counts.rx,
            FrameCounts {
                frames: 2,
                fd_frames: 1,
                remote_frames: 0,
                payload_bytes: 66,
            }
        );
        assert_eq!(
            a_counts.tx,
            FrameCounts {
                frames: 1,
                fd_frames: 0,
                remote_frames: 1,
                payload_bytes: 0,
            }
        );
        assert_eq!(a_counts.rx.frames_per_second(result.elapsed()), Some(4.0));
        assert_eq!(a_counts.tx.frames_per_second(result.elapsed()), Some(2.0));
        assert_eq!(result.channels()[2].channel, c);
        assert_eq!(result.channels()[2].rx, FrameCounts::default());
        assert_eq!(result.channels()[2].tx, FrameCounts::default());
    }

    #[test]
    fn configuration_and_unknown_channels_are_rejected() {
        let a = channel(1, 0);
        let b = channel(2, 0);
        assert!(matches!(
            TrafficWindow::new(&[]),
            Err(TrafficError::EmptyConfiguration)
        ));
        assert!(matches!(
            TrafficWindow::new(&[a, a]),
            Err(TrafficError::DuplicateChannel(value)) if value == a
        ));
        let mut window = TrafficWindow::new(&[a]).unwrap();
        let event = observation(b, EventDirection::Rx, CanFrameFlags::CLASSIC, 0, &[]);
        assert_eq!(window.observe(&event), Err(TrafficError::UnknownChannel(b)));
        let result = window.finish_interval(Duration::from_secs(1)).unwrap();
        assert_eq!(result.channels().len(), 1);
        assert_eq!(result.channels()[0].rx, FrameCounts::default());
    }

    #[test]
    fn zero_duration_preserves_counts_and_successful_finish_resets_them() {
        let a = channel(1, 0);
        let mut window = TrafficWindow::new(&[a]).unwrap();
        let event = observation(a, EventDirection::Rx, CanFrameFlags::CLASSIC, 0, &[]);
        window.observe(&event).unwrap();
        assert_eq!(
            window.finish_interval(Duration::ZERO),
            Err(TrafficError::ZeroDuration)
        );
        let first = window.finish_interval(Duration::from_secs(1)).unwrap();
        let second = window.finish_interval(Duration::from_secs(2)).unwrap();
        assert_eq!(first.channels()[0].rx.frames, 1);
        assert_eq!(second.channels()[0].rx.frames, 0);
        assert_eq!(
            second.channels()[0].rx.frames_per_second(second.elapsed()),
            Some(0.0)
        );
        assert_eq!(
            first.channels()[0].rx.frames_per_second(Duration::ZERO),
            None
        );
    }

    #[test]
    fn overflow_does_not_partially_update_any_counter() {
        let a = channel(1, 0);
        let mut window = TrafficWindow::new(&[a]).unwrap();
        let previous = FrameCounts {
            frames: 42,
            payload_bytes: u64::MAX,
            ..FrameCounts::default()
        };
        window.channels[0].rx = previous;
        let event = observation(a, EventDirection::Rx, CanFrameFlags::FD, 1, &[1]);
        assert_eq!(
            window.observe(&event),
            Err(TrafficError::CounterOverflow(a))
        );
        assert_eq!(window.channels[0].rx, previous);
        assert_eq!(window.channels[0].tx, FrameCounts::default());
    }

    #[test]
    fn sustained_observations_do_not_grow_configured_storage() {
        let a = channel(1, 0);
        let mut window = TrafficWindow::new(&[a]).unwrap();
        let capacity = window.channels.capacity();
        let index_capacity = window.indices.capacity();
        let mut event = observation(a, EventDirection::Rx, CanFrameFlags::FD, 15, &[0; 64]);
        for sequence in 0..100_000 {
            event.id.sequence = sequence;
            window.observe(&event).unwrap();
        }
        assert_eq!(window.channels.capacity(), capacity);
        assert_eq!(window.indices.capacity(), index_capacity);
        let result = window.finish_interval(Duration::from_secs(2)).unwrap();
        assert_eq!(
            result.channels()[0].rx,
            FrameCounts {
                frames: 100_000,
                fd_frames: 100_000,
                remote_frames: 0,
                payload_bytes: 6_400_000,
            }
        );
        assert_eq!(
            result.channels()[0].rx.frames_per_second(result.elapsed()),
            Some(50_000.0)
        );
    }
}
