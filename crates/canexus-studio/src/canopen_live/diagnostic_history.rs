//! Per-widget diagnostic history view of the shared immutable capture snapshot.

use super::Snapshot;
use canexus_core::event::{ChannelId, EventDirection};
use canexus_plugin_canopen::monitor::history::{Entry, EMCY_CAPACITY, SDO_CAPACITY};
use canexus_studio::design_system::components::{self, ButtonKind, StatusKind};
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
            && self
                .channel
                .is_none_or(|channel| channel == entry.event.channel)
            && self
                .direction
                .is_none_or(|direction| direction == entry.event.direction)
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
    components::toolbar_group(ui, |ui| {
        for (tab, label) in [
            (Tab::Nodes, "Nodes"),
            (Tab::Emergency, "EMCY history"),
            (Tab::Sdo, "SDO history"),
        ] {
            if components::page_tab(ui, view.tab == tab, label).clicked() {
                view.tab = tab;
            }
        }
    });
    let tab = view.tab;
    if tab != Tab::Nodes {
        let filter = if tab == Tab::Emergency {
            &mut view.emergency
        } else {
            &mut view.sdo
        };
        show_history(ui, snapshot, tab, filter, false);
    }
    ui.ctx().data_mut(|data| data.insert_temp(id, view));
    tab != Tab::Nodes
}

fn show_history(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    tab: Tab,
    filter: &mut Filter,
    scoped: bool,
) {
    ui.label(
        "Raw observed candidates on default identifiers, not verified device or transfer results.",
    );
    if snapshot.capture_loss > 0 {
        components::status(
            ui,
            StatusKind::Warning,
            &format!(
                "Capture loss: {}. History may be incomplete.",
                snapshot.capture_loss
            ),
        );
    }
    components::toolbar_group(ui, |ui| {
        if !scoped {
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
        }
        for (direction, label) in [
            (None, "RX + TX"),
            (Some(EventDirection::Rx), "RX"),
            (Some(EventDirection::Tx), "TX"),
        ] {
            ui.selectable_value(&mut filter.direction, direction, label);
        }
        components::checkbox(ui, &mut filter.errors_only, "Errors / aborts only");
        components::checkbox(ui, &mut filter.oldest_first, "Oldest first");
        if components::button(ui, ButtonKind::Quiet, "Reset history filters", true).clicked() {
            *filter = if scoped {
                Filter {
                    channel: filter.channel,
                    node: filter.node,
                    ..Default::default()
                }
            } else {
                Filter::default()
            };
        }
    });
    if snapshot.channels.is_empty() {
        components::empty_state(ui, "No capture history available.");
        return;
    }
    let mut matching: Vec<&Entry> = Vec::new();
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
        let start = matching.len();
        if filter.oldest_first {
            matching.extend(entries.iter().filter(|entry| filter.matches(entry)));
        } else {
            matching.extend(entries.iter().rev().filter(|entry| filter.matches(entry)));
        }
        ui.label(format!(
            "CAN {} — {}: {} matching / {} retained (limit {capacity}); {evicted} evicted",
            channel.channel.get() + 1,
            channel.label,
            matching.len() - start,
            entries.len()
        ));
        if channel.uncertain() {
            components::status(
                ui,
                StatusKind::Warning,
                "Channel uncertain — observations may be incomplete.",
            );
        }
    }
    ui.label("Grouped by channel; ordering within each channel is delivery order.");
    ui.label("CAN | Delivery ms | Sequence | Node | RX/TX | COB-ID | Raw bytes | Interpretation");
    if matching.is_empty() {
        components::empty_state(ui, "No matching observations.");
        return;
    }
    let row_height = components::table_row_content_height(ui);
    egui::ScrollArea::both()
        .id_salt(("canopen-history", tab as u8))
        .auto_shrink([false, false])
        .show_rows(ui, row_height, matching.len(), |ui, rows| {
            for entry in &matching[rows] {
                let event = entry.event;
                let label = format!(
                    "{} | {:>10.3} | {:>8} | {:>3} | {:?} | 0x{:03X} | {:02X?} | {}",
                    event.channel.get() + 1,
                    entry.observed_at.as_secs_f64() * 1000.0,
                    event.id.sequence,
                    entry.node.get(),
                    event.direction,
                    event.value.id().raw(),
                    event.value.data(),
                    entry.detail()
                );
                ui.add(
                    egui::Label::new(egui::RichText::new(label).monospace())
                        .wrap_mode(egui::TextWrapMode::Extend),
                )
                .on_hover_text(format!(
                    "Original timestamp: {:?}\\nSource: {:?}",
                    event.timestamp, event.id.source
                ));
            }
        });
}

pub(super) fn scoped(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    channel: ChannelId,
    node: u8,
    emcy: bool,
) {
    let id = ui.make_persistent_id(("scoped-history", emcy));
    let mut view = ui
        .ctx()
        .data_mut(|d| d.get_temp::<View>(id).unwrap_or_default());
    if emcy {
        view.tab = Tab::Emergency;
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut view.tab, Tab::Nodes, "Events");
            ui.selectable_value(&mut view.tab, Tab::Sdo, "SDO");
            ui.selectable_value(&mut view.tab, Tab::Emergency, "EMCY");
        });
    }
    if view.tab == Tab::Nodes {
        ui.ctx().data_mut(|d| d.insert_temp(id, view));
        if let Some(c) = snapshot.channels.iter().find(|c| c.channel == channel) {
            changes(ui, c, node);
        } else {
            components::empty_state(ui, "No events captured.");
        }
        return;
    }
    let filter = if view.tab == Tab::Emergency {
        &mut view.emergency
    } else {
        &mut view.sdo
    };
    filter.channel = Some(channel);
    filter.node = node;
    show_history(ui, snapshot, view.tab, filter, true);
    ui.ctx().data_mut(|d| d.insert_temp(id, view));
}

use canexus_plugin_canopen::canopen::{self, Message, NmtTarget};
use std::time::Duration;

const CHANGE_LIMIT: usize = 256;

#[derive(Clone, Copy, Debug)]
pub(super) struct Change {
    observed: Duration,
    sequence: u64,
    direction: EventDirection,
    message: Message,
}

impl Change {
    fn node(self) -> u8 {
        match self.message {
            Message::Nmt(NmtTarget::All, _) => 0,
            Message::Heartbeat(n, _)
            | Message::Emergency(n, _)
            | Message::Nmt(NmtTarget::Node(n), _) => n.get(),
        }
    }

    pub(super) fn matches(self, node: u8) -> bool {
        node == 0 || self.node() == 0 || self.node() == node
    }
}

// Compare with the last observation before the monitor consumes this frame.
pub(super) fn record_change(
    c: &mut super::ChannelState,
    event: &super::Observed<super::CanFrame>,
    now: Duration,
) {
    if !matches!(event.value.id().raw(),0|0x81..=0xff|0x701..=0x77f) {
        return;
    }
    let Ok(Some(message)) = canopen::decode(&event.value) else {
        return;
    };
    if event.direction != EventDirection::Rx && !matches!(message, Message::Nmt(..)) {
        return;
    }
    if let Message::Heartbeat(node, state) = message {
        if state != canopen::Heartbeat::BootUp
            && c.monitor
                .node(node)
                .and_then(|r| r.heartbeat)
                .is_some_and(|h| h.value == state)
        {
            return;
        }
    }
    let events = std::sync::Arc::make_mut(&mut c.events);
    if events.len() == CHANGE_LIMIT {
        events.pop_front();
    }
    events.push_back(Change {
        observed: now,
        sequence: event.id.sequence,
        direction: event.direction,
        message,
    });
}

fn changes(ui: &mut egui::Ui, c: &super::ChannelSnapshot, node: u8) {
    ui.weak(
        "Last 256 channel events · repeated heartbeats omitted · NMT requests do not confirm state",
    );
    if !c.events.iter().any(|e| e.matches(node)) {
        components::empty_state(ui, "No matching events.");
        return;
    }
    egui::ScrollArea::both()
        .id_salt("network-events")
        .show(ui, |ui| {
            egui::Grid::new("network-event-table")
                .striped(true)
                .show(ui, |ui| {
                    for label in [
                        "Time (ms)",
                        "Sequence",
                        "Node",
                        "Direction",
                        "Type",
                        "Details",
                    ] {
                        ui.strong(label);
                    }
                    ui.end_row();
                    for e in c.events.iter().rev().filter(|e| e.matches(node)) {
                        ui.monospace(format!("{:.3}", e.observed.as_secs_f64() * 1000.));
                        ui.monospace(e.sequence.to_string());
                        ui.label(if e.node() == 0 {
                            "All".into()
                        } else {
                            format!("{:02}", e.node())
                        });
                        ui.label(format!("{:?}", e.direction));
                        let (kind, detail) = match e.message {
                            Message::Heartbeat(_, state) => ("Heartbeat", format!("{state:?}")),
                            Message::Nmt(_, cmd) => ("NMT", format!("{cmd:?}")),
                            Message::Emergency(_, error) => (
                                "EMCY",
                                format!("0x{:04X} · register 0x{:02X}", error.code, error.register),
                            ),
                        };
                        ui.label(kind);
                        ui.label(detail);
                        ui.end_row();
                    }
                });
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
