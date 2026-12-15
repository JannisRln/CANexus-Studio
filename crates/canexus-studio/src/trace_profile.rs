//! Trace presentation profiles and the semantic inline summary
//! (DEV-025, REQ-TRACE-061/062/063).
//!
//! A profile changes only how one Trace view presents the frames it already
//! has: which columns it shows and how a row is interpreted. It never
//! changes capture, recording, event order, filters or another view.

use canexus_core::{can::CanFrame, event::Observed};
use serde::{Deserialize, Serialize};

use crate::dbc_library::DbcSlot;
use crate::trace_controls::Column;
use crate::trace_projection::TraceMode;
use crate::trace_signals::{decode_frame, FrameSignals};

/// Presentation profile of one Trace view; independent of the
/// Chronological/Fixed mode.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TraceProfile {
    /// Symbolic message and compact decoded interpretation first.
    Semantic,
    /// The existing frame rows and the user's own column layout.
    #[default]
    Classic,
    /// Every source frame with identifier, type, lengths and bytes.
    Raw,
}

impl TraceProfile {
    /// Every profile, in selector order.
    pub(crate) const ALL: [Self; 3] = [Self::Semantic, Self::Classic, Self::Raw];

    /// Selector text.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Semantic => "Semantic",
            Self::Classic => "Classic",
            Self::Raw => "Raw",
        }
    }

    /// One-line explanation for the selector tooltip.
    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Semantic => {
                "Message names and decoded signal values first; frames without a DBC \
                 definition show their identifier, bytes and the reason."
            }
            Self::Classic => "The frame columns and the column layout of this view.",
            Self::Raw => "Source frames with identifier, type, DLC, length and bytes.",
        }
    }

    /// Fixed columns of the profile in `mode`, or `None` for Classic, which
    /// uses the view's own column layout. Sequence always leads, so selection,
    /// keyboard navigation and the first-retained ordering keep working.
    pub(crate) fn columns(self, mode: TraceMode) -> Option<&'static [Column]> {
        match (self, mode) {
            (Self::Classic, _) => None,
            (Self::Semantic, TraceMode::Chronological) => Some(&[
                Column::Sequence,
                Column::Time,
                Column::Delta,
                Column::Name,
                Column::Interpretation,
                Column::Channel,
                Column::Dir,
                Column::Id,
            ]),
            (Self::Semantic, TraceMode::Fixed) => Some(&[
                Column::Sequence,
                Column::Name,
                Column::Interpretation,
                Column::Cycle,
                Column::Count,
                Column::Channel,
                Column::Dir,
                Column::Id,
            ]),
            (Self::Raw, TraceMode::Chronological) => Some(&[
                Column::Sequence,
                Column::Time,
                Column::Channel,
                Column::Dir,
                Column::Id,
                Column::Format,
                Column::Flags,
                Column::Dlc,
                Column::Length,
                Column::Data,
            ]),
            (Self::Raw, TraceMode::Fixed) => Some(&[
                Column::Sequence,
                Column::Time,
                Column::Channel,
                Column::Dir,
                Column::Id,
                Column::Format,
                Column::Flags,
                Column::Dlc,
                Column::Length,
                Column::Data,
                Column::Count,
                Column::Cycle,
            ]),
        }
    }

    /// Whether message names fall back to the identifier (Semantic).
    pub(crate) const fn names_fall_back_to_id(self) -> bool {
        matches!(self, Self::Semantic)
    }
}

/// Collapsed-row summary of decoded signals (REQ-TRACE-063).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SummaryPolicy {
    /// No signal values in the collapsed row; expand for values.
    None,
    /// A short preview of the first defined signals.
    #[default]
    Selected,
    /// A bounded preview of every signal; the full set needs expansion.
    All,
}

impl SummaryPolicy {
    /// Every policy, in selector order.
    pub(crate) const ALL: [Self; 3] = [Self::None, Self::Selected, Self::All];

    /// Selector text.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Selected => "Selected",
            Self::All => "All",
        }
    }

    /// Signal values shown in a collapsed row.
    pub(crate) const fn limit(self) -> usize {
        match self {
            Self::None => 0,
            Self::Selected => SELECTED_SIGNALS,
            Self::All => ALL_SIGNALS,
        }
    }
}

/// Signals of the Selected preview without explicit bindings.
pub(crate) const SELECTED_SIGNALS: usize = 2;
/// Upper bound of the All preview; the collapsed row stays one line.
pub(crate) const ALL_SIGNALS: usize = 8;
/// Upper bound of the summary text in characters.
pub(crate) const MAX_SUMMARY_CHARS: usize = 240;
/// Payload bytes quoted in the fallback text of an unknown frame.
const FALLBACK_BYTES: usize = 8;

/// Interpretation cell of one frame: decoded signal preview, explicit
/// decoding failure or the undecoded fallback. Decodes only `event`; call it
/// for drawn rows.
pub(crate) fn interpretation(
    slots: &[DbcSlot],
    event: &Observed<CanFrame>,
    policy: SummaryPolicy,
) -> String {
    // One more signal than shown tells whether to report an overflow even
    // when the policy shows none.
    let limit = policy.limit();
    let text = match decode_frame(slots, event, limit.max(1)) {
        FrameSignals::NoMatch => fallback(event),
        FrameSignals::Matched {
            frame_error: Some(error),
            ..
        } => format!("Undecodable: {error}"),
        FrameSignals::Matched {
            entries, truncated, ..
        } => {
            let total = entries.len() + truncated;
            if total == 0 {
                "No signals defined".to_owned()
            } else if limit == 0 {
                format!("{total} signal(s); expand for values")
            } else {
                let shown = entries.len().min(limit);
                let mut text = entries[..shown]
                    .iter()
                    .map(|entry| entry.line())
                    .collect::<Vec<_>>()
                    .join(", ");
                let hidden = total - shown;
                if hidden > 0 {
                    text.push_str(&format!(" … +{hidden} more"));
                }
                text
            }
        }
    };
    bounded(text)
}

fn fallback(event: &Observed<CanFrame>) -> String {
    let data = event.value.data();
    let mut bytes = data
        .iter()
        .take(FALLBACK_BYTES)
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    if data.len() > FALLBACK_BYTES {
        bytes.push_str(" …");
    }
    if bytes.is_empty() {
        "No DBC definition; no payload".to_owned()
    } else {
        format!("No DBC definition; data {bytes}")
    }
}

fn bounded(text: String) -> String {
    if text.chars().count() <= MAX_SUMMARY_CHARS {
        return text;
    }
    let mut short: String = text.chars().take(MAX_SUMMARY_CHARS - 1).collect();
    short.push('…');
    short
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbc_library::{import_text, ChannelScope};
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };
    use std::sync::Arc;

    const DBC: &str = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\
        BO_ 256 Engine: 8 ECU\n\
         SG_ Speed : 0|16@1+ (0.5,0) [0|1000] \"km/h\" Vector__XXX\n\
         SG_ Gear : 16|8@1+ (1,0) [0|8] \"\" Vector__XXX\n\
         SG_ Mode : 24|8@1+ (1,0) [0|3] \"\" Vector__XXX\n\
        BO_ 257 Empty: 2 ECU\n\
        VAL_ 256 Mode 0 \"Off\" 1 \"Eco\" ;\n";

    fn slots() -> Vec<DbcSlot> {
        vec![DbcSlot {
            entry: Arc::new(
                import_text(
                    canexus_core::dbc::DbcSourceId::new(1),
                    "demo".into(),
                    None,
                    DBC,
                    false,
                )
                .unwrap(),
            ),
            scope: ChannelScope::All,
            enabled: true,
        }]
    }

    fn frame(id: u16, data: &[u8], flags: CanFrameFlags) -> Observed<CanFrame> {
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
                flags,
                // 64 payload bytes are DLC 15 on CAN FD.
                if data.len() == 64 {
                    15
                } else {
                    u8::try_from(data.len()).unwrap()
                },
                data,
            )
            .unwrap(),
        }
    }

    #[test]
    fn summary_policies_bound_the_collapsed_preview() {
        let slots = slots();
        let engine = frame(256, &[200, 0, 3, 1, 0, 0, 0, 0], CanFrameFlags::CLASSIC);
        assert_eq!(
            interpretation(&slots, &engine, SummaryPolicy::Selected),
            "Speed = 100 km/h, Gear = 3 … +1 more"
        );
        assert_eq!(
            interpretation(&slots, &engine, SummaryPolicy::All),
            "Speed = 100 km/h, Gear = 3, Mode = 1 (Eco)"
        );
        assert_eq!(
            interpretation(&slots, &engine, SummaryPolicy::None),
            "3 signal(s); expand for values"
        );
    }

    #[test]
    fn unknown_empty_and_undecodable_frames_say_why() {
        let slots = slots();
        let unknown = frame(0x7FF, &[1, 2, 3, 4, 5, 6, 7, 8], CanFrameFlags::CLASSIC);
        assert_eq!(
            interpretation(&slots, &unknown, SummaryPolicy::Selected),
            "No DBC definition; data 01 02 03 04 05 06 07 08"
        );
        let empty = frame(0x7FF, &[], CanFrameFlags::CLASSIC);
        assert_eq!(
            interpretation(&slots, &empty, SummaryPolicy::Selected),
            "No DBC definition; no payload"
        );
        assert_eq!(
            interpretation(
                &slots,
                &frame(257, &[0, 0], CanFrameFlags::CLASSIC),
                SummaryPolicy::All
            ),
            "No signals defined"
        );
        let short = frame(256, &[1], CanFrameFlags::CLASSIC);
        let text = interpretation(&slots, &short, SummaryPolicy::Selected);
        assert!(text.contains("unavailable"), "{text}");
        // Without a DBC every frame falls back.
        assert!(interpretation(&[], &short, SummaryPolicy::All).starts_with("No DBC definition"));
    }

    #[test]
    fn long_fd_payloads_are_elided_in_the_fallback() {
        let data = [0xAB; 64];
        let fd = frame(0x7FF, &data, CanFrameFlags::FD);
        let text = interpretation(&[], &fd, SummaryPolicy::Selected);
        assert_eq!(text, "No DBC definition; data AB AB AB AB AB AB AB AB …");
        assert!(text.chars().count() <= MAX_SUMMARY_CHARS);
    }

    #[test]
    fn profiles_define_columns_per_mode_and_classic_keeps_the_layout() {
        assert_eq!(TraceProfile::Classic.columns(TraceMode::Fixed), None);
        for profile in [TraceProfile::Semantic, TraceProfile::Raw] {
            for mode in [TraceMode::Chronological, TraceMode::Fixed] {
                let columns = profile.columns(mode).unwrap();
                assert_eq!(columns[0], Column::Sequence, "{profile:?} {mode:?}");
                assert!(columns.iter().all(|column| column.applies_in(mode)));
                let mut unique = columns.to_vec();
                unique.sort_by_key(|column| format!("{column:?}"));
                unique.dedup();
                assert_eq!(unique.len(), columns.len());
            }
        }
        let semantic = TraceProfile::Semantic.columns(TraceMode::Fixed).unwrap();
        assert_eq!(&semantic[1..3], &[Column::Name, Column::Interpretation]);
        assert!(!TraceProfile::Raw
            .columns(TraceMode::Chronological)
            .unwrap()
            .contains(&Column::Interpretation));
        assert_eq!(TraceProfile::default(), TraceProfile::Classic);
        assert_eq!(SummaryPolicy::default(), SummaryPolicy::Selected);
    }
}
