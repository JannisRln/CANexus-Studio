//! Project-level ECU measurement (DEV-DEC-056).
//!
//! The DAQ list of an ECU is not edited on a page: it is the set of the
//! ECU's signals shown in plots and value displays. Route, firmware,
//! identity and DAQ defaults come from the ECU definition
//! (`canexus/ecus/*.toml`). Dynamic DAQ starts on request or, when the ECU
//! opts in with `[daq] start = "with_measurement"`, with the measurement and
//! is retried with bounded back-off while the ECU does not answer.
//!
//! Defining the ECU and measuring with transmission enabled on its channel
//! authorizes XCP on that route (DEV-DEC-057). Signals without a rate are
//! polled with SHORT_UPLOAD. A connection test sends CONNECT and DISCONNECT
//! only and needs just the route. The capture worker still checks the TX
//! gate, route, capture evidence and plan.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use canexus_core::{
    event::ChannelId,
    measurement::xcp::XcpSignalKey,
    xcp::{
        calibration::{WriteBlock, MAX_BLOCKS},
        daq::ListSpec,
    },
};
use canexus_project::{
    xcp_ecu::{self, DaqStart, EcuDefinition, IdentityContract},
    FileRevision,
};
use canexus_studio::design_system::components::{self, ButtonKind, StatusKind};
use eframe::egui;

use super::{
    artifact_index, blocks, calibration,
    dynamic::{self, Build},
    limits, parameter_sets, routes, signal_list,
    signal_list::NotMeasured,
    Selection,
};
use crate::{
    capture::TxLink,
    project_ui::ProjectUi,
    send_engine::{
        xcp::{Expected, Mode, Phase, PointerNote, PointerNotes, Probe},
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

/// Everything needed to measure one ECU right now.
#[derive(Clone, Debug)]
struct Ready {
    key: dynamic::Key,
    channel: ChannelId,
    signals: Vec<XcpSignalKey>,
}

/// The DAQ session this controller started, with its signals and their rates.
#[derive(Clone, Debug)]
struct Sent {
    probe: Probe,
    signals: Vec<XcpSignalKey>,
    events: Vec<Option<u16>>,
    meanings: Vec<limits::Meaning>,
    /// Plan of the session and which of its signals can be written.
    plan: u64,
    access: calibration::Access,
    /// Arrays of the plan and what the firmware says about them.
    blocks: blocks::Facts,
}

impl Sent {
    fn wanted(&self) -> Wanted {
        Wanted {
            signals: self.signals.clone(),
            events: self.events.clone(),
            meanings: self.meanings.clone(),
            blocks: self.blocks.iter().map(|(key, _)| key.clone()).collect(),
        }
    }
}

/// Quiet time before changed signals or rates restart a running DAQ, so
/// ticking several variables restarts it once.
const SETTLE: Duration = Duration::from_millis(700);

/// Whether `wanted` stayed the same for [`SETTLE`]; a new value starts over.
fn settled<T: PartialEq>(pending: &mut Option<(T, Instant)>, wanted: T, now: Instant) -> bool {
    match pending {
        Some((value, since)) if *value == wanted => now.duration_since(*since) >= SETTLE,
        _ => {
            *pending = Some((wanted, now));
            false
        }
    }
}

/// Signals, event channels, conversions, texts and arrays a restart would use.
#[derive(Clone, Debug, Default, PartialEq)]
struct Wanted {
    signals: Vec<XcpSignalKey>,
    events: Vec<Option<u16>>,
    meanings: Vec<limits::Meaning>,
    blocks: Vec<Selection>,
}

/// Why an ECU cannot measure yet; shown with a pointer to the setup.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Blocker {
    NoSignals,
    /// Every shown signal of the ECU belongs to another firmware file.
    OtherFirmware,
    Setup(String),
    NotRunning,
    NotTransmitting(String),
}

impl Blocker {
    fn text(&self) -> &str {
        match self {
            Self::NoSignals => "Add signals of this ECU to a plot or value display.",
            Self::OtherFirmware => "The shown signals belong to another firmware. Symbol Explorer, Measured: choose Use current firmware.",
            Self::Setup(text) | Self::NotTransmitting(text) => text,
            Self::NotRunning => "Start the measurement to measure this ECU.",
        }
    }
}

/// Variables that a plan preparation found impossible to measure. They are
/// left out, so one of them does not stop the others.
#[derive(Debug, Default)]
struct LeftOut {
    /// Firmware and ranges the finding is valid for.
    basis: Option<(FileRevision, dynamic::Memory)>,
    variables: HashMap<Selection, NotMeasured>,
}

impl LeftOut {
    /// Forgets the finding when the firmware or the ranges changed.
    fn check(&mut self, revision: FileRevision, memory: &dynamic::Memory) {
        let current = self
            .basis
            .as_ref()
            .is_some_and(|(known, last)| *known == revision && last == memory);
        if !current {
            self.basis = Some((revision, memory.clone()));
            self.variables.clear();
        }
    }

    fn add(&mut self, reason: NotMeasured, variables: Vec<Selection>) {
        for variable in variables {
            self.variables.entry(variable).or_insert(reason);
        }
    }

    fn reason(&self, key: &XcpSignalKey) -> Option<NotMeasured> {
        if self.variables.is_empty() {
            return None;
        }
        let variable = Selection::from_key(
            key.symbol().clone(),
            key.ecu().map(|ecu| ecu.as_str().to_owned()),
        )?;
        self.variables.get(&variable).copied()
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
    /// The session this controller started.
    sent: Option<Sent>,
    /// Changed signals or rates waiting to settle before a restart.
    pending: Option<(Wanted, Instant)>,
    /// This controller asked the session to end (stop or restart).
    ending: bool,
    retry_at: Option<Instant>,
    backoff: Duration,
    note: Option<String>,
    test: Test,
    /// Polled variables the ECU refused to read in the running session.
    refused: usize,
    /// Signals behind pointers of the running session that have no value or
    /// are polled instead of measured by DAQ.
    pointers: PointerNotes,
    left_out: LeftOut,
    /// The shown variables that are left out, by reason and name.
    missing: Vec<(NotMeasured, String)>,
    /// Signals with a rate that the running session polls, because the ECU
    /// has no DAQ memory left for them.
    without_room: usize,
    /// `view` as a sentence.
    text: String,
    /// Last evaluation, for the status bar and details.
    view: View,
}

/// Connection test of one ECU: CONNECT and DISCONNECT on its saved route.
#[derive(Clone, Debug, Default, PartialEq)]
enum Test {
    #[default]
    Never,
    Requested,
    Running(Probe),
    Done(StatusKind, String),
}

impl Test {
    fn active(&self) -> bool {
        matches!(self, Self::Requested | Self::Running(_))
    }

    fn done(kind: StatusKind, text: impl Into<String>) -> Self {
        Self::Done(kind, text.into())
    }
}

/// Display state of one ECU.
#[derive(Clone, Debug, Default, PartialEq)]
enum View {
    #[default]
    Idle,
    Blocked(Blocker),
    /// Ready with this content; DAQ starts on request.
    Startable(String),
    Preparing,
    Connecting(&'static str),
    Measuring {
        signals: usize,
        arrays: usize,
        packets: u64,
        changed: bool,
        /// No identity check is configured for this ECU.
        unverified: bool,
        /// Shown variables that have no value.
        missing: usize,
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
    /// XCP signals measured in the last update, for the ECU setup.
    measured: Vec<XcpSignalKey>,
}

/// An array shown in an XCP Array widget.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShownArray(pub(super) Selection);

/// Inputs of one update.
pub(crate) struct Inputs<'a> {
    pub(crate) project: &'a ProjectUi,
    /// XCP signals to measure, and those the user switched off.
    pub(crate) signals: signal_list::Signals,
    /// Arrays shown in the project's XCP Array widgets.
    pub(crate) blocks: Vec<ShownArray>,
    pub(crate) tx: Option<&'a TxLink>,
    /// Capture generation (snapshot epoch); 0 when not capturing.
    pub(crate) generation: u64,
}

impl Inputs<'_> {
    fn outdated_demo(&self) -> bool {
        self.project.open_project().is_some_and(|project| {
            crate::demo_project::is_outdated(project.instance.project_file())
        })
    }
}

const RETRY_MIN: Duration = Duration::from_secs(1);

fn can_name(channel: ChannelId) -> String {
    format!("CAN {}", channel.get() + 1)
}

fn transmission_off(channel: ChannelId) -> String {
    format!(
        "XCP needs transmission on {}: set it to Receive + Transmit in the measurement setup and restart the measurement.",
        can_name(channel)
    )
}

/// Applies unsaved rates like unsaved signals: at once. Everything else that
/// decides what may be sent to which ECU (route, firmware, identity, address
/// ranges, start mode) is used only as saved.
fn use_staged_rates(definitions: &mut [EcuDefinition], staged: Vec<EcuDefinition>) {
    for staged in staged {
        if let Some(definition) = definitions.iter_mut().find(|d| d.id == staged.id) {
            definition.daq.rates = staged.daq.rates;
            definition.daq.events = staged.daq.events;
        }
    }
}

/// Checks the ECU definition and collects its shown signals.
fn assess(
    definition: &EcuDefinition,
    project: &ProjectUi,
    shown: &[XcpSignalKey],
    arrays: &[ShownArray],
    generation: u64,
    left_out: &mut LeftOut,
) -> Result<Ready, Blocker> {
    let setup = |text: &str| Blocker::Setup(text.to_owned());
    let opened = project
        .open_project()
        .ok_or_else(|| setup("No project is open."))?;
    let artifact = definition
        .elf
        .clone()
        .ok_or_else(|| setup("Choose the firmware ELF in the ECU setup."))?;
    let routes::Route {
        channel,
        master,
        slave,
    } = routes::route_of(definition, opened).map_err(setup)?;
    let mut signals: Vec<_> = {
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
    let mut blocks: Vec<Selection> = Vec::new();
    for ShownArray(array) in arrays {
        if array.ecu.as_deref() == Some(definition.id.as_str())
            && blocks.len() < MAX_BLOCKS
            && !blocks.contains(array)
        {
            blocks.push(array.clone());
        }
    }
    if signals.is_empty() && blocks.is_empty() {
        let other = shown
            .iter()
            .any(|key| key.ecu().map(|ecu| ecu.as_str()) == Some(definition.id.as_str()));
        return Err(if other {
            Blocker::OtherFirmware
        } else {
            Blocker::NoSignals
        });
    }
    let index = artifact_index(opened, &artifact)
        .ok_or_else(|| setup(&format!("Firmware {artifact} is missing.")))?;
    let revision = project
        .elf_revision(index)
        .ok_or_else(|| setup("The firmware is not loaded yet."))?;
    let memory = dynamic::ecu_memory(&definition.daq.ranges).map_err(setup)?;
    left_out.check(revision, &memory);
    signals.retain(|key| left_out.reason(key).is_none());
    if signals.is_empty() && blocks.is_empty() {
        return Err(setup(
            "None of the shown variables can be measured: they are outside the RAM of the firmware or the address ranges entered in the ECU setup, or larger than an XCP packet.",
        ));
    }
    // One DAQ list per rate (event channel); signals without a rate of their
    // own use the ECU's default event, and are polled if there is none.
    let events: Vec<Option<u16>> = signals
        .iter()
        .map(|key| definition.daq.event_of(key.name()))
        .collect();
    // An unusable conversion leaves the stored values without a unit.
    let meanings = signals
        .iter()
        .map(|key| limits::meaning_of_path(&definition.id, key.name()))
        .collect();
    let mut epk_extension = None;
    let identity = match definition.identity {
        IdentityContract::Epk {
            address,
            extension,
            length,
        } => Some(
            Expected::epk(address, extension, usize::from(length))
                .ok_or_else(|| setup("The EPK length must be 1–128 bytes."))?,
        ),
        // The plan finds the EPK in the ELF it is made from.
        IdentityContract::EpkFromElf { extension } => {
            epk_extension = Some(extension);
            None
        }
        IdentityContract::None => Some(Expected::Unverified),
        IdentityContract::VendorGetIdBuildId { .. } => {
            return Err(setup(
                "GET_ID build ID checks are started from the XCP Session Manager.",
            ))
        }
    };
    let mode = match events.iter().copied().flatten().min() {
        Some(event) => Mode::Daq(ListSpec {
            list: 0,
            event,
            prescaler: definition.daq.prescaler,
            timestamp: definition.daq.timestamp,
        }),
        None => Mode::Poll(0),
    };
    let route = Probe {
        mode,
        identity,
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
            epk_extension,
            memory,
            ieee: definition.daq.ieee754,
            events,
            meanings,
            blocks,
        },
        channel,
        signals,
    })
}

impl EcuMeasurements {
    /// Qualified paths of the measured signals of `ecu`, sorted and unique.
    pub(crate) fn measured_paths(&self, ecu: &str) -> Vec<String> {
        let mut paths: Vec<String> = self
            .measured
            .iter()
            .filter(|key| key.ecu().map(|key| key.as_str()) == Some(ecu))
            .map(|key| key.name().to_owned())
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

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
            calibration::reset();
            blocks::reset();
        }
        let read = |catalog: &canexus_project::objects::Catalog| -> Vec<EcuDefinition> {
            xcp_ecu::ecu_definitions(catalog)
                .into_iter()
                .filter_map(Result::ok)
                .collect()
        };
        self.definitions = project.map(|p| read(&p.objects)).unwrap_or_default();
        if inputs.project.has_symbol_draft() {
            let staged = inputs.project.symbol_catalog().map(read);
            use_staged_rates(&mut self.definitions, staged.unwrap_or_default());
        }
        limits::update(inputs.project);
        parameter_sets::update(inputs.project);
        self.ecus
            .retain(|id, _| self.definitions.iter().any(|d| d.id == *id));
        self.measured.clone_from(&inputs.signals.measured);
        if let Some(ecu) = signal_list::take_test_request().and_then(|id| self.ecus.get_mut(&id)) {
            ecu.test = Test::Requested;
        }
        let now = Instant::now();
        let mut not_measured: HashMap<_, _> = inputs
            .signals
            .unlisted
            .iter()
            .map(|key| (key.clone(), NotMeasured::NotListed))
            .collect();
        for definition in &self.definitions {
            let ecu = self.ecus.entry(definition.id.clone()).or_default();
            ecu.missing.clear();
            for key in &inputs.signals.measured {
                if let Some(reason) = ecu.left_out.reason(key) {
                    ecu.missing.push((reason, key.name().to_owned()));
                    not_measured.insert(key.clone(), reason);
                }
            }
            ecu.missing.sort();
            ecu.missing.dedup();
            ecu.view = Self::step(ecu, definition, &inputs, ctx, now);
            let running = inputs
                .tx
                .filter(|_| matches!(ecu.view, View::Measuring { .. }))
                .map(|link| link.probe_status().1);
            ecu.refused = running.as_ref().map_or(0, |status| status.refused);
            ecu.without_room = running.as_ref().map_or(0, |status| status.without_room);
            ecu.pointers = running.map_or_else(Default::default, |status| status.pointers);
            ecu.text = view_text(definition, ecu);
        }
        signal_list::set_not_measured(not_measured);
        self.sync_writes(ctx, inputs.tx);
        signal_list::set_states(
            inputs.tx.is_some() && inputs.generation != 0,
            self.definitions
                .iter()
                .filter_map(|definition| {
                    let ecu = self.ecus.get(&definition.id)?;
                    Some(signal_list::EcuState {
                        id: definition.id.clone(),
                        measurement: (summary(&definition.id, &ecu.view).0, state_text(ecu)),
                        test: match &ecu.test {
                            Test::Done(kind, text) => Some((*kind, text.clone())),
                            _ => None,
                        },
                        testing: ecu.test.active(),
                    })
                })
                .collect(),
        );
    }

    /// Sessions that are measuring and are not about to end.
    fn measuring(&self) -> impl Iterator<Item = (&String, &Sent)> {
        self.ecus
            .iter()
            .filter(|(_, ecu)| matches!(ecu.view, View::Measuring { .. }) && !ecu.ending)
            .filter_map(|(id, ecu)| Some((id, ecu.sent.as_ref()?)))
    }

    /// Publishes which variables can be written now and exchanges the writes
    /// of the Calibration Table and the arrays with the capture worker.
    fn sync_writes(&self, ctx: &egui::Context, link: Option<&TxLink>) {
        let sessions = self
            .measuring()
            .map(|(_, sent)| calibration::Session {
                probe: sent.probe,
                plan: sent.plan,
                access: Arc::clone(&sent.access),
            })
            .collect();
        let status = link.map(|link| link.probe_status().1);
        let waiting = calibration::sync(sessions, status.as_ref(), |probe, request| {
            link.ok_or("The measurement is not running")?
                .send(TxCommand::XcpWrite(probe, request))
                .map_err(|_| "The capture worker is busy")
        });
        let sessions: Vec<_> = self
            .measuring()
            .map(|(ecu, sent)| blocks::Session {
                ecu: ecu.clone(),
                probe: sent.probe,
                plan: sent.plan,
                blocks: Arc::clone(&sent.blocks),
            })
            .collect();
        let transferring = blocks::sync(&sessions, status.as_ref(), |probe, request| {
            link.ok_or("The measurement is not running")?
                .send(TxCommand::XcpBlock(probe, request))
                .map_err(|_| "The capture worker is busy")
        });
        if waiting || transferring {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    /// Advances a requested connection test. Returns the view while the test
    /// uses the XCP connection.
    fn step_test(
        ecu: &mut Ecu,
        definition: &EcuDefinition,
        inputs: &Inputs<'_>,
        link: &TxLink,
        ctx: &egui::Context,
    ) -> Option<View> {
        const TESTING: View = View::Connecting("Testing connection");
        let (armed, status) = link.probe_status();
        match ecu.test {
            Test::Running(probe) if status.probe == Some(probe) => {
                if status.busy() {
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return Some(TESTING);
                }
                ecu.test = match (&status.phase, status.reason) {
                    (Phase::Verified(info), None) => {
                        // Measure at once instead of waiting for the retry.
                        ecu.retry_at = None;
                        Test::done(
                            StatusKind::Success,
                            format!(
                                "Connected: the ECU answers (XCP {}.x, MAX_CTO {}, MAX_DTO {}, DAQ {}).",
                                info.protocol_major,
                                info.max_cto,
                                info.max_dto,
                                if info.resources & canexus_core::xcp::daq::RESOURCE != 0 {
                                    "available"
                                } else {
                                    "not available"
                                },
                            ),
                        )
                    }
                    (Phase::Failed(reason), _) => Test::done(StatusKind::Error, reason.clone()),
                    (_, reason) => Test::done(
                        StatusKind::Error,
                        reason.unwrap_or("The connection test ended early."),
                    ),
                };
                None
            }
            // The worker has not taken the request yet.
            Test::Running(_) => {
                ctx.request_repaint_after(Duration::from_millis(50));
                Some(TESTING)
            }
            Test::Requested if status.busy() => {
                let ours = ecu
                    .sent
                    .as_ref()
                    .is_some_and(|sent| status.probe == Some(sent.probe));
                if !ours {
                    ecu.test = Test::done(
                        StatusKind::Warning,
                        "Another XCP session is running. Stop it to test this ECU.",
                    );
                } else if matches!(status.phase, Phase::Measuring { .. }) {
                    ecu.test = Test::done(
                        StatusKind::Success,
                        "Connected: the ECU is being measured right now.",
                    );
                }
                None
            }
            Test::Requested => {
                let route = inputs
                    .project
                    .open_project()
                    .ok_or("No project is open.")
                    .and_then(|opened| routes::route_of(definition, opened));
                let route = match route {
                    Ok(route) => route,
                    Err(reason) => {
                        ecu.test = Test::done(StatusKind::Error, reason);
                        return None;
                    }
                };
                if !armed
                    || !link
                        .target()
                        .transmit_channels()
                        .contains(&route.channel.get())
                {
                    ecu.test = Test::done(StatusKind::Error, transmission_off(route.channel));
                    return None;
                }
                let probe = Probe {
                    mode: Mode::Check,
                    identity: None,
                    generation: inputs.generation,
                    source: crate::capture::SOURCE,
                    channel: route.channel,
                    master: route.master,
                    slave: route.slave,
                    exclusive_confirmed: true,
                    allocation_confirmed: false,
                };
                if status.probe == Some(probe) {
                    // Same request as the last session: its old result would
                    // look like the new one until the worker takes this one.
                    if let Err(error) = link.send(TxCommand::XcpForget(probe)) {
                        ecu.test =
                            Test::done(StatusKind::Error, format!("Request not queued: {error:?}"));
                        return None;
                    }
                    ctx.request_repaint_after(Duration::from_millis(50));
                    return Some(TESTING);
                }
                match link.send(TxCommand::XcpProbe(probe)) {
                    Ok(()) => {
                        ecu.test = Test::Running(probe);
                        ctx.request_repaint_after(Duration::from_millis(50));
                        Some(TESTING)
                    }
                    Err(error) => {
                        ecu.test =
                            Test::done(StatusKind::Error, format!("Request not queued: {error:?}"));
                        None
                    }
                }
            }
            Test::Never | Test::Done(..) => None,
        }
    }

    fn step(
        ecu: &mut Ecu,
        definition: &EcuDefinition,
        inputs: &Inputs<'_>,
        ctx: &egui::Context,
        now: Instant,
    ) -> View {
        let ready = assess(
            definition,
            inputs.project,
            &inputs.signals.measured,
            &inputs.blocks,
            inputs.generation,
            &mut ecu.left_out,
        )
        .map_err(
            |blocker| match blocker {
                Blocker::Setup(text) if inputs.outdated_demo() => Blocker::Setup(format!(
                    "{text} This demo project is from an older version: close it and choose Open demo project on the start page."
                )),
                blocker => blocker,
            },
        );
        let Some(link) = inputs.tx.filter(|_| inputs.generation != 0) else {
            // Measurement stopped: every runtime request ends with it.
            ecu.wanted = false;
            ecu.stopped = None;
            ecu.sent = None;
            ecu.retry_at = None;
            ecu.backoff = Duration::ZERO;
            ecu.builder.clear();
            if ecu.test.active() {
                ecu.test = Test::done(StatusKind::Warning, "The measurement is not running.");
            }
            return match ready {
                Err(Blocker::NoSignals) => View::Idle,
                Err(blocker) => View::Blocked(blocker),
                Ok(_) => View::Blocked(Blocker::NotRunning),
            };
        };
        let testing = Self::step_test(ecu, definition, inputs, link, ctx);
        let auto = definition.daq.start == DaqStart::WithMeasurement;
        let (armed, status) = link.probe_status();
        // The session this controller started is still the engine's.
        let ours = ecu
            .sent
            .as_ref()
            .is_some_and(|sent| status.probe == Some(sent.probe));
        if ours && status.busy() {
            ctx.request_repaint_after(Duration::from_millis(250));
            let running = ecu.sent.as_ref().map(Sent::wanted).unwrap_or_default();
            return match &status.phase {
                Phase::Measuring { packets, .. } => {
                    ecu.backoff = Duration::ZERO;
                    ecu.note = None;
                    let wanted: Wanted = ready
                        .map(|ready| Wanted {
                            signals: ready.signals,
                            events: ready.key.events,
                            meanings: ready.key.meanings,
                            blocks: ready.key.blocks,
                        })
                        .unwrap_or_default();
                    let changed = wanted != running;
                    if !changed {
                        ecu.pending = None;
                    } else if auto && settled(&mut ecu.pending, wanted, now) {
                        // Apply the new signals or rates: stop, then start again.
                        Self::end(ecu, link);
                    }
                    View::Measuring {
                        signals: running.signals.len(),
                        arrays: running.blocks.len(),
                        packets: *packets,
                        changed,
                        unverified: definition.identity == xcp_ecu::IdentityContract::None,
                        missing: ecu.missing.len()
                            + ecu
                                .pointers
                                .iter()
                                .filter(|(_, note)| matches!(note, PointerNote::Fault(_)))
                                .count(),
                    }
                }
                Phase::Preparing(step) => View::Connecting(step),
                Phase::Disconnecting => View::Connecting("Stopping"),
                _ => View::Connecting("Connecting"),
            };
        }
        if let Some(Sent { probe, .. }) = ecu.sent.take() {
            ecu.pending = None;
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
        if let Some(view) = testing {
            return view;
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
            return match &ecu.note {
                Some(note) => View::Failed(note.clone()),
                None => View::Startable(content(ready.signals.len(), ready.key.blocks.len())),
            };
        }
        let channel = ready.channel.get();
        if !armed || !link.target().transmit_channels().contains(&channel) {
            return View::Blocked(Blocker::NotTransmitting(transmission_off(ready.channel)));
        }
        if status.busy() {
            return View::OtherSession;
        }
        if let Some(at) = ecu.retry_at {
            if at > now {
                ctx.request_repaint_after(at - now);
                return View::Waiting(format!(
                    "not connected · retry in {} s",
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
            Build::LeftOut(reason, variables) => {
                // Measure the others: the next frame builds without these.
                ecu.left_out.add(reason, variables);
                ctx.request_repaint();
                return View::Preparing;
            }
            Build::Failed(message) => return View::Failed(message),
            Build::Ready(plan) => plan,
        };
        let mode = match ready.key.route.mode {
            Mode::Daq(spec) => Mode::Dynamic(spec, plan.id),
            _ => Mode::Poll(plan.id),
        };
        // Defining the ECU with its XCP route in the project and measuring
        // with transmission enabled on that channel authorizes XCP, the
        // exclusive route and FREE_DAQ (DEV-DEC-057); no dialog is shown.
        let probe = Probe {
            mode,
            exclusive_confirmed: true,
            // FREE_DAQ is needed, and allowed, only with DAQ lists.
            allocation_confirmed: matches!(mode, Mode::Dynamic(..)),
            ..plan.route()
        };
        if status.probe == Some(probe) {
            // A retry repeats the ended request. Clear the old result first,
            // or it would look like the end of the new session.
            let _ = link.send(TxCommand::XcpForget(probe));
            ctx.request_repaint_after(Duration::from_millis(50));
            return View::Connecting("Connecting");
        }
        let access = ready
            .signals
            .iter()
            .zip(1..)
            .map(|(key, signal)| {
                let access = plan
                    .write_type(signal)
                    .unwrap_or(Err(WriteBlock::NotMapped))
                    .map_err(|block| block.to_string());
                (key.clone(), access)
            })
            .collect();
        let id = plan.id;
        let blocks = ready
            .key
            .blocks
            .into_iter()
            .zip(plan.blocks())
            .map(|(key, block)| (key, block.clone().map_err(|error| error.to_string())))
            .collect();
        match link.send(TxCommand::XcpDynamic(probe, plan)) {
            Ok(()) => {
                ecu.sent = Some(Sent {
                    probe,
                    signals: ready.signals,
                    events: ready.key.events,
                    meanings: ready.key.meanings,
                    plan: id,
                    access,
                    blocks,
                });
                ecu.note = None;
                ctx.request_repaint_after(Duration::from_millis(100));
                View::Connecting("Connecting")
            }
            Err(error) => View::Failed(format!("Request not queued: {error:?}")),
        }
    }

    fn end(ecu: &mut Ecu, link: &TxLink) {
        if let Some(Sent { probe, .. }) = &ecu.sent {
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
            let (kind, _, text) = summary(&definition.id, &ecu.view);
            let color = kind.foreground(ui.visuals());
            let label = egui::RichText::new(text).color(color);
            ui.push_id(("ecu-measure", &definition.id), |ui| {
                let response = ui.menu_button(label, |ui| {
                    ui.set_min_width(280.0);
                    action = details(ui, definition, ecu, tx.is_some());
                });
                let reason = match &ecu.view {
                    View::Blocked(blocker) => Some(blocker.text()),
                    View::Failed(text) => Some(text.as_str()),
                    View::Waiting(_) => ecu.note.as_deref(),
                    View::Measuring { .. } if !ecu.missing.is_empty() || ecu.without_room > 0 => {
                        Some(ecu.text.as_str())
                    }
                    _ => None,
                };
                response.response.on_hover_text(reason.map_or_else(
                    || "ECU measurement · click for details".to_owned(),
                    |reason| format!("{reason}\nClick for details"),
                ));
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
}

enum Action {
    Start(String),
    Stop(String),
    Restart(String),
    Setup(String),
}

/// What a session serves, in words.
fn content(signals: usize, arrays: usize) -> String {
    let signals = match signals {
        0 if arrays > 0 => return format!("{arrays} {}", plural(arrays, "array")),
        n => format!("{n} {}", plural(n, "signal")),
    };
    match arrays {
        0 => signals,
        n => format!("{signals}, {n} {}", plural(n, "array")),
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        noun.to_owned()
    } else {
        format!("{noun}s")
    }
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
        View::Blocked(Blocker::NotTransmitting(_)) => (
            StatusKind::Warning,
            ToolbarIcon::Warning,
            format!("{id} · transmission off"),
        ),
        View::Blocked(_) => (
            StatusKind::Warning,
            ToolbarIcon::Warning,
            format!("{id} · setup needed"),
        ),
        View::Startable(n) => (
            StatusKind::Neutral,
            ToolbarIcon::Start,
            format!("{id} · {n} · Start DAQ"),
        ),
        View::Preparing => (
            StatusKind::Info,
            ToolbarIcon::Refresh,
            format!("{id} · preparing"),
        ),
        View::Connecting(step) => (
            StatusKind::Info,
            ToolbarIcon::Connect,
            format!("{id} · {step}"),
        ),
        View::Measuring {
            signals,
            arrays,
            changed: true,
            ..
        } => (
            StatusKind::Warning,
            ToolbarIcon::Pulse,
            format!(
                "{id} · DAQ {} · changes pending",
                content(*signals, *arrays)
            ),
        ),
        View::Measuring {
            signals,
            arrays,
            unverified: true,
            ..
        } => (
            StatusKind::Warning,
            ToolbarIcon::Pulse,
            format!(
                "{id} · DAQ {} · identity unchecked",
                content(*signals, *arrays)
            ),
        ),
        View::Measuring {
            signals,
            arrays,
            missing: 1..,
            ..
        } => (
            StatusKind::Warning,
            ToolbarIcon::Pulse,
            format!(
                "{id} · DAQ {} · some not measured",
                content(*signals, *arrays)
            ),
        ),
        View::Measuring {
            signals, arrays, ..
        } => (
            StatusKind::Success,
            ToolbarIcon::Pulse,
            format!("{id} · DAQ {}", content(*signals, *arrays)),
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

/// Current state of one ECU in a sentence.
fn view_text(definition: &EcuDefinition, ecu: &Ecu) -> String {
    match &ecu.view {
        View::Idle => "No signals of this ECU are measured: show one in a plot or value display, or switch a measurement list on.".to_owned(),
        View::Blocked(blocker) => blocker.text().to_owned(),
        View::Startable(n) => format!("{n} ready to measure."),
        View::Preparing => "Checking the ELF and the address map…".to_owned(),
        View::Connecting(step) => format!("{step}…"),
        View::Measuring {
            signals,
            arrays,
            packets,
            changed,
            unverified,
            missing: _,
        } => {
            let mut text = format!(
                "Measuring {} · {packets} packets.",
                content(*signals, *arrays)
            );
            if *changed {
                text.push_str(match definition.daq.start {
                    DaqStart::WithMeasurement => {
                        " The signals, rates, units or texts changed: DAQ restarts to apply them."
                    }
                    DaqStart::Manual => {
                        " The signals, rates, units or texts changed: restart DAQ to apply them."
                    }
                });
            }
            if ecu.refused > 0 {
                text.push_str(&format!(
                    " The ECU refused to read {} polled variables.",
                    ecu.refused
                ));
            }
            if ecu.without_room > 0 {
                text.push_str(&format!(
                    " The ECU has no DAQ memory left for {} of them: they are read one after the other instead of at their rate.",
                    ecu.without_room
                ));
            }
            for missing in ecu.missing.chunk_by(|a, b| a.0 == b.0) {
                let names: Vec<_> = missing.iter().map(|(_, name)| name.as_str()).collect();
                text.push_str(&format!(
                    " Not measured: {}. Reason: {}",
                    named(&names),
                    missing[0].0.reason()
                ));
            }
            text.push_str(&pointer_text(&ecu.pointers));
            if *unverified {
                text.push_str(" No identity check is configured: the ECU could run other firmware. Set the EPK in the ECU setup.");
            }
            text
        }
        View::Waiting(text) | View::Failed(text) => text.clone(),
        View::OtherSession => "Another XCP session is running on this measurement.".to_owned(),
    }
}

/// The first names; a long list would hide everything else.
fn named(names: &[impl AsRef<str>]) -> String {
    const SHOWN: usize = 5;
    let shown: Vec<_> = names.iter().take(SHOWN).map(AsRef::as_ref).collect();
    let mut text = shown.join(", ");
    if names.len() > SHOWN {
        text += &format!(" and {} more", names.len() - SHOWN);
    }
    text
}

/// Signals behind pointers that are not measured as requested, and why.
fn pointer_text(notes: &[(String, PointerNote)]) -> String {
    let mut text = String::new();
    let missing: Vec<_> = notes
        .iter()
        .filter_map(|(name, note)| match note {
            PointerNote::Fault(fault) => Some(format!("{name} ({fault})")),
            PointerNote::Polled => None,
        })
        .collect();
    if !missing.is_empty() {
        text += &format!(
            " No value now: {}. It is read as soon as the pointer is valid.",
            named(&missing)
        );
    }
    let polled: Vec<_> = notes
        .iter()
        .filter(|(_, note)| *note == PointerNote::Polled)
        .map(|(name, _)| name.as_str())
        .collect();
    if !polled.is_empty() {
        text += &format!(
            " Read every 100 ms instead of by DAQ, because the pointer changed after the start: {}. Restart DAQ to measure at the selected rate.",
            named(&polled)
        );
    }
    text
}

/// State with the reason of the last failed attempt.
fn state_text(ecu: &Ecu) -> String {
    match (&ecu.view, &ecu.note) {
        (View::Waiting(text), Some(note)) => format!("{note} ({text})"),
        _ => ecu.text.clone(),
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
    let text = view_text(definition, ecu);
    components::status(ui, kind, &text);
    if let Some(note) = ecu
        .note
        .as_ref()
        .filter(|_| !matches!(ecu.view, View::Failed(_)))
    {
        ui.small(format!("Last attempt: {note}"));
    }
    if let Some(Sent {
        signals, events, ..
    }) = &ecu.sent
    {
        ui.collapsing(format!("{} signals", signals.len()), |ui| {
            egui::Grid::new(("ecu-signal-rates", &definition.id))
                .num_columns(2)
                .show(ui, |ui| {
                    for (key, event) in signals.iter().zip(events) {
                        ui.monospace(key.name());
                        ui.weak(event.map_or_else(
                            || "Polling".to_owned(),
                            |event| definition.daq.event_name(event),
                        ));
                        ui.end_row();
                    }
                });
        });
    }
    signal_list::connection_test(
        ui,
        &id,
        (!capturing).then_some("Start the measurement first."),
    );
    ui.separator();
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        let measuring = matches!(
            ecu.view,
            View::Measuring { .. } | View::Connecting(_) | View::Waiting(_) | View::Preparing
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
    fn only_rates_apply_before_they_are_saved() {
        let demo = include_str!("../../../assets/demo-project/canexus/ecus/demo_ecu.toml");
        let saved = xcp_ecu::parse_ecu("demo_ecu", demo).unwrap();
        let mut staged = saved.clone();
        staged.daq.rates.insert("vehicle_speed_kmh".into(), 1);
        staged.daq.ranges.clear();
        staged.daq.event = Some(2);
        staged.identity = IdentityContract::None;
        staged.transport.as_mut().unwrap().master_id = 1;
        let mut used = [saved.clone()];
        use_staged_rates(&mut used, vec![staged]);
        let mut expected = saved;
        expected.daq.rates.insert("vehicle_speed_kmh".into(), 1);
        assert_eq!(used, [expected]);
    }

    #[test]
    fn several_quick_changes_restart_daq_once() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut pending = None;
        assert!(!settled(&mut pending, 1, at(0)));
        assert!(!settled(&mut pending, 1, at(500)));
        assert!(
            !settled(&mut pending, 2, at(600)),
            "a new change waits again"
        );
        assert!(!settled(&mut pending, 2, at(1_200)));
        assert!(settled(&mut pending, 2, at(1_300)));
    }

    #[test]
    fn signals_behind_unusable_pointers_say_why() {
        use canexus_core::xcp::calibration::PointerFault;
        let note = |name: &str, note| (name.to_owned(), note);
        assert_eq!(pointer_text(&[]), "");
        assert_eq!(
            pointer_text(&[
                note("*map", PointerNote::Fault(PointerFault::Null)),
                note("gear->ratio", PointerNote::Polled),
            ]),
            " No value now: *map (the pointer is null). It is read as soon as the pointer is valid. Read every 100 ms instead of by DAQ, because the pointer changed after the start: gear->ratio. Restart DAQ to measure at the selected rate."
        );
    }

    #[test]
    fn variables_without_an_address_are_left_out_until_the_ranges_change() {
        use canexus_core::{
            can::CanId,
            xcp::{scalar::ElementMap, AddressGranularity},
        };
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        let revision = |elf: &[u8]| {
            std::fs::write(dir.path().join("firmware.elf"), elf).unwrap();
            std::fs::write(
                &manifest,
                "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
            )
            .unwrap();
            let project = canexus_project::load(&manifest).unwrap();
            canexus_project::ElfArtifact::load(&project, 0, 1 << 20)
                .unwrap()
                .revision()
        };
        let range = |start| {
            dynamic::Memory::Entered(vec![ElementMap::new(
                start,
                64,
                0,
                0,
                AddressGranularity::Byte,
            )
            .unwrap()])
        };
        let variable = |name: &str| Selection {
            root: name.to_owned(),
            unit: Some("main.c".to_owned()),
            ecu: Some("ecu".to_owned()),
            ..Selection::default()
        };
        let key = |name: &str| {
            XcpSignalKey::new(
                "firmware.elf".to_owned(),
                Some(canexus_core::xcp::sessions::EcuKey::new("ecu").unwrap()),
                ChannelId::new(0),
                CanId::standard(0x600).unwrap(),
                CanId::standard(0x601).unwrap(),
                variable(name).key(),
            )
            .unwrap()
        };
        let first = revision(b"first");
        let mut left_out = LeftOut::default();
        left_out.check(first, &range(0x1000));
        left_out.add(NotMeasured::OutsideRanges, vec![variable("constant")]);
        left_out.add(
            NotMeasured::OutsideRanges,
            vec![variable("constant"), variable("other")],
        );
        assert_eq!(left_out.variables.len(), 2);
        left_out.check(first, &range(0x1000));
        assert_eq!(
            left_out.reason(&key("constant")),
            Some(NotMeasured::OutsideRanges)
        );
        assert!(left_out.reason(&key("speed")).is_none());
        left_out.check(first, &range(0x2000));
        assert!(left_out.reason(&key("constant")).is_none(), "new ranges");
        left_out.add(NotMeasured::OutsideRanges, vec![variable("constant")]);
        left_out.check(revision(b"second build"), &range(0x2000));
        assert!(left_out.reason(&key("constant")).is_none(), "new firmware");
    }

    #[test]
    fn summaries_never_claim_measurement_without_a_running_session() {
        for view in [
            View::Blocked(Blocker::NoSignals),
            View::Blocked(Blocker::OtherFirmware),
            View::Startable("2 signals".into()),
            View::Preparing,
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
                arrays: 0,
                packets: 1,
                changed: false,
                unverified: false,
                missing: 0,
            },
        );
        assert_eq!(kind, StatusKind::Success);
        assert_eq!(text, "motor · DAQ 3 signals");
        let (kind, _, text) = summary(
            "motor",
            &View::Measuring {
                signals: 3,
                arrays: 0,
                packets: 1,
                changed: false,
                unverified: true,
                missing: 0,
            },
        );
        assert_eq!(
            kind,
            StatusKind::Warning,
            "unchecked identity is never plain success"
        );
        assert!(text.ends_with("identity unchecked"));
        assert_eq!(content(1, 2), "1 signal, 2 arrays");
        assert_eq!(content(0, 1), "1 array");
        assert_eq!(named(&["a", "b"]), "a, b");
        assert_eq!(named(&["x"; 9]), "x, x, x, x, x and 4 more");
    }
}
