//! Render-time formatting and lookups for Trace columns (REQ-TRACE-003/015/016).
//!
//! Everything here runs for visible rows only and never touches the capture
//! path. Timestamps keep their source resolution: a millisecond source is shown
//! with millisecond precision, a nanosecond source with microsecond precision
//! in the column and full precision in the Inspector. Precision is truncated,
//! never rounded or invented.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed},
    time::{ClockDomainId, EventTimestamp, TimestampQuality, TimestampResolution},
};
use serde::{Deserialize, Serialize};

use crate::dbc_library::DbcSlot;

/// Most clock domains whose measurement start a view tracks.
const MAX_ORIGINS: usize = 8;
/// Fractional digits shown in a Trace cell (microseconds).
const COLUMN_MAX_DECIMALS: u8 = 6;
/// Fractional digits of the finest supported tick (nanoseconds).
const MAX_DECIMALS: u8 = 9;
const NS_PER_S: i128 = 1_000_000_000;

/// How the Time column is derived. Per view, persisted with the view controls.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TimeMode {
    /// Seconds since the view's measurement start (default).
    #[default]
    Relative,
    /// Wall-clock time, only where a timestamp has a wall-clock mapping.
    Absolute,
    /// Seconds since the previous displayed row (chronological mode only).
    Delta,
}

impl TimeMode {
    /// Every mode in menu order.
    pub(crate) const ALL: [Self; 3] = [Self::Relative, Self::Absolute, Self::Delta];

    /// Menu label.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Relative => "Relative to start",
            Self::Absolute => "Absolute (wall clock)",
            Self::Delta => "Delta to previous row",
        }
    }
}

/// Radix of CAN IDs and payload bytes. Per view, hexadecimal by default.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NumberBase {
    /// Upper-case hexadecimal.
    #[default]
    Hex,
    /// Decimal.
    Dec,
}

/// Explicit mapping from a clock domain to Unix wall-clock time.
///
/// No capture source supplies one yet, so Absolute time shows as unavailable
/// instead of guessing a wall clock from driver-epoch ticks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct WallClock {
    pub(crate) domain: ClockDomainId,
    pub(crate) resolution: TimestampResolution,
    pub(crate) anchor_tick: u64,
    /// Nanoseconds since the Unix epoch (UTC) at `anchor_tick`.
    pub(crate) anchor_unix_ns: i128,
}

impl WallClock {
    /// Unix nanoseconds of `timestamp`, if it belongs to the mapped clock.
    pub(crate) fn unix_ns(&self, timestamp: &EventTimestamp) -> Option<i128> {
        if timestamp.domain != self.domain
            || timestamp.resolution != self.resolution
            || timestamp.quality == TimestampQuality::Discontinuous
        {
            return None;
        }
        let ticks = i128::from(timestamp.ticks) - i128::from(self.anchor_tick);
        Some(self.anchor_unix_ns + ticks_to_ns(ticks, self.resolution))
    }
}

/// First-frame timestamp per (clock domain, resolution) of one capture.
///
/// The capture worker records it once per capture epoch and publishes it in the
/// snapshot, so every view shows the same time for a frame and the origin never
/// moves when a view pages. At most [`MAX_ORIGINS`] clocks are tracked; frames
/// of further clocks have no origin and are shown marked.
#[derive(Clone, Debug, Default)]
pub(crate) struct TimeOrigins {
    origins: Vec<EventTimestamp>,
}

impl TimeOrigins {
    /// Records the first frame seen for each clock; later frames never move it.
    /// Cheap per event: one comparison against the last seen clock.
    pub(crate) fn record_first(&mut self, rows: &[Observed<CanFrame>]) {
        let mut last: Option<(ClockDomainId, TimestampResolution)> = None;
        for row in rows {
            let ts = row.timestamp;
            let key = (ts.domain, ts.resolution);
            if last == Some(key) {
                continue;
            }
            last = Some(key);
            if self.origin(ts.domain, ts.resolution).is_none() && self.origins.len() < MAX_ORIGINS {
                self.origins.push(ts);
            }
        }
    }

    fn origin(
        &self,
        domain: ClockDomainId,
        resolution: TimestampResolution,
    ) -> Option<&EventTimestamp> {
        self.origins
            .iter()
            .find(|o| o.domain == domain && o.resolution == resolution)
    }
}

/// Converts signed ticks to nanoseconds (exact for the stored rational).
pub(crate) fn ticks_to_ns(ticks: i128, resolution: TimestampResolution) -> i128 {
    ticks * i128::from(resolution.numerator_ns()) / i128::from(resolution.denominator())
}

/// Fractional digits (0..=9) the source clock can actually resolve.
pub(crate) fn source_decimals(resolution: TimestampResolution) -> u8 {
    if resolution.denominator() != 1 {
        return MAX_DECIMALS;
    }
    let mut zeros = 0u8;
    let mut n = resolution.numerator_ns();
    while zeros < MAX_DECIMALS && n.is_multiple_of(10) {
        n /= 10;
        zeros += 1;
    }
    MAX_DECIMALS - zeros
}

/// Formats signed nanoseconds as seconds with `decimals` fractional digits,
/// truncating toward zero.
pub(crate) fn format_seconds(ns: i128, decimals: u8) -> String {
    let decimals = decimals.min(MAX_DECIMALS);
    let magnitude = ns.unsigned_abs();
    let seconds = magnitude / NS_PER_S as u128;
    let fraction = (magnitude % NS_PER_S as u128) / 10u128.pow(u32::from(MAX_DECIMALS - decimals));
    let sign = if ns < 0 && (seconds != 0 || fraction != 0) {
        "-"
    } else {
        ""
    };
    if decimals == 0 {
        format!("{sign}{seconds}")
    } else {
        format!(
            "{sign}{seconds}.{fraction:0width$}",
            width = usize::from(decimals)
        )
    }
}

/// Everything a cell or filter needs besides the row itself.
#[derive(Clone, Copy)]
pub(crate) struct ViewContext<'a> {
    /// First-frame origins of the capture (`Snapshot::time_origins`).
    pub(crate) origins: Option<&'a TimeOrigins>,
    pub(crate) wall: Option<&'a WallClock>,
    pub(crate) dbc: &'a [DbcSlot],
    pub(crate) time_mode: TimeMode,
    pub(crate) base: NumberBase,
    /// Timestamp of the previous displayed row (Delta time mode).
    pub(crate) previous: Option<EventTimestamp>,
}

impl Default for ViewContext<'_> {
    fn default() -> Self {
        Self {
            origins: None,
            wall: None,
            dbc: &[],
            time_mode: TimeMode::Relative,
            base: NumberBase::Hex,
            previous: None,
        }
    }
}

impl ViewContext<'_> {
    /// Nanoseconds since the capture's first frame and whether that value is
    /// trustworthy. Without an origin the value counts from the clock's zero
    /// tick and is flagged inexact; a discontinuous clock is flagged too.
    pub(crate) fn relative_ns(&self, timestamp: &EventTimestamp) -> (i128, bool) {
        let origin = self
            .origins
            .and_then(|origins| origins.origin(timestamp.domain, timestamp.resolution))
            .map(|origin| i128::from(origin.ticks));
        let exact = origin.is_some() && timestamp.quality != TimestampQuality::Discontinuous;
        (
            ticks_to_ns(
                i128::from(timestamp.ticks) - origin.unwrap_or(0),
                timestamp.resolution,
            ),
            exact,
        )
    }

    /// Whole milliseconds since the first frame, the unit of the Time filter.
    /// `None` (never matches) before the origin, without one, or on a
    /// discontinuous clock.
    pub(crate) fn relative_ms(&self, timestamp: &EventTimestamp) -> Option<u64> {
        let (ns, exact) = self.relative_ns(timestamp);
        if exact {
            u64::try_from(ns / 1_000_000).ok()
        } else {
            None
        }
    }

    /// Text of the Time column for `timestamp` in this view's time mode.
    pub(crate) fn time_cell(&self, timestamp: &EventTimestamp) -> String {
        let decimals = source_decimals(timestamp.resolution).min(COLUMN_MAX_DECIMALS);
        match self.time_mode {
            TimeMode::Relative => {
                let (ns, exact) = self.relative_ns(timestamp);
                let text = format_seconds(ns, decimals);
                // "~": no origin or discontinuous clock, not since first frame.
                if exact {
                    text
                } else {
                    format!("~{text}")
                }
            }
            TimeMode::Absolute => self
                .wall
                .and_then(|wall| wall.unix_ns(timestamp))
                .map_or_else(|| "n/a".to_owned(), |ns| format_wall(ns, decimals)),
            TimeMode::Delta => self
                .previous
                .and_then(|previous| timestamp.delta_ticks(previous))
                .map_or_else(
                    || "—".to_owned(),
                    |ticks| format_seconds(ticks_to_ns(ticks, timestamp.resolution), decimals),
                ),
        }
    }

    /// Text of the Delta column: nanoseconds to the previous same-ID frame.
    pub(crate) fn delta_cell(&self, delta_ns: Option<u64>, timestamp: &EventTimestamp) -> String {
        let decimals = source_decimals(timestamp.resolution).min(COLUMN_MAX_DECIMALS);
        delta_ns.map_or_else(
            || "—".to_owned(),
            |ns| format_seconds(i128::from(ns), decimals),
        )
    }

    /// CAN ID text in the view's radix.
    pub(crate) fn id_cell(&self, id: CanId) -> String {
        match self.base {
            NumberBase::Hex => format!("{:X}", id.raw()),
            NumberBase::Dec => id.raw().to_string(),
        }
    }

    /// Payload text in the view's radix, space separated.
    pub(crate) fn data_cell(&self, bytes: &[u8]) -> String {
        use std::fmt::Write;
        let mut text = String::with_capacity(bytes.len() * 4);
        for &byte in bytes {
            if !text.is_empty() {
                text.push(' ');
            }
            let _ = match self.base {
                NumberBase::Hex => write!(text, "{byte:02X}"),
                NumberBase::Dec => write!(text, "{byte}"),
            };
        }
        text
    }

    /// DBC message name of a frame, from the enabled DBCs in priority order.
    pub(crate) fn message_name(&self, channel: ChannelId, id: CanId) -> Option<&str> {
        dbc_message_name(self.dbc, channel, id)
    }
}

/// First enabled DBC in priority order whose scope covers `channel` and that
/// defines `id`; the same rule the Signals catalog uses.
pub(crate) fn dbc_message_name(slots: &[DbcSlot], channel: ChannelId, id: CanId) -> Option<&str> {
    slots
        .iter()
        .filter(|slot| slot.enabled && slot.scope.applies_to(channel))
        .find_map(|slot| slot.entry.message(id))
        .map(|message| message.message.name.as_str())
}

/// Direction text of the Dir column.
pub(crate) const fn direction_name(direction: EventDirection) -> &'static str {
    match direction {
        EventDirection::Rx => "Rx",
        EventDirection::Tx => "Tx",
    }
}

/// Space separated flag names (`FD BRS ESI RTR`); empty for a plain frame.
pub(crate) fn flags_text(flags: CanFrameFlags) -> String {
    let mut parts = Vec::with_capacity(4);
    if flags.format == canexus_core::can::CanFormat::Fd {
        parts.push("FD");
    }
    if flags.bit_rate_switch {
        parts.push("BRS");
    }
    if flags.error_state_indicator {
        parts.push("ESI");
    }
    if flags.remote {
        parts.push("RTR");
    }
    parts.join(" ")
}

/// Sort key for the Flags column.
pub(crate) fn flags_bits(flags: CanFrameFlags) -> u64 {
    u64::from(flags.format == canexus_core::can::CanFormat::Fd)
        | u64::from(flags.bit_rate_switch) << 1
        | u64::from(flags.error_state_indicator) << 2
        | u64::from(flags.remote) << 3
}

/// Payload length text, only where it differs from the DLC (FD, RTR).
pub(crate) fn length_text(frame: &CanFrame) -> String {
    if frame.dlc() == frame.data_len() {
        String::new()
    } else {
        frame.data_len().to_string()
    }
}

/// Formats Unix nanoseconds as `YYYY-MM-DD HH:MM:SS.ffffff` (UTC).
fn format_wall(unix_ns: i128, decimals: u8) -> String {
    let seconds = unix_ns.div_euclid(NS_PER_S);
    let nanos = unix_ns.rem_euclid(NS_PER_S);
    let days = seconds.div_euclid(86_400);
    let secs_of_day = seconds.rem_euclid(86_400);
    // Civil-from-days (proleptic Gregorian), after H. Hinnant.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i128::from(month <= 2);
    let time = format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        secs_of_day / 3600,
        secs_of_day % 3600 / 60,
        secs_of_day % 60
    );
    if decimals == 0 {
        time
    } else {
        let fraction = nanos / 10i128.pow(u32::from(MAX_DECIMALS - decimals));
        format!("{time}.{fraction:0width$}", width = usize::from(decimals))
    }
}

/// Inspector lines: full-precision time and where it comes from.
pub(crate) fn time_provenance_lines(
    timestamp: &EventTimestamp,
    ctx: &ViewContext<'_>,
) -> Vec<String> {
    let decimals = source_decimals(timestamp.resolution);
    let resolution = timestamp.resolution;
    let (relative_ns, relative_exact) = ctx.relative_ns(timestamp);
    let mut lines = vec![
        format!(
            "Time {}{} s since first frame (source precision {} digits)",
            if relative_exact { "" } else { "~" },
            format_seconds(relative_ns, decimals),
            decimals
        ),
        format!(
            "Raw {} ticks of {}/{} ns, clock domain {}",
            timestamp.ticks,
            resolution.numerator_ns(),
            resolution.denominator(),
            timestamp.domain.get()
        ),
        format!(
            "Origin: {} · correlation {:?}",
            timestamp.origin.display_text(),
            timestamp.quality
        ),
    ];
    lines.push(match ctx.wall.and_then(|wall| wall.unix_ns(timestamp)) {
        Some(ns) => format!("Wall clock (UTC): {}", format_wall(ns, decimals)),
        None => "Wall clock: unavailable (no wall-clock mapping for this source)".to_owned(),
    });
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{event::RawEventId, time::TimestampOrigin, SourceId};

    fn res(num: u64) -> TimestampResolution {
        TimestampResolution::new(num, 1).unwrap()
    }

    fn stamp(ticks: u64, resolution: TimestampResolution) -> EventTimestamp {
        EventTimestamp::new(
            ticks,
            ClockDomainId::new(1),
            resolution,
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        )
    }

    #[test]
    fn decimals_follow_the_source_resolution() {
        assert_eq!(source_decimals(res(1_000_000)), 3, "virtual ms");
        assert_eq!(source_decimals(res(10_000)), 5, "10 us ticks");
        assert_eq!(source_decimals(res(1_000)), 6, "us ticks");
        assert_eq!(source_decimals(res(1)), 9, "ns ticks");
        assert_eq!(source_decimals(res(1_000_000_000)), 0, "whole seconds");
        assert_eq!(
            source_decimals(TimestampResolution::new(125, 2).unwrap()),
            9
        );
    }

    #[test]
    fn seconds_truncate_and_keep_sign() {
        assert_eq!(format_seconds(12_345_678_901, 6), "12.345678");
        assert_eq!(format_seconds(12_345_678_901, 9), "12.345678901");
        assert_eq!(format_seconds(12_345_678_901, 3), "12.345");
        assert_eq!(format_seconds(12_345_678_901, 0), "12");
        assert_eq!(format_seconds(-1_500_000, 3), "-0.001");
        assert_eq!(format_seconds(-400, 6), "0.000000", "no negative zero");
    }

    fn frame_at(ticks: u64, resolution: TimestampResolution) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(0),
                sequence: ticks,
            },
            channel: ChannelId::new(0),
            direction: EventDirection::Rx,
            timestamp: stamp(ticks, resolution),
            value: CanFrame::new(
                CanId::standard(0x100).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            )
            .unwrap(),
        }
    }

    #[test]
    fn millisecond_sources_never_show_microseconds() {
        let mut origins = TimeOrigins::default();
        origins.record_first(&[frame_at(0, res(1_000_000)), frame_at(0, res(1))]);
        let ctx = ViewContext {
            origins: Some(&origins),
            ..ViewContext::default()
        };
        assert_eq!(ctx.time_cell(&stamp(12_345, res(1_000_000))), "12.345");
        assert_eq!(ctx.time_cell(&stamp(12_345_678_901, res(1))), "12.345678");
    }

    #[test]
    fn origin_is_the_first_frame_and_never_moves() {
        let mut origins = TimeOrigins::default();
        origins.record_first(&[frame_at(5_000_000_000, res(1))]);
        // Earlier and later frames seen afterwards leave the origin alone.
        origins.record_first(&[frame_at(4_000_000_000, res(1)), frame_at(9, res(1))]);
        let ctx = ViewContext {
            origins: Some(&origins),
            ..ViewContext::default()
        };
        assert_eq!(ctx.time_cell(&stamp(5_000_001_000, res(1))), "0.000001");
        assert_eq!(ctx.relative_ms(&stamp(6_500_000_000, res(1))), Some(1500));
        // A frame before the origin is shown negative, marked by no "~" but
        // never matches a time filter.
        assert_eq!(ctx.time_cell(&stamp(4_000_000_000, res(1))), "-1.000000");
        assert_eq!(ctx.relative_ms(&stamp(4_000_000_000, res(1))), None);
    }

    #[test]
    fn unknown_origin_and_discontinuity_are_marked_never_silent() {
        let ts = stamp(2_500_000, res(1));
        let none = ViewContext::default();
        assert_eq!(none.time_cell(&ts), "~0.002500");
        assert_eq!(none.relative_ms(&ts), None);
        let mut origins = TimeOrigins::default();
        origins.record_first(&[frame_at(0, res(1))]);
        let ctx = ViewContext {
            origins: Some(&origins),
            ..ViewContext::default()
        };
        assert_eq!(ctx.time_cell(&ts), "0.002500");
        let mut broken = ts;
        broken.quality = TimestampQuality::Discontinuous;
        assert_eq!(ctx.time_cell(&broken), "~0.002500");
        assert_eq!(ctx.relative_ms(&broken), None);
        // A different resolution of the same domain is a different clock.
        assert!(ctx.time_cell(&stamp(5, res(1_000))).starts_with('~'));
        // Clocks beyond the bound have no origin.
        let mut many = TimeOrigins::default();
        for domain in 0..=MAX_ORIGINS as u64 {
            let mut frame = frame_at(0, res(1));
            frame.timestamp.domain = ClockDomainId::new(domain + 10);
            many.record_first(&[frame]);
        }
        let ctx = ViewContext {
            origins: Some(&many),
            ..ViewContext::default()
        };
        let mut last = ts;
        last.domain = ClockDomainId::new(MAX_ORIGINS as u64 + 10);
        assert!(ctx.time_cell(&last).starts_with('~'));
    }

    #[test]
    fn delta_mode_needs_a_comparable_previous_row() {
        let now = stamp(1_000_250_000, res(1));
        let mut ctx = ViewContext {
            time_mode: TimeMode::Delta,
            ..ViewContext::default()
        };
        assert_eq!(ctx.time_cell(&now), "—");
        ctx.previous = Some(stamp(1_000_000_000, res(1)));
        assert_eq!(ctx.time_cell(&now), "0.000250");
        // Earlier than the previous displayed row (sorted view): signed.
        ctx.previous = Some(stamp(2_000_000_000, res(1)));
        assert!(ctx.time_cell(&now).starts_with("-0.99"));
        // A different clock domain has no meaningful delta.
        let mut other = stamp(1, res(1));
        other.domain = ClockDomainId::new(9);
        ctx.previous = Some(other);
        assert_eq!(ctx.time_cell(&now), "—");
        assert_eq!(ctx.delta_cell(Some(1_234_567), &now), "0.001234");
        assert_eq!(ctx.delta_cell(None, &now), "—");
    }

    #[test]
    fn absolute_time_is_unavailable_without_a_mapping() {
        let ts = stamp(1_000, res(1_000_000));
        let mut ctx = ViewContext {
            time_mode: TimeMode::Absolute,
            ..ViewContext::default()
        };
        assert_eq!(ctx.time_cell(&ts), "n/a");
        let wall = WallClock {
            domain: ts.domain,
            resolution: ts.resolution,
            anchor_tick: 0,
            // 2024-02-29 12:00:00 UTC.
            anchor_unix_ns: 1_709_208_000 * NS_PER_S,
        };
        ctx.wall = Some(&wall);
        assert_eq!(ctx.time_cell(&ts), "2024-02-29 12:00:01.000");
        let mut foreign = ts;
        foreign.domain = ClockDomainId::new(2);
        assert_eq!(ctx.time_cell(&foreign), "n/a");
        assert_eq!(format_wall(0, 0), "1970-01-01 00:00:00");
    }

    #[test]
    fn radix_applies_to_id_and_payload() {
        let hex = ViewContext::default();
        let dec = ViewContext {
            base: NumberBase::Dec,
            ..ViewContext::default()
        };
        let id = CanId::standard(0x1AB).unwrap();
        assert_eq!(hex.id_cell(id), "1AB");
        assert_eq!(dec.id_cell(id), "427");
        assert_eq!(hex.data_cell(&[0x0A, 0xFF, 0x01]), "0A FF 01");
        assert_eq!(dec.data_cell(&[0x0A, 0xFF, 0x01]), "10 255 1");
    }

    #[test]
    fn flags_are_listed_and_bit_packed() {
        assert_eq!(flags_text(CanFrameFlags::CLASSIC), "");
        let flags = CanFrameFlags {
            format: canexus_core::can::CanFormat::Fd,
            bit_rate_switch: true,
            error_state_indicator: true,
            remote: false,
        };
        assert_eq!(flags_text(flags), "FD BRS ESI");
        assert_eq!(flags_bits(flags), 0b111);
        assert_eq!(flags_bits(CanFrameFlags::CLASSIC), 0);
    }

    #[test]
    fn time_provenance_states_precision_and_missing_wall_clock() {
        let lines = time_provenance_lines(&stamp(12_345_678_901, res(1)), &ViewContext::default());
        assert!(lines[0].contains("~12.345678901 s since first frame"));
        assert!(lines[1].contains("1/1 ns"));
        assert!(lines[2].contains("Hardware clock"));
        assert!(lines[3].contains("unavailable"));
    }
}
