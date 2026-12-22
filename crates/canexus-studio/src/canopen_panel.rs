//! Dockable CANopen network explorer using a separate virtual controller.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use canexus_plugin_canopen::canopen::{
    dictionary::Address, Heartbeat, NmtTarget, NodeId, Presence,
};
use canexus_studio::design_system::{
    self,
    components::{self, StatusKind},
};
use eframe::egui;
use serde::{Deserialize, Serialize};

mod live_read;
pub(crate) mod nmt_toolbar;
mod simulation;

use canexus_core::event::ChannelId;
use nmt_toolbar::{Selection, Toolbar};

use crate::canopen_live::text;
use crate::capture::TxLink;
use crate::send_engine::{canopen::SdoStatus, nmt, TxCommand};

use crate::canopen_description::{
    binding::{valid_bindings, DeviceBinding},
    DescriptionWorkbench,
};
use crate::canopen_network::{Fault, Network, OperationError, POSITION};
use std::{path::PathBuf, time::Duration};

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
            node: 0,
            index: POSITION.index,
            subindex: POSITION.subindex,
            filter: String::new(),
            descriptions: false,
            live: true,
            timeout_ms: 1000,
            bindings: Vec::new(),
            project_dir: None,
        }
    }
}

impl ViewPreferences {
    pub(crate) fn valid(&self) -> bool {
        self.node <= 127
            && self.filter.chars().count() <= 128
            && !(self.descriptions && self.live)
            && (100..=10_000).contains(&self.timeout_ms)
            && valid_bindings(&self.bindings)
    }
}

pub(crate) struct CanopenPanel {
    network: Result<Network, OperationError>,
    virtual_selection: Selection,
    live_selection: Selection,
    bound_selection: Selection,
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
    virtual_nmt: Toolbar,
    live_nmt: Toolbar,
    nmt_serial: u64,
    pending_nmt: Option<nmt::Request>,
    nmt_status: nmt::Status,
    nmt_notice: Option<String>,
}

impl Default for CanopenPanel {
    fn default() -> Self {
        Self {
            network: Network::new(),
            virtual_selection: Selection::default(),
            live_selection: Selection::default(),
            bound_selection: Selection::default(),
            address: POSITION,
            write: String::new(),
            fault: Fault::None,
            message: None,
            filter: String::new(),
            descriptions: DescriptionWorkbench::default(),
            show_descriptions: false,
            show_live: true,
            live_timeout_ms: 1000,
            live_read: live_read::Form::default(),
            virtual_nmt: Toolbar::default(),
            live_nmt: Toolbar::default(),
            nmt_serial: 0,
            pending_nmt: None,
            nmt_status: nmt::Status::default(),
            nmt_notice: None,
        }
    }
}

fn state(state: Option<Heartbeat>) -> &'static str {
    state.map_or("Unknown", text::heartbeat)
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
        Err(error) => (false, format!("Not verified: {error}")),
    }
}

impl CanopenPanel {
    pub(crate) fn view_preferences(&self) -> ViewPreferences {
        ViewPreferences {
            node: self.virtual_selection.node.map_or(0, NodeId::get),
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

    /// EDS/DCF assignments currently shown in this explorer.
    pub(crate) fn device_bindings(&self) -> &[DeviceBinding] {
        self.descriptions.bindings()
    }

    /// Whether the user imported an assigned description since the last call.
    pub(crate) fn take_reimported(&mut self) -> bool {
        self.descriptions.take_reimported()
    }

    /// Only view settings are restored; the shared network and live session stay intact.
    pub(crate) fn restore_view_preferences(&mut self, preferences: ViewPreferences) {
        self.address = Address::new(preferences.index, preferences.subindex);
        self.filter = preferences.filter;
        self.show_descriptions = preferences.descriptions;
        self.show_live = preferences.live;
        self.live_timeout_ms = preferences.timeout_ms;
        self.descriptions
            .restore_bindings(preferences.project_dir, preferences.bindings);
        self.reset_live_session();
        if let Some(node) = NodeId::new(preferences.node) {
            self.virtual_selection.select_node(ChannelId::new(0), node);
        }
    }

    /// Clear ephemeral physical TX consent on a new capture.
    pub(crate) fn reset_live_session(&mut self) {
        self.live_read.reset_session();
        self.virtual_selection = Selection::default();
        self.live_selection = Selection::default();
        self.bound_selection = Selection::default();
        self.virtual_nmt = Toolbar::default();
        self.live_nmt = Toolbar::default();
        self.pending_nmt = None;
        self.nmt_status = nmt::Status::default();
        self.nmt_notice = None;
        self.descriptions.reset_live_pdo();
    }

    fn show_physical_nmt(
        &mut self,
        ui: &mut egui::Ui,
        live: &crate::canopen_live::Snapshot,
        name: Option<&str>,
        active: bool,
        read_status: &SdoStatus,
        tx: Option<&TxLink>,
    ) {
        let selection = self.live_selection.target();
        let physical_ready = tx.is_some_and(|link| {
            link.target().is_physical()
                && link.canopen_armed()
                && selection.is_some_and(|(channel, _)| {
                    link.target().channel_problem(channel.get()).is_none()
                })
        });
        let timeout = Duration::from_millis(u64::from(self.live_timeout_ms));
        let destination_ready = selection
            .is_some_and(|(channel, target)| live.nmt_destination_ready(channel, target, timeout));
        let busy = self.pending_nmt.is_some() || self.nmt_status.busy() || read_status.busy();
        let permitted = physical_ready && destination_ready && !busy;
        let reason = if busy {
            "Wait for the current CANopen operation"
        } else if selection.is_none() {
            "Select a channel or node below"
        } else if !physical_ready {
            "Selected channel is not ready for physical TX"
        } else {
            "Require a healthy channel and fresh selected-node heartbeat"
        };
        if let Some((target, command)) = self.live_nmt.show(
            ui,
            (self.live_selection, name),
            active,
            permitted,
            reason,
            |ui| {
                ui.menu_button("Network", |ui| {
                    if ui
                        .add(icon_button(ToolbarIcon::Plugin, "Simulation"))
                        .clicked()
                    {
                        self.show_live = false;
                        ui.close();
                    }
                    if ui
                        .add(icon_button(ToolbarIcon::Settings, "EDS / DCF setup"))
                        .clicked()
                    {
                        self.show_live = false;
                        self.show_descriptions = true;
                        ui.close();
                    }
                });
            },
        ) {
            if let (Some(link), Some((channel, _))) = (tx, selection) {
                self.nmt_serial = self.nmt_serial.wrapping_add(1);
                let request = nmt::Request {
                    serial: self.nmt_serial,
                    channel,
                    target,
                    command,
                    broadcast_confirmed: target == NmtTarget::All,
                    heartbeat_timeout: timeout,
                };
                match link.send(TxCommand::CanopenNmt(request)) {
                    Ok(()) => {
                        self.pending_nmt = Some(request);
                        self.nmt_notice = None;
                    }
                    Err(error) => {
                        self.nmt_notice = Some(format!("NMT queue refused: {error:?}"));
                    }
                }
            }
        }
        if let Some(notice) = &self.nmt_notice {
            ui.colored_label(ui.visuals().error_fg_color, notice);
        }
        let Some(request) = self.pending_nmt.or(self.nmt_status.request) else {
            return;
        };
        let (kind, icon, outcome) = if self.pending_nmt.is_some() {
            (
                StatusKind::Info,
                ToolbarIcon::Info,
                "queued — awaiting worker admission",
            )
        } else {
            match &self.nmt_status.phase {
                nmt::Phase::Idle => return,
                nmt::Phase::Pending => (
                    StatusKind::Info,
                    ToolbarIcon::Info,
                    "pending driver confirmation",
                ),
                nmt::Phase::DriverAccepted => (
                    StatusKind::Success,
                    ToolbarIcon::Success,
                    "accepted by driver — check actual heartbeat; ECU state not verified",
                ),
                nmt::Phase::Failed(reason) => {
                    (StatusKind::Error, ToolbarIcon::Error, reason.as_str())
                }
            }
        };
        components::status_with_icon(
            ui,
            kind,
            icon,
            &format!(
                "NMT {} to CAN {} / {}: {outcome}",
                text::command(request.command),
                request.channel.get() + 1,
                text::target(request.target),
            ),
        );
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        source: (
            &crate::canopen_live::Snapshot,
            Option<&canexus_project::ProjectDefinition>,
        ),
        active: bool,
        read_status: &SdoStatus,
        tx: Option<&TxLink>,
        service: Option<&crate::service_link::LiveService>,
    ) {
        design_system::native_scope(ui, |ui| {
            self.show_contents(ui, source, active, read_status, tx, service);
        });
    }

    fn show_contents(
        &mut self,
        ui: &mut egui::Ui,
        source: (
            &crate::canopen_live::Snapshot,
            Option<&canexus_project::ProjectDefinition>,
        ),
        active: bool,
        read_status: &SdoStatus,
        tx: Option<&TxLink>,
        service: Option<&crate::service_link::LiveService>,
    ) {
        // Stopping a measurement invalidates pending NMT actions even while
        // another explorer tab is visible.
        if !active {
            self.virtual_nmt.cancel();
            self.live_nmt.cancel();
        }
        if let Some(tx) = tx {
            let status = tx.nmt_status();
            if self.pending_nmt.is_none() || status.request == self.pending_nmt {
                self.pending_nmt = None;
                self.nmt_status = status;
            }
        }
        if !active && (self.pending_nmt.take().is_some() || self.nmt_status.busy()) {
            self.nmt_status.phase = nmt::Phase::Failed(
                "Measurement stopped before observed driver confirmation".into(),
            );
        }
        let (live, project) = source;
        if self.show_live {
            use crate::canopen_live::Tool;
            if self.live_selection.channel.is_some_and(|selected| {
                !live.pdo_channels().any(|(channel, _)| channel == selected)
                    && !project.is_some_and(|p| (selected.get() as usize) < p.channels.len())
            }) {
                self.live_selection = Selection::default();
            }
            if self.live_selection != self.bound_selection {
                self.live_read.reset_session();
                self.descriptions.reset_live_pdo();
                self.bound_selection = self.live_selection;
                if let Some(channel) = self.live_selection.channel {
                    self.descriptions
                        .select_target(channel, self.live_selection.node);
                }
            }
            let name = self
                .live_selection
                .channel
                .and_then(|ch| project?.channels.keys().nth(ch.get() as usize))
                .map(String::as_str);
            self.show_physical_nmt(ui, live, name, active, read_status, tx);
            if !self.show_live {
                self.live_nmt.cancel();
                self.bound_selection = Selection::default();
                return;
            }
            ui.separator();
            self.descriptions.poll_import(ui);
            let bindings = self.descriptions.bindings().to_vec();
            crate::canopen_live::workspace(
                ui,
                live,
                active,
                &mut self.live_timeout_ms,
                &mut self.live_selection,
                (project, &bindings),
                |ui, tool, selection, timeout_ms| match (tool, selection.channel, selection.node) {
                    (Tool::Favorites, Some(channel), Some(node)) => {
                        self.descriptions.show_favorites(ui, live, (channel, node))
                    }
                    (Tool::Dictionary, Some(channel), Some(node)) => {
                        self.live_read.show(
                            ui,
                            tx,
                            read_status,
                            &mut self.descriptions,
                            timeout_ms,
                            (channel, node),
                        );
                    }
                    (Tool::Pdo, Some(channel), Some(node)) => {
                        self.descriptions
                            .show_live_pdo(ui, live, active, (channel, node));
                    }
                    (Tool::Descriptions, channel, node) => {
                        egui::ScrollArea::vertical()
                            .id_salt("description-workspace")
                            .show(ui, |ui| self.descriptions.show_for(ui, channel.zip(node)));
                    }
                    _ => {
                        ui.weak("Select a node in the network tree.");
                    }
                },
            );
            return;
        }
        if !self.show_descriptions {
            self.show_simulation(ui, active, service);
            return;
        }
        if ui
            .add(icon_button(ToolbarIcon::Older, "Back to network"))
            .clicked()
        {
            self.virtual_nmt.cancel();
            self.show_descriptions = false;
            self.show_live = true;
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("description-setup")
            .show(ui, |ui| self.descriptions.show(ui));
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
