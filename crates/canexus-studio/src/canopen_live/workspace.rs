//! Selection drives both the monitor and the parent panel's command target.
use super::{diagnostic_history, presence, ChannelSnapshot, Snapshot};
use crate::canopen_panel::nmt_toolbar::Selection;
use canexus_plugin_canopen::canopen::Presence;
use canexus_studio::design_system::components::{self, StatusKind};
use eframe::egui;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tool {
    Favorites,
    Dictionary,
    Pdo,
    Descriptions,
}

const NODE: &[&str] = &[
    "Overview",
    "Object Dictionary",
    "PDO",
    "EDS / DCF",
    "EMCY",
    "History",
];
const CHANNEL: &[&str] = &["Overview", "SYNC", "EDS Library", "History"];

type Config<'a> = (
    Option<&'a canexus_project::ProjectDefinition>,
    &'a [crate::canopen_description::binding::DeviceBinding],
);
fn node_button(
    ui: &mut egui::Ui,
    selected: bool,
    node: u8,
    path: Option<&str>,
    status: &str,
) -> bool {
    let color = match status {
        "Operational" => canexus_studio::design_system::success_color(ui.visuals()),
        "Timeout" | "Stopped" => ui.visuals().error_fg_color,
        "PreOperational" | "Uncertain" => ui.visuals().warn_fg_color,
        "BootUp" => ui.visuals().hyperlink_color,
        _ => ui.visuals().weak_text_color(),
    };
    let name = path
        .and_then(|p| std::path::Path::new(p).file_stem()?.to_str())
        .unwrap_or(status);
    let label = format!("     {node:02}   {name:.18}");
    let response = ui.selectable_label(selected, label);
    ui.painter()
        .circle_filled(response.rect.left_center() + egui::vec2(8., 0.), 3.5, color);
    response
        .on_hover_text(path.map_or_else(|| status.to_owned(), |p| format!("{status} · {p}")))
        .clicked()
}

fn tree(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    selection: &mut Selection,
    timeout: Duration,
    configured: Config<'_>,
) {
    ui.strong("Network");
    ui.separator();
    egui::ScrollArea::vertical()
        .id_salt("network-tree")
        .show(ui, |ui| {
            let mut channels: std::collections::BTreeMap<_, _> = configured
                .0
                .into_iter()
                .flat_map(|d| d.channels.keys().enumerate())
                .map(|(i, name)| (i as u32, name.as_str()))
                .collect();
            for c in &*snapshot.channels {
                channels.entry(c.channel.get()).or_insert("");
            }
            for (number, name) in channels {
                let ch = canexus_core::event::ChannelId::new(number);
                let live = snapshot.channels.iter().find(|c| c.channel == ch);
                let bound = configured.1.iter().filter(|b| {
                    b.channel == number
                        && !live.is_some_and(|c| c.rows.iter().any(|r| r.node.get() == b.node))
                });
                ui.push_id(number, |ui| {
                    let selected = selection.channel == Some(ch);
                    let name = crate::canopen_panel::nmt_toolbar::channel_label(ch, Some(name));
                    let label = format!(
                        "{} ({})",
                        name,
                        live.map_or(0, |c| c.rows.len()) + bound.clone().count()
                    );
                    let key = ui.make_persistent_id("expanded");
                    let mut expanded = ui
                        .ctx()
                        .data_mut(|d| d.get_temp::<bool>(key).unwrap_or(true));
                    ui.horizontal(|ui| {
                        if ui.small_button(if expanded { "−" } else { "+" }).clicked() {
                            expanded = !expanded;
                            ui.ctx().data_mut(|d| d.insert_temp(key, expanded));
                        }
                        if ui
                            .selectable_label(selected && selection.node.is_none(), label)
                            .clicked()
                        {
                            selection.select_channel(ch);
                        }
                    });
                    if expanded {
                        ui.indent("nodes", |ui| {
                            for b in bound {
                                let Some(node) =
                                    canexus_plugin_canopen::canopen::NodeId::new(b.node)
                                else {
                                    continue;
                                };
                                if node_button(
                                    ui,
                                    selected && selection.node == Some(node),
                                    b.node,
                                    Some(&b.path),
                                    "Assigned",
                                ) {
                                    selection.select_node(ch, node);
                                }
                            }
                            let Some(channel) = live else {
                                return;
                            };
                            for row in &channel.rows {
                                let status: String = match presence(snapshot, channel, row, timeout)
                                {
                                    Presence::TimedOut { .. } => "Timeout".into(),
                                    Presence::Uncertain => "Uncertain".into(),
                                    Presence::Unknown => "Unknown".into(),
                                    Presence::Fresh { .. } => {
                                        row.report.and_then(|r| r.heartbeat).map_or_else(
                                            || "Unknown".into(),
                                            |h| format!("{:?}", h.value),
                                        )
                                    }
                                };
                                let path = configured
                                    .1
                                    .iter()
                                    .find(|b| b.channel == number && b.node == row.node.get())
                                    .map(|b| b.path.as_str());
                                if node_button(
                                    ui,
                                    selected && selection.node == Some(row.node),
                                    row.node.get(),
                                    path,
                                    &status,
                                ) {
                                    selection.select_node(ch, row.node);
                                }
                            }
                        });
                    }
                });
            }
        });
}

pub(crate) fn workspace(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    active: bool,
    timeout_ms: &mut u32,
    selection: &mut Selection,
    configured: Config<'_>,
    tool: impl FnOnce(&mut egui::Ui, Tool, Selection, u32),
) {
    let timeout = Duration::from_millis(u64::from(*timeout_ms));
    let previous = *selection;
    if snapshot.channels.is_empty() && configured.0.is_none_or(|d| d.channels.is_empty()) {
        // A standalone explorer has no project tree yet. Keep the passive
        // monitor and its diagnostic filters accessible until capture starts.
        super::show(ui, snapshot, active, timeout_ms);
        return;
    }
    if !active || snapshot.finished {
        components::status(
            ui,
            StatusKind::Neutral,
            "Measurement stopped · historical observations",
        );
    }
    if snapshot.capture_loss > 0 {
        components::status(ui, StatusKind::Warning, "Capture loss · presence uncertain");
    }
    if ui.available_width() > 560. {
        egui::Panel::left(ui.make_persistent_id("canopen-network"))
            .default_size(210.)
            .size_range(145.0..=ui.available_width() * 0.5)
            .resizable(true)
            .show(ui, |ui| tree(ui, snapshot, selection, timeout, configured));
    } else {
        ui.collapsing("Network selection", |ui| {
            ui.set_max_height(160.);
            tree(ui, snapshot, selection, timeout, configured);
        });
    }
    if previous != *selection {
        ui.ctx().request_repaint();
        return;
    }
    let Some(ch) = selection.channel else {
        components::empty_state(ui, "Select a channel or node.");
        return;
    };
    let channel = snapshot.channels.iter().find(|c| c.channel == ch);
    if channel.is_some_and(|c| c.faulted) {
        components::status(
            ui,
            StatusKind::Error,
            "Bus-off or capture fault · presence uncertain",
        );
    } else if channel.is_some_and(ChannelSnapshot::uncertain) {
        components::status(
            ui,
            StatusKind::Warning,
            "Channel uncertain · data may be incomplete",
        );
    }
    let node = selection.node;
    let tabs = if node.is_some() { NODE } else { CHANNEL };
    let id = ui.make_persistent_id(("canopen-workspace-tab", node.is_some()));
    let mut tab = ui
        .ctx()
        .data_mut(|d| d.get_temp::<&'static str>(id).unwrap_or("Overview"));
    ui.horizontal_wrapped(|ui| {
        for &name in tabs {
            if components::page_tab(ui, tab == name, name).clicked() {
                tab = name;
            }
        }
    });
    ui.ctx().data_mut(|d| d.insert_temp(id, tab));
    ui.separator();
    match tab {
        "Object Dictionary" => tool(ui, Tool::Dictionary, *selection, *timeout_ms),
        "PDO" => tool(ui, Tool::Pdo, *selection, *timeout_ms),
        "EDS Library" | "EDS / DCF" => tool(ui, Tool::Descriptions, *selection, *timeout_ms),
        "SYNC" => {
            let Some(channel) = channel else {
                components::empty_state(ui, "No SYNC observations.");
                return;
            };
            ui.strong(format!("SYNC candidates · {} RX", channel.sync_rx));
            ui.label("Default COB-ID 0x080 · Classic CAN · 0 or 1 byte. Passive observation only.");
        }
        "History" | "EMCY" => {
            diagnostic_history::scoped(ui, snapshot, ch, node.map_or(0, |n| n.get()), tab == "EMCY")
        }
        _ => {
            if let Some(c) =
                channel.filter(|c| node.is_none_or(|n| c.rows.iter().any(|r| r.node == n)))
            {
                let ms = *timeout_ms;
                overview(ui, snapshot, c, selection, timeout_ms, |ui| {
                    if node.is_some() {
                        tool(ui, Tool::Favorites, previous, ms);
                    }
                });
            } else {
                components::empty_state(ui,"No observations for this selection. Start a hardware measurement to monitor the channel.");
            }
        }
    }
}

fn overview(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    channel: &ChannelSnapshot,
    selection: &mut Selection,
    timeout_ms: &mut u32,
    favorites: impl FnOnce(&mut egui::Ui),
) {
    components::numeric_field(
        ui,
        "Heartbeat timeout (ms)",
        egui::DragValue::new(timeout_ms).range(100..=10_000),
    );
    let timeout = Duration::from_millis(u64::from(*timeout_ms));
    ui.label(format!(
        "{:?} · {} bus errors · {} overflows · {} rejected · {} malformed/discontinuous",
        channel.bus_state,
        channel.bus_error_frames,
        channel.overflow_reports,
        channel.rejected_frames,
        channel.malformed
    ));
    ui.weak("Observed candidates · default identifiers do not verify device identity.");
    if channel.rows.is_empty() {
        components::empty_state(ui, "No nodes observed.");
        return;
    }
    egui::ScrollArea::both().id_salt("overview").show(ui, |ui| {
        egui::Grid::new("overview-rows")
            .striped(true)
            .spacing([16., 6.])
            .show(ui, |ui| {
                for title in [
                    "Node",
                    "Last NMT state",
                    "Presence",
                    "SDO req / resp",
                    "Last EMCY",
                ] {
                    ui.strong(title);
                }
                ui.end_row();
                for row in &channel.rows {
                    if selection.node.is_some_and(|node| node != row.node) {
                        continue;
                    }
                    if ui
                        .selectable_label(
                            selection.node == Some(row.node),
                            format!("{:02}", row.node.get()),
                        )
                        .clicked()
                    {
                        selection.select_node(channel.channel, row.node);
                    }
                    ui.label(
                        row.report
                            .and_then(|r| r.heartbeat)
                            .map_or_else(|| "—".into(), |h| format!("{:?}", h.value)),
                    );
                    let (kind, state) = match presence(snapshot, channel, row, timeout) {
                        Presence::TimedOut { age } => (
                            StatusKind::Error,
                            format!("Timeout · {} ms", age.as_millis()),
                        ),
                        Presence::Fresh { age } => {
                            (StatusKind::Success, format!("{} ms", age.as_millis()))
                        }
                        Presence::Unknown => (StatusKind::Neutral, "Unknown".into()),
                        Presence::Uncertain => (StatusKind::Warning, "Uncertain".into()),
                    };
                    components::status(ui, kind, &state);
                    ui.label(format!("{} / {}", row.sdo_requests, row.sdo_responses));
                    ui.label(row.report.and_then(|r| r.emergency).map_or_else(
                        || "—".into(),
                        |e| format!("0x{:04X} · reg 0x{:02X}", e.value.code, e.value.register),
                    ));
                    ui.end_row();
                }
            });
        if let Some(row) = channel.rows.iter().find(|r| Some(r.node) == selection.node) {
            ui.separator();
            ui.strong("Communication");
            ui.label(format!(
                "Last NMT request: {}",
                row.command
                    .map_or_else(|| "—".into(), |cmd| format!("{cmd:?}"))
            ));
            ui.label(format!("PDO RX · {}", super::pdo_counts(row.pdo.rx())));
            ui.label(format!("PDO TX · {}", super::pdo_counts(row.pdo.tx())));
            if let Some(last) = row.sdo_last {
                ui.label(super::sdo_text(last));
            }
            ui.label(row.transfer.text().to_string());
            ui.separator();
            favorites(ui);
        }
    });
}
