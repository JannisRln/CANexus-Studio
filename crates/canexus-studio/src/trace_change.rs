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

use crate::{
    dbc_library::DbcSlot,
    plot::format_value,
    trace_projection::same_identity,
    trace_signals::{decode_frame, FrameSignals, SignalEntry},
};

/// Most changes listed in one cell; the rest are counted.
pub(crate) const MAX_LISTED: usize = 3;
/// Most signals compared per frame; more are reported as not compared.
const MAX_COMPARED: usize = 64;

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
pub(crate) fn row_change(slots: &[DbcSlot], row: &crate::trace_projection::TraceRow<'_>) -> Change {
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
    if row.previous.is_some() && row.gap_since_previous {
        return Change::Unknown("history gap since the previous occurrence".to_owned());
    }
    let previous = match continuity(row.previous, row.event) {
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
        (Ok(Some(old)), Ok(Some(new))) => match (&old.outcome, &new.outcome) {
            (Ok(old_value), Ok(new_value)) if old_value.raw == new_value.raw => Change::Unchanged,
            (Ok(old_value), Ok(new_value)) => Change::Changed {
                listed: vec![transition("", &new.unit, old_value, new_value)
                    .trim_start()
                    .to_owned()],
                more: 0,
                unknown: 0,
            },
            _ => Change::Unknown("value invalid".to_owned()),
        },
        (Ok(_), Ok(_)) => Change::Unknown("signal inactive or missing".to_owned()),
        (Err(reason), _) | (_, Err(reason)) => Change::Unknown(reason),
    }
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
    match (
        decode_frame(slots, previous, MAX_COMPARED),
        decode_frame(slots, event, MAX_COMPARED),
    ) {
        (FrameSignals::NoMatch, FrameSignals::NoMatch) => {
            payload_change(previous.value.data(), event.value.data())
        }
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
        match (previous.map(|previous| &previous.outcome), &entry.outcome) {
            (Some(Ok(old)), Ok(new)) if old.raw == new.raw => {}
            (Some(Ok(old)), Ok(new)) => {
                changes.push(transition(&entry.name, &entry.unit, old, new))
            }
            // Inactive (multiplexed), invalid or newly present: not comparable.
            _ => unknown += 1,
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

/// `Name old→new` with the value-table text for symbolic values and the
/// physical delta for numeric ones.
fn transition(
    name: &str,
    unit: &str,
    old: &crate::trace_signals::SignalValue,
    new: &crate::trace_signals::SignalValue,
) -> String {
    if old.label.is_some() || new.label.is_some() {
        let text = |value: &crate::trace_signals::SignalValue| {
            value
                .label
                .clone()
                .unwrap_or_else(|| value.physical.clone())
        };
        return format!("{name} {}→{}", text(old), text(new));
    }
    let unit = if unit.is_empty() {
        String::new()
    } else {
        format!(" {unit}")
    };
    let delta = old
        .physical
        .parse::<f64>()
        .ok()
        .zip(new.physical.parse::<f64>().ok())
        .map(|(old, new)| new - old)
        .filter(|delta| delta.is_finite());
    match delta {
        Some(delta) => {
            let sign = if delta > 0.0 { "+" } else { "" };
            format!(
                "{name} {}→{}{unit} (Δ{sign}{})",
                old.physical,
                new.physical,
                format_value(delta)
            )
        }
        None => format!("{name} {}→{}{unit}", old.physical, new.physical),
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
    use crate::trace_signals::SignalValue;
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
            raw: raw.to_owned(),
            label: label.map(str::to_owned),
        }
    }

    fn entry(name: &str, unit: &str, outcome: Result<SignalValue, String>) -> SignalEntry {
        SignalEntry {
            name: name.to_owned(),
            unit: unit.to_owned(),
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
            assert_eq!(row_change(&[], &row), expected);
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
