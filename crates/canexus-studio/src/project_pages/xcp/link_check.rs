//! Explicit, route-bound consent. No queued operation or approval is persisted.
use super::{components, egui, ButtonKind, StatusKind, XcpView};
use crate::toolbar_icons::{icon_button, ToolbarIcon};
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
    Dynamic,
}

/// How dynamic DAQ proves that the ECU runs the inspected ELF.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityChoice {
    /// Compare the EPK string in flash with the ELF (no build ID needed).
    #[default]
    Epk,
    /// Vendor GET_ID returning the GNU build ID.
    BuildId,
    /// Explicitly accepted measurement without identity proof.
    Unverified,
}

/// Identity facts of the inspected ELF shown in the link check.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Firmware<'a> {
    pub build: Option<&'a [u8]>,
    pub epk: Option<&'a canexus_core::xcp::identity::EpkCandidate>,
}

/// Printable EPK text: trailing NUL padding removed, other bytes escaped.
fn epk_text(bytes: &[u8]) -> String {
    let end = bytes.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    bytes[..end].escape_ascii().to_string()
}

#[derive(Default, Debug)]
pub(super) struct Check {
    live: super::trend::Preview,
    pub(super) dynamic: super::dynamic::Setup,
    destroy: Option<Probe>,
    confirmed: Option<Probe>,
    feedback: Option<String>,
    stop_error: Option<(Probe, String)>,
    intent: Intent,
    verify: bool,
    identity: IdentityChoice,
    epk_address: String,
    epk_length: String,
    epk_extension: String,
    accept_unverified: bool,
    kind: String,
    list: String,
    event: String,
    prescaler: u8,
    timestamp: bool,
}

impl Check {
    pub(super) fn clear_confirmation(&mut self) {
        self.confirmed = None;
        self.destroy = None;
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
        firmware: Firmware<'_>,
        project: &super::ProjectUi,
    ) -> Option<u8> {
        let build = firmware.build;
        let Some(link) = tx else {
            self.clear_confirmation();
            components::empty_state(ui, "Start a live measurement: a single physical Classic CAN channel, or Virtual CAN with its simulated XCP ECU on CAN 1.");
            return None;
        };
        let simulated = !link.target().is_physical();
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
        if simulated {
            ui.small(format!(
                "Virtual CAN: a simulated XCP ECU answers on CAN {} with request ID {:X} and response ID {:X}. It serves the bundled demo firmware ELF. One session per capture.",
                crate::virtual_xcp::CHANNEL.get() + 1,
                crate::virtual_xcp::MASTER_ID,
                crate::virtual_xcp::SLAVE_ID,
            ));
            if components::button(ui, ButtonKind::Secondary, "Use simulated ECU settings", true)
                .on_hover_text("Dynamic DAQ on event 0 with timestamps, the demo firmware's EPK and its DSPR RAM mapping")
                .clicked()
            {
                self.apply_simulated_preset();
            }
        } else {
            ui.small(
                "Use an exclusive, authorized bench with hardware TX echo. One session per capture.",
            );
        }
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.intent, Intent::Check, "Connection test");
            ui.selectable_value(&mut self.intent, Intent::Session, "Stay connected");
            ui.selectable_value(&mut self.intent, Intent::Daq, "Predefined DAQ");
            ui.selectable_value(&mut self.intent, Intent::Dynamic, "Dynamic DAQ");
        });
        let dynamic = self.intent == Intent::Dynamic;
        if !dynamic {
            self.dynamic.clear();
            self.destroy = None;
        }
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
            Intent::Dynamic => {
                self.list_controls(ui, view);
                self.dynamic.controls(ui, view);
                "Replace lists and start DAQ"
            }
        };
        if dynamic {
            self.identity_controls(ui, firmware);
        } else {
            components::checkbox(
                ui,
                &mut self.verify,
                "Compare ECU identity with inspected ELF build ID",
            );
        }
        if self.verify && !dynamic {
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
                && if simulated {
                    p.channel == crate::virtual_xcp::CHANNEL
                        && link.target().transmit_channels().contains(&p.channel.get())
                } else {
                    link.target().transmit_channels() == [p.channel.get()]
                        && link.target().channels().len() == 1
                }
        }) else {
            self.clear_confirmation();
            ui.label("Select the exact live source and channel. Start a fresh TX-enabled measurement with no other transmit jobs.");
            return None;
        };
        let mut probe = match self.configure(route, build) {
            Ok(p) => p,
            Err(reason) => {
                self.clear_confirmation();
                components::status(ui, StatusKind::Warning, reason);
                return None;
            }
        };
        let plan = if dynamic {
            let Some(plan) = self.dynamic.prepare(ui, view, project, probe) else {
                self.clear_confirmation();
                return None;
            };
            let Mode::Daq(spec) = probe.mode else {
                return None;
            };
            probe.mode = Mode::Dynamic(spec, plan.id);
            let mut replace = self.destroy == Some(probe);
            components::checkbox(
                ui,
                &mut replace,
                "I control all DAQ lists and authorize FREE_DAQ to erase every dynamic list",
            );
            self.destroy = replace.then_some(probe);
            Some(plan)
        } else {
            None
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
        let allowed = checked && (!dynamic || self.destroy == Some(probe));
        let kind = if dynamic {
            ButtonKind::Destructive
        } else {
            ButtonKind::Primary
        };
        if components::button(ui, kind, &label, allowed).clicked() {
            self.clear_confirmation();
            probe.exclusive_confirmed = checked;
            probe.allocation_confirmed = dynamic && allowed;
            let command = match plan {
                Some(plan) => TxCommand::XcpDynamic(probe, plan),
                None => TxCommand::XcpProbe(probe),
            };
            self.feedback = Some(match link.send(command) {
                Ok(()) => "Request queued for worker checks".into(),
                Err(error) => format!("Request not queued: {error:?}"),
            });
        }
        if let Some(message) = &self.feedback {
            ui.label(message);
        }
        None
    }

    fn list_controls(&mut self, ui: &mut egui::Ui, view: &XcpView) {
        let dynamic = self.intent == Intent::Dynamic;
        if dynamic {
            ui.label("Configure list 0 from the selected ELF measurements.");
        } else {
            ui.label("Start an existing ECU list after checking its settings. The offline symbol selection does not define this list.");
        }
        ui.horizontal_wrapped(|ui| {
            let list = (!dynamic).then_some(("DAQ list", &mut self.list));
            for (name, value) in list.into_iter().chain([("Event channel", &mut self.event)]) {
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
            if ui
                .add(icon_button(ToolbarIcon::Copy, "Copy draft settings"))
                .clicked()
            {
                self.list.clone_from(&view.list);
                self.event.clone_from(&view.event);
                self.prescaler = view.prescaler;
                self.timestamp = view.timestamp_bytes != 0;
            }
        });
    }

    /// Identity selector of dynamic DAQ. EPK is preferred because HighTec and
    /// Tasking builds rarely carry a GNU build ID.
    fn identity_controls(&mut self, ui: &mut egui::Ui, firmware: Firmware<'_>) {
        ui.strong("ECU identity check · before FREE_DAQ");
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.identity, IdentityChoice::Epk, "EPK in flash")
                .on_hover_text("Read the EPK string from the ECU with SHORT_UPLOAD and compare it byte for byte with the ELF");
            ui.selectable_value(&mut self.identity, IdentityChoice::BuildId, "GET_ID build ID")
                .on_hover_text("Vendor GET_ID type that returns the GNU build ID as ASCII hex");
            ui.selectable_value(&mut self.identity, IdentityChoice::Unverified, "No check");
        });
        match self.identity {
            IdentityChoice::Epk => {
                if let Some(candidate) = firmware.epk {
                    if self.epk_address.is_empty() && self.epk_length.is_empty() {
                        self.use_epk(candidate);
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.small(format!(
                            "ELF symbol {} · {:08X} · {} bytes · \"{}\"",
                            candidate.name,
                            candidate.address,
                            candidate.bytes.len(),
                            epk_text(&candidate.bytes)
                        ));
                        if ui.small_button("Use").clicked() {
                            self.use_epk(candidate);
                        }
                    });
                } else {
                    ui.small("No EPK symbol found in the ELF. Enter ADDR_EPK from the A2L file.");
                }
                ui.horizontal_wrapped(|ui| {
                    for (name, value, width) in [
                        ("EPK address (hex)", &mut self.epk_address, 90.0),
                        ("Length (bytes)", &mut self.epk_length, 50.0),
                        ("Extension (hex)", &mut self.epk_extension, 40.0),
                    ] {
                        components::text_field(
                            ui,
                            name,
                            egui::TextEdit::singleline(value)
                                .desired_width(width)
                                .char_limit(10),
                            false,
                        );
                    }
                });
                ui.small("The ECU must hold exactly the ELF's flash bytes at this address.");
            }
            IdentityChoice::BuildId => {
                components::text_field(
                    ui,
                    "GET_ID type (128–255)",
                    egui::TextEdit::singleline(&mut self.kind)
                        .desired_width(65.0)
                        .char_limit(8),
                    false,
                );
                match firmware.build {
                    Some(bytes) => {
                        ui.monospace(crate::diagnostics::hex(bytes));
                    }
                    None => {
                        ui.small("This ELF has no GNU build ID. Use the EPK check instead.");
                    }
                }
            }
            IdentityChoice::Unverified => {
                components::status(
                    ui,
                    StatusKind::Warning,
                    "Without an identity check, values are wrong if the ECU runs other firmware.",
                );
                components::checkbox(
                    ui,
                    &mut self.accept_unverified,
                    "I accept measuring without ECU identity proof (read-only DAQ)",
                );
            }
        }
    }

    fn use_epk(&mut self, candidate: &canexus_core::xcp::identity::EpkCandidate) {
        self.epk_address = format!("{:08X}", candidate.address);
        self.epk_length = candidate.bytes.len().to_string();
        if self.epk_extension.is_empty() {
            self.epk_extension = "00".into();
        }
    }

    /// Fills the list, identity and mapping settings that match the simulated
    /// ECU of the virtual capture. Consent stays explicit.
    fn apply_simulated_preset(&mut self) {
        self.intent = Intent::Dynamic;
        self.event = "0".into();
        self.prescaler = 1;
        self.timestamp = true;
        self.identity = IdentityChoice::Epk;
        self.epk_address = format!("{:08X}", crate::virtual_xcp::EPK_ADDRESS);
        self.epk_length = crate::virtual_xcp::EPK_LENGTH.to_string();
        self.epk_extension = "00".into();
        self.dynamic.apply_simulated_preset();
        self.clear_confirmation();
    }

    fn configure(&self, mut route: Probe, build: Option<&[u8]>) -> Result<Probe, &'static str> {
        route.mode = match self.intent {
            Intent::Check => Mode::Check,
            Intent::Session => Mode::Session,
            Intent::Daq | Intent::Dynamic => Mode::Daq(ListSpec {
                list: if self.intent == Intent::Dynamic {
                    0
                } else {
                    self.list
                        .parse()
                        .map_err(|_| "Enter a DAQ list number from 0 to 65535.")?
                },
                event: self
                    .event
                    .parse()
                    .map_err(|_| "Enter an event channel from 0 to 65535.")?,
                prescaler: self.prescaler,
                timestamp: self.timestamp,
            }),
        };
        let build_id = || -> Result<Expected, &'static str> {
            let bytes =
                build.ok_or("Inspect a firmware ELF with a build ID in DAQ setup first.")?;
            self.kind
                .parse::<u8>()
                .ok()
                .and_then(|kind| Expected::new(kind, bytes))
                .ok_or("Use GET_ID type 128–255 and a build ID of 1–64 bytes.")
        };
        route.identity = if self.intent == Intent::Dynamic {
            Some(match self.identity {
                IdentityChoice::BuildId => build_id()?,
                IdentityChoice::Epk => self.epk()?,
                IdentityChoice::Unverified if self.accept_unverified => Expected::Unverified,
                IdentityChoice::Unverified => {
                    return Err("Confirm measuring without ECU identity proof.")
                }
            })
        } else if self.verify {
            Some(build_id()?)
        } else {
            None
        };
        Ok(route)
    }

    fn epk(&self) -> Result<Expected, &'static str> {
        let address = u32::from_str_radix(self.epk_address.trim(), 16)
            .map_err(|_| "Enter the EPK address in hex (ADDR_EPK).")?;
        let length = self
            .epk_length
            .trim()
            .parse::<usize>()
            .map_err(|_| "Enter the EPK length in bytes (1–128).")?;
        let extension = u8::from_str_radix(self.epk_extension.trim(), 16)
            .map_err(|_| "Enter the EPK address extension in hex (00–FF).")?;
        Expected::epk(address, extension, length).ok_or("The EPK length must be 1–128 bytes.")
    }
}

/// Compact live value: integers stay exact, other values keep at most three
/// decimals without trailing zeros.
fn live_value(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{value:.0}");
    }
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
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
    if let Mode::Daq(spec) | Mode::Dynamic(spec, _) = target.mode {
        ui.label(format!(
            "List {} · event {} · prescaler {} · timestamp {}",
            spec.list,
            spec.event,
            spec.prescaler,
            if spec.timestamp { "on" } else { "off" }
        ));
    }
    let (subject, mismatch) = match target.identity {
        Some(Expected::BuildId { kind, len, id }) => {
            ui.small("Comparison uses the submitted immutable build ID snapshot only. It grants no project or write permissions.");
            let id = &id[..len];
            ui.monospace(format!("GET_ID {kind} · {}", crate::diagnostics::hex(id)));
            if build != Some(id) {
                ui.label("Comparison applies to the submitted build ID. The current ELF differs or is unavailable.");
            }
            (Some("build ID"), "Build IDs differ")
        }
        Some(Expected::Epk {
            address,
            extension,
            length,
        }) => {
            ui.monospace(format!(
                "EPK · {address:08X} · extension {extension:02X} · {length} bytes"
            ));
            (Some("ELF EPK"), "EPK differs: the ECU runs other firmware")
        }
        Some(Expected::Unverified) => {
            components::status(
                ui,
                StatusKind::Warning,
                "No ECU identity proof · accepted by the operator",
            );
            (None, "")
        }
        None => {
            ui.small("No identity comparison requested.");
            (None, "")
        }
    };
    if let Some(subject) = subject {
        match status.compatibility {
            Some(Compatibility::Match) => {
                components::status(
                    ui,
                    StatusKind::Success,
                    &format!("ECU matches the {subject}"),
                );
            }
            Some(Compatibility::Mismatch) => {
                components::status(ui, StatusKind::Warning, mismatch);
            }
            Some(Compatibility::Unknown(reason)) => {
                ui.label(format!("Identity inconclusive: {reason:?}"));
            }
            None => {
                ui.label("ECU identity not yet verified");
            }
        }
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
            if !status.signals.is_empty() {
                ui.strong("Latest observed values · dynamic list 0");
                egui::ScrollArea::both()
                    .id_salt("xcp-live-values")
                    .max_height(180.0)
                    .show(ui, |ui| {
                        egui::Grid::new("xcp-live-grid")
                            .striped(true)
                            .show(ui, |ui| {
                                for (name, value) in status.signals.iter() {
                                    ui.label(name);
                                    ui.monospace(value.map_or_else(|| "—".into(), live_value));
                                    ui.end_row();
                                }
                            });
                    });
            }
            live.show_live(ui, status.data_offset, &status.samples);
            if proposal(view, generation).is_some_and(|route| {
                route.channel == target.channel
                    && route.generation == target.generation
                    && route.source == target.source
                    && route.master == target.master
                    && route.slave == target.slave
            }) {
                if ui
                    .add(icon_button(ToolbarIcon::Reveal, "Preview PID on raw page"))
                    .clicked()
                {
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
        allocation_confirmed: false,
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
    fn live_values_are_compact() {
        assert_eq!(live_value(1594.0), "1594");
        assert_eq!(live_value(19.724_550_247), "19.725");
        assert_eq!(live_value(14.1), "14.1");
        assert_eq!(live_value(-0.5), "-0.5");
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
    #[test]
    fn dynamic_requires_identity_and_forces_list_zero_without_inheriting_consent() {
        let view = XcpView {
            request_id: "600".into(),
            response_id: "601".into(),
            source: crate::capture::SOURCE.get().to_string(),
            ..Default::default()
        };
        let route = proposal(&view, 1).unwrap();
        let mut check = Check {
            intent: Intent::Dynamic,
            list: "4".into(),
            event: "1".into(),
            prescaler: 1,
            kind: "128".into(),
            ..Default::default()
        };
        // EPK is the default identity and needs an explicit location.
        assert!(check.configure(route, Some(&[1, 2])).is_err());
        check.epk_address = "80000014".into();
        check.epk_length = "129".into();
        check.epk_extension = "00".into();
        assert!(check.configure(route, None).is_err());
        check.epk_length = "32".into();
        let epk = check.configure(route, None).unwrap();
        assert_eq!(epk.identity, Expected::epk(0x8000_0014, 0, 32));
        // A build ID check needs the inspected build ID.
        check.identity = IdentityChoice::BuildId;
        assert!(check.configure(route, None).is_err());
        let candidate = check.configure(route, Some(&[1, 2])).unwrap();
        assert!(candidate
            .identity
            .is_some_and(|id| id.build_id() == Some(&[1, 2][..])));
        // Measuring without proof needs its own explicit acceptance.
        check.identity = IdentityChoice::Unverified;
        assert!(check.configure(route, None).is_err());
        check.accept_unverified = true;
        let unverified = check.configure(route, None).unwrap();
        assert_eq!(unverified.identity, Some(Expected::Unverified));
        // EPK and unverified identities never apply outside dynamic DAQ.
        assert!(!Probe {
            mode: Mode::Session,
            exclusive_confirmed: true,
            ..unverified
        }
        .valid());
        assert!(!Probe {
            mode: Mode::Session,
            exclusive_confirmed: true,
            ..epk
        }
        .valid());
        assert!(matches!(candidate.mode,Mode::Daq(spec) if spec.list==0));
        check.destroy = Some(candidate);
        check.confirmed = Some(candidate);
        check.clear_confirmation();
        assert!(check.destroy.is_none() && check.confirmed.is_none());
    }
}
