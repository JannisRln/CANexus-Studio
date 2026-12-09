//! Dockable CANopen network explorer using a separate virtual controller.

use canexus_plugin_canopen::canopen::{
    dictionary::Address, Heartbeat, NmtCommand, NmtTarget, NodeId, Presence,
};
use eframe::egui;
use serde::{Deserialize, Serialize};

mod live_read;

use crate::capture::TxLink;
use crate::send_engine::canopen::SdoStatus;

use crate::canopen_description::{
    binding::{valid_bindings, DeviceBinding},
    DescriptionWorkbench,
};
use crate::canopen_network::{
    emergency_text, AuditResult, Fault, Network, OperationError, IDENTITY, POSITION,
};
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ViewPreferences {
    pub(crate) node: u8,
    pub(crate) index: u16,
    pub(crate) subindex: u8,
    pub(crate) filter: String,
    pub(crate) descriptions: bool,
    pub(crate) live: bool,
    pub(crate) timeout_ms: u32,
    pub(crate) bindings: Vec<DeviceBinding>,
    #[serde(skip)]
    pub(crate) project_dir: Option<PathBuf>,
}

impl Default for ViewPreferences {
    fn default() -> Self {
        Self {
            node: 1,
            index: POSITION.index,
            subindex: POSITION.subindex,
            filter: String::new(),
            descriptions: false,
            live: false,
            timeout_ms: 1000,
            bindings: Vec::new(),
            project_dir: None,
        }
    }
}

impl ViewPreferences {
    pub(crate) fn valid(&self) -> bool {
        (1..=127).contains(&self.node)
            && self.filter.chars().count() <= 128
            && !(self.descriptions && self.live)
            && (100..=10_000).contains(&self.timeout_ms)
            && valid_bindings(&self.bindings)
    }
}

pub(crate) struct CanopenPanel {
    network: Result<Network, OperationError>,
    selected: u8,
    address: Address,
    write: String,
    fault: Fault,
    message: Option<(bool, String)>,
    filter: String,
    descriptions: DescriptionWorkbench,
    show_descriptions: bool,
    show_live: bool,
    live_timeout_ms: u32,
    live_read: live_read::Form,
    nmt_all: bool,
    nmt_confirm: bool,
    nmt_command: NmtCommand,
}

impl Default for CanopenPanel {
    fn default() -> Self {
        Self {
            network: Network::new(),
            selected: 1,
            address: POSITION,
            write: String::new(),
            fault: Fault::None,
            message: None,
            filter: String::new(),
            descriptions: DescriptionWorkbench::default(),
            show_descriptions: false,
            show_live: false,
            live_timeout_ms: 1000,
            live_read: live_read::Form::default(),
            nmt_all: false,
            nmt_confirm: false,
            nmt_command: NmtCommand::Start,
        }
    }
}

fn state(state: Option<Heartbeat>) -> &'static str {
    match state {
        Some(Heartbeat::BootUp) => "Boot-up",
        Some(Heartbeat::Stopped) => "Stopped",
        Some(Heartbeat::Operational) => "Operational",
        Some(Heartbeat::PreOperational) => "Pre-operational",
        None => "Unknown",
    }
}

fn presence(presence: Presence) -> String {
    match presence {
        Presence::Fresh { age } => format!("Fresh ({} ms)", age.as_millis()),
        Presence::TimedOut { age } => format!("Timeout ({} ms)", age.as_millis()),
        Presence::Unknown => "Unknown".into(),
        Presence::Uncertain => "Uncertain".into(),
    }
}

fn outcome<T>(
    result: Result<T, OperationError>,
    success: impl FnOnce(T) -> String,
) -> (bool, String) {
    match result {
        Ok(value) => (true, success(value)),
        Err(error) => (false, format!("Not verified: {error:?}")),
    }
}

impl CanopenPanel {
    pub(crate) fn view_preferences(&self) -> ViewPreferences {
        ViewPreferences {
            node: self.selected,
            index: self.address.index,
            subindex: self.address.subindex,
            filter: self.filter.clone(),
            descriptions: self.show_descriptions,
            live: self.show_live,
            timeout_ms: self.live_timeout_ms,
            bindings: self.descriptions.bindings().to_vec(),
            project_dir: self.descriptions.project_dir(),
        }
    }

    /// Only view settings are restored; the shared network and live session stay intact.
    pub(crate) fn restore_view_preferences(&mut self, preferences: ViewPreferences) {
        self.selected = preferences.node;
        self.address = Address::new(preferences.index, preferences.subindex);
        self.filter = preferences.filter;
        self.show_descriptions = preferences.descriptions;
        self.show_live = preferences.live;
        self.live_timeout_ms = preferences.timeout_ms;
        self.descriptions.restore_bindings(preferences.project_dir, preferences.bindings);
        self.reset_live_session();
    }

    /// Clear ephemeral physical TX consent on a new capture.
    pub(crate) fn reset_live_session(&mut self) {
        self.live_read.reset_session();
        self.nmt_all = false;
        self.nmt_confirm = false;
        self.descriptions.reset_live_pdo();
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        live: &crate::canopen_live::Snapshot,
        active: bool,
        read_status: &SdoStatus,
        tx: Option<&TxLink>,
        service: Option<&crate::service_link::LiveService>,
    ) {
        ui.heading("CANopen");
        ui.horizontal_wrapped(|ui| {
            if ui
                .selectable_label(
                    !self.show_descriptions && !self.show_live,
                    "Simulation",
                )
                .clicked()
            {
                self.show_live = false;
                self.show_descriptions = false;
            }
            if ui
                .selectable_label(self.show_descriptions, "Device setup")
                .clicked()
            {
                self.show_live = false;
                self.show_descriptions = true;
            }
            if ui
                .selectable_label(self.show_live, "Live network")
                .clicked()
            {
                self.show_descriptions = false;
                self.show_live = true;
            }
        });
        if self.show_live {
            self.descriptions.poll();
            ui.collapsing("Assigned devices", |ui| {
                self.descriptions.show_bindings(ui);
                if ui.button("Manage EDS/DCF assignments").clicked() {
                    self.show_live = false;
                    self.show_descriptions = true;
                }
            });
            ui.collapsing("Object Dictionary · SDO read / write", |ui| {
                self.live_read.show(
                    ui,
                    tx,
                    read_status,
                    &mut self.descriptions,
                    self.live_timeout_ms,
                );
            });
            ui.collapsing("Process data · PDO inspector", |ui| {
                self.descriptions.show_live_pdo(ui, live, active);
            });
            crate::canopen_live::show(ui, live, active, &mut self.live_timeout_ms);
            return;
        }
        if self.show_descriptions {
            self.descriptions.show(ui);
            return;
        }
        egui::ScrollArea::both()
            .id_salt("canopen-network-explorer")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.heading("CANopen Network Explorer");
                ui.label("Virtual network only — no hardware transmission or project file changes.");
                if ui.button("Reset virtual network").clicked() {
                    let descriptions = std::mem::take(&mut self.descriptions);
                    *self = Self::default();
                    self.descriptions = descriptions;
                }
                let Ok(network) = &mut self.network else {
                    ui.colored_label(ui.visuals().error_fg_color, "Unable to initialize the virtual CANopen fixture.");
                    return;
                };
                ui.horizontal(|ui| {
                    ui.label(format!("Virtual time: {} ms", network.now().as_millis()));
                    if ui.button("Advance 100 ms").clicked() {
                        self.message = Some(outcome(network.advance(), |()| "Virtual time advanced.".into()));
                    }
                });
                network.retain_service(service);
                let available = service.is_some_and(|live| live.is_alive() && live.virtual_endpoint.is_some());
                if !available {
                    ui.label("Start a virtual capture to authorize virtual NMT and SDO.");
                }
                let mut authorized = available && network.authorized();
                if ui.add_enabled(available, egui::Checkbox::new(&mut authorized, "Authorize virtual NMT and SDO")).changed() {
                    self.message = network.authorize(authorized, service).err()
                        .map(|reason| (false, format!("Not authorized: {reason}")));
                }
                ui.separator();
                ui.strong("Network nodes");
                egui::Grid::new("canopen-nodes")
                    .striped(true)
                    .show(ui, |ui| {
                        for heading in ["Node", "State (reported)", "Heartbeat", "NMT request", "SDO frames", "TPDO frames", "Last TPDO"] {
                            ui.strong(heading);
                        }
                        ui.end_row();
                        for row in network.rows() {
                            if ui.selectable_label(self.selected == row.id.get(), format!("Node {}", row.id.get())).clicked() {
                                self.selected = row.id.get();
                                self.nmt_confirm = false;
                                self.message = None;
                                self.write.clear();
                                self.fault = Fault::None;
                            }
                            let heartbeat = row.snapshot.and_then(|snapshot| snapshot.heartbeat);
                            ui.label(state(heartbeat.map(|report| report.value)));
                            ui.label(presence(row.presence));
                            ui.label(format!("{:?}", row.nmt_request));
                            ui.label(row.sdo_frames.to_string());
                            ui.label(row.pdo_frames.to_string());
                            ui.label(format!("{:?}", row.last_pdo));
                            ui.end_row();
                        }
                    });
                let Some(node) = NodeId::new(self.selected) else { return; };
                let Some(row) = network.rows().find(|row| row.id == node) else { return; };
                ui.separator();
                ui.strong(format!("Selected node {}", node.get()));
                ui.label(if row.connected { "Virtual device connected" } else { "Virtual device disconnected" });
                if let Some(emergency) = row.snapshot.and_then(|snapshot| snapshot.emergency) {
                    ui.label(format!("Last EMCY: {} · sequence {}", emergency_text(emergency.value), emergency.event.sequence));
                } else {
                    ui.label("Last EMCY: none observed");
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(row.connected, egui::Button::new("Inject virtual EMCY")).clicked() {
                        self.message = Some(outcome(network.emergency(node, false), |()| "Virtual emergency observed.".into()));
                    }
                    if ui.add_enabled(row.connected, egui::Button::new("Inject EMCY reset")).clicked() {
                        self.message = Some(outcome(network.emergency(node, true), |()| "Virtual emergency reset observed.".into()));
                    }
                    if row.connected {
                        if ui.button("Disconnect virtual node").clicked() {
                            self.message = Some(outcome(network.disconnect(node), |()| "Disconnected; authorization revoked.".into()));
                        }
                    } else if ui.button("Reconnect virtual node").clicked() {
                        self.message = Some(outcome(network.reconnect(node), |()| "Reconnected; authorize again.".into()));
                    }
                });
                ui.group(|ui| {
                    ui.strong("Network management (NMT)");
                    let previous = (self.nmt_all, self.nmt_command);
                    ui.horizontal_wrapped(|ui| {
                        ui.selectable_value(&mut self.nmt_all, false, format!("Node {}", node.get()));
                        ui.selectable_value(&mut self.nmt_all, true, "All nodes (broadcast)");
                        egui::ComboBox::from_id_salt("virtual-nmt-command")
                            .selected_text(format!("{:?}", self.nmt_command))
                            .show_ui(ui, |ui| {
                                for (command, label) in [
                                    (NmtCommand::Start, "Start"),
                                    (NmtCommand::Stop, "Stop"),
                                    (NmtCommand::EnterPreOperational, "Pre-operational"),
                                    (NmtCommand::ResetNode, "Reset node"),
                                    (NmtCommand::ResetCommunication, "Reset communication"),
                                ] {
                                    ui.selectable_value(&mut self.nmt_command, command, label);
                                }
                            });
                    });
                    if previous != (self.nmt_all, self.nmt_command) || !available || !network.authorized() {
                        self.nmt_confirm = false;
                    }
                    if self.nmt_all {
                        ui.checkbox(&mut self.nmt_confirm, "Confirm broadcast to every connected virtual node");
                    }
                    let target = if self.nmt_all { NmtTarget::All } else { NmtTarget::Node(node) };
                    let reachable = if self.nmt_all { network.rows().any(|row| row.connected) } else { row.connected };
                    let enabled = available && network.authorized() && reachable && (!self.nmt_all || self.nmt_confirm);
                    if ui.add_enabled(enabled, egui::Button::new("Send NMT")).clicked() {
                        self.message = Some(outcome(network.nmt(target, self.nmt_command), |()| "NMT frame delivered to virtual network. Check each node's reported heartbeat.".into()));
                        self.nmt_confirm = false;
                    }
                });
                ui.separator();
                ui.strong("Object Dictionary — bundled EDS");
                let label = ui.label("Virtual object filter");
                ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Filter address or name").char_limit(128)).labelled_by(label.id);
                if let Some(description) = network.description(node) {
                    egui::Grid::new("canopen-dictionary")
                        .striped(true)
                        .show(ui, |ui| {
                            for label in ["Address", "Name", "Type", "Access", "PDO", "EDS default"] {
                                ui.strong(label);
                            }
                            ui.end_row();
                            let filter = self.filter.to_ascii_lowercase();
                            for object in description.objects() {
                                let address = format!("{:04X}:{:02X}", object.address.index, object.address.subindex);
                                if !address.to_ascii_lowercase().contains(&filter) && !object.name.to_ascii_lowercase().contains(&filter) {
                                    continue;
                                }
                                let editable = object.address == POSITION || object.address == IDENTITY;
                                if ui.add_enabled(editable, egui::Button::selectable(self.address == object.address, &address)).clicked() {
                                    self.address = object.address;
                                    self.message = None;
                                    self.write.clear();
                                }
                                ui.label(&object.name);
                                ui.label(format!("0x{:04X}", object.type_code));
                                ui.label(format!("{:?}", object.access));
                                ui.label(format!("{:?}", object.pdo));
                                ui.label(format!("{:?}", description.value(object.address)));
                                ui.end_row();
                            }
                        });
                }
                ui.label("Communication and PDO mapping rows are descriptive. The virtual server exposes 2000:00 and 2001:00.");
                ui.separator();
                ui.strong(format!("SDO 0x{:04X}:{:02X}", self.address.index, self.address.subindex));
                let enabled = available && network.ready_for_sdo(node);
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(enabled, egui::Button::new("Read SDO")).clicked() {
                        self.message = Some(outcome(network.read(node, self.address), |value| format!("SDO upload verified: {value}")));
                    }
                    if ui.add_enabled(enabled, egui::Button::new("Test unknown-object abort")).clicked() {
                        self.message = Some(outcome(network.read(node, Address::new(0x2999, 0)), |value| format!("Unexpected read: {value}")));
                    }
                });
                ui.label("Position range: 0–1000; identity is read-only.");
                let label = ui.label("Virtual SDO value");
                ui.add(egui::TextEdit::singleline(&mut self.write).hint_text("Unsigned decimal value").char_limit(10)).labelled_by(label.id);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Simulated fault:");
                    ui.selectable_value(&mut self.fault, Fault::None, "None");
                    ui.selectable_value(&mut self.fault, Fault::Disconnect, "Disconnect");
                    ui.selectable_value(&mut self.fault, Fault::LostAck, "Lost ACK");
                });
                let value = self.write.parse::<u32>().ok().filter(|value| *value <= 1000);
                if ui.add_enabled(enabled && self.address == POSITION && value.is_some(), egui::Button::new("Write SDO and verify readback")).clicked() {
                    if let Some(value) = value {
                        self.message = Some(outcome(network.write(node, self.address, value, self.fault), |report| {
                            format!("Node {} {:04X}:{:02X}: before {}, requested {}, verified {}", report.node.get(), report.address.index, report.address.subindex, report.before, report.requested, report.readback)
                        }));
                    }
                }
                if let Some((success, message)) = &self.message {
                    if *success {
                        ui.label(message);
                    } else {
                        ui.colored_label(ui.visuals().error_fg_color, message);
                        ui.label("A failed or lost acknowledgement does not prove that the value is unchanged. Read again before retrying.");
                    }
                }
                ui.separator();
                ui.strong("SDO session audit (latest 128 attempts)");
                egui::Grid::new("canopen-audit").striped(true).show(ui, |ui| {
                    for label in ["Time (ms)", "Node", "Object", "Result"] {
                        ui.strong(label);
                    }
                    ui.end_row();
                    for entry in network.history().rev() {
                        ui.label(entry.at.as_millis().to_string());
                        ui.label(entry.node.get().to_string());
                        ui.label(format!("{:04X}:{:02X}", entry.address.index, entry.address.subindex));
                        match entry.result {
                            AuditResult::Read(Ok(value)) => { ui.label(format!("Read verified: {value}")); }
                            AuditResult::Read(Err(error)) => { ui.colored_label(ui.visuals().error_fg_color, format!("Read failed: {error:?}")); }
                            AuditResult::Write { result: Ok(report), .. } => {
                                ui.label(format!("Write verified: {} → {}", report.before, report.readback));
                            }
                            AuditResult::Write { requested, fault, result: Err(error) } => {
                                ui.colored_label(ui.visuals().error_fg_color, format!("Write {requested}, {fault:?}: not verified ({error:?})"));
                            }
                        }
                        ui.end_row();
                    }
                });
            });
    }
}


#[cfg(test)]
mod preference_tests {
    use super::*;

    #[test]
    fn device_bindings_round_trip_without_absolute_paths_or_permissions() {
        let preferences = ViewPreferences {
            project_dir: Some(PathBuf::from("machine-specific")),
            bindings: vec![DeviceBinding {
                channel: 0,
                node: 5,
                path: "devices/drive.eds".into(),
            }],
            ..ViewPreferences::default()
        };
        assert!(preferences.valid());
        let serialized = serde_json::to_string(&preferences).unwrap();
        assert!(!serialized.contains("machine-specific"));
        assert!(!serialized.contains("consent"));
        let restored: ViewPreferences = serde_json::from_str(&serialized).unwrap();
        assert!(restored.valid());
        assert_eq!(restored.bindings, preferences.bindings);
        assert!(restored.project_dir.is_none());
    }
}
