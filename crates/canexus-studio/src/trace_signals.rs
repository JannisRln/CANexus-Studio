//! Decoded DBC signals in the Trace (REQ-TRACE-014, REQ-TRACE-056).
//!
//! Two consumers share one decoder: the Inspector lists every active signal of
//! the selected frame, and inline expandable rows list `signal = value unit`
//! children below a frame row. Decoding runs per visible expanded row or per
//! selected frame only, never per stored frame, and never panics: a payload
//! that is too short fails the affected signals individually.
//!
//! Row expansion keeps fixed-height child lines that are counted in the row
//! total of the virtualized list. A child line count is known without decoding
//! only for the first frame, so it starts from the message's signal count and
//! is replaced by the real active-signal count once the row was drawn.

use std::collections::{HashMap, VecDeque};

use eframe::egui;

use crate::{
    trace_bus_events::Merged,
    trace_projection::{MessageIdentity, TraceRow},
};
use crate::{trace_filter_groups::Target, Panel};
use canexus_core::{
    can::{CanFrame, CanId},
    dbc::{
        codec::DbcSignalOutcome,
        import::{DbcMessage, DbcSignal},
        signal::{DbcByteOrder, DbcDecodeError, DbcRawValue, DbcSignalLayout, DbcSignalRaw},
    },
    event::{ChannelId, Observed, RawEventId},
    SourceId,
};

use crate::{
    dbc_library::{DbcMessageRef, DbcSlot, FrameMatch},
    j1939_transport::{completed_signals, event_message, Transfer, TransferLog},
};

/// Most frames expanded at once in one view; the oldest expansion is dropped.
pub(crate) const MAX_EXPANDED: usize = 64;
/// Most child lines drawn below one expanded frame.
pub(crate) const MAX_CHILD_LINES: usize = 64;
/// Most signals listed by the Inspector for one frame.
pub(crate) const MAX_INSPECTOR_SIGNALS: usize = 512;
/// Content height shared by every frame, bus event and decoded signal line.
pub(crate) fn line_height(ui: &egui::Ui) -> f32 {
    canexus_studio::design_system::components::table_row_content_height(ui)
}

/// Give every virtual line its own height budget. A centered horizontal
/// scope otherwise inherits the entire remaining viewport and stretches
/// the row, violating ScrollArea::show_rows' fixed-height contract.
pub(crate) fn row_builder(ui: &egui::Ui, id: egui::Id) -> egui::UiBuilder {
    let mut rect = ui.available_rect_before_wrap();
    rect.max.y = rect.min.y + line_height(ui);
    egui::UiBuilder::new()
        .scope_id(id)
        .max_rect(rect)
        .layout(egui::Layout::left_to_right(egui::Align::Center))
}
/// Width in points of the disclosure cell.
pub(crate) const DISCLOSURE_WIDTH: f32 = 22.0;

/// Identity of an expandable row: source and first sequence of the row.
pub(crate) type FrameKey = (SourceId, u64);

/// First enabled DBC in priority order whose scope covers `channel` and that
/// defines `id`, by identifier or J1939 parameter group; the one rule shared
/// by the Name column, the Signals catalog, the Inspector and expanded rows.
pub(crate) fn find_message(
    slots: &[DbcSlot],
    channel: ChannelId,
    id: CanId,
) -> Option<(&DbcSlot, &DbcMessageRef)> {
    slots
        .iter()
        .filter(|slot| slot.enabled && slot.scope.applies_to(channel))
        .find_map(|slot| slot.entry.frame_message(id).map(|message| (slot, message)))
}

/// `0x18F00400x` or `0x123`.
fn id_text(id: CanId) -> String {
    let suffix = if id.is_extended() { "x" } else { "" };
    format!("0x{:X}{suffix}", id.raw())
}

/// Inspector note on how a J1939 parameter group matched `event`, or why it
/// did not; `None` for an exact identifier or without a J1939 definition.
pub(crate) fn pgn_note(slots: &[DbcSlot], event: &Observed<CanFrame>) -> Option<String> {
    let mut ambiguous = None;
    for slot in slots
        .iter()
        .filter(|slot| slot.enabled && slot.scope.applies_to(event.channel))
    {
        match slot.entry.frame_match(event.value.id()) {
            FrameMatch::Exact(_) => return None,
            FrameMatch::Pgn(found) => {
                return found.pgn.map(|pgn| {
                    format!(
                        "Matched by PGN 0x{:04X}; the DBC defines {}",
                        pgn.raw(),
                        id_text(found.can_id),
                    )
                });
            }
            FrameMatch::AmbiguousPgn(pgn, count) if ambiguous.is_none() => {
                ambiguous = Some(format!(
                    "{} has {count} messages for PGN 0x{:04X}, but not exactly one for this sender",
                    slot.entry.label,
                    pgn.raw()
                ));
            }
            FrameMatch::AmbiguousPgn(..) | FrameMatch::None => {}
        }
    }
    ambiguous
}

/// Hover text of a decoded signal.
const SIGNAL_HINT: &str =
    "Ctrl/Shift to select signals; drag to a Trace filter, Graphics or Numeric";

/// One decoded (or failed) signal ready for display.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SignalEntry {
    pub(crate) name: String,
    pub(crate) unit: String,
    /// Position in the payload.
    pub(crate) layout: DbcSignalLayout,
    pub(crate) outcome: Result<SignalValue, String>,
}

/// Value of a successfully decoded signal.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SignalValue {
    pub(crate) physical: String,
    /// Decoded physical value before display rounding.
    pub(crate) numeric: f64,
    pub(crate) raw: String,
    /// Payload bits of the signal as hexadecimal.
    pub(crate) raw_hex: String,
    pub(crate) label: Option<String>,
}

impl SignalEntry {
    /// `signal = value unit` (value-table text in parentheses) or the error.
    pub(crate) fn line(&self) -> String {
        match &self.outcome {
            Ok(value) => {
                let unit = if self.unit.is_empty() {
                    String::new()
                } else {
                    format!(" {}", self.unit)
                };
                match &value.label {
                    Some(label) => format!("{} = {}{unit} ({label})", self.name, value.physical),
                    None => format!("{} = {}{unit}", self.name, value.physical),
                }
            }
            Err(error) => format!("{} = unavailable: {error}", self.name),
        }
    }
}

/// Decoded view of one frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FrameSignals {
    /// No enabled DBC defines the frame for its channel.
    NoMatch,
    /// A DBC message matched.
    Matched {
        message: String,
        /// DBC file label, slot position and channel scope.
        origin: String,
        /// Active signals in definition order, capped at the requested limit.
        entries: Vec<SignalEntry>,
        /// Active signals beyond the cap.
        truncated: usize,
        /// Whole-frame failure, e.g. a remote frame.
        frame_error: Option<String>,
    },
}

fn describe_error(error: DbcDecodeError) -> String {
    match error {
        DbcDecodeError::TruncatedPayload { required, actual } => {
            format!("payload too short (needs {required} bytes, has {actual})")
        }
        DbcDecodeError::RemoteFrame => "remote frame carries no data".to_owned(),
        DbcDecodeError::OutOfFrame => "signal lies outside the frame".to_owned(),
        DbcDecodeError::NonFiniteResult => "value is not finite".to_owned(),
        other => format!("cannot decode ({other:?})"),
    }
}

/// Physical value without trailing zeros: `12.5`, `3`, `0.001`.
fn format_physical(value: f64) -> String {
    if value == value.trunc() && value.abs() < 1e15 {
        return format!("{value:.0}");
    }
    let text = format!("{value:.6}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text == "-0" || text.is_empty() {
        "0".to_owned()
    } else {
        text.to_owned()
    }
}

fn format_raw(raw: DbcSignalRaw) -> String {
    match raw {
        DbcSignalRaw::Integer(DbcRawValue::Unsigned(value)) => value.to_string(),
        DbcSignalRaw::Integer(DbcRawValue::Signed(value)) => value.to_string(),
        DbcSignalRaw::Float(value) => format!("{value}"),
    }
}

/// Unscaled signal bits in hexadecimal, padded to the signal width. Negative
/// values show their two's complement, floats their IEEE-754 bits.
fn format_raw_hex(raw: DbcSignalRaw, layout: DbcSignalLayout) -> String {
    let length = u32::from(layout.bit_length());
    let bits = match raw {
        DbcSignalRaw::Integer(DbcRawValue::Unsigned(value)) => value,
        DbcSignalRaw::Integer(DbcRawValue::Signed(value)) => {
            value as u64 & (u64::MAX >> (64 - length))
        }
        DbcSignalRaw::Float(value) if length == 32 => u64::from((value as f32).to_bits()),
        DbcSignalRaw::Float(value) => value.to_bits(),
    };
    format!("0x{bits:0digits$X}", digits = length.div_ceil(4) as usize)
}

/// Decodes the active signals of `message` for `event`, at most `limit`.
fn decode_message(
    message: &DbcMessage,
    event: &Observed<CanFrame>,
    limit: usize,
) -> (Vec<SignalEntry>, usize, Option<String>) {
    match message.decode_signals(&event.value) {
        Ok(outcomes) => {
            let (entries, truncated) = signal_entries(outcomes, limit);
            (entries, truncated, None)
        }
        Err(error) => (Vec::new(), 0, Some(describe_error(error))),
    }
}

/// At most `limit` signals for display and the number of further ones.
fn signal_entries(outcomes: Vec<DbcSignalOutcome<'_>>, limit: usize) -> (Vec<SignalEntry>, usize) {
    let truncated = outcomes.len().saturating_sub(limit);
    let entries = outcomes
        .into_iter()
        .take(limit)
        .map(|outcome| SignalEntry {
            name: outcome.signal.name.clone(),
            unit: outcome.signal.unit.clone(),
            layout: outcome.signal.layout,
            outcome: match outcome.result {
                Ok(value) => Ok(SignalValue {
                    physical: format_physical(value.physical),
                    numeric: value.physical,
                    raw: format_raw(value.raw),
                    raw_hex: format_raw_hex(value.raw, outcome.signal.layout),
                    label: value.label.map(str::to_owned),
                }),
                Err(error) => Err(describe_error(error)),
            },
        })
        .collect();
    (entries, truncated)
}

/// `name.dbc (slot 1, All)`.
fn origin_text(slots: &[DbcSlot], slot: &DbcSlot) -> String {
    let position = slots
        .iter()
        .position(|candidate| std::ptr::eq(candidate, slot))
        .map_or(0, |index| index + 1);
    format!(
        "{} (slot {position}, {})",
        slot.entry.label,
        slot.scope.label()
    )
}

/// Decodes the payload of a complete J1939 multi-frame message.
pub(crate) fn decode_transfer(
    slots: &[DbcSlot],
    transfer: &Transfer,
    payload: &[u8],
    limit: usize,
) -> FrameSignals {
    let Some((slot, found)) = transfer.message(slots) else {
        return FrameSignals::NoMatch;
    };
    let (entries, truncated) = signal_entries(found.message.decode_payload_signals(payload), limit);
    FrameSignals::Matched {
        message: found.message.name.clone(),
        origin: origin_text(slots, slot),
        entries,
        truncated,
        frame_error: None,
    }
}

/// Decodes `event` against the Signals catalog. Call for visible or selected
/// frames only.
pub(crate) fn decode_frame(
    slots: &[DbcSlot],
    event: &Observed<CanFrame>,
    limit: usize,
) -> FrameSignals {
    let Some((slot, found)) = find_message(slots, event.channel, event.value.id()) else {
        return FrameSignals::NoMatch;
    };
    let (entries, truncated, frame_error) = decode_message(&found.message, event, limit);
    FrameSignals::Matched {
        message: found.message.name.clone(),
        origin: origin_text(slots, slot),
        entries,
        truncated,
        frame_error,
    }
}

/// Lower-priority interpretations of `event` (REQ-DBC-007): every other
/// enabled DBC whose scope covers the channel and that defines the
/// frame, in priority order. The default interpretation of
/// [`decode_frame`] is excluded. Decodes only when called, so a view can
/// keep it behind an explicit disclosure.
pub(crate) fn alternative_frames(
    slots: &[DbcSlot],
    event: &Observed<CanFrame>,
    limit: usize,
) -> Vec<FrameSignals> {
    let id = event.value.id();
    slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| slot.enabled && slot.scope.applies_to(event.channel))
        .filter_map(|(index, slot)| {
            slot.entry
                .frame_message(id)
                .map(|found| (index, slot, found))
        })
        .skip(1)
        .map(|(index, slot, found)| {
            let (entries, truncated, frame_error) = decode_message(&found.message, event, limit);
            FrameSignals::Matched {
                message: found.message.name.clone(),
                origin: format!(
                    "{} (slot {}, {})",
                    slot.entry.label,
                    index + 1,
                    slot.scope.label()
                ),
                entries,
                truncated,
                frame_error,
            }
        })
        .collect()
}

/// Number of enabled lower-priority interpretations, without decoding.
pub(crate) fn alternative_count(slots: &[DbcSlot], event: &Observed<CanFrame>) -> usize {
    let id = event.value.id();
    slots
        .iter()
        .filter(|slot| {
            slot.enabled
                && slot.scope.applies_to(event.channel)
                && slot.entry.frame_message(id).is_some()
        })
        .count()
        .saturating_sub(1)
}

/// Number of child lines to reserve for an expanded frame before it was
/// decoded: its message's signal count, one line without a DBC match.
pub(crate) fn estimated_child_lines(
    slots: &[DbcSlot],
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> usize {
    event_message(slots, transfers, event)
        .map_or(1, |(_, found)| found.message.signals.len())
        .clamp(1, MAX_CHILD_LINES + 1)
}

/// Child lines of one expanded frame: decoded entries, a truncation note, or
/// a single explanatory line.
pub(crate) fn child_lines(signals: &FrameSignals) -> Vec<String> {
    match signals {
        FrameSignals::NoMatch => vec!["No DBC message for this frame".to_owned()],
        FrameSignals::Matched {
            entries,
            truncated,
            frame_error,
            ..
        } => {
            if let Some(error) = frame_error {
                return vec![format!("Cannot decode: {error}")];
            }
            let mut lines: Vec<String> = entries
                .iter()
                .take(MAX_CHILD_LINES)
                .map(SignalEntry::line)
                .collect();
            let hidden = entries.len().saturating_sub(MAX_CHILD_LINES) + truncated;
            if hidden > 0 {
                lines.push(format!("+{hidden} more signals (see Inspector)"));
            }
            if lines.is_empty() {
                lines.push("No active signals".to_owned());
            }
            lines
        }
    }
}

/// Per-view expansion state: bounded expanded set and the last measured
/// child line count of each expanded frame.
#[derive(Debug, Default)]
pub(crate) struct Expansion {
    order: VecDeque<FrameKey>,
    counts: HashMap<FrameKey, usize>,
    focused_signal: Option<SignalFocus>,
}

/// Identity of the effective DBC interpretation, including mutable scope.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct InterpretationRevision {
    generation: u64,
    channel_scope: Option<u32>,
}

impl InterpretationRevision {
    fn of(slot: &DbcSlot) -> Self {
        Self {
            generation: slot.entry.generation,
            channel_scope: match slot.scope {
                crate::dbc_library::ChannelScope::All => None,
                crate::dbc_library::ChannelScope::Channel(channel) => Some(channel),
            },
        }
    }
}

/// Exact observation and typed DBC target selected by an inline signal click.
#[derive(Debug)]
struct SignalFocus {
    observation: RawEventId,
    message: MessageIdentity,
    revision: InterpretationRevision,
    target: crate::trace_filter_groups::Target,
}

impl SignalFocus {
    fn new(event: &Observed<CanFrame>, slots: &[DbcSlot], name: &str) -> Option<Self> {
        let (slot, message) = find_message(slots, event.channel, event.value.id())?;
        if !message
            .message
            .signals
            .iter()
            .any(|signal| signal.name == name)
        {
            return None;
        }
        Some(Self {
            observation: event.id,
            message: MessageIdentity::from(event),
            revision: InterpretationRevision::of(slot),
            target: signal_target(event, slots, name)?,
        })
    }

    fn resolve<'a>(
        &self,
        event: &Observed<CanFrame>,
        slots: &'a [DbcSlot],
    ) -> Option<(&'a DbcSlot, &'a DbcSignal)> {
        if self.observation != event.id {
            return None;
        }
        self.definition(event, slots)
    }

    /// The selected signal as defined for any frame of the message.
    fn definition<'a>(
        &self,
        event: &Observed<CanFrame>,
        slots: &'a [DbcSlot],
    ) -> Option<(&'a DbcSlot, &'a DbcSignal)> {
        if self.target.channel != Some(event.channel.get()) {
            return None;
        }
        let (slot, message) = find_message(slots, event.channel, event.value.id())?;
        if self.revision != InterpretationRevision::of(slot)
            || self.target.id != message.can_id.raw()
            || self.target.extended != message.can_id.is_extended()
        {
            return None;
        }
        let name = self.target.dbc.as_ref()?.signal.as_deref()?;
        let signal = message
            .message
            .signals
            .iter()
            .find(|signal| signal.name == name)?;
        Some((slot, signal))
    }
}

/// Bytes of a payload of `length` bytes that hold bits of a signal, one bit
/// per byte.
fn occupied_bytes(layout: DbcSignalLayout, length: usize) -> u64 {
    let bits = layout.occupied_bits();
    (0..length.min(64))
        .filter(|byte| bits[byte / 8] >> (byte % 8 * 8) & 0xFF != 0)
        .fold(0, |bytes, byte| bytes | 1 << byte)
}

/// `2–3` for the bytes set in `bytes`, counted from 0 as in the DBC. The bytes
/// of one signal are always adjacent.
fn byte_list(bytes: u64) -> String {
    if bytes == 0 {
        return "None in this frame".to_owned();
    }
    let (first, last) = (bytes.trailing_zeros(), 63 - bytes.leading_zeros());
    if first == last {
        first.to_string()
    } else {
        format!("{first}–{last}")
    }
}

impl Expansion {
    /// Whether any frame is expanded.
    pub(crate) fn active(&self) -> bool {
        !self.order.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    pub(crate) fn is_expanded(&self, key: &FrameKey) -> bool {
        self.counts.contains_key(key)
    }

    /// Expands or collapses `key`; the oldest expansion is dropped at the cap.
    pub(crate) fn toggle(&mut self, key: FrameKey) {
        if self.counts.remove(&key).is_some() {
            self.order.retain(|candidate| *candidate != key);
            return;
        }
        if self.order.len() >= MAX_EXPANDED {
            if let Some(oldest) = self.order.pop_front() {
                self.counts.remove(&oldest);
            }
        }
        self.order.push_back(key);
        self.counts.insert(key, 0);
    }

    /// Forgets every expansion, e.g. on a new capture.
    pub(crate) fn clear(&mut self) {
        self.order.clear();
        self.counts.clear();
        self.clear_signal_focus();
    }

    /// Explicit frame selection leaves the signal-specific detail view.
    pub(crate) fn clear_signal_focus(&mut self) {
        self.focused_signal = None;
    }

    /// Moves the selected signal to `event`, a newer frame of the same message
    /// that replaced the selected one in a Fixed row.
    pub(crate) fn follow_signal_focus(&mut self, event: &Observed<CanFrame>) {
        if let Some(focus) = &mut self.focused_signal {
            if focus.message == MessageIdentity::from(event) {
                focus.observation = event.id;
            }
        }
    }

    /// The signal selected in the row that shows `event`: in a Fixed row the
    /// message counts, otherwise the exact frame.
    fn selected_signal<'a>(
        &self,
        event: &Observed<CanFrame>,
        slots: &'a [DbcSlot],
        fixed: bool,
    ) -> Option<&'a DbcSignal> {
        let focus = self.focused_signal.as_ref()?;
        let same = if fixed {
            focus.message == MessageIdentity::from(event)
        } else {
            focus.observation == event.id
        };
        let (_, signal) = same.then(|| focus.definition(event, slots))??;
        Some(signal)
    }

    /// Payload bytes of `event` that hold the selected signal, one bit per
    /// byte. Zero without a selected signal in this row, and when the
    /// multiplexor of the frame selects other signals.
    pub(crate) fn selected_bytes(
        &self,
        event: &Observed<CanFrame>,
        slots: &[DbcSlot],
        fixed: bool,
    ) -> u64 {
        let Some(signal) = self.selected_signal(event, slots, fixed) else {
            return 0;
        };
        let active = find_message(slots, event.channel, event.value.id())
            .and_then(|(_, found)| found.message.decode_signals(&event.value).ok())
            .is_some_and(|outcomes| {
                outcomes
                    .iter()
                    .any(|outcome| std::ptr::eq(outcome.signal, signal))
            });
        if active {
            occupied_bytes(signal.layout, event.value.data().len())
        } else {
            0
        }
    }

    /// Reports the selected signal only for its exact observation and DBC revision.
    pub(crate) fn show_signal_focus(
        &self,
        ui: &mut egui::Ui,
        event: &Observed<CanFrame>,
        slots: &[DbcSlot],
    ) {
        use canexus_studio::design_system::components::{self, StatusKind};

        if let Some(focus) = &self.focused_signal {
            if let Some((slot, signal)) = focus.resolve(event, slots) {
                components::status(
                    ui,
                    StatusKind::Info,
                    &format!("Selected signal: {}", signal.name),
                )
                .on_hover_text(focus.target.label());
                components::property_grid(ui, "selected-signal-properties", |ui| {
                    ui.label("DBC resource");
                    ui.label(&slot.entry.label);
                    ui.end_row();
                    ui.label("Channel scope");
                    ui.label(slot.scope.label());
                    ui.end_row();
                    ui.label("Unit");
                    ui.label(if signal.unit.is_empty() {
                        "None declared"
                    } else {
                        signal.unit.as_str()
                    });
                    ui.end_row();
                    ui.label("Payload bytes");
                    ui.label(byte_list(self.selected_bytes(event, slots, false)));
                    ui.end_row();
                    ui.label("Bit length");
                    ui.monospace(signal.layout.bit_length().to_string());
                    ui.end_row();
                    ui.label("Storage type");
                    ui.label(format!("{:?}", signal.layout.value_type()));
                    ui.end_row();
                    ui.label("Declared range");
                    ui.monospace(format!("{} … {}", signal.minimum, signal.maximum));
                    ui.end_row();
                    ui.label("Value labels");
                    ui.monospace(signal.value_table.len().to_string());
                    ui.end_row();
                });
            } else {
                components::status(
                    ui,
                    StatusKind::Warning,
                    "Selected signal is no longer available for this observation",
                );
            }
        }
    }

    /// Child lines reserved for `key`: the measured count or `estimate`.
    pub(crate) fn child_count(&self, key: &FrameKey, estimate: usize) -> usize {
        match self.counts.get(key) {
            Some(0) | None => estimate,
            Some(&count) => count,
        }
    }

    /// Stores the measured line count; returns whether the layout changed.
    pub(crate) fn record_count(&mut self, key: &FrameKey, count: usize) -> bool {
        match self.counts.get_mut(key) {
            Some(slot) if *slot != count => {
                *slot = count;
                true
            }
            _ => false,
        }
    }
}

/// One expanded frame in the displayed list: merged index and child lines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Block {
    pub(crate) merged_index: usize,
    pub(crate) children: usize,
}

/// Maps display lines of the virtualized list to merged items and children.
/// Blocks must be sorted by `merged_index`.
#[derive(Debug, Default)]
pub(crate) struct LineLayout {
    blocks: Vec<Block>,
}

impl LineLayout {
    pub(crate) fn new(mut blocks: Vec<Block>) -> Self {
        blocks.sort_by_key(|block| block.merged_index);
        blocks.dedup_by_key(|block| block.merged_index);
        Self { blocks }
    }

    /// Total display lines for `items` merged items.
    pub(crate) fn total(&self, items: usize) -> usize {
        items
            + self
                .blocks
                .iter()
                .map(|block| block.children)
                .sum::<usize>()
    }

    /// Child lines below merged item `merged_index`, zero when collapsed.
    pub(crate) fn children_of(&self, merged_index: usize) -> usize {
        self.blocks
            .binary_search_by_key(&merged_index, |block| block.merged_index)
            .map_or(0, |at| self.blocks[at].children)
    }

    /// Display line of the frame row of merged item `merged_index`.
    pub(crate) fn line_of(&self, merged_index: usize) -> usize {
        merged_index
            + self
                .blocks
                .iter()
                .take_while(|block| block.merged_index < merged_index)
                .map(|block| block.children)
                .sum::<usize>()
    }

    /// Merged item that owns display `line` (a child line belongs to its
    /// parent frame).
    pub(crate) fn item_at(&self, line: usize) -> usize {
        let mut extra = 0;
        for block in &self.blocks {
            let start = block.merged_index + extra;
            if line <= start {
                break;
            }
            if line <= start + block.children {
                return block.merged_index;
            }
            extra += block.children;
        }
        line - extra
    }
}

/// Scroll offset that lands at the live end of `total_lines` display lines
/// (frame rows plus child lines) of `row_height` points each.
pub(crate) fn live_end_offset(total_lines: usize, row_height: f32) -> f32 {
    total_lines as f32 * row_height
}

/// One visible display line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Line {
    /// Frame (or bus event) row of merged item `0`.
    Item(usize),
    /// Child line `index` of the expanded frame at merged item `item`.
    Child { item: usize, index: usize },
}

impl Line {
    /// Merged item owning this visible display line.
    pub(crate) fn owner(self) -> usize {
        match self {
            Self::Item(item) | Self::Child { item, .. } => item,
        }
    }
}

/// Consumes the contiguous prefix belonging to one merged item. The caller
/// walks the ordered visible slice once, without per-frame allocations.
pub(crate) fn take_item_lines<'a>(remaining: &mut &'a [Line], item: usize) -> &'a [Line] {
    let count = remaining.partition_point(|line| line.owner() == item);
    let (current, rest) = (*remaining).split_at(count);
    *remaining = rest;
    current
}

impl LineLayout {
    /// The lines inside `visible`, in order, for a list of `items` merged
    /// items. Only these lines (and so only the frames owning a child line
    /// among them) are decoded and drawn.
    pub(crate) fn visible_lines(&self, items: usize, visible: std::ops::Range<usize>) -> Vec<Line> {
        let end = visible.end.min(self.total(items));
        let mut lines = Vec::with_capacity(end.saturating_sub(visible.start));
        if visible.start >= end {
            return lines;
        }
        let mut item = self.item_at(visible.start);
        let mut line = self.line_of(item);
        while line < end && item < items {
            if line >= visible.start {
                lines.push(Line::Item(item));
            }
            line += 1;
            for index in 0..self.children_of(item) {
                if line >= end {
                    break;
                }
                if line >= visible.start {
                    lines.push(Line::Child { item, index });
                }
                line += 1;
            }
            item += 1;
        }
        lines
    }
}

/// Builds the line layout of the expanded frames present in `rows`. Frames
/// not in this page or filtered out are skipped. Costs one hash lookup per
/// row while something is expanded and nothing otherwise.
pub(crate) fn build_layout(
    expansion: &Expansion,
    rows: &[TraceRow<'_>],
    merged: &Merged<'_, '_>,
    slots: &[DbcSlot],
    transfers: Option<&TransferLog>,
) -> LineLayout {
    if !expansion.active() {
        return LineLayout::default();
    }
    let mut blocks = Vec::with_capacity(expansion.counts.len());
    for (index, row) in rows.iter().enumerate() {
        let key = (row.event.id.source, row.first_sequence);
        if !expansion.is_expanded(&key) {
            continue;
        }
        let estimate = estimated_child_lines(slots, transfers, row.event);
        blocks.push(Block {
            merged_index: merged.position_of_frame(index),
            // One header line above the signals.
            children: expansion.child_count(&key, estimate) + 1,
        });
    }
    LineLayout::new(blocks)
}

/// Draws the disclosure cell of a frame row; returns whether it was clicked.
/// A row without a DBC match gets an empty cell of the same width.
pub(crate) fn disclosure(
    ui: &mut egui::Ui,
    expandable: bool,
    expanded: bool,
    sequence: u64,
) -> bool {
    let sense = if expandable {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let height = line_height(ui);
    let (_, response) = ui.allocate_exact_size(egui::vec2(DISCLOSURE_WIDTH, height), sense);
    if !expandable {
        return false;
    }
    let response = response.on_hover_text("Show decoded signals");
    paint_disclosure(ui, &response, expanded);
    response.clone().accessible_name(if expanded {
        format!("Collapse signals of frame {sequence}")
    } else {
        format!("Expand signals of frame {sequence}")
    });
    response.clicked()
}

/// A quiet chevron: one per row must not outweigh the row's values.
pub(crate) fn paint_disclosure(ui: &egui::Ui, response: &egui::Response, expanded: bool) {
    let center = response.rect.center();
    let points = if expanded {
        [[-4.0, -2.0], [0.0, 2.0], [4.0, -2.0]]
    } else {
        [[-2.0, -4.0], [2.0, 0.0], [-2.0, 4.0]]
    };
    let color = if expanded || response.hovered() || response.has_focus() {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    ui.painter().add(egui::Shape::line(
        points.map(|[x, y]| center + egui::vec2(x, y)).to_vec(),
        egui::Stroke::new(1.5, color),
    ));
}

/// Result of rendering the visible decoded children of one frame.
#[derive(Default)]
pub(crate) struct ChildResponse {
    pub(crate) layout_changed: bool,
    pub(crate) signal_selected: bool,
    /// Signals to add to a Graphics or Numeric widget, chosen in the menu.
    pub(crate) add: Option<AddRequest>,
}

/// Graphics, Numeric and Calibration widgets on screen: panel, title, kind.
pub(crate) type MeasurementWidgets = [(Panel, String, crate::signals::DisplayKind)];

/// Presentation of the expanded signals of one Trace.
pub(crate) struct SignalTable<'a> {
    /// Width of the frame row.
    pub(crate) width: f32,
    /// Show previous value and delta instead of only the value.
    pub(crate) compare: bool,
    /// The rows are Fixed: a newer frame replaces the shown one.
    pub(crate) fixed: bool,
    /// Possible destinations of the signals.
    pub(crate) widgets: &'a MeasurementWidgets,
    /// J1939 multi-frame messages of the capture.
    pub(crate) transfers: Option<&'a TransferLog>,
}

/// Signals of a frame with this identifier to bind to one Graphics or Numeric
/// widget.
pub(crate) type AddRequest = (Panel, CanId, Vec<Target>);

/// "Add to Graphics/Numeric" submenu: one entry per widget on screen. `pick`
/// draws the content of an entry and returns the chosen signals of `frame`.
fn widget_menu(
    ui: &mut egui::Ui,
    widgets: &MeasurementWidgets,
    frame: CanId,
    mut pick: impl FnMut(&mut egui::Ui, &str) -> Option<Vec<Target>>,
) -> Option<AddRequest> {
    const LABEL: &str = "Add to Graphics/Numeric";
    let mut request = None;
    if widgets.is_empty() {
        ui.add_enabled(false, egui::Button::new(LABEL))
            .on_disabled_hover_text("Open a Graphics or Numeric widget on this page first");
        return None;
    }
    ui.menu_button(LABEL, |ui| {
        for (panel, title, kind) in widgets
            .iter()
            .filter(|(_, _, kind)| *kind != crate::signals::DisplayKind::Calibration)
        {
            let kind = kind.name();
            let label = if title.contains(kind) {
                title.clone()
            } else {
                format!("{title} ({kind})")
            };
            ui.push_id(panel, |ui| {
                if let Some(targets) = pick(ui, &label).filter(|targets| !targets.is_empty()) {
                    request = Some((*panel, frame, targets));
                    ui.close();
                }
            });
        }
    });
    request
}

/// The message whose signals `event` shows, and the identifier that a widget
/// binds: for a complete multi-frame message not that of the last frame.
pub(crate) fn bindable_message<'a>(
    slots: &'a [DbcSlot],
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> Option<(&'a DbcSlot, &'a DbcMessageRef, CanId)> {
    let transfer = crate::j1939_transport::shown_transfer(slots, transfers, event)
        .filter(|transfer| transfer.completed_by(event).is_some());
    if let Some(transfer) = transfer {
        if let Some((slot, message)) = transfer.message(slots) {
            return Some((slot, message, transfer.can_id(message)?));
        }
    }
    let id = event.value.id();
    let (slot, message) = find_message(slots, event.channel, id)?;
    Some((slot, message, id))
}

/// Menu of a frame row: choose a widget, then one signal or all of them.
pub(crate) fn add_message_menu(
    ui: &mut egui::Ui,
    widgets: &MeasurementWidgets,
    event: &Observed<CanFrame>,
    slots: &[DbcSlot],
    transfers: Option<&TransferLog>,
) -> Option<AddRequest> {
    let (slot, found, id) = bindable_message(slots, transfers, event)?;
    let target = |name: &str| definition_target(slot, found, event, name);
    let names: Vec<&str> = found
        .message
        .signals
        .iter()
        .map(|signal| signal.name.as_str())
        .collect();
    if names.is_empty() {
        return None;
    }
    widget_menu(ui, widgets, id, |ui, label| {
        let mut chosen = None;
        ui.menu_button(label, |ui| {
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    for name in &names {
                        if ui.button(*name).clicked() {
                            chosen = Some(target(name).into_iter().collect());
                        }
                    }
                });
            if names.len() > 1 {
                ui.separator();
                if ui.button(format!("All {} signals", names.len())).clicked() {
                    chosen = Some(names.iter().filter_map(|name| target(name)).collect());
                }
            }
        });
        chosen
    })
}

/// Physical value with its unit, or symbolic value-table text with the
/// physical value retained. Invalid current values stay explicit.
fn comparison_value(entry: &SignalEntry, unrounded: bool) -> String {
    match &entry.outcome {
        Ok(value) => {
            let number = if unrounded {
                value.numeric.to_string()
            } else {
                value.physical.clone()
            };
            let unit = if entry.unit.is_empty() {
                String::new()
            } else {
                format!(" {}", entry.unit)
            };
            match &value.label {
                Some(label) => format!("{number}{unit} ({label})"),
                None => format!("{number}{unit}"),
            }
        }
        Err(reason) => format!("Unavailable: {reason}"),
    }
}

/// Separate cells for an active current signal and its compatible predecessor.
/// The previous decode is shared by all visible children of this frame.
fn comparison_cells(current: &SignalEntry, previous: Result<&[SignalEntry], &str>) -> [String; 3] {
    use crate::trace_change::{compare_signal_entries, SignalDelta};

    let old = match previous {
        Ok(entries) => entries
            .iter()
            .find(|entry| entry.name == current.name)
            .ok_or("signal inactive or missing"),
        Err(reason) => Err(reason),
    };
    let old = match old {
        Ok(old) => old,
        Err(reason) => {
            return [
                format!("Unavailable: {reason}"),
                comparison_value(current, false),
                "Unknown".to_owned(),
            ];
        }
    };
    let comparison = match compare_signal_entries(old, current) {
        Ok(comparison) => comparison,
        Err(reason) => {
            return [
                comparison_value(old, false),
                comparison_value(current, false),
                format!("Unknown: {reason}"),
            ];
        }
    };
    let unrounded = matches!(comparison.delta, SignalDelta::Numeric(delta) if delta != 0.0)
        && comparison.previous.physical == comparison.current.physical;
    let delta = match comparison.delta {
        SignalDelta::Symbolic if !comparison.changed => "Unchanged".to_owned(),
        SignalDelta::Symbolic => {
            let previous = comparison
                .previous
                .label
                .as_deref()
                .unwrap_or(&comparison.previous.physical);
            let current = comparison
                .current
                .label
                .as_deref()
                .unwrap_or(&comparison.current.physical);
            format!("{previous} → {current}")
        }
        SignalDelta::Numeric(delta) => {
            let sign = if delta > 0.0 { "+" } else { "" };
            let unit = if comparison.unit.is_empty() {
                String::new()
            } else {
                format!(" {}", comparison.unit)
            };
            let raw = if delta == 0.0 && comparison.changed {
                " (raw changed)"
            } else {
                ""
            };
            format!("{sign}{}{unit}{raw}", crate::plot::format_value(delta))
        }
    };
    [
        comparison_value(old, unrounded),
        comparison_value(current, unrounded),
        delta,
    ]
}

/// Headers and widths of the expanded signal table. The bounds keep the
/// values next to their names and every column on screen in wide tables.
fn signal_columns(width: f32, compare: bool) -> Vec<(&'static str, f32)> {
    let width = width - DISCLOSURE_WIDTH * 2.0;
    let (width, columns): (f32, &[(&str, f32)]) = if compare {
        (
            width.clamp(560.0, 1000.0),
            &[
                ("Signal", 0.23),
                ("Previous", 0.17),
                ("Current", 0.17),
                ("Delta", 0.17),
                ("Raw", 0.16),
                ("Bits", 0.10),
            ],
        )
    } else {
        (
            width.clamp(480.0, 800.0),
            &[
                ("Signal", 0.3),
                ("Value", 0.3),
                ("Raw", 0.25),
                ("Bits", 0.15),
            ],
        )
    };
    columns
        .iter()
        .map(|&(label, share)| (label, share * width))
        .collect()
}

/// Raw and Bits cells of one signal, each with its explanation on hover.
fn raw_cells(entry: &SignalEntry) -> [(String, String); 2] {
    let raw = match &entry.outcome {
        Ok(value) => (value.raw_hex.clone(), format!("Raw value {}", value.raw)),
        Err(error) => ("—".to_owned(), format!("Unavailable: {error}")),
    };
    let (start, length) = (entry.layout.start_bit(), entry.layout.bit_length());
    let order = match entry.layout.byte_order() {
        DbcByteOrder::Intel => "Intel (little endian)",
        DbcByteOrder::Motorola => "Motorola (big endian)",
    };
    [
        raw,
        (
            format!("{start}|{length}"),
            format!("Start bit {start}, length {length} bit, {order}"),
        ),
    ]
}

/// Emphasis of one comparison cell.
#[derive(Clone, Copy, PartialEq)]
enum CellStyle {
    Header,
    Value,
    /// Nothing changed; muted so changed signals stand out.
    Quiet,
    /// A change, in the color of changed payload bytes.
    Changed,
}

fn signal_cell(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    text: &str,
    hover: &str,
    style: CellStyle,
) -> egui::Response {
    let rich = match style {
        CellStyle::Header => egui::RichText::new(text).color(ui.visuals().weak_text_color()),
        CellStyle::Value => egui::RichText::new(text).monospace(),
        CellStyle::Quiet => egui::RichText::new(text)
            .monospace()
            .color(ui.visuals().weak_text_color()),
        CellStyle::Changed => egui::RichText::new(text)
            .monospace()
            .color(canexus_studio::design_system::theme_for(ui.visuals()).primary),
    };
    crate::aligned_cell(ui, width, height, rich, egui::Align::Min).on_hover_text(hover)
}

/// Background, tree line and signal symbol before the cells of a child line,
/// so that the lines of an expanded message read as one block.
fn child_lead(ui: &mut egui::Ui, row_width: f32, signal: bool) {
    let height = line_height(ui);
    let size = egui::vec2(DISCLOSURE_WIDTH * 2.0, height);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let theme = canexus_studio::design_system::theme_for(ui.visuals());
    // The gap below belongs to the block as well.
    let gap = 1.0;
    let row = egui::Rect::from_min_size(rect.min, egui::vec2(row_width, height + gap));
    ui.painter().rect_filled(row, 0.0, theme.surface_container);
    let x = rect.left() + DISCLOSURE_WIDTH / 2.0;
    ui.painter().line_segment(
        [egui::pos2(x, row.top()), egui::pos2(x, row.bottom())],
        egui::Stroke::new(1.0, theme.outline),
    );
    if signal {
        // One period of a wave.
        let center = egui::pos2(x + DISCLOSURE_WIDTH, rect.center().y);
        let wave = (0..=12_u8).map(|step| {
            let phase = f32::from(step) / 12.0;
            let y = -3.0 * (phase * std::f32::consts::TAU).sin();
            center + egui::vec2(10.0 * phase - 5.0, y)
        });
        ui.painter().add(egui::Shape::line(
            wave.collect(),
            egui::Stroke::new(1.2, theme.on_surface_variant),
        ));
    }
}

/// Draws the visible child lines belonging to one merged item. The frame
/// is decoded only when at least one of its child lines is visible.
pub(crate) fn draw_children(
    ui: &mut egui::Ui,
    lines: &[Line],
    row: &TraceRow<'_>,
    slots: &[DbcSlot],
    expansion: &mut Expansion,
    table: &SignalTable<'_>,
) -> ChildResponse {
    let SignalTable {
        width,
        compare,
        fixed,
        widgets,
        transfers,
    } = *table;
    let event = row.event;
    let key = (event.id.source, row.first_sequence);
    let mut result = ChildResponse::default();
    let mut visible = lines
        .iter()
        .filter_map(|line| match *line {
            Line::Child { index, .. } => Some(index),
            Line::Item(_) => None,
        })
        .peekable();
    if visible.peek().is_none() {
        return result;
    }
    let limit = MAX_CHILD_LINES + 1;
    let transferred = completed_signals(slots, transfers, event, limit);
    let is_transferred = transferred.is_some();
    let decoded = transferred.unwrap_or_else(|| decode_frame(slots, event, limit));
    let columns = signal_columns(width, compare);
    let previous = compare.then(|| {
        if is_transferred {
            return Err("not compared for multi-frame messages".to_owned());
        }
        crate::trace_change::comparable_previous(row)
            .map(|event| decode_frame(slots, event, limit))
            .map_err(|change| change.text())
    });
    let previous_entries = match &previous {
        Some(Ok(FrameSignals::Matched {
            entries,
            frame_error: None,
            ..
        })) => Ok(entries.as_slice()),
        Some(Ok(FrameSignals::Matched {
            frame_error: Some(reason),
            ..
        })) => Err(reason.as_str()),
        Some(Err(reason)) => Err(reason.as_str()),
        _ => Err("no compatible previous interpretation"),
    };
    let text = child_lines(&decoded);
    let entries = match &decoded {
        FrameSignals::Matched {
            entries,
            frame_error: None,
            ..
        } => entries.as_slice(),
        _ => &[],
    };
    let selection_id = ui.make_persistent_id("trace-child-filter-source");
    let mut selection = ui
        .ctx()
        .data(|data| data.get_temp::<crate::trace_filter_ui::SourceSelection>(selection_id))
        .unwrap_or_default();
    let revision = source_revision(event, slots);
    let target = |index: usize| signal_target(event, slots, entries.get(index)?.name.as_str());
    result.layout_changed = expansion.record_count(&key, text.len());
    let focused = expansion
        .selected_signal(event, slots, fixed)
        .map(|signal| signal.name.as_str());
    let height = line_height(ui);
    for display_index in visible {
        let Some(index) = display_index.checked_sub(1) else {
            let id = ui.make_persistent_id(("signal-header", key));
            let builder = row_builder(ui, id);
            ui.scope_builder(builder, |ui| {
                child_lead(ui, table.width, false);
                for &(label, width) in &columns {
                    signal_cell(ui, width, height, label, label, CellStyle::Header);
                }
            });
            continue;
        };
        let id = ui.make_persistent_id(("signal-child", key, index));
        let builder = row_builder(ui, id);
        ui.scope_builder(builder, |ui| {
            child_lead(ui, table.width, index < entries.len().min(MAX_CHILD_LINES));
            let line = text.get(index).map_or("", String::as_str);
            let width = ui.available_width().max(120.0);
            if index < entries.len().min(MAX_CHILD_LINES) {
                let entry = &entries[index];
                // The name or another cell of the line that was clicked.
                let mut used = None;
                if is_transferred {
                    // A filter tests single frames, so the signal cannot be
                    // selected or dragged; widgets take it from the menu.
                    let name = entry.name.as_str();
                    let response = ui
                        .add_sized(
                            [columns[0].1, height],
                            egui::Button::selectable(false, egui::RichText::new(name).monospace())
                                .right_text("")
                                .truncate()
                                .frame_when_inactive(false),
                        )
                        .on_hover_text("Right-click to add the signal to Graphics or Numeric")
                        .accessible_name(line);
                    let menu = |ui: &mut egui::Ui| {
                        let (slot, message, id) = bindable_message(slots, transfers, event)?;
                        widget_menu(ui, widgets, id, |ui, label| {
                            ui.button(label).clicked().then(|| {
                                definition_target(slot, message, event, name)
                                    .into_iter()
                                    .collect()
                            })
                        })
                    };
                    response.context_menu(|ui| {
                        if let Some(request) = menu(ui) {
                            result.add = Some(request);
                        }
                    });
                } else {
                    // The drag selection belongs to one frame; the clicked
                    // signal of a Fixed row stays selected in newer frames.
                    let selected = if selection.revision == revision {
                        selection.contains(index)
                    } else {
                        focused == Some(entry.name.as_str())
                    };
                    let response = ui
                        .add_sized(
                            [columns[0].1, height],
                            egui::Button::selectable(
                                selected,
                                egui::RichText::new(&entry.name).monospace(),
                            )
                            // An empty trailing part pushes the name to the left.
                            .right_text("")
                            .truncate()
                            .frame_when_inactive(selected)
                            .sense(egui::Sense::click_and_drag()),
                        )
                        .on_hover_text(SIGNAL_HINT)
                        .accessible_name(line);
                    used =
                        (response.clicked() || response.drag_started()).then(|| response.clone());
                    response.context_menu(|ui| {
                        // A click inside the multi-selection adds all of it.
                        let request = widget_menu(ui, widgets, event.value.id(), |ui, label| {
                            ui.button(label).clicked().then(|| {
                                if selection.revision == revision && selection.contains(index) {
                                    selection.targets(target)
                                } else {
                                    target(index).into_iter().collect()
                                }
                            })
                        });
                        if request.is_some() {
                            result.add = request;
                        }
                    });
                }
                let mut cells: Vec<(String, String, CellStyle)> = Vec::with_capacity(5);
                if compare {
                    let texts = comparison_cells(entry, previous_entries);
                    let unchanged = texts[0] == texts[1] && !texts[2].contains("raw changed");
                    // The current value always stays fully readable.
                    let delta = if unchanged {
                        CellStyle::Quiet
                    } else if texts[2] != "Unknown" && !texts[2].starts_with("Unknown: ") {
                        CellStyle::Changed
                    } else {
                        CellStyle::Value
                    };
                    let styles = [CellStyle::Quiet, CellStyle::Value, delta];
                    cells.extend(
                        texts
                            .into_iter()
                            .zip(styles)
                            .map(|(text, style)| (text.clone(), text, style)),
                    );
                } else {
                    let value = comparison_value(entry, false);
                    cells.push((value.clone(), value, CellStyle::Value));
                }
                let [raw, bits] = raw_cells(entry);
                cells.push((raw.0, raw.1, CellStyle::Value));
                cells.push((bits.0, bits.1, CellStyle::Quiet));
                for (&(_, width), (text, hover, style)) in columns[1..].iter().zip(&cells) {
                    let cell = signal_cell(ui, width, height, text, hover, *style);
                    if cell.clicked() && !is_transferred {
                        used = Some(cell);
                    }
                }
                if let Some(response) = used {
                    selection.reset_if_changed(revision);
                    selection.frame = Some(event.value.id());
                    selection.respond(ui, &response, index, target);
                    if response.clicked() {
                        if !selection.contains(index) {
                            // Ctrl+click removed it from the selection.
                            expansion.clear_signal_focus();
                        } else if let Some(focus) = SignalFocus::new(event, slots, &entry.name) {
                            expansion.focused_signal = Some(focus);
                            result.signal_selected = true;
                        }
                    }
                }
            } else {
                crate::aligned_cell(
                    ui,
                    width,
                    height,
                    egui::RichText::new(line).monospace(),
                    egui::Align::Min,
                );
            }
        });
    }
    ui.ctx()
        .data_mut(|data| data.insert_temp(selection_id, selection));
    result
}

fn source_revision(event: &Observed<CanFrame>, slots: &[DbcSlot]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    event.id.source.get().hash(&mut hasher);
    event.id.sequence.hash(&mut hasher);
    event.channel.get().hash(&mut hasher);
    event.value.id().raw().hash(&mut hasher);
    event.value.id().is_extended().hash(&mut hasher);
    find_message(slots, event.channel, event.value.id())
        .map(|(slot, _)| InterpretationRevision::of(slot))
        .hash(&mut hasher);
    hasher.finish()
}

/// Target of a decoded signal: the DBC definition, whose identifier differs
/// from the frame's after a parameter-group match.
fn signal_target(event: &Observed<CanFrame>, slots: &[DbcSlot], name: &str) -> Option<Target> {
    let (slot, found) = find_message(slots, event.channel, event.value.id())?;
    definition_target(slot, found, event, name)
}

fn definition_target(
    slot: &DbcSlot,
    message: &DbcMessageRef,
    event: &Observed<CanFrame>,
    name: &str,
) -> Option<Target> {
    Target::from_dbc(slot, message.can_id, Some(name), Some(event.channel.get())).ok()
}

/// Inspector section for a selected frame (REQ-TRACE-014).
/// J1939 parameter group, DBC cycle time and description of a matched message
/// for the Inspector (DEV-011/032/046); empty when the DBC declares none.
pub(crate) fn message_doc_lines(message: &DbcMessageRef) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(pgn) = message.pgn {
        lines.push(format!("J1939 PGN 0x{:04X} ({})", pgn.raw(), pgn.raw()));
    }
    if let Some(cycle) = message.cycle_time {
        lines.push(format!("DBC cycle time {} ms", cycle.as_millis()));
    }
    if let Some(description) = &message.description {
        lines.push(format!("Description: {description}"));
    }
    lines
}

pub(crate) fn inspector_section(ui: &mut egui::Ui, event: &Observed<CanFrame>, slots: &[DbcSlot]) {
    ui.separator();
    ui.strong("Decoded signals");
    match decode_frame(slots, event, MAX_INSPECTOR_SIGNALS) {
        FrameSignals::NoMatch => {
            ui.label(
                "No DBC message matches this frame (no enabled DBC defines it for this channel).",
            );
            if let Some(note) = pgn_note(slots, event) {
                ui.add(egui::Label::new(note).wrap());
            }
        }
        FrameSignals::Matched {
            message,
            origin,
            entries,
            truncated,
            frame_error,
        } => {
            ui.label(format!("DBC message {message}"));
            ui.label(format!("DBC origin {origin}"));
            if let Some(note) = pgn_note(slots, event) {
                ui.add(egui::Label::new(note).wrap());
            }
            if let Some((_, message_ref)) = find_message(slots, event.channel, event.value.id()) {
                for line in message_doc_lines(message_ref) {
                    ui.add(egui::Label::new(line).wrap());
                }
            }
            if let Some(error) = &frame_error {
                ui.label(format!("Cannot decode: {error}"));
            } else if entries.is_empty() {
                ui.label("No active signals");
            }
            let selection_id = ui.make_persistent_id("inspector-filter-source");
            let mut selection = ui
                .ctx()
                .data(|data| data.get_temp::<crate::trace_filter_ui::SourceSelection>(selection_id))
                .unwrap_or_default();
            selection.reset_if_changed(source_revision(event, slots));
            selection.frame = Some(event.value.id());
            for (index, entry) in entries.iter().enumerate() {
                let text = match &entry.outcome {
                    Ok(value) => {
                        let unit = if entry.unit.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", entry.unit)
                        };
                        let label = value
                            .label
                            .as_ref()
                            .map_or(String::new(), |label| format!(" · {label}"));
                        format!(
                            "{} = {}{unit} · raw {}{label}",
                            entry.name, value.physical, value.raw
                        )
                    }
                    Err(error) => {
                        format!("{} = unavailable: {error}", entry.name)
                    }
                };
                let response = ui
                    .add(
                        egui::Button::selectable(selection.contains(index), text)
                            .sense(egui::Sense::click_and_drag()),
                    )
                    .on_hover_text(SIGNAL_HINT);
                selection.respond(ui, &response, index, |index| {
                    signal_target(event, slots, entries.get(index)?.name.as_str())
                });
            }
            ui.ctx()
                .data_mut(|data| data.insert_temp(selection_id, selection));
            if truncated > 0 {
                ui.label(format!("+{truncated} more signals not shown"));
            }
            alternatives_section(ui, event, slots);
        }
    }
}

/// Collapsed list of the lower-priority interpretations; decoding happens
/// only while it is open. Read only: the default interpretation stays the
/// one used by the Trace, filters and the decoder.
fn alternatives_section(ui: &mut egui::Ui, event: &Observed<CanFrame>, slots: &[DbcSlot]) {
    let count = alternative_count(slots, event);
    if count == 0 {
        return;
    }
    canexus_studio::design_system::components::tree_branch(
        ui,
        "inspector-dbc-alternatives",
        &format!("Alternative interpretations ({count})"),
        |ui| {
            ui.label("Lower-priority enabled DBCs that also define this identifier; not used by default.");
            for alternative in alternative_frames(slots, event, MAX_INSPECTOR_SIGNALS) {
                let FrameSignals::Matched {
                    message,
                    origin,
                    entries,
                    truncated,
                    frame_error,
                } = alternative
                else {
                    continue;
                };
                ui.separator();
                ui.strong(format!("{message} · {origin}"));
                if let Some(error) = frame_error {
                    ui.label(format!("Cannot decode: {error}"));
                    continue;
                }
                if entries.is_empty() {
                    ui.label("No active signals");
                }
                for entry in &entries {
                    ui.monospace(entry.line());
                }
                if truncated > 0 {
                    ui.label(format!("+{truncated} more signals not shown"));
                }
            }
        },
    );
}

#[cfg(test)]
mod tests;
