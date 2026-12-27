//! Trace presentation profiles and the semantic inline summary
//! (DEV-025, REQ-TRACE-061/062/063).
//!
//! A profile changes only how one Trace view presents the frames it already
//! has: which columns it shows and how a row is interpreted. It never
//! changes capture, recording, event order, filters or another view.

use canexus_core::plugin_host::trace_view::{self, Field, Source};
use canexus_core::{
    can::CanFrame,
    event::Observed,
    statistics::message_timing::TimeoutState,
    time::{EventTimestamp, TimestampQuality},
};
use serde::{Deserialize, Serialize};

use crate::dbc_library::DbcSlot;
use crate::msg_timing::TimingSnapshot;
use crate::trace_controls::Column;
use crate::trace_projection::TraceMode;
use crate::trace_signals::{decode_frame, decode_transfer, FrameSignals};

/// Presentation profile of one Trace view; independent of the
/// Chronological/Fixed mode.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TraceProfile {
    /// Symbolic message and compact decoded interpretation first.
    Semantic,
    /// The semantic rows with the exact source identifier and bytes in
    /// separate raw-evidence columns (REQ-TRACE-061/062).
    Combined,
    /// The existing frame rows and the user's own column layout.
    #[default]
    Classic,
    /// Every source frame with identifier, type, lengths and bytes.
    Raw,
}

impl TraceProfile {
    /// Every profile, in selector order.
    pub(crate) const ALL: [Self; 4] = [Self::Semantic, Self::Combined, Self::Classic, Self::Raw];

    /// Selector text.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Semantic => "Semantic",
            Self::Combined => "Combined",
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
            Self::Combined => {
                "Compact message list with identifier, name, DLC and data; expand a \
                 row for its signals or add interpretation columns."
            }
            Self::Classic => "The frame columns and the column layout of this view.",
            Self::Raw => "Source frames with identifier, type, DLC, length and bytes.",
        }
    }

    /// Fixed columns of the profile in `mode`, or `None` for Classic, which
    /// uses the view's own column layout. Includes [`opt_in_columns`], which
    /// stay hidden until switched on.
    pub(crate) fn columns(self, mode: TraceMode) -> Option<&'static [Column]> {
        match (self, mode) {
            (Self::Classic, _) => None,
            (Self::Semantic, TraceMode::Chronological) => Some(&[
                Column::Sequence,
                Column::Time,
                Column::Delta,
                Column::Name,
                Column::Interpretation,
                Column::Change,
                Column::Channel,
                Column::Dir,
                Column::Id,
            ]),
            (Self::Semantic, TraceMode::Fixed) => Some(&[
                Column::Sequence,
                Column::Name,
                Column::Interpretation,
                Column::Cycle,
                Column::Time,
                Column::Channel,
                Column::Dir,
                Column::Status,
                Column::Change,
                Column::Count,
                Column::Id,
            ]),
            // The familiar order of bus analyzers; opt-in evidence follows Data.
            (Self::Combined, TraceMode::Chronological) => Some(&[
                Column::Sequence,
                Column::Time,
                Column::Delta,
                Column::Channel,
                Column::Id,
                Column::Name,
                Column::Dir,
                Column::Dlc,
                Column::Length,
                Column::Data,
                Column::Interpretation,
                Column::Change,
            ]),
            (Self::Combined, TraceMode::Fixed) => Some(&[
                Column::Sequence,
                Column::Time,
                Column::Channel,
                Column::Id,
                Column::Name,
                Column::Dir,
                Column::Cycle,
                Column::Dlc,
                Column::Length,
                Column::Data,
                Column::Interpretation,
                Column::Change,
                Column::Status,
                Column::Count,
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
                Column::Change,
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
                Column::Change,
            ]),
        }
    }

    /// Whether the view has semantic rows: interpretation summary, Status
    /// references, pinned signals and per-message summary choices
    /// (Semantic and Combined; Combined only adds raw-evidence columns).
    pub(crate) const fn is_semantic(self) -> bool {
        matches!(self, Self::Semantic | Self::Combined)
    }

    /// Whether message names fall back to the identifier (semantic rows).
    pub(crate) const fn names_fall_back_to_id(self) -> bool {
        self.is_semantic()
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
/// Most messages with a per-view summary selection.
pub(crate) const MAX_CHOICES: usize = 64;

/// Signals the user chose for the collapsed summary of one exact message
/// identity (REQ-TRACE-063). Used by the Selected policy only; an
/// unavailable chosen signal shows its reason and is never substituted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryChoice {
    pub(crate) channel: u32,
    pub(crate) id: u32,
    pub(crate) extended: bool,
    pub(crate) message: String,
    pub(crate) signals: Vec<String>,
}

impl SummaryChoice {
    fn matches(&self, event: &Observed<CanFrame>) -> bool {
        let id = event.value.id();
        event.channel.get() == self.channel
            && id.raw() == self.id
            && id.is_extended() == self.extended
    }

    fn valid(&self) -> bool {
        let name = |text: &str| {
            !text.trim().is_empty() && text.len() <= 128 && !text.chars().any(char::is_control)
        };
        name(&self.message)
            && !self.signals.is_empty()
            && self.signals.len() <= ALL_SIGNALS
            && self.signals.iter().all(|signal| name(signal))
    }
}

/// The choice for `event`'s identity, if any.
pub(crate) fn choice_for<'a>(
    choices: &'a [SummaryChoice],
    event: &Observed<CanFrame>,
) -> Option<&'a SummaryChoice> {
    choices.iter().find(|choice| choice.matches(event))
}

/// Toggles `signal` in the summary choice of `event`'s message; removing the
/// last chosen signal returns the message to the default summary. Returns
/// false when the per-message or per-view limit prevents adding.
pub(crate) fn toggle_choice(
    choices: &mut Vec<SummaryChoice>,
    event: &Observed<CanFrame>,
    message: &str,
    signal: &str,
) -> bool {
    if let Some(index) = choices.iter().position(|choice| choice.matches(event)) {
        let choice = &mut choices[index];
        if choice.message != message {
            // A selection for a renamed message is replaced, not merged.
            choice.message = message.to_owned();
            choice.signals.clear();
        }
        if let Some(position) = choice.signals.iter().position(|name| name == signal) {
            choice.signals.remove(position);
            if choice.signals.is_empty() {
                choices.remove(index);
            }
            return true;
        }
        if choice.signals.len() >= ALL_SIGNALS {
            return false;
        }
        choice.signals.push(signal.to_owned());
        return true;
    }
    if choices.len() >= MAX_CHOICES {
        return false;
    }
    let id = event.value.id();
    choices.push(SummaryChoice {
        channel: event.channel.get(),
        id: id.raw(),
        extended: id.is_extended(),
        message: message.to_owned(),
        signals: vec![signal.to_owned()],
    });
    true
}

/// Columns hidden from one built-in profile, per mode (REQ-TRACE-072). Each
/// fixed-column profile keeps its own layout; Classic keeps the view's
/// column layout and has no entry.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ProfileLayout {
    pub(crate) profile: TraceProfile,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) chronological: Vec<Column>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) fixed: Vec<Column>,
    /// [`opt_in_columns`] switched on per mode.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) shown_chronological: Vec<Column>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) shown_fixed: Vec<Column>,
}

/// Columns `profile` offers but hides until switched on, so a new view shows
/// only what identifies and describes a message.
pub(crate) const fn opt_in_columns(profile: TraceProfile) -> &'static [Column] {
    match profile {
        TraceProfile::Combined => &[
            Column::Sequence,
            Column::Delta,
            Column::Length,
            Column::Interpretation,
            Column::Change,
            Column::Status,
            Column::Count,
        ],
        _ => &[Column::Sequence, Column::Delta, Column::Change],
    }
}

impl ProfileLayout {
    fn hidden(&self, mode: TraceMode) -> &Vec<Column> {
        match mode {
            TraceMode::Chronological => &self.chronological,
            TraceMode::Fixed => &self.fixed,
        }
    }

    fn hidden_mut(&mut self, mode: TraceMode) -> &mut Vec<Column> {
        match mode {
            TraceMode::Chronological => &mut self.chronological,
            TraceMode::Fixed => &mut self.fixed,
        }
    }

    fn opted_in(&self, mode: TraceMode) -> &Vec<Column> {
        match mode {
            TraceMode::Chronological => &self.shown_chronological,
            TraceMode::Fixed => &self.shown_fixed,
        }
    }

    fn opted_in_mut(&mut self, mode: TraceMode) -> &mut Vec<Column> {
        match mode {
            TraceMode::Chronological => &mut self.shown_chronological,
            TraceMode::Fixed => &mut self.shown_fixed,
        }
    }

    fn is_default(&self) -> bool {
        [TraceMode::Chronological, TraceMode::Fixed]
            .into_iter()
            .all(|mode| self.hidden(mode).is_empty() && self.opted_in(mode).is_empty())
    }
}

/// Columns of `profile` hidden in `mode`, including opt-in columns that are
/// not switched on.
pub(crate) fn hidden_columns(
    layouts: &[ProfileLayout],
    profile: TraceProfile,
    mode: TraceMode,
) -> Vec<Column> {
    let layout = layouts.iter().find(|layout| layout.profile == profile);
    profile
        .columns(mode)
        .unwrap_or_default()
        .iter()
        .copied()
        .filter(|column| {
            if opt_in_columns(profile).contains(column) {
                !layout.is_some_and(|layout| layout.opted_in(mode).contains(column))
            } else {
                layout.is_some_and(|layout| layout.hidden(mode).contains(column))
            }
        })
        .collect()
}

/// Shown columns of a fixed-column `profile` in `mode` (`None` for Classic).
/// The column order of the profile is kept.
pub(crate) fn shown_columns(
    layouts: &[ProfileLayout],
    profile: TraceProfile,
    mode: TraceMode,
) -> Option<Vec<Column>> {
    let hidden = hidden_columns(layouts, profile, mode);
    profile.columns(mode).map(|columns| {
        columns
            .iter()
            .copied()
            .filter(|column| !hidden.contains(column))
            .collect()
    })
}

/// Hides or shows `column` of `profile` in `mode`. Refuses columns the profile
/// does not have, no-ops and hiding the last column besides the opt-in ones.
pub(crate) fn set_hidden(
    layouts: &mut Vec<ProfileLayout>,
    profile: TraceProfile,
    mode: TraceMode,
    column: Column,
    hide: bool,
) -> bool {
    let Some(columns) = profile.columns(mode) else {
        return false;
    };
    let hidden = hidden_columns(layouts, profile, mode);
    if !columns.contains(&column) || hidden.contains(&column) == hide {
        return false;
    }
    let opt_in = opt_in_columns(profile).contains(&column);
    let remaining = columns
        .iter()
        .filter(|candidate| {
            !opt_in_columns(profile).contains(candidate) && !hidden.contains(candidate)
        })
        .count();
    if hide && !opt_in && remaining <= 1 {
        return false;
    }
    let index = match layouts.iter().position(|layout| layout.profile == profile) {
        Some(index) => index,
        None => {
            layouts.push(ProfileLayout {
                profile,
                ..ProfileLayout::default()
            });
            layouts.len() - 1
        }
    };
    // Only deviations from the default are stored.
    let (changed, add) = if opt_in {
        (layouts[index].opted_in_mut(mode), !hide)
    } else {
        (layouts[index].hidden_mut(mode), hide)
    };
    if add {
        changed.push(column);
    } else {
        changed.retain(|candidate| *candidate != column);
    }
    if layouts[index].is_default() {
        layouts.remove(index);
    }
    true
}

/// Restores the default columns of `profile` in `mode`.
pub(crate) fn reset_columns(
    layouts: &mut Vec<ProfileLayout>,
    profile: TraceProfile,
    mode: TraceMode,
) {
    if let Some(layout) = layouts.iter_mut().find(|layout| layout.profile == profile) {
        layout.hidden_mut(mode).clear();
        layout.opted_in_mut(mode).clear();
    }
    layouts.retain(|layout| !layout.is_default());
}

/// Keeps one layout per fixed-column profile with distinct hideable columns
/// of that profile, always leaving one regular column shown.
pub(crate) fn sanitize_layouts(layouts: Vec<ProfileLayout>) -> Vec<ProfileLayout> {
    let mut kept = Vec::new();
    let mut seen = Vec::new();
    for layout in layouts {
        if seen.contains(&layout.profile) {
            continue;
        }
        seen.push(layout.profile);
        for mode in [TraceMode::Chronological, TraceMode::Fixed] {
            for &column in layout.hidden(mode) {
                // Invalid, duplicate and last-column entries are refused.
                set_hidden(&mut kept, layout.profile, mode, column, true);
            }
            for &column in layout.opted_in(mode) {
                if opt_in_columns(layout.profile).contains(&column) {
                    set_hidden(&mut kept, layout.profile, mode, column, false);
                }
            }
        }
    }
    kept
}

/// Keeps valid, distinct choices, at most [`MAX_CHOICES`].
pub(crate) fn sanitize_choices(choices: Vec<SummaryChoice>) -> Vec<SummaryChoice> {
    let mut kept: Vec<SummaryChoice> = Vec::new();
    for choice in choices {
        let duplicate = kept.iter().any(|other| {
            other.channel == choice.channel
                && other.id == choice.id
                && other.extended == choice.extended
        });
        if kept.len() < MAX_CHOICES && choice.valid() && !duplicate {
            kept.push(choice);
        }
    }
    kept
}

/// Selected-policy summary of an explicit choice: the chosen signals in
/// order, each with its value or the reason it is unavailable.
fn chosen_summary(slots: &[DbcSlot], event: &Observed<CanFrame>, choice: &SummaryChoice) -> String {
    let FrameSignals::Matched {
        message,
        entries,
        frame_error,
        ..
    } = decode_frame(slots, event, usize::MAX)
    else {
        return fallback(event.value.data());
    };
    if let Some(error) = frame_error {
        return format!("Undecodable: {error}");
    }
    if message != choice.message {
        return format!(
            "Summary selection was for {}; message is now {message}",
            choice.message
        );
    }
    let defined = crate::trace_signals::find_message(slots, event.channel, event.value.id());
    choice
        .signals
        .iter()
        .map(
            |name| match entries.iter().find(|entry| &entry.name == name) {
                Some(entry) => entry.line(),
                None if defined.is_some_and(|(_, found)| {
                    found
                        .message
                        .signals
                        .iter()
                        .any(|signal| &signal.name == name)
                }) =>
                {
                    format!("{name} = inactive (multiplexed)")
                }
                None => format!("{name} = not defined"),
            },
        )
        .collect::<Vec<_>>()
        .join(", ")
}

/// Signal-filter text selecting frames whose `signal` equals its decoded
/// value in `event` (REQ-TRACE-063 "Filter by Signal"); `None` when the
/// signal is unavailable or the text would exceed the filter limit. Uses
/// the physical value, so the default interpretation and the usual
/// equality tolerance of the view's signal filter apply.
pub(crate) fn signal_filter_text(
    slots: &[DbcSlot],
    transfers: Option<&crate::j1939_transport::TransferLog>,
    event: &Observed<CanFrame>,
    signal: &str,
) -> Option<String> {
    let FrameSignals::Matched {
        message, entries, ..
    } = crate::j1939_transport::completed_signals(slots, transfers, event, usize::MAX)
        .unwrap_or_else(|| decode_frame(slots, event, usize::MAX))
    else {
        return None;
    };
    let value = entries
        .into_iter()
        .find(|entry| entry.name == signal)?
        .outcome
        .ok()?;
    let text = format!("{message}.{signal} = {}", value.physical);
    (text.chars().count() <= crate::trace_signal_filter::SIGNAL_FILTER_MAX).then_some(text)
}

pub(crate) fn interpretation(
    slots: &[DbcSlot],
    event: &Observed<CanFrame>,
    policy: SummaryPolicy,
    choices: &[SummaryChoice],
) -> String {
    if policy == SummaryPolicy::Selected {
        if let Some(choice) = choice_for(choices, event) {
            return bounded(chosen_summary(slots, event, choice));
        }
    }
    // One more signal than shown tells whether to report an overflow even
    // when the policy shows none.
    let limit = policy.limit();
    let decoded = decode_frame(slots, event, limit.max(1));
    bounded(signals_text(decoded, limit).unwrap_or_else(|| fallback(event.value.data())))
}

/// [`interpretation`] of a frame whose meaning comes from its protocol: UDS
/// exchanges, finished J1939 multi-frame messages (the signals on the last
/// frame, otherwise what the frame belongs to) and the messages that J1939
/// defines itself.
pub(crate) fn transfer_interpretation(
    view: &crate::trace_format::ViewContext<'_>,
    event: &Observed<CanFrame>,
) -> Option<String> {
    let undefined =
        view.message_name(event).is_none() && crate::xcp_names::name(view.xcp, event).is_none();
    if undefined {
        if let Some(canexus_plugin_uds::capture::TraceValue::Interpretation(x)) = view
            .transfers
            .and_then(|log| log.uds.field(Field::Interpretation, event))
        {
            return Some(bounded(crate::uds_live::summary(&x)));
        }
    }
    let Some(transfer) = crate::j1939_transport::shown_transfer(view.dbc, view.transfers, event)
    else {
        return undefined
            .then(|| crate::j1939_frames::text(view.dbc, event))
            .flatten()
            .map(bounded);
    };
    let text = match transfer.completed_by(event) {
        Some(payload) => {
            let limit = view.summary.limit();
            let decoded = decode_transfer(view.dbc, &transfer, payload, limit.max(1));
            // The row names the message, so its content comes first.
            signals_text(decoded, limit)
                .or_else(|| crate::j1939_frames::transferred_text(view.dbc, &transfer, payload))
                .unwrap_or_else(|| {
                    format!("{}: {}", transfer.note(view.dbc, event), fallback(payload))
                })
        }
        None => transfer.note(view.dbc, event),
    };
    Some(bounded(text))
}

/// The first `limit` signals as text; `None` without a message.
fn signals_text(decoded: FrameSignals, limit: usize) -> Option<String> {
    Some(match decoded {
        FrameSignals::NoMatch => return None,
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
    })
}

fn fallback(data: &[u8]) -> String {
    let mut bytes = data
        .iter()
        .take(FALLBACK_BYTES)
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    if data.len() > FALLBACK_BYTES {
        bytes.push_str(" …");
    }
    bytes
}

fn bounded(text: String) -> String {
    if text.chars().count() <= MAX_SUMMARY_CHARS {
        return text;
    }
    let mut short: String = text.chars().take(MAX_SUMMARY_CHARS - 1).collect();
    short.push('…');
    short
}

/// Clocks tracked by an [`AgeReference`]; frames of further clocks show no age.
const MAX_AGE_CLOCKS: usize = 16;

/// Newest timestamp per clock among the drawn Fixed rows: the reference of
/// their age. Ages of different clocks are never compared.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AgeReference {
    newest: Vec<EventTimestamp>,
}

impl AgeReference {
    /// Collects the newest comparable timestamp of each clock in `timestamps`.
    pub(crate) fn from_timestamps<'a>(
        timestamps: impl IntoIterator<Item = &'a EventTimestamp>,
    ) -> Self {
        let mut newest: Vec<EventTimestamp> = Vec::new();
        for timestamp in timestamps {
            if timestamp.quality == TimestampQuality::Discontinuous {
                continue;
            }
            if let Some(known) = newest.iter_mut().find(|known| same_clock(known, timestamp)) {
                if timestamp.ticks > known.ticks {
                    *known = *timestamp;
                }
            } else if newest.len() < MAX_AGE_CLOCKS {
                newest.push(*timestamp);
            }
        }
        Self { newest }
    }

    /// Nanoseconds from `timestamp` to the newest frame of its clock, or
    /// `None` for an unknown or discontinuous clock.
    pub(crate) fn age_ns(&self, timestamp: &EventTimestamp) -> Option<u64> {
        if timestamp.quality == TimestampQuality::Discontinuous {
            return None;
        }
        let newest = self
            .newest
            .iter()
            .find(|known| same_clock(known, timestamp))?;
        let ticks = newest.ticks.checked_sub(timestamp.ticks)?;
        u64::try_from(crate::trace_format::ticks_to_ns(
            i128::from(ticks),
            timestamp.resolution,
        ))
        .ok()
    }
}

fn same_clock(a: &EventTimestamp, b: &EventTimestamp) -> bool {
    a.domain == b.domain && a.resolution == b.resolution
}

/// Status cell of a Fixed Semantic row: the configured message timing state
/// of the DEV-032 table, or a dash when no timeout applies or the view does
/// not show the live position (`timing` is `None`).
pub(crate) fn timing_status(
    timing: Option<&TimingSnapshot>,
    event: &Observed<CanFrame>,
) -> &'static str {
    let Some(timing) = timing else {
        return "\u{2014}";
    };
    let id = event.value.id();
    let format = event.value.flags().format;
    let channel = event.channel.get();
    let Some(row) = timing
        .rows
        .iter()
        .find(|row| row.channel == channel && row.id == id && row.format == format)
    else {
        return "\u{2014}";
    };
    match row.state {
        TimeoutState::Exceeded => "Timeout",
        TimeoutState::WithinLimit => "OK",
        TimeoutState::Unknown if row.observations > 0 => "Unknown (gap)",
        _ => "\u{2014}",
    }
}

/// Host column drawing a plugin descriptor field (REQ-TRACE-067).
pub(crate) const fn field_column(field: Field) -> Column {
    match field {
        Field::Sequence => Column::Sequence,
        Field::Time => Column::Time,
        Field::Delta => Column::Delta,
        Field::Channel => Column::Channel,
        Field::Direction => Column::Dir,
        Field::Id => Column::Id,
        Field::Name => Column::Name,
        Field::Format => Column::Format,
        Field::Flags => Column::Flags,
        Field::Dlc => Column::Dlc,
        Field::Length => Column::Length,
        Field::Data => Column::Data,
        Field::Count => Column::Count,
        Field::Cycle => Column::Cycle,
        Field::Interpretation => Column::Interpretation,
        Field::Age => Column::Age,
        Field::Status => Column::Status,
    }
}

const fn descriptor_mode(mode: TraceMode) -> trace_view::Mode {
    match mode {
        TraceMode::Chronological => trace_view::Mode::Chronological,
        TraceMode::Fixed => trace_view::Mode::Fixed,
    }
}

/// A resolved plugin Trace View as the host draws it. The host still owns
/// rendering, sorting, filtering, selection and persistence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProviderView {
    pub(crate) plugin_id: String,
    pub(crate) view: trace_view::View,
}

impl ProviderView {
    /// Host columns in `mode`. Sequence is shown only when the view declares
    /// it, and then leads. A mode the view does not declare shows only the
    /// sequence, so the table is never empty.
    pub(crate) fn columns(&self, mode: TraceMode) -> Vec<Column> {
        let mode = descriptor_mode(mode);
        let mut columns = Vec::new();
        if self.view.supports(mode) {
            let mut plugin = 0;
            columns.extend(
                self.view
                    .columns_in(mode)
                    .map(|column| match &column.source {
                        Source::Field(field) => field_column(*field),
                        Source::Value(value) => {
                            plugin += 1;
                            Column::Plugin {
                                index: plugin - 1,
                                numeric: value.kind.numeric(),
                            }
                        }
                    }),
            );
            // Stable: only Sequence moves to the front.
            columns.sort_by_key(|&column| column != Column::Sequence);
        }
        if columns.is_empty() {
            columns.push(Column::Sequence);
        }
        columns
    }

    /// Header text of the descriptor, if any.
    pub(crate) fn title(&self, column: Column) -> Option<String> {
        let mut plugin = 0;
        self.view.columns.iter().find_map(|candidate| {
            let title = candidate.title.as_deref();
            match &candidate.source {
                Source::Field(field) if field_column(*field) == column => title.map(str::to_owned),
                Source::Field(_) => None,
                Source::Value(value) => {
                    plugin += 1;
                    matches!(column, Column::Plugin { index, .. } if index == plugin - 1)
                        .then(|| crate::trace_values::header(value, title))
                }
            }
        })
    }

    /// Whether the plugin computes any column of this view.
    pub(crate) fn computes_values(&self) -> bool {
        self.view.value_columns().next().is_some()
    }

    pub(crate) const fn summary(&self) -> SummaryPolicy {
        match self.view.summary {
            trace_view::Summary::None => SummaryPolicy::None,
            trace_view::Summary::Selected => SummaryPolicy::Selected,
            trace_view::Summary::All => SummaryPolicy::All,
        }
    }

    /// Selector and status text, naming the provider.
    pub(crate) fn label(&self) -> String {
        format!("{} ({})", self.view.title, self.plugin_id)
    }
}

/// Every view of the live catalogs, in provider then descriptor order.
pub(crate) fn provider_views(catalogs: &[trace_view::Catalog]) -> Vec<ProviderView> {
    catalogs
        .iter()
        .flat_map(|catalog| {
            catalog.views().iter().map(|view| ProviderView {
                plugin_id: catalog.plugin_id().to_owned(),
                view: view.clone(),
            })
        })
        .collect()
}

/// Resolution of a saved provider binding, or the reason for the built-in
/// fallback. The binding itself is never changed here.
pub(crate) fn resolve_provider(
    catalogs: &[trace_view::Catalog],
    binding: &trace_view::Binding,
) -> Result<ProviderView, String> {
    match trace_view::resolve(catalogs, binding) {
        trace_view::Resolution::Ready(view) => Ok(ProviderView {
            plugin_id: binding.plugin_id.clone(),
            view: view.clone(),
        }),
        trace_view::Resolution::MissingProvider => Err(format!(
            "Trace View provider {} is not active",
            binding.plugin_id
        )),
        trace_view::Resolution::MissingView => Err(format!(
            "{} no longer provides the Trace View {}",
            binding.plugin_id, binding.view_id
        )),
        trace_view::Resolution::IncompatibleSettings { saved, current } => Err(format!(
            "{} Trace View {} expects settings revision {current}, saved revision {saved}",
            binding.plugin_id, binding.view_id
        )),
    }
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
            interpretation(&slots, &engine, SummaryPolicy::Selected, &[]),
            "Speed = 100 km/h, Gear = 3 … +1 more"
        );
        assert_eq!(
            interpretation(&slots, &engine, SummaryPolicy::All, &[]),
            "Speed = 100 km/h, Gear = 3, Mode = 1 (Eco)"
        );
        assert_eq!(
            interpretation(&slots, &engine, SummaryPolicy::None, &[]),
            "3 signal(s); expand for values"
        );
    }

    #[test]
    fn unknown_frames_show_payload_without_dbc_notice() {
        let slots = slots();
        let unknown = frame(0x7FF, &[1, 2, 3, 4, 5, 6, 7, 8], CanFrameFlags::CLASSIC);
        assert_eq!(
            interpretation(&slots, &unknown, SummaryPolicy::Selected, &[]),
            "01 02 03 04 05 06 07 08"
        );
        let empty = frame(0x7FF, &[], CanFrameFlags::CLASSIC);
        assert_eq!(
            interpretation(&slots, &empty, SummaryPolicy::Selected, &[]),
            ""
        );
        assert_eq!(
            interpretation(
                &slots,
                &frame(257, &[0, 0], CanFrameFlags::CLASSIC),
                SummaryPolicy::All,
                &[]
            ),
            "No signals defined"
        );
        let short = frame(256, &[1], CanFrameFlags::CLASSIC);
        let text = interpretation(&slots, &short, SummaryPolicy::Selected, &[]);
        assert!(text.contains("unavailable"), "{text}");
        // Without a DBC every frame shows only its payload.
        assert_eq!(interpretation(&[], &short, SummaryPolicy::All, &[]), "01");
    }

    #[test]
    fn long_fd_payloads_are_elided_in_the_fallback() {
        let data = [0xAB; 64];
        let fd = frame(0x7FF, &data, CanFrameFlags::FD);
        let text = interpretation(&[], &fd, SummaryPolicy::Selected, &[]);
        assert_eq!(text, "AB AB AB AB AB AB AB AB …");
        assert!(text.chars().count() <= MAX_SUMMARY_CHARS);
    }

    #[test]
    fn profiles_define_columns_per_mode_and_classic_keeps_the_layout() {
        assert_eq!(TraceProfile::Classic.columns(TraceMode::Fixed), None);
        for profile in [
            TraceProfile::Semantic,
            TraceProfile::Combined,
            TraceProfile::Raw,
        ] {
            for mode in [TraceMode::Chronological, TraceMode::Fixed] {
                let columns = profile.columns(mode).unwrap();
                assert_eq!(columns[0], Column::Sequence, "{profile:?} {mode:?}");
                assert!(columns.iter().all(|column| column.applies_in(mode)));
                assert!(columns.contains(&Column::Change));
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

    #[test]
    fn profile_layouts_are_independent_bounded_and_validated() {
        let mut layouts = Vec::new();
        let (semantic, raw) = (TraceProfile::Semantic, TraceProfile::Raw);
        let fixed = TraceMode::Fixed;
        assert!(set_hidden(&mut layouts, semantic, fixed, Column::Id, true));
        assert!(
            !set_hidden(&mut layouts, semantic, fixed, Column::Id, true),
            "already hidden"
        );
        // Already hidden Sequence, foreign columns and Classic are refused.
        assert!(!set_hidden(
            &mut layouts,
            semantic,
            fixed,
            Column::Sequence,
            true
        ));
        assert!(!set_hidden(
            &mut layouts,
            semantic,
            fixed,
            Column::Data,
            true
        ));
        assert!(!set_hidden(
            &mut layouts,
            TraceProfile::Classic,
            fixed,
            Column::Id,
            true
        ));
        // Independent per profile and per mode.
        let shown = shown_columns(&layouts, semantic, fixed).unwrap();
        assert!(!shown.contains(&Column::Id) && shown[0] == Column::Name);
        assert!(shown_columns(&layouts, semantic, TraceMode::Chronological)
            .unwrap()
            .contains(&Column::Id));
        assert!(shown_columns(&layouts, raw, fixed)
            .unwrap()
            .contains(&Column::Id));
        assert_eq!(shown_columns(&layouts, TraceProfile::Classic, fixed), None);
        // One regular column always stays shown.
        let all = TraceProfile::Combined.columns(fixed).unwrap();
        for &column in &all[1..] {
            set_hidden(&mut layouts, TraceProfile::Combined, fixed, column, true);
        }
        assert_eq!(
            shown_columns(&layouts, TraceProfile::Combined, fixed)
                .unwrap()
                .len(),
            1
        );
        reset_columns(&mut layouts, TraceProfile::Combined, fixed);
        assert_eq!(
            shown_columns(&layouts, TraceProfile::Combined, fixed).unwrap(),
            [
                Column::Time,
                Column::Channel,
                Column::Id,
                Column::Name,
                Column::Dir,
                Column::Cycle,
                Column::Dlc,
                Column::Data
            ],
            "compact default"
        );
        assert!(set_hidden(&mut layouts, semantic, fixed, Column::Id, false));
        assert!(layouts.is_empty(), "empty layouts are not kept");

        // Sequence and Delta are opt-in, per mode, and survive a round trip.
        let chronological = TraceMode::Chronological;
        let shown = shown_columns(&layouts, semantic, chronological).unwrap();
        assert!(opt_in_columns(semantic)
            .iter()
            .all(|column| !shown.contains(column)));
        for &column in opt_in_columns(semantic) {
            assert!(set_hidden(
                &mut layouts,
                semantic,
                chronological,
                column,
                false
            ));
        }
        let json = serde_json::to_string(&layouts).unwrap();
        let restored = sanitize_layouts(serde_json::from_str(&json).unwrap());
        assert_eq!(restored, layouts);
        assert_eq!(
            shown_columns(&restored, semantic, chronological).unwrap(),
            semantic.columns(chronological).unwrap()
        );
        assert!(!shown_columns(&restored, semantic, fixed)
            .unwrap()
            .contains(&Column::Sequence));
        reset_columns(&mut layouts, semantic, chronological);
        assert!(layouts.is_empty());

        // Loading drops invalid, duplicate and over-hiding entries.
        let loaded = sanitize_layouts(vec![
            ProfileLayout {
                profile: semantic,
                chronological: vec![Column::Id, Column::Id, Column::Sequence, Column::Data],
                fixed: all.to_vec(),
                ..ProfileLayout::default()
            },
            ProfileLayout {
                profile: semantic,
                chronological: vec![Column::Channel],
                fixed: Vec::new(),
                ..ProfileLayout::default()
            },
            ProfileLayout {
                profile: TraceProfile::Classic,
                chronological: vec![Column::Id],
                fixed: Vec::new(),
                ..ProfileLayout::default()
            },
        ]);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].chronological, [Column::Id]);
        assert_eq!(
            shown_columns(&loaded, semantic, fixed).unwrap().len(),
            1,
            "one regular column"
        );
        let json = serde_json::to_string(&loaded).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<ProfileLayout>>(&json).unwrap(),
            loaded
        );
    }

    #[test]
    fn combined_keeps_semantic_rows_and_adds_separate_raw_evidence() {
        for mode in [TraceMode::Chronological, TraceMode::Fixed] {
            let semantic = TraceProfile::Semantic.columns(mode).unwrap();
            let combined = TraceProfile::Combined.columns(mode).unwrap();
            // Every semantic column stays available.
            assert!(semantic.iter().all(|column| combined.contains(column)));
            // Exact raw evidence in its own columns, never inside the
            // interpretation.
            assert!(combined.contains(&Column::Id) && combined.contains(&Column::Data));
            assert!(!semantic.contains(&Column::Data));
            assert!(combined.contains(&Column::Interpretation));
        }
        assert!(TraceProfile::Combined.is_semantic());
        assert!(TraceProfile::Combined.names_fall_back_to_id());
        assert!(TraceProfile::Semantic.is_semantic());
        assert!(!TraceProfile::Classic.is_semantic() && !TraceProfile::Raw.is_semantic());
        let json = serde_json::to_string(&TraceProfile::Combined).unwrap();
        assert_eq!(json, r#""combined""#);
        assert_eq!(
            serde_json::from_str::<TraceProfile>(&json).unwrap(),
            TraceProfile::Combined
        );
        assert_eq!(TraceProfile::ALL.len(), 4);
    }

    fn at(ticks: u64, domain: u64, quality: TimestampQuality) -> EventTimestamp {
        EventTimestamp::new(
            ticks,
            ClockDomainId::new(domain),
            TimestampResolution::new(1_000, 1).unwrap(),
            TimestampOrigin::Host,
            quality,
        )
    }

    #[test]
    fn ages_compare_only_within_one_continuous_clock() {
        let fine = TimestampQuality::Uncorrelated;
        let stamps = [
            at(1_000, 1, fine),
            at(4_000, 1, fine),
            at(9_000, 2, fine),
            at(99_000, 1, TimestampQuality::Discontinuous),
        ];
        let reference = AgeReference::from_timestamps(&stamps);
        // 1 µs ticks: 3000 ticks behind the newest frame of clock 1.
        assert_eq!(reference.age_ns(&stamps[0]), Some(3_000_000));
        assert_eq!(reference.age_ns(&stamps[1]), Some(0));
        assert_eq!(reference.age_ns(&stamps[2]), Some(0), "own clock");
        assert_eq!(reference.age_ns(&stamps[3]), None, "discontinuous");
        assert_eq!(reference.age_ns(&at(1, 3, fine)), None, "unknown clock");
        // A newer frame than the reference (not drawn) has no age.
        assert_eq!(reference.age_ns(&at(5_000, 1, fine)), None);
        assert_eq!(AgeReference::default().age_ns(&stamps[0]), None);
        // The number of tracked clocks is bounded.
        let many: Vec<_> = (0..40).map(|domain| at(1, domain, fine)).collect();
        let bounded = AgeReference::from_timestamps(&many);
        assert_eq!(bounded.age_ns(&many[0]), Some(0));
        assert_eq!(bounded.age_ns(&many[39]), None);
    }

    #[test]
    fn status_reports_only_configured_timing() {
        use crate::msg_timing::{TimingRow, TimingSnapshot};
        let event = frame(256, &[0; 8], CanFrameFlags::CLASSIC);
        let row = |state, observations| TimingRow {
            channel: 0,
            name: Arc::from("Engine"),
            dbc: Arc::from("demo"),
            id: event.value.id(),
            format: canexus_core::can::CanFormat::Classic,
            expected: Some(std::time::Duration::from_millis(10)),
            timeout: Some(std::time::Duration::from_millis(15)),
            observations,
            discontinuities: 0,
            periods: None,
            mean_error_ns: None,
            state,
        };
        let snapshot = |row: TimingRow| TimingSnapshot {
            rows: vec![row].into(),
            ..TimingSnapshot::default()
        };
        assert_eq!(timing_status(None, &event), "\u{2014}");
        assert_eq!(
            timing_status(Some(&TimingSnapshot::default()), &event),
            "\u{2014}"
        );
        let cases = [
            (TimeoutState::Exceeded, 3, "Timeout"),
            (TimeoutState::WithinLimit, 3, "OK"),
            (TimeoutState::Unknown, 3, "Unknown (gap)"),
            (TimeoutState::Unknown, 0, "\u{2014}"),
            (TimeoutState::Disabled, 3, "\u{2014}"),
        ];
        for (state, observations, expected) in cases {
            let timing = snapshot(row(state, observations));
            assert_eq!(timing_status(Some(&timing), &event), expected, "{state:?}");
        }
        // Another channel or frame format is another stream.
        let mut other = row(TimeoutState::Exceeded, 3);
        other.format = canexus_core::can::CanFormat::Fd;
        assert_eq!(timing_status(Some(&snapshot(other)), &event), "\u{2014}");
        let mut other = row(TimeoutState::Exceeded, 3);
        other.channel = 1;
        assert_eq!(timing_status(Some(&snapshot(other)), &event), "\u{2014}");
    }

    #[test]
    fn every_descriptor_field_has_a_host_column_and_unresolved_views_explain_why() {
        use crate::trace_controls::Column;
        let fields = [
            Field::Sequence,
            Field::Time,
            Field::Delta,
            Field::Channel,
            Field::Direction,
            Field::Id,
            Field::Name,
            Field::Format,
            Field::Flags,
            Field::Dlc,
            Field::Length,
            Field::Data,
            Field::Count,
            Field::Cycle,
            Field::Interpretation,
            Field::Age,
            Field::Status,
        ];
        let columns: std::collections::BTreeSet<_> = fields
            .iter()
            .map(|&field| format!("{:?}", field_column(field)))
            .collect();
        assert_eq!(columns.len(), fields.len(), "one distinct column per field");
        assert_eq!(field_column(Field::Direction), Column::Dir);

        let catalog = trace_view::Catalog::from_reply(
            "example.views",
            [1, 0, 0],
            br#"{"schema_version":1,"views":[{"id":"latest","title":"Latest","settings_version":3,"modes":["fixed"],"columns":[{"field":"id"},{"field":"count"}],"summary":"none"}]}"#,
            &[],
        )
        .unwrap();
        let catalogs = [catalog];
        let views = provider_views(&catalogs);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].label(), "Latest (example.views)");
        assert_eq!(views[0].summary(), SummaryPolicy::None);
        // An undeclared mode falls back to the sequence.
        assert_eq!(
            views[0].columns(TraceMode::Chronological),
            [Column::Sequence]
        );
        assert_eq!(
            views[0].columns(TraceMode::Fixed),
            [Column::Id, Column::Count]
        );
        let mut binding = trace_view::Binding::new(&catalogs[0], &catalogs[0].views()[0]);
        assert!(resolve_provider(&catalogs, &binding).is_ok());
        binding.settings_version = 2;
        let reason = resolve_provider(&catalogs, &binding).unwrap_err();
        assert!(
            reason.contains("revision 3") && reason.contains("revision 2"),
            "{reason}"
        );
        binding.view_id = "gone".into();
        assert!(resolve_provider(&catalogs, &binding)
            .unwrap_err()
            .contains("no longer provides"));
        assert!(resolve_provider(&[], &binding)
            .unwrap_err()
            .contains("not active"));
    }

    #[test]
    fn chosen_summary_signals_override_defaults_and_report_unavailable_choices() {
        let slots = slots();
        let engine = frame(256, &[200, 0, 3, 1, 0, 0, 0, 0], CanFrameFlags::CLASSIC);
        let mut choices = Vec::new();
        assert!(toggle_choice(&mut choices, &engine, "Engine", "Mode"));
        assert!(toggle_choice(&mut choices, &engine, "Engine", "Speed"));
        // Chosen order, not definition order; only for the Selected policy.
        assert_eq!(
            interpretation(&slots, &engine, SummaryPolicy::Selected, &choices),
            "Mode = 1 (Eco), Speed = 100 km/h"
        );
        assert!(interpretation(&slots, &engine, SummaryPolicy::All, &choices).starts_with("Speed"));
        // Another channel of the same identifier keeps the default summary.
        let mut other = engine;
        other.channel = canexus_core::event::ChannelId::new(3);
        assert!(
            interpretation(&slots, &other, SummaryPolicy::Selected, &choices).starts_with("Speed")
        );
        // A chosen signal the DBC no longer defines is named, not replaced.
        choices[0].signals.push("Torque".into());
        assert_eq!(
            interpretation(&slots, &engine, SummaryPolicy::Selected, &choices),
            "Mode = 1 (Eco), Speed = 100 km/h, Torque = not defined"
        );
        choices[0].message = "Motor".into();
        assert_eq!(
            interpretation(&slots, &engine, SummaryPolicy::Selected, &choices),
            "Summary selection was for Motor; message is now Engine"
        );
        // Toggling on a renamed selection starts over; removing the last
        // signal returns the message to the default summary.
        assert!(toggle_choice(&mut choices, &engine, "Engine", "Gear"));
        assert_eq!(choices[0].signals, ["Gear"]);
        assert!(toggle_choice(&mut choices, &engine, "Engine", "Gear"));
        assert!(choices.is_empty());
        // Limits and load validation.
        for index in 0..ALL_SIGNALS {
            assert!(toggle_choice(
                &mut choices,
                &engine,
                "Engine",
                &format!("S{index}")
            ));
        }
        assert!(!toggle_choice(&mut choices, &engine, "Engine", "Extra"));
        let mut invalid = choices[0].clone();
        invalid.signals.clear();
        let kept = sanitize_choices(vec![invalid, choices[0].clone(), choices[0].clone()]);
        assert_eq!(kept, choices);
    }

    #[test]
    fn filter_by_signal_uses_the_decoded_physical_value_and_resolves() {
        let slots = slots();
        let engine = frame(256, &[200, 0, 3, 1, 0, 0, 0, 0], CanFrameFlags::CLASSIC);
        let text = signal_filter_text(&slots, None, &engine, "Speed").unwrap();
        assert_eq!(text, "Engine.Speed = 100");
        let filter = crate::trace_signal_filter::parse(&text, &slots)
            .unwrap()
            .unwrap();
        assert!(filter.matches(&slots, None, &engine));
        let slower = frame(256, &[100, 0, 3, 1, 0, 0, 0, 0], CanFrameFlags::CLASSIC);
        assert!(!filter.matches(&slots, None, &slower));
        assert_eq!(signal_filter_text(&slots, None, &engine, "Torque"), None);
        assert_eq!(signal_filter_text(&[], None, &engine, "Speed"), None);
    }
}
