//! Per-widget diagnostic history view of the shared immutable capture snapshot.

use super::Snapshot;
use canexus_core::event::{ChannelId, EventDirection};
use canexus_plugin_canopen::monitor::history::{Entry, EMCY_CAPACITY, SDO_CAPACITY};
use eframe::egui;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Nodes,
    Emergency,
    Sdo,
}

#[derive(Clone, Copy, Debug, Default)]
struct Filter {
    channel: Option<ChannelId>,
    node: u8,
    direction: Option<EventDirection>,
    errors_only: bool,
    oldest_first: bool,
}

impl Filter {
    fn matches(self, entry: &Entry) -> bool {
        (self.node == 0 || self.node == entry.node.get())
            && self.channel.is_none_or(|channel| channel == entry.event.channel)
            && self.direction.is_none_or(|direction| direction == entry.event.direction)
            && (!self.errors_only || entry.is_error())
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct View {
    tab: Tab,
    emergency: Filter,
    sdo: Filter,
}

/// True if the user selected a history view instead of the node overview.
pub(super) fn show_tabs(ui: &mut egui::Ui, snapshot: &Snapshot) -> bool {
    let id = ui.make_persistent_id("canopen-diagnostic-history");
    let mut view = ui
        .ctx()
        .data_mut(|data| data.get_temp::<View>(id).unwrap_or_default());
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(&mut view.tab, Tab::Nodes, "Nodes");
        ui.selectable_value(&mut view.tab, Tab::Emergency, "EMCY history");
        ui.selectable_value(&mut view.tab, Tab::Sdo, "SDO history");
    });
    let tab = view.tab;
    if tab != Tab::Nodes {
        let filter = if tab == Tab::Emergency {
            &mut view.emergency
        } else {
            &mut view.sdo
        };
        show_history(ui, snapshot, tab, filter);
    }
    ui.ctx().data_mut(|data| data.insert_temp(id, view));
    tab != Tab::Nodes
}

fn show_history(ui: &mut egui::Ui, snapshot: &Snapshot, tab: Tab, filter: &mut Filter) {
    ui.label("Raw observed candidates on default identifiers, not verified device or transfer results.");
    if snapshot.capture_loss > 0 {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            format!("Capture loss: {}. History may be incomplete.", snapshot.capture_loss),
        );
    }
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_id_salt(("diagnostic-channel", tab as u8))
            .selected_text(filter.channel.map_or_else(
                || "All channels".into(),
                |channel| format!("CAN {}", channel.get() + 1),
            ))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut filter.channel, None, "All channels");
                for (channel, label) in snapshot.pdo_channels() {
                    ui.selectable_value(
                        &mut filter.channel,
                        Some(channel),
                        format!("CAN {} — {label}", channel.get() + 1),
                    );
                }
            });
        let label = ui.label("Node (0 = all)");
        ui.add(egui::DragValue::new(&mut filter.node).range(0..=127))
            .labelled_by(label.id);
        for (direction, label) in [
            (None, "RX + TX"),
            (Some(EventDirection::Rx), "RX"),
            (Some(EventDirection::Tx), "TX"),
        ] {
            ui.selectable_value(&mut filter.direction, direction, label);
        }
        ui.checkbox(&mut filter.errors_only, "Errors / aborts only");
        ui.checkbox(&mut filter.oldest_first, "Oldest first");
        if ui.button("Reset history filters").clicked() {
            *filter = Filter::default();
        }
    });
    if snapshot.channels.is_empty() {
        ui.label("No capture history available.");
        return;
    }
    egui::ScrollArea::both()
        .id_salt(("canopen-history", tab as u8))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for channel in &*snapshot.channels {
                if filter.channel.is_some_and(|id| id != channel.channel) {
                    continue;
                }
                let (entries, evicted, capacity) = if tab == Tab::Emergency {
                    (
                        &channel.history.emergency,
                        channel.history.emergency_evicted,
                        EMCY_CAPACITY,
                    )
                } else {
                    (
                        &channel.history.sdo,
                        channel.history.sdo_evicted,
                        SDO_CAPACITY,
                    )
                };
                ui.heading(format!("CAN {} — {}", channel.channel.get() + 1, channel.label));
                if channel.uncertain() {
                    ui.colored_label(ui.visuals().warn_fg_color, "Channel uncertain — observations may be incomplete.");
                }
                let matching: Vec<_> = entries.iter().filter(|entry| filter.matches(entry)).collect();
                ui.label(format!(
                    "{} matching / {} retained (limit {capacity}); {evicted} evicted by history retention",
                    matching.len(),
                    entries.len()
                ));
                ui.label("Delivery ms | Sequence | Node | RX/TX | COB-ID | Raw bytes | Interpretation");
                if matching.is_empty() {
                    ui.label("No matching observations.");
                }
                for index in 0..matching.len() {
                    let index = if filter.oldest_first { index } else { matching.len() - 1 - index };
                    let entry = matching[index];
                    let event = entry.event;
                    let response = ui.add(egui::Label::new(egui::RichText::new(format!(
                        "{:>10.3} | {:>8} | {:>3} | {:?} | 0x{:03X} | {:02X?} | {}",
                        entry.observed_at.as_secs_f64() * 1000.0,
                        event.id.sequence,
                        entry.node.get(),
                        event.direction,
                        event.value.id().raw(),
                        event.value.data(),
                        entry.detail()
                    )).monospace()).wrap_mode(egui::TextWrapMode::Extend));
                    response.on_hover_text(format!(
                        "Original timestamp: {:?}\nSource: {:?}",
                        event.timestamp, event.id.source
                    ));
                }
                ui.separator();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_tabs_keep_independent_filter_preferences() {
        let mut view = View::default();
        view.emergency.node = 5;
        view.emergency.errors_only = true;
        view.sdo.channel = Some(ChannelId::new(1));
        assert_eq!(view.sdo.node, 0);
        assert!(!view.sdo.errors_only);
        assert_eq!(view.emergency.channel, None);
    }
}
