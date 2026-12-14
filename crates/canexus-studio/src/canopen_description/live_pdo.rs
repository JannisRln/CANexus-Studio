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
    trends: std::collections::BTreeMap<super::Address, Trend>,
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
            trends: Default::default(),
            mapping: None,
            error: None,
        }
    }
}

impl View {
    pub(super) fn invalidate(&mut self) {
        self.mapping = None;
        self.trends.clear();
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

#[derive(Default)]
struct Trend {
    last: Option<u64>,
    points: std::collections::VecDeque<f64>,
}

impl Trend {
    fn observe(&mut self, sequence: u64, value: super::Value) {
        use super::Value;
        if self.last == Some(sequence) {
            return;
        }
        self.last = Some(sequence);
        let point = match value {
            Value::Boolean(v) => f64::from(u8::from(v)),
            Value::Unsigned(v) => v as f64,
            Value::Signed(v) => v as f64,
            Value::Real32Bits(v) => f64::from(f32::from_bits(v)),
            Value::Real64Bits(v) => f64::from_bits(v),
        };
        if !point.is_finite() {
            self.points.clear();
            return;
        }
        if self.points.len() == 48 {
            self.points.pop_front();
        }
        self.points.push_back(point);
    }

    fn paint(&self, ui: &mut egui::Ui) {
        let (rect, response) = ui.allocate_exact_size(egui::vec2(125., 22.), egui::Sense::hover());
        response.on_hover_text(format!(
            "{} sampled observations · independent scale",
            self.points.len()
        ));
        let lo = self.points.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = self
            .points
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        if self.points.len() < 2 || !(hi - lo).is_finite() {
            return;
        }
        let line = self
            .points
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let y = if hi > lo {
                    ((v - lo) / (hi - lo)) as f32
                } else {
                    0.5
                };
                egui::pos2(
                    rect.left() + rect.width() * i as f32 / (self.points.len() - 1) as f32,
                    rect.bottom() - 2. - y * (rect.height() - 4.),
                )
            })
            .collect();
        ui.painter().add(egui::Shape::line(
            line,
            egui::Stroke::new(1.5, ui.visuals().hyperlink_color),
        ));
    }
}

impl View {
    pub(super) fn favorites(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        loaded: &Loaded,
        favorites: &std::collections::BTreeSet<super::Address>,
    ) {
        if favorites.is_empty() {
            return;
        }
        ui.strong("Favorites");
        let Some(mapping) = &self.mapping else {
            ui.weak("Apply a PDO mapping to see sampled favorite values.");
            return;
        };
        let Ok(Some(decoded)) = snapshot.latest_pdo(mapping) else {
            ui.weak("No matching PDO observation.");
            return;
        };
        ui.weak(format!(
            "Sampled PDO observations · 0x{:03X} · {:?} · unverified mapping",
            decoded.route.id.raw(),
            decoded.evidence.direction
        ));
        self.trends.retain(|a, _| favorites.contains(a));
        let mut count = 0;
        egui::Grid::new("favorite-trends")
            .striped(true)
            .show(ui, |ui| {
                for sample in decoded
                    .samples()
                    .filter(|s| favorites.contains(&s.entry.address))
                {
                    let address = sample.entry.address;
                    let trend = self.trends.entry(address).or_default();
                    trend.observe(decoded.evidence.event.sequence, sample.value);
                    ui.monospace(address_text(address));
                    ui.label(
                        loaded
                            .description
                            .object(address)
                            .map_or("", |o| o.name.as_str()),
                    );
                    ui.monospace(value_text(sample.value));
                    trend.paint(ui);
                    ui.end_row();
                    count += 1;
                }
            });
        if count == 0 {
            ui.weak("No favorites in this mapping.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trend_is_bounded_and_deduplicates_repaints() {
        let mut trend = Trend::default();
        for seq in 0..100 {
            trend.observe(seq, super::super::Value::Unsigned(seq));
            trend.observe(seq, super::super::Value::Unsigned(seq));
        }
        assert_eq!(trend.points.len(), 48);
        assert_eq!(trend.points.front(), Some(&52.));
    }
}
