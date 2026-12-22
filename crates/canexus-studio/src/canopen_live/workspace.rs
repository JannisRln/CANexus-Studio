//! Selection drives both the monitor and the parent panel's command target.
use super::{
    diagnostic_history,
    grid::{self, Cell},
    presence, text, ChannelSnapshot, Row, Snapshot,
};
use crate::canopen_description::binding::DeviceBinding;
use crate::canopen_panel::nmt_toolbar::Selection;
use canexus_core::event::ChannelId;
use canexus_hardware::BusState;
use canexus_plugin_canopen::canopen::{
    emergency_description, error_register_text, Emergency, Heartbeat, NodeId, Presence,
};
use canexus_studio::design_system::{
    components::{self, StatusKind},
    theme_for, Radius,
};
use canexus_studio::toolbar_icons::{compact_icon, ToolbarIcon};
use eframe::egui;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tool {
    Favorites,
    Dictionary,
    Pdo,
    Descriptions,
}

const NETWORK: &[&str] = &["Overview", "History"];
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
    &'a [DeviceBinding],
);
/// One device: the union of what the project assigns and what the bus shows.
struct Node<'a> {
    id: NodeId,
    path: Option<&'a str>,
    row: Option<&'a Row>,
}

impl Node<'_> {
    fn name(&self) -> &str {
        self.path
            .and_then(|p| std::path::Path::new(p).file_stem()?.to_str())
            .unwrap_or("Unassigned device")
    }

    fn emergency(&self) -> Option<Emergency> {
        Some(self.row?.report?.emergency?.value)
    }
}

/// Merge assignments and observations in Node-ID order.
fn nodes<'a>(
    number: u32,
    live: Option<&'a ChannelSnapshot>,
    bindings: &'a [DeviceBinding],
) -> Vec<Node<'a>> {
    let mut merged = std::collections::BTreeMap::new();
    for binding in bindings.iter().filter(|b| b.channel == number) {
        if let Some(id) = NodeId::new(binding.node) {
            merged.insert(
                binding.node,
                Node {
                    id,
                    path: Some(&binding.path),
                    row: None,
                },
            );
        }
    }
    for row in live.into_iter().flat_map(|c| &c.rows) {
        merged
            .entry(row.node.get())
            .or_insert(Node {
                id: row.node,
                path: None,
                row: None,
            })
            .row = Some(row);
    }
    merged.into_values().collect()
}

/// Time base for judging observations; a stopped capture has no live state.
#[derive(Clone, Copy)]
struct View<'a> {
    snapshot: &'a Snapshot,
    running: bool,
    timeout: Duration,
}

impl View<'_> {
    fn presence(&self, channel: Option<&ChannelSnapshot>, node: &Node<'_>) -> Presence {
        match (channel, node.row) {
            (Some(channel), Some(row)) => presence(self.snapshot, channel, row, self.timeout),
            _ => Presence::Unknown,
        }
    }

    /// Colour is reserved for a running measurement.
    fn kind(&self, kind: StatusKind) -> StatusKind {
        if self.running {
            kind
        } else {
            StatusKind::Neutral
        }
    }

    /// Condensed state: a missing or doubtful heartbeat outranks the last
    /// reported NMT state, which is then only historical.
    fn state(
        &self,
        channel: Option<&ChannelSnapshot>,
        node: &Node<'_>,
    ) -> (StatusKind, &'static str) {
        if node.row.is_none() {
            return (StatusKind::Neutral, "Not seen");
        }
        let (kind, label) = match self.presence(channel, node) {
            Presence::TimedOut { .. } => (StatusKind::Error, "Timeout"),
            Presence::Uncertain => (StatusKind::Warning, "Uncertain"),
            Presence::Unknown => (StatusKind::Neutral, "No heartbeat"),
            Presence::Fresh { .. } => {
                match node.row.and_then(|r| r.report?.heartbeat).map(|h| h.value) {
                    Some(state) => (
                        match state {
                            Heartbeat::Operational => StatusKind::Success,
                            Heartbeat::Stopped => StatusKind::Warning,
                            Heartbeat::PreOperational | Heartbeat::BootUp => StatusKind::Info,
                        },
                        text::heartbeat(state),
                    ),
                    None => (StatusKind::Neutral, "No heartbeat"),
                }
            }
        };
        (self.kind(kind), label)
    }

    fn heartbeat(
        &self,
        channel: Option<&ChannelSnapshot>,
        node: &Node<'_>,
    ) -> (StatusKind, String) {
        let (kind, label) = match self.presence(channel, node) {
            Presence::TimedOut { age } => {
                (StatusKind::Error, format!("Timeout · {}", age_text(age)))
            }
            Presence::Fresh { age } => (StatusKind::Success, format!("{} ago", age_text(age))),
            Presence::Unknown => (StatusKind::Neutral, "None received".into()),
            Presence::Uncertain => (StatusKind::Warning, "Uncertain".into()),
        };
        if self.running || node.row.is_none() {
            (kind, label)
        } else {
            (
                StatusKind::Neutral,
                format!("At stop: {}", label.trim_end_matches(" ago")),
            )
        }
    }
}

fn age_text(age: Duration) -> String {
    if age < Duration::from_secs(1) {
        format!("{} ms", age.as_millis())
    } else {
        format!("{:.1} s", age.as_secs_f64())
    }
}

fn matches(node: &Node<'_>, state: &str, filter: &str) -> bool {
    let filter = filter.trim().to_lowercase();
    filter.is_empty()
        || format!("{:02} {} {state}", node.id.get(), node.name())
            .to_lowercase()
            .contains(&filter)
}

/// Full-width tree row: marker, name and the state in words. The accessible
/// name excludes the changing state, so automation can address a device.
fn tree_row(
    ui: &mut egui::Ui,
    selected: bool,
    node: Option<u8>,
    name: &str,
    (kind, state): (StatusKind, &str),
    hint: &str,
) -> bool {
    let t = theme_for(ui.visuals());
    let height = ui.spacing().interact_size.y;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    let label = node.map_or_else(|| name.to_owned(), |id| format!("{id:02} {name}"));
    let enabled = ui.is_enabled();
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, selected, &label));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter_at(rect);
        let radius = Radius::Default.corner();
        if selected {
            painter.rect_filled(rect, radius, t.surface_container_highest);
            let bar = egui::Rect::from_min_size(rect.min, egui::vec2(3.0, height));
            painter.rect_filled(bar, 0.0, t.primary);
        } else if response.hovered() {
            painter.rect_filled(rect, radius, t.surface_container);
        }
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                radius,
                egui::Stroke::new(2.0, t.primary),
                egui::StrokeKind::Inside,
            );
        }
        let color = kind.foreground(ui.visuals());
        let mut left = rect.left() + 8.0;
        if node.is_some() {
            let center = egui::pos2(left + 4.0, rect.center().y);
            // Hollow: nothing current is known about the device.
            if kind == StatusKind::Neutral {
                painter.circle_stroke(center, 3.0, egui::Stroke::new(1.5, color));
            } else {
                painter.circle_filled(center, 3.5, color);
            }
            left += 16.0;
        }
        let galley = |text: &str, style: egui::TextStyle, width: f32| {
            egui::WidgetText::from(egui::RichText::new(text).text_style(style.clone())).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                width.max(0.0),
                style,
            )
        };
        let right = rect.right() - 8.0;
        let state = galley(state, egui::TextStyle::Small, (right - left) * 0.5);
        let state_left = right - state.size().x;
        let title = galley(&label, egui::TextStyle::Body, state_left - left - 8.0);
        let y = |size: f32| rect.center().y - size / 2.0;
        painter.galley(egui::pos2(left, y(title.size().y)), title, t.on_surface);
        painter.galley(egui::pos2(state_left, y(state.size().y)), state, color);
    }
    response.on_hover_text(hint).clicked()
}

/// Project channels first, then any captured channel the project lacks.
fn channels<'a>(
    snapshot: &Snapshot,
    project: Option<&'a canexus_project::ProjectDefinition>,
) -> std::collections::BTreeMap<u32, &'a str> {
    let mut channels: std::collections::BTreeMap<_, _> = project
        .into_iter()
        .flat_map(|d| d.channels.keys().enumerate())
        .map(|(i, name)| (i as u32, name.as_str()))
        .collect();
    for c in &*snapshot.channels {
        channels.entry(c.channel.get()).or_insert("");
    }
    channels
}

fn tree(ui: &mut egui::Ui, view: View<'_>, selection: &mut Selection, configured: Config<'_>) {
    let filter_id = ui.make_persistent_id("network-filter");
    let mut filter = ui
        .ctx()
        .data_mut(|d| d.get_temp::<String>(filter_id).unwrap_or_default());
    ui.add_space(4.0);
    let response = ui.add(
        egui::TextEdit::singleline(&mut filter)
            .id_salt("network-filter-edit")
            .desired_width(f32::INFINITY)
            .char_limit(64)
            .hint_text("Filter by ID, name or state"),
    );
    response.clone().accessible_name("Filter nodes");
    if response.changed() {
        ui.ctx()
            .data_mut(|d| d.insert_temp(filter_id, filter.clone()));
    }
    ui.add_space(4.0);
    let mut hidden = 0;
    egui::ScrollArea::vertical()
        .id_salt("network-tree")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if tree_row(
                ui,
                selection.channel.is_none(),
                None,
                "All channels",
                (StatusKind::Neutral, ""),
                "Devices and history of every channel · no NMT target",
            ) {
                *selection = Selection::default();
            }
            for (number, name) in channels(view.snapshot, configured.0) {
                let ch = ChannelId::new(number);
                let live = view.snapshot.channels.iter().find(|c| c.channel == ch);
                let nodes = nodes(number, live, configured.1);
                let label = crate::canopen_panel::nmt_toolbar::channel_label(ch, Some(name));
                ui.push_id(number, |ui| {
                    let selected = selection.channel == Some(ch);
                    let key = ui.make_persistent_id("expanded");
                    let mut expanded = ui
                        .ctx()
                        .data_mut(|d| d.get_temp::<bool>(key).unwrap_or(true));
                    let fresh = nodes
                        .iter()
                        .filter(|n| matches!(view.presence(live, n), Presence::Fresh { .. }))
                        .count();
                    let summary = if view.running {
                        let kind = if fresh == nodes.len() {
                            StatusKind::Neutral
                        } else {
                            StatusKind::Warning
                        };
                        (kind, format!("{fresh}/{} alive", nodes.len()))
                    } else {
                        (
                            StatusKind::Neutral,
                            match nodes.len() {
                                1 => "1 node".into(),
                                count => format!("{count} nodes"),
                            },
                        )
                    };
                    ui.horizontal(|ui| {
                        let (icon, action) = if expanded {
                            (ToolbarIcon::Collapse, "Collapse")
                        } else {
                            (ToolbarIcon::Expand, "Expand")
                        };
                        let action = format!("{action} {label}");
                        if compact_icon(ui, icon, &action, &action).clicked() {
                            expanded = !expanded;
                            ui.ctx().data_mut(|d| d.insert_temp(key, expanded));
                        }
                        if tree_row(
                            ui,
                            selected && selection.node.is_none(),
                            None,
                            &label,
                            (summary.0, &summary.1),
                            "Channel overview · NMT commands address every node",
                        ) {
                            selection.select_channel(ch);
                        }
                    });
                    if !expanded {
                        return;
                    }
                    ui.indent("nodes", |ui| {
                        for node in &nodes {
                            let state = view.state(live, node);
                            if !matches(node, state.1, &filter) {
                                hidden += 1;
                                continue;
                            }
                            if tree_row(
                                ui,
                                selected && selection.node == Some(node.id),
                                Some(node.id.get()),
                                node.name(),
                                state,
                                node.path.unwrap_or("No EDS / DCF assigned"),
                            ) {
                                selection.select_node(ch, node.id);
                            }
                        }
                    });
                });
            }
            if hidden > 0 {
                ui.weak(format!("{hidden} hidden by filter"));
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
    let previous = *selection;
    let view = View {
        snapshot,
        running: active && !snapshot.finished,
        timeout: Duration::from_millis(u64::from(*timeout_ms)),
    };
    if !view.running {
        components::status_with_icon(
            ui,
            StatusKind::Neutral,
            ToolbarIcon::Info,
            if snapshot.channels.is_empty() {
                "Measurement stopped · start one to observe the network"
            } else {
                "Measurement stopped · historical observations"
            },
        );
    }
    if snapshot.capture_loss > 0 {
        components::status_with_icon(
            ui,
            StatusKind::Warning,
            ToolbarIcon::Warning,
            &format!(
                "Capture loss: {} · presence uncertain",
                snapshot.capture_loss
            ),
        );
    }
    if ui.available_width() > 560. {
        egui::Panel::left(ui.make_persistent_id("canopen-network"))
            .default_size(250.)
            .size_range(160.0..=ui.available_width() * 0.5)
            .resizable(true)
            .show(ui, |ui| tree(ui, view, selection, configured));
    } else {
        ui.collapsing("Network selection", |ui| {
            ui.set_max_height(160.);
            tree(ui, view, selection, configured);
        });
    }
    if previous != *selection {
        ui.ctx().request_repaint();
        return;
    }
    let tab_id = ui.make_persistent_id(("canopen-workspace-tab", selection.node.is_some()));
    // Keep the content off the tree's resize edge.
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left: 8,
            ..Default::default()
        })
        .show(ui, |ui| {
            content(ui, view, tab_id, timeout_ms, selection, configured, tool);
        });
}

fn content(
    ui: &mut egui::Ui,
    view: View<'_>,
    id: egui::Id,
    timeout_ms: &mut u32,
    selection: &mut Selection,
    configured: Config<'_>,
    tool: impl FnOnce(&mut egui::Ui, Tool, Selection, u32),
) {
    let snapshot = view.snapshot;
    let problems = snapshot
        .channels
        .iter()
        .filter(|c| selection.channel.is_none_or(|ch| ch == c.channel));
    for c in problems {
        let (kind, icon, problem) = if c.faulted {
            (
                StatusKind::Error,
                ToolbarIcon::Error,
                "Bus-off or capture fault · presence uncertain",
            )
        } else if c.uncertain() {
            (
                StatusKind::Warning,
                ToolbarIcon::Warning,
                "Channel uncertain · data may be incomplete",
            )
        } else {
            continue;
        };
        let label = if selection.channel.is_some() {
            problem.to_owned()
        } else {
            format!("CAN {} · {problem}", c.channel.get() + 1)
        };
        components::status_with_icon(ui, kind, icon, &label);
    }
    let node = selection.node;
    let tabs = match (selection.channel, node) {
        (None, _) => NETWORK,
        (_, None) => CHANNEL,
        _ => NODE,
    };
    let mut tab = ui
        .ctx()
        .data_mut(|d| d.get_temp::<&'static str>(id).unwrap_or("Overview"));
    if !tabs.contains(&tab) {
        tab = "Overview";
    }
    ui.horizontal_wrapped(|ui| {
        for &name in tabs {
            if components::page_tab(ui, tab == name, name).clicked() {
                tab = name;
            }
        }
    });
    ui.ctx().data_mut(|d| d.insert_temp(id, tab));
    ui.separator();
    let Some(ch) = selection.channel else {
        if tab == "History" {
            diagnostic_history::scoped(ui, snapshot, None, 0, false);
        } else {
            channel_status(ui, view, None, timeout_ms);
            node_table(ui, view, selection, configured, None);
        }
        return;
    };
    let channel = snapshot.channels.iter().find(|c| c.channel == ch);
    match tab {
        "Object Dictionary" => tool(ui, Tool::Dictionary, *selection, *timeout_ms),
        "PDO" => tool(ui, Tool::Pdo, *selection, *timeout_ms),
        "EDS Library" | "EDS / DCF" => tool(ui, Tool::Descriptions, *selection, *timeout_ms),
        "SYNC" => {
            let Some(channel) = channel else {
                components::empty_state(ui, "No SYNC observations.");
                return;
            };
            components::section(ui, None, ToolbarIcon::Pulse, "SYNC", None, |ui| {
                components::property_rows(
                    ui,
                    &[
                        ("Received", channel.sync_rx.to_string()),
                        ("COB-ID", "0x080 (default)".into()),
                    ],
                );
                components::note(
                    ui,
                    "Passive observation of Classic CAN frames with 0 or 1 data byte.",
                );
            });
        }
        "History" | "EMCY" => diagnostic_history::scoped(
            ui,
            snapshot,
            Some(ch),
            node.map_or(0, |n| n.get()),
            tab == "EMCY",
        ),
        _ => {
            let Some(id) = node else {
                channel_status(ui, view, channel, timeout_ms);
                node_table(ui, view, selection, configured, Some(ch));
                return;
            };
            let nodes = nodes(ch.get(), channel, configured.1);
            let Some(node) = nodes.iter().find(|n| n.id == id) else {
                components::empty_state_with_icon(
                    ui,
                    ToolbarIcon::Network,
                    "Node not observed",
                    "Start a hardware measurement to monitor this channel.",
                );
                return;
            };
            egui::ScrollArea::vertical()
                .id_salt("node-overview")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    channel_status(ui, view, channel, timeout_ms);
                    node_cards(ui, view, channel, node);
                    if node.row.is_some() {
                        tool(ui, Tool::Favorites, node_target(ch, id), *timeout_ms);
                    }
                });
        }
    }
}

fn node_target(channel: ChannelId, node: NodeId) -> Selection {
    Selection {
        channel: Some(channel),
        node: Some(node),
    }
}

/// Controller state, non-zero fault counters and the presence timeout.
fn channel_status(
    ui: &mut egui::Ui,
    view: View<'_>,
    channel: Option<&ChannelSnapshot>,
    timeout_ms: &mut u32,
) {
    ui.horizontal_wrapped(|ui| {
        if let Some(channel) = channel {
            let (kind, icon, label) = match channel.bus_state {
                BusState::Unknown => (
                    StatusKind::Neutral,
                    ToolbarIcon::Info,
                    "Bus state not reported",
                ),
                BusState::ErrorActive => (
                    StatusKind::Success,
                    ToolbarIcon::Success,
                    "Bus error-active",
                ),
                BusState::ErrorWarning => (
                    StatusKind::Warning,
                    ToolbarIcon::Warning,
                    "Bus error warning",
                ),
                BusState::ErrorPassive => (
                    StatusKind::Warning,
                    ToolbarIcon::Warning,
                    "Bus error-passive",
                ),
                BusState::BusOff => (StatusKind::Error, ToolbarIcon::Error, "Bus-off"),
            };
            components::status_chip(ui, view.kind(kind), icon, label);
            let counters = [
                (channel.bus_error_frames, "bus errors"),
                (channel.overflow_reports, "overflows"),
                (channel.rejected_frames, "rejected"),
                (channel.malformed, "malformed or discontinuous"),
            ];
            if counters.iter().all(|(count, _)| *count == 0) {
                ui.weak("No capture errors");
            }
            for (count, name) in counters {
                if count > 0 {
                    components::status(ui, StatusKind::Warning, &format!("{count} {name}"));
                }
            }
            ui.separator();
        }
        components::numeric_field(
            ui,
            "Heartbeat timeout",
            egui::DragValue::new(timeout_ms)
                .range(100..=10_000)
                .suffix(" ms"),
        )
        .on_hover_text("A node without a heartbeat for this long is shown as timed out.");
    });
    ui.add_space(4.0);
}

const NODE_COLUMNS: [grid::Column; 7] = [
    grid::column("Node", 40.0, 0.0),
    grid::column("Device", 110.0, 2.0),
    grid::column("State", 122.0, 0.5),
    grid::column("Heartbeat", 122.0, 0.5),
    grid::column("Last EMCY", 150.0, 3.0),
    grid::column("PDO frames", 80.0, 0.5),
    grid::column("SDO req / resp", 90.0, 0.5),
];

/// Every known device, including assigned ones the bus has not shown.
fn node_table(
    ui: &mut egui::Ui,
    view: View<'_>,
    selection: &mut Selection,
    configured: Config<'_>,
    only: Option<ChannelId>,
) {
    let channels = channels(view.snapshot, configured.0);
    let mut rows = Vec::new();
    for &number in channels.keys() {
        let id = ChannelId::new(number);
        if only.is_some_and(|only| only != id) {
            continue;
        }
        let live = view.snapshot.channels.iter().find(|c| c.channel == id);
        rows.extend(
            nodes(number, live, configured.1)
                .into_iter()
                .map(|node| (id, live, node)),
        );
    }
    if rows.is_empty() {
        components::empty_state_with_icon(
            ui,
            ToolbarIcon::Network,
            "No nodes yet",
            "Assign an EDS / DCF to a Node-ID or start a measurement to observe the bus.",
        );
        return;
    }
    let mut columns = Vec::with_capacity(NODE_COLUMNS.len() + 1);
    if only.is_none() {
        columns.push(grid::column("Channel", 100.0, 1.0));
    }
    columns.extend(NODE_COLUMNS);
    let clicked = grid::table(
        ui,
        "node-table",
        &columns,
        rows.len(),
        |_| false,
        |index| {
            let (channel, live, node) = &rows[index];
            let mut cells = Vec::with_capacity(columns.len());
            if only.is_none() {
                cells.push(Cell::text(
                    crate::canopen_panel::nmt_toolbar::channel_label(
                        *channel,
                        channels.get(&channel.get()).copied(),
                    ),
                ));
            }
            let (kind, state) = view.state(*live, node);
            let (age_kind, age) = view.heartbeat(*live, node);
            cells.push(Cell::mono(format!("{:02}", node.id.get())));
            cells.push(Cell::text(node.name()));
            cells.push(Cell::state(kind, state));
            // The state column already names the problem; do not repeat it.
            cells.push(if age_kind == StatusKind::Error {
                Cell::state(age_kind, age)
            } else {
                Cell::text(age)
            });
            cells.push(emergency_cell(view, node.emergency()));
            cells.push(Cell::mono(node.row.map_or_else(
                || "–".into(),
                |row| {
                    row.pdo
                        .rx()
                        .iter()
                        .chain(row.pdo.tx())
                        .fold(0_u64, |sum, count| sum.saturating_add(*count))
                        .to_string()
                },
            )));
            cells.push(Cell::mono(node.row.map_or_else(
                || "–".into(),
                |row| format!("{} / {}", row.sdo_requests, row.sdo_responses),
            )));
            (cells, None)
        },
    );
    components::note(
        ui,
        "Observed candidates · default identifiers do not verify device identity.",
    );
    if let Some((channel, _, node)) = clicked.and_then(|index| rows.get(index)) {
        selection.select_node(*channel, node.id);
        ui.ctx().request_repaint();
    }
}

fn emergency_cell(view: View<'_>, emergency: Option<Emergency>) -> Cell {
    match emergency {
        None => Cell::text("–"),
        Some(e) => {
            let label = format!("0x{:04X} {}", e.code, emergency_description(e.code));
            if e.code < 0x0100 {
                Cell::text(label)
            } else {
                Cell::state(view.kind(StatusKind::Error), label)
            }
        }
    }
}

fn node_cards(
    ui: &mut egui::Ui,
    view: View<'_>,
    channel: Option<&ChannelSnapshot>,
    node: &Node<'_>,
) {
    let state = view.state(channel, node);
    components::card_columns(ui, 2, 340.0, |ui, card| match card {
        0 => {
            components::section(
                ui,
                None,
                ToolbarIcon::Pulse,
                &format!("{:02} {}", node.id.get(), node.name()),
                Some(state),
                |ui| {
                    let report = node.row.and_then(|row| row.report?.heartbeat);
                    components::property_rows(
                        ui,
                        &[
                            (
                                "Last NMT state",
                                report
                                    .map_or("Not reported", |r| text::heartbeat(r.value))
                                    .into(),
                            ),
                            ("Heartbeat", view.heartbeat(channel, node).1),
                            (
                                "Last NMT request",
                                node.row
                                    .and_then(|row| row.command)
                                    .map_or("None observed", text::command)
                                    .into(),
                            ),
                            ("EDS / DCF", node.path.unwrap_or("Not assigned").to_owned()),
                        ],
                    );
                },
            );
            ui.add_space(8.0);
            emergency_card(ui, view, node.emergency());
        }
        _ => {
            pdo_card(ui, node.row);
            ui.add_space(8.0);
            sdo_card(ui, node.row);
        }
    });
    ui.add_space(8.0);
}

fn emergency_card(ui: &mut egui::Ui, view: View<'_>, emergency: Option<Emergency>) {
    let summary = match emergency {
        None => (StatusKind::Neutral, "None observed"),
        Some(e) if e.code < 0x0100 => (StatusKind::Neutral, "Reset"),
        Some(_) => (view.kind(StatusKind::Error), "Error reported"),
    };
    components::section(
        ui,
        None,
        ToolbarIcon::Bolt,
        "Emergency (EMCY)",
        Some(summary),
        |ui| {
            let Some(e) = emergency else {
                ui.weak("No emergency frame in this measurement.");
                return;
            };
            components::property_rows(
                ui,
                &[
                    (
                        "Error code",
                        format!("0x{:04X} · {}", e.code, emergency_description(e.code)),
                    ),
                    (
                        "Error register",
                        format!("0x{:02X} · {}", e.register, error_register_text(e.register)),
                    ),
                    ("Manufacturer", text::hex(&e.manufacturer)),
                ],
            );
        },
    );
}

fn pdo_card(ui: &mut egui::Ui, row: Option<&Row>) {
    components::section(
        ui,
        None,
        ToolbarIcon::Bars,
        "Process data (PDO)",
        None,
        |ui| {
            let Some(row) = row.filter(|row| row.pdo.observed()) else {
                ui.weak("No default PDO 1–4 observed.");
                return;
            };
            ui.spacing_mut().item_spacing.x = 16.0;
            components::table(ui, "pdo-activity", true, |ui| {
                for heading in ["PDO", "Received", "Sent here", "Last data"] {
                    components::table_header(ui, heading);
                }
                ui.end_row();
                // Slots alternate TPDO/RPDO; list TPDO 1–4 before RPDO 1–4.
                for slot in [0, 2, 4, 6, 1, 3, 5, 7] {
                    let Some(last) = row.pdo.latest(slot) else {
                        continue;
                    };
                    ui.label(format!(
                        "{} {}",
                        if slot % 2 == 0 { "TPDO" } else { "RPDO" },
                        slot / 2 + 1
                    ));
                    ui.monospace(row.pdo.rx()[slot].to_string());
                    ui.monospace(row.pdo.tx()[slot].to_string());
                    ui.monospace(text::hex(last.event.value.data()))
                        .on_hover_text(format!(
                            "COB-ID 0x{:03X} · sequence {}",
                            last.event.value.id().raw(),
                            last.event.id.sequence
                        ));
                    ui.end_row();
                }
            });
        },
    );
}

fn sdo_card(ui: &mut egui::Ui, row: Option<&Row>) {
    components::section(
        ui,
        None,
        ToolbarIcon::Table,
        "Service data (SDO)",
        None,
        |ui| {
            let Some(row) = row.filter(|row| row.sdo_requests > 0 || row.sdo_responses > 0) else {
                ui.weak("No default SDO traffic observed.");
                return;
            };
            components::property_rows(
                ui,
                &[(
                    "Requests",
                    format!("{} · {} responses", row.sdo_requests, row.sdo_responses),
                )],
            );
            // These may exceed the card; wrap instead of hiding the evidence.
            if let Some(last) = row.sdo_last {
                ui.weak("Last frame");
                ui.label(super::sdo_text(last));
            }
            ui.weak("Last transfer");
            ui.label(row.transfer.text()).on_hover_text(
                "Reconstructed from matching observed frames; not a verified read or write.",
            );
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(channel: u32, node: u8, path: &str) -> DeviceBinding {
        DeviceBinding {
            channel,
            node,
            path: path.into(),
        }
    }

    #[test]
    fn assigned_devices_are_listed_in_node_order_even_when_unseen() {
        let bindings = [
            binding(0, 9, "devices/lift.eds"),
            binding(1, 3, "devices/other.eds"),
            binding(0, 2, "devices/drive.eds"),
        ];
        let nodes = nodes(0, None, &bindings);
        assert_eq!(nodes.iter().map(|n| n.id.get()).collect::<Vec<_>>(), [2, 9]);
        assert_eq!(nodes[0].name(), "drive");
        let snapshot = Snapshot::default();
        let view = View {
            snapshot: &snapshot,
            running: true,
            timeout: Duration::from_secs(1),
        };
        assert_eq!(
            view.state(None, &nodes[0]),
            (StatusKind::Neutral, "Not seen")
        );
    }

    #[test]
    fn filter_matches_id_name_and_state() {
        let bindings = [binding(0, 9, "devices/Lift_Axis.eds")];
        let nodes = nodes(0, None, &bindings);
        for hit in ["", " 09 ", "lift", "TIMEOUT"] {
            assert!(matches(&nodes[0], "Timeout", hit), "{hit}");
        }
        assert!(!matches(&nodes[0], "Timeout", "drive"));
    }
}
