//! Signal Explorer panel and the workspace that owns DBCs, store and plot.
//!
//! REQ-SIG-001/003/004/008/009 and REQ-DBC-002/003/008: a tree
//! DBC -> message -> signal with incremental search, per-signal details,
//! live value/label/validity/age for selected signals and a link back to the
//! DBC file. The tree is flattened into rows that are virtualised with
//! `show_rows`, so only visible rows are laid out.
//!
//! Decoding runs on the store's own thread ([`crate::signal_store`]); this
//! module only reads small per-frame snapshots from it.

use crate::toolbar_icons::{compact_icon, icon_button, small_icon_button, ToolbarIcon};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanId},
    dbc::{
        import::{DbcDiagnostic, DbcMessage, DbcSeverity, DbcSignal},
        DbcSourceId,
    },
    event::{Observed, RawEventId},
    measurement::{
        frame_source::{CanopenSignalKey, FrameSource, FrameSources},
        service::ConsumerId,
        subscriptions::{DeliveryMode, Request, RequestedRate},
        xcp::XcpSignalKey,
        MeasurementObjectKey as SignalKey, UdsSignalKey,
    },
};
use canexus_project::computed_definition::ComputedInput;
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
    Spacing,
};
use eframe::egui;

use crate::{
    computed_signals::{self, editor::Editor, ComputedSignals},
    dbc_library::{
        shadowed_by, ChannelScope, DbcEntry, DbcLibrary, DbcLoadJob, DbcMessageRef, DbcSlot,
        SignalDoc, MAX_DBC_FILES,
    },
    file_picker::{browse_button, FileFilter, FilePicker},
    plot::{
        sample_text, BindingDisplay, ComputedBinding, DbcSignalBinding, PlotPreferences, PlotState,
        SignalBinding, SignalDisplay,
    },
    project_pages::EcuRoutes,
    signal_favorites::Favorites,
    signal_store::{
        type_label, FeedOrigin, Freshness, SelectError, SeriesMeta, SignalFeed, SignalHub,
        MAX_OBJECTS, MAX_SELECTED,
    },
    trace_filter_groups::{Target, MAX_RULES},
    trace_filter_ui::DragPayload,
    trigger_model::ValueSignal,
    value_scale::ValueScale,
    xy_plot::{self, XyState},
    Panel,
};

mod favorites;

pub(crate) use favorites::star;

/// Rows built for the tree; more are summarised as truncated.
const MAX_ROWS: usize = 20_000;
/// Search tokens considered.
const MAX_TOKENS: usize = 8;
/// Diagnostics listed per DBC when expanded.
const MAX_LISTED_DIAGNOSTICS: usize = 200;
/// Channels offered in the scope selector.
const SCOPE_CHANNELS: u32 = 16;

/// One flattened tree row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Row {
    /// DBC header (slot index).
    Dbc(usize),
    /// One diagnostic of a DBC (slot, index).
    Diagnostic(usize, usize),
    /// Message (slot, message).
    Message(usize, usize),
    /// Signal (slot, message, signal).
    Signal(usize, usize, usize),
}

/// Splits a query into lowercase tokens.
#[must_use]
pub fn tokens(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .take(MAX_TOKENS)
        .map(str::to_lowercase)
        .collect()
}

fn full_mask(count: usize) -> u8 {
    match count.min(MAX_TOKENS) {
        0 => 0,
        n => u8::MAX >> (8 - n),
    }
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    let needle = needle_lower.as_bytes();
    needle.is_empty()
        || haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

fn message_fields(message: &DbcMessageRef) -> [String; 3] {
    [
        format!("{:#x}", message.can_id.raw()),
        message.message.name.clone(),
        message
            .description
            .as_deref()
            .map_or_else(String::new, str::to_owned),
    ]
}

/// Bit set of the tokens satisfied by any of `fields`.
fn token_mask<'a>(tokens: &[String], fields: impl IntoIterator<Item = &'a str> + Clone) -> u8 {
    let mut mask = 0;
    for (bit, token) in tokens.iter().enumerate() {
        if fields
            .clone()
            .into_iter()
            .any(|field| contains_ci(field, token))
        {
            mask |= 1 << bit;
        }
    }
    mask
}

fn signal_mask(tokens: &[String], signal: &DbcSignal, doc: Option<&SignalDoc>) -> u8 {
    token_mask(
        tokens,
        [
            signal.name.as_str(),
            signal.unit.as_str(),
            doc.and_then(|doc| doc.description.as_deref())
                .unwrap_or_default(),
        ]
        .into_iter()
        .chain(signal.value_table.iter().map(|entry| entry.label.as_str())),
    )
}

/// Hover text of a message row: source location, J1939 parameter group, cycle
/// time and the DBC description (DEV-011), without truncating the description.
#[must_use]
pub fn message_tooltip(source: &str, message: &DbcMessageRef) -> String {
    let mut text = location_text(source, message.line);
    if let Some(pgn) = message.pgn {
        text.push_str(&format!(
            "\nJ1939 PGN 0x{:04X}; the Trace also decodes other senders if one message fits",
            pgn.raw()
        ));
    }
    if let Some(cycle) = message.cycle_time {
        text.push_str(&format!("\nCycle time {} ms", cycle.as_millis()));
    }
    if let Some(description) = &message.description {
        text.push_str("\n\n");
        text.push_str(description);
    }
    text.push_str("\n\nCtrl/Shift to select messages and signals; drag to a Trace filter");
    text
}

/// Hover text of a signal row with its source location and description.
#[must_use]
pub fn signal_tooltip(source: &str, doc: Option<&SignalDoc>) -> String {
    let mut text = location_text(source, doc.map_or(0, |doc| doc.line));
    if let Some(description) = doc.and_then(|doc| doc.description.as_deref()) {
        text.push_str("\n\n");
        text.push_str(description);
    }
    text.push_str("\n\nCtrl/Shift to select, drag to Graphics, Numeric Display or a Trace filter");
    text
}

fn location_text(source: &str, line: usize) -> String {
    if line == 0 {
        format!("Defined in {source}")
    } else {
        format!("Defined in {source}, line {line}")
    }
}

/// Builds the visible rows for the current search and expansion state.
///
/// With a non-empty query only matching signals (and their messages) appear
/// and messages are shown expanded. Returns the rows and whether the row cap
/// truncated the result.
#[must_use]
pub fn build_rows(
    slots: &[DbcSlot],
    query: &str,
    collapsed_dbcs: &HashSet<u64>,
    expanded_messages: &HashSet<(u64, CanId)>,
    expanded_diagnostics: &HashSet<u64>,
) -> (Vec<Row>, bool) {
    let tokens = tokens(query);
    let searching = !tokens.is_empty();
    let full = full_mask(tokens.len());
    let mut rows = Vec::new();
    for (slot_index, slot) in slots.iter().enumerate() {
        let id = slot.entry.id.get();
        let mut slot_rows = Vec::new();
        for (message_index, message_ref) in slot.entry.messages.iter().enumerate() {
            let message = &*message_ref.message;
            let message_tokens = if searching {
                let fields = message_fields(message_ref);
                token_mask(&tokens, fields.iter().map(String::as_str))
            } else {
                0
            };
            let expanded = searching || expanded_messages.contains(&(id, message_ref.can_id));
            let mut signal_rows = Vec::new();
            for (signal_index, signal) in message.signals.iter().enumerate() {
                if !searching
                    || (message_tokens
                        | signal_mask(&tokens, signal, message_ref.signal_doc(signal_index)))
                        & full
                        == full
                {
                    signal_rows.push(Row::Signal(slot_index, message_index, signal_index));
                }
            }
            let message_matches_alone = searching && message_tokens & full == full;
            if searching && signal_rows.is_empty() && !message_matches_alone {
                continue;
            }
            slot_rows.push(Row::Message(slot_index, message_index));
            if expanded {
                slot_rows.extend(signal_rows);
            }
            if rows.len() + slot_rows.len() > MAX_ROWS {
                break;
            }
        }
        if searching && slot_rows.is_empty() {
            continue;
        }
        rows.push(Row::Dbc(slot_index));
        if !collapsed_dbcs.contains(&id) || searching {
            if expanded_diagnostics.contains(&id) {
                let shown = slot.entry.diagnostics.len().min(MAX_LISTED_DIAGNOSTICS);
                rows.extend((0..shown).map(|index| Row::Diagnostic(slot_index, index)));
            }
            rows.extend(slot_rows);
        }
        if rows.len() >= MAX_ROWS {
            rows.truncate(MAX_ROWS);
            return (rows, true);
        }
    }
    (rows, false)
}

/// File path of a DBC, or its label for the built-in demo.
fn dbc_source(slot: &DbcSlot) -> String {
    slot.entry.path.as_ref().map_or_else(
        || slot.entry.label.clone(),
        |path| path.display().to_string(),
    )
}

/// Weak summary text of a message row.
#[must_use]
pub fn message_summary(message: &DbcMessageRef) -> String {
    let mut text = format!(
        "{} signals · {} bytes",
        message.message.signals.len(),
        message.message.length,
    );
    if let Some(cycle) = message.cycle_time {
        text.push_str(&format!(" · {} ms", cycle.as_millis()));
    }
    text
}

/// Characters of a description shown inline; the full text is on hover.
const INLINE_DESCRIPTION_CHARS: usize = 60;

/// First line of a description, shortened to an inline length.
#[must_use]
pub fn first_line(description: &str) -> String {
    let line = description.lines().next().unwrap_or_default().trim();
    let mut short: String = line.chars().take(INLINE_DESCRIPTION_CHARS).collect();
    if short.len() < line.len() || description.lines().nth(1).is_some() {
        short.push('\u{2026}');
    }
    short
}

/// Describes the multiplexing role of a signal, if any.
#[must_use]
pub fn mux_info(message: &DbcMessage, signal: &DbcSignal) -> Option<String> {
    if signal.is_multiplexor && signal.multiplex.is_none() {
        return Some("mux selector".to_owned());
    }
    let condition = signal.multiplex.as_ref()?;
    let selector = message.signals.get(condition.multiplexor)?;
    let ranges: Vec<String> = condition
        .ranges
        .iter()
        .map(|&(low, high)| {
            if low == high {
                low.to_string()
            } else {
                format!("{low}..{high}")
            }
        })
        .collect();
    let role = if signal.is_multiplexor {
        "mux selector, "
    } else {
        ""
    };
    Some(format!(
        "{role}when {} = {}",
        selector.name,
        ranges.join(", ")
    ))
}

/// Live values of the selected signals, one entry per observed bus.
#[derive(Default)]
struct Live {
    measuring: bool,
    selected: HashSet<SignalKey>,
    views: HashMap<SignalKey, Vec<(String, LatestView)>>,
}

#[derive(Clone, Debug)]
struct LatestView {
    text: String,
    raw: String,
    freshness: Freshness,
    age_s: Option<f64>,
    valid: bool,
}

enum Action {
    Select(usize, usize, usize),
    Deselect(SignalKey),
    SetEnabled(DbcSourceId, bool),
    MoveUp(DbcSourceId),
    MoveDown(DbcSourceId),
    Remove(DbcSourceId),
    SetScope(DbcSourceId, ChannelScope),
    ToggleDbc(u64),
    ToggleMessage(u64, CanId),
    ToggleDiagnostics(u64),
    Favorite(SignalBinding),
}

/// What the user did in a row of a list of signals.
enum RowAction {
    Select(bool),
    /// Add to the favorites, or take out.
    Star,
}

/// A DBC signal offered by the "+ Signal" picker of a plot or value display.
#[derive(Clone, Debug)]
pub(crate) struct DbcCandidate {
    pub signal: String,
    pub message: String,
    pub unit: String,
    /// Channel and DBC file name (or label), telling duplicate signals apart.
    pub source: String,
    pub binding: SignalBinding,
}

/// DBC signals matching every token of `query` in the signal or its
/// message (name, ID, unit, description, value labels), at most `limit`,
/// and the number of matches. Signals matching on their own come before
/// those found through their message. An empty query matches nothing.
pub(crate) fn dbc_candidates(
    slots: &[DbcSlot],
    query: &str,
    limit: usize,
) -> (Vec<DbcCandidate>, usize) {
    let tokens = tokens(query);
    if tokens.is_empty() {
        return (Vec::new(), 0);
    }
    let full = full_mask(tokens.len());
    let mut own = Vec::new();
    let mut by_message = Vec::new();
    let mut total = 0;
    for slot in slots {
        let mut source = slot.entry.path.as_deref().map_or_else(
            || slot.entry.label.clone(),
            |path| {
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                )
            },
        );
        // A file assigned to several channels has each signal once per channel.
        if slot.scope != ChannelScope::All {
            source = format!("{} · {source}", slot.scope.label());
        }
        for message_ref in slot.entry.messages.iter() {
            let fields = message_fields(message_ref);
            let message_tokens = token_mask(&tokens, fields.iter().map(String::as_str));
            for (index, signal) in message_ref.message.signals.iter().enumerate() {
                let signal_tokens = signal_mask(&tokens, signal, message_ref.signal_doc(index));
                if (message_tokens | signal_tokens) & full != full {
                    continue;
                }
                let found = if signal_tokens & full == full {
                    &mut own
                } else {
                    &mut by_message
                };
                let key = SignalKey::dbc(slot.entry.id, message_ref.can_id, signal.name.clone());
                let Some(binding) = binding_for(slot, &key) else {
                    continue;
                };
                total += 1;
                if found.len() < limit {
                    found.push(DbcCandidate {
                        signal: signal.name.clone(),
                        message: format!(
                            "{} · {:#x}",
                            message_ref.message.name,
                            message_ref.can_id.raw()
                        ),
                        unit: signal.unit.clone(),
                        source: source.clone(),
                        binding,
                    });
                }
            }
        }
    }
    own.extend(by_message);
    own.truncate(limit);
    (own, total)
}

/// Returns an exact machine-local resource identity. Failure to resolve an
/// absolute path is not a match for the bundled demo.
fn binding_for(slot: &DbcSlot, key: &SignalKey) -> Option<SignalBinding> {
    let key = key.as_dbc()?;
    if key.dbc != slot.entry.id {
        return None;
    }
    let path = match &slot.entry.path {
        Some(path) => Some(std::path::absolute(path).ok()?),
        None => None,
    };
    Some(SignalBinding::Dbc(DbcSignalBinding {
        path,
        channel: match slot.scope {
            ChannelScope::All => None,
            ChannelScope::Channel(channel) => Some(channel),
        },
        message: key.message.raw(),
        extended: key.message.is_extended(),
        signal: key.signal.clone(),
    }))
}

/// Drag a numeric field without starting a diagnostic operation.
pub(crate) fn uds_drag(response: &egui::Response, key: UdsSignalKey) {
    response.dnd_set_drag_payload(DragPayload::Bindings(vec![SignalBinding::Uds(key)]));
}

fn binding_for_key(slots: &[DbcSlot], key: &SignalKey) -> Option<SignalBinding> {
    if let Some(key) = key.as_uds() {
        return Some(SignalBinding::Uds(key.clone()));
    }
    if let Some(key) = key.as_xcp() {
        return Some(SignalBinding::Xcp(key.reference()?));
    }
    if let Some(key) = key.as_canopen() {
        return Some(SignalBinding::Canopen(key.signal().clone()));
    }
    if let Some(key) = key.as_computed() {
        return Some(SignalBinding::Computed(ComputedBinding {
            computed: key.id.clone(),
        }));
    }
    let slot = slots
        .iter()
        .find(|slot| Some(slot.entry.id) == key.dbc_source())?;
    binding_for(slot, key)
}

fn resolve_binding(
    slots: &[DbcSlot],
    ecus: &EcuRoutes,
    binding: &SignalBinding,
) -> Option<SeriesMeta> {
    let dbc = match binding {
        SignalBinding::Dbc(dbc) => dbc,
        SignalBinding::Xcp(xcp) => {
            return Some(SeriesMeta {
                key: ecus.key(xcp)?.into_object(),
                message_name: "XCP".into(),
                unit: String::new(),
                labels: Vec::new(),
                color: 0,
            });
        }
        SignalBinding::Uds(signal) => {
            return binding.valid().then(|| SeriesMeta {
                key: SignalKey::Uds(signal.clone()),
                message_name: format!("UDS {} 0x{:04X}", signal.ecu, signal.did),
                unit: signal.unit.clone(),
                labels: Vec::new(),
                color: 0,
            });
        }
        SignalBinding::Canopen(signal) => {
            let key = CanopenSignalKey::new(signal.clone())?;
            return Some(SeriesMeta {
                message_name: format!("Node {} {}", signal.node, key.pdo_label()),
                key: key.into_object(),
                unit: String::new(),
                labels: Vec::new(),
                color: 0,
            });
        }
        // The decoder knows its unit and whether it exists.
        SignalBinding::Computed(signal) => {
            return Some(computed_signals::meta(&signal.computed, ""));
        }
    };
    let id = dbc.can_id()?;
    let mut matching = slots.iter().filter(|slot| {
        let key = SignalKey::dbc(slot.entry.id, id, dbc.signal.clone());
        binding_for(slot, &key).as_ref() == Some(binding)
    });
    let slot = matching.next()?;
    if matching.next().is_some() {
        return None; // Never guess between duplicate resource identities.
    }
    let message = slot.entry.frame_message(id)?;
    let signal = message
        .message
        .signals
        .iter()
        .find(|signal| signal.name == dbc.signal)?;
    Some(SeriesMeta::new(
        slot.entry.id.get(),
        id,
        &message.message,
        signal,
    ))
}

/// How a measurement widget presents its signals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DisplayKind {
    Graphics,
    Numeric,
    /// Values of ECU variables with drafts and explicit writes.
    Calibration,
    /// Signals over the first one.
    Xy,
}

impl DisplayKind {
    /// Whether it draws curves over time.
    pub(crate) fn is_plot(self) -> bool {
        self == Self::Graphics
    }

    /// Whether it shows more than the latest value.
    fn needs_history(self) -> bool {
        matches!(self, Self::Graphics | Self::Xy)
    }

    /// Name of the widget type in menus.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Graphics => "Graphics",
            Self::Numeric => "Numeric",
            Self::Calibration => "Calibration",
            Self::Xy => "XY Plot",
        }
    }
}

/// A project Graphics instance owns its view and portable subscriptions, never a decoder.
struct GraphicsInstance {
    panel: Panel,
    plot: PlotState,
    bindings: Vec<SignalBinding>,
    resolved: HashSet<SignalKey>,
    unresolved: Vec<SignalBinding>,
    drop_notice: Option<(StatusKind, String)>,
    numeric_precision: Option<usize>,
    bars: bool,
    xy: XyState,
    display: HashMap<SignalBinding, SignalDisplay>,
    resolved_bindings: HashMap<SignalKey, SignalBinding>,
}

impl GraphicsInstance {
    fn new(panel: Panel, preferences: PlotPreferences) -> Self {
        let mut plot = PlotState::default();
        plot.restore_preferences(&preferences);
        plot.set_selection(HashSet::new());
        let display = preferences
            .binding_display
            .iter()
            .filter_map(|entry| {
                let binding = preferences.bindings.get(entry.binding_index)?;
                Some((binding.clone(), entry.settings))
            })
            .collect();
        Self {
            panel,
            plot,
            bindings: preferences.bindings,
            resolved: HashSet::new(),
            unresolved: Vec::new(),
            drop_notice: None,
            numeric_precision: preferences.numeric_precision,
            bars: preferences.bars,
            xy: XyState::new(preferences.xy),
            display,
            resolved_bindings: HashMap::new(),
        }
    }

    /// The signals in the order of the saved ones, which is not the order in
    /// which their files were loaded.
    fn shown(&self) -> Vec<SignalKey> {
        let order = self.plot.order.iter();
        let shown = order.filter(|key| self.resolved.contains(key));
        shown.cloned().collect()
    }

    fn preferences(&self) -> PlotPreferences {
        let mut preferences = self.plot.preferences();
        preferences.bindings.clone_from(&self.bindings);
        preferences.numeric_precision = self.numeric_precision;
        preferences.bars = self.bars;
        preferences.xy = self.xy.preferences;
        preferences.binding_display = self
            .bindings
            .iter()
            .enumerate()
            .filter_map(|(binding_index, binding)| {
                let settings = self.display.get(binding).copied()?;
                Some(BindingDisplay {
                    binding_index,
                    settings,
                })
            })
            .collect();
        preferences
    }

    /// Records changes made by the renderer using its already-resolved binding map.
    fn update_display(&mut self) {
        for (key, binding) in &self.resolved_bindings {
            let settings = SignalDisplay {
                // Only the Numeric Display has it.
                scale: self.display.get(binding).and_then(|known| known.scale),
                ..self.plot.display_settings(key)
            };
            if settings == SignalDisplay::default() {
                self.display.remove(binding);
            } else if self.display.get(binding) != Some(&settings) {
                self.display.insert(binding.clone(), settings);
            }
        }
    }

    /// Scales of the resolved signals, for the table.
    fn scales(&self) -> HashMap<SignalKey, ValueScale> {
        self.resolved_bindings
            .iter()
            .filter_map(|(key, binding)| Some((key.clone(), self.display.get(binding)?.scale?)))
            .collect()
    }

    /// Takes over the scale the user gave a signal, or removes it.
    fn set_scale(&mut self, key: &SignalKey, scale: Option<ValueScale>) {
        let Some(binding) = self.resolved_bindings.get(key) else {
            return;
        };
        let settings = self.display.entry(binding.clone()).or_default();
        settings.scale = scale;
        if *settings == SignalDisplay::default() {
            self.display.remove(binding);
        }
    }
}

#[derive(Default)]
struct ProjectGraphics {
    instances: Vec<GraphicsInstance>,
    /// New explicit selection only. Never reconstructed from saved project data.
    uds_drop: Option<UdsSignalKey>,
    active: Vec<(Panel, String, DisplayKind)>,
    /// Signals other open widgets need, for example an operating point.
    inputs: Vec<(Panel, XcpSignalKey)>,
    target: Option<Panel>,
    navigation_target: Option<Panel>,
    /// Plot under the pointer and the time there; the other plots show it too.
    pointer: Option<(Panel, f64)>,
}

impl ProjectGraphics {
    fn update_active(
        &mut self,
        active: Vec<(Panel, String, DisplayKind)>,
        keep: impl Fn(Panel) -> bool,
    ) {
        self.instances.retain(|view| keep(view.panel));
        self.active = active;
        if !self
            .target
            .is_some_and(|target| self.active.iter().any(|(panel, _, _)| *panel == target))
        {
            self.target = self.active.first().map(|(panel, _, _)| *panel);
        }
        // A closed plot no longer says when the pointer leaves it.
        self.pointer = self
            .pointer
            .filter(|(from, _)| self.active.iter().any(|(panel, _, _)| panel == from));
        if !self
            .navigation_target
            .is_some_and(|target| self.instances.iter().any(|view| view.panel == target))
        {
            self.navigation_target = None;
        }
    }

    /// Validate the complete batch before changing one destination's bindings.
    fn drop_bindings(
        &self,
        panel: Panel,
        targets: &[Target],
        slots: &[DbcSlot],
        ecus: &EcuRoutes,
    ) -> Result<Vec<SignalBinding>, &'static str> {
        if targets.is_empty() || targets.len() > MAX_RULES {
            return Err("Invalid selection size.");
        }
        let view = self
            .instances
            .iter()
            .find(|view| view.panel == panel)
            .filter(|_| self.active.iter().any(|(id, _, _)| *id == panel))
            .ok_or("Destination widget is no longer available.")?;
        let mut bindings = view.bindings.clone();
        let mut keys: HashSet<_> = self
            .instances
            .iter()
            .flat_map(|view| &view.bindings)
            .filter_map(|binding| resolve_binding(slots, ecus, binding).map(|meta| meta.key))
            .collect();
        for target in targets {
            let dbc = target.dbc.as_ref().ok_or("Select DBC signals only.")?;
            let signal = dbc.signal.as_ref().ok_or("Select DBC signals only.")?;
            if target.channel != dbc.scope {
                return Err("The signal channel scope cannot be represented by this widget.");
            }
            let binding = SignalBinding::Dbc(DbcSignalBinding {
                path: dbc.path.clone(),
                channel: dbc.scope,
                message: target.id,
                extended: target.extended,
                signal: signal.clone(),
            });
            let meta = resolve_binding(slots, ecus, &binding)
                .ok_or("Signal resource is missing or ambiguous.")?;
            let key = meta.key.as_dbc().ok_or("Select DBC signals only.")?;
            let message_matches = slots
                .iter()
                .find(|slot| slot.entry.id == key.dbc)
                .and_then(|slot| slot.entry.frame_message(key.message))
                .is_some_and(|message| message.message.name == dbc.message);
            if !message_matches {
                return Err("The selected DBC message has changed.");
            }
            keys.insert(meta.key);
            if !bindings.contains(&binding) {
                bindings.push(binding);
            }
            if bindings.len() > MAX_SELECTED || keys.len() > MAX_OBJECTS {
                return Err("Signal binding or shared decoder limit reached.");
            }
        }
        Ok(bindings)
    }

    /// Validate a provider catalog binding without interpreting it as a CAN
    /// frame/filter target. This changes configuration only, not acquisition.
    fn drop_catalog_binding(
        &self,
        panel: Panel,
        binding: &SignalBinding,
        slots: &[DbcSlot],
        ecus: &EcuRoutes,
        catalog: &[SeriesMeta],
    ) -> Result<Vec<SignalBinding>, &'static str> {
        let view = self
            .instances
            .iter()
            .find(|view| view.panel == panel)
            .filter(|_| self.active.iter().any(|(id, _, _)| *id == panel))
            .ok_or("Destination widget is no longer available.")?;
        let meta = catalog
            .iter()
            .find(|meta| binding_for_key(slots, &meta.key).as_ref() == Some(binding))
            .ok_or("Measurement resource is no longer in the provider catalog.")?;
        let mut keys: HashSet<_> = self
            .instances
            .iter()
            .flat_map(|view| &view.bindings)
            .filter_map(|binding| resolve_binding(slots, ecus, binding).map(|meta| meta.key))
            .collect();
        keys.insert(meta.key.clone());
        let mut bindings = view.bindings.clone();
        if !bindings.contains(binding) {
            bindings.push(binding.clone());
        }
        if bindings.len() > MAX_SELECTED || keys.len() > MAX_OBJECTS {
            return Err("Signal binding or shared decoder limit reached.");
        }
        Ok(bindings)
    }

    /// Reconcile the union once, not once per paint. Shared selections retain
    /// their original sample rings until their final consumer is removed.
    fn reconcile(&mut self, slots: &[DbcSlot], ecus: &EcuRoutes, hub: Option<&SignalHub>) {
        let mut wanted = Vec::<SeriesMeta>::new();
        let mut keys = HashSet::new();
        let mut requests = Vec::new();
        for view in &mut self.instances {
            let delivery = if self
                .active
                .iter()
                .any(|(panel, _, kind)| *panel == view.panel && !kind.needs_history())
            {
                DeliveryMode::Latest
            } else {
                DeliveryMode::History
            };
            view.resolved.clear();
            view.unresolved.clear();
            view.resolved_bindings.clear();
            view.display
                .retain(|binding, _| view.bindings.contains(binding));
            view.plot.order.clear();
            for binding in &view.bindings {
                if let Some(meta) = resolve_binding(slots, ecus, binding) {
                    if keys.contains(&meta.key) || keys.len() < MAX_OBJECTS {
                        if view.resolved.insert(meta.key.clone()) {
                            view.plot.order.push(meta.key.clone());
                            requests.push(Request {
                                owner: match view.panel {
                                    Panel::ProjectWidget(id) => ConsumerId::Widget(u64::from(id)),
                                    _ => continue,
                                },
                                key: meta.key.clone(),
                                rate: RequestedRate::Passive,
                                delivery,
                                delivery_hz: None,
                            });
                        }
                        view.resolved_bindings
                            .insert(meta.key.clone(), binding.clone());
                        if keys.insert(meta.key.clone()) {
                            wanted.push(meta);
                        }
                        continue;
                    }
                }
                view.unresolved.push(binding.clone());
            }
            view.plot.set_selection(view.resolved.clone());
            for (key, binding) in &view.resolved_bindings {
                let settings = view.display.get(binding).copied().unwrap_or_default();
                view.plot.set_display_settings(key, settings);
            }
        }
        for (panel, key) in &self.inputs {
            let Panel::ProjectWidget(id) = *panel else {
                continue;
            };
            let key = key.clone().into_object();
            if !keys.contains(&key) {
                if keys.len() >= MAX_OBJECTS {
                    continue;
                }
                keys.insert(key.clone());
                wanted.push(SeriesMeta {
                    key: key.clone(),
                    message_name: "XCP".into(),
                    unit: String::new(),
                    labels: Vec::new(),
                    color: 0,
                });
            }
            requests.push(Request {
                owner: ConsumerId::Widget(u64::from(id)),
                key,
                rate: RequestedRate::Passive,
                delivery: DeliveryMode::Latest,
                delivery_hz: None,
            });
        }
        if let Some(hub) = hub {
            hub.with_state(|state| {
                if let Err(error) = state.replace_views(requests, wanted) {
                    for view in &mut self.instances {
                        view.resolved.retain(|key| match view.panel {
                            Panel::ProjectWidget(id) => {
                                state.view_contains(ConsumerId::Widget(u64::from(id)), key)
                            }
                            _ => false,
                        });
                        view.plot.set_selection(view.resolved.clone());
                        view.drop_notice = Some((
                            StatusKind::Error,
                            format!("Measurement subscription rejected: {error:?}"),
                        ));
                    }
                }
            });
        }
    }
}

/// Owns the shared DBC library, decoded sample store and independent plot views.
pub struct SignalWorkspace {
    hub: Option<SignalHub>,
    startup_error: Option<String>,
    library: DbcLibrary,
    /// Firmware and route of the project's ECUs, for their saved signals.
    ecus: EcuRoutes,
    /// New samples are expected: the measurement is running.
    measuring: bool,
    load_job: Option<DbcLoadJob>,
    /// DBC identities that came from the open project (DEV-029).
    project_ids: HashSet<u64>,
    project_entries: HashMap<PathBuf, Arc<DbcEntry>>,
    project_errors: HashMap<PathBuf, String>,
    project_job: Option<(PathBuf, Option<ChannelScope>)>,
    project_disabled: HashSet<(PathBuf, ChannelScope)>,
    /// Project DBC files still to be imported, in project order.
    project_queue: VecDeque<crate::project_ui::ProjectDbcInput>,
    /// Incremented per project application; stale project jobs are dropped.
    project_generation: u64,
    /// Project generation of the running job, `None` for a manual load.
    job_generation: Option<u64>,
    /// Per-file failures of the current project's DBC imports.
    project_notes: Vec<String>,
    path_text: String,
    /// Native file picker for the DBC path field and its start folder.
    file_picker: FilePicker,
    dbc_start_dir: Option<PathBuf>,
    load_scope: ChannelScope,
    message: Option<String>,
    search: String,
    collapsed_dbcs: HashSet<u64>,
    expanded_messages: HashSet<(u64, CanId)>,
    expanded_diagnostics: HashSet<u64>,
    rows: Vec<Row>,
    rows_truncated: bool,
    rows_key: Option<(u64, String)>,
    revision: u64,
    plot: PlotState,
    /// Passive frame sources installed in the decoder.
    frame_sources: FrameSources,
    frame_notes: Vec<String>,
    pending_bindings: Vec<SignalBinding>,
    pending_display: HashMap<SignalBinding, SignalDisplay>,
    project_graphics: Option<ProjectGraphics>,
    /// Plot, value display or formula whose "+ Signal" button was pressed.
    picker_request: Option<PickerTarget>,
    link: FrameLink,
    computed: ComputedSignals,
    computed_editor: Option<Editor>,
    /// The XCP catalog the computed signals were checked with.
    computed_units: Vec<(SignalKey, String)>,
    /// A signal is chosen for a trigger, or was and is not taken yet.
    trigger_pick: Option<Option<ValueSignal>>,
    favorites: Favorites,
    described: favorites::Described,
}

/// Where the signal picker adds a signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PickerTarget {
    /// A plot or value display.
    Panel(Panel),
    /// The open formula editor.
    Formula,
    /// The condition of a trigger being edited.
    Trigger,
}

/// How long a plot that was just opened may take to receive a sample.
const FRAME_LINK_WAIT: Duration = Duration::from_secs(3);

/// A frame of a Trace on its way to a plot.
#[derive(Clone, Copy, Default)]
enum FrameLink {
    #[default]
    Idle,
    Requested(Observed<CanFrame>),
    Waiting {
        panel: Panel,
        event: Observed<CanFrame>,
        until: Instant,
        /// Data in which the plot already shows the sample. A paused replay
        /// delivers its samples again when another page brings new signals.
        shown_in: Option<u64>,
        /// No sample is expected, only the time.
        by_time: bool,
    },
    NoPlot(RawEventId),
}

impl Default for SignalWorkspace {
    fn default() -> Self {
        Self::new()
    }
}

impl SignalWorkspace {
    /// Creates the workspace and starts the decode thread.
    #[must_use]
    pub fn new() -> Self {
        let (hub, startup_error) = match SignalHub::new() {
            Ok(hub) => (Some(hub), None),
            Err(error) => (None, Some(format!("Cannot start signal decoder: {error}"))),
        };
        Self {
            hub,
            startup_error,
            library: DbcLibrary::default(),
            ecus: EcuRoutes::default(),
            load_job: None,
            project_ids: HashSet::new(),
            project_entries: HashMap::new(),
            project_errors: HashMap::new(),
            project_job: None,
            measuring: false,
            project_disabled: HashSet::new(),
            project_queue: VecDeque::new(),
            project_generation: 0,
            job_generation: None,
            project_notes: Vec::new(),
            path_text: String::new(),
            file_picker: FilePicker::default(),
            dbc_start_dir: None,
            load_scope: ChannelScope::All,
            message: None,
            search: String::new(),
            collapsed_dbcs: HashSet::new(),
            expanded_messages: HashSet::new(),
            expanded_diagnostics: HashSet::new(),
            rows: Vec::new(),
            rows_truncated: false,
            rows_key: None,
            revision: 0,
            plot: PlotState::default(),
            frame_sources: Arc::new([]),
            frame_notes: Vec::new(),
            pending_bindings: Vec::new(),
            pending_display: HashMap::new(),
            project_graphics: None,
            picker_request: None,
            link: FrameLink::Idle,
            computed: ComputedSignals::default(),
            computed_editor: None,
            computed_units: Vec::new(),
            trigger_pick: None,
            favorites: Favorites::default(),
            described: favorites::Described::default(),
        }
    }

    /// Feed handle for an acquisition path, if the decoder is running.
    #[must_use]
    pub fn feed(&self, origin: FeedOrigin) -> Option<SignalFeed> {
        self.hub.as_ref().map(|hub| hub.feed(origin))
    }

    /// Loaded DBCs, for panels that bind to messages (Send).
    #[must_use]
    pub fn dbc_library(&self) -> &DbcLibrary {
        &self.library
    }

    /// Selects which acquisition path is decoded (live capture or replay).
    pub fn set_active_origin(&mut self, origin: FeedOrigin) {
        if self
            .hub
            .as_ref()
            .is_some_and(|hub| hub.set_active_origin(origin))
        {
            self.plot.reset_session();
        }
    }

    /// Clears decoded samples for a new capture or replay session.
    pub fn reset_session(&mut self) {
        if let Some(hub) = &self.hub {
            hub.reset();
        }
        self.plot.reset_session();
        if let Some(graphics) = &mut self.project_graphics {
            for view in &mut graphics.instances {
                view.plot.reset_session();
            }
        }
    }

    /// True while a DBC import runs or project DBCs are queued (repaint hint).
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.load_job.is_some() || !self.project_queue.is_empty()
    }

    /// Replaces the DBCs of a previously opened project with scoped inputs
    /// (DEV-029). DBCs loaded manually are kept. Files are imported one at a
    /// time through the normal [`DbcLoadJob`] path from [`Self::poll`]; a
    /// failing file is reported in [`Self::project_notes`] and does not stop
    /// the others (REQ-PATH-012).
    pub fn apply_project_dbcs(&mut self, inputs: Vec<crate::project_ui::ProjectDbcInput>) {
        self.dbc_start_dir = inputs
            .first()
            .and_then(|(input, _)| input.path().parent())
            .map(Path::to_path_buf);
        let old = std::mem::take(&mut self.project_ids);
        // Project widgets already own their portable bindings, including unresolved ones.
        // Standalone selections must not be polluted with project subscriptions.
        if let Some(hub) = self
            .hub
            .as_ref()
            .filter(|_| self.project_graphics.is_none())
        {
            let bindings = hub.with_state(|state| {
                state
                    .selection()
                    .iter()
                    .filter_map(|meta| {
                        let slot = self.library.slots().iter().find(|slot| {
                            old.contains(&slot.entry.id.get())
                                && Some(slot.entry.id) == meta.key.dbc_source()
                        })?;
                        let binding = binding_for(slot, &meta.key)?;
                        Some((binding, self.plot.display_settings(&meta.key)))
                    })
                    .collect::<Vec<_>>()
            });
            for (binding, settings) in bindings {
                if !self.pending_bindings.contains(&binding) {
                    if settings != SignalDisplay::default() {
                        self.pending_display.insert(binding.clone(), settings);
                    }
                    self.pending_bindings.push(binding);
                }
            }
        }
        for id in &old {
            self.library.remove(DbcSourceId::new(*id));
        }
        if !old.is_empty() {
            self.publish();
        }
        self.project_generation += 1;
        self.project_notes.clear();
        self.project_entries.clear();
        self.project_errors.clear();
        self.project_queue = inputs.into();
    }

    /// Applies temporary project activation state without reimporting a DBC
    /// or changing its priority or portable binding identity.
    pub(crate) fn set_project_dbc_overrides(&mut self, disabled: HashSet<(PathBuf, ChannelScope)>) {
        self.project_disabled = disabled;
        let changes: Vec<_> = self
            .library
            .slots()
            .iter()
            .filter(|slot| self.project_ids.contains(&slot.entry.id.get()))
            .filter_map(|slot| {
                let enabled = !slot.entry.path.as_ref().is_some_and(|path| {
                    self.project_disabled.contains(&(path.clone(), slot.scope))
                });
                (enabled != slot.enabled).then_some((slot.entry.id, enabled))
            })
            .collect();
        if !changes.is_empty() {
            for (id, enabled) in changes {
                self.library.set_enabled(id, enabled);
            }
            self.publish();
        }
    }

    /// Failures of the current project's DBC imports.
    #[must_use]
    pub fn project_notes(&self) -> &[String] {
        &self.project_notes
    }

    /// Imported definitions, including library-only resources.
    pub(crate) fn project_dbc_entry(&self, path: &Path) -> Option<&Arc<DbcEntry>> {
        self.project_entries.get(path)
    }

    /// Last import failure of a project resource, if any.
    pub(crate) fn project_dbc_error(&self, path: &Path) -> Option<&str> {
        self.project_errors.get(path).map(String::as_str)
    }

    /// Runtime assignment status for the exact project resource and channel.
    pub(crate) fn project_dbc_slot(&self, path: &Path, scope: ChannelScope) -> Option<&DbcSlot> {
        self.library.slots().iter().find(|slot| {
            self.project_ids.contains(&slot.entry.id.get())
                && slot.entry.path.as_deref() == Some(path)
                && slot.scope == scope
        })
    }

    /// Number of imported project resources, independently of assignments.
    #[must_use]
    pub fn project_dbc_count(&self) -> usize {
        self.project_entries.len()
    }

    /// Tells the value displays whether new samples are expected now.
    pub fn set_measuring(&mut self, measuring: bool) {
        self.measuring = measuring;
    }

    /// Polls the background import. Call once per UI frame.
    pub fn poll(&mut self) {
        if let Some(result) = self.load_job.as_ref().and_then(DbcLoadJob::poll) {
            let scope = self
                .load_job
                .take()
                .map_or(ChannelScope::All, |job| job.scope);
            let project_job = self.project_job.take();
            match self.job_generation.take() {
                Some(generation) if generation != self.project_generation => {}
                Some(_) => {
                    if let Some((path, assignment)) = project_job {
                        match result {
                            Ok(entry) => {
                                self.project_entries.insert(path, Arc::new(entry.clone()));
                                if let Some(scope) = assignment {
                                    self.finish_project_job(entry, scope);
                                }
                            }
                            Err(error) => {
                                self.project_errors.insert(path, error.clone());
                                self.project_notes.push(error);
                            }
                        }
                    }
                }
                None => self.finish_manual_job(result, scope),
            }
        }
        self.start_next_project_job();
    }

    fn finish_manual_job(
        &mut self,
        result: crate::dbc_library::DbcLoadResult,
        scope: ChannelScope,
    ) {
        match result {
            Ok(entry) => {
                let label = entry.label.clone();
                let (messages, diagnostics) = (entry.messages.len(), entry.diagnostics.len());
                match self.library.add(entry, scope) {
                    Ok(()) => {
                        self.message = Some(format!(
                            "Loaded {label}: {messages} messages, {diagnostics} diagnostics"
                        ));
                        self.publish();
                    }
                    Err(error) => self.message = Some(error),
                }
            }
            Err(error) => self.message = Some(error),
        }
    }

    fn finish_project_job(&mut self, entry: DbcEntry, scope: ChannelScope) {
        let (id, label) = (entry.id.get(), entry.label.clone());
        let enabled = !entry
            .path
            .as_ref()
            .is_some_and(|path| self.project_disabled.contains(&(path.clone(), scope)));
        match self.library.add(entry, scope) {
            Ok(()) => {
                self.project_ids.insert(id);
                self.library.set_enabled(DbcSourceId::new(id), enabled);
                self.publish();
            }
            Err(error) => self.project_notes.push(format!("{label}: {error}")),
        }
    }

    fn import_count(&self) -> usize {
        self.project_entries.len()
            + self
                .library
                .slots()
                .iter()
                .filter(|slot| !self.project_ids.contains(&slot.entry.id.get()))
                .count()
    }

    fn start_next_project_job(&mut self) {
        if self.load_job.is_some() {
            return;
        }
        let Some((input, scope)) = self.project_queue.pop_front() else {
            return;
        };
        // One verified parse per project file. Library-only definitions never
        // enter the decoder, and every assignment gets a distinct source ID.
        if let Some(cached) = self.project_entries.get(input.path()) {
            if let Some(scope) = scope {
                let mut entry = cached.as_ref().clone();
                entry.id = self.library.allocate_id();
                self.finish_project_job(entry, scope);
            }
            return;
        }
        if self.project_errors.contains_key(input.path()) {
            return;
        }
        if self.import_count() >= MAX_DBC_FILES {
            let error = format!(
                "{}: at most {MAX_DBC_FILES} DBC files can be loaded",
                input.path().display()
            );
            self.project_errors
                .insert(input.path().to_path_buf(), error.clone());
            self.project_notes.push(error);
            return;
        }
        let id = self.library.allocate_id();
        self.job_generation = Some(self.project_generation);
        self.project_job = Some((input.path().to_path_buf(), scope));
        self.load_job = Some(DbcLoadJob::start_project_file(
            id,
            input,
            scope.unwrap_or(ChannelScope::All),
        ));
    }

    fn start_load(&mut self, job: impl FnOnce(DbcSourceId, ChannelScope) -> DbcLoadJob) {
        if self.load_job.is_some() {
            return;
        }
        if self.import_count() >= MAX_DBC_FILES {
            self.message = Some(format!("At most {MAX_DBC_FILES} DBC files can be loaded"));
            return;
        }
        let id = self.library.allocate_id();
        self.message = None;
        self.job_generation = None;
        self.project_job = None;
        self.load_job = Some(job(id, self.load_scope));
    }

    fn publish(&mut self) {
        self.revision += 1;
        let snapshot = self.library.snapshot();
        let loaded: HashSet<u64> = snapshot.iter().map(|slot| slot.entry.id.get()).collect();
        if let Some(hub) = &self.hub {
            hub.with_state(|state| {
                state.set_dbc(snapshot);
                state.retain_dbcs(|id| loaded.contains(&id));
            });
        }
        self.check_computed();
        if let Some(graphics) = &mut self.project_graphics {
            graphics.reconcile(self.library.slots(), &self.ecus, self.hub.as_ref());
        } else {
            self.resolve_pending_bindings();
        }
    }

    fn resolve_pending_bindings(&mut self) {
        let Some(hub) = &self.hub else { return };
        let (slots, ecus) = (self.library.slots(), &self.ecus);
        let plot = &mut self.plot;
        let display = &mut self.pending_display;
        self.pending_bindings.retain(|binding| {
            let Some(meta) = resolve_binding(slots, ecus, binding) else {
                return true;
            };
            let key = meta.key.clone();
            if matches!(
                hub.with_state(|state| state.select(meta)),
                Err(SelectError::LimitReached)
            ) {
                return true;
            }
            plot.set_display_settings(&key, display.remove(binding).unwrap_or_default());
            false
        });
    }

    fn show_pending_bindings(&mut self, ui: &mut egui::Ui) {
        if self.pending_bindings.is_empty() {
            return;
        }
        egui::CollapsingHeader::new("Unresolved plot bindings")
            .default_open(true)
            .show(ui, |ui| {
                ui.label("Resolve the matching resource and channel scope. No file or ECU session is opened automatically.");
                for binding in &self.pending_bindings {
                    ui.label(binding.label());
                }
                if ui.add(icon_button(ToolbarIcon::Delete, "Forget unresolved bindings")).clicked() {
                    self.pending_bindings.clear();
                    self.pending_display.clear();
                }
            });
    }

    fn apply(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Select(slot, message, signal) => self.select(slot, message, signal),
                Action::Deselect(key) => {
                    if let Some(graphics) = &mut self.project_graphics {
                        if let Some(view) = graphics
                            .instances
                            .iter_mut()
                            .find(|view| Some(view.panel) == graphics.target)
                        {
                            if let Some(binding) = binding_for_key(self.library.slots(), &key) {
                                view.bindings.retain(|candidate| candidate != &binding);
                            }
                        }
                        graphics.reconcile(self.library.slots(), &self.ecus, self.hub.as_ref());
                    } else if let Some(hub) = &self.hub {
                        hub.with_state(|state| state.deselect(&key));
                        self.plot
                            .set_display_settings(&key, SignalDisplay::default());
                    }
                }
                Action::SetEnabled(id, _)
                | Action::MoveUp(id)
                | Action::MoveDown(id)
                | Action::Remove(id)
                | Action::SetScope(id, _)
                    if self.project_ids.contains(&id.get()) =>
                {
                    self.message =
                        Some("Manage project DBC assignments in the Database widget.".into());
                }
                Action::SetEnabled(id, enabled) => {
                    self.library.set_enabled(id, enabled);
                    self.publish();
                }
                Action::MoveUp(id) => {
                    self.library.move_up(id);
                    self.publish();
                }
                Action::MoveDown(id) => {
                    self.library.move_down(id);
                    self.publish();
                }
                Action::Remove(id) => {
                    self.library.remove(id);
                    self.publish();
                }
                Action::SetScope(id, scope) => {
                    self.library.set_scope(id, scope);
                    self.publish();
                }
                Action::ToggleDbc(id) => {
                    if !self.collapsed_dbcs.remove(&id) {
                        self.collapsed_dbcs.insert(id);
                    }
                    self.revision += 1;
                }
                Action::ToggleMessage(id, can_id) => {
                    if !self.expanded_messages.remove(&(id, can_id)) {
                        self.expanded_messages.insert((id, can_id));
                    }
                    self.revision += 1;
                }
                Action::Favorite(binding) => self.toggle_favorite(&binding),
                Action::ToggleDiagnostics(id) => {
                    if !self.expanded_diagnostics.remove(&id) {
                        self.expanded_diagnostics.insert(id);
                    }
                    self.revision += 1;
                }
            }
        }
    }

    fn select(&mut self, slot: usize, message: usize, signal: usize) {
        let Some(slot) = self.library.slots().get(slot) else {
            return;
        };
        let Some(message_ref) = slot.entry.messages.get(message) else {
            return;
        };
        let Some(signal) = message_ref.message.signals.get(signal) else {
            return;
        };
        let meta = SeriesMeta::new(
            slot.entry.id.get(),
            message_ref.can_id,
            &message_ref.message,
            signal,
        );
        let binding = binding_for(slot, &meta.key);
        self.select_meta(meta, binding);
    }

    fn select_meta(&mut self, meta: SeriesMeta, binding: Option<SignalBinding>) {
        let Some(hub) = &self.hub else { return };
        if let Some(graphics) = &mut self.project_graphics {
            let Some(view) = graphics
                .instances
                .iter_mut()
                .find(|view| Some(view.panel) == graphics.target)
            else {
                self.message =
                    Some("Add a Graphics or Numeric Display widget to this page first.".into());
                return;
            };
            let Some(binding) = binding else {
                self.message = Some("Signal has no stable resource identity.".into());
                return;
            };
            if !view.bindings.contains(&binding) {
                if view.bindings.len() >= MAX_SELECTED {
                    self.message = Some(format!(
                        "At most {MAX_SELECTED} bindings per measurement widget."
                    ));
                    return;
                }
                self.favorites.used(std::slice::from_ref(&binding));
                view.bindings.push(binding);
            }
            graphics.reconcile(self.library.slots(), &self.ecus, self.hub.as_ref());
            self.message = None;
            return;
        }
        let pending_match = binding
            .as_ref()
            .is_some_and(|binding| self.pending_bindings.contains(binding));
        let result = hub.with_state(|state| {
            if !state.is_selected(&meta.key)
                && !pending_match
                && state.selection().len() + self.pending_bindings.len() >= MAX_SELECTED
            {
                return Err(SelectError::LimitReached);
            }
            state.select(meta)
        });
        if !matches!(result, Err(SelectError::LimitReached)) {
            if let Some(binding) = binding {
                self.pending_bindings
                    .retain(|candidate| candidate != &binding);
            }
        }
        self.message = match result {
            Ok(()) | Err(SelectError::Duplicate) => None,
            Err(SelectError::LimitReached) => Some(format!(
                "At most {MAX_SELECTED} signals can be plotted at once"
            )),
        };
    }

    fn latest_views(&self) -> Live {
        let Some(hub) = &self.hub else {
            return Live::default();
        };
        hub.with_state(|state| {
            let mut live = Live {
                measuring: self.measuring,
                selected: if let Some(graphics) = &self.project_graphics {
                    graphics
                        .instances
                        .iter()
                        .find(|view| Some(view.panel) == graphics.target)
                        .map_or_else(HashSet::new, |view| view.resolved.clone())
                } else {
                    state.selection().iter().map(|m| m.key.clone()).collect()
                },
                views: HashMap::new(),
            };
            let xcp = state.xcp_catalog();
            for series in state.series() {
                let unit = xcp
                    .iter()
                    .find(|meta| meta.key == series.meta.key)
                    .map_or(series.meta.unit.as_str(), |meta| meta.unit.as_str());
                let age_s = state.effective_age(series);
                let view = match series.latest().copied() {
                    None => LatestView {
                        text: "no data".to_owned(),
                        raw: String::new(),
                        freshness: Freshness::NoData,
                        age_s: None,
                        valid: false,
                    },
                    Some(sample) => {
                        let text = sample_text(series, &sample, unit, None);
                        LatestView {
                            text,
                            raw: sample.raw_display(),
                            freshness: state.freshness(series),
                            age_s,
                            valid: sample.valid() && sample.value().is_finite(),
                        }
                    }
                };
                live.views
                    .entry(series.meta.key.clone())
                    .or_default()
                    .push((series.bus.label(), view));
            }
            live
        })
    }

    fn show_xcp_signals(&mut self, ui: &mut egui::Ui, latest: &Live) -> usize {
        let Some(hub) = &self.hub else { return 0 };
        let (mut catalog, active, data_generation) = hub.with_state(|state| {
            (
                state.xcp_catalog(),
                state.xcp_active(),
                state.data_generation(),
            )
        });
        if catalog.is_empty() {
            return 0;
        }
        let query = tokens(&self.search);
        catalog.retain(|meta| xcp_catalog_matches(meta, &query));
        let matches = catalog.len();
        if matches == 0 {
            return 0;
        }
        let mut selected = Vec::new();
        let mut actions = Vec::new();
        egui::CollapsingHeader::new("XCP DAQ measurements")
            .default_open(true)
            .show(ui, |ui| {
                ui.weak(if active {
                    "Verified acquisition · shared with Graphics and Numeric"
                } else {
                    "Acquisition stopped · saved bindings remain available"
                });
                for meta in catalog {
                    let detail = meta.key.as_xcp().map_or_else(
                        || meta.key.source_label(),
                        |key| {
                            let source = key.source_label();
                            // Without an ECU the source already names the channel.
                            match key.ecu() {
                                Some(_) => format!("{source} · {}", channel_label(key.channel())),
                                None => source,
                            }
                        },
                    );
                    let binding = binding_for_key(self.library.slots(), &meta.key);
                    let drag = binding.clone().map(|binding| DragPayload::Measurement {
                        binding,
                        generation: self.project_generation,
                        revision: self.revision,
                        data_generation,
                    });
                    let hint = "Acquire and bind this measurement";
                    let name = meta.key.name();
                    let favorite = binding.as_ref().and_then(|one| self.favorites.state(one));
                    let row = (name, detail.as_str(), hint);
                    match catalog_row(ui, row, &meta, latest, drag, favorite) {
                        Some(RowAction::Select(true)) => selected.push(meta),
                        Some(RowAction::Select(false)) => {
                            actions.push(Action::Deselect(meta.key));
                        }
                        Some(RowAction::Star) => actions.extend(binding.map(Action::Favorite)),
                        None => {}
                    }
                }
            });
        for meta in selected {
            let binding = binding_for_key(self.library.slots(), &meta.key);
            self.select_meta(meta, binding);
        }
        self.apply(actions);
        matches
    }

    /// Follows the computed signals of the open project and returns the changes
    /// made here. Call it every frame and report each change with
    /// [`Self::computed_accepted`].
    pub(crate) fn follow_computed<'a>(
        &mut self,
        project: Option<&canexus_project::LoadedProject>,
        files: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Vec<computed_signals::Change> {
        if project.is_none() {
            self.computed_editor = None;
        }
        self.favorites.follow(project);
        let home = project.map(|project| self.computed.home_of(project));
        let changed = self.computed.take_over(home, files);
        let units = |state: &crate::signal_store::StoreState| -> Vec<_> {
            let catalog = state.xcp_catalog().into_iter();
            catalog.map(|meta| (meta.key, meta.unit)).collect()
        };
        // Units of ECU signals are known once they were measured.
        let units = self
            .hub
            .as_ref()
            .filter(|_| !self.computed.entries().is_empty() || self.computed_editor.is_some())
            .map(|hub| hub.with_state(|state| units(state)))
            .unwrap_or_default();
        if changed || units != self.computed_units {
            self.computed_units = units;
            self.check_computed();
        }
        self.computed.changes()
    }

    /// Keeps the favorite signals of each project in `directory`.
    pub(crate) fn keep_favorites_in(&mut self, directory: PathBuf) {
        self.favorites.keep_in(directory);
    }

    pub(crate) fn computed_accepted(&mut self, id: &str, result: Result<(), String>) {
        self.computed.accepted(id, result);
    }

    /// Finds the signal of a formula, with its unit if that is known.
    fn computed_input(
        slots: &[DbcSlot],
        ecus: &EcuRoutes,
        frames: &FrameSources,
        units: &[(SignalKey, String)],
        binding: &SignalBinding,
    ) -> Option<SeriesMeta> {
        let mut meta = resolve_binding(slots, ecus, binding)?;
        if meta.key.as_xcp().is_some() {
            if let Some((_, unit)) = units.iter().find(|(key, _)| *key == meta.key) {
                meta.unit.clone_from(unit);
            }
        } else if meta.key.as_canopen().is_some() {
            let mut signals = frames.iter().flat_map(|source| source.signals());
            return signals.find(|known| known.key == meta.key).cloned();
        }
        Some(meta)
    }

    fn check_computed(&mut self) {
        let (slots, ecus) = (self.library.slots(), &self.ecus);
        let frames = &self.frame_sources;
        let units = &self.computed_units;
        self.computed
            .check(&|binding| Self::computed_input(slots, ecus, frames, units, binding));
        if let Some(editor) = &mut self.computed_editor {
            editor.outdated = true;
        }
        self.revision += 1;
        if let Some(hub) = &self.hub {
            hub.with_state(|state| state.set_computed(Arc::clone(self.computed.set())));
        }
    }

    /// ECU signals that a display needs, also through computed signals.
    pub(crate) fn measured_signals(&self, preferences: &PlotPreferences) -> Vec<XcpSignalKey> {
        let mut signals = preferences.xcp_signals(&self.ecus);
        for binding in &preferences.bindings {
            if let SignalBinding::Computed(signal) = binding {
                let key = computed_signals::meta(&signal.computed, "").key;
                let sources = self.computed.set().sources(&key).iter();
                signals.extend(sources.filter_map(|key| key.as_xcp().cloned()));
            }
        }
        let mut seen = HashSet::new();
        signals.retain(|key| seen.insert(key.clone()));
        signals
    }

    /// Computed signals that match a search, all without one.
    pub(crate) fn computed_candidates(&self, query: &str) -> Vec<&computed_signals::Entry> {
        let query = tokens(query);
        let entries = self.computed.entries().iter();
        entries
            .filter(|entry| {
                let own = &entry.definition;
                let texts = [&own.name, &own.unit, &own.formula, &own.id].map(String::as_str);
                token_mask(&query, texts) == full_mask(query.len())
            })
            .collect()
    }

    /// Draws the open editor of a computed signal.
    pub(crate) fn show_computed_editor(&mut self, ctx: &egui::Context) {
        let Some(editor) = &mut self.computed_editor else {
            return;
        };
        let (slots, ecus) = (self.library.slots(), &self.ecus);
        let frames = &self.frame_sources;
        let units = &self.computed_units;
        let answer = editor.show(ctx, &mut self.computed, &|binding| {
            Self::computed_input(slots, ecus, frames, units, binding)
        });
        if answer.pick {
            self.picker_request = Some(PickerTarget::Formula);
        }
        if answer.close {
            self.computed_editor = None;
        }
        if answer.changed {
            self.check_computed();
        }
    }

    /// Title and present signals of a target of the picker.
    pub(crate) fn picker_target(
        &self,
        target: PickerTarget,
    ) -> Option<(String, Vec<SignalBinding>)> {
        match target {
            PickerTarget::Panel(panel) => self.graphics_bindings(panel),
            PickerTarget::Formula => {
                let editor = self.computed_editor.as_ref()?;
                let inputs = editor.inputs();
                let inputs = inputs.map(|input| self.computed.binding_of(input));
                Some(("the formula".to_owned(), inputs.collect()))
            }
            PickerTarget::Trigger => {
                let open = matches!(self.trigger_pick, Some(None));
                open.then(|| ("the trigger".to_owned(), Vec::new()))
            }
        }
    }

    /// Adds a signal chosen in the picker.
    pub(crate) fn picker_add(
        &mut self,
        target: PickerTarget,
        binding: SignalBinding,
    ) -> Result<(), String> {
        match target {
            PickerTarget::Panel(panel) => self
                .add_project_bindings(panel, &[binding])
                .map_err(str::to_owned),
            PickerTarget::Formula => {
                let editor = self.computed_editor.as_mut();
                let editor = editor.ok_or("The formula is no longer open")?;
                editor.add(&self.computed, &binding)?;
                self.favorites.used(&[binding]);
                Ok(())
            }
            PickerTarget::Trigger => {
                let signal = self.value_signal(&self.computed.input_of(&binding)?)?;
                self.trigger_pick = Some(Some(signal));
                self.favorites.used(&[binding]);
                Ok(())
            }
        }
    }

    /// Opens the picker for a condition of a trigger, or closes it.
    pub(crate) fn pick_for_trigger(&mut self, open: bool) {
        self.trigger_pick = open.then_some(None);
        if open {
            self.picker_request = Some(PickerTarget::Trigger);
        }
    }

    /// The signal chosen for a trigger, once.
    pub(crate) fn take_trigger_signal(&mut self) -> Option<ValueSignal> {
        self.trigger_pick.take_if(|pick| pick.is_some()).flatten()
    }

    /// A saved signal of a trigger, or why it cannot be used.
    pub(crate) fn value_signal(&self, input: &ComputedInput) -> Result<ValueSignal, String> {
        let (name, meta) = match input {
            ComputedInput::Computed { id } => {
                let mut entries = self.computed.entries().iter();
                let entry = entries.find(|entry| &entry.definition.id == id);
                let entry = entry.ok_or("The computed signal does not exist")?;
                let name = entry.definition.name.clone();
                if entry.check.error.is_some() {
                    return Err(format!("The computed signal {name} has no value"));
                }
                (name, entry.meta())
            }
            other => {
                let binding = self.computed.binding_of(other);
                let (slots, ecus) = (self.library.slots(), &self.ecus);
                let name = computed_signals::short_name(other);
                // Units of ECU variables are known only while they are
                // measured; a trigger does not start again for them.
                let meta = Self::computed_input(slots, ecus, &self.frame_sources, &[], &binding);
                let meta = meta.ok_or_else(|| format!("The project has no signal {name}"))?;
                (name, meta)
            }
        };
        Ok(ValueSignal {
            input: input.clone(),
            name,
            meta,
        })
    }

    /// ECU variables behind signals of the store.
    pub(crate) fn measured_sources(&self, keys: &[&SignalKey]) -> Vec<XcpSignalKey> {
        let mut signals = Vec::new();
        for key in keys {
            signals.extend(key.as_xcp().cloned());
            let sources = self.computed.set().sources(key).iter();
            signals.extend(sources.filter_map(|key| key.as_xcp().cloned()));
        }
        signals
    }

    /// CANopen signals that match a search.
    pub(crate) fn canopen_candidates(&self, query: &str) -> Vec<&SeriesMeta> {
        let query = tokens(query);
        let mut found = Vec::new();
        for source in self.frame_sources.iter() {
            let id = format!("0x{:X}", source.can_id().raw());
            let signals = source.signals().iter();
            found.extend(signals.filter(|meta| canopen_matches(meta, &id, &query)));
        }
        found
    }

    /// The computed signal whose formula is open.
    pub(crate) fn edited_formula(&self) -> Option<&str> {
        self.computed_editor.as_ref()?.id()
    }

    /// Lists the computed signals of the project.
    fn show_computed_signals(&mut self, ui: &mut egui::Ui, latest: &Live) -> usize {
        if !self.computed.project_open() {
            return 0;
        }
        let shown = self.computed_candidates(&self.search);
        let matches = shown.len();
        if matches == 0 && !self.search.trim().is_empty() {
            return 0;
        }
        let data_generation = self.data_generation().unwrap_or_default();
        let mut open = None;
        let mut change = None;
        egui::CollapsingHeader::new("Computed signals")
            .default_open(true)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ds::button(ui, ButtonKind::Secondary, "New computed signal…", true)
                        .on_hover_text("Calculate a signal with a formula or a script")
                        .clicked()
                    {
                        open = Some(Editor::new());
                    }
                    if let Some(error) = &self.computed.error {
                        let text = format!("Not saved in the project: {error}");
                        ds::status(ui, StatusKind::Error, &text);
                    }
                });
                for entry in shown {
                    let own = &entry.definition;
                    let meta = entry.meta();
                    let drag = DragPayload::Measurement {
                        binding: entry.binding(),
                        generation: self.project_generation,
                        revision: self.revision,
                        data_generation,
                    };
                    ui.push_id(&own.id, |ui| {
                        ui.horizontal(|ui| {
                            let label = format!("Change {}", own.name);
                            if compact_icon(ui, ToolbarIcon::Edit, &label, &label).clicked() {
                                open = Some(Editor::open(own));
                            }
                            let hint = "Show this signal in the measurement widget";
                            let detail = entry.origin();
                            let row = (own.name.as_str(), detail.as_str(), hint);
                            let favorite = self.favorites.state(&entry.binding());
                            let row = catalog_row(ui, row, &meta, latest, Some(drag), favorite);
                            if let Some(action) = row {
                                change = Some((action, meta, entry.binding()));
                            }
                        });
                        if let Some(error) = &entry.check.error {
                            ds::status(ui, StatusKind::Error, error);
                        }
                        if let Some(warning) = &entry.check.warning {
                            ds::status(ui, StatusKind::Warning, warning);
                        }
                    });
                }
            });
        if open.is_some() {
            self.computed_editor = open;
        }
        match change {
            Some((RowAction::Select(true), meta, binding)) => {
                self.select_meta(meta, Some(binding));
            }
            Some((RowAction::Select(false), meta, _)) => {
                self.apply(vec![Action::Deselect(meta.key)]);
            }
            Some((RowAction::Star, _, binding)) => self.toggle_favorite(&binding),
            None => {}
        }
        matches
    }

    /// Replaces the passive frame sources, such as CANopen PDO mappings.
    /// Saved bindings stay and resolve against the new sources.
    pub(crate) fn set_frame_sources(&mut self, sources: FrameSources, notes: Vec<String>) {
        self.frame_notes = notes;
        let Some(hub) = &self.hub else { return };
        match hub.with_state(|state| state.set_frame_sources(Arc::clone(&sources))) {
            Ok(()) => {
                self.frame_sources = sources;
                self.check_computed();
            }
            Err(error) => self
                .frame_notes
                .push(format!("PDO signals not updated: {error:?}")),
        }
    }

    /// Lists the PDO signals of the assigned device descriptions, by PDO.
    fn show_canopen_signals(&mut self, ui: &mut egui::Ui, latest: &Live) -> usize {
        let query = tokens(&self.search);
        let groups: Vec<(&dyn FrameSource, Vec<&SeriesMeta>)> = self
            .frame_sources
            .iter()
            .filter_map(|source| {
                let id = format!("0x{:X}", source.can_id().raw());
                let signals: Vec<_> = source
                    .signals()
                    .iter()
                    .filter(|meta| query.is_empty() || canopen_matches(meta, &id, &query))
                    .collect();
                (!signals.is_empty()).then_some((source.as_ref(), signals))
            })
            .collect();
        let matches = groups.iter().map(|(_, signals)| signals.len()).sum();
        if matches == 0 && self.frame_notes.is_empty() {
            return 0;
        }
        let data_generation = self.data_generation().unwrap_or_default();
        let mut selected = Vec::new();
        let mut actions = Vec::new();
        egui::CollapsingHeader::new("CANopen PDO signals")
            .default_open(true)
            .show(ui, |ui| {
                ui.weak("Described by EDS/DCF · not verified against the device");
                for note in &self.frame_notes {
                    ds::status(ui, StatusKind::Warning, note);
                }
                for (source, signals) in groups {
                    let Some(first) = signals[0].key.as_canopen() else {
                        continue;
                    };
                    let title = format!("{} · 0x{:X}", first.source_label(), source.can_id().raw());
                    egui::CollapsingHeader::new(title)
                        .id_salt((
                            "canopen-pdo",
                            &first.signal().resource,
                            first.source_label(),
                        ))
                        .open((!query.is_empty()).then_some(true))
                        .show(ui, |ui| {
                            for meta in signals {
                                let Some(key) = meta.key.as_canopen() else {
                                    continue;
                                };
                                let binding = SignalBinding::Canopen(key.signal().clone());
                                let drag = DragPayload::Measurement {
                                    binding: binding.clone(),
                                    generation: self.project_generation,
                                    revision: self.revision,
                                    data_generation,
                                };
                                let detail = object_address(key);
                                let hint = "Show this object in the measurement widget";
                                let row = (meta.key.name(), detail.as_str(), hint);
                                let favorite = self.favorites.state(&binding);
                                match catalog_row(ui, row, meta, latest, Some(drag), favorite) {
                                    Some(RowAction::Select(true)) => selected.push(meta.clone()),
                                    Some(RowAction::Select(false)) => {
                                        actions.push(Action::Deselect(meta.key.clone()));
                                    }
                                    Some(RowAction::Star) => {
                                        actions.push(Action::Favorite(binding));
                                    }
                                    None => {}
                                }
                            }
                        })
                        .header_response
                        .on_hover_text(&first.signal().resource);
                }
            });
        for meta in selected {
            let binding = binding_for_key(self.library.slots(), &meta.key);
            self.select_meta(meta, binding);
        }
        self.apply(actions);
        matches
    }

    #[cfg(test)]
    pub fn show_explorer(&mut self, ui: &mut egui::Ui) {
        self.show_explorer_with_uds(ui, |_, _| 0);
    }

    /// The diagnostic panel owns the catalog. Search and drop targets are shared.
    pub(crate) fn show_explorer_with_uds(
        &mut self,
        ui: &mut egui::Ui,
        uds: impl FnOnce(&mut egui::Ui, &str) -> usize,
    ) {
        design_system::native_scope(ui, |ui| self.show_explorer_native(ui, uds));
    }

    fn show_explorer_native(
        &mut self,
        ui: &mut egui::Ui,
        uds: impl FnOnce(&mut egui::Ui, &str) -> usize,
    ) {
        if let Some(error) = &self.startup_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        self.load_controls(ui);
        if self.project_graphics.is_none() {
            self.show_pending_bindings(ui);
        }
        let latest = self.latest_views();
        let selected = latest.selected.len();
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            ds::search_field(
                ui,
                "signal-search",
                "Search",
                &mut self.search,
                "name, source, ID, unit, value label",
            );
            if let Some(graphics) = &mut self.project_graphics {
                target_combo(ui, graphics);
            }
            ui.spacing_mut().item_spacing.x = Spacing::GutterLg.points();
            ui.weak(format!("{selected} of {MAX_SELECTED} signals shown"))
                .on_hover_text("Signals in the measurement widgets of this project.");
            self.decoder_status(ui);
        });
        if let Some(message) = &self.message {
            ui.label(message);
        }
        let provider_matches = self.show_favorites(ui, &latest)
            + self.show_computed_signals(ui, &latest)
            + self.show_xcp_signals(ui, &latest)
            + self.show_canopen_signals(ui, &latest)
            + uds(ui, &self.search);
        ui.separator();

        let key = (self.revision, self.search.clone());
        if self.rows_key.as_ref() != Some(&key) {
            let (rows, truncated) = build_rows(
                self.library.slots(),
                &self.search,
                &self.collapsed_dbcs,
                &self.expanded_messages,
                &self.expanded_diagnostics,
            );
            self.rows = rows;
            self.rows_truncated = truncated;
            self.rows_key = Some(key.clone());
        }
        if self.library.slots().is_empty() {
            if provider_matches == 0 {
                ds::empty_state(ui, "No matching measurement objects.");
            }
            return;
        }
        if self.rows.is_empty() && provider_matches == 0 {
            ds::empty_state(ui, "No signal matches the search.");
        }
        let mut actions = Vec::new();
        let slots = self.library.slots();
        let rows = &self.rows;
        let selection_id = ui.make_persistent_id("trace-filter-source-selection");
        let revision = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            key.hash(&mut hasher);
            hasher.finish()
        };
        let mut selection = ui
            .ctx()
            .data(|data| data.get_temp::<crate::trace_filter_ui::SourceSelection>(selection_id))
            .unwrap_or_default();
        selection.reset_if_changed(revision);
        selection.scope_explorer(self.project_generation, self.revision);
        let batch = self.project_graphics.as_ref().and_then(|graphics| {
            let panel = graphics.target?;
            design_system::native_scope(ui, |ui| {
                ds::button(
                    ui,
                    ButtonKind::Secondary,
                    "Add selected signals to target",
                    !selection.is_empty(),
                )
                .on_hover_text("Select signal rows with Ctrl or Shift, then activate this button.")
                .clicked()
            })
            .inner
            .then(|| {
                (
                    panel,
                    selection.targets(|index| filter_target(rows, index, slots)),
                )
            })
        });
        let row_height = ds::table_row_content_height(ui);
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show_rows(ui, row_height, rows.len(), |ui, range| {
                ui.spacing_mut().interact_size.y = row_height;
                for index in range {
                    ui.horizontal(|ui| {
                        row_ui(
                            ui,
                            rows[index],
                            slots,
                            &latest,
                            &mut actions,
                            &mut selection,
                            index,
                            rows,
                            &self.project_ids,
                            &self.favorites,
                        );
                    });
                }
            });
        ui.ctx()
            .data_mut(|data| data.insert_temp(selection_id, selection));
        if self.rows_truncated {
            ui.weak(format!(
                "Showing the first {MAX_ROWS} rows; refine the search."
            ));
        }
        if let Some((panel, targets)) = batch {
            self.message = self
                .add_graphics_targets(panel, &targets, self.project_generation, self.revision)
                .err()
                .map(str::to_owned);
        }
        self.apply(actions);
    }

    /// Decoder counters in one compact text; details are in the hover.
    fn decoder_status(&self, ui: &mut egui::Ui) {
        if let Some(hub) = &self.hub {
            let c = hub.counters();
            let details = format!(
                "Decoded {}   ring evicted {}   dropped frames {}   dropped measurement samples {}   provider drops {}   foreign samples {}   decode errors {}   out of order {}   clock mismatch {}",
                c.decoded_samples,
                c.evicted_samples,
                c.queue_dropped_frames,
                c.queue_dropped_samples,
                c.provider_dropped_samples,
                c.foreign_samples,
                c.decode_errors,
                c.out_of_order,
                c.clock_mismatch
            );
            let issues = decoder_issue_count(&c);
            ui.weak(format!("Decoded {}", c.decoded_samples))
                .on_hover_text(&details);
            if issues != 0 {
                ds::status(ui, StatusKind::Warning, &format!("{issues} decoder issues"))
                    .on_hover_text(&details);
            }
        }
    }

    fn load_controls(&mut self, ui: &mut egui::Ui) {
        let mut load_file = false;
        let mut load_demo = false;
        ui.horizontal_wrapped(|ui| {
            let edit = ds::text_field(
                ui,
                "DBC file",
                egui::TextEdit::singleline(&mut self.path_text)
                    .hint_text("path/to/file.dbc")
                    .desired_width(200.0),
                false,
            );
            if edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                load_file = true;
            }
            if browse_button(ui, "Browse DBC files…") {
                self.file_picker.open(
                    ui,
                    "Choose a DBC file",
                    DBC_FILTER,
                    &self.path_text,
                    self.dbc_start_dir.as_deref(),
                );
            }
            scope_combo(ui, "load-scope", &mut self.load_scope);
            let can_load = self.load_job.is_none() && !self.path_text.trim().is_empty();
            if ds::button(ui, ButtonKind::Secondary, "Load DBC...", can_load)
                .on_disabled_hover_text("Enter a file path first")
                .clicked()
            {
                load_file = true;
            }
            if ds::button(
                ui,
                ButtonKind::Quiet,
                "Load demo DBC",
                self.load_job.is_none(),
            )
            .on_hover_text("Fabricated DBC matching the virtual capture frames")
            .clicked()
            {
                load_demo = true;
            }
            if let Some(job) = &self.load_job {
                ui.spinner();
                ui.label(format!("Importing {}", job.label));
            }
        });
        if let Some(file) = self.file_picker.ui(ui) {
            self.path_text = crate::project_start::display_path(&file.display().to_string());
        }
        if load_file && !self.path_text.trim().is_empty() {
            let path = PathBuf::from(self.path_text.trim());
            self.start_load(|id, scope| DbcLoadJob::start_file(id, path, scope));
        } else if load_demo {
            self.start_load(DbcLoadJob::start_demo);
        }
    }

    /// Asks the desktop to show a frame of a Trace in a plot.
    pub(crate) fn request_frame(&mut self, event: &Observed<CanFrame>) {
        self.link = FrameLink::Requested(*event);
    }

    pub(crate) fn take_frame_request(&mut self) -> Option<Observed<CanFrame>> {
        let FrameLink::Requested(event) = self.link else {
            return None;
        };
        self.link = FrameLink::Idle;
        Some(event)
    }

    /// Why the frame was not shown in a plot.
    pub(crate) fn frame_notice(&self, frame: RawEventId) -> Option<&'static str> {
        matches!(self.link, FrameLink::NoPlot(id) if id == frame)
            .then_some("There is no Graphics widget with signals.")
    }

    /// Whether a signal comes from messages like this frame.
    pub(crate) fn binding_shows(
        &self,
        binding: &SignalBinding,
        event: &Observed<CanFrame>,
    ) -> bool {
        match binding {
            SignalBinding::Dbc(dbc) => {
                dbc.can_id() == Some(event.value.id())
                    && dbc
                        .channel
                        .is_none_or(|channel| channel == event.channel.get())
            }
            SignalBinding::Xcp(xcp) => self.ecus.key(xcp).is_some_and(|key| {
                key.response_id() == event.value.id() && key.channel() == event.channel
            }),
            SignalBinding::Uds(_) => false,
            SignalBinding::Canopen(_) | SignalBinding::Computed(_) => {
                let key = resolve_binding(&[], &self.ecus, binding).map(|meta| meta.key);
                self.hub.as_ref().zip(key).is_some_and(|(hub, key)| {
                    hub.with_state(|state| {
                        let time = state.time_for_selected_event(event, |other| *other == key);
                        time.is_some()
                    })
                })
            }
        }
    }

    /// Plot on the shown pages for this frame: one with the decoded sample,
    /// otherwise one with a signal of such messages.
    pub(crate) fn plot_for_frame(&self, event: &Observed<CanFrame>) -> Option<Panel> {
        let hub = self.hub.as_ref()?;
        let views = self.shown_plots();
        let sampled = views.iter().find(|view| {
            hub.with_state(|state| {
                let time = state.time_for_selected_event(event, |key| view.resolved.contains(key));
                time.is_some()
            })
        });
        let subscribed = || {
            views.iter().find(|view| {
                let mut bindings = view.bindings.iter();
                bindings.any(|binding| self.binding_shows(binding, event))
            })
        };
        sampled.or_else(subscribed).map(|view| view.panel)
    }

    /// Plot with signals on the shown pages, for the time of a frame.
    pub(crate) fn plot_for_time(&self) -> Option<Panel> {
        let views = self.shown_plots();
        let filled = views.iter().find(|view| !view.bindings.is_empty());
        filled.map(|view| view.panel)
    }

    /// Plots on the shown pages, first the target of new signals.
    fn shown_plots(&self) -> Vec<&GraphicsInstance> {
        let Some(graphics) = &self.project_graphics else {
            return Vec::new();
        };
        let on_page = graphics
            .active
            .iter()
            .filter(|(_, _, kind)| kind.is_plot())
            .map(|(panel, _, _)| *panel);
        let target = graphics.target;
        let (first, others): (Vec<_>, Vec<_>) = on_page.partition(|panel| Some(*panel) == target);
        first
            .into_iter()
            .chain(others)
            .filter_map(|panel| graphics.instances.iter().find(|view| view.panel == panel))
            .collect()
    }

    /// Moves the cursor of a plot to the decoded sample of a frame, or with
    /// `by_time` only to its time. A plot that has just been opened gets some
    /// time to receive the sample; without one the time is enough, too.
    /// Without project pages there is only one plot.
    pub(crate) fn focus_frame_in(
        &mut self,
        panel: Option<Panel>,
        event: &Observed<CanFrame>,
        by_time: bool,
    ) {
        self.link = match (panel, &self.project_graphics) {
            (Some(panel), Some(_)) => FrameLink::Waiting {
                panel,
                event: *event,
                until: Instant::now() + FRAME_LINK_WAIT,
                shown_in: None,
                by_time,
            },
            (None, Some(_)) => FrameLink::NoPlot(event.id),
            (_, None) => {
                if let Some(hub) = &self.hub {
                    self.plot.focus_frame(hub, event, true);
                }
                FrameLink::Idle
            }
        };
    }

    /// Continues [`Self::focus_frame_in`]; once per frame.
    pub(crate) fn poll_frame_link(&mut self, ctx: &egui::Context) {
        let FrameLink::Waiting {
            panel,
            event,
            until,
            shown_in,
            by_time,
        } = self.link
        else {
            return;
        };
        let view = self.project_graphics.as_mut().and_then(|graphics| {
            let mut views = graphics.instances.iter_mut();
            views.find(|view| view.panel == panel)
        });
        let Some((view, hub)) = view.zip(self.hub.as_ref()) else {
            self.link = FrameLink::Idle;
            return;
        };
        let expired = Instant::now() >= until;
        let generation = hub.with_state(|state| state.data_generation());
        if shown_in != Some(generation) {
            let shown = view.plot.focus_frame(hub, &event, by_time || expired);
            self.link = FrameLink::Waiting {
                panel,
                event,
                until,
                shown_in: shown.then_some(generation),
                by_time,
            };
        }
        if expired {
            self.link = FrameLink::Idle;
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(50));
    }

    /// Takes an explicit request to inspect a raw sample.
    pub fn take_inspection(&mut self) -> Option<(u64, RawEventId)> {
        self.plot.take_inspection(self.hub.as_ref()?)
    }

    /// Current decoded dataset generation for an outstanding navigation request.
    pub(crate) fn data_generation(&self) -> Option<u64> {
        self.hub
            .as_ref()
            .map(|hub| hub.with_state(|state| state.data_generation()))
    }

    /// Reports the result of raw frame navigation in the plot panel.
    pub fn report_link(&mut self, message: &str) {
        if let Some(graphics) = &mut self.project_graphics {
            if let Some(view) = graphics
                .instances
                .iter_mut()
                .find(|view| Some(view.panel) == graphics.navigation_target)
            {
                view.plot.report_link(message);
            }
        } else {
            self.plot.report_link(message);
        }
    }

    /// A successful binding can offer a sampling dialog. It cannot authorize TX.
    pub(crate) fn take_uds_drop(&mut self) -> Option<UdsSignalKey> {
        self.project_graphics.as_mut()?.uds_drop.take()
    }

    pub(crate) fn uds_hub(&self) -> Option<&SignalHub> {
        self.hub.as_ref()
    }

    /// One entry per active consumer. The diagnostic scheduler shares reads by DID.
    pub(crate) fn uds_keys(&self) -> impl Iterator<Item = &UdsSignalKey> {
        self.project_graphics.iter().flat_map(|graphics| {
            graphics
                .instances
                .iter()
                .filter(|view| {
                    graphics.active.iter().any(|(panel, _, kind)| {
                        *panel == view.panel && *kind != DisplayKind::Calibration
                    })
                })
                .flat_map(|view| view.resolved.iter().filter_map(SignalKey::as_uds))
        })
    }

    pub(crate) fn project_graphics_preferences(&self) -> Vec<(Panel, PlotPreferences)> {
        self.project_graphics
            .as_ref()
            .map_or_else(Vec::new, |graphics| {
                graphics
                    .instances
                    .iter()
                    .map(|view| (view.panel, view.preferences()))
                    .collect()
            })
    }

    pub(crate) fn install_project_graphics(
        &mut self,
        views: Vec<(Panel, PlotPreferences)>,
        active: Vec<(Panel, String, DisplayKind)>,
        keep: impl Fn(Panel) -> bool,
        preserve: bool,
    ) {
        if !preserve || self.project_graphics.is_none() {
            self.project_graphics = Some(ProjectGraphics::default());
        }
        let graphics = self
            .project_graphics
            .as_mut()
            .expect("project Graphics initialized");
        graphics.update_active(active, keep);
        for (panel, preferences) in views {
            // A view that was reset or merged replaces the settings shown.
            graphics
                .instances
                .retain(|view| view.panel != panel || view.preferences() == preferences);
            if !graphics.instances.iter().any(|view| view.panel == panel) {
                graphics
                    .instances
                    .push(GraphicsInstance::new(panel, preferences));
            }
        }
        graphics.reconcile(self.library.slots(), &self.ecus, self.hub.as_ref());
    }

    pub(crate) fn update_project_graphics(
        &mut self,
        active: Vec<(Panel, String, DisplayKind)>,
        keep: impl Fn(Panel) -> bool,
    ) {
        if let Some(graphics) = &mut self.project_graphics {
            let before = graphics.instances.len();
            graphics.update_active(active, keep);
            if before != graphics.instances.len() {
                graphics.reconcile(self.library.slots(), &self.ecus, self.hub.as_ref());
            }
        }
    }

    /// Signals that open widgets without a signal list need.
    pub(crate) fn show_inputs(&mut self, mut inputs: Vec<(Panel, XcpSignalKey)>) {
        let mut seen = HashSet::new();
        // Both axes of a widget may have the same input.
        inputs.retain(|input| seen.insert(input.clone()));
        if let Some(graphics) = &mut self.project_graphics {
            if graphics.inputs != inputs {
                graphics.inputs = inputs;
                graphics.reconcile(self.library.slots(), &self.ecus, self.hub.as_ref());
            }
        }
    }

    /// Latest valid value of a signal from [`Self::show_inputs`].
    pub(crate) fn input_value(
        &self,
        key: &XcpSignalKey,
    ) -> Option<crate::project_pages::InputValue> {
        self.hub.as_ref()?.with_state(|state| {
            let mut series = state.series().iter();
            let series = series.find(|series| series.meta.key.as_xcp() == Some(key))?;
            let sample = series.latest().filter(|sample| sample.valid())?;
            let unit = state.xcp_unit(key).unwrap_or_default().to_owned();
            Some(crate::project_pages::InputValue {
                value: sample.value(),
                unit,
                current: state.freshness(series) == Freshness::Fresh,
            })
        })
    }

    pub(crate) fn leave_project_graphics(&mut self) {
        if self.project_graphics.take().is_some() {
            if let Some(hub) = &self.hub {
                hub.with_state(|state| state.clear_views());
            }
        }
    }

    pub(crate) fn has_project_graphics(&self, panel: Panel) -> bool {
        self.project_graphics
            .as_ref()
            .is_some_and(|graphics| graphics.instances.iter().any(|view| view.panel == panel))
    }

    /// Applies a configuration-only drop to the explicit destination.
    fn add_graphics_targets(
        &mut self,
        panel: Panel,
        targets: &[Target],
        generation: u64,
        revision: u64,
    ) -> Result<(), &'static str> {
        if generation != self.project_generation || revision != self.revision {
            return Err("Selection is stale; select the signals again.");
        }
        self.apply_graphics_targets(panel, targets)
    }

    /// Typed signal targets dragged from a Trace signal line (REQ-TRACE-072).
    /// They name their DBC file, message and signal, so they are validated
    /// against the current library instead of an Explorer revision; frame
    /// targets are refused and a refusal changes nothing. `frame` is the
    /// identifier of the Trace line.
    fn add_trace_signal_targets(
        &mut self,
        panel: Panel,
        frame: CanId,
        targets: &[Target],
    ) -> Result<(), &'static str> {
        let targets = trace_signal_bindings(frame, targets)?;
        self.apply_graphics_targets(panel, &targets)
    }

    /// Graphics and Numeric widgets on screen, in display order.
    pub(crate) fn measurement_widgets(&self) -> &crate::trace_signals::MeasurementWidgets {
        self.project_graphics
            .as_ref()
            .map_or(&[], |graphics| graphics.active.as_slice())
    }

    /// Adds signals chosen in a Trace menu; same checks and notice as a drop.
    pub(crate) fn add_from_trace(&mut self, panel: Panel, frame: CanId, targets: Vec<Target>) {
        let result = self.add_trace_signal_targets(panel, frame, &targets);
        self.report_drop(panel, &DragPayload::Signals { frame, targets }, result);
    }

    /// Shows the outcome of a drop or menu action in the destination widget.
    fn report_drop(
        &mut self,
        panel: Panel,
        payload: &DragPayload,
        result: Result<(), &'static str>,
    ) {
        if let Some(view) = self.project_graphics.as_mut().and_then(|graphics| {
            graphics
                .instances
                .iter_mut()
                .find(|view| view.panel == panel)
        }) {
            view.drop_notice = Some(match result {
                Ok(()) => (StatusKind::Success, Self::drop_success(payload).to_owned()),
                Err(error) => (StatusKind::Error, error.to_owned()),
            });
        }
    }

    fn apply_graphics_targets(
        &mut self,
        panel: Panel,
        targets: &[Target],
    ) -> Result<(), &'static str> {
        let bindings = self
            .project_graphics
            .as_ref()
            .ok_or("Project measurement widgets are unavailable.")?
            .drop_bindings(panel, targets, self.library.slots(), &self.ecus)?;
        self.install_graphics_bindings(panel, bindings)
    }

    fn measurement_drop_bindings(
        &self,
        panel: Panel,
        binding: &SignalBinding,
        generation: u64,
        revision: u64,
        data_generation: u64,
    ) -> Result<Vec<SignalBinding>, &'static str> {
        if generation != self.project_generation || revision != self.revision {
            return Err("Selection is stale; select the signals again.");
        }
        let hub = self.hub.as_ref().ok_or("Signal decoder unavailable.")?;
        let catalog = hub.with_state(|state| {
            (state.data_generation() == data_generation).then(|| match binding {
                SignalBinding::Uds(_) => Vec::new(), // UDS uses portable Bindings, never a streaming catalog.
                SignalBinding::Canopen(_) => state.frame_catalog(),
                SignalBinding::Computed(_) => {
                    let entries = self.computed.entries().iter();
                    entries.map(computed_signals::Entry::meta).collect()
                }
                SignalBinding::Dbc(_) | SignalBinding::Xcp(_) => state.xcp_catalog(),
            })
        });
        let catalog = catalog.ok_or("Measurement session changed; select the signals again.")?;
        self.project_graphics
            .as_ref()
            .ok_or("Project measurement widgets are unavailable.")?
            .drop_catalog_binding(panel, binding, self.library.slots(), &self.ecus, &catalog)
    }

    /// The bindings of `panel` with `new` appended (duplicates skipped).
    fn appended_bindings(
        &self,
        panel: Panel,
        new: &[SignalBinding],
    ) -> Result<Vec<SignalBinding>, &'static str> {
        let graphics = self
            .project_graphics
            .as_ref()
            .ok_or("Project measurement widgets are unavailable.")?;
        let view = graphics
            .instances
            .iter()
            .find(|view| view.panel == panel)
            .ok_or("Destination widget is no longer available.")?;
        let mut bindings = view.bindings.clone();
        for binding in new {
            if matches!(binding, SignalBinding::Uds(_)) {
                let (_, _, kind) = graphics
                    .active
                    .iter()
                    .find(|(id, ..)| *id == panel)
                    .ok_or("Destination widget is no longer active.")?;
                if *kind == DisplayKind::Calibration {
                    return Err("UDS readings cannot be used for calibration.");
                }
            }
            if !binding.valid() {
                return Err("Invalid signal binding.");
            }
            if !bindings.contains(binding) {
                bindings.push(binding.clone());
            }
        }
        if bindings.len() > MAX_SELECTED {
            return Err("A plot or value display holds at most 256 signals.");
        }
        Ok(bindings)
    }

    /// Adds measurement bindings to a project plot or value display, for
    /// example ELF variables chosen in the Symbol Explorer.
    /// The plot or value display whose "+ Signal" button was pressed.
    pub(crate) fn take_picker_request(&mut self) -> Option<PickerTarget> {
        self.picker_request.take()
    }

    /// Title and current bindings of a project plot or value display.
    pub(crate) fn graphics_bindings(&self, panel: Panel) -> Option<(String, Vec<SignalBinding>)> {
        let graphics = self.project_graphics.as_ref()?;
        let view = graphics.instances.iter().find(|view| view.panel == panel)?;
        let title = graphics
            .active
            .iter()
            .find(|(id, ..)| *id == panel)
            .map(|(_, title, _)| title.clone())?;
        Some((title, view.bindings.clone()))
    }

    /// Whether `panel` changes ECU parameters, so DBC signals are of no use.
    pub(crate) fn is_calibration(&self, panel: Panel) -> bool {
        self.project_graphics.as_ref().is_some_and(|graphics| {
            graphics
                .active
                .iter()
                .any(|(id, _, kind)| *id == panel && *kind == DisplayKind::Calibration)
        })
    }

    pub(crate) fn add_project_bindings(
        &mut self,
        panel: Panel,
        new: &[SignalBinding],
    ) -> Result<(), &'static str> {
        let bindings = self.appended_bindings(panel, new)?;
        self.install_graphics_bindings(panel, bindings)
    }

    /// Takes an ECU signal out of a project plot or value display.
    pub(crate) fn remove_project_signal(
        &mut self,
        panel: Panel,
        key: &canexus_core::measurement::xcp::XcpSignalKey,
    ) -> Result<(), &'static str> {
        let removed = key.reference();
        let bindings = self
            .appended_bindings(panel, &[])?
            .into_iter()
            .filter(|binding| !matches!(binding, SignalBinding::Xcp(xcp) if Some(xcp) == removed.as_ref()))
            .collect();
        self.install_graphics_bindings(panel, bindings)
    }

    /// Takes over the firmware and route of the ECUs. Shown signals keep
    /// their saved name, order, visibility and scale.
    pub(crate) fn follow_routes(&mut self, ecus: &EcuRoutes) {
        if self.ecus == *ecus {
            return;
        }
        self.ecus = ecus.clone();
        self.check_computed();
        if let Some((graphics, hub)) = self.project_graphics.as_mut().zip(self.hub.as_ref()) {
            graphics.reconcile(self.library.slots(), &self.ecus, Some(hub));
        }
    }

    /// Moves (or copies) a shown signal to another plot or value display,
    /// with its visibility and Y scale. Nothing changes on an error.
    fn transfer_binding(
        &mut self,
        from: Panel,
        to: Panel,
        binding: &SignalBinding,
        copy: bool,
    ) -> Result<(), &'static str> {
        if from == to {
            return Ok(());
        }
        let bindings = self.appended_bindings(to, std::slice::from_ref(binding))?;
        let hub = self.hub.as_ref().ok_or("Signal decoder unavailable.")?;
        let graphics = self
            .project_graphics
            .as_mut()
            .ok_or("Project measurement widgets are unavailable.")?;
        let source = graphics
            .instances
            .iter_mut()
            .find(|view| view.panel == from)
            .filter(|view| view.bindings.contains(binding))
            .ok_or("The signal is no longer in the display it was dragged from.")?;
        let settings = source.display.get(binding).copied();
        if !copy {
            source.bindings.retain(|other| other != binding);
        }
        // Checked by `appended_bindings` above.
        if let Some(target) = graphics.instances.iter_mut().find(|view| view.panel == to) {
            if !target.bindings.contains(binding) {
                if let Some(settings) = settings {
                    target.display.insert(binding.clone(), settings);
                }
            }
            target.bindings = bindings;
        }
        // One pass over both displays keeps the samples of the moved signal.
        graphics.reconcile(self.library.slots(), &self.ecus, Some(hub));
        Ok(())
    }

    fn install_graphics_bindings(
        &mut self,
        panel: Panel,
        bindings: Vec<SignalBinding>,
    ) -> Result<(), &'static str> {
        let hub = self.hub.as_ref().ok_or("Signal decoder unavailable.")?;
        let graphics = self
            .project_graphics
            .as_mut()
            .ok_or("Project measurement widgets are unavailable.")?;
        let index = graphics
            .instances
            .iter()
            .position(|view| view.panel == panel)
            .ok_or("Destination widget is no longer available.")?;
        let view = &mut graphics.instances[index];
        if view.bindings != bindings {
            let new = bindings
                .iter()
                .filter(|one| !view.bindings.contains(one))
                .cloned()
                .collect::<Vec<_>>();
            let previous = std::mem::replace(&mut view.bindings, bindings);
            graphics.reconcile(self.library.slots(), &self.ecus, Some(hub));
            let mut first_read = None;
            for binding in &new {
                let SignalBinding::Uds(key) = binding else {
                    continue;
                };
                if !graphics.instances[index]
                    .resolved
                    .contains(&SignalKey::Uds(key.clone()))
                {
                    graphics.instances[index].bindings = previous;
                    graphics.reconcile(self.library.slots(), &self.ecus, Some(hub));
                    return Err("UDS subscription rejected by the shared decoder.");
                }
                first_read.get_or_insert(key);
            }
            self.favorites.used(&new);
            if let Some(key) = first_read {
                graphics.uds_drop = Some(key.clone());
            }
        }
        Ok(())
    }

    /// A signal dragged over the display it came from: nothing to do.
    fn from_here(payload: &DragPayload, panel: Panel) -> bool {
        matches!(payload, DragPayload::Shown { from, .. } if *from == panel)
    }

    /// Notice after a successful drop of `payload`.
    fn drop_success(payload: &DragPayload) -> &'static str {
        match payload {
            DragPayload::Signals { targets, .. }
                if targets
                    .iter()
                    .any(|target| target.dbc.as_ref().is_some_and(|dbc| dbc.scope.is_none())) =>
            {
                "Signal bindings updated (DBC signals of all channels, as in the Signal Explorer)."
            }
            _ => "Signal bindings updated.",
        }
    }

    pub(crate) fn show_project_graphics(
        &mut self,
        ui: &mut egui::Ui,
        panel: Panel,
    ) -> Option<(u64, RawEventId)> {
        let (request, payload) = design_system::native_scope(ui, |ui| {
            let (zone, payload) = ds::drop_area::<DragPayload, _>(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.show_graphics_body(ui, panel)
            });
            let request = zone.inner;
            let copy = ui.input(|input| input.modifiers.command);
            let hovered = zone
                .response
                .dnd_hover_payload::<DragPayload>()
                .filter(|payload| !Self::from_here(payload, panel));
            if let Some(hovered) = hovered {
                let many;
                let mut ready = "Release to add signal bindings";
                let result = match hovered.as_ref() {
                    DragPayload::Explorer {
                        targets,
                        generation,
                        revision,
                    } if *generation == self.project_generation && *revision == self.revision => {
                        self.project_graphics
                            .as_ref()
                            .ok_or("Project measurement widgets are unavailable.")
                            .and_then(|graphics| {
                                graphics
                                    .drop_bindings(panel, targets, self.library.slots(), &self.ecus)
                                    .map(|_| ())
                            })
                    }
                    DragPayload::Add(_) => Err(FRAMES_REFUSED),
                    DragPayload::Signals { frame, targets } => {
                        trace_signal_bindings(*frame, targets).and_then(|targets| {
                            self.project_graphics
                                .as_ref()
                                .ok_or("Project measurement widgets are unavailable.")
                                .and_then(|graphics| {
                                    graphics
                                        .drop_bindings(
                                            panel,
                                            &targets,
                                            self.library.slots(),
                                            &self.ecus,
                                        )
                                        .map(|_| ())
                                })
                        })
                    }
                    DragPayload::Measurement {
                        binding,
                        generation,
                        revision,
                        data_generation,
                    } => self
                        .measurement_drop_bindings(
                            panel,
                            binding,
                            *generation,
                            *revision,
                            *data_generation,
                        )
                        .map(|_| ()),
                    DragPayload::Bindings(bindings) => {
                        if matches!(bindings.as_slice(), [SignalBinding::Uds(_)]) {
                            ready =
                                "Release to add this UDS field. Polling needs explicit approval.";
                        } else if bindings.len() > 1 {
                            many = format!("Release to add {} signals", bindings.len());
                            ready = &many;
                        }
                        self.appended_bindings(panel, bindings).map(|_| ())
                    }
                    DragPayload::Shown { binding, .. } => {
                        ready = if copy {
                            "Release to copy the signal here"
                        } else {
                            "Release to move the signal here (hold Ctrl to copy)"
                        };
                        self.appended_bindings(panel, std::slice::from_ref(binding))
                            .map(|_| ())
                    }
                    _ => Err("Incompatible or stale selection"),
                };
                // At the pointer: the display fills the panel, so a line below
                // it would be cut off.
                if let Some(pointer) = ui.input(|input| input.pointer.hover_pos()) {
                    egui::Area::new(ui.scope_id().with("drop-hint"))
                        .order(egui::Order::Tooltip)
                        .interactable(false)
                        .fixed_pos(pointer + egui::vec2(16.0, 16.0))
                        .show(ui.ctx(), |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| match result {
                                Ok(()) => ds::status(ui, StatusKind::Success, ready),
                                Err(error) => ds::status(ui, StatusKind::Error, error),
                            });
                        });
                }
            }
            (request, payload)
        })
        .inner;
        if let Some(payload) = payload.filter(|payload| !Self::from_here(payload, panel)) {
            let copy = ui.input(|input| input.modifiers.command);
            let result = match payload.as_ref() {
                DragPayload::Explorer {
                    targets,
                    generation,
                    revision,
                } => self.add_graphics_targets(panel, targets, *generation, *revision),
                DragPayload::Add(_) => Err(FRAMES_REFUSED),
                DragPayload::Signals { frame, targets } => {
                    self.add_trace_signal_targets(panel, *frame, targets)
                }
                DragPayload::Measurement {
                    binding,
                    generation,
                    revision,
                    data_generation,
                } => self
                    .measurement_drop_bindings(
                        panel,
                        binding,
                        *generation,
                        *revision,
                        *data_generation,
                    )
                    .and_then(|bindings| self.install_graphics_bindings(panel, bindings)),
                DragPayload::Bindings(bindings) => self
                    .appended_bindings(panel, bindings)
                    .and_then(|bindings| self.install_graphics_bindings(panel, bindings)),
                DragPayload::Shown { from, binding } => {
                    self.transfer_binding(*from, panel, binding, copy)
                }
                DragPayload::Move { .. } => {
                    Err("Drop measurement signals from the Signal Explorer or a Trace signal line.")
                }
            };
            self.report_drop(panel, &payload, result);
        }
        request
    }

    /// Draws notices, unresolved bindings and the plot or numeric view.
    fn show_graphics_body(&mut self, ui: &mut egui::Ui, panel: Panel) -> Option<(u64, RawEventId)> {
        let graphics = self.project_graphics.as_mut()?;
        let kind = graphics
            .active
            .iter()
            .find(|(id, ..)| *id == panel)
            .map_or(DisplayKind::Graphics, |(_, _, kind)| *kind);
        let view = graphics
            .instances
            .iter_mut()
            .find(|view| view.panel == panel)?;
        if let Some((kind, notice)) = &view.drop_notice {
            design_system::native_scope(ui, |ui| ds::status(ui, *kind, notice));
        }
        if !view.unresolved.is_empty() {
            egui::CollapsingHeader::new("Unresolved signal bindings").default_open(true).show(ui, |ui| {
                ui.label("Resource missing or ambiguous, or the shared decoder budget is exhausted. Bindings are retained until explicitly removed.");
                for binding in &view.unresolved {
                    ui.label(binding.label());
                }
                if ui.add(icon_button(ToolbarIcon::Delete, "Forget unresolved bindings")).clicked() {
                    view.bindings.retain(|binding| !view.unresolved.contains(binding));
                }
            });
        }
        let Some(hub) = &self.hub else {
            ui.label("Signal decoder unavailable.");
            return None;
        };
        let mut add = false;
        let mut dragged = None;
        let mut reordered = false;
        let mut pointer = None;
        let shared = graphics
            .pointer
            .and_then(|(from, time)| (from != panel).then_some(time));
        let (removed, request) = if kind == DisplayKind::Xy {
            let keys = view.shown();
            let actions = xy_plot::show(ui, hub, &keys, &mut view.xy, &mut view.plot, shared);
            add = actions.add;
            pointer = actions.pointer;
            dragged = actions.dragged;
            let first = actions.x.and_then(|key| view.resolved_bindings.get(&key));
            if let Some(at) =
                first.and_then(|first| view.bindings.iter().position(|one| one == first))
            {
                view.bindings[..=at].rotate_right(1);
                reordered = true;
            }
            (actions.removed, actions.inspect)
        } else if !kind.is_plot() {
            let keys = view.shown();
            let mut look = crate::value_table::Look {
                precision: view.numeric_precision,
                bars: view.bars,
                scales: view.scales(),
                changed: None,
            };
            let shown = crate::value_table::show(
                ui,
                kind,
                hub,
                &keys,
                self.library.slots(),
                self.measuring,
                &mut look,
                &mut add,
                &mut dragged,
            );
            view.numeric_precision = look.precision;
            view.bars = look.bars;
            if let Some((key, scale)) = look.changed {
                view.set_scale(&key, scale);
            }
            shown
        } else {
            view.plot.offers_add = true;
            view.plot.measuring = self.measuring;
            view.plot.shared_t = shared;
            let removed = view.plot.show(ui, hub);
            pointer = view.plot.pointer_time();
            add = view.plot.take_add_request();
            dragged = view.plot.take_dragged();
            view.update_display();
            (removed, view.plot.take_inspection(hub))
        };
        let before = graphics.pointer;
        if let Some(time) = pointer {
            graphics.pointer = Some((panel, time));
        } else if before.is_some_and(|(from, _)| from == panel) {
            graphics.pointer = None;
        }
        if graphics.pointer != before {
            // Plots drawn before this one, also in other windows.
            ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
        }
        if let Some(binding) = dragged.and_then(|key| view.resolved_bindings.get(&key)) {
            egui::DragAndDrop::set_payload(
                ui.ctx(),
                DragPayload::Shown {
                    from: panel,
                    binding: binding.clone(),
                },
            );
        }
        let mut changed = reordered
            | view
                .unresolved
                .iter()
                .any(|binding| !view.bindings.contains(binding));
        for key in removed {
            if let Some(binding) = binding_for_key(self.library.slots(), &key) {
                view.bindings.retain(|candidate| candidate != &binding);
                changed = true;
            }
        }
        if add {
            self.picker_request = Some(PickerTarget::Panel(panel));
        }
        if request.is_some() {
            graphics.navigation_target = Some(panel);
        }
        if changed {
            graphics.reconcile(self.library.slots(), &self.ecus, Some(hub));
        }
        request
    }

    /// Returns machine-local preferences including unresolved bindings.
    pub(crate) fn plot_preferences(&self) -> PlotPreferences {
        let mut preferences = self.plot.preferences();
        let mut seen = HashSet::new();
        // Keep display settings indexed against the deduplicated portable list.
        let mut push = |binding: SignalBinding, settings: SignalDisplay| {
            if seen.insert(binding.clone()) {
                let binding_index = preferences.bindings.len();
                preferences.bindings.push(binding);
                if settings != SignalDisplay::default() {
                    preferences.binding_display.push(BindingDisplay {
                        binding_index,
                        settings,
                    });
                }
            }
        };
        if let Some(hub) = self
            .hub
            .as_ref()
            .filter(|_| self.project_graphics.is_none())
        {
            hub.with_state(|state| {
                for meta in state.selection() {
                    if let Some(binding) = binding_for_key(self.library.slots(), &meta.key) {
                        push(binding, self.plot.display_settings(&meta.key));
                    }
                }
            });
        }
        // Duplicate imports may share an identity. Persist it once; restoration
        // refuses an ambiguous match rather than choosing an arbitrary slot.
        for binding in &self.pending_bindings {
            push(
                binding.clone(),
                self.pending_display
                    .get(binding)
                    .copied()
                    .unwrap_or_default(),
            );
        }
        preferences
    }

    pub(crate) fn restore_plot_preferences(&mut self, preferences: PlotPreferences) {
        self.plot.restore_preferences(&preferences);
        if let Some(hub) = &self.hub {
            hub.with_state(|state| {
                let keys: Vec<_> = state
                    .selection()
                    .iter()
                    .map(|meta| meta.key.clone())
                    .collect();
                for key in keys {
                    state.deselect(&key);
                }
            });
        }
        self.pending_display = preferences
            .binding_display
            .iter()
            .filter_map(|entry| {
                let binding = preferences.bindings.get(entry.binding_index)?;
                Some((binding.clone(), entry.settings))
            })
            .collect();
        self.pending_bindings = preferences.bindings;
        self.resolve_pending_bindings();
    }

    /// Current project and catalog fence for receivers of Explorer selections.
    pub(crate) fn selection_scope(&self) -> (u64, u64) {
        (self.project_generation, self.revision)
    }

    /// Draws the Plot panel.
    pub fn show_plot(&mut self, ui: &mut egui::Ui) {
        self.show_pending_bindings(ui);
        let Some(hub) = &self.hub else {
            ui.label("Signal decoder unavailable.");
            return;
        };
        self.plot.measuring = self.measuring;
        let removed = self.plot.show(ui, hub);
        if !removed.is_empty() {
            hub.with_state(|state| {
                for key in &removed {
                    state.deselect(key);
                }
            });
        }
    }
}

/// One selectable provider signal with its latest values. Returns the new
/// selection when the user changed it.
fn catalog_row(
    ui: &mut egui::Ui,
    (name, detail, hint): (&str, &str, &str),
    meta: &SeriesMeta,
    latest: &Live,
    drag: Option<DragPayload>,
    favorite: Option<bool>,
) -> Option<RowAction> {
    let selected = latest.selected.contains(&meta.key);
    let mut change = None;
    ui.horizontal_wrapped(|ui| {
        let mut checked = selected;
        let checkbox = ds::checkbox(ui, &mut checked, "").on_hover_text(hint);
        checkbox
            .widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, checked, name));
        if checkbox.changed() {
            change = Some(RowAction::Select(checked));
        }
        if favorite.is_some_and(|on| star(ui, name, on)) {
            change = Some(RowAction::Star);
        }
        let response =
            ui.add(egui::Button::selectable(selected, name).sense(egui::Sense::click_and_drag()));
        if response.clicked() {
            change = Some(RowAction::Select(!selected));
        }
        if let Some(drag) = drag {
            response.dnd_set_drag_payload(drag);
        }
        ui.weak(detail);
        if !meta.unit.is_empty() {
            ui.weak(format!("[{}]", meta.unit));
        }
        let views = latest.views.get(&meta.key).map_or(&[][..], |views| views);
        for (bus, view) in views {
            if views.len() == 1 {
                // The detail names the channel already.
                ui.monospace(&view.text).on_hover_text(bus.to_string());
            } else {
                ui.monospace(format!("{bus} · {}", view.text));
            }
            match view.freshness {
                Freshness::Stale => {
                    ds::status(ui, StatusKind::Warning, "Stale");
                }
                Freshness::Unavailable if latest.measuring => {
                    ds::status(ui, StatusKind::Warning, "Unavailable");
                }
                // The section says that nothing is measured now.
                Freshness::Unavailable | Freshness::Fresh | Freshness::NoData => {}
            }
        }
    });
    change
}

fn object_address(key: &CanopenSignalKey) -> String {
    format!("{:04X}:{:02X}", key.signal().index, key.signal().subindex)
}

/// Matches a PDO signal by name, address, node, PDO, COB-ID or description.
fn canopen_matches(meta: &SeriesMeta, can_id: &str, query: &[String]) -> bool {
    let Some(key) = meta.key.as_canopen() else {
        return false;
    };
    let address = object_address(key);
    let source = key.source_label();
    token_mask(
        query,
        [
            meta.key.name(),
            source.as_str(),
            address.as_str(),
            can_id,
            key.signal().resource.as_str(),
        ],
    ) == full_mask(query.len())
}

/// Match the same bounded token semantics as the DBC Explorer against
/// verified XCP catalog metadata, not against an alternate symbol index.
fn xcp_catalog_matches(meta: &SeriesMeta, query: &[String]) -> bool {
    let Some(key) = meta.key.as_xcp() else {
        return false;
    };
    let source = key.source_label();
    let channel = channel_label(key.channel());
    let route = format!(
        "0x{:X} 0x{:X}",
        key.request_id().raw(),
        key.response_id().raw()
    );
    token_mask(
        query,
        [
            meta.key.name(),
            source.as_str(),
            channel.as_str(),
            route.as_str(),
            key.artifact(),
            meta.unit.as_str(),
        ],
    ) == full_mask(query.len())
}

/// The "+ Signal" button of a plot or value display toolbar.
pub(crate) fn add_signal_button(ui: &mut egui::Ui) -> bool {
    ds::button(ui, ButtonKind::Primary, "+ Signal", true)
        .on_hover_text("Add a DBC signal or an ECU variable to this display")
        .clicked()
}

/// Offers `.dbc` files only.
pub(crate) const DBC_FILTER: FileFilter = FileFilter {
    extensions: &["dbc"],
};

/// Channel name as in the Trace, `CAN 1` for channel 0.
fn channel_label(channel: canexus_core::event::ChannelId) -> String {
    ChannelScope::Channel(channel.get()).label()
}

/// Measurement widget that the signal checkboxes edit.
fn target_combo(ui: &mut egui::Ui, graphics: &mut ProjectGraphics) {
    let title = graphics
        .active
        .iter()
        .find(|(panel, _, _)| Some(*panel) == graphics.target)
        .map_or("No measurement widget on this page", |(_, title, _)| {
            title.as_str()
        });
    ds::combo(ui, "graphics-target", "Plot in", title, |ui| {
        for (panel, title, _) in &graphics.active {
            ui.selectable_value(&mut graphics.target, Some(*panel), title);
        }
    })
    .response
    .on_hover_text(format!(
        "Signal checkboxes edit the selected measurement widget. \
         Shared decoder budget: {MAX_OBJECTS} distinct signals."
    ));
}

/// Least width of the CAN ID column. Extended IDs are wider and line up with
/// each other.
const MESSAGE_ID_WIDTH: f32 = 56.0;

/// Chevron that expands or collapses the row it leads.
fn row_toggle(ui: &mut egui::Ui, expanded: bool, name: &str) -> bool {
    let side = ui.spacing().interact_size.y;
    let (_, response) = ui.allocate_exact_size(egui::Vec2::splat(side), egui::Sense::click());
    crate::trace_signals::paint_disclosure(ui, &response, expanded);
    let action = if expanded { "Collapse" } else { "Expand" };
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{action} {name}"))
    });
    response.on_hover_text("Expand or collapse").clicked()
}

fn scope_combo(
    ui: &mut egui::Ui,
    salt: impl std::hash::Hash + std::fmt::Debug,
    scope: &mut ChannelScope,
) -> bool {
    let before = *scope;
    egui::ComboBox::from_id_salt(salt)
        .selected_text(scope.label())
        .show_ui(ui, |ui| {
            ui.selectable_value(scope, ChannelScope::All, "all channels");
            for channel in 0..SCOPE_CHANNELS {
                ui.selectable_value(
                    scope,
                    ChannelScope::Channel(channel),
                    ChannelScope::Channel(channel).label(),
                );
            }
        })
        .response
        .on_hover_text("Channels this DBC interprets");
    *scope != before
}

fn filter_target(
    rows: &[Row],
    index: usize,
    slots: &[DbcSlot],
) -> Option<crate::trace_filter_groups::Target> {
    let (slot, message, signal) = match *rows.get(index)? {
        Row::Message(slot, message) => (slot, message, None),
        Row::Signal(slot, message, signal) => (slot, message, Some(signal)),
        _ => return None,
    };
    let slot = slots.get(slot)?;
    let message = slot.entry.messages.get(message)?;
    let signal = match signal {
        Some(index) => Some(message.message.signals.get(index)?.name.as_str()),
        None => None,
    };
    crate::trace_filter_groups::Target::from_dbc(slot, message.can_id, signal, None).ok()
}

#[allow(clippy::too_many_arguments)]
fn row_ui(
    ui: &mut egui::Ui,
    row: Row,
    slots: &[DbcSlot],
    latest: &Live,
    actions: &mut Vec<Action>,
    selection: &mut crate::trace_filter_ui::SourceSelection,
    index: usize,
    rows: &[Row],
    project_ids: &HashSet<u64>,
    favorites: &Favorites,
) {
    match row {
        Row::Dbc(slot_index) => {
            let Some(slot) = slots.get(slot_index) else {
                return;
            };
            let expanded = matches!(
                rows.get(index + 1),
                Some(Row::Message(s, _) | Row::Diagnostic(s, _)) if *s == slot_index
            );
            dbc_header(
                ui,
                expanded,
                slot_index,
                slot,
                slots.len(),
                actions,
                project_ids.contains(&slot.entry.id.get()),
            );
        }
        Row::Diagnostic(slot_index, index) => {
            let Some(diagnostic) = slots
                .get(slot_index)
                .and_then(|slot| slot.entry.diagnostics.get(index))
            else {
                return;
            };
            ui.add_space(24.0);
            let color = match diagnostic.severity {
                DbcSeverity::Error => ui.visuals().error_fg_color,
                _ => ui.visuals().warn_fg_color,
            };
            ui.colored_label(color, describe_diagnostic(diagnostic));
        }
        Row::Message(slot_index, message_index) => {
            let Some(slot) = slots.get(slot_index) else {
                return;
            };
            let Some(message_ref) = slot.entry.messages.get(message_index) else {
                return;
            };
            let id = slot.entry.id.get();
            ui.add_space(Spacing::GutterLg.points());
            let expanded = matches!(
                rows.get(index + 1),
                Some(Row::Signal(s, m, _)) if *s == slot_index && *m == message_index
            );
            if row_toggle(ui, expanded, &message_ref.message.name) {
                actions.push(Action::ToggleMessage(id, message_ref.can_id));
            }
            let ext = if message_ref.can_id.is_extended() {
                " ext"
            } else {
                ""
            };
            // A fixed ID column, so the names line up.
            let id_text = format!("0x{:X}{ext}", message_ref.can_id.raw());
            let left = ui.cursor().left();
            ui.monospace(id_text);
            ui.add_space((left + MESSAGE_ID_WIDTH - ui.cursor().left()).max(0.0));
            let response = ui
                .add(
                    egui::Button::selectable(selection.contains(index), &message_ref.message.name)
                        .sense(egui::Sense::click_and_drag()),
                )
                .on_hover_text(message_tooltip(&dbc_source(slot), message_ref));
            selection.respond(ui, &response, index, |index| {
                filter_target(rows, index, slots)
            });
            ui.weak(message_summary(message_ref));
            if let Some(description) = &message_ref.description {
                ui.add_space(Spacing::GutterMd.points());
                ui.weak(first_line(description))
                    .on_hover_text(&**description);
            }
            if let Some(winner) = shadowed_by(slots, slot_index, message_ref.can_id) {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("hidden by higher-priority {}", slots[winner].entry.label),
                );
            }
        }
        Row::Signal(slot_index, message_index, signal_index) => {
            let Some(slot) = slots.get(slot_index) else {
                return;
            };
            let Some(message_ref) = slot.entry.messages.get(message_index) else {
                return;
            };
            let Some(signal) = message_ref.message.signals.get(signal_index) else {
                return;
            };
            let key = SignalKey::dbc(slot.entry.id, message_ref.can_id, signal.name.clone());
            let live = latest.views.get(&key);
            ui.add_space(Spacing::GutterLg.points() * 3.0);
            let mut checked = latest.selected.contains(&key);
            if ds::checkbox(ui, &mut checked, "")
                .on_hover_text("Decode and plot this signal")
                .changed()
            {
                actions.push(if checked {
                    Action::Select(slot_index, message_index, signal_index)
                } else {
                    Action::Deselect(key.clone())
                });
            }
            if let Some(binding) = binding_for(slot, &key).filter(|_| favorites.ready()) {
                if star(ui, &signal.name, favorites.contains(&binding)) {
                    actions.push(Action::Favorite(binding));
                }
            }
            let doc = message_ref.signal_doc(signal_index);
            let response = ui
                .add(
                    egui::Button::selectable(selection.contains(index), &signal.name)
                        .sense(egui::Sense::click_and_drag()),
                )
                .on_hover_text(signal_tooltip(&dbc_source(slot), doc));
            selection.respond(ui, &response, index, |index| {
                filter_target(rows, index, slots)
            });
            ds::context_menu(&response, |ui| {
                if ds::button(ui, ButtonKind::Secondary, "Add to target", !checked).clicked() {
                    actions.push(Action::Select(slot_index, message_index, signal_index));
                    ui.close();
                }
                if ds::button(ui, ButtonKind::Quiet, "Remove from target", checked).clicked() {
                    actions.push(Action::Deselect(key.clone()));
                    ui.close();
                }
            });
            ui.weak(type_label(signal));
            if !signal.unit.is_empty() {
                ui.weak(format!("[{}]", signal.unit));
            }
            if let Some(mux) = mux_info(&message_ref.message, signal) {
                ui.weak(mux);
            }
            if let Some(description) = doc.and_then(|doc| doc.description.as_deref()) {
                ui.weak(first_line(description)).on_hover_text(description);
            }
            if !signal.value_table.is_empty() {
                let table = signal
                    .value_table
                    .iter()
                    .take(32)
                    .map(|entry| format!("{} = {}", entry.raw, entry.label))
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.weak(format!("{} labels", signal.value_table.len()))
                    .on_hover_text(table);
            }
            for (bus, live) in live.into_iter().flatten() {
                ui.weak(format!("@{bus}"));
                ui.monospace(&live.text)
                    .on_hover_text(format!("raw: {}", live.raw));
                let (text, color) = match live.freshness {
                    Freshness::Fresh if live.valid => ("fresh", ui.visuals().text_color()),
                    Freshness::Fresh => ("", ui.visuals().text_color()),
                    Freshness::Stale => ("stale", ui.visuals().warn_fg_color),
                    Freshness::NoData => ("no data", ui.visuals().weak_text_color()),
                    Freshness::Unavailable => ("unavailable", ui.visuals().warn_fg_color),
                };
                let age = live
                    .age_s
                    .map_or(String::new(), |age| format!(" {age:.2} s"));
                if !text.is_empty() || !age.is_empty() {
                    ui.colored_label(color, format!("{text}{age}"));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dbc_header(
    ui: &mut egui::Ui,
    expanded: bool,
    index: usize,
    slot: &DbcSlot,
    count: usize,
    actions: &mut Vec<Action>,
    project_owned: bool,
) {
    let id = slot.entry.id;
    if row_toggle(ui, expanded, &slot.entry.label) {
        actions.push(Action::ToggleDbc(id.get()));
    }
    let mut enabled = slot.enabled;
    if ui
        .add_enabled(!project_owned, egui::Checkbox::new(&mut enabled, ""))
        .on_hover_text(if project_owned {
            "Change activation in the Database widget"
        } else {
            "Enabled; disabled DBCs keep their priority"
        })
        .changed()
    {
        actions.push(Action::SetEnabled(id, enabled));
    }
    ui.strong(format!("#{} {}", index + 1, slot.entry.label));
    let source = slot.entry.path.as_ref().map_or_else(
        || "built-in demo".to_owned(),
        |path| path.display().to_string(),
    );
    ui.weak(format!(
        "{} messages · {} signals",
        slot.entry.messages.len(),
        slot.entry.signal_count()
    ))
    .on_hover_text(format!("Source file: {source}"));
    ui.add_space(Spacing::GutterMd.points());
    let mut scope = slot.scope;
    if project_owned {
        ui.weak(slot.scope.label())
            .on_hover_text("Manage assignments in Database");
    } else {
        if scope_combo(ui, ("scope", id.get()), &mut scope) {
            actions.push(Action::SetScope(id, scope));
        }
        // Project DBCs are ordered and removed in the Database widget.
        dbc_order_controls(ui, index, id, count, actions);
    }
    let diagnostics = slot.entry.diagnostics.len();
    if diagnostics > 0 || slot.entry.lossy_text {
        let more = if slot.entry.diagnostics_truncated {
            "+"
        } else {
            ""
        };
        if ui
            .small_button(format!("{diagnostics}{more} diagnostics"))
            .on_hover_text("Show or hide import diagnostics")
            .clicked()
        {
            actions.push(Action::ToggleDiagnostics(id.get()));
        }
        if slot.entry.lossy_text {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "unknown text encoding: some characters replaced",
            );
        }
    }
}

/// Priority and removal of a manually loaded DBC.
fn dbc_order_controls(
    ui: &mut egui::Ui,
    index: usize,
    id: DbcSourceId,
    count: usize,
    actions: &mut Vec<Action>,
) {
    if ui
        .add_enabled(index > 0, small_icon_button(ToolbarIcon::ArrowUp, "Up"))
        .on_hover_text("Higher priority wins ID collisions")
        .clicked()
    {
        actions.push(Action::MoveUp(id));
    }
    if ui
        .add_enabled(
            index + 1 < count,
            small_icon_button(ToolbarIcon::ArrowDown, "Down"),
        )
        .clicked()
    {
        actions.push(Action::MoveDown(id));
    }
    if ui
        .add(small_icon_button(ToolbarIcon::Delete, "Remove"))
        .clicked()
    {
        actions.push(Action::Remove(id));
    }
}

pub(crate) fn describe_diagnostic(diagnostic: &DbcDiagnostic) -> String {
    let message = diagnostic
        .message
        .map_or(String::new(), |id| format!(" 0x{:X}", id.raw()));
    let signal = diagnostic
        .signal
        .as_ref()
        .map_or(String::new(), |name| format!(" {name}"));
    let related = diagnostic
        .related_signal
        .as_ref()
        .map_or(String::new(), |name| format!(" / {name}"));
    format!(
        "line {}:{message}{signal}{related} {:?} ({:?})",
        diagnostic.line, diagnostic.kind, diagnostic.severity
    )
}

/// Decoder problems worth a visible cue. Ring eviction is normal retention in
/// long measurements and stays in the hover details only.
fn decoder_issue_count(counters: &crate::signal_store::Counters) -> u64 {
    counters
        .queue_dropped_frames
        .saturating_add(counters.provider_dropped_samples)
        .saturating_add(counters.queue_dropped_samples)
        .saturating_add(counters.foreign_samples)
        .saturating_add(counters.decode_errors)
        .saturating_add(counters.out_of_order)
        .saturating_add(counters.clock_mismatch)
        .saturating_add(counters.discontinuities)
}

const FRAMES_REFUSED: &str = "Drop decoded signals, not frames.";

/// Graphics/Numeric bindings of typed signal targets dragged from Trace
/// (REQ-TRACE-072). A Trace line carries the channel the frame was observed
/// on; the binding uses the DBC channel scope, as in the Signal Explorer. The
/// identifier is that of the observed `frame`: a J1939 definition may match
/// several senders, and each one is its own series. Frames are refused.
fn trace_signal_bindings(frame: CanId, targets: &[Target]) -> Result<Vec<Target>, &'static str> {
    if targets.is_empty() || !targets.iter().all(Target::is_signal) {
        return Err(FRAMES_REFUSED);
    }
    Ok(targets
        .iter()
        .map(|target| {
            let mut target = target.clone();
            target.id = frame.raw();
            target.extended = frame.is_extended();
            if let Some(dbc) = &target.dbc {
                target.channel = dbc.scope;
            }
            target
        })
        .collect())
}

#[cfg(test)]
impl SignalWorkspace {
    /// Imports the demo DBC synchronously.
    pub(crate) fn load_demo_blocking(&mut self) {
        let id = self.library.allocate_id();
        let entry = crate::dbc_library::import_text(
            id,
            "demo".into(),
            None,
            crate::dbc_library::DEMO_DBC,
            false,
        )
        .unwrap();
        self.library.add(entry, ChannelScope::All).unwrap();
        self.publish();
    }

    /// Selects the first signal called `name` of any loaded DBC.
    pub(crate) fn select_by_name(&mut self, name: &str) {
        let found = self
            .library
            .slots()
            .iter()
            .enumerate()
            .find_map(|(s, slot)| {
                slot.entry
                    .messages
                    .iter()
                    .enumerate()
                    .find_map(|(m, message)| {
                        message
                            .message
                            .signals
                            .iter()
                            .position(|signal| signal.name == name)
                            .map(|g| (s, m, g))
                    })
            });
        let (slot, message, signal) = found.expect("signal exists");
        self.select(slot, message, signal);
    }

    /// Decodes virtual fixture rounds synchronously on the calling thread.
    pub(crate) fn inject_virtual_frames(&self, rounds: u64) {
        let frames = crate::signal_store::test_support::virtual_frames(rounds);
        let hub = self.hub.as_ref().unwrap();
        hub.with_state(|state| crate::signal_store::Decoder::default().process(state, &frames));
    }

    /// Number of plotted signals.
    pub(crate) fn selected_count(&self) -> usize {
        self.hub
            .as_ref()
            .unwrap()
            .with_state(|state| state.selection().len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value_table::numeric_rows;

    #[test]
    fn decoder_issues_exclude_normal_ring_eviction() {
        let mut counters = crate::signal_store::Counters {
            decoded_samples: 10,
            evicted_samples: 5,
            ..Default::default()
        };
        assert_eq!(decoder_issue_count(&counters), 0);
        counters.decode_errors = 2;
        counters.clock_mismatch = 1;
        counters.queue_dropped_frames = u64::MAX;
        assert_eq!(decoder_issue_count(&counters), u64::MAX);
    }
    use crate::dbc_library::{import_text, DEMO_DBC};

    fn demo_library() -> DbcLibrary {
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        let entry = import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap();
        library.add(entry, ChannelScope::All).unwrap();
        library
    }

    /// A saved ECU signal and the route of its ECU.
    fn ecu_signal() -> (SignalBinding, EcuRoutes) {
        let key: canexus_core::measurement::xcp::XcpSignalBinding =
            serde_json::from_value(serde_json::json!({
                "artifact": "firmware", "ecu": "ecu1", "channel": 1,
                "master": 1536, "slave": 1537, "extended": false,
                "root": "speed", "scope": []
            }))
            .unwrap();
        let key = key.resolve().unwrap();
        let saved = SignalBinding::Xcp(key.reference().unwrap());
        (saved, EcuRoutes::of(&key))
    }

    fn rows_for(library: &DbcLibrary, query: &str) -> Vec<Row> {
        build_rows(
            library.slots(),
            query,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
        )
        .0
    }

    fn signal_names(library: &DbcLibrary, rows: &[Row]) -> Vec<String> {
        rows.iter()
            .filter_map(|row| match *row {
                Row::Signal(s, m, g) => Some(
                    library.slots()[s].entry.messages[m].message.signals[g]
                        .name
                        .clone(),
                ),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn picker_lists_own_signal_matches_first_and_is_bounded() {
        const DBC: &str = "VERSION \"\"\n\nNS_ :\n\nBS_:\n\nBU_: ECU\n\n\
BO_ 256 SpeedFrame: 8 ECU\n \
SG_ Counter : 0|8@1+ (1,0) [0|255] \"\" Vector__XXX\n \
SG_ WheelSpeed : 8|16@1+ (0.1,0) [0|300] \"km/h\" Vector__XXX\n\n\
BO_ 512 Body: 8 ECU\n \
SG_ VehicleSpeed : 0|16@1+ (0.1,0) [0|300] \"km/h\" Vector__XXX\n \
SG_ DoorOpen : 16|1@1+ (1,0) [0|1] \"\" Vector__XXX\n";
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        let entry = import_text(id, "picker".into(), None, DBC, false).unwrap();
        library.add(entry, ChannelScope::All).unwrap();
        let slots = library.slots();
        assert!(dbc_candidates(slots, "  ", 10).0.is_empty());
        assert!(dbc_candidates(slots, "no-such-signal", 10).0.is_empty());
        let (found, total) = dbc_candidates(slots, "speed", 64);
        let names: Vec<_> = found.iter().map(|c| c.signal.as_str()).collect();
        // Own matches first (in DBC order), then those found via the message.
        assert_eq!(names, ["WheelSpeed", "VehicleSpeed", "Counter"]);
        assert_eq!(total, 3);
        assert_eq!(found[0].source, "picker");
        assert_eq!(found[0].unit, "km/h");
        assert_eq!(found[0].message, "SpeedFrame · 0x100");
        let SignalBinding::Dbc(binding) = &found[0].binding else {
            panic!("a DBC signal binds to its DBC");
        };
        assert_eq!(binding.signal, "WheelSpeed");
        assert!(resolve_binding(slots, &EcuRoutes::default(), &found[0].binding).is_some());
        // Every token must match: unit and message name together.
        let (both, _) = dbc_candidates(slots, "km/h body", 64);
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].signal, "VehicleSpeed");
        // The limit keeps the ranking and still reports all matches.
        let (bounded, all) = dbc_candidates(slots, "speed", 2);
        assert_eq!(
            bounded
                .iter()
                .map(|c| c.signal.as_str())
                .collect::<Vec<_>>(),
            ["WheelSpeed", "VehicleSpeed"]
        );
        assert_eq!(all, 3);
    }

    #[test]
    fn tree_shows_collapsed_messages_until_expanded_or_searched() {
        let library = demo_library();
        let rows = rows_for(&library, "");
        // DBC header plus three collapsed messages.
        assert_eq!(rows.len(), 4);
        assert!(matches!(rows[0], Row::Dbc(0)));

        let id = library.slots()[0].entry.id.get();
        let expanded = HashSet::from([(id, CanId::standard(0x123).unwrap())]);
        let (rows, truncated) = build_rows(
            library.slots(),
            "",
            &HashSet::new(),
            &expanded,
            &HashSet::new(),
        );
        assert!(!truncated);
        assert_eq!(signal_names(&library, &rows), ["Throttle", "DriveMode"]);

        let collapsed = HashSet::from([id]);
        let (rows, _) = build_rows(library.slots(), "", &collapsed, &expanded, &HashSet::new());
        assert_eq!(rows, vec![Row::Dbc(0)]);
    }

    #[test]
    fn dbc_descriptions_lines_and_cycle_times_reach_the_explorer() {
        let library = demo_library();
        let slot = &library.slots()[0];
        let engine = slot.entry.message(CanId::standard(0x123).unwrap()).unwrap();
        assert_eq!(
            engine.description.as_deref(),
            Some("Engine status of the demo ECU (fabricated).")
        );
        assert!(engine.line > 0);
        let tooltip = message_tooltip("demo", engine);
        assert!(tooltip.starts_with(&format!("Defined in demo, line {}", engine.line)));
        assert!(tooltip.contains("Cycle time 300 ms"));
        assert!(tooltip.contains("Engine status of the demo ECU"));
        assert_eq!(message_summary(engine), "2 signals · 2 bytes · 300 ms");
        // Signal docs follow the signal order of the message.
        let throttle = engine.signal_doc(0).unwrap();
        assert!(throttle.line > engine.line);
        let tooltip = signal_tooltip("demo", Some(throttle));
        assert!(tooltip.contains("Accelerator pedal position.\nDerived from two"));
        assert_eq!(engine.signal_doc(1).unwrap().description, None);
        assert_eq!(
            first_line(throttle.description.as_deref().unwrap()),
            "Accelerator pedal position.\u{2026}"
        );
        // Descriptions are searchable for messages and signals.
        assert_eq!(
            signal_names(&library, &rows_for(&library, "pedal")),
            ["Throttle"]
        );
        assert_eq!(
            signal_names(&library, &rows_for(&library, "demo ecu")),
            ["Throttle", "DriveMode"]
        );
        // Without metadata the tooltip still names the source.
        assert!(signal_tooltip("x.dbc", None).starts_with("Defined in x.dbc\n"));
    }

    #[test]
    fn first_line_shortens_long_descriptions_by_characters() {
        let long = "\u{e4}".repeat(70);
        let short = first_line(&long);
        assert_eq!(short.chars().count(), 61);
        assert!(short.ends_with('\u{2026}'));
        assert_eq!(first_line("  One line  "), "One line");
    }

    #[test]
    fn incremental_search_matches_name_id_unit_and_value_labels() {
        let library = demo_library();
        assert_eq!(
            signal_names(&library, &rows_for(&library, "thr")),
            ["Throttle"]
        );
        assert_eq!(
            signal_names(&library, &rows_for(&library, "THROTTLE")),
            ["Throttle"]
        );
        // Unit.
        assert_eq!(
            signal_names(&library, &rows_for(&library, "degc")),
            ["FdTemp"]
        );
        // Value-table label.
        assert_eq!(
            signal_names(&library, &rows_for(&library, "sport")),
            ["DriveMode"]
        );
        // Message ID in hex, standard and extended.
        assert_eq!(
            signal_names(&library, &rows_for(&library, "0x123")),
            ["Throttle", "DriveMode"]
        );
        assert_eq!(
            signal_names(&library, &rows_for(&library, "0x1abcde")).len(),
            7
        );
        // Tokens combine message and signal fields.
        assert_eq!(
            signal_names(&library, &rows_for(&library, "brake pressure")),
            ["BrakePressure"]
        );
        assert!(rows_for(&library, "nonexistent").is_empty());
        // Matching rows keep their DBC and message headers.
        let rows = rows_for(&library, "fdword");
        assert!(matches!(rows[0], Row::Dbc(0)));
        assert!(matches!(rows[1], Row::Message(0, _)));
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn message_only_match_lists_all_its_signals() {
        let library = demo_library();
        let names = signal_names(&library, &rows_for(&library, "enginestatus"));
        assert_eq!(names, ["Throttle", "DriveMode"]);
    }

    #[test]
    fn mux_info_describes_selector_and_dependent_signals() {
        let library = demo_library();
        let message = &library.slots()[0]
            .entry
            .message(CanId::extended(0x1abcde).unwrap())
            .unwrap()
            .message;
        let info = |name: &str| {
            let signal = message.signals.iter().find(|s| s.name == name).unwrap();
            mux_info(message, signal)
        };
        assert_eq!(info("FdMuxSel").as_deref(), Some("mux selector"));
        assert_eq!(info("FdTemp").as_deref(), Some("when FdMuxSel = 165"));
        assert_eq!(info("FdWord"), None);
    }

    #[test]
    fn row_cap_truncates_large_trees() {
        let mut text = String::new();
        for id in 1..=2000u32 {
            text.push_str(&format!("BO_ {id} M{id}: 8 X\n"));
            for signal in 0..24 {
                text.push_str(&format!(
                    " SG_ S{signal} : {}|8@1+ (1,0) [0|255] \"\" X\n",
                    signal % 8
                ));
            }
            // Duplicate bit positions only produce overlap warnings.
        }
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(
                import_text(id, "big".into(), None, &text, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let (rows, truncated) = build_rows(
            library.slots(),
            "s",
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
        );
        assert!(truncated);
        assert!(rows.len() <= MAX_ROWS);
    }

    #[test]
    fn selecting_through_the_workspace_reaches_the_store_and_is_bounded() {
        let mut workspace = SignalWorkspace::new();
        let id = workspace.library.allocate_id();
        let entry = import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap();
        workspace.library.add(entry, ChannelScope::All).unwrap();
        workspace.publish();
        workspace.select(0, 0, 0);
        let selected =
            |w: &SignalWorkspace| w.hub.as_ref().unwrap().with_state(|s| s.selection().len());
        assert_eq!(selected(&workspace), 1);
        workspace.select(0, 0, 0); // duplicate is ignored
        assert_eq!(selected(&workspace), 1);
        // Removing the DBC drops its signals from the store.
        workspace.apply(vec![Action::Remove(id)]);
        assert_eq!(selected(&workspace), 0);
        assert_eq!(tokens("  A  b "), ["a", "b"]);
    }
    #[test]
    fn numeric_precision_is_bounded_and_invalid_values_are_not_numbers() {
        use canexus_core::measurement::{MeasurementReading, MeasurementScalar};
        let numeric_value = |value, precision| {
            crate::plot::reading_text(
                MeasurementReading::Valid {
                    raw: None,
                    physical: MeasurementScalar::Float(value),
                },
                precision,
            )
        };
        assert_eq!(numeric_value(12.345, Some(2)), "12.35");
        assert_eq!(numeric_value(12.0, Some(0)), "12");
        assert_eq!(numeric_value(1.0, Some(usize::MAX)), "1.000000000");
        assert_eq!(numeric_value(f64::NAN, Some(2)), "invalid");
        assert_eq!(numeric_value(f64::INFINITY, None), "invalid");
    }

    #[test]
    fn graphics_display_settings_restore_by_binding_and_remain_instance_local() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        let saved = workspace.plot_preferences();
        let a = Panel::ProjectWidget(1);
        let b = Panel::ProjectWidget(2);
        let active = vec![
            (a, "A".into(), DisplayKind::Graphics),
            (b, "B".into(), DisplayKind::Graphics),
        ];
        workspace.install_project_graphics(
            vec![(a, saved.clone()), (b, saved)],
            active.clone(),
            |_| true,
            false,
        );
        let graphics = workspace.project_graphics.as_mut().unwrap();
        let key = graphics.instances[0]
            .resolved
            .iter()
            .next()
            .unwrap()
            .clone();
        let settings = SignalDisplay {
            hidden: true,
            y_range: Some((-5.0, 100.0)),
            scale: None,
        };
        graphics.instances[0]
            .plot
            .set_display_settings(&key, settings);
        graphics.instances[0].update_display();
        assert_eq!(
            graphics.instances[1].plot.display_settings(&key),
            SignalDisplay::default()
        );
        let preferences = workspace.project_graphics_preferences();
        assert_eq!(preferences[0].1.binding_display.len(), 1);
        assert!(preferences[0].1.valid());
        assert!(preferences[1].1.binding_display.is_empty());
        let serialized = serde_json::to_string(&preferences[0].1).unwrap();
        let restored: PlotPreferences = serde_json::from_str(&serialized).unwrap();
        let mut invalid = restored.clone();
        invalid.binding_display[0].binding_index = invalid.bindings.len();
        assert!(!invalid.valid());
        workspace.install_project_graphics(
            vec![(a, restored), (b, preferences[1].1.clone())],
            active,
            |_| true,
            false,
        );
        let graphics = workspace.project_graphics.as_ref().unwrap();
        let key = graphics.instances[0].resolved.iter().next().unwrap();
        assert_eq!(graphics.instances[0].plot.display_settings(key), settings);
        assert_eq!(
            graphics.instances[1].plot.display_settings(key),
            SignalDisplay::default()
        );
    }

    #[test]
    fn numeric_precision_round_trips_in_existing_widget_preferences() {
        let old = serde_json::json!({"lanes": "overlay", "follow": true, "follow_window": 30.0});
        let mut preferences: PlotPreferences = serde_json::from_value(old).unwrap();
        assert_eq!(preferences.numeric_precision, None);
        preferences.numeric_precision = Some(7);
        let encoded = serde_json::to_string(&preferences).unwrap();
        let decoded: PlotPreferences = serde_json::from_str(&encoded).unwrap();
        assert!(decoded.valid());
        let instance = GraphicsInstance::new(Panel::ProjectWidget(1), decoded.clone());
        assert_eq!(instance.preferences(), decoded);
        preferences.numeric_precision = Some(10);
        assert!(!preferences.valid());
    }

    fn uds_speed() -> UdsSignalKey {
        UdsSignalKey {
            ecu: "Engine".into(),
            source: "vehicle.odx-d · Base".into(),
            did: 0x1234,
            field: "Speed".into(),
            unit: "rpm".into(),
            layout: "u16-be".into(),
        }
    }

    #[test]
    fn dragging_a_numeric_field_reaches_the_graphics_drop_zone() {
        let mut workspace = SignalWorkspace::new();
        let panel = Panel::ProjectWidget(1);
        workspace.install_project_graphics(
            vec![(panel, PlotPreferences::default())],
            vec![(panel, "Graphics".into(), DisplayKind::Graphics)],
            |_| true,
            false,
        );
        let ctx = egui::Context::default();
        design_system::configure_theme(&ctx);
        let start = egui::pos2(45.0, 20.0);
        let end = egui::pos2(300.0, 300.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![],
            vec![egui::Event::PointerMoved(start)],
            vec![button(start, true)],
            vec![egui::Event::PointerMoved(end)],
            vec![],
            vec![button(end, false)],
        ] {
            let input = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 480.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let response = ui.add_sized(
                    [120.0, 40.0],
                    egui::Button::new("Speed").sense(egui::Sense::click_and_drag()),
                );
                uds_drag(&response, uds_speed());
                workspace.show_project_graphics(ui, panel);
            });
            output.textures_delta.clear();
        }
        assert_eq!(workspace.take_uds_drop(), Some(uds_speed()));
        assert_eq!(workspace.uds_keys().count(), 1);
    }

    #[test]
    fn uds_drop_shares_a_passive_subscription_and_restores_without_prompting() {
        let signal = uds_speed();
        let binding = SignalBinding::Uds(signal.clone());
        let meta = resolve_binding(&[], &EcuRoutes::default(), &binding).unwrap();
        assert_eq!(meta.unit, "rpm");
        assert_eq!(binding_for_key(&[], &meta.key).as_ref(), Some(&binding));
        let mut workspace = SignalWorkspace::new();
        let active = [
            DisplayKind::Graphics,
            DisplayKind::Numeric,
            DisplayKind::Xy,
            DisplayKind::Calibration,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| {
            (
                Panel::ProjectWidget(i as u16 + 1),
                kind.name().to_owned(),
                kind,
            )
        })
        .collect::<Vec<_>>();
        let views = active
            .iter()
            .map(|(panel, ..)| (*panel, PlotPreferences::default()))
            .collect();
        workspace.install_project_graphics(views, active.clone(), |_| true, false);
        for (panel, _, _) in &active[..3] {
            workspace
                .add_project_bindings(*panel, std::slice::from_ref(&binding))
                .unwrap();
            assert_eq!(workspace.take_uds_drop().as_ref(), Some(&signal));
            workspace
                .add_project_bindings(*panel, std::slice::from_ref(&binding))
                .unwrap();
            assert!(workspace.take_uds_drop().is_none());
        }
        assert!(workspace
            .add_project_bindings(active[3].0, std::slice::from_ref(&binding))
            .is_err());
        let mut malformed = signal.clone();
        malformed.layout.clear();
        assert!(workspace
            .add_project_bindings(active[0].0, &[SignalBinding::Uds(malformed)])
            .is_err());
        assert!(workspace.take_uds_drop().is_none());
        assert_eq!(workspace.uds_keys().count(), 3);
        assert_eq!(workspace.selected_count(), 1);
        let mut saved = workspace.project_graphics_preferences();
        let text = toml::to_string(&saved[0].1).unwrap();
        let restored: PlotPreferences = toml::from_str(&text).unwrap();
        assert!(restored.valid());
        assert_eq!(saved[0].1, restored);
        saved[0].1 = restored;
        workspace.install_project_graphics(saved, active, |_| true, false);
        assert!(workspace.take_uds_drop().is_none());
        let hub = workspace.uds_hub().unwrap();
        let reading = || {
            hub.with_state(|state| {
                numeric_rows(state, std::slice::from_ref(&meta.key), None).remove(0)
            })
        };
        assert!(!reading().valid);
        hub.submit_uds(signal, Some(3250.5));
        let row = reading();
        assert!(row.name.contains("Speed"));
        assert_eq!(row.unit, "rpm");
        assert!(row.valid && row.timestamp.is_some());
        assert_eq!(row.value, "3250.5");
        workspace.update_project_graphics(Vec::new(), |_| false);
        assert_eq!(workspace.uds_keys().count(), 0);
    }

    #[test]
    fn saved_xcp_binding_is_shared_and_unavailable_without_verified_acquisition() {
        let (binding, ecus) = ecu_signal();
        let meta = resolve_binding(&[], &ecus, &binding).unwrap();
        let mut saved = PlotPreferences::default();
        saved.bindings.push(binding);
        let encoded = serde_json::to_string(&saved).unwrap();
        assert!(!encoded.contains("generation"));
        let decoded: PlotPreferences = serde_json::from_str(&encoded).unwrap();
        assert_eq!(saved, decoded);
        let mut workspace = SignalWorkspace::new();
        workspace.follow_routes(&ecus);
        let a = Panel::ProjectWidget(1);
        let b = Panel::ProjectWidget(2);
        workspace.install_project_graphics(
            vec![(a, saved.clone()), (b, decoded)],
            vec![
                (a, "Graphics".into(), DisplayKind::Graphics),
                (b, "Numeric".into(), DisplayKind::Numeric),
            ],
            |_| true,
            false,
        );
        assert_eq!(workspace.selected_count(), 1);
        let hub = workspace.hub.as_ref().unwrap();
        hub.with_state(|state| {
            let rows = numeric_rows(state, &[meta.key], None);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].freshness, Freshness::Unavailable);
            assert_eq!(rows[0].value, "unavailable");
        });
        assert_eq!(
            workspace.project_graphics_preferences(),
            vec![(a, saved.clone()), (b, saved)]
        );
    }

    /// A paused replay delivers its samples again after a change of the page.
    #[test]
    fn a_linked_frame_stays_marked_when_its_samples_are_delivered_again() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        let saved = workspace.plot_preferences();
        let panel = Panel::ProjectWidget(1);
        workspace.install_project_graphics(
            vec![(panel, saved)],
            vec![(panel, "Graphics".into(), DisplayKind::Graphics)],
            |_| true,
            false,
        );
        let frames = crate::signal_store::test_support::virtual_frames(20);
        let ctx = egui::Context::default();
        let shown = |workspace: &SignalWorkspace| {
            let graphics = workspace.project_graphics.as_ref().unwrap();
            graphics.instances[0].plot.pinned_frame()
        };
        workspace.inject_virtual_frames(20);
        let event = *frames
            .iter()
            .find(|event| workspace.plot_for_frame(event) == Some(panel))
            .unwrap();
        workspace.focus_frame_in(Some(panel), &event, false);
        workspace.poll_frame_link(&ctx);
        assert_eq!(shown(&workspace), Some(event.id));

        workspace.hub.as_ref().unwrap().reset();
        workspace.poll_frame_link(&ctx);
        assert_eq!(shown(&workspace), None);
        workspace.inject_virtual_frames(20);
        workspace.poll_frame_link(&ctx);
        assert_eq!(shown(&workspace), Some(event.id));
    }

    #[test]
    fn assigned_pdo_objects_are_plotted_saved_and_retired_with_their_description() {
        use crate::canopen_sources::{tests as eds, CanopenSources};
        use std::time::{Duration, Instant};

        let dir = eds::project();
        let device = [eds::binding(5, "drive.eds")];
        let mut loader = CanopenSources::default();
        let loaded = eds::finish(&mut loader, dir.path(), &device);
        let meta = loaded.sources[0].signals()[0].clone();
        let binding = binding_for_key(&[], &meta.key).unwrap();
        assert_eq!(
            resolve_binding(&[], &EcuRoutes::default(), &binding)
                .unwrap()
                .key,
            meta.key
        );
        assert!(binding.label().contains("drive.eds"));

        let mut workspace = SignalWorkspace::new();
        let panel = Panel::ProjectWidget(1);
        workspace.install_project_graphics(
            vec![(panel, PlotPreferences::default())],
            vec![(panel, "Numeric".into(), DisplayKind::Numeric)],
            |_| true,
            false,
        );
        workspace.set_frame_sources(loaded.sources, loaded.notes);
        // The picker finds it, also for a trigger.
        for (query, found) in [("", true), ("speed 0x185", true), ("rpdo", false)] {
            let candidates = workspace.canopen_candidates(query);
            assert_eq!(candidates.iter().any(|m| m.key == meta.key), found);
        }
        assert!(workspace.picker_target(PickerTarget::Trigger).is_none());
        workspace.pick_for_trigger(true);
        assert_eq!(workspace.take_picker_request(), Some(PickerTarget::Trigger));
        assert!(workspace.picker_target(PickerTarget::Trigger).is_some());
        assert_eq!(workspace.take_trigger_signal(), None);
        workspace
            .picker_add(PickerTarget::Trigger, binding.clone())
            .unwrap();
        let chosen = workspace.take_trigger_signal().unwrap();
        assert_eq!(chosen.meta.key, meta.key);
        assert_eq!(workspace.take_trigger_signal(), None);
        assert_eq!(
            workspace.value_signal(&chosen.input),
            Ok(chosen),
            "as saved in a project"
        );

        let (generation, revision) = workspace.selection_scope();
        let bindings = workspace
            .measurement_drop_bindings(
                panel,
                &binding,
                generation,
                revision,
                workspace.data_generation().unwrap(),
            )
            .unwrap();
        workspace
            .install_graphics_bindings(panel, bindings)
            .unwrap();

        // The saved form round-trips without runtime or COB-ID data.
        let saved = workspace.project_graphics_preferences().remove(0).1;
        let encoded = serde_json::to_string(&saved).unwrap();
        assert!(!encoded.contains("generation") && !encoded.contains("can_id"));
        let decoded = serde_json::from_str::<PlotPreferences>(&encoded).unwrap();
        assert!(decoded.valid());
        assert_eq!(decoded, saved);

        let (_service, feed) = crate::signal_store::live_fixture(workspace.hub.as_ref().unwrap());
        let frame = CanFrame::new(
            CanId::standard(0x185).unwrap(),
            canexus_core::can::CanFrameFlags::CLASSIC,
            2,
            &[0xfe, 0xff],
        )
        .unwrap();
        feed.submit(&[crate::signal_store::test_support::observed(frame, 0, 1, 1)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !feed.drain(Duration::from_millis(100)) {
            assert!(Instant::now() < deadline, "decoder timed out");
        }
        let keys = [meta.key];
        let row = |workspace: &SignalWorkspace| {
            let hub = workspace.hub.as_ref().unwrap();
            hub.with_state(|state| numeric_rows(state, &keys, None).remove(0))
        };
        let shown = row(&workspace);
        assert_eq!(shown.name, "Node 5 TPDO1.Speed");
        assert_eq!((shown.raw.as_str(), shown.valid), ("-2", true));

        let context = egui::Context::default();
        let mut text = String::new();
        for _ in 0..2 {
            let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                workspace.show_explorer(ui);
            });
            text = format!("{:?}", output.shapes);
            output.textures_delta.clear();
        }
        assert!(text.contains("CANopen PDO signals"));
        assert!(text.contains("CANopen node 5 TPDO1"));

        // Without the assignment the saved signal stays, but has no data.
        let removed = loader.update(None, Vec::new()).unwrap();
        workspace.set_frame_sources(removed.sources, removed.notes);
        let shown = row(&workspace);
        assert_eq!(shown.freshness, Freshness::Unavailable);
        assert_eq!(shown.value, "unavailable");
        assert_eq!(workspace.project_graphics_preferences()[0].1, saved);
    }

    #[test]
    fn pdo_signals_match_by_name_address_node_and_identifier() {
        let binding = serde_json::from_value::<SignalBinding>(serde_json::json!({
            "resource": "devices/drive.eds", "channel": 1, "node": 5,
            "direction": "transmit", "pdo": 2, "index": 0x6041, "subindex": 0,
            "name": "Statusword"
        }))
        .unwrap();
        let meta = resolve_binding(&[], &EcuRoutes::default(), &binding).unwrap();
        for query in [
            "status",
            "6041",
            "node 5",
            "tpdo2 can 2",
            "0x285",
            "drive.eds",
        ] {
            assert!(canopen_matches(&meta, "0x285", &tokens(query)), "{query}");
        }
        assert!(!canopen_matches(&meta, "0x285", &tokens("rpdo")));
    }

    #[test]
    fn typed_xcp_catalog_drop_shares_samples_and_rejects_stale_session() {
        use canexus_core::measurement::{
            xcp::{XcpAcquisition, XcpBatch, XcpSignalDescriptor},
            MeasurementObservation, MeasurementReading, MeasurementScalar, SampleProvenance,
            XcpDaqOrigin,
        };
        use std::time::{Duration, Instant};

        let (binding, ecus) = ecu_signal();
        let meta = resolve_binding(&[], &ecus, &binding).unwrap();
        let binding_key = meta.key.as_xcp().unwrap().clone();
        let acquisition = Arc::new(XcpAcquisition::new(
            7,
            Arc::from([XcpSignalDescriptor {
                key: meta.key.as_xcp().unwrap().clone(),
                unit: "rpm".into(),
                labels: vec![canexus_core::dbc::import::DbcValueEntry {
                    raw: 2,
                    label: "READY".into(),
                }],
                meaning: None,
            }]),
        ));
        acquisition.activate();
        let mut workspace = SignalWorkspace::new();
        workspace.follow_routes(&ecus);
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        let a = Panel::ProjectWidget(1);
        let b = Panel::ProjectWidget(2);
        let c = Panel::ProjectWidget(3);
        let saved = workspace.plot_preferences();
        workspace.install_project_graphics(
            vec![
                (a, saved),
                (b, PlotPreferences::default()),
                (c, PlotPreferences::default()),
            ],
            vec![
                (a, "Graphics A".into(), DisplayKind::Graphics),
                (b, "Graphics B".into(), DisplayKind::Graphics),
                (c, "Numeric".into(), DisplayKind::Numeric),
            ],
            |_| true,
            false,
        );
        let (_service, feed) = crate::signal_store::live_fixture(workspace.hub.as_ref().unwrap());
        feed.submit_xcp(XcpBatch {
            acquisition: Arc::clone(&acquisition),
            samples: Vec::new(),
            dropped: 0,
        });
        let wait_for = |check: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !check() {
                assert!(Instant::now() < deadline, "measurement worker timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        wait_for(&mut || {
            workspace
                .hub
                .as_ref()
                .unwrap()
                .with_state(|state| !state.xcp_catalog().is_empty())
        });
        let data_generation = workspace.data_generation().unwrap();
        let (generation, revision) = workspace.selection_scope();
        let catalog = workspace
            .hub
            .as_ref()
            .unwrap()
            .with_state(|state| state.xcp_catalog());
        assert!(xcp_catalog_matches(
            &catalog[0],
            &tokens("speed ECU1 rpm can 2")
        ));
        assert!(!xcp_catalog_matches(&catalog[0], &tokens("speed bar")));
        for (project, catalog_revision) in [
            (generation.wrapping_add(1), revision),
            (generation, revision.wrapping_add(1)),
        ] {
            assert!(workspace
                .measurement_drop_bindings(a, &binding, project, catalog_revision, data_generation)
                .is_err());
        }
        for panel in [a, b, c] {
            let bindings = workspace
                .measurement_drop_bindings(panel, &binding, generation, revision, data_generation)
                .unwrap();
            workspace
                .install_graphics_bindings(panel, bindings)
                .unwrap();
        }
        assert_eq!(workspace.selected_count(), 2);
        workspace.hub.as_ref().unwrap().with_state(|state| {
            for id in 1..=3 {
                assert!(state.view_contains(ConsumerId::Widget(id), &meta.key));
            }
        });
        let graphics = workspace.project_graphics.as_ref().unwrap();
        assert_eq!(graphics.instances[0].bindings.len(), 2);
        assert_eq!(
            graphics.instances[1].bindings.as_slice(),
            std::slice::from_ref(&binding)
        );
        assert_eq!(
            graphics.instances[2].bindings.as_slice(),
            std::slice::from_ref(&binding)
        );
        assert!(workspace
            .measurement_drop_bindings(
                c,
                &binding,
                generation,
                revision,
                data_generation.wrapping_add(1),
            )
            .is_err());

        let event = crate::signal_store::test_support::observed(
            CanFrame::new(
                CanId::standard(0x601).unwrap(),
                canexus_core::can::CanFrameFlags::CLASSIC,
                0,
                &[],
            )
            .unwrap(),
            1,
            1,
            1,
        );
        let observation = MeasurementObservation {
            timestamp: event.timestamp,
            uncertainty_ns: None,
            provenance: SampleProvenance::XcpDaq {
                event_id: event.id,
                channel: event.channel,
                message: event.value.id(),
                origin: XcpDaqOrigin {
                    list: 0,
                    odt: 0,
                    event: 0,
                    signal: 1,
                    ecu_timestamp: None,
                },
            },
            reading: MeasurementReading::Valid {
                raw: Some(MeasurementScalar::Unsigned(u64::MAX)),
                physical: MeasurementScalar::Float(42.5),
            },
        };
        feed.submit_xcp(XcpBatch {
            acquisition: Arc::clone(&acquisition),
            samples: vec![(0, observation)],
            dropped: 0,
        });
        wait_for(&mut || {
            workspace.hub.as_ref().unwrap().with_state(|state| {
                state
                    .series()
                    .iter()
                    .any(|series| !series.samples().is_empty())
            })
        });
        let keys = [meta.key];
        let hub = workspace.hub.as_ref().unwrap();
        hub.with_state(|state| {
            let rows = numeric_rows(state, &keys, Some(2));
            assert_eq!(rows.len(), 1);
            assert_eq!(
                (rows[0].value.as_str(), rows[0].unit.as_str()),
                ("42.50", "rpm")
            );
            assert!(rows[0].raw.starts_with("18446744073709551615"));
            assert_eq!(rows[0].timestamp.unwrap().0, event.timestamp);
        });
        workspace
            .update_project_graphics(vec![(c, "Numeric".into(), DisplayKind::Numeric)], |panel| {
                panel == c
            });
        assert_eq!(workspace.selected_count(), 1);
        workspace.hub.as_ref().unwrap().with_state(|state| {
            assert_eq!(state.series()[0].len(), 1);
            assert_eq!(numeric_rows(state, &keys, Some(2))[0].value, "42.50");
        });
        // The verified firmware names enum values of a saved selection.
        feed.submit_xcp(XcpBatch {
            acquisition: Arc::clone(&acquisition),
            samples: vec![(
                0,
                MeasurementObservation {
                    reading: MeasurementReading::Valid {
                        raw: Some(MeasurementScalar::Unsigned(2)),
                        physical: MeasurementScalar::Float(2.0),
                    },
                    ..observation
                },
            )],
            dropped: 0,
        });
        wait_for(&mut || {
            workspace.hub.as_ref().unwrap().with_state(|state| {
                let series = &state.series()[0];
                let last = series
                    .sample_at(f64::MAX)
                    .and_then(|sample| series.label_of(sample));
                last == Some("READY")
            })
        });
        acquisition.retire();
        workspace.hub.as_ref().unwrap().with_state(|state| {
            assert_eq!(
                numeric_rows(state, &keys, Some(2))[0].freshness,
                Freshness::Unavailable
            );
        });
        // The next measurement brings the texts the project has then.
        let changed = Arc::new(XcpAcquisition::new(
            8,
            Arc::from([XcpSignalDescriptor {
                key: binding_key,
                unit: "rpm".into(),
                labels: vec![canexus_core::dbc::import::DbcValueEntry {
                    raw: 2,
                    label: "Ready to start".into(),
                }],
                meaning: None,
            }]),
        ));
        changed.activate();
        feed.submit_xcp(XcpBatch {
            acquisition: Arc::clone(&changed),
            samples: vec![(
                0,
                MeasurementObservation {
                    reading: MeasurementReading::Valid {
                        raw: Some(MeasurementScalar::Unsigned(2)),
                        physical: MeasurementScalar::Float(2.0),
                    },
                    ..observation
                },
            )],
            dropped: 0,
        });
        wait_for(&mut || {
            workspace.hub.as_ref().unwrap().with_state(|state| {
                numeric_rows(state, &keys, Some(0))[0].value == "2 (Ready to start)"
            })
        });
    }

    #[test]
    fn an_operating_point_subscribes_only_while_it_is_shown() {
        let mut workspace = SignalWorkspace::new();
        let panel = Panel::ProjectWidget(4);
        workspace.install_project_graphics(Vec::new(), Vec::new(), |_| true, false);
        let (binding, ecus) = ecu_signal();
        let meta = resolve_binding(&[], &ecus, &binding).unwrap();
        let key = meta.key.as_xcp().unwrap().clone();
        // Both axes may have the same input.
        workspace.show_inputs(vec![(panel, key.clone()), (panel, key.clone())]);
        assert_eq!(workspace.selected_count(), 1);
        workspace.hub.as_ref().unwrap().with_state(|state| {
            assert!(state.view_contains(ConsumerId::Widget(4), &meta.key));
        });
        assert_eq!(workspace.input_value(&key), None);
        workspace.show_inputs(Vec::new());
        assert_eq!(workspace.selected_count(), 0);
    }

    #[test]
    fn project_graphics_share_decoder_but_not_bindings_or_view_state() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        let saved = workspace.plot_preferences();
        let a = Panel::ProjectWidget(1);
        let b = Panel::ProjectWidget(2);
        let mut other = saved.clone();
        other.follow = false;
        other.follow_window = 10.0;
        workspace.install_project_graphics(
            vec![(a, saved.clone()), (b, other.clone())],
            vec![
                (a, "A".into(), DisplayKind::Graphics),
                (b, "B".into(), DisplayKind::Numeric),
            ],
            |_| true,
            false,
        );
        assert_eq!(workspace.selected_count(), 1);
        let graphics = workspace.project_graphics.as_mut().unwrap();
        graphics.instances[1].numeric_precision = Some(2);
        assert_eq!(graphics.instances[0].numeric_precision, None);
        assert_eq!(graphics.instances[1].numeric_precision, Some(2));
        other.numeric_precision = Some(2);
        assert_eq!(
            workspace.project_graphics_preferences(),
            vec![(a, saved), (b, other)]
        );
        let hub = workspace.hub.as_ref().unwrap();
        let keys = workspace.project_graphics.as_ref().unwrap().instances[1].shown();
        let empty = hub.with_state(|state| numeric_rows(state, &keys, None));
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].value, "no data");
        workspace.inject_virtual_frames(5);
        let hub = workspace.hub.as_ref().unwrap();
        let values = hub.with_state(|state| numeric_rows(state, &keys, Some(2)));
        assert!(!values.is_empty());
        assert!(values
            .iter()
            .all(|row| row.sample.is_some() && row.freshness == Freshness::Fresh));
        let retained = hub.with_state(|state| state.series()[0].len());
        assert!(retained > 0);
        workspace.project_graphics.as_mut().unwrap().target = Some(b);
        workspace.select_by_name("DriveMode");
        assert_eq!(workspace.selected_count(), 2);
        let preferences = workspace.project_graphics_preferences();
        assert_eq!(preferences[0].1.bindings.len(), 1);
        assert_eq!(preferences[1].1.bindings.len(), 2);
        workspace.update_project_graphics(vec![(b, "B".into(), DisplayKind::Numeric)], |panel| {
            panel == b
        });
        assert_eq!(workspace.selected_count(), 2);
        assert_eq!(
            workspace
                .hub
                .as_ref()
                .unwrap()
                .with_state(|state| state.series()[0].len()),
            retained
        );
        workspace.update_project_graphics(Vec::new(), |_| false);
        assert_eq!(workspace.selected_count(), 0);
    }

    #[test]
    fn a_numeric_display_shows_bars_with_the_scale_of_each_signal() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        let mut saved = workspace.plot_preferences();
        saved.bars = true;
        let panel = Panel::ProjectWidget(1);
        workspace.install_project_graphics(
            vec![(panel, saved)],
            vec![(panel, "Values".into(), DisplayKind::Numeric)],
            |_| true,
            false,
        );
        workspace.inject_virtual_frames(5);
        let texts = |workspace: &mut SignalWorkspace| {
            let ctx = egui::Context::default();
            let mut texts = String::new();
            let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 400.0));
            let input = egui::RawInput {
                screen_rect: Some(area),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                workspace.show_project_graphics(ui, panel);
            });
            output.textures_delta.clear();
            for shape in output.shapes {
                if let egui::Shape::Text(text) = shape.shape {
                    texts.push_str(text.galley.text());
                    texts.push('\n');
                }
            }
            texts
        };
        // The database has a range, so nothing is missing.
        let shown = texts(&mut workspace);
        assert!(
            shown.contains("Bar\n") && !shown.contains("no scale"),
            "{shown}"
        );
        let view = &mut workspace.project_graphics.as_mut().unwrap().instances[0];
        let key = view.shown().remove(0);
        let scale = ValueScale {
            from: -10.0,
            to: 100.0,
            error_below: None,
            warning_below: None,
            warning_above: None,
            error_above: Some(-5.0),
        };
        view.set_scale(&key, Some(scale));
        let shown = texts(&mut workspace);
        assert!(shown.contains("Above -5"), "{shown}");
        let (_, saved) = workspace.project_graphics_preferences().remove(0);
        assert!(saved.bars && saved.valid());
        assert_eq!(saved.binding_display[0].settings.scale, Some(scale));
        let view = &mut workspace.project_graphics.as_mut().unwrap().instances[0];
        view.set_scale(&key, None);
        let (_, saved) = workspace.project_graphics_preferences().remove(0);
        assert!(saved.binding_display.is_empty());
    }

    #[test]
    fn plots_show_the_time_under_the_pointer_of_another_plot() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        workspace.select_by_name("DriveMode");
        let saved = workspace.plot_preferences();
        let [first, second, xy] = [1, 2, 3].map(Panel::ProjectWidget);
        let active = vec![
            (first, "A".to_owned(), DisplayKind::Graphics),
            (second, "B".to_owned(), DisplayKind::Graphics),
            (xy, "XY".to_owned(), DisplayKind::Xy),
        ];
        workspace.install_project_graphics(
            [first, second, xy]
                .map(|panel| (panel, saved.clone()))
                .to_vec(),
            active.clone(),
            |_| true,
            false,
        );
        workspace.inject_virtual_frames(50);
        let ctx = egui::Context::default();
        let frame = |workspace: &mut SignalWorkspace, pointer: egui::Pos2| {
            let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 1500.0));
            let input = egui::RawInput {
                screen_rect: Some(area),
                events: vec![egui::Event::PointerMoved(pointer)],
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                for (index, panel) in [first, second, xy].into_iter().enumerate() {
                    #[allow(clippy::cast_precision_loss)]
                    let top = index as f32 * 500.0;
                    let area =
                        egui::Rect::from_min_size(egui::pos2(0.0, top), egui::vec2(900.0, 490.0));
                    ui.scope_builder(egui::UiBuilder::new().id_salt(index).max_rect(area), |ui| {
                        workspace.show_project_graphics(ui, panel);
                    });
                }
            });
            output.textures_delta.clear();
            let times = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text().starts_with("t = ") => {
                    Some(text.galley.text().to_owned())
                }
                _ => None,
            });
            times.collect::<Vec<_>>()
        };
        let inside = egui::pos2(500.0, 250.0);
        for _ in 0..3 {
            frame(&mut workspace, inside);
        }
        let times = frame(&mut workspace, inside);
        assert_eq!(times.len(), 3, "{times:?}");
        assert!(times.iter().all(|time| *time == times[0]));
        // Neither the closed plot nor one without the pointer keeps it.
        let outside = egui::pos2(500.0, 495.0);
        frame(&mut workspace, outside);
        assert!(frame(&mut workspace, outside).is_empty());
        frame(&mut workspace, inside);
        workspace.update_project_graphics(active[1..].to_vec(), |_| true);
        assert_eq!(workspace.project_graphics.as_ref().unwrap().pointer, None);
    }

    #[test]
    fn an_xy_plot_draws_the_other_signals_over_the_first() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        workspace.select_by_name("DriveMode");
        let mut saved = workspace.plot_preferences();
        saved.xy.line = false;
        let panel = Panel::ProjectWidget(1);
        workspace.install_project_graphics(
            vec![(panel, saved.clone())],
            vec![(panel, "XY".into(), DisplayKind::Xy)],
            |_| true,
            false,
        );
        workspace.inject_virtual_frames(50);
        let ctx = egui::Context::default();
        let mut run = |events: Vec<egui::Event>| {
            let area = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 600.0));
            let input = egui::RawInput {
                screen_rect: Some(area),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                workspace.show_project_graphics(ui, panel);
            });
            output.textures_delta.clear();
            let text = |shape: &egui::epaint::ClippedShape| match &shape.shape {
                egui::Shape::Text(text) => Some((text.galley.text().to_owned(), text.pos)),
                _ => None,
            };
            output.shapes.iter().filter_map(text).collect::<Vec<_>>()
        };
        let shown = run(Vec::new());
        let has = |shown: &[(String, egui::Pos2)], text: &str| {
            shown.iter().any(|(one, _)| one.contains(text))
        };
        assert!(has(&shown, "Throttle [%]") && has(&shown, "DriveMode"));
        assert!(has(&shown, " pairs, sampled together"), "{shown:?}");
        assert_eq!(workspace.project_graphics_preferences()[0].1, saved);
    }

    #[test]
    fn dragged_signal_moves_or_copies_with_its_display_settings() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        let saved = workspace.plot_preferences();
        let binding = saved.bindings[0].clone();
        let (a, b) = (Panel::ProjectWidget(1), Panel::ProjectWidget(2));
        workspace.install_project_graphics(
            vec![(a, saved), (b, PlotPreferences::default())],
            vec![
                (a, "A".into(), DisplayKind::Graphics),
                (b, "B".into(), DisplayKind::Numeric),
            ],
            |_| true,
            false,
        );
        workspace.inject_virtual_frames(5);
        let samples = |workspace: &SignalWorkspace| {
            let hub = workspace.hub.as_ref().unwrap();
            hub.with_state(|state| state.series()[0].len())
        };
        let retained = samples(&workspace);
        assert!(retained > 0);
        let settings = SignalDisplay {
            hidden: true,
            y_range: Some((0.0, 50.0)),
            scale: Some(ValueScale {
                from: 0.0,
                to: 100.0,
                error_below: None,
                warning_below: None,
                warning_above: Some(1.0),
                error_above: None,
            }),
        };
        let graphics = workspace.project_graphics.as_mut().unwrap();
        graphics.instances[0]
            .display
            .insert(binding.clone(), settings);
        let count = |workspace: &SignalWorkspace| {
            let views = workspace.project_graphics_preferences();
            (views[0].1.bindings.len(), views[1].1.bindings.len())
        };

        workspace.transfer_binding(a, a, &binding, false).unwrap();
        assert_eq!(count(&workspace), (1, 0));
        workspace.transfer_binding(a, b, &binding, true).unwrap();
        assert_eq!(count(&workspace), (1, 1));
        // Moving to a display that already shows it leaves one copy there.
        workspace.transfer_binding(a, b, &binding, false).unwrap();
        assert_eq!(count(&workspace), (0, 1));
        assert_eq!(samples(&workspace), retained);
        let shown = &workspace.project_graphics.as_ref().unwrap().instances[1];
        assert_eq!(shown.display.get(&binding), Some(&settings));
        // A drag whose source no longer shows the signal changes nothing.
        assert!(workspace.transfer_binding(a, b, &binding, false).is_err());
        let gone = Panel::ProjectWidget(9);
        assert!(workspace
            .transfer_binding(b, gone, &binding, false)
            .is_err());
        assert_eq!(count(&workspace), (0, 1));
    }

    #[test]
    fn explorer_drop_is_atomic_and_scoped_to_the_destination() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        let a = Panel::ProjectWidget(1);
        let b = Panel::ProjectWidget(2);
        workspace.install_project_graphics(
            vec![
                (a, PlotPreferences::default()),
                (b, PlotPreferences::default()),
            ],
            vec![
                (a, "A".into(), DisplayKind::Graphics),
                (b, "B".into(), DisplayKind::Numeric),
            ],
            |_| true,
            false,
        );
        let targets = {
            let slot = &workspace.library.slots()[0];
            let message = &slot.entry.messages[0];
            message
                .message
                .signals
                .iter()
                .take(2)
                .map(|signal| {
                    Target::from_dbc(slot, message.can_id, Some(&signal.name), None).unwrap()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(targets.len(), 2);
        let generation = workspace.project_generation;
        let revision = workspace.revision;
        workspace
            .add_graphics_targets(b, &targets, generation, revision)
            .unwrap();
        let preferences = workspace.project_graphics_preferences();
        assert!(preferences[0].1.bindings.is_empty());
        assert_eq!(preferences[1].1.bindings.len(), 2);
        let view = &workspace.project_graphics.as_ref().unwrap().instances[1];
        let shown: Vec<_> = (view.shown().iter())
            .map(|key| view.resolved_bindings[key].clone())
            .collect();
        assert_eq!(shown, preferences[1].1.bindings, "in the saved order");
        workspace
            .add_graphics_targets(b, &targets, generation, revision)
            .unwrap();
        assert_eq!(workspace.project_graphics_preferences(), preferences);

        let mut invalid = targets.clone();
        invalid[1].dbc.as_mut().unwrap().signal = Some("missing signal".into());
        assert!(workspace
            .add_graphics_targets(a, &invalid, generation, revision)
            .is_err());
        assert!(workspace
            .add_graphics_targets(a, &targets, generation + 1, revision)
            .is_err());
        assert!(workspace
            .add_graphics_targets(a, &targets, generation, revision + 1)
            .is_err());
        assert_eq!(workspace.project_graphics_preferences(), preferences);
    }

    #[test]
    fn trace_signal_drop_binds_typed_signals_and_refuses_frames_atomically() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        let a = Panel::ProjectWidget(1);
        let b = Panel::ProjectWidget(2);
        workspace.install_project_graphics(
            vec![
                (a, PlotPreferences::default()),
                (b, PlotPreferences::default()),
            ],
            vec![
                (a, "A".into(), DisplayKind::Graphics),
                (b, "B".into(), DisplayKind::Numeric),
            ],
            |_| true,
            false,
        );
        // As a Trace signal line builds them: the observed channel 0.
        let (id, signal, frame) = {
            let slot = &workspace.library.slots()[0];
            let message = &slot.entry.messages[0];
            let name = &message.message.signals[0].name;
            (
                message.can_id,
                Target::from_dbc(slot, message.can_id, Some(name), Some(0)).unwrap(),
                Target::from_dbc(slot, message.can_id, None, Some(0)).unwrap(),
            )
        };
        // No Explorer revision is needed; the binding uses the DBC scope.
        workspace
            .add_trace_signal_targets(b, id, std::slice::from_ref(&signal))
            .unwrap();
        let preferences = workspace.project_graphics_preferences();
        assert!(
            preferences[0].1.bindings.is_empty(),
            "other widget unchanged"
        );
        assert_eq!(preferences[1].1.bindings.len(), 1);
        let scope = signal.dbc.as_ref().unwrap().scope;
        let SignalBinding::Dbc(binding) = &preferences[1].1.bindings[0] else {
            panic!("expected DBC binding");
        };
        assert_eq!(binding.channel, scope);

        // The Trace menu takes the same path and reports in the widget.
        assert_eq!(
            workspace.measurement_widgets(),
            [
                (a, "A".into(), DisplayKind::Graphics),
                (b, "B".into(), DisplayKind::Numeric)
            ]
        );
        workspace.add_from_trace(b, id, vec![signal.clone()]);
        assert_eq!(
            workspace.project_graphics_preferences(),
            preferences,
            "no duplicate"
        );
        let notice = |workspace: &SignalWorkspace, index: usize| {
            workspace.project_graphics.as_ref().unwrap().instances[index]
                .drop_notice
                .as_ref()
                .map(|(kind, _)| *kind)
        };
        assert_eq!(notice(&workspace, 1), Some(StatusKind::Success));
        workspace.add_from_trace(a, id, vec![frame.clone()]);
        assert_eq!(notice(&workspace, 0), Some(StatusKind::Error));

        // Frames, empty and unknown signals are refused and change nothing.
        for refused in [
            vec![frame.clone()],
            vec![signal.clone(), frame],
            Vec::new(),
            vec![{
                let mut missing = signal.clone();
                missing.dbc.as_mut().unwrap().signal = Some("missing".into());
                missing
            }],
        ] {
            assert!(workspace.add_trace_signal_targets(a, id, &refused).is_err());
        }
        assert_eq!(workspace.project_graphics_preferences(), preferences);
        assert!(SignalWorkspace::drop_success(&DragPayload::Signals {
            frame: id,
            targets: vec![signal],
        })
        .starts_with("Signal bindings updated"));
    }

    #[test]
    fn a_j1939_signal_from_the_trace_binds_the_observed_sender() {
        const DBC: &str =
            "BO_ 2565866496 Eec1: 8 ECU\n SG_ Speed : 0|8@1+ (2,0) [0|500] \"rpm\" ECU\n\n\
            BA_DEF_ \"ProtocolType\" STRING ;\nBA_ \"ProtocolType\" \"J1939\";\n";
        let mut workspace = SignalWorkspace::new();
        let id = workspace.library.allocate_id();
        let entry = crate::dbc_library::import_text(id, "j1939".into(), None, DBC, false).unwrap();
        workspace.library.add(entry, ChannelScope::All).unwrap();
        workspace.publish();
        let panel = Panel::ProjectWidget(1);
        workspace.install_project_graphics(
            vec![(panel, PlotPreferences::default())],
            vec![(panel, "Numeric".into(), DisplayKind::Numeric)],
            |_| true,
            false,
        );
        let [defined, other] = [0x18F0_0400, 0x0CF0_0421].map(|id| CanId::extended(id).unwrap());
        // Both Trace lines carry the target of the DBC definition.
        let target = Target::from_dbc(
            &workspace.library.slots()[0],
            defined,
            Some("Speed"),
            Some(0),
        )
        .unwrap();
        for frame in [defined, other, other] {
            workspace.add_from_trace(panel, frame, vec![target.clone()]);
        }
        let bindings = workspace.project_graphics_preferences()[0]
            .1
            .bindings
            .clone();
        let messages: Vec<_> = bindings
            .iter()
            .map(|binding| match binding {
                SignalBinding::Dbc(dbc) => dbc.can_id().unwrap(),
                _ => panic!("expected DBC binding"),
            })
            .collect();
        assert_eq!(messages, [defined, other]);

        // Both resolve to the same definition and stay distinguishable.
        let slots = workspace.library.slots();
        let mut state = crate::signal_store::StoreState::new(4);
        state.set_dbc(workspace.library.snapshot());
        let mut keys = Vec::new();
        for binding in &bindings {
            let meta = resolve_binding(slots, &EcuRoutes::default(), binding).unwrap();
            assert_eq!(binding_for_key(slots, &meta.key).as_ref(), Some(binding));
            keys.push(meta.key.clone());
            state.select(meta).unwrap();
        }
        let names = |keys: &[SignalKey]| -> Vec<_> {
            let rows = numeric_rows(&state, keys, None).into_iter();
            rows.map(|row| row.name).collect()
        };
        assert_eq!(names(&keys), ["Eec1.Speed", "Eec1.Speed (0xCF00421x)"]);
        // The rows follow the display, not the order of loading.
        keys.reverse();
        assert_eq!(names(&keys), ["Eec1.Speed (0xCF00421x)", "Eec1.Speed"]);

        // An identifier of another parameter group is refused.
        let foreign = CanId::extended(0x18FE_F121).unwrap();
        assert!(workspace
            .add_trace_signal_targets(panel, foreign, &[target])
            .is_err());
    }

    #[test]
    fn measurement_widgets_render_without_mutating_preferences_across_view_profiles() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        workspace.select_by_name("DriveMode");
        let saved = workspace.plot_preferences();
        let a = Panel::ProjectWidget(1);
        let b = Panel::ProjectWidget(2);
        let c = Panel::ProjectWidget(3);
        let mut numeric = saved.clone();
        numeric.numeric_precision = Some(3);
        workspace.install_project_graphics(
            vec![(a, saved.clone()), (b, numeric), (c, saved)],
            vec![
                (a, "Graphics".into(), DisplayKind::Graphics),
                (b, "Numeric".into(), DisplayKind::Numeric),
                (c, "Calibration".into(), DisplayKind::Calibration),
            ],
            |_| true,
            false,
        );
        workspace.inject_virtual_frames(100);
        let before = workspace.project_graphics_preferences();
        let ctx = egui::Context::default();
        design_system::configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for density in [
                design_system::Density::Compact,
                design_system::Density::Comfortable,
            ] {
                design_system::configure_density(&ctx, density);
                for scale in [1.0, 1.5, 2.0] {
                    ctx.set_pixels_per_point(scale);
                    for width in [320.0, 960.0] {
                        for panel in [None, Some(a), Some(b), Some(c)] {
                            let input = egui::RawInput {
                                screen_rect: Some(egui::Rect::from_min_size(
                                    egui::Pos2::ZERO,
                                    egui::vec2(width, 600.0),
                                )),
                                ..Default::default()
                            };
                            let mut output = ctx.run_ui(input, |ui| {
                                ui.push_id(panel, |ui| {
                                    if let Some(panel) = panel {
                                        assert!(workspace
                                            .show_project_graphics(ui, panel)
                                            .is_none());
                                    } else {
                                        workspace.show_explorer(ui);
                                    }
                                });
                            });
                            assert!(!output.shapes.is_empty());
                            output.textures_delta.clear();
                        }
                        assert_eq!(workspace.project_graphics_preferences(), before);
                        assert_eq!(workspace.selected_count(), 2);
                    }
                }
            }
        }
    }

    #[test]
    fn saved_binding_restores_after_import_id_changes_and_missing_resources() {
        let mut original = SignalWorkspace::new();
        original.load_demo_blocking();
        original.select_by_name("Throttle");
        let key = original
            .hub
            .as_ref()
            .unwrap()
            .with_state(|state| state.selection()[0].key.clone());
        let settings = SignalDisplay {
            hidden: true,
            y_range: Some((-1.0, 101.0)),
            scale: None,
        };
        original.plot.set_display_settings(&key, settings);
        let saved = original.plot_preferences();
        assert_eq!(saved.binding_display.len(), 1);
        assert!(saved.valid());
        assert_eq!(saved.bindings.len(), 1);
        let mut restored = SignalWorkspace::new();
        restored.restore_plot_preferences(saved.clone());
        assert_eq!(restored.selected_count(), 0);
        assert_eq!(restored.pending_bindings, saved.bindings);
        // Keep unresolved selections on a save/restore before the resource arrives.
        assert_eq!(restored.plot_preferences(), saved);
        restored.library.allocate_id();
        restored.load_demo_blocking();
        assert_eq!(restored.selected_count(), 1);
        assert!(restored.pending_bindings.is_empty());
        assert!(restored.pending_display.is_empty());
        assert_eq!(restored.plot_preferences(), saved);
        let key = restored
            .hub
            .as_ref()
            .unwrap()
            .with_state(|state| state.selection()[0].key.clone());
        assert_eq!(restored.plot.display_settings(&key), settings);
    }

    #[test]
    fn binding_never_guesses_between_duplicate_dbc_resources_or_channel_scopes() {
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.select_by_name("Throttle");
        let saved = workspace.plot_preferences();
        workspace.load_demo_blocking();
        workspace.restore_plot_preferences(saved.clone());
        assert_eq!(workspace.selected_count(), 0);
        assert_eq!(workspace.pending_bindings.len(), 1);
        let mut wrong_scope = saved;
        let SignalBinding::Dbc(binding) = &mut wrong_scope.bindings[0] else {
            panic!("expected DBC binding");
        };
        binding.channel = Some(2);
        workspace.restore_plot_preferences(wrong_scope);
        assert_eq!(workspace.selected_count(), 0);
        assert_eq!(workspace.pending_bindings.len(), 1);
    }
}
