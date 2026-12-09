//! Dock-independent Interactive Generator view. The host owns configuration,
//! stable identities, DBC encoding, session authorization and scheduler jobs.
//! Rendering only emits user intents; it never accesses a bus or a file.

use std::collections::BTreeSet;

use canexus_core::can::{payload_len_from_dlc, CanFormat, CanId};
use eframe::egui;
use serde::{Deserialize, Serialize};

const MAX_ROWS: usize = 64; // Agent 4 portable configuration limit.
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;
const WIDTH: f32 = 1450.0;

/// A stable message key within the owning widget.
pub type MessageId = String;

/// The requested mode; the host implements its scheduling semantics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    pub mode: Mode,
    /// Host-resolved portable resource/message key, never a hardware path.
    pub dbc: Option<DbcKey>,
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
            mode: Mode::OneShot,
            dbc: None,
        }
    }
}

impl Draft {
    /// Validate the literal frame representation before offering Start.
    pub fn validate(&self) -> Result<(), &'static str> {
        let id = self.can_id.trim();
        let id = id
            .strip_prefix("0x")
            .or_else(|| id.strip_prefix("0X"))
            .unwrap_or(id);
        let id = u32::from_str_radix(id, 16).map_err(|_| "Invalid hexadecimal CAN ID")?;
        let valid = if self.extended {
            CanId::extended(id).is_some()
        } else {
            u16::try_from(id).ok().and_then(CanId::standard).is_some()
        };
        if !valid {
            return Err("CAN ID exceeds selected identifier width");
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
            if byte.len() != 2 || u8::from_str_radix(byte, 16).is_err() {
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
        Ok(())
    }
}

/// Exact DBC message identity, separate from a local adapter binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    pub confirmed: u64,
    pub effective_payload: Option<String>,
    pub requested_revision: Option<u64>,
    pub effective_revision: Option<u64>,
    pub timestamp_quality: Option<String>,
    pub error: Option<String>,
    pub timing_deviation_us: Option<i64>,
    pub label: String,
}

/// One message in the current authoritative view snapshot.
#[derive(Clone, Debug)]
pub struct Message {
    pub id: MessageId,
    pub draft: Draft,
    pub signals: Vec<Signal>,
    /// Missing resource, invalid signal encoding, or other host validation.
    pub problem: Option<String>,
    pub status: Status,
}

/// A logical project channel, with session-specific readiness.
pub struct Channel {
    pub key: String,
    pub label: String,
    pub ready: bool,
}

/// A DBC choice from an already loaded resource catalog.
pub struct DbcChoice {
    pub key: DbcKey,
    pub label: String,
}

/// Explicit intents for the integration adapter. It must allocate identities,
/// validate edits, fence stale sessions and dispatch through the shared TX service.
#[derive(Debug, PartialEq)]
pub enum Action {
    AddManual,
    AddDbc(DbcKey),
    Edit(MessageId, Draft),
    SignalValue(MessageId, String, f64),
    Start(Vec<MessageId>),
    Stop(Vec<MessageId>),
    Duplicate(Vec<MessageId>),
    Delete(Vec<MessageId>),
    SetGroup(Vec<MessageId>, Option<String>),
    CreateGroup(String),
    Paste(Vec<Draft>),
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
#[derive(Default)]
pub struct GeneratorUi {
    selected: BTreeSet<MessageId>,
    expanded: BTreeSet<MessageId>,
    anchor: Option<MessageId>,
    sort: Sort,
    descending: bool,
    group: Option<String>,
    new_group: String,
    dbc_filter: String,
    notice: Option<String>,
}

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
                Sort::Id => {
                    let parse = |s: &str| {
                        u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
                    };
                    parse(&a.draft.can_id).cmp(&parse(&b.draft.can_id))
                }
                Sort::Cycle => a.draft.cycle_ms.cmp(&b.draft.cycle_ms),
            };
            let result = if descending { result.reverse() } else { result };
            result.then(a.id.cmp(&b.id))
        });
    }
    order
}

fn startable(row: &Message, channels: &[Channel]) -> bool {
    !row.status.active
        && !row.status.pending
        && row.problem.is_none()
        && row.draft.mode != Mode::Waveform
        && row.draft.validate().is_ok()
        && channels.iter().any(|c| c.key == row.draft.channel && c.ready)
}

fn removable(row: &Message) -> bool {
    !row.status.active && !row.status.pending
}

fn decode_clipboard(text: &str, remaining: usize) -> Result<Vec<Draft>, String> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err("Clipboard exceeds 64 KiB".into());
    }
    let rows: Vec<Draft> = serde_json::from_str(text).map_err(|error| error.to_string())?;
    if rows.is_empty() || rows.len() > remaining {
        return Err("Clipboard row count exceeds available capacity".into());
    }
    for row in &rows {
        row.validate().map_err(str::to_owned)?;
        if row.dbc.is_some() || row.mode == Mode::Waveform || row.group.is_some() {
            return Err("DBC, waveform and group references require the resource-aware host importer".into());
        }
        if row.name.len() > 256
            || row.group.as_ref().is_some_and(|group| group.len() > 96)
            || row.channel.len() > 256
        {
            return Err("Clipboard field exceeds its size limit".into());
        }
    }
    Ok(rows)
}

impl GeneratorUi {
    fn select(&mut self, id: MessageId, order: &[usize], rows: &[Message], modifiers: egui::Modifiers) {
        if modifiers.shift {
            let anchor = self.anchor.as_ref().unwrap_or(&id);
            let a = order.iter().position(|&i| &rows[i].id == anchor);
            let b = order.iter().position(|&i| rows[i].id == id);
            if let (Some(a), Some(b)) = (a, b) {
                if !modifiers.command {
                    self.selected.clear();
                }
                self.selected.extend(order[a.min(b)..=a.max(b)].iter().map(|&i| rows[i].id.clone()));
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

    fn header(&mut self, ui: &mut egui::Ui, sort: Sort, label: &str, width: f32) {
        let text = if self.sort == sort {
            format!("{label} {}", if self.descending { "↓" } else { "↑" })
        } else {
            label.to_owned()
        };
        if ui.add_sized([width, 22.0], egui::Button::new(text)).clicked() {
            if self.sort == sort {
                self.descending = !self.descending;
            } else {
                self.sort = sort;
                self.descending = false;
            }
        }
    }

    /// Render a dockable view using the host's current theme and logical points.
    /// The signal editor callback is invoked only for visible expanded signals;
    /// it may emit a physical value but must not perform I/O.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        widget_key: &str,
        rows: &[Message],
        channels: &[Channel],
        groups: &[Group],
        dbc: &[DbcChoice],
        mut signal_editor: impl FnMut(&mut egui::Ui, &Signal) -> Option<f64>,
    ) -> Vec<Action> {
        ui.push_id(widget_key, |ui| {
            self.render(ui, rows, channels, groups, dbc, &mut signal_editor)
        })
        .inner
    }

    fn render(
        &mut self,
        ui: &mut egui::Ui,
        rows: &[Message],
        channels: &[Channel],
        groups: &[Group],
        dbc: &[DbcChoice],
        signal_editor: &mut impl FnMut(&mut egui::Ui, &Signal) -> Option<f64>,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        let ids: BTreeSet<_> = rows.iter().map(|row| row.id.clone()).collect();
        self.selected.retain(|id| ids.contains(id));
        self.expanded.retain(|id| ids.contains(id));
        let selected: Vec<_> = rows.iter().filter(|r| self.selected.contains(&r.id)).collect();
        let keys: Vec<_> = selected.iter().map(|r| r.id.clone()).collect();
        let capacity = MAX_ROWS.saturating_sub(rows.len());
        let start_keys: Vec<_> = selected.iter().filter(|r| r.draft.enabled).map(|r| r.id.clone()).collect();
        let can_start = !start_keys.is_empty() && selected.iter().filter(|r| r.draft.enabled).all(|r| startable(r, channels));
        let can_delete = !selected.is_empty() && selected.iter().all(|r| removable(r));
        let can_duplicate = !selected.is_empty() && selected.len() <= capacity;
        let mut keyboard_focus = false;
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(capacity > 0, egui::Button::new("+ Frame")).clicked() {
                actions.push(Action::AddManual);
            }
            ui.add_enabled_ui(capacity > 0, |ui| {
                egui::ComboBox::from_id_salt("dbc-picker")
                    .selected_text("+ DBC message")
                    .show_ui(ui, |ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.dbc_filter).hint_text("Find message").char_limit(128));
                        let filter = self.dbc_filter.to_lowercase();
                        for choice in dbc.iter().filter(|c| c.label.to_lowercase().contains(&filter)).take(100) {
                            if ui.selectable_label(false, &choice.label).clicked() {
                                actions.push(Action::AddDbc(choice.key.clone()));
                            }
                        }
                    });
            });
            if ui.add_enabled(can_start, egui::Button::new("Start selected")).clicked() {
                actions.push(Action::Start(start_keys.clone()));
            }
            if ui.add_enabled(!keys.is_empty(), egui::Button::new("Stop selected")).clicked() {
                actions.push(Action::Stop(keys.clone()));
            }
            if ui.add_enabled(can_duplicate, egui::Button::new("Duplicate")).clicked() {
                actions.push(Action::Duplicate(keys.clone()));
            }
            if ui.add_enabled(can_delete, egui::Button::new("Delete")).clicked() {
                actions.push(Action::Delete(keys.clone()));
            }
            let focus = ui.button("Select all / paste").on_hover_text("Select all rows; focus here to paste copied message definitions");
            if focus.clicked() {
                self.selected = ids.clone();
            }
            keyboard_focus |= focus.has_focus();
            if ui.add_enabled(!keys.is_empty(), egui::Button::new("Copy")).clicked() {
                self.copy(ui, &selected);
            }
            ui.label(format!("{} / {} selected", keys.len(), rows.len()));
        });
        ui.horizontal_wrapped(|ui| {
            group_picker(ui, "group-operation", &mut self.group, groups, 120.0);
            ui.add(egui::TextEdit::singleline(&mut self.new_group).hint_text("New group").desired_width(120.0).char_limit(128));
            if ui.add_enabled(!self.new_group.trim().is_empty() && groups.len() < MAX_ROWS, egui::Button::new("+ Group")).clicked() {
                actions.push(Action::CreateGroup(std::mem::take(&mut self.new_group)));
            }
            if ui.add_enabled(!keys.is_empty(), egui::Button::new("Assign group")).clicked() {
                actions.push(Action::SetGroup(keys.clone(), self.group.clone()));
            }
            if ui.button("Select group").clicked() {
                self.selected = rows.iter().filter(|r| r.draft.group == self.group).map(|r| r.id.clone()).collect();
            }
            if ui.button("Clear selection").clicked() {
                self.selected.clear();
            }
            if ui.button("Original order").clicked() {
                self.sort = Sort::Original;
                self.descending = false;
            }
        });
        if let Some(notice) = &self.notice {
            ui.colored_label(ui.visuals().warn_fg_color, notice);
        }
        egui::ScrollArea::horizontal().id_salt("columns").show(ui, |ui| {
            ui.set_min_width(WIDTH);
            ui.horizontal(|ui| {
                ui.add_sized([52.0, 22.0], egui::Label::new("Select"));
                self.header(ui, Sort::Name, "Name", 120.0);
                self.header(ui, Sort::Group, "Group", 80.0);
                ui.label("Use");
                self.header(ui, Sort::Channel, "Channel", 100.0);
                self.header(ui, Sort::Id, "CAN ID", 75.0);
                ui.add_sized([150.0, 22.0], egui::Label::new("Frame / flags"));
                ui.add_sized([42.0, 22.0], egui::Label::new("DLC"));
                ui.add_sized([190.0, 22.0], egui::Label::new("Payload (hex)"));
                self.header(ui, Sort::Cycle, "Cycle ms", 70.0);
                ui.add_sized([120.0, 22.0], egui::Label::new("Mode"));
                ui.label("TX status / actions");
            });
            let order = ordered(rows, self.sort, self.descending);
            // A prefix index costs one entry per message, even when a large
            // DBC message is expanded. Only visible signal rows are visited.
            let mut ends = Vec::with_capacity(order.len());
            let mut total = 0usize;
            for &index in &order {
                total = total.saturating_add(1);
                if self.expanded.contains(&rows[index].id) {
                    total = total.saturating_add(rows[index].signals.len());
                }
                ends.push(total);
            }
            let height = ui.spacing().interact_size.y.max(24.0);
            egui::ScrollArea::vertical().id_salt("messages").show_rows(ui, height, total, |ui, visible| {
                for line in visible {
                    let position = ends.partition_point(|&end| end <= line);
                    let start = if position == 0 { 0 } else { ends[position - 1] };
                    let signal = (line - start).checked_sub(1);
                    let row = &rows[order[position]];
                    ui.push_id(&row.id, |ui| {
                        if let Some(signal_index) = signal {
                            let signal = &row.signals[signal_index];
                            ui.push_id(signal_index, |ui| {
                                ui.horizontal(|ui| {
                                    ui.add_space(60.0);
                                    ui.label(&signal.name);
                                    let value = ui.add_enabled_ui(signal.editable, |ui| signal_editor(ui, signal)).inner;
                                    if let Some(value) = value.filter(|v| v.is_finite() && *v != signal.value && signal.editable) {
                                        actions.push(Action::SignalValue(row.id.clone(), signal.name.clone(), value));
                                    }
                                    ui.label(&signal.unit);
                                });
                            });
                        } else {
                            let mut draft = row.draft.clone();
                            ui.horizontal(|ui| {
                                let response = ui.selectable_label(self.selected.contains(&row.id), "✓");
                                keyboard_focus |= response.has_focus();
                                if response.clicked() {
                                    self.select(row.id.clone(), &order, rows, ui.input(|i| i.modifiers));
                                }
                                response.context_menu(|ui| {
                                    if ui.button("Select message group").clicked() {
                                        self.selected = rows.iter().filter(|r| r.draft.group == row.draft.group).map(|r| r.id.clone()).collect();
                                        ui.close();
                                    }
                                    if ui.add_enabled(capacity > 0, egui::Button::new("Duplicate message")).clicked() {
                                        actions.push(Action::Duplicate(vec![row.id.clone()]));
                                        ui.close();
                                    }
                                    if ui.add_enabled(removable(row), egui::Button::new("Delete message")).clicked() {
                                        actions.push(Action::Delete(vec![row.id.clone()]));
                                        ui.close();
                                    }
                                });
                                if ui.add_enabled(!row.signals.is_empty(), egui::Button::new(if self.expanded.contains(&row.id) { "−" } else { "+" })).clicked() && !self.expanded.insert(row.id.clone()) {
                                    self.expanded.remove(&row.id);
                                }
                                text(ui, &mut draft.name, 120.0, 128);
                                group_picker(ui, "group", &mut draft.group, groups, 80.0);
                                ui.checkbox(&mut draft.enabled, "").on_hover_text("Include in selected/group starts");
                                egui::ComboBox::from_id_salt("channel").width(100.0)
                                    .selected_text(channels.iter().find(|c| c.key == draft.channel).map_or(draft.channel.as_str(), |c| c.label.as_str()))
                                    .show_ui(ui, |ui| {
                                        for channel in channels {
                                            ui.selectable_value(&mut draft.channel, channel.key.clone(), &channel.label);
                                        }
                                    });
                                ui.add_enabled_ui(draft.dbc.is_none(), |ui| {
                                    text(ui, &mut draft.can_id, 75.0, 10);
                                });
                                ui.allocate_ui_with_layout(
                                    egui::vec2(150.0, height),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.add_enabled(draft.dbc.is_none(), egui::Checkbox::new(&mut draft.extended, "Ext"));
                                        ui.checkbox(&mut draft.fd, "FD");
                                        if !draft.fd {
                                            draft.brs = false;
                                        }
                                        ui.add_enabled(draft.fd, egui::Checkbox::new(&mut draft.brs, "BRS"));
                                    },
                                );
                                ui.add_enabled_ui(draft.dbc.is_none(), |ui| {
                                    ui.add_sized([42.0, height], egui::DragValue::new(&mut draft.dlc).range(0..=15));
                                });
                                text(ui, &mut draft.payload, 190.0, 256);
                                ui.add_sized([70.0, height], egui::DragValue::new(&mut draft.cycle_ms).range(1..=3_600_000));
                                egui::ComboBox::from_id_salt("mode").width(120.0).selected_text(draft.mode.label()).show_ui(ui, |ui| {
                                    for mode in [Mode::OneShot, Mode::Cyclic, Mode::OnChange] {
                                        ui.selectable_value(&mut draft.mode, mode, mode.label());
                                    }
                                });
                                let edited = draft != row.draft;
                                let error = draft.validate().err().or(row.problem.as_deref()).or(row.status.error.as_deref());
                                if let Some(error) = error {
                                    ui.colored_label(ui.visuals().error_fg_color, "Error").on_hover_text(error);
                                } else {
                                    ui.label(if row.status.label.is_empty() { "Idle" } else { &row.status.label });
                                }
                                ui.label(format!("TX {}/{}", row.status.confirmed, row.status.requested))
                                    .on_hover_text(format!("Confirmed / requested; timestamp: {}",
                                        row.status.timestamp_quality.as_deref().unwrap_or("unknown")));
                                if let Some(payload) = &row.status.effective_payload {
                                    ui.label("Effective").on_hover_text(format!(
                                        "Effective payload: {payload}\\nRequested revision: {:?}\\nEffective revision: {:?}",
                                        row.status.requested_revision, row.status.effective_revision
                                    ));
                                }
                                if let Some(delta) = row.status.timing_deviation_us {
                                    ui.label(format!("{delta:+} µs"));
                                }
                                // Never start from a stale pre-edit snapshot.
                                if ui.add_enabled(!edited && startable(row, channels), egui::Button::new("Start")).clicked() {
                                    actions.push(Action::Start(vec![row.id.clone()]));
                                }
                                if ui.add_enabled(row.status.active || row.status.pending, egui::Button::new("Stop")).clicked() {
                                    actions.push(Action::Stop(vec![row.id.clone()]));
                                }
                            });
                            if draft != row.draft {
                                actions.push(Action::Edit(row.id.clone(), draft));
                            }
                        }
                    });
                }
            });
        });
        if keyboard_focus {
            let events = ui.input(|i| i.events.clone());
            for event in events {
                match event {
                    egui::Event::Copy => self.copy(ui, &selected),
                    egui::Event::Paste(text) => match decode_clipboard(&text, capacity) {
                        Ok(rows) => actions.push(Action::Paste(rows)),
                        Err(error) => self.notice = Some(error),
                    },
                    egui::Event::Key { key: egui::Key::Delete, pressed: true, repeat: false, .. } if can_delete => actions.push(Action::Delete(keys.clone())),
                    egui::Event::Key { key: egui::Key::A, pressed: true, modifiers, .. } if modifiers.command => self.selected = ids.clone(),
                    _ => {}
                }
            }
        }
        // Group starts must not race an edit made in the same GUI pass.
        if actions.iter().any(|a| matches!(a, Action::Edit(..) | Action::SignalValue(..))) {
            actions.retain(|a| !matches!(a, Action::Start(_)));
        }
        actions
    }

    fn copy(&mut self, ui: &egui::Ui, selected: &[&Message]) {
        if selected.iter().any(|row| row.draft.dbc.is_some() || row.draft.mode == Mode::Waveform) {
            self.notice = Some("DBC rows require the host's resource-aware copy operation".into());
            return;
        }
        let drafts: Vec<_> = selected.iter().map(|row| {
            let mut draft = row.draft.clone();
            draft.group = None;
            draft
        }).collect();
        match serde_json::to_string(&drafts) {
            Ok(text) if text.len() <= MAX_CLIPBOARD_BYTES => {
                ui.ctx().copy_text(text);
                self.notice = None;
            }
            _ => self.notice = Some("Selection exceeds clipboard capacity".into()),
        }
    }
}

fn group_picker(
    ui: &mut egui::Ui,
    id: &str,
    group: &mut Option<String>,
    groups: &[Group],
    width: f32,
) {
    let label = group.as_ref().map_or("None", |id| {
        groups.iter().find(|group| &group.id == id).map_or("Missing group", |g| g.name.as_str())
    });
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .selected_text(label)
        .show_ui(ui, |ui| {
            ui.selectable_value(group, None, "None");
            for entry in groups {
                ui.selectable_value(group, Some(entry.id.clone()), &entry.name);
            }
        });
}

fn text(ui: &mut egui::Ui, value: &mut String, width: f32, limit: usize) {
    ui.add(egui::TextEdit::singleline(value).desired_width(width).char_limit(limit));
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
        row.payload = vec!["FF"; 12].join(" ");
        assert!(row.validate().is_ok());
    }

    #[test]
    fn clipboard_is_bounded_and_contains_no_identity_or_runtime() {
        let text = serde_json::to_string(&vec![Draft::default()]).unwrap();
        assert_eq!(decode_clipboard(&text, 1).unwrap(), vec![Draft::default()]);
        assert!(decode_clipboard(&text, 0).is_err());
        assert!(decode_clipboard(&"x".repeat(MAX_CLIPBOARD_BYTES + 1), 1).is_err());
        assert!(decode_clipboard("[{\"active\":true}]", 1).is_err());
        let bound = Draft { dbc: Some(DbcKey { path: "network.dbc".into(), message: "Message".into(), can_id: 0x123, extended: false }), ..Draft::default() };
        let bound = serde_json::to_string(&vec![bound]).unwrap();
        assert!(decode_clipboard(&bound, 1).is_err());
    }

    #[test]
    fn selection_is_independent_and_survives_sorting() {
        let rows: Vec<_> = (1..=3).map(|id| Message {
            id: id.to_string(),
            draft: Draft { name: format!("Row {}", 4 - id), ..Draft::default() },
            signals: Vec::new(),
            problem: None,
            status: Status::default(),
        }).collect();
        let mut first = GeneratorUi::default();
        let second = GeneratorUi::default();
        let order = ordered(&rows, Sort::Name, false);
        assert_eq!(order, vec![2, 1, 0]);
        first.select("3".into(), &order, &rows, egui::Modifiers::NONE);
        first.select("1".into(), &order, &rows, egui::Modifiers::SHIFT);
        assert_eq!(first.selected, BTreeSet::from(["1".into(), "2".into(), "3".into()]));
        assert!(second.selected.is_empty());
    }
}
