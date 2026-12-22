//! Channel editor of the open project: one row per logical channel with its
//! type, bitrates and local hardware. The Measurement Configuration widget and
//! Measurement setup › Channels show this same editor and share its draft.
//!
//! Type and bitrates are portable and wait for Save Project. The hardware
//! choice is machine-local and is stored at once, never in the project.

use super::*;
use crate::{channel_map_ui::HardwareAction, hardware_source::HardwareUi};

/// What the host knows about the next measurement.
pub(crate) struct ChannelSetupContext<'a> {
    pub hardware: &'a mut HardwareUi,
    /// A measurement, recording or replay is open; nothing may be edited.
    pub locked: bool,
    /// The chosen frame source captures from the assigned hardware.
    pub uses_hardware: bool,
}

/// Below this width every channel becomes a card instead of a table row.
const TABLE_MIN_WIDTH: f32 = 690.0;
const NAME_WIDTH: f32 = 104.0;
const KIND_WIDTH: f32 = 84.0;
const RATE_WIDTH: f32 = 112.0;
const STATUS_WIDTH: f32 = 112.0;
/// The channel search appears once the list no longer fits at a glance.
const SEARCH_MIN_CHANNELS: usize = 9;

const NOMINAL_PRESETS: [u32; 6] = [50_000, 100_000, 125_000, 250_000, 500_000, 1_000_000];
const DATA_PRESETS: [u32; 5] = [1_000_000, 2_000_000, 4_000_000, 5_000_000, 8_000_000];
const DEFAULT_DATA_BITRATE: u32 = 2_000_000;

/// Exact rate in the largest unit that keeps it short.
fn rate_label(rate: u32) -> String {
    if rate >= 1_000_000 && rate.is_multiple_of(100_000) {
        format!("{} Mbit/s", f64::from(rate) / 1e6)
    } else if rate.is_multiple_of(1_000) {
        format!("{} kbit/s", rate / 1_000)
    } else {
        format!("{rate} bit/s")
    }
}

fn kind_label(kind: ChannelKind) -> &'static str {
    match kind {
        ChannelKind::Can => "CAN",
        ChannelKind::CanFd => "CAN FD",
    }
}

/// Changes the type; only CAN FD has a data bitrate.
fn set_kind(channel: &mut ChannelDefinition, kind: ChannelKind) {
    if channel.kind != kind {
        channel.kind = kind;
        channel.data_bitrate = (kind == ChannelKind::CanFd).then_some(DEFAULT_DATA_BITRATE);
    }
}

fn kind_combo(ui: &mut egui::Ui, name: &str, channel: &mut ChannelDefinition) {
    let mut kind = channel.kind;
    egui::ComboBox::from_id_salt(("channel-kind", name))
        .width(KIND_WIDTH)
        .selected_text(kind_label(kind))
        .show_ui(ui, |ui| {
            for choice in [ChannelKind::Can, ChannelKind::CanFd] {
                ui.selectable_value(&mut kind, choice, kind_label(choice));
            }
        })
        .response
        .accessible_name(format!("Type of {name}"));
    set_kind(channel, kind);
}

/// Common rates to pick, with an exact value for every other one.
fn rate_combo(
    ui: &mut egui::Ui,
    salt: (&str, &str),
    accessible_name: String,
    rate: Option<u32>,
    presets: &[u32],
    range: std::ops::RangeInclusive<u32>,
) -> Option<u32> {
    let mut edited = rate;
    egui::ComboBox::from_id_salt(salt)
        .width(RATE_WIDTH)
        .selected_text(rate.map_or_else(|| "Not set".to_owned(), rate_label))
        // Typing an exact value must not dismiss the popup.
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            for &preset in presets {
                if ui
                    .selectable_label(rate == Some(preset), rate_label(preset))
                    .clicked()
                {
                    edited = Some(preset);
                    ui.close();
                }
            }
            ui.separator();
            let label = ui.label("Other rate");
            let mut value = rate.unwrap_or(presets[0]);
            if ui
                .add(
                    egui::DragValue::new(&mut value)
                        .range(range)
                        .speed(1_000)
                        .suffix(" bit/s"),
                )
                .labelled_by(label.id)
                .changed()
            {
                edited = Some(value);
            }
        })
        .response
        .accessible_name(accessible_name);
    edited
}

fn nominal_combo(ui: &mut egui::Ui, name: &str, channel: &mut ChannelDefinition) {
    if let Some(rate) = rate_combo(
        ui,
        ("channel-bitrate", name),
        format!("Bitrate of {name}"),
        Some(channel.bitrate),
        &NOMINAL_PRESETS,
        NOMINAL_BITRATE_RANGE,
    ) {
        channel.bitrate = rate;
    }
}

fn data_combo(ui: &mut egui::Ui, name: &str, channel: &mut ChannelDefinition) {
    if channel.kind == ChannelKind::CanFd {
        channel.data_bitrate = rate_combo(
            ui,
            ("channel-data-bitrate", name),
            format!("Data bitrate of {name}"),
            channel.data_bitrate,
            &DATA_PRESETS,
            DATA_BITRATE_RANGE,
        );
    } else {
        ui.weak("–")
            .on_hover_text("Only CAN FD has a data bitrate.");
    }
}

fn remove_button(ui: &mut egui::Ui, name: &str) -> bool {
    toolbar_icon(
        ui,
        ToolbarIcon::Delete,
        &format!("Remove channel {name}"),
        "Remove this channel (Undo brings it back)",
        None,
        true,
    )
    .clicked()
}

impl ProjectUi {
    /// Renders the shared project draft and local hardware assignments,
    /// without owning a capture session.
    pub(crate) fn measurement_configuration(
        &mut self,
        ui: &mut egui::Ui,
        context: ChannelSetupContext<'_>,
    ) {
        if self.open.is_none() || self.close_pending {
            ui.label("Open a project to configure measurement channels.");
            return;
        }
        let ChannelSetupContext {
            hardware,
            locked,
            uses_hardware,
        } = context;
        let view = self.channel_view_id(ui);
        design_system::native_scope(ui, |ui| {
            if locked {
                ds::note(
                    ui,
                    "Stop measurement and recording, and close replay before editing.",
                );
            }
            let diagnostic = self.channel_diagnostic();
            let editable = !locked
                && !self.navigation_busy()
                && diagnostic.is_none()
                && !self.workspace_busy();
            let saved = self
                .open
                .as_ref()
                .map(|project| project.definition.channels.clone())
                .unwrap_or_default();
            let mut before = self.channel_draft.clone();
            ui.add_enabled_ui(editable, |ui| {
                self.channel_toolbar(ui, &saved, &mut before);
            });
            if let Some(diagnostic) = diagnostic {
                ds::status(ui, StatusKind::Error, &diagnostic);
                ui.label("Repair the channel section in canexus.toml and reload before editing.");
                return;
            }
            ui.add_space(Spacing::GutterXs.points());
            if self.channel_draft.is_empty() {
                ds::empty_state_with_icon(
                    ui,
                    ToolbarIcon::Network,
                    "No channels yet",
                    "Add one channel for each CAN bus you want to measure. Then set its bitrate and choose the hardware it is connected to.",
                );
            } else {
                self.channel_list(ui, view, editable, &saved, hardware, uses_hardware);
            }
            self.channel_history.record(before, &self.channel_draft);
            self.channel_messages(ui, &saved);

            ui.add_space(Spacing::GutterSm.points());
            section_label(ui, "Hardware");
            if !uses_hardware {
                ds::note(
                    ui,
                    "The selected frame source is virtual and does not use the assigned hardware.",
                );
            }
            hardware.discovery_ui(ui, locked);
            if let Some(project) = &self.open {
                self.channels.notices(ui, editable);
                self.channels
                    .details(ui, project, hardware.discovered_channels());
            }
        });
    }

    /// First diagnostic that blocks editing the portable channel section.
    fn channel_diagnostic(&self) -> Option<String> {
        self.open.as_ref().and_then(|project| {
            project
                .diagnostics
                .iter()
                .find(|diagnostic| {
                    diagnostic.key_path == "channels"
                        || diagnostic.key_path.starts_with("channels.")
                })
                .map(ToString::to_string)
        })
    }

    /// Adds channels on the left; undo, redo and discard follow. `before` is
    /// refreshed after an undo or redo so those are not recorded as edits.
    fn channel_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        saved: &ChannelDefinitions,
        before: &mut ChannelDefinitions,
    ) {
        let dirty = self.channel_draft != *saved;
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            self.add_channel_row(ui);
            ui.separator();
            let undo = toolbar_icon(
                ui,
                ToolbarIcon::Reset,
                "Undo channel edit",
                "Undo channel edit",
                None,
                !self.channel_history.undo.is_empty(),
            );
            if undo.clicked() {
                self.channel_history.undo(&mut self.channel_draft);
                *before = self.channel_draft.clone();
            }
            let redo = toolbar_icon(
                ui,
                ToolbarIcon::Refresh,
                "Redo channel edit",
                "Redo channel edit",
                None,
                !self.channel_history.redo.is_empty(),
            );
            if redo.clicked() {
                self.channel_history.redo(&mut self.channel_draft);
                *before = self.channel_draft.clone();
            }
            if dirty {
                let discard = ds::button(ui, ButtonKind::Quiet, "Discard", true)
                    .on_hover_text("Discard channel changes");
                discard.clone().accessible_name("Discard channel changes");
                if discard.clicked() {
                    self.channel_draft = saved.clone();
                    self.channel_history = ChannelHistory::default();
                    self.channel_message = None;
                    *before = self.channel_draft.clone();
                }
            }
        });
    }

    /// Name field and Add buttons; creates only a portable draft channel.
    /// An empty name takes the suggested one.
    fn add_channel_row(&mut self, ui: &mut egui::Ui) {
        let suggestion = self.suggested_channel_name();
        let label = ui.label("New logical channel");
        let field = ui
            .add(
                egui::TextEdit::singleline(&mut self.new_channel_name)
                    .char_limit(MAX_CHANNEL_NAME_LEN)
                    .hint_text(suggestion.as_str())
                    .desired_width(120.0),
            )
            .labelled_by(label.id);
        let error = self.new_channel_error();
        let classic = ds::button(ui, ButtonKind::Primary, "Add channel", error.is_none())
            .on_hover_text("Classic CAN · 500 kbit/s");
        let fd = ds::button(ui, ButtonKind::Secondary, "Add CAN FD", error.is_none())
            .on_hover_text("CAN FD · 500 kbit/s nominal · 2 Mbit/s data");
        let submitted = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        if fd.clicked() {
            self.add_channel(ChannelKind::CanFd);
        } else if classic.clicked() || submitted {
            self.add_channel(ChannelKind::Can);
        } else if let Some(message) = error {
            ds::status(ui, StatusKind::Warning, message);
        }
    }

    /// First free CAN1, CAN2, … name.
    fn suggested_channel_name(&self) -> String {
        (1..)
            .map(|index| format!("CAN{index}"))
            .find(|name| !self.channel_draft.contains_key(name))
            .unwrap_or_default()
    }

    /// Name the Add buttons would use.
    fn next_channel_name(&self) -> String {
        match self.new_channel_name.trim() {
            "" => self.suggested_channel_name(),
            name => name.to_owned(),
        }
    }

    fn new_channel_error(&self) -> Option<&'static str> {
        let name = self.next_channel_name();
        if self.channel_draft.len() >= MAX_CHANNELS {
            Some("Channel limit reached. Remove a channel before adding another.")
        } else if !valid_channel_name(&name) {
            Some("Use letters A-Z, digits, underscores or hyphens.")
        } else if self.channel_draft.contains_key(&name) {
            Some("This channel name is already in use.")
        } else {
            None
        }
    }

    pub(super) fn add_channel(&mut self, kind: ChannelKind) -> Option<String> {
        if self.new_channel_error().is_some() {
            return None;
        }
        let name = self.next_channel_name();
        self.channel_draft.insert(
            name.clone(),
            ChannelDefinition {
                kind,
                bitrate: 500_000,
                data_bitrate: (kind == ChannelKind::CanFd).then_some(DEFAULT_DATA_BITRATE),
            },
        );
        self.new_channel_name.clear();
        Some(name)
    }

    /// Identity of this view's search text and open device editor.
    fn channel_view_id(&self, ui: &egui::Ui) -> egui::Id {
        ui.scope_id()
            .with(("measurement-channels", self.watch_generation))
    }

    /// One table row per channel, or one card each in a narrow dock.
    fn channel_list(
        &mut self,
        ui: &mut egui::Ui,
        view: egui::Id,
        editable: bool,
        saved: &ChannelDefinitions,
        hardware: &mut HardwareUi,
        uses_hardware: bool,
    ) {
        let query = self.channel_search(ui, view.with("search"));
        let names: Vec<String> = self
            .channel_draft
            .keys()
            .filter(|name| name.to_ascii_lowercase().contains(&query))
            .cloned()
            .collect();
        if names.is_empty() {
            ui.label("No channel matches the search.");
            return;
        }
        let editor_id = view.with("device-editor");
        let mut editing = ui.data_mut(|data| data.get_temp::<String>(editor_id));
        let mut remove = None;
        let mut action = None;
        ui.add_enabled_ui(editable, |ui| {
            let mut row = RowUi {
                draft: &mut self.channel_draft,
                saved,
                mapping: &mut self.channels,
                devices: hardware.discovered_channels(),
                uses_hardware,
                remove: &mut remove,
                action: &mut action,
            };
            if ui.available_width() >= TABLE_MIN_WIDTH {
                row.table(ui, view, &names);
            } else {
                for name in &names {
                    row.card(ui, name);
                }
            }
        });
        if let Some(name) = remove {
            self.channel_draft.remove(&name);
        }
        match action {
            Some((_, HardwareAction::Discover)) => hardware.start_discovery(),
            Some((name, HardwareAction::Edit)) => editing = Some(name),
            None => {}
        }
        // Only a saved channel can keep an assignment on this machine.
        editing = editing.filter(|name| {
            self.channel_draft
                .get(name)
                .is_some_and(|channel| assignable(saved, name, channel))
        });
        if let Some(name) = editing.clone() {
            ui.add_space(Spacing::GutterSm.points());
            let done = ui
                .add_enabled_ui(editable, |ui| self.channels.device_editor(ui, &name))
                .inner;
            if done {
                editing = None;
            }
        }
        ui.data_mut(|data| match editing {
            Some(name) => {
                data.insert_temp(editor_id, name);
            }
            None => data.remove::<String>(editor_id),
        });
    }

    /// Search field of long channel lists; returns the lower-case query.
    fn channel_search(&self, ui: &mut egui::Ui, id: egui::Id) -> String {
        if self.channel_draft.len() < SEARCH_MIN_CHANNELS {
            return String::new();
        }
        let mut query = ui
            .data_mut(|data| data.get_temp::<String>(id))
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ds::search_field_with_limit(
                ui,
                id,
                "Find channel",
                &mut query,
                "Name",
                MAX_CHANNEL_NAME_LEN,
            );
        });
        ui.data_mut(|data| data.insert_temp(id, query.clone()));
        query.trim().to_ascii_lowercase()
    }

    /// Validation and save state of the portable draft.
    fn channel_messages(&self, ui: &mut egui::Ui, saved: &ChannelDefinitions) {
        if let Err(error) = validate_channel_definitions(&self.channel_draft) {
            ds::status(ui, StatusKind::Error, &error);
        }
        if self.channel_draft != *saved {
            ds::status(
                ui,
                StatusKind::Warning,
                "Unsaved measurement channels; save or discard before physical capture.",
            );
        }
        if let Some(message) = &self.channel_message {
            ds::status(ui, StatusKind::Info, message);
        }
    }
}

/// Whether the saved project has this channel with the same type, so that a
/// local hardware assignment can refer to it.
fn assignable(saved: &ChannelDefinitions, name: &str, channel: &ChannelDefinition) -> bool {
    saved
        .get(name)
        .is_some_and(|saved| saved.kind == channel.kind)
}

/// Shared pieces of the table and the card layout.
struct RowUi<'a> {
    draft: &'a mut ChannelDefinitions,
    saved: &'a ChannelDefinitions,
    mapping: &'a mut ChannelMapUi,
    devices: &'a [ChannelRow],
    uses_hardware: bool,
    remove: &'a mut Option<String>,
    action: &'a mut Option<(String, HardwareAction)>,
}

impl RowUi<'_> {
    fn table(&mut self, ui: &mut egui::Ui, view: egui::Id, names: &[String]) {
        // The hardware column takes what the other columns leave.
        let fixed = NAME_WIDTH + KIND_WIDTH + 2.0 * RATE_WIDTH + STATUS_WIDTH;
        let gaps = 6.0 * ui.spacing().item_spacing.x + ui.spacing().interact_size.y;
        let hardware_width = (ui.available_width() - fixed - gaps - 8.0).clamp(130.0, 340.0);
        ds::table(ui, view.with("table"), true, |ui| {
            for title in [
                "Channel",
                "Type",
                "Bitrate",
                "Data bitrate",
                "Hardware",
                "Status",
                "",
            ] {
                ds::table_header(ui, title);
            }
            ui.end_row();
            for name in names {
                let Some(channel) = self.draft.get_mut(name) else {
                    continue;
                };
                ui.allocate_ui_with_layout(
                    egui::vec2(NAME_WIDTH, ui.spacing().interact_size.y),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(NAME_WIDTH);
                        ui.add(egui::Label::new(egui::RichText::new(name).strong()).truncate())
                            .on_hover_text(name);
                    },
                );
                kind_combo(ui, name, channel);
                nominal_combo(ui, name, channel);
                data_combo(ui, name, channel);
                self.hardware(ui, name, hardware_width);
                self.status(ui, name);
                if remove_button(ui, name) {
                    *self.remove = Some(name.clone());
                }
                ui.end_row();
            }
        });
    }

    fn card(&mut self, ui: &mut egui::Ui, name: &str) {
        ds::section(ui, None, ToolbarIcon::Network, name, None, |ui| {
            let Some(channel) = self.draft.get_mut(name) else {
                return;
            };
            ds::form_row(ui, "Type", |ui, _| kind_combo(ui, name, channel));
            ds::form_row(ui, "Bitrate", |ui, _| nominal_combo(ui, name, channel));
            if channel.kind == ChannelKind::CanFd {
                ds::form_row(ui, "Data bitrate", |ui, _| data_combo(ui, name, channel));
            }
            ds::form_row(ui, "Hardware", |ui, _| {
                let width = ui.available_width().clamp(120.0, 300.0);
                self.hardware(ui, name, width);
            });
            ds::form_row(ui, "Status", |ui, _| self.status(ui, name));
            if ds::button(ui, ButtonKind::Quiet, "Remove channel", true)
                .on_hover_text("Undo brings it back")
                .clicked()
            {
                *self.remove = Some(name.to_owned());
            }
        });
        ui.add_space(Spacing::GutterXs.points());
    }

    fn hardware(&mut self, ui: &mut egui::Ui, name: &str, width: f32) {
        let Some(channel) = self.draft.get(name) else {
            return;
        };
        let enabled = assignable(self.saved, name, channel);
        let requires_fd = channel.kind == ChannelKind::CanFd;
        let action = ui
            .add_enabled_ui(enabled, |ui| {
                self.mapping
                    .hardware_combo(ui, name, requires_fd, self.devices, width)
            })
            .inner;
        if let Some(action) = action {
            *self.action = Some((name.to_owned(), action));
        }
    }

    fn status(&self, ui: &mut egui::Ui, name: &str) {
        let Some(channel) = self.draft.get(name) else {
            return;
        };
        let (kind, text, detail) = if assignable(self.saved, name, channel) {
            self.mapping
                .assignment(name, channel, self.devices, self.uses_hardware)
        } else {
            (
                StatusKind::Info,
                "Save first",
                "Save the project, then choose the hardware of this channel.".to_owned(),
            )
        };
        ds::status(ui, kind, text).on_hover_text(detail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_are_shown_exactly_in_the_shortest_unit() {
        for (rate, label) in [
            (83_333, "83333 bit/s"),
            (500_000, "500 kbit/s"),
            (1_000_000, "1 Mbit/s"),
            (2_500_000, "2.5 Mbit/s"),
            (2_050_000, "2050 kbit/s"),
        ] {
            assert_eq!(rate_label(rate), label);
        }
    }

    #[test]
    fn preset_rates_are_valid_and_only_can_fd_has_a_data_bitrate() {
        for rate in NOMINAL_PRESETS {
            assert!(NOMINAL_BITRATE_RANGE.contains(&rate));
        }
        for rate in DATA_PRESETS {
            assert!(DATA_BITRATE_RANGE.contains(&rate));
        }
        let mut channel = ChannelDefinition {
            kind: ChannelKind::Can,
            bitrate: 500_000,
            data_bitrate: None,
        };
        for (kind, data) in [
            (ChannelKind::CanFd, Some(DEFAULT_DATA_BITRATE)),
            (ChannelKind::Can, None),
        ] {
            set_kind(&mut channel, kind);
            assert_eq!(channel.data_bitrate, data);
            let channels = ChannelDefinitions::from([("Drive".into(), channel)]);
            validate_channel_definitions(&channels).unwrap();
        }
        // Choosing the current type again keeps an edited data bitrate.
        set_kind(&mut channel, ChannelKind::CanFd);
        channel.data_bitrate = Some(5_000_000);
        set_kind(&mut channel, ChannelKind::CanFd);
        assert_eq!(channel.data_bitrate, Some(5_000_000));
    }

    #[test]
    fn an_empty_name_adds_the_next_free_can_channel() {
        let mut project = ProjectUi::with_store_path(None);
        assert_eq!(
            project.add_channel(ChannelKind::Can).as_deref(),
            Some("CAN1")
        );
        assert_eq!(
            project.add_channel(ChannelKind::CanFd).as_deref(),
            Some("CAN2")
        );
        project.channel_draft.remove("CAN1");
        assert_eq!(
            project.add_channel(ChannelKind::Can).as_deref(),
            Some("CAN1")
        );
        assert_eq!(project.channel_draft["CAN2"].kind, ChannelKind::CanFd);
    }
}
