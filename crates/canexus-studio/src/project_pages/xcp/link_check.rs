//! Explicit, route-bound consent. No queued operation or approval is persisted.
use super::{components, egui, StatusKind, XcpView};
use crate::{
    capture::TxLink,
    send_engine::{
        xcp::{Phase, Probe},
        TxCommand,
    },
};
use canexus_core::{can::CanId, event::ChannelId, SourceId};

#[derive(Default, Debug)]
pub(super) struct Check {
    confirmed: Option<Probe>,
    feedback: Option<String>,
}

impl Check {
    pub(super) fn clear_confirmation(&mut self) {
        self.confirmed = None;
        self.feedback = None;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        view: &XcpView,
        generation: u64,
        tx: Option<&TxLink>,
    ) {
        ui.strong("Classic CAN · physical connection test");
        ui.label("Sends CONNECT followed by DISCONNECT after a valid reply. No memory access or DAQ configuration. Use only on an exclusive, authorized bench with hardware TX echo.");
        let Some(link) = tx.filter(|link| link.target().is_physical()) else {
            self.clear_confirmation();
            components::empty_state(ui, "Start a live measurement with a single physical Classic CAN channel. For offline practice use Virtual ECU.");
            return;
        };
        let (armed, status) = link.probe_status();
        if let Some(target) = status.probe {
            ui.separator();
            ui.label(format!(
                "Capture {} · channel {} · master {:X} → slave {:X}",
                target.generation,
                target.channel.get(),
                target.master.raw(),
                target.slave.raw()
            ));
            match &status.phase {
                Phase::Quiet => {
                    ui.label("Checking bus health and waiting for a quiet route…");
                }
                Phase::Connecting => {
                    ui.label("Waiting for CONNECT confirmation and reply…");
                }
                Phase::Disconnecting => {
                    ui.label("Waiting for DISCONNECT confirmation and reply…");
                }
                Phase::Verified(info) => {
                    components::status(
                        ui,
                        StatusKind::Success,
                        "Connection test passed · disconnected",
                    );
                    ui.label(format!(
                        "XCP {}.x · MAX_CTO {} B · MAX_DTO {} B · {:?}",
                        info.protocol_major, info.max_cto, info.max_dto, info.byte_order
                    ));
                }
                Phase::Failed(reason) => {
                    components::status(ui, StatusKind::Warning, reason);
                    ui.label(
                        "ECU state is unverified. Check the bench before starting a new capture.",
                    );
                }
                Phase::Idle => {}
            }
            self.clear_confirmation();
            if status.busy() {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
            ui.small("One check per capture. The result belongs to the route shown above.");
            return;
        }
        let Some(probe) = proposal(view, generation).filter(|p| {
            armed
                && link.target().transmit_channels() == [p.channel.get()]
                && link.target().channels().len() == 1
        }) else {
            self.clear_confirmation();
            ui.label("Select the exact live source and channel. Start a fresh TX-enabled measurement with no other transmit jobs.");
            return;
        };
        ui.separator();
        let mut checked = self.confirmed == Some(probe);
        components::checkbox(
            ui,
            &mut checked,
            "I confirm exclusive bench access and authorize this CAN exchange",
        );
        self.confirmed = checked.then_some(probe);
        if ui
            .add_enabled(
                checked,
                egui::Button::new(format!(
                    "Test channel {} · {} · {:X} → {:X}",
                    view.channel,
                    if view.extended { "29-bit" } else { "11-bit" },
                    probe.master.raw(),
                    probe.slave.raw()
                )),
            )
            .clicked()
        {
            self.confirmed = None;
            self.feedback = Some(
                match link.send(TxCommand::XcpProbe(Probe {
                    exclusive_confirmed: checked,
                    ..probe
                })) {
                    Ok(()) => "Request queued for worker checks".into(),
                    Err(error) => format!("Request not queued: {error:?}"),
                },
            );
        }
        if let Some(message) = &self.feedback {
            ui.label(message);
        }
    }
}

fn proposal(view: &XcpView, generation: u64) -> Option<Probe> {
    let (master, slave, source) = view.route().ok()?;
    let id = |raw| {
        if view.extended {
            CanId::extended(raw)
        } else {
            CanId::standard(u16::try_from(raw).ok()?)
        }
    };
    let probe = Probe {
        generation,
        source: SourceId::new(source?),
        channel: ChannelId::new(view.channel),
        master: id(master)?,
        slave: id(slave)?,
        exclusive_confirmed: false,
    };
    (generation != 0 && probe.source == crate::capture::SOURCE).then_some(probe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposed_route_never_carries_consent_and_changes_with_capture_or_id_format() {
        let mut view = XcpView {
            request_id: "600".into(),
            response_id: "601".into(),
            ..Default::default()
        };
        assert!(proposal(&view, 1).is_none());
        view.source = crate::capture::SOURCE.get().to_string();
        let route = proposal(&view, 1).unwrap();
        assert!(!route.valid());
        assert_ne!(proposal(&view, 2), Some(route));
        view.extended = true;
        assert_ne!(proposal(&view, 1), Some(route));
        view.source = "99".into();
        assert!(proposal(&view, 1).is_none());
    }
}
