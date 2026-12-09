//! Explicit, passive interpretation of the latest retained standard PDO.

use super::{address_text, value_text, Loaded};
use crate::canopen_live::Snapshot;
use canexus_core::event::ChannelId;
use canexus_plugin_canopen::canopen::pdo::{Kind, Mapping, Number, Route};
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
        ui.label("Interpret an observed PDO with the imported description. EDS defaults and DCF values do not prove the actual live mapping.");
        ui.label("Read only; no mapping change or bus transmission. Default PDO1–4 only.");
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
        if let Some(channel) = assigned_channel {
            if self.channel != Some(channel) {
                self.channel = Some(channel);
                self.invalidate();
            }
        }
        let old = (self.channel, self.kind, self.number);
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("live-pdo-channel")
                .selected_text(self.channel.map_or_else(
                    || "Select channel".into(),
                    |channel| format!("CAN {}", channel.get() + 1),
                ))
                .show_ui(ui, |ui| {
                    for (id, label) in snapshot.pdo_channels() {
                        if assigned_channel.is_some_and(|channel| channel != id) {
                            continue;
                        }
                        ui.selectable_value(
                            &mut self.channel,
                            Some(id),
                            format!("CAN {} — {label}", id.get() + 1),
                        );
                    }
                });
            ui.selectable_value(&mut self.kind, Kind::Transmit, "TPDO");
            ui.selectable_value(&mut self.kind, Kind::Receive, "RPDO");
            let label = ui.label("PDO number");
            ui.add(egui::DragValue::new(&mut self.number).range(1..=4))
                .labelled_by(label.id);
        });
        if old != (self.channel, self.kind, self.number) {
            self.invalidate();
        }
        if ui.button("Apply imported PDO mapping").clicked() {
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
        ui.label(if active {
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
}
