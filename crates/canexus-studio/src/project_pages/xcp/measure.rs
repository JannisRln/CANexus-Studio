//! Project-level ECU measurement (DEV-DEC-056).
//!
//! The DAQ list of an ECU is not edited on a page: it is the set of the
//! ECU's signals shown in plots and value displays. Route, firmware,
//! identity and DAQ defaults come from the ECU definition
//! (`canexus/ecus/*.toml`). Dynamic DAQ starts on request or, when the ECU
//! opts in with `[daq] start = "with_measurement"`, with the measurement and
//! is retried with bounded back-off while the ECU does not answer.
//!
//! Every start needs the explicit confirmation of this application session
//! for the exact ECU, route, firmware revision and identity check: exclusive
//! bench access and FREE_DAQ (and, without an identity check, measuring
//! without identity proof). Nothing is stored in the project. The capture
//! worker still checks the TX gate, route, capture evidence and plan.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanId, event::ChannelId, measurement::xcp::XcpSignalKey, xcp::daq::ListSpec,
};
use canexus_project::{
    xcp_ecu::{self, DaqStart, EcuDefinition, IdentityContract},
    FileRevision,
};
use canexus_studio::design_system::components::{self, ButtonKind, StatusKind};
use eframe::egui;

use super::{
    artifact_index,
    dynamic::{self, Build},
    Selection, MAX_SELECTIONS,
};
use crate::{
    capture::TxLink,
    project_ui::ProjectUi,
    send_engine::{
        xcp::{Expected, Mode, Phase, Probe},
        TxCommand,
    },
    toolbar_icons::ToolbarIcon,
};

/// A request from the status bar the host carries out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    /// Open the ECU setup (Measurement setup › ECUs) for this ECU.
    Setup(String),
}

/// What the user confirmed for one ECU in this application session.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Consent {
    artifact: String,
    revision: FileRevision,
    identity: Expected,
    channel: ChannelId,
    master: CanId,
    slave: CanId,
}

/// Everything needed to measure one ECU right now.
#[derive(Clone, Debug)]
struct Ready {
    key: dynamic::Key,
    consent: Consent,
    signals: Vec<XcpSignalKey>,
}

/// Why an ECU cannot measure yet; shown with a pointer to the setup.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Blocker {
    NoSignals,
    Setup(String),
    NotRunning,
    NotTransmitting(String),
}

impl Blocker {
    fn text(&self) -> &str {
        match self {
            Self::NoSignals => "Add signals of this ECU to a plot or value display.",
            Self::Setup(text) | Self::NotTransmitting(text) => text,
            Self::NotRunning => "Start the measurement to measure this ECU.",
        }
    }
}

/// Runtime state of one project ECU; never persisted.
#[derive(Debug, Default)]
struct Ecu {
    builder: dynamic::Setup,
    /// Manual mode: the user asked for DAQ in this capture.
    wanted: bool,
    /// Auto mode: the user stopped DAQ in this capture generation.
    stopped: Option<u64>,
    consent: Option<Consent>,
    /// The confirmation dialog is open for this ECU.
    asking: Option<Ask>,
    /// The session this controller started, with its signals.
    sent: Option<(Probe, Vec<XcpSignalKey>)>,
    /// This controller asked the session to end (stop or restart).
    ending: bool,
    retry_at: Option<Instant>,
    backoff: Duration,
    note: Option<String>,
    /// Last evaluation, for the status bar and details.
    view: View,
}

/// The confirmation dialog's state.
#[derive(Clone, Debug, Default)]
struct Ask {
    bench: bool,
    free_daq: bool,
    unverified: bool,
}

/// Display state of one ECU.
#[derive(Clone, Debug, Default, PartialEq)]
enum View {
    #[default]
    Idle,
    Blocked(Blocker),
    /// Ready; DAQ starts on request.
    Startable(usize),
    Preparing,
    Confirm,
    Connecting(&'static str),
    Measuring {
        signals: usize,
        packets: u64,
        changed: bool,
    },
    Waiting(String),
    Failed(String),
    OtherSession,
}

/// Measurement controller of all ECUs of the open project.
#[derive(Debug, Default)]
pub(crate) struct EcuMeasurements {
    project: Option<PathBuf>,
    ecus: BTreeMap<String, Ecu>,
    /// Definitions of the last update, in identity order.
    definitions: Vec<EcuDefinition>,
    request: Option<Request>,
}

/// Inputs of one update.
pub(crate) struct Inputs<'a> {
    pub(crate) project: &'a ProjectUi,
    /// XCP signals shown in the project's plots and value displays.
    pub(crate) shown: Vec<XcpSignalKey>,
    pub(crate) tx: Option<&'a TxLink>,
    /// Capture generation (snapshot epoch); 0 when not capturing.
    pub(crate) generation: u64,
}

const RETRY_MIN: Duration = Duration::from_secs(1);

fn can_name(channel: ChannelId) -> String {
    format!("CAN {}", channel.get() + 1)
}

/// Checks the ECU definition and collects its shown signals.
fn assess(
    definition: &EcuDefinition,
    project: &ProjectUi,
    shown: &[XcpSignalKey],
    generation: u64,
) -> Result<Ready, Blocker> {
    let setup = |text: &str| Blocker::Setup(text.to_owned());
    let opened = project
        .open_project()
        .ok_or_else(|| setup("No project is open."))?;
    let artifact = definition
        .elf
        .clone()
        .ok_or_else(|| setup("Choose the firmware ELF in the ECU setup."))?;
    let transport = definition
        .transport
        .as_ref()
        .ok_or_else(|| setup("Set the XCP route in the ECU setup."))?;
    let channel = opened
        .definition
        .channels
        .keys()
        .position(|name| *name == transport.channel)
        .and_then(|index| u32::try_from(index).ok())
        .map(ChannelId::new)
        .ok_or_else(|| setup("The ECU route uses a channel that is not in the project."))?;
    let id = |raw: u32| {
        if transport.extended {
            CanId::extended(raw)
        } else {
            u16::try_from(raw).ok().and_then(CanId::standard)
        }
    };
    let (Some(master), Some(slave)) = (id(transport.master_id), id(transport.slave_id)) else {
        return Err(setup("The ECU route has invalid CAN IDs."));
    };
    let signals: Vec<_> = {
        let mut keys: Vec<_> = shown
            .iter()
            .filter(|key| {
                key.ecu().map(|ecu| ecu.as_str()) == Some(definition.id.as_str())
                    && key.artifact() == artifact
                    && key.channel() == channel
                    && key.request_id() == master
                    && key.response_id() == slave
            })
            .cloned()
            .collect();
        keys.sort_by(|a, b| a.name().cmp(b.name()));
        keys.dedup();
        keys
    };
    if signals.is_empty() {
        return Err(Blocker::NoSignals);
    }
    if signals.len() > MAX_SELECTIONS {
        return Err(setup(&format!(
            "{} signals are shown; dynamic DAQ measures at most {MAX_SELECTIONS} per ECU.",
            signals.len()
        )));
    }
    let index = artifact_index(opened, &artifact)
        .ok_or_else(|| setup(&format!("Firmware {artifact} is missing.")))?;
    let revision = project
        .elf_revision(index)
        .ok_or_else(|| setup("The firmware is not loaded yet."))?;
    let event = definition
        .daq
        .event
        .ok_or_else(|| setup("Set the DAQ event channel in the ECU setup."))?;
    let mapping = dynamic::ecu_ranges(&definition.daq.ranges).map_err(setup)?;
    let identity = match definition.identity {
        IdentityContract::Epk {
            address,
            extension,
            length,
        } => Expected::epk(address, extension, usize::from(length))
            .ok_or_else(|| setup("The EPK length must be 1–128 bytes."))?,
        IdentityContract::None => Expected::Unverified,
        IdentityContract::VendorGetIdBuildId { .. } => {
            return Err(setup(
                "GET_ID build ID checks are started from the XCP Session Manager.",
            ))
        }
    };
    let spec = ListSpec {
        list: 0,
        event,
        prescaler: definition.daq.prescaler,
        timestamp: definition.daq.timestamp,
    };
    let route = Probe {
        mode: Mode::Daq(spec),
        identity: Some(identity),
        generation,
        source: crate::capture::SOURCE,
        channel,
        master,
        slave,
        exclusive_confirmed: false,
        allocation_confirmed: false,
    };
    let selected = signals
        .iter()
        .map(|key| {
            Selection::from_key(key.symbol().clone(), Some(definition.id.clone()))
                .ok_or_else(|| setup("A shown signal has an invalid symbol path."))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Ready {
        key: dynamic::Key {
            generation: project.elf_generation(),
            revision,
            artifact: artifact.clone(),
            selected,
            route,
            mapping,
            ieee: definition.daq.ieee754,
        },
        consent: Consent {
            artifact,
            revision,
            identity,
            channel,
            master,
            slave,
        },
        signals,
    })
}

impl EcuMeasurements {
    /// Re-evaluates every ECU and issues at most the commands this frame
    /// needs. Called once per frame with the current capture link.
    pub(crate) fn update(&mut self, ctx: &egui::Context, inputs: Inputs<'_>) {
        let project = inputs.project.open_project();
        let path = project.map(|p| p.instance.project_file().to_owned());
        if path != self.project {
            *self = Self {
                project: path,
                ..Self::default()
            };
        }
        self.definitions = project
            .map(|p| {
                xcp_ecu::ecu_definitions(&p.objects)
                    .into_iter()
                    .filter_map(Result::ok)
                    .collect()
            })
            .unwrap_or_default();
        self.ecus
            .retain(|id, _| self.definitions.iter().any(|d| d.id == *id));
        let now = Instant::now();
        for definition in &self.definitions {
            let ecu = self.ecus.entry(definition.id.clone()).or_default();
            ecu.view = Self::step(ecu, definition, &inputs, ctx, now);
        }
    }

    fn step(
        ecu: &mut Ecu,
        definition: &EcuDefinition,
        inputs: &Inputs<'_>,
        ctx: &egui::Context,
        now: Instant,
    ) -> View {
        let ready = assess(definition, inputs.project, &inputs.shown, inputs.generation);
        let Some(link) = inputs.tx.filter(|_| inputs.generation != 0) else {
            // Measurement stopped: every runtime request ends with it.
            ecu.wanted = false;
            ecu.stopped = None;
            ecu.sent = None;
            ecu.retry_at = None;
            ecu.backoff = Duration::ZERO;
            ecu.asking = None;
            ecu.builder.clear();
            return match ready {
                Err(Blocker::NoSignals) => View::Idle,
                Err(blocker) => View::Blocked(blocker),
                Ok(_) => View::Blocked(Blocker::NotRunning),
            };
        };
        let auto = definition.daq.start == DaqStart::WithMeasurement;
        let (armed, status) = link.probe_status();
        // The session this controller started is still the engine's.
        let ours = ecu
            .sent
            .as_ref()
            .is_some_and(|(probe, _)| status.probe == Some(*probe));
        if ours && status.busy() {
            ctx.request_repaint_after(Duration::from_millis(250));
            let signals = ecu
                .sent
                .as_ref()
                .map(|(_, s)| s.clone())
                .unwrap_or_default();
            return match &status.phase {
                Phase::Measuring { packets, .. } => {
                    ecu.backoff = Duration::ZERO;
                    ecu.note = None;
                    let changed = !matches!(&ready, Ok(r) if r.signals == signals);
                    if changed && auto {
                        // Apply the new signal set: stop, then start again.
                        Self::end(ecu, link);
                    }
                    View::Measuring {
                        signals: signals.len(),
                        packets: *packets,
                        changed,
                    }
                }
                Phase::Preparing(step) => View::Connecting(step),
                Phase::Disconnecting => View::Connecting("Stopping"),
                _ => View::Connecting("Connecting"),
            };
        }
        if let Some((probe, _)) = ecu.sent.take() {
            // Our session ended. Only a stop or restart we asked for is not
            // a failure; a refusal can end as a verified disconnect.
            let requested = std::mem::take(&mut ecu.ending);
            let failure = match &status.phase {
                _ if status.probe != Some(probe) => None,
                Phase::Failed(reason) => Some(reason.clone()),
                _ if requested => None,
                _ => Some(
                    status
                        .reason
                        .map_or_else(|| "The ECU session ended.".to_owned(), str::to_owned),
                ),
            };
            if let Some(reason) = failure {
                ecu.note = Some(reason);
                if auto {
                    ecu.backoff = (ecu.backoff * 2).clamp(
                        Duration::from_millis(definition.connection.retry_initial_ms)
                            .max(RETRY_MIN),
                        Duration::from_millis(definition.connection.retry_max_ms).max(RETRY_MIN),
                    );
                    ecu.retry_at = Some(now + ecu.backoff);
                } else {
                    ecu.wanted = false;
                }
            }
        }
        let ready = match ready {
            Ok(ready) => ready,
            Err(blocker) => {
                ecu.builder.clear();
                return match blocker {
                    Blocker::NoSignals => View::Idle,
                    blocker => View::Blocked(blocker),
                };
            }
        };
        let wanted = if auto {
            ecu.stopped != Some(inputs.generation)
        } else {
            ecu.wanted
        };
        if !wanted {
            ecu.asking = None;
            return match &ecu.note {
                Some(note) => View::Failed(note.clone()),
                None => View::Startable(ready.signals.len()),
            };
        }
        let channel = ready.consent.channel.get();
        if !armed || !link.target().transmit_channels().contains(&channel) {
            return View::Blocked(Blocker::NotTransmitting(format!(
                "Enable transmission on {} for this measurement.",
                can_name(ready.consent.channel)
            )));
        }
        if status.busy() {
            return View::OtherSession;
        }
        if let Some(at) = ecu.retry_at {
            if at > now {
                ctx.request_repaint_after(at - now);
                return View::Waiting(format!(
                    "No answer · retry in {} s",
                    (at - now).as_secs() + 1
                ));
            }
            ecu.retry_at = None;
        }
        let plan = match ecu.builder.ensure(ready.key.clone(), inputs.project, ctx) {
            Build::Working => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return View::Preparing;
            }
            Build::Failed(message) => return View::Failed(message),
            Build::Ready(plan) => plan,
        };
        if ecu.consent.as_ref() != Some(&ready.consent) {
            ecu.asking.get_or_insert_with(Ask::default);
            return View::Confirm;
        }
        let Mode::Daq(spec) = ready.key.route.mode else {
            return View::Failed("Invalid DAQ settings".into());
        };
        let probe = Probe {
            mode: Mode::Dynamic(spec, plan.id),
            exclusive_confirmed: true,
            allocation_confirmed: true,
            ..ready.key.route
        };
        match link.send(TxCommand::XcpDynamic(probe, plan)) {
            Ok(()) => {
                ecu.sent = Some((probe, ready.signals));
                ecu.note = None;
                ctx.request_repaint_after(Duration::from_millis(100));
                View::Connecting("Connecting")
            }
            Err(error) => View::Failed(format!("Request not queued: {error:?}")),
        }
    }

    fn end(ecu: &mut Ecu, link: &TxLink) {
        if let Some((probe, _)) = &ecu.sent {
            ecu.ending = true;
            if let Err(error) = link.send(TxCommand::XcpEnd(*probe)) {
                ecu.note = Some(format!("Stop not queued: {error:?}"));
            }
        }
    }

    /// Starts (manual) or resumes (auto) DAQ of one ECU.
    fn start(&mut self, id: &str) {
        if let Some(ecu) = self.ecus.get_mut(id) {
            ecu.wanted = true;
            ecu.stopped = None;
            ecu.retry_at = None;
            ecu.note = None;
            ecu.builder.clear();
        }
    }

    fn stop(&mut self, id: &str, link: Option<&TxLink>, generation: u64) {
        if let Some(ecu) = self.ecus.get_mut(id) {
            if let Some(link) = link {
                Self::end(ecu, link);
            }
            ecu.wanted = false;
            ecu.stopped = Some(generation);
            ecu.retry_at = None;
            ecu.asking = None;
        }
    }

    /// The request the status bar raised since the last call.
    pub(crate) fn take_request(&mut self) -> Option<Request> {
        self.request.take()
    }

    /// Status bar entries, one per ECU that shows signals or measures.
    pub(crate) fn status(&mut self, ui: &mut egui::Ui, tx: Option<&TxLink>, generation: u64) {
        let mut action = None;
        for definition in &self.definitions {
            let Some(ecu) = self.ecus.get(&definition.id) else {
                continue;
            };
            if ecu.view == View::Idle {
                continue;
            }
            let (kind, icon, text) = summary(&definition.id, &ecu.view);
            let color = kind.foreground(ui.visuals());
            let label = egui::RichText::new(text).color(color);
            ui.push_id(("ecu-measure", &definition.id), |ui| {
                let response = ui.menu_button(label, |ui| {
                    ui.set_min_width(280.0);
                    action = details(ui, definition, ecu, tx.is_some());
                });
                response
                    .response
                    .on_hover_text(format!("{icon:?} · ECU measurement · click for details"));
            });
        }
        match action {
            Some(Action::Start(id)) => self.start(&id),
            Some(Action::Stop(id)) => self.stop(&id, tx, generation),
            Some(Action::Restart(id)) => {
                if let (Some(ecu), Some(link)) = (self.ecus.get_mut(&id), tx) {
                    Self::end(ecu, link);
                    ecu.wanted = true;
                }
            }
            Some(Action::Setup(id)) => self.request = Some(Request::Setup(id)),
            None => {}
        }
    }

    /// The confirmation dialog of the first ECU that needs one.
    pub(crate) fn dialogs(&mut self, ctx: &egui::Context, physical: bool) {
        let Some((id, definition)) = self.definitions.iter().find_map(|d| {
            self.ecus
                .get(&d.id)
                .filter(|ecu| ecu.asking.is_some() && ecu.view == View::Confirm)
                .map(|_| (d.id.clone(), d.clone()))
        }) else {
            return;
        };
        let ecu = self.ecus.get_mut(&id).expect("found above");
        let Some(key) = ecu.builder_key() else {
            return;
        };
        let mut ask = ecu.asking.clone().unwrap_or_default();
        let unverified = key.route.identity == Some(Expected::Unverified);
        let mut decision = None;
        let title = format!(
            "Start measurement · {}",
            definition.name.as_deref().unwrap_or(&definition.id)
        );
        let response = components::dialog(
            ctx,
            egui::Id::unique(("ecu-consent", &id)),
            &title,
            |ui| {
                ui.set_width(460.0);
                ui.label(format!(
                    "{} · {} · {:X} → {:X} · {} signals · firmware {}",
                    can_name(key.route.channel),
                    if key.route.master.is_extended() {
                        "29-bit"
                    } else {
                        "11-bit"
                    },
                    key.route.master.raw(),
                    key.route.slave.raw(),
                    key.selected.len(),
                    key.artifact,
                ));
                match key.route.identity {
                    Some(Expected::Epk {
                        address, length, ..
                    }) => {
                        components::status(
                        ui,
                        StatusKind::Info,
                        &format!(
                            "The EPK at {address:08X} ({length} bytes) is compared with the ELF before any DAQ change."
                        ),
                    );
                    }
                    _ => {
                        components::status(
                        ui,
                        StatusKind::Warning,
                        "No identity check is configured: the ECU could run other firmware and values could be wrong.",
                    );
                    }
                }
                components::status(
                ui,
                StatusKind::Warning,
                "FREE_DAQ clears every dynamic DAQ list on this ECU. Previous lists are not restored.",
            );
                if definition.daq.start == DaqStart::WithMeasurement {
                    ui.small("This confirmation holds for this ECU and firmware until the application closes: DAQ then starts with each measurement and is retried while the ECU does not answer.");
                }
                if physical {
                    ui.small("Use an exclusive, authorized bench with hardware TX echo.");
                }
                ui.separator();
                components::checkbox(
                    ui,
                    &mut ask.bench,
                    "I confirm exclusive bench access and authorize XCP on this route",
                );
                components::checkbox(
                    ui,
                    &mut ask.free_daq,
                    "I control all DAQ lists and authorize FREE_DAQ",
                );
                if unverified {
                    components::checkbox(
                        ui,
                        &mut ask.unverified,
                        "I accept measuring without ECU identity proof",
                    );
                }
                ui.horizontal(|ui| {
                    if components::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                        decision = Some(false);
                    }
                    let allowed = ask.bench && ask.free_daq && (!unverified || ask.unverified);
                    if components::button(ui, ButtonKind::Destructive, "Start DAQ", allowed)
                        .clicked()
                    {
                        decision = Some(true);
                    }
                });
            },
        );
        if response.should_close() && decision.is_none() {
            decision = Some(false);
        }
        match decision {
            Some(true) => {
                ecu.consent = Some(Consent {
                    artifact: key.artifact.clone(),
                    revision: key.revision,
                    identity: key.route.identity.unwrap_or(Expected::Unverified),
                    channel: key.route.channel,
                    master: key.route.master,
                    slave: key.route.slave,
                });
                ecu.asking = None;
            }
            Some(false) => {
                ecu.asking = None;
                ecu.wanted = false;
                ecu.stopped = Some(key.route.generation);
            }
            None => ecu.asking = Some(ask),
        }
    }
}

impl Ecu {
    fn builder_key(&self) -> Option<dynamic::Key> {
        self.builder.key().cloned()
    }
}

enum Action {
    Start(String),
    Stop(String),
    Restart(String),
    Setup(String),
}

/// Short status bar text of one ECU.
fn summary(id: &str, view: &View) -> (StatusKind, ToolbarIcon, String) {
    match view {
        View::Idle => (StatusKind::Neutral, ToolbarIcon::Info, id.to_owned()),
        View::Blocked(Blocker::NotRunning) => (
            StatusKind::Neutral,
            ToolbarIcon::Stop,
            format!("{id} · not measuring"),
        ),
        View::Blocked(_) => (
            StatusKind::Warning,
            ToolbarIcon::Warning,
            format!("{id} · setup needed"),
        ),
        View::Startable(n) => (
            StatusKind::Neutral,
            ToolbarIcon::Start,
            format!("{id} · {n} signals · Start DAQ"),
        ),
        View::Preparing => (
            StatusKind::Info,
            ToolbarIcon::Refresh,
            format!("{id} · preparing"),
        ),
        View::Confirm => (
            StatusKind::Warning,
            ToolbarIcon::Warning,
            format!("{id} · confirm start"),
        ),
        View::Connecting(step) => (
            StatusKind::Info,
            ToolbarIcon::Connect,
            format!("{id} · {step}"),
        ),
        View::Measuring {
            signals,
            changed: true,
            ..
        } => (
            StatusKind::Warning,
            ToolbarIcon::Pulse,
            format!("{id} · DAQ {signals} · signals changed"),
        ),
        View::Measuring { signals, .. } => (
            StatusKind::Success,
            ToolbarIcon::Pulse,
            format!("{id} · DAQ {signals} signals"),
        ),
        View::Waiting(text) => (
            StatusKind::Warning,
            ToolbarIcon::Refresh,
            format!("{id} · {text}"),
        ),
        View::Failed(_) => (
            StatusKind::Error,
            ToolbarIcon::Error,
            format!("{id} · DAQ failed"),
        ),
        View::OtherSession => (
            StatusKind::Neutral,
            ToolbarIcon::Info,
            format!("{id} · waiting for other XCP session"),
        ),
    }
}

/// Details menu of one ECU; returns the chosen action.
fn details(
    ui: &mut egui::Ui,
    definition: &EcuDefinition,
    ecu: &Ecu,
    capturing: bool,
) -> Option<Action> {
    let id = definition.id.clone();
    ui.strong(definition.name.as_deref().unwrap_or(&definition.id));
    let mode = match definition.daq.start {
        DaqStart::Manual => "DAQ starts on request",
        DaqStart::WithMeasurement => "DAQ starts with the measurement",
    };
    ui.weak(mode);
    let (kind, _, _) = summary(&id, &ecu.view);
    let text = match &ecu.view {
        View::Idle => "No signals of this ECU are shown.".to_owned(),
        View::Blocked(blocker) => blocker.text().to_owned(),
        View::Startable(n) => format!("{n} shown signals are ready to measure."),
        View::Preparing => "Checking the ELF and the address map…".to_owned(),
        View::Confirm => "Waiting for your confirmation.".to_owned(),
        View::Connecting(step) => format!("{step}…"),
        View::Measuring {
            signals,
            packets,
            changed,
        } => {
            let mut text = format!("Measuring {signals} signals · {packets} packets.");
            if *changed {
                text.push_str(" The shown signals changed: restart DAQ to apply them.");
            }
            text
        }
        View::Waiting(text) | View::Failed(text) => text.clone(),
        View::OtherSession => "Another XCP session is running on this measurement.".to_owned(),
    };
    components::status(ui, kind, &text);
    if let Some(note) = ecu
        .note
        .as_ref()
        .filter(|_| !matches!(ecu.view, View::Failed(_)))
    {
        ui.small(format!("Last attempt: {note}"));
    }
    if let Some((_, signals)) = &ecu.sent {
        ui.collapsing(format!("{} signals", signals.len()), |ui| {
            for key in signals {
                ui.monospace(key.name());
            }
        });
    }
    ui.separator();
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        let measuring = matches!(
            ecu.view,
            View::Measuring { .. }
                | View::Connecting(_)
                | View::Waiting(_)
                | View::Preparing
                | View::Confirm
        );
        if measuring {
            if components::button(ui, ButtonKind::Secondary, "Stop DAQ", true).clicked() {
                action = Some(Action::Stop(id.clone()));
            }
        } else if components::button(
            ui,
            ButtonKind::Primary,
            "Start DAQ",
            capturing && matches!(ecu.view, View::Startable(_) | View::Failed(_)),
        )
        .clicked()
        {
            action = Some(Action::Start(id.clone()));
        }
        if matches!(ecu.view, View::Measuring { changed: true, .. })
            && components::button(ui, ButtonKind::Primary, "Restart DAQ", true).clicked()
        {
            action = Some(Action::Restart(id.clone()));
        }
        if components::button(ui, ButtonKind::Quiet, "ECU setup…", true).clicked() {
            action = Some(Action::Setup(id.clone()));
        }
    });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_never_claim_measurement_without_a_running_session() {
        for view in [
            View::Blocked(Blocker::NoSignals),
            View::Startable(2),
            View::Preparing,
            View::Confirm,
            View::Connecting("Connecting"),
            View::Waiting("No answer".into()),
            View::Failed("x".into()),
            View::OtherSession,
        ] {
            let (kind, _, text) = summary("motor", &view);
            assert_ne!(kind, StatusKind::Success, "{text}");
            assert!(text.starts_with("motor"));
        }
        let (kind, _, text) = summary(
            "motor",
            &View::Measuring {
                signals: 3,
                packets: 1,
                changed: false,
            },
        );
        assert_eq!(kind, StatusKind::Success);
        assert_eq!(text, "motor · DAQ 3 signals");
    }
}
