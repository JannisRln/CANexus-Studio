//! Pinned signal rows of the Fixed semantic Trace (DEV-025, REQ-TRACE-065).
//!
//! A pin is an exact, view-local binding of one DBC signal of one message
//! identity (channel, identifier and frame format). It is resolved against
//! the rows the view already draws, so the view filter applies and no
//! history is decoded. A missing, inactive multiplexed, invalid or renamed
//! signal is shown with its reason and never replaced by a same-named
//! signal of another message. Pins never create events and never touch
//! capture, recording or another view.

use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, Observed},
};
use serde::{Deserialize, Serialize};

use crate::dbc_library::DbcSlot;
use crate::trace_profile::AgeReference;
use crate::trace_projection::TraceRow;
use crate::trace_signals::{decode_frame, find_message, FrameSignals};

/// Pins per view; bounds work per frame and the saved preferences.
pub(crate) const MAX_PINS: usize = 16;
/// Longest saved message or signal name.
const MAX_NAME: usize = 128;

/// A persisted signal binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignalPin {
    #[serde(with = "crate::channel_names")]
    pub(crate) channel: u32,
    pub(crate) id: u32,
    pub(crate) extended: bool,
    /// Message name when pinned; a different decoded name is reported.
    pub(crate) message: String,
    pub(crate) signal: String,
}

impl SignalPin {
    /// Binding for `signal` of the message `event` decodes to.
    pub(crate) fn new(event: &Observed<CanFrame>, message: &str, signal: &str) -> Self {
        let id = event.value.id();
        Self {
            channel: event.channel.get(),
            id: id.raw(),
            extended: id.is_extended(),
            message: message.to_owned(),
            signal: signal.to_owned(),
        }
    }

    fn valid_name(name: &str) -> bool {
        !name.trim().is_empty() && name.len() <= MAX_NAME && !name.chars().any(char::is_control)
    }

    /// Whether a loaded binding is well-formed.
    pub(crate) fn valid(&self) -> bool {
        let id = if self.extended {
            CanId::extended(self.id)
        } else {
            u16::try_from(self.id).ok().and_then(CanId::standard)
        };
        id.is_some() && Self::valid_name(&self.message) && Self::valid_name(&self.signal)
    }

    fn matches(&self, event: &Observed<CanFrame>) -> bool {
        let id = event.value.id();
        event.channel == ChannelId::new(self.channel)
            && id.raw() == self.id
            && id.is_extended() == self.extended
    }

    /// Identifier text in the Trace's usual hexadecimal form.
    pub(crate) fn id_text(&self) -> String {
        if self.extended {
            format!("{:08X}x", self.id)
        } else {
            format!("{:03X}", self.id)
        }
    }
}

/// Keeps only valid pins, without duplicates, at most [`MAX_PINS`].
pub(crate) fn sanitize(pins: Vec<SignalPin>) -> Vec<SignalPin> {
    let mut kept: Vec<SignalPin> = Vec::new();
    for pin in pins {
        if kept.len() < MAX_PINS && pin.valid() && !kept.contains(&pin) {
            kept.push(pin);
        }
    }
    kept
}

/// Adds `pin` unless present or the limit is reached; returns whether added.
pub(crate) fn add(pins: &mut Vec<SignalPin>, pin: SignalPin) -> bool {
    if pins.len() >= MAX_PINS || pins.contains(&pin) || !pin.valid() {
        return false;
    }
    pins.push(pin);
    true
}

/// Moves pin `index` one place up (`up`) or down; view-only.
pub(crate) fn shift(pins: &mut [SignalPin], index: usize, up: bool) {
    let other = if up {
        index.checked_sub(1)
    } else {
        index.checked_add(1).filter(|&other| other < pins.len())
    };
    if let Some(other) = other.filter(|_| index < pins.len()) {
        pins.swap(index, other);
    }
}

/// Display state of one pinned row.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PinValue {
    /// Decoded value text (with value-table label) and unit.
    Value { value: String, unit: String },
    /// The view draws no frame of the identity (filtered, not yet seen or
    /// evicted).
    NotInView,
    /// No enabled DBC defines the identity any more.
    NoDefinition,
    /// The identity now decodes as another message.
    Renamed(String),
    /// The message no longer defines the signal.
    Undefined,
    /// Defined, but not active for this frame's multiplexer value.
    Inactive,
    /// The signal or frame could not be decoded.
    Invalid(String),
}

impl PinValue {
    /// Cell text; every non-value state names its reason.
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Value { value, unit } if unit.is_empty() => value.clone(),
            Self::Value { value, unit } => format!("{value} {unit}"),
            Self::NotInView => "No frame in this view".to_owned(),
            Self::NoDefinition => "No DBC definition".to_owned(),
            Self::Renamed(name) => format!("Message is now {name}"),
            Self::Undefined => "Signal not defined".to_owned(),
            Self::Inactive => "Inactive (multiplexed)".to_owned(),
            Self::Invalid(reason) => format!("Invalid: {reason}"),
        }
    }

    pub(crate) const fn is_value(&self) -> bool {
        matches!(self, Self::Value { .. })
    }
}

/// One resolved pinned row.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PinnedRow {
    pub(crate) value: PinValue,
    /// Seconds since the source frame against the view's age reference.
    pub(crate) age_ns: Option<u64>,
    /// Previous → current value of the signal since the row's previous
    /// occurrence (REQ-TRACE-069); `None` without a source frame.
    pub(crate) change: Option<crate::trace_change::Change>,
    /// Sequence of the source frame, for selection.
    pub(crate) sequence: Option<u64>,
}

fn decode_pin(slots: &[DbcSlot], pin: &SignalPin, event: &Observed<CanFrame>) -> PinValue {
    let FrameSignals::Matched {
        message,
        entries,
        frame_error,
        ..
    } = decode_frame(slots, event, usize::MAX)
    else {
        return PinValue::NoDefinition;
    };
    if message != pin.message {
        return PinValue::Renamed(message);
    }
    if let Some(error) = frame_error {
        return PinValue::Invalid(error);
    }
    if let Some(entry) = entries.into_iter().find(|entry| entry.name == pin.signal) {
        return match entry.outcome {
            Ok(value) => PinValue::Value {
                value: match value.label {
                    Some(label) => format!("{} ({label})", value.physical),
                    None => value.physical,
                },
                unit: entry.unit,
            },
            Err(reason) => PinValue::Invalid(reason),
        };
    }
    let defined = find_message(slots, event.channel, event.value.id()).is_some_and(|(_, found)| {
        found
            .message
            .signals
            .iter()
            .any(|signal| signal.name == pin.signal)
    });
    if defined {
        PinValue::Inactive
    } else {
        PinValue::Undefined
    }
}

/// Resolves `pin` against the drawn rows: the newest drawn frame of its
/// exact identity. Decodes at most one frame.
pub(crate) fn resolve(
    slots: &[DbcSlot],
    rows: &[TraceRow<'_>],
    ages: &AgeReference,
    pin: &SignalPin,
) -> PinnedRow {
    let Some(row) = rows
        .iter()
        .filter(|row| pin.matches(row.event))
        .max_by_key(|row| row.event.id.sequence)
    else {
        return PinnedRow {
            value: PinValue::NotInView,
            age_ns: None,
            change: None,
            sequence: None,
        };
    };
    let event = row.event;
    PinnedRow {
        value: decode_pin(slots, pin, event),
        age_ns: ages.age_ns(&event.timestamp),
        change: Some(crate::trace_change::signal_row_change(
            slots,
            row,
            &pin.message,
            &pin.signal,
        )),
        sequence: Some(event.id.sequence),
    }
}

/// Signals the message of `event` defines, in definition order, with the
/// message name; empty without a DBC definition. Used by "Pin signal".
pub(crate) fn pin_candidates(
    slots: &[DbcSlot],
    event: &Observed<CanFrame>,
) -> Option<(String, Vec<String>)> {
    find_message(slots, event.channel, event.value.id()).map(|(_, found)| {
        (
            found.message.name.clone(),
            found
                .message
                .signals
                .iter()
                .map(|signal| signal.name.clone())
                .collect(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbc_library::{import_text, ChannelScope};
    use canexus_core::{
        can::CanFrameFlags,
        event::{EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };
    use std::sync::Arc;

    const DBC: &str = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\
        BO_ 256 Engine: 8 ECU\n\
         SG_ Speed : 0|16@1+ (0.5,0) [0|1000] \"km/h\" Vector__XXX\n\
         SG_ Mode : 24|8@1+ (1,0) [0|3] \"\" Vector__XXX\n\
        BO_ 512 Muxed: 8 ECU\n\
         SG_ Sel M : 0|8@1+ (1,0) [0|1] \"\" Vector__XXX\n\
         SG_ A m0 : 8|8@1+ (1,0) [0|255] \"\" Vector__XXX\n\
         SG_ B m1 : 8|8@1+ (1,0) [0|255] \"\" Vector__XXX\n\
        VAL_ 256 Mode 0 \"Off\" 1 \"Eco\" ;\n";

    fn library(text: &str) -> Vec<DbcSlot> {
        vec![DbcSlot {
            entry: Arc::new(
                import_text(
                    canexus_core::dbc::DbcSourceId::new(1),
                    "demo".into(),
                    None,
                    text,
                    false,
                )
                .unwrap(),
            ),
            scope: ChannelScope::All,
            enabled: true,
        }]
    }

    fn frame(sequence: u64, channel: u32, id: u16, data: &[u8], ticks: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(channel),
            timestamp: EventTimestamp::new(
                ticks,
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

    #[test]
    fn pins_resolve_exact_bindings_and_name_every_unavailable_state() {
        let slots = library(DBC);
        let engine = frame(7, 0, 0x100, &[200, 0, 0, 1, 0, 0, 0, 0], 1_000);
        let other_channel = frame(9, 1, 0x100, &[0, 0, 0, 0, 0, 0, 0, 0], 2_000);
        let muxed = frame(8, 0, 0x200, &[0, 5, 0, 0, 0, 0, 0, 0], 1_500);
        let events = [engine, other_channel, muxed];
        let rows: Vec<_> = events.iter().map(TraceRow::new).collect();
        let ages = AgeReference::from_timestamps(events.iter().map(|event| &event.timestamp));
        let speed = SignalPin::new(&events[0], "Engine", "Speed");
        let resolved = resolve(&slots, &rows, &ages, &speed);
        assert_eq!(resolved.value.text(), "100 km/h");
        assert_eq!(resolved.sequence, Some(7));
        assert_eq!(resolved.age_ns, Some(1_000));
        let mode = SignalPin::new(&events[0], "Engine", "Mode");
        assert_eq!(resolve(&slots, &rows, &ages, &mode).value.text(), "1 (Eco)");
        // Channel 1 has its own binding; the same name on channel 0 is not used.
        let speed_1 = SignalPin::new(&events[1], "Engine", "Speed");
        assert_eq!(
            resolve(&slots, &rows, &ages, &speed_1).value.text(),
            "0 km/h"
        );
        let mut absent = speed.clone();
        absent.channel = 5;
        assert_eq!(
            resolve(&slots, &rows, &ages, &absent).value,
            PinValue::NotInView
        );
        // Multiplexed signal B is defined but inactive for selector 0.
        let b = SignalPin::new(&events[2], "Muxed", "B");
        assert_eq!(resolve(&slots, &rows, &ages, &b).value, PinValue::Inactive);
        let a = SignalPin::new(&events[2], "Muxed", "A");
        assert_eq!(resolve(&slots, &rows, &ages, &a).value.text(), "5");
        let mut gone = speed.clone();
        gone.signal = "Torque".into();
        assert_eq!(
            resolve(&slots, &rows, &ages, &gone).value,
            PinValue::Undefined
        );
        // A DBC reload that renames the message is reported, not followed.
        let renamed = library(&DBC.replace("Engine", "Motor"));
        assert_eq!(
            resolve(&renamed, &rows, &ages, &speed).value.text(),
            "Message is now Motor"
        );
        assert_eq!(
            resolve(&[], &rows, &ages, &speed).value,
            PinValue::NoDefinition
        );
        // A short payload is invalid, not a stale value.
        let short = [frame(10, 0, 0x100, &[1], 3_000)];
        let short_rows: Vec<_> = short.iter().map(TraceRow::new).collect();
        assert!(matches!(
            resolve(&slots, &short_rows, &ages, &speed).value,
            PinValue::Invalid(_)
        ));
        assert_eq!(
            pin_candidates(&slots, &events[0]),
            Some(("Engine".into(), vec!["Speed".into(), "Mode".into()]))
        );
    }

    #[test]
    fn pins_show_previous_current_and_delta_since_the_previous_occurrence() {
        use crate::trace_projection::{fence_gaps, project_rows, TraceMode};
        let slots = library(DBC);
        let first = frame(1, 0, 0x100, &[200, 0, 0, 0, 0, 0, 0, 0], 1_000);
        let second = frame(2, 0, 0x100, &[210, 0, 0, 1, 0, 0, 0, 0], 2_000);
        let events = [first, second];
        let rows = project_rows(&events, TraceMode::Fixed);
        let ages = AgeReference::from_timestamps(events.iter().map(|event| &event.timestamp));
        let change = |pin: &SignalPin, rows: &[TraceRow<'_>]| {
            resolve(&slots, rows, &ages, pin).change.unwrap().text()
        };
        let speed = SignalPin::new(&first, "Engine", "Speed");
        assert_eq!(change(&speed, &rows), "100→105 km/h (Δ+5)");
        let mode = SignalPin::new(&first, "Engine", "Mode");
        assert_eq!(change(&mode, &rows), "Off→Eco");
        // Unchanged values say so; a single occurrence has no previous value.
        let same = [
            first,
            frame(2, 0, 0x100, &[200, 0, 0, 0, 0, 0, 0, 0], 2_000),
        ];
        assert_eq!(
            change(&speed, &project_rows(&same, TraceMode::Fixed)),
            "Unchanged"
        );
        assert!(
            change(&speed, &project_rows(&events[..1], TraceMode::Fixed)).starts_with("Unknown:")
        );
        // A history gap between the two occurrences is not compared across.
        let apart = [
            first,
            frame(5, 0, 0x100, &[210, 0, 0, 1, 0, 0, 0, 0], 2_000),
        ];
        let mut fenced = project_rows(&apart, TraceMode::Fixed);
        fence_gaps(
            &mut fenced,
            &[canexus_core::trace_spill::SpillGap {
                first_sequence: 2,
                last_sequence: 4,
                events: 3,
                reason: canexus_core::trace_spill::GapReason::QueueFull,
            }],
        );
        assert_eq!(
            change(&speed, &fenced),
            "Unknown: history gap since the previous occurrence"
        );
        // Inactive multiplexed signals and a missing definition are Unknown.
        let muxed = [
            frame(3, 0, 0x200, &[0, 5, 0, 0, 0, 0, 0, 0], 1_000),
            frame(4, 0, 0x200, &[0, 6, 0, 0, 0, 0, 0, 0], 2_000),
        ];
        let muxed_rows = project_rows(&muxed, TraceMode::Fixed);
        let b = SignalPin::new(&muxed[0], "Muxed", "B");
        assert!(change(&b, &muxed_rows).starts_with("Unknown:"));
        let a = SignalPin::new(&muxed[0], "Muxed", "A");
        assert_eq!(change(&a, &muxed_rows), "5→6 (Δ+1)");
        assert!(resolve(&[], &rows, &ages, &speed)
            .change
            .unwrap()
            .text()
            .starts_with("Unknown:"));
        // Without a source frame there is no change line at all.
        let mut absent = speed.clone();
        absent.channel = 5;
        assert!(resolve(&slots, &rows, &ages, &absent).change.is_none());
    }

    #[test]
    fn pin_lists_are_bounded_unique_and_reorder_without_loss() {
        let event = frame(1, 0, 0x100, &[0; 8], 0);
        let mut pins = Vec::new();
        assert!(add(&mut pins, SignalPin::new(&event, "Engine", "Speed")));
        assert!(!add(&mut pins, SignalPin::new(&event, "Engine", "Speed")));
        assert!(add(&mut pins, SignalPin::new(&event, "Engine", "Mode")));
        shift(&mut pins, 1, true);
        assert_eq!(pins[0].signal, "Mode");
        shift(&mut pins, 0, true);
        shift(&mut pins, 1, false);
        shift(&mut pins, 9, false);
        assert_eq!(pins[0].signal, "Mode");
        for index in 0..MAX_PINS {
            add(
                &mut pins,
                SignalPin::new(&event, "Engine", &format!("S{index}")),
            );
        }
        assert_eq!(pins.len(), MAX_PINS);
        let mut invalid = SignalPin::new(&event, "Engine", "Speed");
        invalid.id = 0x800;
        assert!(!invalid.valid());
        invalid.id = 0x100;
        invalid.signal = "bad\nname".into();
        let kept = sanitize(vec![
            invalid,
            pins[0].clone(),
            pins[0].clone(),
            pins[1].clone(),
        ]);
        assert_eq!(kept, pins[..2]);
        assert_eq!(pins[0].id_text(), "100");
    }
}
