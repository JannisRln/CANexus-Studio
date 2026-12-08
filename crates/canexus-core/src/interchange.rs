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

/// Converts a proleptic Gregorian calendar time to nanoseconds since the Unix
/// epoch, reading the fields as if they were UTC.
///
/// Returns `None` for an impossible date or time (month 0, 31 April,
/// 24:00:00, ...). A leap second `second == 60` is rejected.
#[must_use]
pub fn civil_to_unix_ns(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    millisecond: u32,
) -> Option<i128> {
    const fn leap(year: i32) -> bool {
        (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
    }
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap(year) => 29,
        2 => 28,
        _ => return None,
    };
    if day == 0
        || day > days_in_month
        || hour > 23
        || minute > 59
        || second > 59
        || millisecond > 999
    {
        return None;
    }
    // Days from civil, after H. Hinnant.
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let seconds =
        days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second);
    Some(i128::from(seconds) * 1_000_000_000 + i128::from(millisecond) * 1_000_000)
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
    fn civil_dates_convert_to_unix_nanoseconds() {
        let ns = |s: i128| s * 1_000_000_000;
        assert_eq!(civil_to_unix_ns(1970, 1, 1, 0, 0, 0, 0), Some(0));
        assert_eq!(
            civil_to_unix_ns(2024, 2, 29, 12, 0, 0, 0),
            Some(ns(1_709_208_000))
        );
        assert_eq!(
            civil_to_unix_ns(2026, 12, 7, 14, 3, 21, 123),
            Some(ns(1_796_652_201) + 123_000_000)
        );
        assert_eq!(civil_to_unix_ns(1969, 12, 31, 23, 59, 59, 0), Some(ns(-1)));
        for bad in [
            civil_to_unix_ns(2023, 2, 29, 0, 0, 0, 0),
            civil_to_unix_ns(2024, 13, 1, 0, 0, 0, 0),
            civil_to_unix_ns(2024, 0, 1, 0, 0, 0, 0),
            civil_to_unix_ns(2024, 4, 31, 0, 0, 0, 0),
            civil_to_unix_ns(2024, 1, 1, 24, 0, 0, 0),
            civil_to_unix_ns(2024, 1, 1, 0, 0, 60, 0),
        ] {
            assert_eq!(bad, None);
        }
    }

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
