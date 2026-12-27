//! Render-time formatting and lookups for Trace columns (REQ-TRACE-003/015/016).
//!
//! Everything here runs for visible rows only and never touches the capture
//! path. Timestamps keep their source resolution: a millisecond source is shown
//! with millisecond precision, a nanosecond source with microsecond precision
//! in the column and full precision in the Inspector. Precision is truncated,
//! never rounded or invented.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{EventDirection, Observed},
    time::{ClockDomainId, EventTimestamp, TimestampQuality, TimestampResolution},
};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{dbc_library::DbcSlot, j1939_transport::TransferLog, trace_style::RowKind};

/// Negative response code of an ECU that needs more time for its answer.
const RESPONSE_PENDING: u8 = 0x78;

/// Shared display and sort key. Keep DBC names and ECU names in the
/// same alphabetical order, without allocating strings during queries.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct FrameName<'a> {
    name: &'a str,
    packet: &'static str,
    diagnostic: Option<crate::uds_names::Label>,
    kind: RowKind,
}

impl<'a> FrameName<'a> {
    pub(crate) fn xcp(name: &'a str, packet: &'static str, kind: RowKind) -> Self {
        Self {
            name,
            packet,
            diagnostic: None,
            kind,
        }
    }

    /// Message that a protocol defines itself.
    pub(crate) fn protocol(name: &'static str, kind: RowKind) -> Self {
        Self::xcp(name, "", kind)
    }

    /// What the named frame is.
    pub(crate) const fn kind(&self) -> RowKind {
        self.kind
    }

    fn message(name: &'a str) -> Self {
        Self {
            name,
            packet: "",
            diagnostic: None,
            kind: RowKind::Message,
        }
    }

    fn diagnostic(label: crate::uds_names::Label) -> Self {
        use crate::uds_names::Label;
        let (name, kind) = match label {
            Label::Flow(_) | Label::Consecutive(_) => ("ISO-TP", RowKind::Transport),
            Label::Service { response, .. } => (
                "UDS",
                if response {
                    RowKind::DiagnosticResponse
                } else {
                    RowKind::DiagnosticRequest
                },
            ),
            Label::Negative(_, RESPONSE_PENDING) => ("UDS", RowKind::DiagnosticPending),
            Label::Negative(..) => ("UDS", RowKind::DiagnosticNegative),
        };
        Self {
            name,
            packet: "",
            diagnostic: Some(label),
            kind,
        }
    }
}

impl std::fmt::Display for FrameName<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(label) = self.diagnostic {
            return label.fmt(f);
        }
        f.write_str(self.name)?;
        if !self.packet.is_empty() {
            write!(f, " {}", self.packet)?;
        }
        Ok(())
    }
}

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

/// Where a wall-clock mapping comes from; decides the accuracy claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WallSource {
    /// Host `SystemTime` read when the first frame of the clock was received
    /// by the capture worker. Not the instant the frame was on the bus: the
    /// absolute error includes driver and queue latency up to the worker
    /// dequeue (typically milliseconds, not bounded). Offsets between frames keep the
    /// source clock precision.
    HostReceive,
    /// Unix time stored in the file as UTC (BLF header start, MDF4 start,
    /// PCAPNG packet timestamps). Accuracy is whatever the recorder had; a
    /// CANexus live recording carries the host-estimated mapping above.
    FileUtc,
    /// ASC `date` line: the logging machine's local clock fields without a time
    /// zone. Shown as written, never shifted by the UTC/local option.
    FileLocalUnzoned,
}

impl WallSource {
    /// One-line provenance for the tooltip and the Inspector.
    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::HostReceive => {
                "host clock read when the capture worker took the batch holding the \
                 first frame of this clock; error includes driver and queue latency \
                 (typically milliseconds, not bounded), offsets between frames keep \
                 the source precision"
            }
            Self::FileUtc => {
                "start or packet time stored in the file (UTC), not verified; in a \
                 CANexus-written PCAPNG it is the host-estimated receive time of the \
                 recording (milliseconds, not bounded)"
            }
            Self::FileLocalUnzoned => {
                "ASC date line: local time of the logging machine, time zone not recorded"
            }
        }
    }
}

/// Explicit mapping from a clock domain to Unix wall-clock time.
///
/// Created only from a real reading (host clock at the first frame, or a time
/// stored in a file). Without one, Absolute time shows as unavailable instead
/// of guessing a wall clock from driver-epoch ticks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WallClock {
    pub(crate) domain: ClockDomainId,
    pub(crate) resolution: TimestampResolution,
    pub(crate) anchor_tick: u64,
    /// Nanoseconds since the Unix epoch (UTC) at `anchor_tick`.
    pub(crate) anchor_unix_ns: i128,
    pub(crate) source: WallSource,
}

impl WallClock {
    /// Mapping of `timestamp`'s clock whose anchor is that frame, read from the
    /// host clock `now`. Call it as close as possible to the frame's arrival.
    pub(crate) fn host_receive(timestamp: &EventTimestamp, now: SystemTime) -> Option<Self> {
        Some(Self {
            domain: timestamp.domain,
            resolution: timestamp.resolution,
            anchor_tick: timestamp.ticks,
            anchor_unix_ns: system_time_unix_ns(now)?,
            source: WallSource::HostReceive,
        })
    }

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

/// Earliest Unix time (2000-01-01 UTC) accepted as a real wall clock from a
/// file. Writers without a clock leave zero or a 1970 placeholder, and
/// converted logs without a start use small tick values as Unix time.
pub(crate) const MIN_PLAUSIBLE_UNIX_NS: i128 = 946_684_800 * NS_PER_S;

/// Nanoseconds since the Unix epoch of `time`; `None` if it does not fit.
pub(crate) fn system_time_unix_ns(time: SystemTime) -> Option<i128> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => i128::try_from(after.as_nanos()).ok(),
        Err(before) => i128::try_from(before.duration().as_nanos())
            .ok()
            .map(|ns| -ns),
    }
}

/// First-frame timestamp per (clock domain, resolution) of one capture, with
/// the wall-clock mapping recorded together with it.
///
/// The capture worker records it once per capture epoch and publishes it in the
/// snapshot, so every view shows the same time for a frame and the origin never
/// moves when a view pages. At most [`MAX_ORIGINS`] clocks are tracked; frames
/// of further clocks have no origin and are shown marked.
#[derive(Clone, Debug, Default)]
pub(crate) struct TimeOrigins {
    origins: Vec<Origin>,
}

#[derive(Clone, Copy, Debug)]
struct Origin {
    timestamp: EventTimestamp,
    wall: Option<WallClock>,
}

impl TimeOrigins {
    /// Records the first frame seen for each clock; later frames never move it.
    /// Cheap per event: one comparison against the last seen clock.
    #[cfg(test)]
    pub(crate) fn record_first(&mut self, rows: &[Observed<CanFrame>]) {
        self.record_first_with(rows, &mut |_| None);
    }

    /// Like [`Self::record_first`]; `wall` is called once for each newly
    /// recorded clock, with that clock's first timestamp, and supplies its
    /// wall-clock mapping (for live capture: the host clock right now).
    pub(crate) fn record_first_with(
        &mut self,
        rows: &[Observed<CanFrame>],
        wall: &mut dyn FnMut(&EventTimestamp) -> Option<WallClock>,
    ) {
        let mut last: Option<(ClockDomainId, TimestampResolution)> = None;
        for row in rows {
            let ts = row.timestamp;
            let key = (ts.domain, ts.resolution);
            if last == Some(key) {
                continue;
            }
            last = Some(key);
            if self.origin(ts.domain, ts.resolution).is_none() && self.origins.len() < MAX_ORIGINS {
                self.origins.push(Origin {
                    timestamp: ts,
                    wall: wall(&ts),
                });
            }
        }
    }

    fn origin(
        &self,
        domain: ClockDomainId,
        resolution: TimestampResolution,
    ) -> Option<&EventTimestamp> {
        self.find(domain, resolution).map(|o| &o.timestamp)
    }

    fn find(&self, domain: ClockDomainId, resolution: TimestampResolution) -> Option<&Origin> {
        self.origins
            .iter()
            .find(|o| o.timestamp.domain == domain && o.timestamp.resolution == resolution)
    }

    /// Wall-clock mapping of `timestamp`'s clock, if one was recorded.
    pub(crate) fn wall_clock(&self, timestamp: &EventTimestamp) -> Option<&WallClock> {
        self.find(timestamp.domain, timestamp.resolution)?
            .wall
            .as_ref()
    }

    /// Unix nanoseconds and mapping source of `timestamp`. `None` without a
    /// mapping for the clock or on a discontinuous timestamp.
    pub(crate) fn wall_unix_ns(&self, timestamp: &EventTimestamp) -> Option<(i128, WallSource)> {
        let wall = self.wall_clock(timestamp)?;
        Some((wall.unix_ns(timestamp)?, wall.source))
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

/// Time zone of the wall-clock display. Per view: UTC or the host's local zone.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Zone {
    /// Coordinated Universal Time (also the deterministic default in tests).
    #[default]
    Utc,
    /// The host's local zone, resolved per timestamp from the OS time-zone
    /// database through `chrono`, so DST transitions are followed.
    Local,
    /// Fixed offset east of UTC in seconds (deterministic tests).
    #[cfg_attr(not(test), allow(dead_code))]
    Fixed(i32),
}

impl Zone {
    /// Zone of a view.
    pub(crate) const fn for_view(utc: bool) -> Self {
        if utc {
            Self::Utc
        } else {
            Self::Local
        }
    }

    /// Seconds east of UTC in effect at `unix_ns`. A host that cannot resolve
    /// its zone yields UTC (offset 0).
    fn offset_at(self, unix_ns: i128) -> i32 {
        match self {
            Self::Utc => 0,
            Self::Fixed(seconds) => seconds,
            Self::Local => self.local_offset(unix_ns).unwrap_or(0),
        }
    }

    /// Host offset at `unix_ns`; `None` if the OS zone cannot be resolved.
    fn local_offset(self, unix_ns: i128) -> Option<i32> {
        use chrono::{Local, Offset, TimeZone};
        let seconds = i64::try_from(unix_ns.div_euclid(NS_PER_S)).ok()?;
        let time = Local.timestamp_opt(seconds, 0).single()?;
        Some(time.offset().fix().local_minus_utc())
    }

    /// `UTC` or `local, UTC+02:00` for the offset in effect at `unix_ns`.
    fn label_at(self, unix_ns: i128) -> String {
        if self == Self::Utc {
            return "UTC".to_owned();
        }
        if self == Self::Local && self.local_offset(unix_ns).is_none() {
            return "UTC (local zone unavailable)".to_owned();
        }
        let seconds = self.offset_at(unix_ns);
        let sign = if seconds < 0 { '-' } else { '+' };
        let minutes = seconds.unsigned_abs() / 60;
        format!(
            "{}UTC{sign}{:02}:{:02}",
            if self == Self::Local { "local, " } else { "" },
            minutes / 60,
            minutes % 60
        )
    }
}

/// Everything a cell or filter needs besides the row itself.
#[derive(Clone, Copy)]
pub(crate) struct ViewContext<'a> {
    /// First-frame origins of the capture (`Snapshot::time_origins`).
    pub(crate) origins: Option<&'a TimeOrigins>,
    /// Zone of Absolute time (per view option).
    pub(crate) zone: Zone,
    pub(crate) dbc: &'a [DbcSlot],
    /// J1939 multi-frame messages of the capture (`Snapshot::transfers`).
    pub(crate) transfers: Option<&'a TransferLog>,
    pub(crate) time_mode: TimeMode,
    /// The Time column shows the age of each Fixed row instead.
    pub(crate) age: bool,
    pub(crate) base: NumberBase,
    /// Timestamp of the previous displayed row (Delta time mode).
    pub(crate) previous: Option<EventTimestamp>,
    /// Presentation profile of the view (Name fallback).
    pub(crate) profile: crate::trace_profile::TraceProfile,
    /// Collapsed-row signal preview of the Interpretation column.
    pub(crate) summary: crate::trace_profile::SummaryPolicy,
    /// Reference of the age of Fixed rows, from the drawn rows.
    pub(crate) newest: Option<&'a crate::trace_profile::AgeReference>,
    /// Message timing of the live position for the Status column; `None`
    /// while the view is frozen or paged back.
    pub(crate) timing: Option<&'a crate::msg_timing::TimingSnapshot>,
    /// Per-message summary signals chosen in this view (Selected policy).
    pub(crate) choices: &'a [crate::trace_profile::SummaryChoice],
    /// Pinned comparison reference of the view (REQ-TRACE-069).
    pub(crate) reference: Option<&'a canexus_core::event::Observed<canexus_core::can::CanFrame>>,
    /// Computed columns of the drawn plugin view (REQ-TRACE-067).
    pub(crate) plugin: Option<crate::trace_values::PluginCells<'a>>,
    /// XCP routes of the project's ECUs, for names without a DBC message.
    pub(crate) xcp: &'a [crate::xcp_names::Route],
    /// Payload bytes of the inspected frame that hold the signal selected in
    /// the Trace, one bit per byte.
    pub(crate) signal_bytes: u64,
}

impl Default for ViewContext<'_> {
    fn default() -> Self {
        Self {
            origins: None,
            zone: Zone::Utc,
            dbc: &[],
            transfers: None,
            time_mode: TimeMode::Relative,
            age: false,
            base: NumberBase::Hex,
            previous: None,
            profile: crate::trace_profile::TraceProfile::default(),
            summary: crate::trace_profile::SummaryPolicy::default(),
            newest: None,
            timing: None,
            choices: &[],
            reference: None,
            plugin: None,
            xcp: &[],
            signal_bytes: 0,
        }
    }
}

impl<'a> ViewContext<'a> {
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

    /// Seconds from `timestamp` to the newest drawn frame of its clock, or a
    /// dash when the two cannot be compared.
    pub(crate) fn age_cell(&self, timestamp: &EventTimestamp) -> String {
        self.newest
            .and_then(|newest| newest.age_ns(timestamp))
            .map_or_else(
                || "\u{2014}".to_owned(),
                |ns| format_seconds(i128::from(ns), 3),
            )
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
                .wall_text(timestamp, decimals)
                .unwrap_or_else(|| "n/a".to_owned()),
            TimeMode::Delta => self
                .previous
                .and_then(|previous| timestamp.delta_ticks(previous))
                .map_or_else(
                    || "—".to_owned(),
                    |ticks| format_seconds(ticks_to_ns(ticks, timestamp.resolution), decimals),
                ),
        }
    }

    /// Wall-clock text (`YYYY-MM-DD HH:MM:SS.ffffff`) in the view's zone.
    /// ASC dates carry no zone and are shown as written.
    fn wall_text(&self, timestamp: &EventTimestamp, decimals: u8) -> Option<String> {
        let (ns, source) = self.origins?.wall_unix_ns(timestamp)?;
        Some(format_wall(self.shifted(ns, source), decimals))
    }

    fn shifted(&self, unix_ns: i128, source: WallSource) -> i128 {
        if source == WallSource::FileLocalUnzoned {
            unix_ns
        } else {
            unix_ns + i128::from(self.zone.offset_at(unix_ns)) * NS_PER_S
        }
    }

    /// Why Absolute time is unavailable for `timestamp`.
    fn wall_unavailable_reason(&self, timestamp: &EventTimestamp) -> &'static str {
        if timestamp.quality == TimestampQuality::Discontinuous {
            "the timestamp is marked discontinuous, so no mapping applies"
        } else if self
            .origins
            .is_some_and(|origins| origins.wall_clock(timestamp).is_some())
        {
            "the timestamp is not on the mapped clock"
        } else {
            "this recording or capture has no wall-clock reference for this clock \
             (the file stores no usable start time)"
        }
    }

    /// Tooltip of a Time cell; only in Absolute mode.
    pub(crate) fn time_hover(&self, timestamp: &EventTimestamp) -> Option<String> {
        if self.time_mode != TimeMode::Absolute {
            return None;
        }
        let origins = self.origins;
        Some(match origins.and_then(|o| o.wall_unix_ns(timestamp)) {
            Some((ns, source)) => format!(
                "Wall clock in {}. Mapping: {}.",
                self.zone_text(source, ns),
                source.description()
            ),
            None => format!(
                "Absolute time unavailable: {}.",
                self.wall_unavailable_reason(timestamp)
            ),
        })
    }

    fn zone_text(&self, source: WallSource, unix_ns: i128) -> String {
        if source == WallSource::FileLocalUnzoned {
            "the logger's local time".to_owned()
        } else {
            self.zone.label_at(unix_ns)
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
    pub(crate) fn message_name(&self, event: &Observed<CanFrame>) -> Option<&str> {
        dbc_message_name(self.dbc, self.transfers, event)
    }

    /// Prefer explicit DBC and XCP mappings before conventional
    /// diagnostic CAN identifiers and the messages that J1939 defines.
    pub(crate) fn frame_name(&self, event: &Observed<CanFrame>) -> Option<FrameName<'a>> {
        dbc_message_name(self.dbc, self.transfers, event)
            .map(FrameName::message)
            .or_else(|| crate::xcp_names::name(self.xcp, event))
            .or_else(|| {
                use canexus_core::plugin_host::trace_view::Field;
                use canexus_plugin_uds::capture::TraceValue;
                let label = match self.transfers {
                    Some(log) => match log.uds.field(Field::Name, event)? {
                        TraceValue::Name(label) => label,
                        _ => return None,
                    },
                    None => crate::uds_names::name(&event.value)?,
                };
                Some(FrameName::diagnostic(label))
            })
            .or_else(|| {
                let transfer = self.transfers.and_then(|log| log.get(event));
                crate::j1939_frames::name(self.dbc, transfer.as_deref(), event)
            })
    }

    /// What the frame is, from the same interpretation as its name.
    pub(crate) fn row_kind(&self, event: &Observed<CanFrame>) -> RowKind {
        self.frame_name(event)
            .map_or(RowKind::Raw, |name| name.kind())
    }
}

/// First enabled DBC in priority order whose scope covers the channel and that
/// defines `event`; the same rule the Signals catalog uses. The last frame of
/// a J1939 multi-frame message has the name of that message.
pub(crate) fn dbc_message_name<'a>(
    slots: &'a [DbcSlot],
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> Option<&'a str> {
    crate::j1939_transport::event_message(slots, transfers, event)
        .map(|(_, message)| message.message.name.as_str())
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

/// Formats Unix nanoseconds, already shifted into the display zone, as
/// `YYYY-MM-DD HH:MM:SS.ffffff`.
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
    lines.push(match ctx.origins.and_then(|o| o.wall_unix_ns(timestamp)) {
        Some((ns, source)) => format!(
            "Wall clock ({}): {}\nMapping: {}",
            ctx.zone_text(source, ns),
            format_wall(ctx.shifted(ns, source), decimals),
            source.description()
        ),
        None => format!(
            "Wall clock: unavailable ({})",
            ctx.wall_unavailable_reason(timestamp)
        ),
    });
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        event::{ChannelId, RawEventId},
        time::TimestampOrigin,
        SourceId,
    };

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

    /// Unix ns of 2026-12-07 14:03:21.123456 UTC.
    const T0_UNIX_NS: i128 = 1_796_652_201 * NS_PER_S + 123_456_000;

    fn wall_at(ticks: u64, resolution: TimestampResolution, unix_ns: i128) -> WallClock {
        WallClock {
            domain: ClockDomainId::new(1),
            resolution,
            anchor_tick: ticks,
            anchor_unix_ns: unix_ns,
            source: WallSource::HostReceive,
        }
    }

    fn origins_with(
        first_ticks: u64,
        resolution: TimestampResolution,
        unix_ns: i128,
    ) -> TimeOrigins {
        let mut origins = TimeOrigins::default();
        origins.record_first_with(&[frame_at(first_ticks, resolution)], &mut |ts| {
            Some(WallClock {
                source: WallSource::HostReceive,
                ..wall_at(ts.ticks, ts.resolution, unix_ns)
            })
        });
        origins
    }

    fn absolute_ctx(origins: &TimeOrigins, zone: Zone) -> ViewContext<'_> {
        ViewContext {
            origins: Some(origins),
            zone,
            time_mode: TimeMode::Absolute,
            ..ViewContext::default()
        }
    }

    #[test]
    fn absolute_time_is_unavailable_without_a_mapping() {
        let ts = stamp(1_000, res(1_000_000));
        let ctx = ViewContext {
            time_mode: TimeMode::Absolute,
            ..ViewContext::default()
        };
        assert_eq!(ctx.time_cell(&ts), "n/a");
        // Origins exist (relative time works) but carry no wall clock.
        let mut origins = TimeOrigins::default();
        origins.record_first(&[frame_at(0, res(1_000_000))]);
        let ctx = absolute_ctx(&origins, Zone::Utc);
        assert_eq!(ctx.time_cell(&ts), "n/a");
        let hover = ctx.time_hover(&ts).unwrap();
        assert!(hover.contains("unavailable") && hover.contains("no wall-clock reference"));
        assert_eq!(format_wall(0, 0), "1970-01-01 00:00:00");
    }

    #[test]
    fn wall_mapping_is_origin_plus_elapsed_ticks() {
        // First frame at raw tick 5_000_000 (1 us ticks) read at T0.
        let origins = origins_with(5_000_000, res(1_000), T0_UNIX_NS);
        let ctx = absolute_ctx(&origins, Zone::Utc);
        let at = |ticks| ctx.time_cell(&stamp(ticks, res(1_000)));
        assert_eq!(at(5_000_000), "2026-12-07 14:03:21.123456");
        assert_eq!(at(5_000_000 + 1_500_000), "2026-12-07 14:03:22.623456");
        // Negative offset: a frame older than the first one.
        assert_eq!(at(5_000_000 - 123_456), "2026-12-07 14:03:21.000000");
        assert_eq!(at(5_000_000 - 3_123_456), "2026-12-07 14:03:18.000000");
        // Rolls over midnight and the year.
        let origins = origins_with(0, res(1_000_000), 1_798_761_599 * NS_PER_S);
        let ctx = absolute_ctx(&origins, Zone::Utc);
        assert_eq!(
            ctx.time_cell(&stamp(1_500, res(1_000_000))),
            "2027-01-01 00:00:00.500"
        );
    }

    #[test]
    fn unknown_domain_resolution_and_discontinuity_have_no_wall_time() {
        let origins = origins_with(0, res(1_000_000), T0_UNIX_NS);
        let ctx = absolute_ctx(&origins, Zone::Utc);
        let mut other_domain = stamp(10, res(1_000_000));
        other_domain.domain = ClockDomainId::new(2);
        assert_eq!(ctx.time_cell(&other_domain), "n/a");
        assert_eq!(
            ctx.time_cell(&stamp(10, res(1_000))),
            "n/a",
            "other resolution"
        );
        let mut broken = stamp(10, res(1_000_000));
        broken.quality = TimestampQuality::Discontinuous;
        assert_eq!(ctx.time_cell(&broken), "n/a");
        assert!(ctx.time_hover(&broken).unwrap().contains("discontinuous"));
        // Quality other than discontinuous keeps the mapping.
        let mut estimated = stamp(10, res(1_000_000));
        estimated.quality = TimestampQuality::Estimated;
        assert_ne!(ctx.time_cell(&estimated), "n/a");
    }

    #[test]
    fn zones_shift_by_a_fixed_offset_independent_of_the_host() {
        let origins = origins_with(0, res(1_000_000), T0_UNIX_NS);
        let ts = stamp(0, res(1_000_000));
        let utc = absolute_ctx(&origins, Zone::Utc);
        assert_eq!(utc.time_cell(&ts), "2026-12-07 14:03:21.123");
        let east = absolute_ctx(&origins, Zone::Fixed(2 * 3600));
        assert_eq!(east.time_cell(&ts), "2026-12-07 16:03:21.123");
        let west = absolute_ctx(&origins, Zone::Fixed(-(5 * 3600 + 30 * 60)));
        assert_eq!(west.time_cell(&ts), "2026-12-07 08:33:21.123");
        let date_line = absolute_ctx(&origins, Zone::Fixed(-14 * 3600));
        assert_eq!(date_line.time_cell(&ts), "2026-12-07 00:03:21.123");
        assert_eq!(Zone::Utc.label_at(0), "UTC");
        assert_eq!(Zone::Fixed(5400).label_at(0), "UTC+01:30");
        assert_eq!(Zone::Fixed(-3600).label_at(0), "UTC-01:00");
        // Host zone: only the invariant that Local is a whole-minute offset
        // consistent with its label (no host-specific value is asserted).
        let local = Zone::Local.offset_at(T0_UNIX_NS);
        assert_eq!(local % 60, 0);
        assert!(Zone::Local.label_at(T0_UNIX_NS).starts_with("local, UTC"));
        assert!(utc.time_hover(&ts).unwrap().contains("UTC"));
        assert!(east.time_hover(&ts).unwrap().contains("UTC+02:00"));
        // Relative mode has no wall tooltip.
        assert!(ViewContext::default().time_hover(&ts).is_none());
    }

    #[test]
    fn unzoned_file_times_are_not_shifted() {
        let mut origins = TimeOrigins::default();
        origins.record_first_with(&[frame_at(0, res(1))], &mut |ts| {
            Some(WallClock {
                source: WallSource::FileLocalUnzoned,
                ..wall_at(ts.ticks, ts.resolution, T0_UNIX_NS)
            })
        });
        let ts = stamp(0, res(1));
        let ctx = absolute_ctx(&origins, Zone::Fixed(7200));
        assert_eq!(ctx.time_cell(&ts), "2026-12-07 14:03:21.123456");
        assert!(ctx
            .time_hover(&ts)
            .unwrap()
            .contains("time zone not recorded"));
    }

    #[test]
    fn origin_wall_clock_is_taken_once_per_domain() {
        let mut origins = TimeOrigins::default();
        let mut calls = 0;
        let mut feed = |origins: &mut TimeOrigins, rows: &[Observed<CanFrame>], unix: i128| {
            origins.record_first_with(rows, &mut |ts| {
                calls += 1;
                Some(wall_at(ts.ticks, ts.resolution, unix))
            });
        };
        feed(
            &mut origins,
            &[frame_at(10, res(1)), frame_at(11, res(1))],
            100,
        );
        feed(&mut origins, &[frame_at(500, res(1))], 999);
        let mut other = frame_at(7, res(1));
        other.timestamp.domain = ClockDomainId::new(3);
        feed(&mut origins, &[other], 555);
        assert_eq!(calls, 2, "once for domain 1, once for domain 3");
        let first = origins.wall_clock(&stamp(0, res(1))).unwrap();
        assert_eq!((first.anchor_tick, first.anchor_unix_ns), (10, 100));
        let second = origins.wall_clock(&other.timestamp).unwrap();
        assert_eq!((second.anchor_tick, second.anchor_unix_ns), (7, 555));
    }

    #[test]
    fn host_receive_mapping_uses_the_given_system_time() {
        let ts = stamp(42, res(1_000));
        let at = UNIX_EPOCH + std::time::Duration::from_nanos(1_500_000_000);
        let wall = WallClock::host_receive(&ts, at).unwrap();
        assert_eq!(wall.source, WallSource::HostReceive);
        assert_eq!((wall.anchor_tick, wall.anchor_unix_ns), (42, 1_500_000_000));
        assert_eq!(wall.unix_ns(&stamp(43, res(1_000))), Some(1_500_001_000));
        let before = UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert_eq!(system_time_unix_ns(before), Some(-NS_PER_S));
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
        assert!(lines[3].contains("no wall-clock reference"));
    }

    #[test]
    fn provenance_states_mapping_source_and_uncertainty() {
        let origins = origins_with(0, res(1_000_000), T0_UNIX_NS);
        let ctx = absolute_ctx(&origins, Zone::Fixed(3600));
        let lines = time_provenance_lines(&stamp(0, res(1_000_000)), &ctx);
        let wall = &lines[3];
        assert!(wall.contains("2026-12-07 15:03:21.123"), "{wall}");
        assert!(wall.contains("UTC+01:00"), "{wall}");
        assert!(
            wall.contains("queue latency") && wall.contains("not bounded"),
            "{wall}"
        );
    }
}
