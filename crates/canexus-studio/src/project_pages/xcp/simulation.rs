//! Per-widget, in-process XCP exercise. No project, capture or transport handles.
use super::{components, egui, StatusKind};
use crate::toolbar_icons::{icon_button, ToolbarIcon};
use canexus_core::xcp::{
    virtual_ecu::{Config, Delivery, LinkError, MemoryRegion, ReadAccess, VirtualEcu, VirtualLink},
    AddressGranularity, ByteOrder, Response, State,
};
use std::time::Duration;

const REPLY: Delivery = Delivery::ReplyAfter(Duration::ZERO);
const TIMEOUT: Duration = Duration::from_millis(10);
const SPEED: u32 = 0x100;
static REGIONS: [MemoryRegion<'static>; 1] = [MemoryRegion {
    extension: 0,
    base: SPEED,
    data: &1500_u16.to_le_bytes(),
    access: ReadAccess::Allowed,
}];

#[derive(Default, Debug)]
pub(super) struct Demo {
    link: Option<VirtualLink<'static>>,
    rpm: Option<u16>,
    message: Option<String>,
}

#[derive(Clone, Copy)]
enum Action {
    Connect,
    Read,
    LoseReply,
    Disconnect,
    Reset,
}

impl Demo {
    fn state(&self) -> State {
        self.link
            .as_ref()
            .map_or(State::Disconnected, VirtualLink::state)
    }

    pub(super) fn active(&self) -> bool {
        self.state() != State::Disconnected
    }

    pub(super) fn label(&self) -> &'static str {
        match self.state() {
            State::Disconnected => "Virtual ECU disconnected",
            State::Connected(_) => "Virtual ECU connected",
            State::RecoveryRequired => "Virtual ECU needs reset",
        }
    }

    fn perform(&mut self, action: Action) {
        self.rpm = None;
        self.message = None;
        if matches!(action, Action::Reset) {
            *self = Self::default();
            return;
        }
        if matches!(action, Action::Connect) && !self.active() {
            let config = Config {
                byte_order: ByteOrder::LittleEndian,
                granularity: AddressGranularity::Byte,
                max_cto: 8,
                max_dto: 8,
                calibration_locked: false,
            };
            let Ok(ecu) = VirtualEcu::new(config, &REGIONS) else {
                self.message = Some("Unable to initialize the virtual ECU.".into());
                return;
            };
            self.link = Some(VirtualLink::new(ecu));
        }
        let Some(link) = &mut self.link else { return };
        let response = match action {
            Action::Connect => link.connect(REPLY, TIMEOUT),
            Action::Read => link.short_upload(SPEED, 0, 2, REPLY, TIMEOUT),
            Action::LoseReply => link.get_status(Delivery::DropResponse, TIMEOUT),
            Action::Disconnect => link.disconnect(REPLY, TIMEOUT),
            Action::Reset => return,
        };
        match response {
            Ok(Response::Connected(_) | Response::Disconnected) => {}
            Ok(Response::Read([lo, hi])) => self.rpm = Some(u16::from_le_bytes([*lo, *hi])),
            Err(LinkError::Timeout) => {
                self.message =
                    Some("GET_STATUS reply lost. Reset the simulation, then reconnect.".into());
            }
            _ => self.message = Some("Unexpected XCP response. Reset the simulation.".into()),
        }
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) {
        let mut action = None;
        let state = self.state();
        let summary = match (&self.message, &state) {
            (Some(_), _) | (None, State::RecoveryRequired) => {
                (StatusKind::Warning, "Recovery required")
            }
            (None, State::Connected(_)) => (StatusKind::Success, "Connected"),
            (None, State::Disconnected) => (StatusKind::Neutral, "Disconnected"),
        };
        components::card_columns(ui, 2, 420.0, |ui, card| {
            if card == 0 {
                components::section(
                    ui,
                    None,
                    ToolbarIcon::Gauge,
                    "Virtual ECU fixture",
                    Some(summary),
                    |ui| {
                        components::note(
                            ui,
                            "Reads a fixed sample from an in-memory ECU. This simulation uses neither the CAN route nor the DAQ draft.",
                        );
                        if let Some(message) = &self.message {
                            components::status(ui, StatusKind::Warning, message);
                        } else if let State::Connected(info) = &state {
                            components::property_rows(
                                ui,
                                &[
                                    ("Protocol", format!("XCP {}.x", info.protocol_major)),
                                    ("MAX_CTO", format!("{} B", info.max_cto)),
                                    ("MAX_DTO", format!("{} B", info.max_dto)),
                                    ("Byte order", "Little-endian".to_owned()),
                                ],
                            );
                        } else if matches!(state, State::Disconnected) {
                            components::status(ui, StatusKind::Neutral, self.label());
                        }
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| match (&self.message, &state) {
                            (Some(_), _) | (None, State::RecoveryRequired) => {
                                if ui
                                    .add(icon_button(ToolbarIcon::Reset, "Reset simulation"))
                                    .clicked()
                                {
                                    action = Some(Action::Reset);
                                }
                            }
                            (None, State::Disconnected) => {
                                if components::icon_button(
                                    ui,
                                    components::ButtonKind::Primary,
                                    ToolbarIcon::Connect,
                                    "Connect virtual ECU",
                                    true,
                                )
                                .clicked()
                                {
                                    action = Some(Action::Connect);
                                }
                            }
                            (None, State::Connected(_)) => {
                                if ui
                                    .add(icon_button(ToolbarIcon::Disconnect, "Disconnect"))
                                    .clicked()
                                {
                                    action = Some(Action::Disconnect);
                                }
                            }
                        });
                    },
                );
                return;
            }
            let connected = self.message.is_none() && matches!(state, State::Connected(_));
            components::section(
                ui,
                None,
                ToolbarIcon::Pulse,
                "Engine speed · simulated",
                None,
                |ui| {
                    match (connected, self.rpm) {
                        (true, Some(value)) => {
                            ui.label(
                                egui::RichText::new(format!("{value} rpm"))
                                    .size(28.0)
                                    .strong(),
                            );
                            components::note(ui, "Single SHORT_UPLOAD sample · unsigned 16-bit");
                        }
                        (true, None) => components::empty_state_with_icon(
                            ui,
                            ToolbarIcon::Import,
                            "No sample yet",
                            "Read a sample to display the engine speed.",
                        ),
                        (false, _) => components::empty_state_with_icon(
                            ui,
                            ToolbarIcon::Connect,
                            "Not connected",
                            "Connect the virtual ECU to read a sample.",
                        ),
                    }
                    if connected {
                        ui.horizontal_wrapped(|ui| {
                            if components::icon_button(
                                ui,
                                components::ButtonKind::Primary,
                                ToolbarIcon::Import,
                                "Read sample",
                                true,
                            )
                            .clicked()
                            {
                                action = Some(Action::Read);
                            }
                        });
                        ui.add_space(4.0);
                        ui.collapsing("Test connection loss", |ui| {
                            ui.label("Drop one status reply to test timeout recovery. The displayed sample will be cleared.");
                            if ui
                                .add(icon_button(ToolbarIcon::Warning, "Simulate lost reply"))
                                .clicked()
                            {
                                action = Some(Action::LoseReply);
                            }
                        });
                    }
                },
            );
        });
        if let Some(action) = action {
            self.perform(action);
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_is_scoped_to_one_connected_widget() {
        let mut demo = Demo::default();
        demo.perform(Action::Connect);
        assert!(demo.active());
        demo.perform(Action::Read);
        assert_eq!(demo.rpm, Some(1500));
        assert!(!Demo::default().active());
        demo.perform(Action::Disconnect);
        assert_eq!(demo.rpm, None);
        assert!(!demo.active());
        assert!(demo.message.is_none());
    }

    #[test]
    fn lost_status_reply_clears_sample_and_requires_fresh_connection() {
        let mut demo = Demo::default();
        demo.perform(Action::Connect);
        demo.perform(Action::Read);
        demo.perform(Action::LoseReply);
        assert_eq!(demo.state(), State::RecoveryRequired);
        assert!(demo.message.is_some());
        assert_eq!(demo.rpm, None);
        demo.perform(Action::Reset);
        assert!(!demo.active());
        assert!(demo.message.is_none());
        demo.perform(Action::Connect);
        assert_eq!(demo.rpm, None);
        demo.perform(Action::Read);
        assert_eq!(demo.rpm, Some(1500));
    }
}
