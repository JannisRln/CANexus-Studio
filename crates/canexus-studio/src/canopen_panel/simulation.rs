//! Virtual CANopen network view. A click on an action is its approval
//! (DEV-DEC-064); the running virtual measurement still decides on it.

use super::{outcome, presence, state, CanopenPanel, ChannelId};
use crate::{
    canopen_description::{access_text, pdo_text, type_text, value_text},
    canopen_live::{
        grid::{self, Cell},
        text,
    },
    canopen_network::{emergency_text, AuditResult, Fault, Network, Row, IDENTITY, POSITION},
    service_link::LiveService,
    toolbar_icons::{icon_button, ToolbarIcon},
};
use canexus_plugin_canopen::canopen::{dictionary::Address, NmtTarget, Presence};
use canexus_studio::design_system::components::{self, ButtonKind, StatusKind};
use eframe::egui;

const POSITION_MAX: u32 = 1000;

const DICTIONARY: [grid::Column; 6] = [
    grid::column("Address", 62.0, 0.0),
    grid::column("Name", 120.0, 3.0),
    grid::column("Type", 90.0, 0.5),
    grid::column("Access", 76.0, 0.3),
    grid::column("PDO", 40.0, 0.3),
    grid::column("File value", 70.0, 1.0),
];

const AUDIT: [grid::Column; 4] = [
    grid::column("Time (ms)", 70.0, 0.0),
    grid::column("Node", 40.0, 0.0),
    grid::column("Object", 62.0, 0.0),
    grid::column("Result", 220.0, 1.0),
];

fn address_text(address: Address) -> String {
    format!("{:04X}:{:02X}", address.index, address.subindex)
}

/// Approve this one click on the running measurement, then perform it.
fn act<T>(
    network: &mut Network,
    service: Option<&LiveService>,
    action: impl FnOnce(&mut Network) -> Result<T, crate::canopen_network::OperationError>,
    success: impl FnOnce(T) -> String,
) -> (bool, String) {
    match network.authorize(true, service) {
        Ok(()) => outcome(action(network), success),
        Err(reason) => (false, format!("Not sent: {reason}")),
    }
}

/// Fixed-height area, so a virtualized table fits into the scrolling page.
fn bounded(ui: &mut egui::Ui, rows: usize, contents: impl FnOnce(&mut egui::Ui)) {
    let height = grid::row_height(ui) * (rows.clamp(1, 8) + 1) as f32 + 4.0;
    let size = egui::vec2(ui.available_width(), height);
    ui.allocate_ui(size, |ui| {
        ui.set_max_height(height);
        contents(ui);
    });
}

fn node_state(row: &Row) -> (StatusKind, &'static str) {
    if !row.connected {
        return (StatusKind::Neutral, "Disconnected");
    }
    match row.presence {
        Presence::Fresh { .. } => (StatusKind::Success, "Alive"),
        Presence::TimedOut { .. } => (StatusKind::Warning, "Timeout"),
        Presence::Unknown | Presence::Uncertain => (StatusKind::Neutral, "Unknown"),
    }
}

impl CanopenPanel {
    pub(super) fn show_simulation(
        &mut self,
        ui: &mut egui::Ui,
        active: bool,
        service: Option<&LiveService>,
    ) {
        let mut back = false;
        let mut reset = false;
        ui.horizontal_wrapped(|ui| {
            back = ui
                .add(icon_button(ToolbarIcon::Older, "Back to network"))
                .clicked();
            components::status_chip(
                ui,
                StatusKind::Info,
                ToolbarIcon::Plugin,
                "Simulation · no hardware transmission",
            );
            if let Ok(network) = &mut self.network {
                ui.label(format!("Virtual time {} ms", network.now().as_millis()));
                if ui
                    .add(icon_button(ToolbarIcon::Newer, "Advance 100 ms"))
                    .clicked()
                {
                    self.message = Some(outcome(network.advance(), |()| {
                        "Virtual time advanced".into()
                    }));
                }
            }
            reset = ui
                .add(icon_button(ToolbarIcon::Reset, "Reset virtual network"))
                .clicked();
        });
        if back {
            self.virtual_nmt.cancel();
            self.show_descriptions = false;
            self.show_live = true;
            return;
        }
        if reset {
            let descriptions = std::mem::take(&mut self.descriptions);
            *self = Self::default();
            self.descriptions = descriptions;
            self.show_live = false;
        }
        let Ok(network) = &mut self.network else {
            components::status_with_icon(
                ui,
                StatusKind::Error,
                ToolbarIcon::Error,
                "The simulated CANopen network could not be created.",
            );
            return;
        };
        let service = service.filter(|_| active);
        network.retain_service(service);
        let available =
            service.is_some_and(|live| live.is_alive() && live.virtual_endpoint.is_some());
        let selection = self.virtual_selection;
        let reachable = match selection.target() {
            Some((_, NmtTarget::Node(node))) => {
                network.rows().any(|row| row.id == node && row.connected)
            }
            Some((_, NmtTarget::All)) => network.rows().any(|row| row.connected),
            None => false,
        };
        let reason = if !available {
            "Start a measurement on a virtual CAN channel"
        } else if selection.channel.is_none() {
            "Select a channel or node below"
        } else {
            "No selected destination is connected"
        };
        if let Some((target, command)) = self.virtual_nmt.show(
            ui,
            (selection, None),
            active,
            available && reachable,
            reason,
            |_| {},
        ) {
            self.message = Some(act(
                network,
                service,
                |network| network.nmt(target, command),
                |()| {
                    format!(
                        "NMT {} sent to {}",
                        text::command(command),
                        text::target(target)
                    )
                },
            ));
        }
        if let Some((success, message)) = &self.message {
            let (kind, icon) = if *success {
                (StatusKind::Success, ToolbarIcon::Success)
            } else {
                (StatusKind::Error, ToolbarIcon::Error)
            };
            components::status_with_icon(ui, kind, icon, message);
        }
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("canopen-network-explorer")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                self.simulated_nodes(ui);
                self.simulated_node(ui, service, available);
            });
    }

    fn simulated_nodes(&mut self, ui: &mut egui::Ui) {
        let Ok(network) = &self.network else { return };
        let rows: Vec<_> = network.rows().collect();
        let mut selected = None;
        let all = self.virtual_selection.channel.is_some() && self.virtual_selection.node.is_none();
        if ui
            .selectable_label(all, "CAN 1 — all virtual nodes")
            .clicked()
        {
            selected = Some(None);
        }
        components::card_columns(ui, rows.len(), 300.0, |ui, index| {
            let row = &rows[index];
            let title = format!("Simulated device {}", row.id.get());
            components::section(
                ui,
                None,
                ToolbarIcon::Pulse,
                &title,
                Some(node_state(row)),
                |ui| {
                    if ui
                        .selectable_label(
                            self.virtual_selection.node == Some(row.id),
                            format!("Node {}", row.id.get()),
                        )
                        .on_hover_text("Select this node")
                        .clicked()
                    {
                        selected = Some(Some(row.id));
                    }
                    let heartbeat = row.snapshot.and_then(|snapshot| snapshot.heartbeat);
                    let emergency = row.snapshot.and_then(|snapshot| snapshot.emergency);
                    components::property_rows(
                        ui,
                        &[
                            (
                                "NMT state",
                                state(heartbeat.map(|report| report.value)).into(),
                            ),
                            ("Heartbeat", presence(row.presence)),
                            (
                                "Last NMT request",
                                row.nmt_request.map_or("–", text::command).into(),
                            ),
                            (
                                "TPDO 1",
                                format!(
                                    "{} · {} frames",
                                    row.last_pdo.map_or_else(|| "–".into(), value_text),
                                    row.pdo_frames
                                ),
                            ),
                            ("SDO", format!("{} frames", row.sdo_frames)),
                            (
                                "Last EMCY",
                                emergency.map_or_else(
                                    || "None".into(),
                                    |event| emergency_text(event.value),
                                ),
                            ),
                        ],
                    );
                },
            );
        });
        if let Some(node) = selected {
            match node {
                Some(node) => self.virtual_selection.select_node(ChannelId::new(0), node),
                None => self.virtual_selection.select_channel(ChannelId::new(0)),
            }
            self.message = None;
            self.write.clear();
            self.fault = Fault::None;
        }
    }

    fn simulated_node(
        &mut self,
        ui: &mut egui::Ui,
        service: Option<&LiveService>,
        available: bool,
    ) {
        let Some(node) = self.virtual_selection.node else {
            ui.weak("Select a node to read and write its objects or to simulate faults.");
            return;
        };
        let Ok(network) = &mut self.network else {
            return;
        };
        let Some(connected) = network
            .rows()
            .find(|row| row.id == node)
            .map(|row| row.connected)
        else {
            return;
        };
        let enabled = available && network.reachable(node);
        let message = &mut self.message;
        components::card_columns(ui, 2, 340.0, |ui, card| {
            if card == 0 {
                let title = format!("SDO {} · node {}", address_text(self.address), node.get());
                components::section(ui, None, ToolbarIcon::Table, &title, None, |ui| {
                    // A card column justifies its direct children; keep button size.
                    let small = |ui: &mut egui::Ui, label: &str, enabled| {
                        ui.horizontal(|ui| {
                            components::button(ui, ButtonKind::Primary, label, enabled).clicked()
                        })
                        .inner
                    };
                    if small(ui, "Read SDO", enabled) {
                        *message = Some(act(
                            network,
                            service,
                            |network| network.read(node, self.address),
                            |value| format!("SDO upload verified: {value}"),
                        ));
                    }
                    let writable = self.address == POSITION;
                    components::form_row(ui, "New value", |ui, label| {
                        ui.add_enabled(
                            writable,
                            egui::TextEdit::singleline(&mut self.write)
                                .hint_text(format!("0–{POSITION_MAX}"))
                                .desired_width(90.0)
                                .char_limit(10),
                        )
                        .labelled_by(label);
                    });
                    let value = self
                        .write
                        .parse::<u32>()
                        .ok()
                        .filter(|value| *value <= POSITION_MAX);
                    if small(
                        ui,
                        "Write and verify",
                        enabled && writable && value.is_some(),
                    ) {
                        if let Some(value) = value {
                            let fault = self.fault;
                            *message = Some(act(
                                network,
                                service,
                                |network| network.write(node, self.address, value, fault),
                                |report| {
                                    format!(
                                        "Node {} {}: before {}, requested {}, verified {}",
                                        report.node.get(),
                                        address_text(report.address),
                                        report.before,
                                        report.requested,
                                        report.readback
                                    )
                                },
                            ));
                        }
                    }
                    components::note(
                        ui,
                        if !available {
                            "Start a measurement on a virtual CAN channel to read or write."
                        } else if !enabled {
                            "The node must be connected and not stopped."
                        } else if !writable {
                            "This object is read only."
                        } else {
                            "After a failed write the value may still have changed. Read it again."
                        },
                    );
                });
            } else {
                components::section(
                    ui,
                    None,
                    ToolbarIcon::Warning,
                    "Simulate faults",
                    None,
                    |ui| {
                        components::form_row(ui, "On next write", |ui, _| {
                            ui.selectable_value(&mut self.fault, Fault::None, "None");
                            ui.selectable_value(&mut self.fault, Fault::Disconnect, "Disconnect");
                            ui.selectable_value(&mut self.fault, Fault::LostAck, "Lost ACK");
                        });
                        components::form_row(ui, "Emergency", |ui, _| {
                            if components::button(ui, ButtonKind::Secondary, "Send EMCY", connected)
                                .clicked()
                            {
                                *message = Some(outcome(network.emergency(node, false), |()| {
                                    "Virtual emergency observed".into()
                                }));
                            }
                            if components::button(
                                ui,
                                ButtonKind::Secondary,
                                "Clear EMCY",
                                connected,
                            )
                            .clicked()
                            {
                                *message = Some(outcome(network.emergency(node, true), |()| {
                                    "Virtual emergency reset observed".into()
                                }));
                            }
                        });
                        components::form_row(ui, "Unknown object", |ui, _| {
                            if components::button(
                                ui,
                                ButtonKind::Secondary,
                                "Read 2999:00",
                                enabled,
                            )
                            .clicked()
                            {
                                *message = Some(act(
                                    network,
                                    service,
                                    |network| network.read(node, Address::new(0x2999, 0)),
                                    |value| format!("Unexpected read: {value}"),
                                ));
                            }
                        });
                        components::form_row(ui, "Connection", |ui, _| {
                            let label = if connected {
                                "Disconnect node"
                            } else {
                                "Reconnect node"
                            };
                            if components::button(ui, ButtonKind::Secondary, label, true).clicked()
                            {
                                *message = Some(if connected {
                                    outcome(network.disconnect(node), |()| {
                                        "Node disconnected".into()
                                    })
                                } else {
                                    outcome(network.reconnect(node), |()| "Node reconnected".into())
                                });
                            }
                        });
                    },
                );
            }
        });
        if let Some(description) = network.description(node) {
            components::section(
                ui,
                None,
                ToolbarIcon::Table,
                "Object Dictionary (simulated EDS)",
                None,
                |ui| {
                    components::text_field(
                        ui,
                        "Virtual object filter",
                        egui::TextEdit::singleline(&mut self.filter)
                            .hint_text("Search index or name")
                            .char_limit(128),
                        false,
                    );
                    let filter = self.filter.to_ascii_lowercase();
                    let objects: Vec<_> = description
                        .objects()
                        .filter(|object| {
                            address_text(object.address)
                                .to_ascii_lowercase()
                                .contains(&filter)
                                || object.name.to_ascii_lowercase().contains(&filter)
                        })
                        .collect();
                    bounded(ui, objects.len(), |ui| {
                        let clicked = grid::table(
                            ui,
                            "simulated-dictionary",
                            &DICTIONARY,
                            objects.len(),
                            |index| objects[index].address == self.address,
                            |index| {
                                let object = objects[index];
                                let value = match description.value(object.address) {
                                    Ok(Some(value)) => Cell::mono(value_text(value)),
                                    Ok(None) => Cell::text("–"),
                                    Err(_) => Cell::state(StatusKind::Error, "Invalid"),
                                };
                                (
                                    vec![
                                        Cell::mono(address_text(object.address)),
                                        Cell::text(object.name.as_str()),
                                        Cell::text(type_text(object.type_code)),
                                        Cell::text(access_text(object.access)),
                                        Cell::text(pdo_text(object.pdo)),
                                        value,
                                    ],
                                    None,
                                )
                            },
                        );
                        // The virtual server only implements these two objects.
                        if let Some(address) = clicked
                            .map(|index| objects[index].address)
                            .filter(|address| [POSITION, IDENTITY].contains(address))
                        {
                            self.address = address;
                            self.write.clear();
                        }
                    });
                    components::note(
                        ui,
                        "The simulated node answers for 2000:00 and 2001:00. Other rows come from the EDS only.",
                    );
                },
            );
        }
        let history: Vec<_> = network.history().rev().copied().collect();
        components::section(
            ui,
            None,
            ToolbarIcon::Table,
            "SDO log (latest 128)",
            None,
            |ui| {
                if history.is_empty() {
                    ui.weak("No SDO access yet.");
                    return;
                }
                bounded(ui, history.len(), |ui| {
                    grid::table(
                        ui,
                        "simulated-audit",
                        &AUDIT,
                        history.len(),
                        |_| false,
                        |index| {
                            let entry = history[index];
                            (
                                vec![
                                    Cell::mono(entry.at.as_millis().to_string()),
                                    Cell::text(entry.node.get().to_string()),
                                    Cell::mono(address_text(entry.address)),
                                    audit_cell(entry.result),
                                ],
                                None,
                            )
                        },
                    );
                });
            },
        );
    }
}

fn audit_cell(result: AuditResult) -> Cell {
    match result {
        AuditResult::Read(Ok(value)) => Cell::state(StatusKind::Success, format!("Read {value}")),
        AuditResult::Read(Err(error)) => {
            Cell::state(StatusKind::Error, format!("Read failed: {error}"))
        }
        AuditResult::Write {
            result: Ok(report), ..
        } => Cell::state(
            StatusKind::Success,
            format!("Wrote {}, was {}", report.readback, report.before),
        ),
        AuditResult::Write {
            requested,
            fault,
            result: Err(error),
        } => {
            let fault = match fault {
                Fault::None => "",
                Fault::Disconnect => " (simulated disconnect)",
                Fault::LostAck => " (simulated lost ACK)",
            };
            Cell::state(
                StatusKind::Error,
                format!("Write {requested} not verified{fault}: {error}"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canopen_network::OperationError;

    #[test]
    fn a_click_approves_itself_only_on_a_running_virtual_measurement() {
        let node = canexus_plugin_canopen::canopen::NodeId::new(1).unwrap();
        let mut network = Network::new().unwrap();
        let read = |network: &mut Network| network.read(node, POSITION);
        let (ok, text) = act(&mut network, None, read, |v| v.to_string());
        assert!(!ok && text.starts_with("Not sent: "), "{text}");
        assert_eq!(read(&mut network), Err(OperationError::Unauthorized));

        let rig = crate::tx_service::tests::sdo_rig();
        let live = Some(&rig.live);
        assert_eq!(
            act(&mut network, live, read, |v| v.to_string()),
            (true, "1".into())
        );
        network.disconnect(node).unwrap();
        assert!(!network.reachable(node));
        network.reconnect(node).unwrap();
        assert!(network.reachable(node) && !network.authorized());
        assert_eq!(
            act(&mut network, live, read, |v| v.to_string()),
            (true, "1".into())
        );
        network.retain_service(None);
        assert_eq!(read(&mut network), Err(OperationError::Unauthorized));
    }

    #[test]
    fn simulation_renders_in_both_themes_and_narrow_docks() {
        for (theme, width) in [(egui::Theme::Dark, 1200.0), (egui::Theme::Light, 420.0)] {
            let context = egui::Context::default();
            context.set_theme(theme);
            let mut panel = CanopenPanel {
                show_live: false,
                ..CanopenPanel::default()
            };
            panel.virtual_selection.select_node(
                ChannelId::new(0),
                canexus_plugin_canopen::canopen::NodeId::new(1).unwrap(),
            );
            let rig = crate::tx_service::tests::sdo_rig();
            let input = || egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 900.0),
                )),
                ..Default::default()
            };
            for _ in 0..2 {
                let mut output = context.run_ui(input(), |ui| {
                    panel.show_simulation(ui, true, Some(&rig.live));
                });
                output.textures_delta.clear();
            }
            // Drawing the view must not approve or send anything.
            let network = panel.network.as_ref().unwrap();
            assert!(!network.authorized());
            assert_eq!(network.history().count(), 0);
        }
    }

    #[test]
    fn failures_use_operator_wording() {
        let (ok, text) = outcome(Err::<(), _>(OperationError::Busy), |()| String::new());
        assert!(!ok);
        assert_eq!(text, "Not verified: the measurement was busy");
    }
}
