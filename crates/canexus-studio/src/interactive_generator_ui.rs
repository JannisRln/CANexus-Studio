//! Dock-independent Interactive Generator view. The host owns configuration,
//! stable identities, DBC encoding, session authorization and scheduler jobs.
//! Rendering only emits user intents; it never accesses a bus or a file.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::collections::BTreeSet;

use crate::design_system::{
    self,
    components::{self, ButtonKind, ChromeKind, StatusKind},
    Spacing,
};
use canexus_core::{
    can::{payload_len_from_dlc, CanFormat, CanId},
    protocol_plugin::j1939::{
        request::{Request, RequestEffect, GLOBAL_ADDRESS},
        Pgn,
    },
};
use eframe::egui;

const MAX_ROWS: usize = 64; // Agent 4 portable configuration limit.
const MAX_GROUP_START: usize = 32; // Agent 1 atomic admission limit.
const MAX_CLIPBOARD_BYTES: usize = 16 * 1024; // Agent 4 native codec limit.
/// Inline editors must retain their control height even when the shared
/// observation-only table row is smaller.
fn row_height(ui: &egui::Ui) -> f32 {
    ui.spacing()
        .interact_size
        .y
        .max(components::table_row_content_height(ui))
}

fn cell_gap() -> f32 {
    Spacing::Gutter2xs.points()
}

/// A stable message key within the owning widget.
pub type MessageId = String;

/// The requested mode; the host implements its scheduling semantics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    OneShot,
    Cyclic,
    OnChange,
    /// A waveform definition is preserved; its editor is outside this renderer.
    Waveform,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::OneShot => "One-shot",
            Self::Cyclic => "Cyclic",
            Self::OnChange => "Send on change",
            Self::Waveform => "Waveform",
        }
    }
}

/// Editable projection, not the project's authoritative storage schema.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    pub name: String,
    pub group: Option<String>,
    /// Inclusion in an explicit group operation, not a running flag.
    pub enabled: bool,
    pub channel: String,
    pub can_id: String,
    pub extended: bool,
    pub fd: bool,
    pub brs: bool,
    pub dlc: u8,
    pub payload: String,
    pub cycle_ms: u64,
    /// Wait between Start and the first frame; cyclic frames only.
    pub delay_ms: u64,
    /// Number of frames of a cyclic run; zero sends until stopped.
    pub repetitions: u32,
    pub mode: Mode,
    /// Host-resolved portable resource/message key, never a hardware path.
    pub dbc: Option<DbcKey>,
    /// Set for a J1939 request, which determines the identifier and payload.
    pub request: Option<Request>,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            name: "Frame".into(),
            group: None,
            enabled: true,
            channel: String::new(),
            can_id: "123".into(),
            extended: false,
            fd: false,
            brs: false,
            dlc: 2,
            payload: "00 00".into(),
            cycle_ms: 100,
            delay_ms: 0,
            repetitions: 0,
            mode: Mode::OneShot,
            dbc: None,
            request: None,
        }
    }
}

impl Draft {
    /// Whether identifier and payload follow from something else.
    fn is_derived(&self) -> bool {
        self.dbc.is_some() || self.request.is_some()
    }

    /// Validate the literal frame representation before offering Start.
    pub fn validate(&self) -> Result<(), &'static str> {
        let id = parse_can_id(&self.can_id).ok_or("Invalid hexadecimal CAN ID")?;
        let valid = if self.extended {
            CanId::extended(id).is_some()
        } else {
            u16::try_from(id).ok().and_then(CanId::standard).is_some()
        };
        if !valid {
            return Err("CAN ID exceeds selected identifier width");
        }
        if self
            .dbc
            .as_ref()
            .is_some_and(|key| key.can_id != id || key.extended != self.extended)
        {
            return Err("DBC message identity does not match the frame");
        }
        if self.brs && !self.fd {
            return Err("BRS requires CAN FD");
        }
        let format = if self.fd {
            CanFormat::Fd
        } else {
            CanFormat::Classic
        };
        let len = payload_len_from_dlc(format, self.dlc).ok_or("Invalid DLC")?;
        if !self.fd && self.dlc > 8 {
            return Err("Classic CAN DLC must be 0–8");
        }
        if self.payload.len() > 256 {
            return Err("Payload text too long");
        }
        let mut count = 0;
        for byte in self.payload.split_ascii_whitespace() {
            if byte.len() != 2 || !byte.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("Enter hexadecimal bytes separated by spaces");
            }
            count += 1;
        }
        if count != usize::from(len) {
            return Err("Payload length does not match DLC");
        }
        if !(1..=3_600_000).contains(&self.cycle_ms) {
            return Err("Cycle must be 1–3600000 ms");
        }
        if self.delay_ms > 3_600_000 {
            return Err("Delay must be 0–3600000 ms");
        }
        Ok(())
    }
}

/// Exact DBC message identity, separate from a local adapter binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbcKey {
    pub path: String,
    pub message: String,
    pub can_id: u32,
    pub extended: bool,
}

/// A named group with a stable portable identity.
pub struct Group {
    pub id: String,
    pub name: String,
}

/// Read-only signal projection from the host's DBC editor.
#[derive(Clone, Debug)]
pub struct Signal {
    pub name: String,
    pub value: f64,
    pub unit: String,
    pub editable: bool,
}

/// Scheduler snapshot. Confirmation counts must never include mere requests.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub active: bool,
    pub pending: bool,
    pub requested: u64,
    pub host_accepted: u64,
    pub hardware_confirmed: u64,
    pub synthetic_confirmed: u64,
    pub other_confirmed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub missed_slots: u64,
    pub evidence_incomplete: bool,
    /// The payload the worker accepted, when it differs from the draft.
    pub effective_payload: Option<String>,
    pub timestamp_quality: Option<String>,
    pub error: Option<String>,
    /// Host scheduler lateness; never presented as measured bus jitter.
    pub last_lateness_us: Option<u64>,
    pub max_lateness_us: u64,
    pub max_request_jitter_us: u64,
    pub label: String,
}

impl Status {
    fn confirmed(&self) -> u64 {
        self.hardware_confirmed
            .saturating_add(self.synthetic_confirmed)
            .saturating_add(self.other_confirmed)
    }
}

/// One message in the current authoritative view snapshot.
#[derive(Clone, Debug)]
pub struct Message {
    pub id: MessageId,
    pub draft: Draft,
    pub signals: Vec<Signal>,
    /// Missing resource, invalid signal encoding, or other host validation.
    pub problem: Option<String>,
    /// The DBC defines the message differently than the row has accepted.
    pub dbc_changed: bool,
    pub status: Status,
}

/// A logical project channel, with session-specific readiness.
pub struct Channel {
    pub key: String,
    pub label: String,
    /// Why frames cannot be sent on it now; `None` when it is ready.
    pub problem: Option<String>,
}

/// A DBC choice from an already loaded resource catalog.
pub struct DbcChoice {
    pub key: DbcKey,
    pub label: String,
}

/// A parameter group offered for a J1939 request.
pub struct RequestChoice {
    pub pgn: Pgn,
    pub name: String,
}

/// Explicit intents for the integration adapter. It must allocate identities,
/// validate edits, fence stale sessions and dispatch through the shared TX service.
#[derive(Debug, PartialEq)]
pub enum Action {
    AddManual,
    AddDbc(DbcKey),
    /// Add a request for this parameter group.
    AddRequest(Pgn),
    Edit(MessageId, Draft),
    SignalValue(MessageId, String, f64),
    /// Take over the changed DBC definition of these rows. Sends nothing.
    AcceptDbc(Vec<MessageId>),
    Start(Vec<MessageId>),
    Stop(Vec<MessageId>),
    Duplicate(Vec<MessageId>),
    Delete(Vec<MessageId>),
    SetGroup(Vec<MessageId>, Option<String>),
    CreateGroup(String),
    /// The host copies a lossless, versioned subset of its portable configuration.
    Copy(Vec<MessageId>),
    /// The host validates the native clipboard format before creating new identities.
    Paste(String),
}

/// A text column of the table.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    CanId,
    Payload,
    RequestedPgn,
    Source,
    Destination,
}

/// The field being typed into, with its text as entered.
#[derive(Clone)]
struct TextEdit {
    row: MessageId,
    field: Field,
    text: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Sort {
    #[default]
    Original,
    Name,
    Group,
    Channel,
    Id,
    Cycle,
}

/// Local-only view state. Create one per stable workspace widget identity.
#[derive(Clone, Default)]
pub struct GeneratorUi {
    selected: BTreeSet<MessageId>,
    expanded: BTreeSet<MessageId>,
    anchor: Option<MessageId>,
    sort: Sort,
    descending: bool,
    group: Option<String>,
    new_group: String,
    dbc_filter: String,
    request_filter: String,
    /// Rows that existed when a request was added; the new row opens itself.
    before_request: Option<BTreeSet<MessageId>>,
    notice: Option<String>,
    editing: Option<TextEdit>,
    focus_next: Option<MessageId>,
    #[cfg(test)]
    test_controls: std::collections::BTreeMap<(MessageId, &'static str), egui::Rect>,
}

fn parse_can_id(text: &str) -> Option<u32> {
    let text = text.trim();
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// Complete input for a render pass. The host supplies immutable snapshots.
pub struct View<'a> {
    pub widget_key: &'a str,
    pub rows: &'a [Message],
    pub channels: &'a [Channel],
    pub groups: &'a [Group],
    pub dbc: &'a [DbcChoice],
    pub requests: &'a [RequestChoice],
}

/// Lines of an expanded request: group, source, destination and priority.
const REQUEST_LINES: usize = 4;

/// Lines below an expanded row.
fn detail_lines(row: &Message) -> usize {
    if row.draft.request.is_some() {
        REQUEST_LINES
    } else {
        row.signals.len()
    }
}

/// Reads a number as people write J1939 groups and addresses: hexadecimal
/// with `0x` or with a letter in it, otherwise decimal.
fn parse_number(text: &str) -> Option<u32> {
    let text = text.trim();
    let prefixed = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"));
    let digits = prefixed.unwrap_or(text);
    if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let decimal = prefixed.is_none() && digits.bytes().all(|b| b.is_ascii_digit());
    u32::from_str_radix(digits, if decimal { 10 } else { 16 }).ok()
}

fn parse_pgn(text: &str) -> Option<Pgn> {
    parse_number(text).and_then(Pgn::new)
}

fn parse_address(text: &str) -> Option<u8> {
    u8::try_from(parse_number(text)?).ok()
}

fn pgn_text(pgn: Pgn) -> String {
    format!("0x{:04X}", pgn.raw())
}

fn address_text(address: u8) -> String {
    format!("0x{address:02X}")
}

const CYCLIC_ONLY: &str = "Only for a stopped frame in Cyclic mode";
const NUMBER_HINT: &str = "Decimal, or hexadecimal with 0x";

fn ordered(rows: &[Message], sort: Sort, descending: bool) -> Vec<usize> {
    let mut order: Vec<_> = (0..rows.len()).collect();
    if sort != Sort::Original {
        order.sort_by(|&a, &b| {
            let a = &rows[a];
            let b = &rows[b];
            let result = match sort {
                Sort::Original => std::cmp::Ordering::Equal,
                Sort::Name => a.draft.name.cmp(&b.draft.name),
                Sort::Group => a.draft.group.cmp(&b.draft.group),
                Sort::Channel => a.draft.channel.cmp(&b.draft.channel),
                Sort::Id => parse_can_id(&a.draft.can_id).cmp(&parse_can_id(&b.draft.can_id)),
                Sort::Cycle => a.draft.cycle_ms.cmp(&b.draft.cycle_ms),
            };
            let result = if descending { result.reverse() } else { result };
            result.then(a.id.cmp(&b.id))
        });
    }
    order
}

fn channel_problem(row: &Message, channels: &[Channel]) -> Option<String> {
    match channels.iter().find(|c| c.key == row.draft.channel) {
        Some(channel) => channel.problem.clone(),
        None => Some("The channel does not exist in this project".into()),
    }
}

/// Why this row cannot be started now, or `None` when Start is available.
fn start_problem(row: &Message, channels: &[Channel]) -> Option<String> {
    if row.status.active {
        Some("Already being sent".into())
    } else if row.status.pending {
        Some("Waiting for the measurement".into())
    } else if let Some(problem) = &row.problem {
        Some(problem.clone())
    } else if let Err(error) = row.draft.validate() {
        Some(error.into())
    } else if row.draft.mode == Mode::Waveform {
        Some("Waveforms cannot be sent from this widget yet".into())
    } else if !row.draft.enabled {
        Some("Tick Use to allow sending this frame".into())
    } else {
        channel_problem(row, channels)
    }
}

fn startable(row: &Message, channels: &[Channel]) -> bool {
    start_problem(row, channels).is_none()
}

const ACCEPT_HINT: &str = "The DBC defines this message differently than before. Check the signal \
     values first. Values of signals that no longer exist are removed. Nothing is sent.";

/// Whether a changed DBC definition can be taken over now.
fn acceptable(row: &Message) -> bool {
    row.dbc_changed && removable(row)
}

fn removable(row: &Message) -> bool {
    !row.status.active && !row.status.pending
}

fn paste_intent(text: String, remaining: usize) -> Result<Action, &'static str> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err("Clipboard exceeds the 16 KiB portable configuration limit");
    }
    if remaining == 0 || text.trim().is_empty() {
        return Err("No room for pasted messages or clipboard is empty");
    }
    Ok(Action::Paste(text))
}

// Fixed cells keep adjacent columns stable as values change. Start and Stop
// precede the scrollable engineering fields so a narrow dock retains them.
const SELECT: f32 = 26.0;
const EXPAND: f32 = 24.0;
const NAME: f32 = 118.0;
const COMMAND: f32 = 132.0;
const STATUS: f32 = 192.0;
const GROUP: f32 = 108.0;
const USE: f32 = 50.0;
const CHANNEL: f32 = 188.0;
const CAN_ID: f32 = 88.0;
const FLAGS: f32 = 148.0;
const DLC: f32 = 46.0;
const PAYLOAD: f32 = 216.0;
const CYCLE: f32 = 88.0;
const DELAY: f32 = 88.0;
const COUNT: f32 = 88.0;
const MODE: f32 = 126.0;
const COLUMN_WIDTH: f32 = SELECT
    + EXPAND
    + NAME
    + COMMAND
    + STATUS
    + GROUP
    + USE
    + CHANNEL
    + CAN_ID
    + FLAGS
    + DLC
    + PAYLOAD
    + CYCLE
    + DELAY
    + COUNT
    + MODE;

fn cell<R>(
    ui: &mut egui::Ui,
    key: &'static str,
    width: f32,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let height = row_height(ui);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(key)
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.set_clip_rect(ui.clip_rect().intersect(rect));
    child.spacing_mut().item_spacing.x = cell_gap();
    contents(&mut child)
}

fn group_picker(ui: &mut egui::Ui, group: &mut Option<String>, groups: &[Group]) {
    let label = group.as_ref().map_or("None", |id| {
        groups
            .iter()
            .find(|group| &group.id == id)
            .map_or("Missing group", |g| g.name.as_str())
    });
    egui::ComboBox::from_id_salt("group")
        .width(ui.available_width().max(0.0))
        .selected_text(label)
        .show_ui(ui, |ui| {
            ui.selectable_value(group, None, "None");
            for entry in groups {
                ui.selectable_value(group, Some(entry.id.clone()), &entry.name);
            }
        });
}

/// Accepts hex bytes with or without spaces, for example `01 A0` or `01A0`,
/// and returns them in the table format.
fn normalize_payload(text: &str) -> Option<String> {
    let digits: Vec<char> = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if !digits.len().is_multiple_of(2) || !digits.iter().all(char::is_ascii_hexdigit) {
        return None;
    }
    Some(
        digits
            .chunks(2)
            .map(|pair| pair.iter().collect::<String>().to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// The DLC whose length is exactly `bytes` in this format.
fn dlc_for(bytes: usize, fd: bool) -> Option<u8> {
    let format = if fd {
        CanFormat::Fd
    } else {
        CanFormat::Classic
    };
    (0..=if fd { 15 } else { 8 })
        .find(|&dlc| payload_len_from_dlc(format, dlc).map(usize::from) == Some(bytes))
}

impl Draft {
    /// Fits a manual payload to the DLC: missing bytes are zero.
    fn resize_payload(&mut self) {
        if !self.fd {
            self.dlc = self.dlc.min(8);
        }
        let format = if self.fd {
            CanFormat::Fd
        } else {
            CanFormat::Classic
        };
        let length = payload_len_from_dlc(format, self.dlc).map_or(0, usize::from);
        let mut bytes: Vec<&str> = self.payload.split_ascii_whitespace().collect();
        bytes.resize(length, "00");
        self.payload = bytes.join(" ");
    }
}

fn status_text(row: &Message, channels: &[Channel]) -> String {
    let failed = row.problem.is_some() || row.status.error.is_some();
    if row.status.pending {
        "Pending".into()
    } else if row.status.active {
        if failed {
            "Active, see details"
        } else {
            "Active"
        }
        .into()
    } else if failed || row.draft.validate().is_err() {
        "Error".into()
    } else if !row.draft.enabled {
        "Off".into()
    } else if channel_problem(row, channels).is_some() {
        "Not ready".into()
    } else if row.status.label.is_empty() {
        "Idle".into()
    } else {
        row.status.label.clone()
    }
}

fn status_detail(row: &Message, channels: &[Channel]) -> String {
    let mut lines = vec![
        status_text(row, channels),
        format!("Confirmed: {} / requested: {}", row.status.confirmed(), row.status.requested),
        format!("Host accepted: {}; hardware confirmed: {}; synthetic confirmed: {}; other confirmed: {}", row.status.host_accepted, row.status.hardware_confirmed, row.status.synthetic_confirmed, row.status.other_confirmed),
        format!("Failed: {}; cancelled: {}; missed slots: {}", row.status.failed, row.status.cancelled, row.status.missed_slots),
        format!("Timestamp: {}", row.status.timestamp_quality.as_deref().unwrap_or("unknown")),
    ];
    if let Err(error) = row.draft.validate() {
        lines.push(error.into());
    }
    if let Some(error) = &row.problem {
        lines.push(error.clone());
    }
    if let Some(error) = &row.status.error {
        lines.push(error.clone());
    }
    if let Some(problem) = start_problem(row, channels).filter(|_| removable(row)) {
        if !lines.contains(&problem) {
            lines.push(problem);
        }
    }
    if let Some(delta) = row.status.last_lateness_us {
        lines.push(format!("Host scheduler lateness: {delta} µs"));
    }
    lines.push(format!(
        "Maximum host lateness: {} µs; request jitter: {} µs",
        row.status.max_lateness_us, row.status.max_request_jitter_us
    ));
    if row.status.evidence_incomplete {
        lines.push("TX event evidence incomplete; counters may undercount".into());
    }
    if let Some(payload) = &row.status.effective_payload {
        lines.push(format!("Payload being sent: {payload}"));
    }
    lines.join("\n")
}

/// Selection bookkeeping and navigation are independent of configuration order.
impl GeneratorUi {
    /// A table text field. Typing keeps the raw text, so unfinished input is
    /// never reformatted or rejected. Valid input applies immediately while the
    /// row is idle and only on Enter or focus loss while it is being sent.
    fn edit_text(
        &mut self,
        ui: &mut egui::Ui,
        row: &MessageId,
        field: Field,
        value: &mut String,
        idle: bool,
        parse: impl Fn(&str) -> Option<String>,
    ) {
        let own = |edit: &TextEdit| edit.row == *row && edit.field == field;
        let mut text = self
            .editing
            .as_ref()
            .filter(|edit| own(edit))
            .map_or_else(|| value.clone(), |edit| edit.text.clone());
        let mut edit = egui::TextEdit::singleline(&mut text)
            .desired_width(ui.available_width().max(0.0))
            .char_limit(if field == Field::Name { 128 } else { 256 });
        if field != Field::Name {
            edit = edit.font(egui::TextStyle::Monospace);
        }
        let response = ui.add(edit);
        let parsed = parse(&text);
        if parsed.is_none() {
            ui.painter().rect_stroke(
                response.rect,
                0.0,
                egui::Stroke::new(1.0, StatusKind::Error.foreground(ui.visuals())),
                egui::StrokeKind::Inside,
            );
        }
        if response.changed() {
            self.editing = Some(TextEdit {
                row: row.clone(),
                field,
                text,
            });
            if let Some(parsed) = parsed.filter(|_| idle) {
                *value = parsed;
            }
        } else if self.editing.as_ref().is_some_and(own) && !response.has_focus() {
            self.editing = None;
            let cancelled = ui.input(|input| input.key_pressed(egui::Key::Escape));
            if response.lost_focus() && !cancelled {
                if let Some(parsed) = parsed {
                    *value = parsed;
                }
            }
        }
    }

    fn select(
        &mut self,
        id: MessageId,
        order: &[usize],
        rows: &[Message],
        modifiers: egui::Modifiers,
    ) {
        if modifiers.shift {
            let anchor = self.anchor.as_ref().unwrap_or(&id);
            let a = order.iter().position(|&i| &rows[i].id == anchor);
            let b = order.iter().position(|&i| rows[i].id == id);
            if let (Some(a), Some(b)) = (a, b) {
                if !modifiers.command {
                    self.selected.clear();
                }
                self.selected.extend(
                    order[a.min(b)..=a.max(b)]
                        .iter()
                        .map(|&i| rows[i].id.clone()),
                );
                return;
            }
        }
        if modifiers.command {
            if !self.selected.insert(id.clone()) {
                self.selected.remove(&id);
            }
        } else {
            self.selected.clear();
            self.selected.insert(id.clone());
        }
        self.anchor = Some(id);
    }

    fn header(&mut self, ui: &mut egui::Ui, sort: Sort, label: &'static str, width: f32) {
        cell(ui, label, width, |ui| {
            let text = if self.sort == sort {
                format!("{label} {}", if self.descending { "↓" } else { "↑" })
            } else {
                label.to_owned()
            };
            if components::button(ui, ButtonKind::Quiet, &text, true).clicked() {
                if self.sort == sort {
                    self.descending = !self.descending;
                } else {
                    self.sort = sort;
                    self.descending = false;
                }
            }
        });
    }

    /// Render a dockable view using the host's current theme and logical points.
    /// The injected signal editor draws one line per visible signal and may
    /// return a physical value. It must not perform I/O.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        view: View<'_>,
        mut signal_editor: impl FnMut(&mut egui::Ui, &Message, &Signal) -> Option<f64>,
    ) -> Vec<Action> {
        design_system::native_scope(ui, |ui| {
            ui.push_id(view.widget_key, |ui| {
                self.render(ui, &view, &mut signal_editor)
            })
            .inner
        })
        .inner
    }

    fn render(
        &mut self,
        ui: &mut egui::Ui,
        view: &View<'_>,
        signal_editor: &mut impl FnMut(&mut egui::Ui, &Message, &Signal) -> Option<f64>,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        let ids: BTreeSet<_> = view.rows.iter().map(|row| row.id.clone()).collect();
        self.selected.retain(|id| ids.contains(id));
        self.expanded.retain(|id| ids.contains(id));
        if let Some(before) = self.before_request.take() {
            self.expanded.extend(ids.difference(&before).cloned());
        }
        #[cfg(test)]
        self.test_controls.clear();
        let focus = self.toolbar(ui, view, &ids, &mut actions);
        let order = ordered(view.rows, self.sort, self.descending);
        let row_focus = self.table(ui, view, &order, signal_editor, &mut actions);
        if focus.iter().any(|id| ui.memory(|m| m.has_focus(*id))) || row_focus.is_some() {
            self.keyboard(ui, view, &order, row_focus.as_ref(), &mut actions);
        }
        // Never start from a stale pre-edit snapshot, including group starts.
        if actions.iter().any(|a| {
            matches!(
                a,
                Action::Edit(..) | Action::SignalValue(..) | Action::SetGroup(..)
            )
        }) {
            actions.retain(|a| !matches!(a, Action::Start(_)));
        }
        actions
    }

    fn selected_rows<'a>(&self, rows: &'a [Message]) -> Vec<&'a Message> {
        rows.iter()
            .filter(|row| self.selected.contains(&row.id))
            .collect()
    }

    /// Offers known groups by name and any other group by its number.
    fn request_picker(
        &mut self,
        ui: &mut egui::Ui,
        view: &View<'_>,
        ids: &BTreeSet<MessageId>,
        actions: &mut Vec<Action>,
    ) {
        let picker = egui::ComboBox::from_id_salt("request-picker")
            .selected_text("+ J1939 request")
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| {
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.request_filter)
                        .hint_text("Name, 65260 or 0xFEEC")
                        .char_limit(128),
                );
                #[cfg(test)]
                self.test_controls
                    .insert(("request".into(), "search"), search.rect);
                let _ = search;
                let mut chosen = None;
                let typed = parse_pgn(&self.request_filter);
                let filter = self.request_filter.trim().to_lowercase();
                let known = view.requests.iter().filter(|choice| {
                    typed == Some(choice.pgn) || choice.name.to_lowercase().contains(&filter)
                });
                for (index, choice) in known.take(100).enumerate() {
                    let label = format!("{} ({})", choice.name, pgn_text(choice.pgn));
                    ui.push_id(index, |ui| {
                        if ui.selectable_label(false, label).clicked() {
                            chosen = Some(choice.pgn);
                        }
                    });
                }
                if let Some(pgn) =
                    typed.filter(|pgn| !view.requests.iter().any(|choice| choice.pgn == *pgn))
                {
                    let clears = pgn.request_effect() == RequestEffect::ClearsFaults;
                    let label = if clears {
                        format!("PGN {} clears faults", pgn_text(pgn))
                    } else {
                        format!("Unknown message ({})", pgn_text(pgn))
                    };
                    let typed = ui
                        .add_enabled(!clears, egui::Button::selectable(false, label))
                        .on_disabled_hover_text(
                            "The generator does not send requests that clear faults",
                        );
                    #[cfg(test)]
                    self.test_controls
                        .insert(("request".into(), "typed"), typed.rect);
                    if typed.clicked() {
                        chosen = Some(pgn);
                    }
                }
                if let Some(pgn) = chosen {
                    actions.push(Action::AddRequest(pgn));
                    self.before_request = Some(ids.clone());
                    ui.close();
                }
            });
        #[cfg(test)]
        self.test_controls
            .insert(("request".into(), "picker"), picker.response.rect);
        let _ = picker;
    }

    fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        view: &View<'_>,
        ids: &BTreeSet<MessageId>,
        actions: &mut Vec<Action>,
    ) -> Vec<egui::Id> {
        let selected = self.selected_rows(view.rows);
        let keys: Vec<_> = selected.iter().map(|row| row.id.clone()).collect();
        let enabled: Vec<_> = selected.iter().filter(|row| row.draft.enabled).collect();
        let capacity = MAX_ROWS.saturating_sub(view.rows.len());
        let can_start = !enabled.is_empty()
            && enabled.len() <= MAX_GROUP_START
            && enabled.iter().all(|row| startable(row, view.channels));
        let can_delete = !selected.is_empty() && selected.iter().all(|row| removable(row));
        let can_duplicate = !selected.is_empty() && selected.len() <= capacity;
        let mut focus_ids = Vec::new();
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            if components::button(ui, ButtonKind::Primary, "+ Frame", capacity > 0).clicked() {
                actions.push(Action::AddManual);
            }
            ui.add_enabled_ui(capacity > 0, |ui| {
                egui::ComboBox::from_id_salt("dbc-picker")
                    .selected_text("+ DBC message")
                    // A click into the search field must not close the list.
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show_ui(ui, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.dbc_filter)
                                .hint_text("Find message")
                                .char_limit(128),
                        );
                        let filter = self.dbc_filter.to_lowercase();
                        for choice in view
                            .dbc
                            .iter()
                            .filter(|c| c.label.to_lowercase().contains(&filter))
                            .take(100)
                        {
                            if ui.selectable_label(false, &choice.label).clicked() {
                                actions.push(Action::AddDbc(choice.key.clone()));
                                ui.close();
                            }
                        }
                    });
            });
            ui.add_enabled_ui(capacity > 0, |ui| {
                self.request_picker(ui, view, ids, actions);
            });
            if components::button(ui, ButtonKind::Primary, "Start selected", can_start)
                .on_disabled_hover_text(
                    "Select up to 32 idle frames with Use ticked on a ready channel",
                )
                .clicked()
            {
                actions.push(Action::Start(
                    enabled.iter().map(|row| row.id.clone()).collect(),
                ));
            }
            let changed: Vec<_> = selected.iter().filter(|row| acceptable(row)).collect();
            if !changed.is_empty()
                && components::button(ui, ButtonKind::Secondary, "Accept DBC selected", true)
                    .on_hover_text(ACCEPT_HINT)
                    .clicked()
            {
                actions.push(Action::AcceptDbc(
                    changed.iter().map(|row| row.id.clone()).collect(),
                ));
            }
            let sending = selected
                .iter()
                .any(|row| row.status.active || row.status.pending);
            if components::stop_button(ui, "Stop selected", sending, !keys.is_empty()).clicked() {
                actions.push(Action::Stop(keys.clone()));
            }
            if components::button(ui, ButtonKind::Secondary, "Duplicate", can_duplicate).clicked() {
                actions.push(Action::Duplicate(keys.clone()));
            }
            if components::button(ui, ButtonKind::Secondary, "Delete", can_delete).clicked() {
                actions.push(Action::Delete(keys.clone()));
            }
            if components::button(ui, ButtonKind::Secondary, "Copy", !keys.is_empty()).clicked() {
                actions.push(Action::Copy(keys.clone()));
            }
            let paste = components::button(ui, ButtonKind::Secondary, "Paste", capacity > 0)
                .on_hover_text("Paste portable message definitions");
            if paste.clicked() {
                paste.request_focus();
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
            focus_ids.push(paste.id);
            let select_all = ui.add(icon_button(ToolbarIcon::Apply, "Select all"));
            if select_all.clicked() {
                self.selected.clone_from(ids);
            }
            focus_ids.push(select_all.id);
            ui.label(format!(
                "{} / {} selected",
                self.selected.len(),
                view.rows.len()
            ));
        });
        ui.horizontal_wrapped(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(125.0, row_height(ui)),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_width(125.0);
                    group_picker(ui, &mut self.group, view.groups);
                },
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.new_group)
                    .hint_text("New group")
                    .desired_width(120.0)
                    .char_limit(128),
            );
            if ui
                .add_enabled(
                    !self.new_group.trim().is_empty() && view.groups.len() < MAX_ROWS,
                    icon_button(ToolbarIcon::Add, "+ Group"),
                )
                .clicked()
            {
                actions.push(Action::CreateGroup(std::mem::take(&mut self.new_group)));
            }
            if ui
                .add_enabled(
                    !keys.is_empty(),
                    icon_button(ToolbarIcon::Tree, "Assign group"),
                )
                .clicked()
            {
                actions.push(Action::SetGroup(keys, self.group.clone()));
            }
            if ui
                .add(icon_button(ToolbarIcon::Apply, "Select group"))
                .clicked()
            {
                self.selected = view
                    .rows
                    .iter()
                    .filter(|row| row.draft.group == self.group)
                    .map(|row| row.id.clone())
                    .collect();
            }
            if ui
                .add(icon_button(ToolbarIcon::Close, "Clear selection"))
                .clicked()
            {
                self.selected.clear();
            }
            if ui
                .add(icon_button(ToolbarIcon::Reset, "Original order"))
                .clicked()
            {
                self.sort = Sort::Original;
                self.descending = false;
            }
        });
        if let Some(notice) = &self.notice {
            components::status(ui, StatusKind::Warning, notice);
        }
        focus_ids
    }

    fn table(
        &mut self,
        ui: &mut egui::Ui,
        view: &View<'_>,
        order: &[usize],
        signal_editor: &mut impl FnMut(&mut egui::Ui, &Message, &Signal) -> Option<f64>,
        actions: &mut Vec<Action>,
    ) -> Option<MessageId> {
        let mut focus_ids = Vec::new();
        egui::ScrollArea::horizontal()
            .id_salt("columns")
            .show(ui, |ui| {
                ui.set_min_width(COLUMN_WIDTH + 16.0 * cell_gap());
                ui.spacing_mut().item_spacing.x = cell_gap();
                ui.horizontal(|ui| {
                    cell(ui, "select", SELECT, |ui| {
                        components::table_header(ui, "Sel")
                    });
                    cell(ui, "expand", EXPAND, |ui| components::table_header(ui, "+"));
                    self.header(ui, Sort::Name, "Name", NAME);
                    cell(ui, "actions", COMMAND, |ui| {
                        components::table_header(ui, "TX actions")
                    });
                    cell(ui, "status", STATUS, |ui| {
                        components::table_header(ui, "Status / TX")
                    });
                    self.header(ui, Sort::Group, "Group", GROUP);
                    cell(ui, "use", USE, |ui| components::table_header(ui, "Use"));
                    self.header(ui, Sort::Channel, "Channel", CHANNEL);
                    self.header(ui, Sort::Id, "CAN ID", CAN_ID);
                    cell(ui, "flags", FLAGS, |ui| {
                        components::table_header(ui, "Frame / flags")
                    });
                    cell(ui, "dlc", DLC, |ui| components::table_header(ui, "DLC"));
                    cell(ui, "payload", PAYLOAD, |ui| {
                        components::table_header(ui, "Payload (hex)")
                    });
                    self.header(ui, Sort::Cycle, "Cycle ms", CYCLE);
                    cell(ui, "delay", DELAY, |ui| {
                        components::table_header(ui, "Delay ms")
                    });
                    cell(ui, "count", COUNT, |ui| {
                        components::table_header(ui, "Count")
                    });
                    cell(ui, "mode", MODE, |ui| components::table_header(ui, "Mode"));
                });
                // Prefix index: one entry per message, not one per signal.
                let mut ends = Vec::with_capacity(order.len());
                let mut total = 0usize;
                for &index in order {
                    total = total.saturating_add(1);
                    if self.expanded.contains(&view.rows[index].id) {
                        total = total.saturating_add(detail_lines(&view.rows[index]));
                    }
                    ends.push(total);
                }
                let height = row_height(ui);
                let mut scroll = egui::ScrollArea::vertical().id_salt("messages");
                if let Some(position) = self
                    .focus_next
                    .as_ref()
                    .and_then(|target| order.iter().position(|&i| &view.rows[i].id == target))
                {
                    let line = if position == 0 { 0 } else { ends[position - 1] };
                    scroll = scroll.vertical_scroll_offset(
                        line as f32 * (height + ui.spacing().item_spacing.y),
                    );
                }
                scroll.show_rows(ui, height, total, |ui, visible| {
                    for line in visible {
                        let position = ends.partition_point(|&end| end <= line);
                        let start = if position == 0 { 0 } else { ends[position - 1] };
                        let signal = (line - start).checked_sub(1);
                        let row = &view.rows[order[position]];
                        ui.push_id(&row.id, |ui| {
                            if let (Some(index), Some(request)) = (signal, row.draft.request) {
                                self.request_row(ui, view, row, request, index, actions);
                            } else if let Some(index) = signal {
                                let signal = &row.signals[index];
                                ui.push_id(&signal.name, |ui| {
                                    self.signal_row(ui, row, signal, signal_editor, actions);
                                });
                            } else {
                                let response = self.message_row(ui, view, row, order, actions);
                                focus_ids.push((row.id.clone(), response.id));
                            }
                        });
                    }
                });
            });
        let focused = ui.memory(|m| m.focused());
        focus_ids
            .into_iter()
            .find_map(|(id, focus)| (Some(focus) == focused).then_some(id))
    }

    /// One line of an expanded J1939 request.
    fn request_row(
        &mut self,
        ui: &mut egui::Ui,
        view: &View<'_>,
        row: &Message,
        request: Request,
        line: usize,
        actions: &mut Vec<Action>,
    ) {
        let idle = removable(row);
        let mut edited = request;
        ui.push_id(line, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(SELECT + EXPAND + 2.0 * cell_gap());
                let label = [
                    "Requested message",
                    "Source address",
                    "Destination",
                    "Priority",
                ];
                cell(ui, "request-label", 150.0, |ui| ui.label(label[line]));
                cell(ui, "request-value", 110.0, |ui| {
                    ui.add_enabled_ui(idle, |ui| match line {
                        0 => {
                            let mut text = pgn_text(request.pgn);
                            let field = Field::RequestedPgn;
                            self.edit_text(ui, &row.id, field, &mut text, idle, |text| {
                                parse_pgn(text).map(pgn_text)
                            });
                            edited.pgn = parse_pgn(&text).unwrap_or(request.pgn);
                        }
                        1 => {
                            let mut text = address_text(request.source);
                            self.edit_text(ui, &row.id, Field::Source, &mut text, idle, |text| {
                                let source = parse_address(text)?;
                                let changed = Request { source, ..request };
                                changed.validate().is_ok().then(|| address_text(source))
                            });
                            edited.source = parse_address(&text).unwrap_or(request.source);
                        }
                        2 if request.destination == GLOBAL_ADDRESS => {
                            ui.label(address_text(GLOBAL_ADDRESS));
                        }
                        2 => {
                            let mut text = address_text(request.destination);
                            let field = Field::Destination;
                            self.edit_text(ui, &row.id, field, &mut text, idle, |text| {
                                let destination = parse_address(text)?;
                                let changed = Request {
                                    destination,
                                    ..request
                                };
                                changed
                                    .validate()
                                    .is_ok()
                                    .then(|| address_text(destination))
                            });
                            edited.destination =
                                parse_address(&text).unwrap_or(request.destination);
                        }
                        _ => {
                            ui.add(egui::DragValue::new(&mut edited.priority).range(0..=7));
                        }
                    })
                    .response
                    .on_hover_text(if line < 3 {
                        NUMBER_HINT
                    } else {
                        "0 is the highest priority, 6 is usual"
                    });
                });
                cell(ui, "request-note", 480.0, |ui| match line {
                    0 => {
                        let name = view
                            .requests
                            .iter()
                            .find(|choice| choice.pgn == request.pgn)
                            .map(|choice| choice.name.as_str())
                            .or(request.pgn.standard_name());
                        let note = match (name, request.pgn.request_effect()) {
                            (Some(name), RequestEffect::Unknown) => {
                                format!("{name} · One-shot only, not known to be read-only")
                            }
                            (None, RequestEffect::Unknown) => {
                                "Unknown message · One-shot only, not known to be read-only".into()
                            }
                            (name, _) => name.unwrap_or_default().to_owned(),
                        };
                        ui.label(note);
                    }
                    1 => {
                        ui.label("Address of CANexus. It must not belong to an ECU on this bus.");
                    }
                    2 => {
                        ui.add_enabled_ui(idle, |ui| {
                            let mut all = request.destination == GLOBAL_ADDRESS;
                            if components::checkbox(ui, &mut all, "All ECUs").changed() {
                                edited.destination = match (all, request.source) {
                                    (true, _) => GLOBAL_ADDRESS,
                                    (false, 0) => 1,
                                    (false, _) => 0,
                                };
                            }
                        });
                    }
                    _ => {}
                });
            });
        });
        if edited != request {
            let mut draft = row.draft.clone();
            // Repeating is only for groups known to be plain information.
            if edited.pgn.request_effect() != RequestEffect::ReadOnly {
                draft.mode = Mode::OneShot;
            }
            draft.request = Some(edited);
            actions.push(Action::Edit(row.id.clone(), draft));
        }
    }

    fn signal_row(
        &self,
        ui: &mut egui::Ui,
        row: &Message,
        signal: &Signal,
        editor: &mut impl FnMut(&mut egui::Ui, &Message, &Signal) -> Option<f64>,
        actions: &mut Vec<Action>,
    ) {
        ui.horizontal(|ui| {
            ui.add_space(SELECT + EXPAND + 2.0 * cell_gap());
            cell(ui, "signal-name", 210.0, |ui| ui.label(&signal.name));
            cell(ui, "signal-editor", 550.0, |ui| {
                let value = ui
                    .add_enabled_ui(signal.editable, |ui| editor(ui, row, signal))
                    .inner;
                if let Some(value) =
                    value.filter(|v| v.is_finite() && *v != signal.value && signal.editable)
                {
                    actions.push(Action::SignalValue(
                        row.id.clone(),
                        signal.name.clone(),
                        value,
                    ));
                }
                ui.label(&signal.unit);
            });
        });
    }

    fn message_row(
        &mut self,
        ui: &mut egui::Ui,
        view: &View<'_>,
        row: &Message,
        order: &[usize],
        actions: &mut Vec<Action>,
    ) -> egui::Response {
        let mut draft = row.draft.clone();
        let idle = removable(row);
        let response = ui
            .horizontal(|ui| {
                let response = cell(ui, "select", SELECT, |ui| {
                    let mut selected = self.selected.contains(&row.id);
                    let response = components::checkbox(ui, &mut selected, "");
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::Role::CheckBox,
                            true,
                            selected,
                            format!("Select {}", row.draft.name),
                        )
                    });
                    response.on_hover_text("Select message (Shift selects a range)")
                });
                #[cfg(test)]
                self.test_controls
                    .insert((row.id.clone(), "select"), response.rect);
                if self.focus_next.as_ref() == Some(&row.id) {
                    response.request_focus();
                    self.focus_next = None;
                }
                if response.clicked() {
                    // A checkbox toggles its own row; Shift extends to a range.
                    let mut modifiers = ui.input(|i| i.modifiers);
                    modifiers.command |= !modifiers.shift;
                    self.select(row.id.clone(), order, view.rows, modifiers);
                }
                response.context_menu(|ui| {
                    if ui
                        .add(icon_button(ToolbarIcon::Apply, "Select message group"))
                        .clicked()
                    {
                        self.selected = view
                            .rows
                            .iter()
                            .filter(|r| r.draft.group == row.draft.group)
                            .map(|r| r.id.clone())
                            .collect();
                        ui.close();
                    }
                    if ui
                        .add(icon_button(ToolbarIcon::Copy, "Copy message"))
                        .clicked()
                    {
                        actions.push(Action::Copy(vec![row.id.clone()]));
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            view.rows.len() < MAX_ROWS,
                            icon_button(ToolbarIcon::Copy, "Duplicate"),
                        )
                        .clicked()
                    {
                        actions.push(Action::Duplicate(vec![row.id.clone()]));
                        ui.close();
                    }
                    if ui
                        .add_enabled(idle, icon_button(ToolbarIcon::Delete, "Delete"))
                        .clicked()
                    {
                        actions.push(Action::Delete(vec![row.id.clone()]));
                        ui.close();
                    }
                });
                cell(ui, "expand", EXPAND, |ui| {
                    let expanded = self.expanded.contains(&row.id);
                    let symbol = if expanded { "−" } else { "+" };
                    let toggle = ui
                        .add_enabled(detail_lines(row) > 0, egui::Button::new(symbol))
                        .on_hover_text("Expand or collapse DBC signals or request settings");
                    #[cfg(test)]
                    self.test_controls
                        .insert((row.id.clone(), "expand"), toggle.rect);
                    if toggle.clicked() && !self.expanded.insert(row.id.clone()) {
                        self.expanded.remove(&row.id);
                    }
                });
                cell(ui, "name", NAME, |ui| {
                    self.edit_text(ui, &row.id, Field::Name, &mut draft.name, idle, |text| {
                        (!text.trim().is_empty()).then(|| text.to_owned())
                    });
                });
                cell(ui, "actions", COMMAND, |ui| {
                    let start = components::button(
                        ui,
                        ButtonKind::Primary,
                        "Start",
                        startable(row, view.channels),
                    );
                    let start = match start_problem(row, view.channels) {
                        Some(problem) => start.on_disabled_hover_text(problem),
                        None => start,
                    };
                    if start.clicked() {
                        actions.push(Action::Start(vec![row.id.clone()]));
                    }
                    if acceptable(row) {
                        // In the place of Stop: a double click must not reach
                        // Start, which is available right afterwards.
                        let accept = components::button(ui, ButtonKind::Secondary, "Accept", true)
                            .on_hover_text(ACCEPT_HINT);
                        #[cfg(test)]
                        self.test_controls.extend(
                            [("accept", accept.rect), ("start", start.rect)]
                                .map(|(control, rect)| ((row.id.clone(), control), rect)),
                        );
                        if accept.clicked() {
                            actions.push(Action::AcceptDbc(vec![row.id.clone()]));
                        }
                        return;
                    }
                    let stop = components::stop_button(ui, "Stop", !idle, !idle);
                    if stop.clicked() {
                        actions.push(Action::Stop(vec![row.id.clone()]));
                    }
                    #[cfg(test)]
                    {
                        self.test_controls
                            .insert((row.id.clone(), "start"), start.rect);
                        self.test_controls
                            .insert((row.id.clone(), "stop"), stop.rect);
                    }
                });
                cell(ui, "status", STATUS, |ui| {
                    let mut label = status_text(row, view.channels);
                    // The reason itself, not only that there is one.
                    if let Some(error) = row.status.error.as_ref().or(row.problem.as_ref()) {
                        if !row.status.active && !row.status.pending {
                            label.clone_from(error);
                        }
                    }
                    if row.status.effective_payload.is_some() {
                        label.push_str(" · sends other values");
                    }
                    label.push_str(&format!(
                        " · {}/{}",
                        row.status.confirmed(),
                        row.status.requested
                    ));
                    if row.status.evidence_incomplete {
                        label.push_str(" · incomplete");
                    }
                    if let Some(delta) = row.status.last_lateness_us {
                        label.push_str(&format!(" · {delta} µs late"));
                    }
                    let detail = status_detail(row, view.channels);
                    let kind = if row.problem.is_some()
                        || row.status.error.is_some()
                        || draft.validate().is_err()
                    {
                        StatusKind::Error
                    } else if row.status.pending || row.status.evidence_incomplete {
                        StatusKind::Warning
                    } else if row.status.active {
                        StatusKind::Success
                    } else {
                        StatusKind::Neutral
                    };
                    let color = kind.foreground(ui.visuals());
                    ui.add(egui::Label::new(egui::RichText::new(label).color(color)).truncate())
                        .on_hover_text(detail);
                });
                cell(ui, "group", GROUP, |ui| {
                    group_picker(ui, &mut draft.group, view.groups)
                });
                cell(ui, "use", USE, |ui| {
                    components::checkbox(ui, &mut draft.enabled, "Use").on_hover_text(
                        "Allow sending this frame. Nothing is sent before Start; \
                         clearing it stops a running frame.",
                    );
                });
                cell(ui, "channel", CHANNEL, |ui| {
                    ui.add_enabled_ui(idle, |ui| {
                        let label = view
                            .channels
                            .iter()
                            .find(|c| c.key == draft.channel)
                            .map_or(draft.channel.as_str(), |c| c.label.as_str());
                        egui::ComboBox::from_id_salt("channel")
                            .width(ui.available_width())
                            .selected_text(label)
                            .show_ui(ui, |ui| {
                                for channel in view.channels {
                                    ui.selectable_value(
                                        &mut draft.channel,
                                        channel.key.clone(),
                                        &channel.label,
                                    );
                                }
                            });
                    });
                });
                cell(ui, "can-id", CAN_ID, |ui| {
                    ui.add_enabled_ui(idle && !draft.is_derived(), |ui| {
                        let extended = draft.extended;
                        self.edit_text(
                            ui,
                            &row.id,
                            Field::CanId,
                            &mut draft.can_id,
                            idle,
                            |text| {
                                let id = parse_can_id(text)?;
                                let valid = if extended {
                                    CanId::extended(id).is_some()
                                } else {
                                    u16::try_from(id).ok().and_then(CanId::standard).is_some()
                                };
                                valid.then(|| format!("0x{id:X}"))
                            },
                        );
                    });
                });
                cell(ui, "flags", FLAGS, |ui| {
                    ui.add_enabled_ui(idle && draft.request.is_none(), |ui| {
                        ui.add_enabled(
                            draft.dbc.is_none(),
                            egui::Checkbox::new(&mut draft.extended, "Ext"),
                        );
                        if ui.checkbox(&mut draft.fd, "FD").changed() && !draft.fd {
                            draft.brs = false;
                            if draft.dbc.is_none() {
                                draft.resize_payload();
                            }
                        }
                        ui.add_enabled(draft.fd, egui::Checkbox::new(&mut draft.brs, "BRS"));
                    });
                });
                cell(ui, "dlc", DLC, |ui| {
                    let limit = if draft.fd { 15 } else { 8 };
                    let changed = ui
                        .add_enabled(
                            idle && !draft.is_derived(),
                            egui::DragValue::new(&mut draft.dlc)
                                .range(0..=limit)
                                .clamp_existing_to_range(false),
                        )
                        .changed();
                    if changed {
                        draft.resize_payload();
                    }
                });
                cell(ui, "payload", PAYLOAD, |ui| {
                    ui.add_enabled_ui(!draft.is_derived(), |ui| {
                        let (fd, dlc) = (draft.fd, draft.dlc);
                        self.edit_text(
                            ui,
                            &row.id,
                            Field::Payload,
                            &mut draft.payload,
                            idle,
                            |text| {
                                let text = normalize_payload(text)?;
                                let length = dlc_for(text.split_ascii_whitespace().count(), fd)?;
                                // A running frame keeps its length.
                                (idle || length == dlc).then_some(text)
                            },
                        );
                        if draft.payload != row.draft.payload {
                            let bytes = draft.payload.split_ascii_whitespace().count();
                            draft.dlc = dlc_for(bytes, draft.fd).unwrap_or(draft.dlc);
                        }
                    });
                });
                cell(ui, "cycle", CYCLE, |ui| {
                    ui.add_enabled(
                        idle,
                        egui::DragValue::new(&mut draft.cycle_ms)
                            .range(1..=3_600_000)
                            .clamp_existing_to_range(false),
                    );
                });
                let cyclic = draft.mode == Mode::Cyclic;
                cell(ui, "delay", DELAY, |ui| {
                    ui.add_enabled(
                        idle && cyclic,
                        egui::DragValue::new(&mut draft.delay_ms)
                            .range(0..=3_600_000)
                            .clamp_existing_to_range(false),
                    )
                    .on_hover_text("Wait between Start and the first cyclic frame")
                    .on_disabled_hover_text(CYCLIC_ONLY);
                });
                cell(ui, "count", COUNT, |ui| {
                    ui.add_enabled(
                        idle && cyclic,
                        egui::DragValue::new(&mut draft.repetitions).custom_formatter(
                            |value, _| match value {
                                0.0 => "unlimited".into(),
                                value => value.to_string(),
                            },
                        ),
                    )
                    .on_hover_text("Number of cyclic frames; 0 sends until stopped")
                    .on_disabled_hover_text(CYCLIC_ONLY);
                });
                cell(ui, "mode", MODE, |ui| {
                    ui.add_enabled_ui(idle && draft.mode != Mode::Waveform, |ui| {
                        egui::ComboBox::from_id_salt("mode")
                            .width(ui.available_width())
                            .selected_text(draft.mode.label())
                            .show_ui(ui, |ui| {
                                let modes: &[Mode] = match draft.request {
                                    None => &[Mode::OneShot, Mode::Cyclic, Mode::OnChange],
                                    Some(request)
                                        if request.pgn.request_effect()
                                            == RequestEffect::ReadOnly =>
                                    {
                                        &[Mode::OneShot, Mode::Cyclic]
                                    }
                                    Some(_) => &[Mode::OneShot],
                                };
                                for &mode in modes {
                                    ui.selectable_value(&mut draft.mode, mode, mode.label());
                                }
                            });
                    });
                });
                response
            })
            .inner;
        if draft != row.draft {
            actions.push(Action::Edit(row.id.clone(), draft));
        }
        response
    }

    fn keyboard(
        &mut self,
        ui: &egui::Ui,
        view: &View<'_>,
        order: &[usize],
        row_focus: Option<&MessageId>,
        actions: &mut Vec<Action>,
    ) {
        for event in ui.input(|i| i.events.clone()) {
            match event {
                egui::Event::Copy => {
                    let keys: Vec<_> = self.selected.iter().cloned().collect();
                    if !keys.is_empty() {
                        actions.push(Action::Copy(keys));
                    }
                }
                egui::Event::Paste(text) => {
                    match paste_intent(text, MAX_ROWS.saturating_sub(view.rows.len())) {
                        Ok(action) => {
                            self.notice = None;
                            actions.push(action);
                        }
                        Err(error) => self.notice = Some(error.into()),
                    }
                }
                egui::Event::Key {
                    key: egui::Key::Delete,
                    pressed: true,
                    repeat: false,
                    ..
                } => {
                    let rows = self.selected_rows(view.rows);
                    if !rows.is_empty() && rows.iter().all(|row| removable(row)) {
                        actions.push(Action::Delete(
                            rows.iter().map(|row| row.id.clone()).collect(),
                        ));
                    }
                }
                egui::Event::Key {
                    key: egui::Key::A,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.command => {
                    self.selected = view.rows.iter().map(|row| row.id.clone()).collect();
                }
                egui::Event::Key {
                    key: key @ (egui::Key::ArrowUp | egui::Key::ArrowDown),
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if let Some(position) =
                        row_focus.and_then(|id| order.iter().position(|&i| &view.rows[i].id == id))
                    {
                        let next = if key == egui::Key::ArrowUp {
                            position.checked_sub(1)
                        } else {
                            position.checked_add(1).filter(|&p| p < order.len())
                        };
                        if let Some(next) = next {
                            let id = view.rows[order[next]].id.clone();
                            self.select(id.clone(), order, view.rows, modifiers);
                            self.focus_next = Some(id);
                            ui.ctx().request_repaint();
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_validation_checks_width_dlc_and_brs() {
        let mut row = Draft::default();
        assert!(row.validate().is_ok());
        row.can_id = "800".into();
        assert!(row.validate().is_err());
        row.extended = true;
        assert!(row.validate().is_ok());
        row.brs = true;
        assert!(row.validate().is_err());
        row.fd = true;
        row.dlc = 9;
        assert!(row.validate().is_err());
        row.payload = ["FF"; 12].join(" ");
        assert!(row.validate().is_ok());
    }

    #[test]
    fn clipboard_is_bounded_and_delegates_to_portable_codec() {
        let text = "portable configuration".to_owned();
        assert_eq!(paste_intent(text.clone(), 1), Ok(Action::Paste(text)));
        assert!(paste_intent("definition".into(), 0).is_err());
        assert!(paste_intent("x".repeat(MAX_CLIPBOARD_BYTES + 1), 1).is_err());
        assert!(paste_intent(String::new(), 1).is_err());
    }

    #[test]
    fn selection_is_independent_and_survives_sorting() {
        let rows: Vec<_> = (1..=3)
            .map(|id| Message {
                id: id.to_string(),
                draft: Draft {
                    name: format!("Row {}", 4 - id),
                    ..Draft::default()
                },
                signals: Vec::new(),
                problem: None,
                dbc_changed: false,
                status: Status::default(),
            })
            .collect();
        let mut first = GeneratorUi::default();
        let second = GeneratorUi::default();
        let order = ordered(&rows, Sort::Name, false);
        assert_eq!(order, vec![2, 1, 0]);
        first.select("3".into(), &order, &rows, egui::Modifiers::NONE);
        first.select("1".into(), &order, &rows, egui::Modifiers::SHIFT);
        assert_eq!(
            first.selected,
            BTreeSet::from(["1".into(), "2".into(), "3".into()])
        );
        assert!(second.selected.is_empty());
    }

    fn fixture() -> (Vec<Message>, Vec<Channel>) {
        (
            vec![Message {
                id: "frame".into(),
                draft: Draft {
                    channel: "can".into(),
                    ..Draft::default()
                },
                signals: Vec::new(),
                problem: None,
                dbc_changed: false,
                status: Status::default(),
            }],
            vec![Channel {
                key: "can".into(),
                label: "CAN".into(),
                problem: None,
            }],
        )
    }

    fn frame(
        context: &egui::Context,
        state: &mut GeneratorUi,
        rows: &[Message],
        channels: &[Channel],
        width: f32,
        events: Vec<egui::Event>,
    ) -> Vec<Action> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        let mut output = context.run_ui(input, |ui| {
            actions = state.show(
                ui,
                View {
                    widget_key: "widget",
                    rows,
                    channels,
                    groups: &[],
                    dbc: &[],
                    requests: &[],
                },
                |_, _, _| None,
            );
        });
        output.textures_delta.clear();
        actions
    }

    #[test]
    fn layout_is_stable_across_status_updates_and_invalid_drafts_are_inert() {
        for width in [340.0, 1440.0] {
            let context = egui::Context::default();
            let mut state = GeneratorUi::default();
            let (mut rows, channels) = fixture();
            assert!(frame(&context, &mut state, &rows, &channels, width, Vec::new()).is_empty());
            assert!(frame(&context, &mut state, &rows, &channels, width, Vec::new()).is_empty());
            let controls = state.test_controls.clone();
            assert!(controls.contains_key(&("frame".into(), "start")));
            rows[0].status.hardware_confirmed = 100_000;
            rows[0].status.requested = 100_001;
            rows[0].status.last_lateness_us = Some(999);
            rows[0].status.error = Some("Long driver error message".repeat(12));
            rows[0].draft.brs = true;
            rows[0].draft.dlc = 255;
            rows[0].draft.cycle_ms = 0;
            assert!(frame(&context, &mut state, &rows, &channels, width, Vec::new()).is_empty());
            assert_eq!(state.test_controls, controls);
        }
    }

    #[test]
    fn a_changed_dbc_offers_accept_instead_of_start_on_an_idle_row() {
        let context = egui::Context::default();
        let (mut rows, channels) = fixture();
        rows[0].problem = Some("changed".into());
        rows[0].dbc_changed = true;
        for active in [false, true] {
            let mut state = GeneratorUi::default();
            rows[0].status.active = active;
            for _ in 0..2 {
                frame(&context, &mut state, &rows, &channels, 1440.0, Vec::new());
            }
            let has = |state: &GeneratorUi, control| {
                state.test_controls.contains_key(&("frame".into(), control))
            };
            assert_eq!(has(&state, "accept"), !active);
            assert_eq!(has(&state, "stop"), active);
            if active {
                continue;
            }
            let accept = state.test_controls[&("frame".into(), "accept")];
            let start = state.test_controls[&("frame".into(), "start")];
            assert!(start.right() <= accept.left(), "{start:?} {accept:?}");
            let pos = accept.center();
            let click = |pressed| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]
            };
            frame(&context, &mut state, &rows, &channels, 1440.0, click(true));
            assert_eq!(
                frame(&context, &mut state, &rows, &channels, 1440.0, click(false)),
                vec![Action::AcceptDbc(vec!["frame".into()])]
            );
        }
    }

    #[test]
    fn clicking_start_and_stop_emits_only_the_scoped_row_intent() {
        let context = egui::Context::default();
        let mut state = GeneratorUi::default();
        let (mut rows, channels) = fixture();
        let width = 1440.0;
        for _ in 0..2 {
            assert!(frame(&context, &mut state, &rows, &channels, width, Vec::new()).is_empty());
        }
        let click = |position: egui::Pos2, pressed: bool| {
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let start = state.test_controls[&("frame".into(), "start")].center();
        assert!(frame(
            &context,
            &mut state,
            &rows,
            &channels,
            width,
            click(start, true)
        )
        .is_empty());
        assert_eq!(
            frame(
                &context,
                &mut state,
                &rows,
                &channels,
                width,
                click(start, false)
            ),
            vec![Action::Start(vec!["frame".into()])]
        );
        rows[0].status.active = true;
        assert!(frame(&context, &mut state, &rows, &channels, width, Vec::new()).is_empty());
        let stop = state.test_controls[&("frame".into(), "stop")].center();
        assert!(frame(
            &context,
            &mut state,
            &rows,
            &channels,
            width,
            click(stop, true)
        )
        .is_empty());
        assert_eq!(
            frame(
                &context,
                &mut state,
                &rows,
                &channels,
                width,
                click(stop, false)
            ),
            vec![Action::Stop(vec!["frame".into()])]
        );
    }

    /// Focuses a field, types text at its end and returns the emitted edits
    /// while `rows` follows them as the host does.
    fn type_text(field: Field, active: bool, text: &str, confirm: bool) -> Vec<Draft> {
        let context = egui::Context::default();
        let mut drafts = Vec::new();
        let mut state = GeneratorUi::default();
        let (mut rows, _) = fixture();
        rows[0].status.active = active;
        let mut events: Vec<Vec<egui::Event>> = vec![Vec::new(), Vec::new()];
        events.extend(text.chars().map(|c| vec![egui::Event::Text(c.into())]));
        if confirm {
            let key = |pressed| egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            events.push(vec![key(true), key(false)]);
            events.push(Vec::new());
        }
        for (index, events) in events.into_iter().enumerate() {
            let mut output = context.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let mut draft = rows[0].draft.clone();
                    let value = match field {
                        Field::Name => &mut draft.name,
                        Field::CanId => &mut draft.can_id,
                        _ => &mut draft.payload,
                    };
                    let id = ui.next_auto_id();
                    state.edit_text(ui, &rows[0].id, field, value, !active, normalize_payload);
                    if index == 0 {
                        ui.memory_mut(|memory| memory.request_focus(id));
                    }
                    if draft != rows[0].draft {
                        rows[0].draft = draft.clone();
                        drafts.push(draft);
                    }
                },
            );
            output.textures_delta.clear();
        }
        drafts
    }

    #[test]
    fn payload_bytes_can_be_typed_without_being_reformatted() {
        let idle = type_text(Field::Payload, false, " a1 B2", false);
        assert_eq!(
            idle.last().map(|draft| draft.payload.as_str()),
            Some("00 00 A1 B2")
        );
        // A frame on the bus never carries half-typed values.
        assert!(type_text(Field::Payload, true, " a1", false).is_empty());
        let sent = type_text(Field::Payload, true, " a1", true);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].payload, "00 00 A1");
        // Unfinished input is discarded, not sent.
        assert!(type_text(Field::Payload, true, " a", true).is_empty());
    }

    #[test]
    fn dlc_and_payload_follow_each_other() {
        let mut draft = Draft {
            dlc: 4,
            ..Draft::default()
        };
        draft.resize_payload();
        assert_eq!(draft.payload, "00 00 00 00");
        assert!(draft.validate().is_ok());
        draft.fd = true;
        draft.dlc = 9;
        draft.resize_payload();
        assert_eq!(draft.payload.split(' ').count(), 12);
        draft.fd = false;
        draft.resize_payload();
        assert_eq!((draft.dlc, draft.payload.split(' ').count()), (8, 8));
        assert_eq!(dlc_for(12, true), Some(9));
        assert_eq!(dlc_for(12, false), None);
        assert_eq!(normalize_payload("0a1B"), Some("0A 1B".into()));
        assert_eq!(normalize_payload("0a1"), None);
    }

    #[test]
    fn a_blocked_start_names_the_reason() {
        let (mut rows, mut channels) = fixture();
        rows[0].draft.enabled = false;
        assert_eq!(status_text(&rows[0], &channels), "Off");
        assert!(start_problem(&rows[0], &channels).is_some_and(|text| text.contains("Use")));
        rows[0].draft.enabled = true;
        channels[0].problem = Some("CAN 1 is listen-only".into());
        assert_eq!(
            start_problem(&rows[0], &channels).as_deref(),
            Some("CAN 1 is listen-only")
        );
        rows[0].status.active = true;
        rows[0].status.error = Some("refused".into());
        assert!(status_text(&rows[0], &channels).starts_with("Active"));
    }

    #[test]
    fn readiness_and_pending_state_gate_start_but_allow_stop() {
        let (mut rows, mut channels) = fixture();
        assert!(startable(&rows[0], &channels));
        rows[0].draft.enabled = false;
        assert!(!startable(&rows[0], &channels));
        rows[0].draft.enabled = true;
        channels[0].problem = Some("listen-only".into());
        assert!(!startable(&rows[0], &channels));
        channels[0].problem = None;
        rows[0].problem = Some("Missing DBC".into());
        assert!(!startable(&rows[0], &channels));
        rows[0].problem = None;
        rows[0].status.pending = true;
        assert!(!startable(&rows[0], &channels));
        assert!(!removable(&rows[0]));
        rows[0].status.pending = false;
        rows[0].status.active = true;
        assert!(!startable(&rows[0], &channels));
        assert!(!removable(&rows[0]));
    }

    #[test]
    fn host_acceptance_never_counts_as_confirmation() {
        let status = Status {
            host_accepted: 100,
            hardware_confirmed: 4,
            synthetic_confirmed: 6,
            other_confirmed: 1,
            ..Status::default()
        };
        assert_eq!(status.confirmed(), 11);
    }

    #[test]
    fn expanded_signal_rendering_is_viewport_bounded() {
        let context = egui::Context::default();
        let mut state = GeneratorUi::default();
        let (mut rows, channels) = fixture();
        rows[0].signals = (0..4096)
            .map(|index| Signal {
                name: format!("signal-{index}"),
                value: 0.0,
                unit: "V".into(),
                editable: true,
            })
            .collect();
        state.expanded.insert(rows[0].id.clone());
        let mut rendered = 0;
        let mut output = context.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1440.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                assert!(state
                    .show(
                        ui,
                        View {
                            widget_key: "widget",
                            rows: &rows,
                            channels: &channels,
                            groups: &[],
                            dbc: &[],
                            requests: &[],
                        },
                        |ui, _, signal| {
                            rendered += 1;
                            ui.label(signal.value.to_string());
                            None
                        },
                    )
                    .is_empty());
            },
        );
        output.textures_delta.clear();
        assert!(
            rendered > 0 && rendered < 128,
            "{rendered} signals rendered"
        );
    }

    #[test]
    fn groups_and_addresses_are_read_as_people_write_them() {
        let pgn = |text| parse_pgn(text).map(Pgn::raw);
        assert_eq!(pgn("65260"), Some(0xFEEC));
        assert_eq!(pgn(" 0xfeec "), Some(0xFEEC));
        assert_eq!(pgn("FEEC"), Some(0xFEEC));
        assert_eq!(
            pgn("0xEA01"),
            None,
            "a destination is not part of the group"
        );
        assert_eq!(pgn("0x40000"), None);
        assert_eq!(pgn(""), None);
        assert_eq!(parse_address("249"), Some(0xF9));
        assert_eq!(parse_address("0x10"), Some(16));
        assert_eq!(parse_address("256"), None);
        let shown = Pgn::new(0xFEEC).map(pgn_text).unwrap();
        assert_eq!(pgn(&shown), Some(0xFEEC));
    }

    fn request_fixture() -> (Vec<Message>, Vec<Channel>) {
        let (mut rows, channels) = fixture();
        rows[0].draft = Draft {
            channel: "can".into(),
            can_id: "0x18EA00F9".into(),
            extended: true,
            dlc: 3,
            payload: "EC FE 00".into(),
            request: Some(Request {
                pgn: Pgn::new(0xFEEC).unwrap(),
                source: 0xF9,
                destination: 0,
                priority: 6,
            }),
            ..Draft::default()
        };
        (rows, channels)
    }

    #[test]
    fn a_new_request_opens_its_settings_and_showing_them_changes_nothing() {
        let context = egui::Context::default();
        let mut state = GeneratorUi::default();
        let (rows, channels) = request_fixture();
        state.before_request = Some(BTreeSet::new());
        for _ in 0..3 {
            assert!(frame(&context, &mut state, &rows, &channels, 1440.0, Vec::new()).is_empty());
        }
        assert!(state.expanded.contains("frame"));
        assert_eq!(detail_lines(&rows[0]), REQUEST_LINES);
        assert!(startable(&rows[0], &channels));
    }

    fn click(position: egui::Pos2) -> [Vec<egui::Event>; 2] {
        [true, false].map(|pressed| {
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        })
    }

    #[test]
    fn a_request_can_be_searched_by_its_number() {
        let context = egui::Context::default();
        let mut state = GeneratorUi::default();
        let (rows, channels) = fixture();
        let mut run = |state: &mut GeneratorUi, events| {
            frame(&context, state, &rows, &channels, 1440.0, events)
        };
        let settle = |run: &mut dyn FnMut(&mut GeneratorUi, Vec<egui::Event>) -> Vec<Action>,
                      state: &mut GeneratorUi| {
            for _ in 0..3 {
                assert!(run(state, Vec::new()).is_empty());
            }
        };
        let center = |state: &GeneratorUi, control| {
            state.test_controls[&("request".into(), control)].center()
        };
        settle(&mut run, &mut state);
        for events in click(center(&state, "picker")) {
            assert!(run(&mut state, events).is_empty());
        }
        settle(&mut run, &mut state);
        for events in click(center(&state, "search")) {
            assert!(run(&mut state, events).is_empty());
        }
        assert!(run(&mut state, vec![egui::Event::Text("65296".into())]).is_empty());
        settle(&mut run, &mut state);
        assert_eq!(state.request_filter, "65296", "the list stayed open");
        let [press, release] = click(center(&state, "typed"));
        assert!(run(&mut state, press).is_empty());
        let added = Pgn::new(0xFF10).unwrap();
        assert_eq!(run(&mut state, release), [Action::AddRequest(added)]);
        settle(&mut run, &mut state);
        assert!(!state
            .test_controls
            .contains_key(&("request".into(), "search")));
    }
}
