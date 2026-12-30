//! Change of a Fixed row's frame against the previous compatible occurrence
//! of its message (DEV-025, REQ-TRACE-069).
//!
//! Presentation only: the comparison reads two retained frames of one
//! message identity and never changes capture, recording or another view.
//! Decoded signals compare by name within the same enabled DBC definition;
//! frames without a definition compare their payload bytes. Anything that
//! cannot be compared is reported as unknown, never as unchanged. Changes
//! are information, not alarms.

use canexus_core::{can::CanFrame, event::Observed};
use canexus_plugin_uds::{Exchange, Messages};

use crate::{
    dbc_library::DbcSlot,
    j1939_transport::{completed_transfer, shown_transfer, transports_message, TransferLog},
    plot::format_value,
    trace_projection::same_identity,
    trace_signals::{decode_frame, decode_transfer, FrameSignals, SignalEntry, SignalValue},
    uds_frames,
};

/// Most changes listed in one cell; the rest are counted.
pub(crate) const MAX_LISTED: usize = 3;
/// Most signals compared per frame; more are reported as not compared.
const MAX_COMPARED: usize = 64;
/// Cell of the reference itself.
const REFERENCE: &str = "Reference";
/// Cell of a frame that cannot be compared with the reference.
pub(crate) const OTHER_MESSAGE: &str = "Other message";
const NOT_KEPT: &str = "the data of this service is not kept";
/// Why a message of several frames has no comparison.
pub(crate) const NO_PREVIOUS_MESSAGE: &str = "no complete message before this one";
/// Cell of a frame whose message is compared at its last frame.
const PART_OF_MESSAGE: &str = "\u{2014}";

/// Result of comparing a frame with the previous occurrence of its message.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Change {
    /// The comparison is not possible; the reason is shown.
    Unknown(String),
    /// Every compared value is equal.
    Unchanged,
    /// At least one value differs; the listed changes, then the count of
    /// further changes and of values that could not be compared.
    Changed {
        listed: Vec<String>,
        more: usize,
        unknown: usize,
    },
}

impl Change {
    /// Cell text.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Unknown(reason) => format!("Unknown: {reason}"),
            Self::Unchanged => "Unchanged".to_owned(),
            Self::Changed {
                listed,
                more,
                unknown,
            } => {
                let mut text = listed.join("; ");
                if *more > 0 {
                    text.push_str(&format!("; +{more} more"));
                }
                if *unknown > 0 {
                    text.push_str(&format!("; {unknown} unknown"));
                }
                text
            }
        }
    }

    /// Whether at least one value changed.
    pub(crate) const fn is_changed(&self) -> bool {
        matches!(self, Self::Changed { .. })
    }
}

/// Change of a Fixed row since its previous occurrence; unavailable history
/// between the two makes it Unknown rather than a comparison across the gap.
/// A J1939 message of several frames is compared at its last frame with the
/// same message before it, a diagnostic answer with the last one to the same
/// request.
pub(crate) fn row_change(
    slots: &[DbcSlot],
    transfers: Option<&TransferLog>,
    row: &crate::trace_projection::TraceRow<'_>,
) -> Change {
    if transports_message(slots, row.event) {
        let Some(transfer) = completed_transfer(transfers, row.event) else {
            return Change::Unknown("only the last frame of a message is compared".to_owned());
        };
        let (Some(before), Some(after)) = (transfer.previous(), transfer.payload()) else {
            return Change::Unknown(NO_PREVIOUS_MESSAGE.to_owned());
        };
        let decoded =
            [before, after].map(|data| decode_transfer(slots, &transfer, data, MAX_COMPARED));
        return decoded_change(decoded, before, after);
    }
    if uds_frames::transports_diagnostics(transfers, row.event) {
        let Some((after, before)) = uds_frames::completed(transfers, row.event) else {
            return Change::Unknown("the answer is compared at its last frame".to_owned());
        };
        let Some(after) = &after.messages else {
            return Change::Unknown(NOT_KEPT.to_owned());
        };
        return match before.as_ref().and_then(|before| before.messages.as_ref()) {
            Some(before) => answer_change(before, after),
            None => Change::Unknown("the same request was not sent before".to_owned()),
        };
    }
    if row.previous.is_some() && row.gap_since_previous {
        return Change::Unknown("history gap since the previous occurrence".to_owned());
    }
    compare(slots, row.previous, row.event)
}

/// Change of one pinned `signal` of `message` in a Fixed row since the
/// previous occurrence: previous value, current value and, for compatible
/// numeric values, their delta. Same fences as [`row_change`].
pub(crate) fn signal_row_change(
    slots: &[DbcSlot],
    row: &crate::trace_projection::TraceRow<'_>,
    message: &str,
    signal: &str,
) -> Change {
    let previous = match comparable_previous(row) {
        Ok(previous) => previous,
        Err(change) => return change,
    };
    let entry = |event: &Observed<CanFrame>| match decode_frame(slots, event, usize::MAX) {
        FrameSignals::Matched {
            message: name,
            entries,
            frame_error: None,
            ..
        } if name == message => Ok(entries.into_iter().find(|entry| entry.name == signal)),
        FrameSignals::Matched {
            frame_error: Some(error),
            ..
        } => Err(format!("undecodable ({error})")),
        _ => Err("DBC definition differs".to_owned()),
    };
    match (entry(previous), entry(row.event)) {
        (Ok(Some(old)), Ok(Some(new))) => match compare_signal_entries(&old, &new) {
            Ok(comparison) if !comparison.changed => Change::Unchanged,
            Ok(comparison) => Change::Changed {
                listed: vec![comparison.transition("").trim_start().to_owned()],
                more: 0,
                unknown: 0,
            },
            Err(reason) => Change::Unknown(reason.to_owned()),
        },
        (Ok(_), Ok(_)) => Change::Unknown("signal inactive or missing".to_owned()),
        (Err(reason), _) | (_, Err(reason)) => Change::Unknown(reason),
    }
}

/// Previous observation eligible for signal comparison on this page.
/// Reuses the same spill-gap, identity and clock fences as the row and pin paths.
pub(crate) fn comparable_previous<'a>(
    row: &crate::trace_projection::TraceRow<'a>,
) -> Result<&'a Observed<CanFrame>, Change> {
    if row.previous.is_some() && row.gap_since_previous {
        return Err(Change::Unknown(
            "history gap since the previous occurrence".to_owned(),
        ));
    }
    continuity(row.previous, row.event)
}

/// The previous occurrence when it can be compared with `event`, otherwise
/// the Unknown reason.
fn continuity<'a>(
    previous: Option<&'a Observed<CanFrame>>,
    event: &Observed<CanFrame>,
) -> Result<&'a Observed<CanFrame>, Change> {
    let Some(previous) = previous else {
        return Err(Change::Unknown(
            "no previous occurrence on this page".to_owned(),
        ));
    };
    if !same_identity(previous, event) {
        return Err(Change::Unknown("different message".to_owned()));
    }
    if previous.timestamp.domain != event.timestamp.domain {
        return Err(Change::Unknown("clock changed".to_owned()));
    }
    if previous.timestamp.resolution != event.timestamp.resolution {
        return Err(Change::Unknown("clock resolution changed".to_owned()));
    }
    let Some(delta) = event.timestamp.delta_ticks(previous.timestamp) else {
        return Err(Change::Unknown("clock discontinuity".to_owned()));
    };
    // A reference can be newer than the selected occurrence. Check the
    // direction against capture sequence, not against argument order.
    if (previous.id.sequence < event.id.sequence && delta < 0)
        || (previous.id.sequence > event.id.sequence && delta > 0)
    {
        return Err(Change::Unknown(
            "timestamp contradicts capture order".to_owned(),
        ));
    }
    Ok(previous)
}

/// Compares `event` with `previous`, the preceding frame of the same message
/// identity, through the enabled DBC definitions `slots`.
pub(crate) fn compare(
    slots: &[DbcSlot],
    previous: Option<&Observed<CanFrame>>,
    event: &Observed<CanFrame>,
) -> Change {
    let previous = match continuity(previous, event) {
        Ok(previous) => previous,
        Err(change) => return change,
    };
    decoded_change(
        [previous, event].map(|event| decode_frame(slots, event, MAX_COMPARED)),
        previous.value.data(),
        event.value.data(),
    )
}

/// What `event` shows against a chosen reference frame. If both belong to
/// messages of several frames, the whole messages are compared. The result
/// stands at the last frame, like the name of a message.
pub(crate) fn reference_text(
    slots: &[DbcSlot],
    transfers: Option<&TransferLog>,
    reference: &Observed<CanFrame>,
    event: &Observed<CanFrame>,
) -> String {
    let both = [reference, event].map(|event| shown_transfer(slots, transfers, event));
    if let [Some(old), Some(new)] = &both {
        if let (Some(before), Some(after)) = (old.payload(), new.payload()) {
            return if std::ptr::eq(&**old, &**new) {
                REFERENCE.to_owned()
            } else if !old.same_message(new) {
                OTHER_MESSAGE.to_owned()
            } else if new.completed_by(event).is_none() {
                PART_OF_MESSAGE.to_owned()
            } else {
                let decoded = [(old, before), (new, after)]
                    .map(|(transfer, data)| decode_transfer(slots, transfer, data, MAX_COMPARED));
                decoded_change(decoded, before, after).text()
            };
        }
    }
    let both = [reference, event].map(|event| transfers?.uds.exchange(event));
    if let [Some(old), Some(new)] = &both {
        return if std::ptr::eq(&**old, &**new) {
            REFERENCE.to_owned()
        } else if old.route != new.route {
            OTHER_MESSAGE.to_owned()
        } else if new.frames.last() != Some(&event.id) {
            PART_OF_MESSAGE.to_owned()
        } else {
            exchange_text(old, new)
        };
    }
    if reference.id == event.id {
        REFERENCE.to_owned()
    } else if !same_identity(reference, event) {
        OTHER_MESSAGE.to_owned()
    } else {
        compare(slots, Some(reference), event).text()
    }
}

/// Difference of two diagnostic requests to one ECU.
fn exchange_text(old: &Exchange, new: &Exchange) -> String {
    const OTHER_REQUEST: &str = "Other request";
    if old.request != new.request {
        return OTHER_REQUEST.to_owned();
    }
    let (Some(before), Some(after)) = (&old.messages, &new.messages) else {
        return Change::Unknown(NOT_KEPT.to_owned()).text();
    };
    if before.request != after.request {
        return OTHER_REQUEST.to_owned();
    }
    answer_change(before, after).text()
}

/// Difference of the answers to the same request.
fn answer_change(before: &Messages, after: &Messages) -> Change {
    let changed = |text: &str| Change::Changed {
        listed: vec![text.to_owned()],
        more: 0,
        unknown: 0,
    };
    match (&before.response, &after.response) {
        (Some(before), Some(after)) => payload_change(before, after),
        (None, None) => Change::Unchanged,
        (None, Some(_)) => changed("Answer instead of none"),
        (Some(_), None) => changed("No answer"),
    }
}

/// Compares two decoded messages, or their payloads if no DBC defines them.
fn decoded_change(decoded: [FrameSignals; 2], before: &[u8], after: &[u8]) -> Change {
    let [old, new] = decoded;
    match (old, new) {
        (FrameSignals::NoMatch, FrameSignals::NoMatch) => payload_change(before, after),
        (
            FrameSignals::Matched {
                message: before_message,
                entries: before,
                truncated: before_truncated,
                frame_error: None,
                ..
            },
            FrameSignals::Matched {
                message,
                entries: after,
                truncated,
                frame_error: None,
                ..
            },
        ) if before_message == message => {
            signal_change(&before, &after, before_truncated.max(truncated))
        }
        (
            FrameSignals::Matched {
                frame_error: Some(error),
                ..
            },
            _,
        )
        | (
            _,
            FrameSignals::Matched {
                frame_error: Some(error),
                ..
            },
        ) => Change::Unknown(format!("undecodable ({error})")),
        _ => Change::Unknown("DBC definition differs".to_owned()),
    }
}

/// Byte differences of two payloads of one raw identity.
fn payload_change(before: &[u8], after: &[u8]) -> Change {
    let mut changes = Vec::new();
    if before.len() != after.len() {
        changes.push(format!("Length {}→{}", before.len(), after.len()));
    }
    for (index, (old, new)) in before.iter().zip(after).enumerate() {
        if old != new {
            changes.push(format!(
                "Byte {index} {old:02X}→{new:02X} (bits {})",
                changed_bits(old ^ new)
            ));
        }
    }
    listed(changes, 0)
}

/// Bit positions set in `mask`, lowest first.
fn changed_bits(mask: u8) -> String {
    (0..8)
        .filter(|bit| mask & (1 << bit) != 0)
        .map(|bit| bit.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Signal transitions of two decodes of one DBC message.
fn signal_change(before: &[SignalEntry], after: &[SignalEntry], truncated: usize) -> Change {
    let mut changes = Vec::new();
    let mut unknown = truncated;
    for entry in after {
        let previous = before.iter().find(|candidate| candidate.name == entry.name);
        match previous.and_then(|old| compare_signal_entries(old, entry).ok()) {
            Some(comparison) if !comparison.changed => {}
            Some(comparison) => changes.push(comparison.transition(&entry.name)),
            // Inactive (multiplexed), invalid or newly present: not comparable.
            None => unknown += 1,
        }
    }
    unknown += before
        .iter()
        .filter(|old| !after.iter().any(|new| new.name == old.name))
        .count();
    if changes.is_empty() {
        return if unknown > 0 {
            Change::Unknown(format!("{unknown} signal(s) not comparable"))
        } else {
            Change::Unchanged
        };
    }
    listed(changes, unknown)
}

/// A physical difference or a symbolic value-table transition.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SignalDelta {
    Numeric(f64),
    Symbolic,
}

/// Comparison data shared by message summaries and signal rows.
/// Borrowed from the already decoded entries; no repeated decoding or
/// display-string parsing is needed by consumers.
#[derive(Debug, PartialEq)]
pub(crate) struct SignalComparison<'a> {
    pub(crate) previous: &'a SignalValue,
    pub(crate) current: &'a SignalValue,
    pub(crate) unit: &'a str,
    pub(crate) delta: SignalDelta,
    pub(crate) changed: bool,
}

/// Compares two active signals of the same interpretation. The caller must
/// establish frame continuity and interpretation compatibility first.
pub(crate) fn compare_signal_entries<'a>(
    previous: &'a SignalEntry,
    current: &'a SignalEntry,
) -> Result<SignalComparison<'a>, &'static str> {
    if previous.name != current.name || previous.unit != current.unit {
        return Err("signal definition differs");
    }
    let old = previous.outcome.as_ref().map_err(|_| "value invalid")?;
    let new = current.outcome.as_ref().map_err(|_| "value invalid")?;
    if !old.numeric.is_finite() || !new.numeric.is_finite() {
        return Err("value invalid");
    }
    let delta = if old.label.is_some() || new.label.is_some() {
        SignalDelta::Symbolic
    } else {
        let delta = new.numeric - old.numeric;
        if !delta.is_finite() {
            return Err("numeric delta not finite");
        }
        SignalDelta::Numeric(delta)
    };
    Ok(SignalComparison {
        previous: old,
        current: new,
        unit: &current.unit,
        delta,
        changed: old.raw != new.raw,
    })
}

impl SignalComparison<'_> {
    /// Compact existing message/pin cell presentation of the structured data.
    fn transition(&self, name: &str) -> String {
        match self.delta {
            SignalDelta::Symbolic => {
                let previous = self
                    .previous
                    .label
                    .as_deref()
                    .unwrap_or(&self.previous.physical);
                let current = self
                    .current
                    .label
                    .as_deref()
                    .unwrap_or(&self.current.physical);
                format!("{name} {previous}→{current}")
            }
            SignalDelta::Numeric(delta) => {
                let unit = if self.unit.is_empty() {
                    String::new()
                } else {
                    format!(" {}", self.unit)
                };
                // Do not display identical rounded endpoints beside a
                // nonzero difference.
                let (previous, current) =
                    if self.previous.physical == self.current.physical && delta != 0.0 {
                        (
                            self.previous.numeric.to_string(),
                            self.current.numeric.to_string(),
                        )
                    } else {
                        (
                            self.previous.physical.clone(),
                            self.current.physical.clone(),
                        )
                    };
                let sign = if delta > 0.0 { "+" } else { "" };
                format!(
                    "{name} {previous}→{current}{unit} (Δ{sign}{})",
                    format_value(delta)
                )
            }
        }
    }
}

fn listed(changes: Vec<String>, unknown: usize) -> Change {
    if changes.is_empty() {
        return Change::Unchanged;
    }
    let more = changes.len().saturating_sub(MAX_LISTED);
    Change::Changed {
        listed: changes.into_iter().take(MAX_LISTED).collect(),
        more,
        unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    fn frame(id: u16, data: &[u8]) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: 1,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                0,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Host,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                u8::try_from(data.len()).unwrap(),
                data,
            )
            .unwrap(),
        }
    }

    fn value(physical: &str, raw: &str, label: Option<&str>) -> SignalValue {
        SignalValue {
            physical: physical.to_owned(),
            numeric: physical.parse().unwrap(),
            raw: raw.to_owned(),
            raw_hex: String::new(),
            label: label.map(str::to_owned),
        }
    }

    fn entry(name: &str, unit: &str, outcome: Result<SignalValue, String>) -> SignalEntry {
        SignalEntry {
            name: name.to_owned(),
            unit: unit.to_owned(),
            layout: canexus_core::dbc::signal::DbcSignalLayout::new(
                0,
                8,
                canexus_core::dbc::signal::DbcByteOrder::Intel,
                canexus_core::dbc::signal::DbcSignedness::Unsigned,
            )
            .unwrap(),
            outcome,
        }
    }

    #[test]
    fn payload_changes_name_bytes_bits_and_length() {
        assert_eq!(payload_change(&[1, 2], &[1, 2]), Change::Unchanged);
        let change = payload_change(&[0x10, 0x01, 0xFF], &[0x10, 0x05]);
        assert_eq!(change.text(), "Length 3→2; Byte 1 01→05 (bits 2)");
        let many = payload_change(&[0; 8], &[1; 8]);
        assert!(many.text().ends_with("; +5 more"), "{}", many.text());
        assert!(many.is_changed());
    }

    #[test]
    fn signals_report_numeric_deltas_enum_transitions_and_unknowns() {
        let before = vec![
            entry("Speed", "km/h", Ok(value("10", "100", None))),
            entry("Mode", "", Ok(value("1", "1", Some("Eco")))),
            entry("Temp", "°C", Ok(value("20", "20", None))),
            entry("Mux", "", Err("inactive (multiplexed)".to_owned())),
        ];
        let after = vec![
            entry("Speed", "km/h", Ok(value("12.5", "125", None))),
            entry("Mode", "", Ok(value("2", "2", Some("Sport")))),
            entry("Temp", "°C", Ok(value("20", "20", None))),
            entry("Mux", "", Ok(value("3", "3", None))),
        ];
        let change = signal_change(&before, &after, 0);
        assert_eq!(
            change.text(),
            "Speed 10→12.5 km/h (Δ+2.5); Mode Eco→Sport; 1 unknown"
        );
        // Equal values are unchanged only when every signal is comparable.
        assert_eq!(
            signal_change(&before[..3], &before[..3], 0),
            Change::Unchanged
        );
        assert!(matches!(
            signal_change(&before, &before, 0),
            Change::Unknown(reason) if reason.contains("1 signal")
        ));
        assert!(matches!(
            signal_change(&before[..1], &before[..1], 2),
            Change::Unknown(_)
        ));
        let down = signal_change(&after[..1], &before[..1], 0);
        assert_eq!(down.text(), "Speed 12.5→10 km/h (Δ-2.5)");
    }

    #[test]
    fn signal_comparison_preserves_unrounded_physical_delta() {
        let old = entry("Fine", "V", Ok(value("1", "100", None)));
        let mut next = value("1", "101", None);
        next.numeric = 1.00000001;
        let new = entry("Fine", "V", Ok(next));
        let comparison = compare_signal_entries(&old, &new).unwrap();
        assert!(comparison.changed);
        let SignalDelta::Numeric(delta) = comparison.delta else {
            panic!("expected numeric delta");
        };
        assert!((delta - 1e-8).abs() < 1e-15);
        assert!(comparison.transition("Fine").contains("1→1.00000001"));
        assert!(comparison.transition("Fine").contains("Δ+1.0000e-8"));
    }

    #[test]
    fn signal_comparison_separates_symbolic_and_incompatible_values() {
        let old = entry("Mode", "", Ok(value("0", "0", Some("Off"))));
        let new = entry("Mode", "", Ok(value("1", "1", Some("On"))));
        let comparison = compare_signal_entries(&old, &new).unwrap();
        assert_eq!(comparison.delta, SignalDelta::Symbolic);
        assert_eq!(comparison.previous.label.as_deref(), Some("Off"));
        assert_eq!(comparison.current.label.as_deref(), Some("On"));
        assert_eq!(comparison.transition("Mode"), "Mode Off→On");

        let wrong_unit = entry("Mode", "V", Ok(value("1", "1", None)));
        assert_eq!(
            compare_signal_entries(&old, &wrong_unit).unwrap_err(),
            "signal definition differs"
        );
        let invalid = entry("Mode", "", Err("inactive".to_owned()));
        assert_eq!(
            compare_signal_entries(&old, &invalid).unwrap_err(),
            "value invalid"
        );
    }

    #[test]
    fn comparisons_reject_clock_boundaries_for_rows_pins_and_references() {
        let mut earlier = frame(0x123, &[1, 2]);
        earlier.timestamp.ticks = 10;
        let mut later = frame(0x123, &[1, 3]);
        later.id.sequence = 2;
        later.timestamp.ticks = 20;

        let mut resolution_changed = later;
        resolution_changed.timestamp.resolution = TimestampResolution::new(2, 1).unwrap();
        let mut reset = later;
        reset.timestamp.quality = TimestampQuality::Discontinuous;
        let mut earlier_reset = earlier;
        earlier_reset.timestamp.quality = TimestampQuality::Discontinuous;
        let mut regressed = later;
        regressed.timestamp.ticks = 9;

        for (old, new, reason) in [
            (earlier, resolution_changed, "clock resolution changed"),
            (earlier, reset, "clock discontinuity"),
            (earlier_reset, later, "clock discontinuity"),
            (earlier, regressed, "timestamp contradicts capture order"),
        ] {
            let expected = Change::Unknown(reason.to_owned());
            assert_eq!(compare(&[], Some(&old), &new), expected);
            assert_eq!(compare(&[], Some(&new), &old), expected);

            let mut row = crate::trace_projection::TraceRow::new(&new);
            row.previous = Some(&old);
            assert_eq!(row_change(&[], None, &row), expected);
            assert_eq!(signal_row_change(&[], &row, "Message", "Signal"), expected);
        }
    }

    #[test]
    fn comparisons_accept_equal_ticks_and_reverse_reference_order() {
        let mut earlier = frame(0x123, &[1, 2]);
        earlier.timestamp.ticks = 10;
        let mut later = frame(0x123, &[1, 3]);
        later.id.sequence = 2;
        later.timestamp.ticks = 20;

        assert!(compare(&[], Some(&earlier), &later).is_changed());
        assert!(compare(&[], Some(&later), &earlier).is_changed());
        later.timestamp.ticks = earlier.timestamp.ticks;
        assert!(compare(&[], Some(&earlier), &later).is_changed());
        assert!(compare(&[], Some(&later), &earlier).is_changed());
    }

    #[test]
    fn missing_previous_is_unknown_not_unchanged() {
        let frame = frame(0x123, &[1, 2]);
        assert_eq!(
            compare(&[], None, &frame),
            Change::Unknown("no previous occurrence on this page".to_owned())
        );
        let mut other_clock = frame;
        other_clock.timestamp = EventTimestamp::new(
            0,
            ClockDomainId::new(9),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Host,
            TimestampQuality::Uncorrelated,
        );
        assert!(matches!(
            compare(&[], Some(&other_clock), &frame),
            Change::Unknown(reason) if reason == "clock changed"
        ));
        assert_eq!(compare(&[], Some(&frame), &frame), Change::Unchanged);
        let changed = self::frame(0x123, &[1, 3]);
        assert_eq!(
            compare(&[], Some(&frame), &changed).text(),
            "Byte 1 02→03 (bits 0)"
        );
        let other = self::frame(0x124, &[1, 2]);
        assert!(matches!(
            compare(&[], Some(&other), &frame),
            Change::Unknown(_)
        ));
    }
}
