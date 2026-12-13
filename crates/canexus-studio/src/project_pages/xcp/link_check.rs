//! Explicit, route-bound consent. No queued operation or approval is persisted.
use super::{components, egui, ButtonKind, StatusKind, XcpView};
use crate::{
    capture::TxLink,
    send_engine::{
        xcp::{Expected, Mode, Phase, Probe, Status},
        TxCommand,
    },
};
use canexus_core::{
    can::CanId,
    event::ChannelId,
    xcp::{daq::ListSpec, identity::Compatibility, ConnectionInfo},
    SourceId,
};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum Intent {
    #[default]
    Check,
    Session,
    Daq,
}

#[derive(Default, Debug)]
pub(super) struct Check {
    live: super::trend::Preview,
    confirmed: Option<Probe>,
    feedback: Option<String>,
    stop_error: Option<(Probe, String)>,
    intent: Intent,
    verify: bool,
    kind: String,
    list: String,
    event: String,
    prescaler: u8,
    timestamp: bool,
}

impl Check {
    pub(super) fn clear_confirmation(&mut self) {
        self.confirmed = None;
        self.feedback = None;
    }

    pub(super) fn toolbar(&mut self, ui: &mut egui::Ui, link: &TxLink, status: &Status) {
        let end = match status.phase {
            Phase::Online(_) => Some("Disconnect"),
            Phase::Measuring { .. } => Some("Stop DAQ and disconnect"),
            _ => None,
        };
        if let (Some(label), Some(target)) = (end, status.probe) {
            if components::button(ui, ButtonKind::Primary, label, true).clicked() {
                self.stop_error = link.send(TxCommand::XcpEnd(target)).err().map(|error| {
                    (
                        target,
                        format!("Stop request not queued: {error:?}. Try again."),
                    )
                });
            }
            if let Some((_, message)) = self
                .stop_error
                .as_ref()
                .filter(|(route, _)| *route == target)
            {
                components::status(ui, StatusKind::Warning, message);
            }
        }
        if ui
            .button("Stop all transmissions")
            .on_hover_text("Emergency stop. The ECU may remain connected or continue transmitting.")
            .clicked()
        {
            link.request_stop_all();
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        view: &XcpView,
        generation: u64,
        tx: Option<&TxLink>,
        build: Option<&[u8]>,
    ) -> Option<u8> {
        ui.strong("Physical ECU · Classic CAN");
        let Some(link) = tx.filter(|link| link.target().is_physical()) else {
            self.clear_confirmation();
            components::empty_state(ui, "Start a live measurement with a single physical Classic CAN channel. For offline practice use Virtual ECU.");
            return None;
        };
        let (armed, status) = link.probe_status();
        if let Some(target) = status.probe {
            self.clear_confirmation();
            if status.busy() {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
            return session(ui, view, generation, target, &status, build, &mut self.live);
        }
        self.stop_error = None;
        ui.small("Use an exclusive, authorized bench with hardware TX echo. One session per capture. No memory writes or DAQ configuration.");
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.intent, Intent::Check, "Connection test");
            ui.selectable_value(&mut self.intent, Intent::Session, "Stay connected");
            ui.selectable_value(&mut self.intent, Intent::Daq, "Predefined DAQ");
        });
        let action = match self.intent {
            Intent::Check => {
                ui.label("Connect and disconnect automatically.");
                "Test"
            }
            Intent::Session => {
                ui.label("Keep the session open until you disconnect.");
                "Connect"
            }
            Intent::Daq => {
                self.list_controls(ui, view);
                "Connect and start DAQ"
            }
        };
        components::checkbox(
            ui,
            &mut self.verify,
            "Compare ECU identity with inspected ELF build ID",
        );
        if self.verify {
            components::text_field(
                ui,
                "GET_ID type (128–255)",
                egui::TextEdit::singleline(&mut self.kind)
                    .desired_width(65.0)
                    .char_limit(8),
                false,
            );
            ui.small("Only use a vendor type that returns the GNU build ID as ASCII hex.");
            if let Some(bytes) = build {
                ui.monospace(crate::diagnostics::hex(bytes));
            }
        }
        let Some(route) = proposal(view, generation).filter(|p| {
            armed
                && link.target().transmit_channels() == [p.channel.get()]
                && link.target().channels().len() == 1
        }) else {
            self.clear_confirmation();
            ui.label("Select the exact live source and channel. Start a fresh TX-enabled measurement with no other transmit jobs.");
            return None;
        };
        let probe = match self.configure(route, build) {
            Ok(p) => p,
            Err(reason) => {
                self.clear_confirmation();
                components::status(ui, StatusKind::Warning, reason);
                return None;
            }
        };
        ui.separator();
        let mut checked = self.confirmed == Some(probe);
        components::checkbox(
            ui,
            &mut checked,
            "I confirm exclusive bench access and authorize the selected operation",
        );
        self.confirmed = checked.then_some(probe);
        let label = format!(
            "{action} · channel {} · {} · {:X} → {:X}",
            view.channel,
            if view.extended { "29-bit" } else { "11-bit" },
            probe.master.raw(),
            probe.slave.raw()
        );
        if components::button(ui, ButtonKind::Primary, &label, checked).clicked() {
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
        None
    }

    fn list_controls(&mut self, ui: &mut egui::Ui, view: &XcpView) {
        ui.label("Start an existing ECU list after checking its settings. The offline symbol selection does not define this list.");
        ui.horizontal_wrapped(|ui| {
            for (name, value) in [
                ("DAQ list", &mut self.list),
                ("Event channel", &mut self.event),
            ] {
                components::text_field(
                    ui,
                    name,
                    egui::TextEdit::singleline(value)
                        .desired_width(65.0)
                        .char_limit(8),
                    false,
                );
            }
            self.prescaler = self.prescaler.max(1);
            components::numeric_field(
                ui,
                "Prescaler",
                egui::DragValue::new(&mut self.prescaler).range(1..=255),
            );
            components::checkbox(ui, &mut self.timestamp, "Timestamp enabled");
            if ui.button("Copy draft settings").clicked() {
                self.list.clone_from(&view.list);
                self.event.clone_from(&view.event);
                self.prescaler = view.prescaler;
                self.timestamp = view.timestamp_bytes != 0;
            }
        });
    }

    fn configure(&self, mut route: Probe, build: Option<&[u8]>) -> Result<Probe, &'static str> {
        route.mode = match self.intent {
            Intent::Check => Mode::Check,
            Intent::Session => Mode::Session,
            Intent::Daq => Mode::Daq(ListSpec {
                list: self
                    .list
                    .parse()
                    .map_err(|_| "Enter a DAQ list number from 0 to 65535.")?,
                event: self
                    .event
                    .parse()
                    .map_err(|_| "Enter an event channel from 0 to 65535.")?,
                prescaler: self.prescaler,
                timestamp: self.timestamp,
            }),
        };
        route.identity = if self.verify {
            let bytes =
                build.ok_or("Inspect a firmware ELF with a build ID in DAQ setup first.")?;
            Some(
                self.kind
                    .parse::<u8>()
                    .ok()
                    .and_then(|kind| Expected::new(kind, bytes))
                    .ok_or("Use GET_ID type 128–255 and a build ID of 1–64 bytes.")?,
            )
        } else {
            None
        };
        Ok(route)
    }
}

fn limits(ui: &mut egui::Ui, info: &ConnectionInfo) {
    ui.monospace(format!(
        "XCP {}.x · MAX_CTO {} B · MAX_DTO {} B · {:?}",
        info.protocol_major, info.max_cto, info.max_dto, info.byte_order
    ));
}

fn session(
    ui: &mut egui::Ui,
    view: &XcpView,
    generation: u64,
    target: Probe,
    status: &Status,
    build: Option<&[u8]>,
    live: &mut super::trend::Preview,
) -> Option<u8> {
    ui.monospace(format!(
        "Capture {} · source {} · channel {} · master {:X} → slave {:X}",
        target.generation,
        target.source.get(),
        target.channel.get(),
        target.master.raw(),
        target.slave.raw()
    ));
    if let Mode::Daq(spec) = target.mode {
        ui.label(format!(
            "List {} · event {} · prescaler {} · timestamp {}",
            spec.list,
            spec.event,
            spec.prescaler,
            if spec.timestamp { "on" } else { "off" }
        ));
    }
    if let Some(id) = target.identity {
        ui.small("Comparison uses the submitted immutable build ID snapshot only. It grants no project or write permissions.");
        ui.monospace(format!(
            "GET_ID {} · {}",
            id.kind,
            crate::diagnostics::hex(id.bytes())
        ));
        if build != Some(id.bytes()) {
            ui.label("Comparison applies to the submitted build ID. The current ELF differs or is unavailable.");
        }
        match status.compatibility {
            Some(Compatibility::Match) => {
                components::status(
                    ui,
                    StatusKind::Success,
                    "ECU matches the submitted build ID snapshot",
                );
            }
            Some(Compatibility::Mismatch) => {
                components::status(ui, StatusKind::Warning, "Build IDs differ");
            }
            Some(Compatibility::Unknown(reason)) => {
                ui.label(format!("Identity inconclusive: {reason:?}"));
            }
            None => {
                ui.label("Build ID unverified");
            }
        }
    } else {
        ui.small("No build ID comparison requested.");
    }
    ui.separator();
    if let Some(reason) = status.reason {
        components::status(ui, StatusKind::Warning, reason);
    }
    match &status.phase {
        Phase::Quiet => {
            ui.label("Checking bus health and waiting for a quiet route…");
        }
        Phase::Connecting => {
            ui.label("Waiting for CONNECT confirmation and reply…");
        }
        Phase::Preparing(step) => {
            ui.label(*step);
        }
        Phase::Online(info) => {
            components::status(ui, StatusKind::Success, "Connected");
            limits(ui, info);
        }
        Phase::Measuring {
            first_pid,
            packets,
            latest,
        } => {
            components::status(ui, StatusKind::Success, "DAQ start acknowledged");
            ui.monospace(format!(
                "First PID {first_pid:02X} · {packets} packets for this PID"
            ));
            if let Some(frame) = latest {
                ui.monospace(format!(
                    "Last observed payload · {}",
                    crate::diagnostics::hex(frame.data())
                ));
            }
            ui.small(
                "Observed packets only. Sample freshness and current ECU state are unverified.",
            );
            live.show_live(ui, status.data_offset, &status.samples);
            if proposal(view, generation).is_some_and(|route| {
                route.channel == target.channel
                    && route.generation == target.generation
                    && route.source == target.source
                    && route.master == target.master
                    && route.slave == target.slave
            }) {
                if ui.button("Preview PID on raw page").clicked() {
                    return Some(*first_pid);
                }
                ui.small("Signal preview includes the whole current raw page, including packets from before START.");
            } else {
                ui.label("Match the route above to preview this PID.");
            }
        }
        Phase::Disconnecting => {
            ui.label("Waiting for DISCONNECT confirmation and reply…");
        }
        Phase::Verified(info) => {
            if status.reason.is_none() {
                components::status(ui, StatusKind::Success, "Session closed · disconnected");
            } else {
                ui.label("Disconnected after failed checks");
            }
            limits(ui, info);
        }
        Phase::Failed(reason) => {
            components::status(ui, StatusKind::Warning, reason);
            ui.label("ECU state is unverified. Check the bench before starting a new capture.");
        }
        Phase::Idle => {}
    }
    ui.small("One physical session per capture. The route and session state are shared by all XCP widgets.");
    None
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
        mode: Mode::Check,
        identity: None,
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
    #[test]
    fn consent_is_scoped_to_operation_list_and_inspected_identity() {
        let view = XcpView {
            request_id: "600".into(),
            response_id: "601".into(),
            source: crate::capture::SOURCE.get().to_string(),
            ..Default::default()
        };
        let route = proposal(&view, 1).unwrap();
        let mut check = Check::default();
        assert_eq!(check.configure(route, None).unwrap(), route);
        check.intent = Intent::Session;
        let session = check.configure(route, None).unwrap();
        assert_ne!(session, route);
        assert!(!session.valid());
        check.intent = Intent::Daq;
        assert!(check.configure(route, None).is_err());
        check.event = "0".into();
        check.list = "65536".into();
        check.prescaler = 1;
        assert!(check.configure(route, None).is_err());
        check.list = "1".into();
        let daq = check.configure(route, None).unwrap();
        assert_ne!(session, daq);
        check.timestamp = true;
        assert_ne!(check.configure(route, None).unwrap(), daq);
        check.verify = true;
        check.kind = "127".into();
        assert!(check.configure(route, Some(&[1])).is_err());
        check.kind = "128".into();
        assert!(check.configure(route, None).is_err());
        let build = check.configure(route, Some(&[1])).unwrap();
        assert_ne!(check.configure(route, Some(&[2])).unwrap(), build);
        assert!(!build.valid());
        assert!(Probe {
            exclusive_confirmed: true,
            ..build
        }
        .valid());
    }

    #[test]
    fn active_daq_renders_without_dispatching_a_stop() {
        let view = XcpView {
            request_id: "600".into(),
            response_id: "601".into(),
            source: crate::capture::SOURCE.get().to_string(),
            ..Default::default()
        };
        let target = proposal(&view, 1).unwrap();
        let frame = canexus_core::can::CanFrame::new(
            target.slave,
            canexus_core::can::CanFrameFlags::CLASSIC,
            4,
            &[3, 0x20, 0x10, 0x30],
        )
        .unwrap();
        let status = Status {
            probe: Some(target),
            data_offset: 2,
            samples: vec![(3, frame)].into(),
            phase: Phase::Measuring {
                first_pid: 3,
                packets: 1,
                latest: Some(frame),
            },
            ..Default::default()
        };
        let (link, receiver) = TxLink::detached();
        let ctx = egui::Context::default();
        let mut check = Check::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                check.toolbar(ui, &link, &status);
                assert!(session(ui, &view, 1, target, &status, None, &mut check.live).is_none());
            });
            output.textures_delta.clear();
        }
        assert!(receiver.try_recv().is_err());
    }
}
