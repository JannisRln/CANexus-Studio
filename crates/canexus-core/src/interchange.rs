//! Import and export of common CAN/CAN FD log interchange formats.
//!
//! Scope (REQ-CAN-014): Vector-style ASC text logs ([`asc`]), Vector BLF
//! binary logs ([`blf`]) and ASAM MDF 4.1 bus-logging files ([`mdf4`]) for
//! import and export, and CSV ([`csv`]) for export.
//!
//! # Channel numbering
//!
//! Interchange formats number channels from 1, whereas [`ChannelId`] is
//! zero-based in this crate. The mapping is `interchange = ChannelId + 1`;
//! see [`interchange_channel`] and [`channel_from_interchange`].
//!
//! # Time
//!
//! Interchange files carry a single relative or absolute time axis in seconds
//! without clock-domain metadata. Imported frames are therefore stamped with
//! nanosecond ticks in clock domain 0, [`TimestampOrigin::Imported`] and
//! [`TimestampQuality::Uncorrelated`]. The values come from a foreign time
//! base and must not be correlated across files or with capture clocks
//! without an explicit calibration.

pub mod asc;
pub mod blf;
pub mod csv;
pub mod mdf4;

use std::io;

use crate::{
    event::{ChannelId, EventDirection},
    time::EventTimestamp,
};

/// Maps a zero-based [`ChannelId`] to the 1-based interchange channel number.
#[must_use]
pub const fn interchange_channel(channel: ChannelId) -> u64 {
    channel.get() as u64 + 1
}

/// Maps a 1-based interchange channel number to a [`ChannelId`].
///
/// Returns `None` for 0 and for numbers that do not fit a `u32` channel.
#[must_use]
pub fn channel_from_interchange(number: u64) -> Option<ChannelId> {
    let zero_based = number.checked_sub(1)?;
    u32::try_from(zero_based).ok().map(ChannelId::new)
}

/// Selects the origin of exported timestamps.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TimeOrigin {
    /// Export the elapsed time of the original clock domain unchanged.
    #[default]
    Raw,
    /// Subtract the first exported frame's time so the file starts at zero.
    ///
    /// Frames earlier than the first frame (out-of-order input) clamp to zero.
    FirstFrame,
}

/// Converts event timestamps to exported nanoseconds according to a
/// [`TimeOrigin`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct TimeBase {
    origin: TimeOrigin,
    first_ns: Option<u64>,
}

impl TimeBase {
    pub(crate) const fn new(origin: TimeOrigin) -> Self {
        Self {
            origin,
            first_ns: None,
        }
    }

    pub(crate) fn export_ns(&mut self, timestamp: EventTimestamp) -> io::Result<u64> {
        let elapsed = timestamp.elapsed_ns().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "timestamp is not representable")
        })?;
        Ok(match self.origin {
            TimeOrigin::Raw => elapsed,
            TimeOrigin::FirstFrame => elapsed.saturating_sub(*self.first_ns.get_or_insert(elapsed)),
        })
    }
}

/// Formats nanoseconds as seconds with six decimals (rounded to nearest µs).
pub(crate) fn seconds_6(ns: u64) -> String {
    let micros = (u128::from(ns) + 500) / 1_000;
    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

/// Formats nanoseconds as seconds with nine decimals (lossless).
pub(crate) fn seconds_9(ns: u64) -> String {
    format!("{}.{:09}", ns / 1_000_000_000, ns % 1_000_000_000)
}

pub(crate) const fn direction_name(direction: EventDirection) -> &'static str {
    match direction {
        EventDirection::Rx => "Rx",
        EventDirection::Tx => "Tx",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_mapping_is_one_based_and_bounded() {
        assert_eq!(interchange_channel(ChannelId::new(0)), 1);
        assert_eq!(channel_from_interchange(1), Some(ChannelId::new(0)));
        assert_eq!(channel_from_interchange(0), None);
        assert_eq!(
            channel_from_interchange(u64::from(u32::MAX) + 1),
            Some(ChannelId::new(u32::MAX))
        );
        assert_eq!(channel_from_interchange(u64::from(u32::MAX) + 2), None);
    }

    #[test]
    fn seconds_formatting_rounds_and_carries() {
        assert_eq!(seconds_6(0), "0.000000");
        assert_eq!(seconds_6(1_500), "0.000002");
        assert_eq!(seconds_6(999_999_500), "1.000000");
        assert_eq!(seconds_6(u64::MAX), "18446744073.709552");
        assert_eq!(seconds_9(1_000_000_001), "1.000000001");
    }
}
