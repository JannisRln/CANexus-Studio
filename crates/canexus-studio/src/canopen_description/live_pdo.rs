//! Explicit, passive interpretation of the latest retained standard PDO.

use super::{address_text, value_text, Loaded};
use crate::canopen_live::Snapshot;
use canexus_core::event::ChannelId;
use canexus_plugin_canopen::canopen::pdo::{Kind, Mapping, Number, Route};
use canexus_studio::design_system::reference_signal_color;
use eframe::egui;

pub(super) struct View {
    channel: Option<ChannelId>,
    kind: Kind,
    number: u16,
    revision: u64,
    mapping: Option<Mapping>,
    error: Option<String>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            channel: None,
            kind: Kind::Transmit,
            number: 1,
            revision: 0,
            mapping: None,
            error: None,
        }
    }
}

impl View {
    pub(super) fn invalidate(&mut self) {
        self.mapping = None;
        self.error = None;
    }

    fn compile(&mut self, loaded: &Loaded, snapshot: &Snapshot) -> Result<(), String> {
        let source = snapshot.source().ok_or("No capture source")?;
        let channel = self.channel.ok_or("Select a logical channel")?;
        if !snapshot.pdo_channels().any(|(id, _)| id == channel) {
            return Err("The selected channel is not captured".into());
        }
        let number = Number::new(self.number).ok_or("Invalid PDO number")?;
        let revision = self.revision.checked_add(1).ok_or("Revision exhausted")?;
        let mapping = loaded
            .description
            .compile_pdo(source, channel, self.kind, number, revision)
            .map_err(|error| format!("Mapping: {error:?}"))?
            .ok_or("PDO disabled or mapping empty")?;
        let route = mapping.route();
        let predefined = Route::predefined(source, channel, route.node, self.kind, number)
            .ok_or("Only default PDO1–4 are retained")?;
        if route.id != predefined.id {
            return Err("Custom COB-ID is not retained by this monitor".into());
        }
        self.revision = revision;
        self.mapping = Some(mapping);
        Ok(())
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        loaded: &Loaded,
        snapshot: &Snapshot,
        active: bool,
        assigned_channel: Option<ChannelId>,
    ) {
        ui.label("EDS/DCF mapping · unverified against the device");
        ui.weak("Read only · predefined PDO 1–4 · no bus transmission");
        let Some(node) = loaded.description.node() else {
            self.invalidate();
            ui.label("Import a description bound to an explicit Node ID.");
            return;
        };
        ui.label(format!(
            "Description: {} · node {}",
            loaded.path.display(),
            node.get()
        ));
        if snapshot.source().is_none() {
            self.invalidate();
            ui.label("No capture available.");
            return;
        }
        let old = (self.channel, self.kind, self.number);
        self.channel = assigned_channel;
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.kind, Kind::Transmit, "TPDO");
            ui.selectable_value(&mut self.kind, Kind::Receive, "RPDO");
            ui.separator();
            for number in 1..=4 {
                ui.selectable_value(&mut self.number, number, number.to_string());
            }
        });
        if old != (self.channel, self.kind, self.number) {
            self.invalidate();
        }
        if ui
            .button("Apply imported PDO mapping")
            .on_hover_text("Decode locally with this EDS/DCF. No device write.")
            .clicked()
        {
            self.invalidate();
            if let Err(error) = self.compile(loaded, snapshot) {
                self.error = Some(error);
            }
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let Some(mapping) = &self.mapping else {
            return;
        };
        if snapshot.source() != Some(mapping.route().source) {
            ui.label("Capture source changed; apply the mapping again.");
            return;
        }
        if snapshot.pdo_uncertain(mapping.route().channel) {
            ui.colored_label(
                ui.visuals().error_fg_color,
                "Capture uncertain — the retained observation may be stale.",
            );
        }
        if ui.available_width() >= 700.0 {
            ui.columns(2, |panes| {
                show_layout(&mut panes[0], loaded, mapping);
                show_observation(&mut panes[1], loaded, snapshot, active, mapping);
            });
        } else {
            show_layout(ui, loaded, mapping);
            ui.separator();
            show_observation(ui, loaded, snapshot, active, mapping);
        }
    }
}

/// Show the complete 64-bit envelope, including dummy slots and unused bits.
/// A mapping is useful even before the first matching frame arrives.
fn show_layout(ui: &mut egui::Ui, loaded: &Loaded, mapping: &Mapping) {
    ui.strong(format!(
        "COB-ID 0x{:03X} · {} / 64 bits",
        mapping.route().id.raw(),
        mapping.payload_bits()
    ));
    let (area, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 48.0), egui::Sense::hover());
    let x = |bit: u8| area.left() + area.width() * f32::from(bit) / 64.0;
    let bar =
        egui::Rect::from_min_max(area.left_top() + egui::vec2(0.0, 20.0), area.right_bottom());
    let painter = ui.painter_at(area);
    painter.rect_filled(bar, 0.0, ui.visuals().faint_bg_color);
    let mut hover = None;
    for (slot, field) in mapping.fields().enumerate() {
        let start = field.bit_offset;
        let end = start + field.descriptor.bits;
        let section = egui::Rect::from_min_max(
            egui::pos2(x(start), bar.top()),
            egui::pos2(x(end), bar.bottom()),
        );
        painter.rect_filled(section, 0.0, reference_signal_color(slot, false));
        if response.hover_pos().is_some_and(|p| section.contains(p)) {
            hover = Some(format!(
                "#{} · {} · bits {}–{}",
                slot + 1,
                address_text(field.descriptor.address),
                start,
                end - 1
            ));
        }
    }
    for byte in 0..8 {
        painter.text(
            egui::pos2(x(byte * 8 + 4), area.top()),
            egui::Align2::CENTER_TOP,
            byte.to_string(),
            egui::FontId::monospace(12.0),
            ui.visuals().text_color(),
        );
        painter.vline(
            x(byte * 8),
            bar.y_range(),
            ui.visuals().widgets.noninteractive.bg_stroke,
        );
    }
    if let Some(text) = hover {
        response.on_hover_text(text);
    }
    egui::Grid::new("pdo-layout").striped(true).show(ui, |ui| {
        for heading in ["Slot", "Bits", "Object", "Name"] {
            ui.strong(heading);
        }
        ui.end_row();
        for (slot, field) in mapping.fields().enumerate() {
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(9.0, 9.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, 1.0, reference_signal_color(slot, false));
                ui.label((slot + 1).to_string());
            });
            ui.monospace(format!(
                "{}–{}",
                field.bit_offset,
                field.bit_offset + field.descriptor.bits - 1
            ));
            ui.monospace(address_text(field.descriptor.address));
            let name = field
                .entry
                .and_then(|_| loaded.description.object(field.descriptor.address))
                .map_or("Dummy", |object| object.name.as_str());
            ui.add(egui::Label::new(name).truncate())
                .on_hover_text(name);
            ui.end_row();
        }
    });
}

fn show_observation(
    ui: &mut egui::Ui,
    loaded: &Loaded,
    snapshot: &Snapshot,
    active: bool,
    mapping: &Mapping,
) {
    ui.strong(if active {
        "Latest retained observation"
    } else {
        "Historical observation — capture stopped"
    });
    match snapshot.latest_pdo(mapping) {
        Ok(Some(decoded)) => {
            ui.label(format!(
                "COB-ID 0x{:03X} · sequence {} · {:?} · mapping revision {}",
                decoded.route.id.raw(),
                decoded.evidence.event.sequence,
                decoded.evidence.direction,
                decoded.revision
            ));
            ui.label(format!(
                "Original timestamp: {:?}",
                decoded.evidence.timestamp
            ));
            egui::Grid::new("live-pdo-values")
                .striped(true)
                .show(ui, |ui| {
                    for heading in ["Slot", "Object", "Name", "Value"] {
                        ui.strong(heading);
                    }
                    ui.end_row();
                    for sample in decoded.samples() {
                        ui.label(sample.slot.to_string());
                        ui.monospace(address_text(sample.entry.address));
                        ui.label(
                            loaded
                                .description
                                .object(sample.entry.address)
                                .map_or("", |object| object.name.as_str()),
                        );
                        ui.monospace(value_text(sample.value));
                        ui.end_row();
                    }
                });
        }
        Ok(None) => {
            ui.label("No matching PDO frame retained for this route.");
        }
        Err(error) => {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("PDO decode: {error:?}"),
            );
        }
    }
}
