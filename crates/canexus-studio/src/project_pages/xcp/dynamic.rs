//! Runtime-only, read-only ELF mapping and guarded DAQ preparation.
use super::{
    artifact_index, components, egui, limits::Meaning, signal_list::NotMeasured, ButtonKind,
    ElfArtifact, LoadedProject, ProjectUi, Selection, StatusKind, WorkerPermit, XcpView,
    MAX_ELF_BYTES,
};
use crate::send_engine::xcp::{DynamicPlan, Expected, Mode, Probe};
use canexus_core::dbc::import::DbcValueEntry;
use canexus_core::measurement::xcp::{XcpSignalDescriptor, XcpSignalKey};
use canexus_core::xcp::{
    calibration::{CalibrationSession, Config, MemoryMap},
    dwarf,
    dynamic_daq::Signal,
    identity::{elf_build_id, BuildIdContract, DaqIdentity},
    metadata::{self, Definitions, Metadata, SymbolRef},
    scalar::{ElementMap, MapError},
    AddressGranularity, Padding,
};
use canexus_project::{xcp_conversions::Conversion, ElfWatchWorker, FileRevision};
use std::{
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

/// Most read-only ranges of one plan (TriCore: DSPRs of several cores, LMU).
const MAX_RANGES: usize = 8;

/// One read-only range as typed by the user.
#[derive(Clone, Default, Debug)]
struct Range {
    start: String,
    length: String,
    extension: String,
    /// Empty means the ECU uses the ELF address (identity mapping).
    address: String,
}

impl Range {
    fn parse(&self) -> Result<ElementMap, &'static str> {
        let start = u64::from_str_radix(hex(&self.start), 16)
            .map_err(|_| "Enter a hexadecimal ELF range start.")?;
        let length = self.length.trim();
        let length = match length.strip_prefix("0x").or(length.strip_prefix("0X")) {
            Some(hex) => u64::from_str_radix(hex, 16),
            None => length.parse(),
        }
        .map_err(|_| "Enter the byte length of the readable range (decimal or 0x hex).")?;
        let address = if self.address.trim().is_empty() {
            u32::try_from(start).map_err(|_| "The ELF start needs an explicit 32-bit ECU start.")?
        } else {
            u32::from_str_radix(hex(&self.address), 16)
                .map_err(|_| "Enter a hexadecimal ECU range start.")?
        };
        ElementMap::new(
            start,
            length,
            u8::from_str_radix(hex(&self.extension), 16)
                .map_err(|_| "Enter the address extension in hex (00–FF).")?,
            address,
            AddressGranularity::Byte,
        )
        .map_err(|_| "A range is empty or overflows the address space.")
    }
}

/// Hex digits without surrounding blanks or a `0x` prefix.
fn hex(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("0x")
        .or(text.strip_prefix("0X"))
        .unwrap_or(text)
}

#[derive(Debug)]
struct Mapping {
    ranges: Vec<Range>,
    ieee: bool,
}

impl Default for Mapping {
    fn default() -> Self {
        Self {
            ranges: vec![Range::default()],
            ieee: false,
        }
    }
}

impl Mapping {
    fn show(&mut self, ui: &mut egui::Ui) {
        ui.strong("Read-only address map · byte addressing");
        ui.small("Leave ECU start empty when the ECU uses the ELF addresses (TriCore, most 32-bit MCUs).");
        let mut remove = None;
        let removable = self.ranges.len() > 1;
        for (index, range) in self.ranges.iter_mut().enumerate() {
            ui.push_id(index, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (name, value, width) in [
                        ("ELF start (hex)", &mut range.start, 90.0),
                        ("Length (bytes)", &mut range.length, 70.0),
                        ("ECU start (hex)", &mut range.address, 90.0),
                        ("Extension (hex)", &mut range.extension, 40.0),
                    ] {
                        components::text_field(
                            ui,
                            name,
                            egui::TextEdit::singleline(value)
                                .desired_width(width)
                                .char_limit(18),
                            false,
                        );
                    }
                    if removable
                        && components::button(ui, ButtonKind::Quiet, "Remove range", true).clicked()
                    {
                        remove = Some(index);
                    }
                });
            });
        }
        if let Some(index) = remove {
            self.ranges.remove(index);
        }
        if self.ranges.len() < MAX_RANGES
            && components::button(ui, ButtonKind::Quiet, "Add range", true)
                .on_hover_text("For example DSPR of another core or LMU RAM")
                .clicked()
        {
            self.ranges.push(Range {
                extension: "00".into(),
                ..Range::default()
            });
        }
        components::checkbox(
            ui,
            &mut self.ieee,
            "Target uses IEEE-754 floats and 0/1 booleans",
        );
    }

    fn parse(&self) -> Result<Vec<ElementMap>, &'static str> {
        self.ranges.iter().map(Range::parse).collect()
    }
}

/// Everything a dynamic DAQ plan depends on; a change rebuilds the plan.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Key {
    pub(super) generation: u64,
    pub(super) revision: FileRevision,
    pub(super) artifact: String,
    pub(super) selected: Vec<Selection>,
    /// Without an identity, the plan takes the EPK the ELF declares, see
    /// [`Self::epk_extension`]; the plan's own route has it.
    pub(super) route: Probe,
    /// Address extension of an EPK whose place comes from the ELF.
    pub(super) epk_extension: Option<u8>,
    pub(super) memory: Memory,
    pub(super) ieee: bool,
    /// Event channel per selection (measurement rate), `None` for a polled
    /// selection; empty measures every selection in one list on the route's
    /// event. The route's spec must use the lowest of these events: it
    /// becomes list 0. Without any event the route's mode is polling.
    pub(super) events: Vec<Option<u16>>,
    /// Conversion and texts of the project per selection; empty for none.
    pub(super) meanings: Vec<Meaning>,
    /// Arrays and data blocks, which are read and written on request.
    pub(super) blocks: Vec<Selection>,
}

/// One DAQ list per distinct event in ascending event order, numbered from
/// 0; signal IDs are the one-based selection positions. Selections without
/// an event are in no list.
pub(super) fn group_lists(
    base: canexus_core::xcp::daq::ListSpec,
    events: &[Option<u16>],
) -> Vec<canexus_core::xcp::dynamic_daq::ListRequest> {
    let mut distinct: Vec<u16> = events.iter().copied().flatten().collect();
    distinct.sort_unstable();
    distinct.dedup();
    distinct
        .iter()
        .enumerate()
        .map(
            |(list, &event)| canexus_core::xcp::dynamic_daq::ListRequest {
                spec: canexus_core::xcp::daq::ListSpec {
                    list: list as u16,
                    event,
                    ..base
                },
                signals: events
                    .iter()
                    .enumerate()
                    .filter(|(_, &other)| other == Some(event))
                    .map(|(index, _)| index as u64 + 1)
                    .collect(),
            },
        )
        .collect()
}

/// Memory of the ECU that a plan may use.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Memory {
    /// Somebody entered these ranges. They permit measuring and, together
    /// with the other checks of every variable, writing.
    Entered(Vec<ElementMap>),
    /// The writable memory the ELF allocates, at the addresses of the ELF.
    /// It follows every new build and permits only measuring.
    Firmware,
}

impl Memory {
    /// The address maps of the plan for the firmware in `elf`.
    fn maps(&self, elf: &[u8]) -> Result<Vec<MemoryMap>, String> {
        let (mappings, writable) = match self {
            Self::Entered(mappings) => (mappings.clone(), true),
            Self::Firmware => (firmware_memory(elf)?, false),
        };
        Ok(mappings
            .into_iter()
            .map(|mapping| MemoryMap {
                mapping,
                readable: true,
                // Whether a variable can be written is decided per variable:
                // not constant, in writable memory of the ELF, and only with
                // a verified identity.
                writable,
            })
            .collect())
    }
}

/// The writable memory of an ELF at the same addresses in the ECU. XCP has 32
/// address bits, so memory above them is left out.
fn firmware_memory(elf: &[u8]) -> Result<Vec<ElementMap>, String> {
    let ranges = canexus_core::xcp::identity::elf_writable_ranges(elf)
        .map_err(|e| format!("ELF memory: {e:?}"))?;
    let maps: Vec<_> = join_ranges(ranges, MAX_FIRMWARE_RANGES)
        .into_iter()
        .filter_map(|(start, length)| {
            let address = u32::try_from(start).ok()?;
            ElementMap::new(start, length, 0, address, AddressGranularity::Byte).ok()
        })
        .collect();
    if maps.is_empty() {
        return Err(
            "The ELF allocates no writable memory. Enter the address ranges in the ECU setup."
                .into(),
        );
    }
    Ok(maps)
}

/// Most ranges taken from an ELF, which can have one per output section.
const MAX_FIRMWARE_RANGES: usize = 64;

/// Joins neighbouring ranges (start and length, ascending) across the
/// smallest gaps until at most `most` are left. Only ELF variables are ever
/// read, so a range that also covers a gap admits nothing in the gap.
pub(super) fn join_ranges(mut found: Vec<(u64, u64)>, most: usize) -> Vec<(u64, u64)> {
    while found.len() > most.max(1) {
        let gap = |i: usize| found[i + 1].0 - (found[i].0 + found[i].1);
        let at = (0..found.len() - 1)
            .min_by_key(|&i| gap(i))
            .expect("more than one range");
        let (start, length) = found.remove(at + 1);
        found[at].1 = start + length - found[at].0;
    }
    found
}

/// Memory of an ECU definition (`[daq] ranges`).
pub(super) fn ecu_memory(
    ranges: &[canexus_project::xcp_ecu::DaqRange],
) -> Result<Memory, &'static str> {
    if ranges.is_empty() {
        return Ok(Memory::Firmware);
    }
    ranges
        .iter()
        .map(|range| {
            let address = match range.ecu_start {
                Some(address) => address,
                None => u32::try_from(range.elf_start)
                    .map_err(|_| "An ELF range above 4 GiB needs an explicit ECU start.")?,
            };
            ElementMap::new(
                range.elf_start,
                range.length,
                range.extension,
                address,
                AddressGranularity::Byte,
            )
            .map_err(|_| "A range is empty or overflows the address space.")
        })
        .collect::<Result<_, _>>()
        .map(Memory::Entered)
}

/// Progress of an off-thread plan preparation.
#[derive(Debug)]
pub(super) enum Build {
    Working,
    Ready(Arc<DynamicPlan>),
    /// These variables cannot be measured, for the given reason. The others
    /// can be measured with a plan without them.
    LeftOut(NotMeasured, Vec<Selection>),
    Failed(String),
}

/// Why a plan could not be prepared.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Problem {
    LeftOut(NotMeasured, Vec<Selection>),
    Other(String),
}

impl From<String> for Problem {
    fn from(text: String) -> Self {
        Self::Other(text)
    }
}

impl From<&str> for Problem {
    fn from(text: &str) -> Self {
        Self::Other(text.to_owned())
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeftOut(reason, variables) => {
                let names: Vec<_> = variables.iter().map(Selection::label).collect();
                write!(f, "{}: {}.", reason.label(), names.join(", "))
            }
            Self::Other(text) => f.write_str(text),
        }
    }
}

impl Key {
    fn conversion(&self, index: usize) -> Option<&Conversion> {
        self.meanings.get(index)?.conversion.as_ref()
    }

    /// Texts of the project, else the enumerators of the firmware.
    fn labels(&self, index: usize, catalog: &dwarf::Catalog<'_>) -> Vec<DbcValueEntry> {
        let own = self.meanings.get(index).and_then(|own| own.texts.as_ref());
        match own {
            Some(texts) => texts
                .iter()
                .map(|(&raw, label)| DbcValueEntry {
                    raw,
                    label: label.clone(),
                })
                .collect(),
            None => super::value_labels(catalog, &self.selected[index]),
        }
    }

    /// The conversions in the form the decoder of the ECU answers takes.
    fn definitions(&self) -> Result<Definitions, String> {
        let entries = self
            .selected
            .iter()
            .enumerate()
            .filter_map(|(index, selection)| {
                let conversion = self.conversion(index)?;
                let key = selection.key();
                if self.selected[..index]
                    .iter()
                    .any(|other| other.key() == key)
                {
                    return None;
                }
                let symbol = SymbolRef::Direct { selector: key };
                let conversion = if conversion.is_identity() {
                    metadata::Conversion::Identity {}
                } else if let Some(points) = &conversion.table {
                    metadata::Conversion::Table {
                        points: points.clone(),
                    }
                } else if conversion.reciprocal {
                    metadata::Conversion::Reciprocal {
                        scale: conversion.factor,
                        offset: conversion.offset,
                    }
                } else {
                    metadata::Conversion::Linear {
                        scale: conversion.factor,
                        offset: conversion.offset,
                    }
                };
                let metadata = Metadata {
                    conversion,
                    ..Metadata::default()
                };
                Some((symbol, metadata))
            });
        Definitions::from_metadata("project", entries)
            .map_err(|error| format!("Conversions of the project: {error:?}"))
    }

    pub(super) fn prepare(&self, project: &LoadedProject) -> Result<Arc<DynamicPlan>, Problem> {
        let index = artifact_index(project, &self.artifact).ok_or("Select a current ELF")?;
        let elf = ElfArtifact::load(project, index, MAX_ELF_BYTES)
            .map_err(|e| format!("ELF load: {e:?}"))?;
        if elf.revision() != self.revision {
            return Err("ELF revision changed. Inspect it again.".into());
        }
        let expected = match (self.route.identity, self.epk_extension) {
            (Some(expected), None) => expected,
            (None, Some(extension)) => firmware_epk(elf.bytes(), extension)?,
            _ => return Err("Choose an ECU identity check".into()),
        };
        let route = Probe {
            identity: Some(expected),
            ..self.route
        };
        let (contract, identity) = match expected {
            Expected::BuildId { kind, .. } => {
                if elf_build_id(elf.bytes()).map_err(|e| format!("ELF build ID: {e:?}"))?
                    != expected.build_id()
                {
                    return Err("ELF build changed. Inspect it again.".into());
                }
                let contract = BuildIdContract::new(kind).ok_or("Invalid GET_ID type")?;
                (Some(contract), DaqIdentity::BuildId(contract))
            }
            Expected::Epk {
                address,
                extension,
                length,
            } => (
                None,
                DaqIdentity::Epk {
                    address,
                    extension,
                    length,
                },
            ),
            Expected::Unverified => (None, DaqIdentity::Unverified),
        };
        // A saved type contract must also hold when preparing a live plan,
        // even when the offline explorer has never been opened this session.
        let catalog = elf
            .prepare_catalog()
            .map_err(|e| format!("ELF catalog: {e:?}"))?;
        let (mut missing, mut too_large) = (Vec::new(), Vec::new());
        for selection in &self.selected {
            super::resolution::check_ecu(project, &self.artifact, selection)?;
            let Ok(facts) = super::scalar_facts(catalog.borrow_dependent(), selection) else {
                missing.push(selection.clone());
                continue;
            };
            if facts.bytes >= MAX_CTO {
                too_large.push(selection.clone());
            }
        }
        if !missing.is_empty() {
            return Err(Problem::LeftOut(NotMeasured::NotInFirmware, missing));
        }
        if !too_large.is_empty() {
            return Err(Problem::LeftOut(NotMeasured::TooLarge, too_large));
        }
        let maps = self.memory.maps(elf.bytes())?;
        let session = CalibrationSession::new_prepared(
            elf.bytes(),
            catalog.borrow_dependent(),
            self.definitions()?,
            Config {
                endpoint: self.route.generation,
                maps: &maps,
                identity_contract: contract,
                max_cto: MAX_CTO as u8,
                max_dto: 8,
                padding: Padding::AllowTrailing,
                dwarf_limits: dwarf::Limits::default(),
                ieee754_and_canonical_bool: self.ieee,
            },
        )
        .map_err(|e| format!("ELF session: {e:?}"))?;
        let symbols: Vec<_> = self
            .selected
            .iter()
            .map(|s| SymbolRef::Direct { selector: s.key() })
            .collect();
        let unreadable: Vec<_> = self
            .selected
            .iter()
            .zip(&symbols)
            .filter(|(_, symbol)| {
                matches!(
                    session.check_readable(symbol),
                    Err(canexus_core::xcp::calibration::Error::Mapping(
                        MapError::OutsideRange
                    ))
                )
            })
            .map(|(selection, _)| selection.clone())
            .collect();
        if !unreadable.is_empty() {
            return Err(Problem::LeftOut(NotMeasured::OutsideRanges, unreadable));
        }
        let signals: Vec<_> = symbols
            .iter()
            .enumerate()
            .map(|(i, symbol)| Signal {
                id: i as u64 + 1,
                symbol,
            })
            .collect();
        let prepared = session
            .prepare_daq_with(&signals, identity, elf.bytes())
            .map_err(|e| match e {
                canexus_core::xcp::calibration::Error::EpkNotInArtifact => {
                    "The EPK address and length are not inside a read-only ELF segment.".to_owned()
                }
                e => format!("DAQ mapping: {e:?}"),
            })?
            .with_blocks(
                self.blocks
                    .iter()
                    .map(|block| session.prepare_block(&block.key(), elf.bytes()))
                    .collect(),
            );
        let descriptors = self
            .selected
            .iter()
            .enumerate()
            .map(|(index, selection)| {
                let ecu = selection
                    .ecu
                    .as_deref()
                    .map(canexus_core::xcp::sessions::EcuKey::new)
                    .transpose()
                    .map_err(|_| "Invalid logical ECU key")?;
                let key = XcpSignalKey::new(
                    self.artifact.clone(),
                    ecu,
                    self.route.channel,
                    self.route.master,
                    self.route.slave,
                    selection.key(),
                )
                .ok_or("Invalid measurement object")?;
                let conversion = self.conversion(index);
                let descriptor = XcpSignalDescriptor {
                    key,
                    unit: conversion
                        .map(|conversion| conversion.unit.clone())
                        .unwrap_or_default(),
                    labels: self.labels(index, catalog.borrow_dependent()),
                    meaning: None,
                };
                // The firmware tells the type.
                let basis = (&self.revision, conversion, self.ieee);
                Ok::<_, &str>(descriptor.meaning_from(&basis))
            })
            .collect::<Result<Vec<_>, _>>()?;
        elf.verify_contents()
            .map_err(|e| format!("ELF verification: {e:?}"))?;
        if self.events.is_empty() {
            return Ok(DynamicPlan::new(
                route,
                prepared,
                elf.monitor(),
                descriptors,
            ));
        }
        if self.events.len() != self.selected.len() {
            return Err("Invalid measurement rates".into());
        }
        let polled: Vec<u64> = self
            .events
            .iter()
            .enumerate()
            .filter(|(_, event)| event.is_none())
            .map(|(index, _)| index as u64 + 1)
            .collect();
        let all_polled = polled.len() == self.selected.len();
        let lists = match self.route.mode {
            Mode::Daq(base) if !all_polled => group_lists(base, &self.events),
            Mode::Poll(0) if all_polled => Vec::new(),
            _ => return Err("Invalid DAQ route".into()),
        };
        let prepared = prepared.with_polled(polled, MAX_CTO).map_err(|_| {
            "A variable without a rate is larger than 7 bytes and cannot be polled on Classic CAN. Set a rate or remove it."
        })?;
        Ok(DynamicPlan::grouped(
            route,
            prepared,
            elf.monitor(),
            descriptors,
            lists,
        ))
    }
}

/// The identity check with the EPK that the ELF declares.
fn firmware_epk(elf: &[u8], extension: u8) -> Result<Expected, String> {
    let epk = canexus_core::xcp::identity::automatic_epk(elf).map_err(|unclear| {
        format!("{unclear}. Enter the EPK address and length in the ECU setup.")
    })?;
    Expected::epk(epk.address, extension, epk.bytes.len())
        .ok_or_else(|| "The EPK length must be 1–128 bytes.".into())
}

/// Largest XCP command and response on Classic CAN.
const MAX_CTO: usize = 8;

type ResultPlan = Result<Arc<DynamicPlan>, Problem>;

#[derive(Default)]
pub(super) struct Setup {
    mapping: Mapping,
    key: Option<Key>,
    pending: Option<mpsc::Receiver<ResultPlan>>,
    plan: Option<Arc<DynamicPlan>>,
    watch: Option<ElfWatchWorker>,
    problem: Option<Problem>,
}

impl std::fmt::Debug for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamicSetup")
            .field("prepared", &self.plan.is_some())
            .finish_non_exhaustive()
    }
}

impl Setup {
    pub(super) fn clear(&mut self) {
        self.watch = None;
        self.pending = None;
        self.plan = None;
        self.key = None;
        self.problem = None;
    }

    pub(super) fn refresh(&mut self, project: &ProjectUi, view: &XcpView) {
        if self.key.as_ref().is_some_and(|key| {
            key.generation != project.elf_generation()
                || view.artifact.as_ref() != Some(&key.artifact)
                || view
                    .current_artifact(project)
                    .and_then(|index| project.elf_revision(index))
                    != Some(key.revision)
        }) || self.plan.as_ref().is_some_and(|p| !p.current())
        {
            self.clear();
        }
    }

    fn start(&mut self, project: LoadedProject, ctx: egui::Context) -> Result<(), String> {
        let key = self.key.clone().ok_or("Missing DAQ settings")?;
        let permit = WorkerPermit::acquire()?;
        let (send, receive) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("xcp-elf-daq".into())
            .spawn(move || {
                let _permit = permit;
                let _ = send.send(key.prepare(&project));
                ctx.request_repaint();
            })
            .map_err(|e| format!("ELF worker: {e}"))?;
        self.pending = Some(receive);
        Ok(())
    }

    fn poll(&mut self, project: &ProjectUi) -> Result<(), Problem> {
        let Some(receiver) = &self.pending else {
            return Ok(());
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(_) => Err("ELF preparation stopped unexpectedly".into()),
        };
        self.pending = None;
        let plan = result?;
        project.track_xcp_elf(plan.monitor.clone());
        if !plan.current() {
            return Err(
                "Cannot monitor this ELF. Reload the project or close unused plans.".into(),
            );
        }
        // The capture worker polls the revocation token every pass.
        let (wake, _) = mpsc::sync_channel(1);
        self.watch = Some(
            ElfWatchWorker::start(
                vec![plan.monitor.clone()],
                Duration::from_millis(100),
                wake,
                || (),
            )
            .map_err(|e| format!("ELF monitor: {e:?}"))?,
        );
        self.plan = Some(plan);
        Ok(())
    }

    /// Prepares the plan of `key` off the GUI thread. A failure stays until
    /// the key changes or [`Self::clear`] is called.
    pub(super) fn ensure(&mut self, key: Key, project: &ProjectUi, ctx: &egui::Context) -> Build {
        if self.plan.as_ref().is_some_and(|plan| !plan.current()) || self.key.as_ref() != Some(&key)
        {
            self.clear();
            self.key = Some(key);
        }
        if let Err(problem) = self.poll(project) {
            self.problem = Some(problem);
        }
        if let Some(plan) = self.plan.as_ref().filter(|plan| plan.current()) {
            return Build::Ready(Arc::clone(plan));
        }
        if self.pending.is_some() {
            return Build::Working;
        }
        match &self.problem {
            Some(Problem::LeftOut(reason, variables)) => {
                return Build::LeftOut(*reason, variables.clone())
            }
            Some(Problem::Other(message)) => return Build::Failed(message.clone()),
            None => {}
        }
        let Some(opened) = project.open_project() else {
            return Build::Failed("No project is open.".into());
        };
        match self.start(opened.clone(), ctx.clone()) {
            Ok(()) => Build::Working,
            Err(message) => {
                self.problem = Some(message.clone().into());
                Build::Failed(message)
            }
        }
    }

    /// Read-only identity map of the demo firmware DSPR RAM served by the
    /// simulated ECU of the virtual capture.
    pub(super) fn apply_simulated_preset(&mut self) {
        self.mapping = Mapping {
            ranges: vec![Range {
                start: format!("{:08X}", crate::virtual_xcp::RAM_BASE),
                length: crate::virtual_xcp::RAM_LEN.to_string(),
                extension: "00".into(),
                address: String::new(),
            }],
            ieee: true,
        };
        self.clear();
    }

    /// Whether the read-only address map is complete.
    pub(super) fn mapping_ready(&self) -> bool {
        self.mapping.parse().is_ok()
    }

    pub(super) fn controls(&mut self, ui: &mut egui::Ui, view: &XcpView) {
        self.mapping.show(ui);
        ui.collapsing(format!("{} signals in list 0", view.selected.len()), |ui| {
            for s in &view.selected {
                ui.monospace(s.label());
            }
        });
    }

    pub(super) fn prepare(
        &mut self,
        ui: &mut egui::Ui,
        view: &XcpView,
        project: &ProjectUi,
        route: Probe,
    ) -> Option<Arc<DynamicPlan>> {
        if view.selected.is_empty() || view.current_artifact(project).is_none() {
            self.clear();
            ui.label("Inspect the firmware and add static scalar measurements in DAQ setup.");
            return None;
        }
        let mapping = match self.mapping.parse() {
            Ok(map) => map,
            Err(reason) => {
                self.clear();
                ui.label(reason);
                return None;
            }
        };
        let key = Key {
            generation: project.elf_generation(),
            revision: project.elf_revision(view.current_artifact(project)?)?,
            artifact: view.artifact.clone()?,
            selected: view.selected.clone(),
            route,
            epk_extension: None,
            memory: Memory::Entered(mapping),
            ieee: self.mapping.ieee,
            events: Vec::new(),
            meanings: view
                .selected
                .iter()
                .map(|selection| match selection.ecu.as_deref() {
                    Some(ecu) => super::limits::meaning_of_path(ecu, &selection.label()),
                    None => Meaning::default(),
                })
                .collect(),
            blocks: Vec::new(),
        };
        if self.key.as_ref() != Some(&key) {
            self.clear();
            self.key = Some(key);
        }
        if let Err(problem) = self.poll(project) {
            self.problem = Some(problem);
        }
        if self.pending.is_some() {
            ui.spinner();
            ui.label("Verifying ELF and resolving selected signals…");
        } else if let Some(plan) = self.plan.as_ref().filter(|plan| plan.current()) {
            components::status(
                ui,
                StatusKind::Success,
                "ELF and read-only mapping validated. ECU checks pending.",
            );
            return Some(Arc::clone(plan));
        } else if components::button(
            ui,
            ButtonKind::Secondary,
            "Validate dynamic DAQ mapping",
            true,
        )
        .clicked()
        {
            self.problem = self
                .start(project.open_project()?.clone(), ui.ctx().clone())
                .err()
                .map(Problem::from);
            ui.ctx().request_repaint();
        }
        if let Some(problem) = &self.problem {
            ui.label(problem.to_string());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mapping_requires_explicit_extension_positive_length_and_bounded_target() {
        let mut map = Range {
            start: "1000".into(),
            address: "FFFFFFFC".into(),
            length: "4".into(),
            ..Default::default()
        };
        assert!(map.parse().is_err());
        map.extension = "00".into();
        assert!(map.parse().is_ok());
        map.length = "5".into();
        assert!(map.parse().is_err());
        map.length = "0".into();
        assert!(map.parse().is_err());
    }

    #[test]
    fn tricore_ranges_default_to_identity_and_accept_hex_lengths() {
        let dspr = Range {
            start: "0x70000000".into(),
            length: "0x1C000".into(),
            extension: "00".into(),
            address: String::new(),
        };
        let lmu = Range {
            start: "90000000".into(),
            length: "65536".into(),
            extension: "00".into(),
            address: " ".into(),
        };
        let mapping = Mapping {
            ranges: vec![dspr, lmu],
            ieee: true,
        };
        let maps = mapping.parse().unwrap();
        assert_eq!(
            maps,
            [
                ElementMap::new(
                    0x7000_0000,
                    0x1C000,
                    0,
                    0x7000_0000,
                    AddressGranularity::Byte
                )
                .unwrap(),
                ElementMap::new(
                    0x9000_0000,
                    0x10000,
                    0,
                    0x9000_0000,
                    AddressGranularity::Byte
                )
                .unwrap()
            ]
        );
        // A 64-bit ELF address has no implicit 32-bit ECU address.
        let wide = Range {
            start: "100000000".into(),
            length: "4".into(),
            extension: "00".into(),
            address: String::new(),
        };
        assert!(wide.parse().is_err());
    }
    #[test]
    fn signals_are_grouped_into_one_list_per_event() {
        let base = canexus_core::xcp::daq::ListSpec {
            list: 0,
            event: 0,
            prescaler: 2,
            timestamp: true,
        };
        let lists = group_lists(base, &[Some(5), Some(1), None, Some(5), Some(9)]);
        let summary: Vec<_> = lists
            .iter()
            .map(|list| (list.spec.list, list.spec.event, list.signals.clone()))
            .collect();
        assert_eq!(
            summary,
            [(0, 1, vec![2]), (1, 5, vec![1, 4]), (2, 9, vec![5])]
        );
        assert!(lists
            .iter()
            .all(|list| list.spec.prescaler == 2 && list.spec.timestamp));
    }

    #[test]
    fn a_constant_in_flash_does_not_stop_the_other_variables() {
        use canexus_core::{can::CanId, event::ChannelId};
        let dir = tempfile::tempdir().unwrap();
        let manifest = crate::demo_project::materialize(dir.path()).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let ecu = canexus_project::xcp_ecu::ecu_definitions(&project.objects)
            .into_iter()
            .find_map(Result::ok)
            .unwrap();
        let artifact = ecu.elf.clone().unwrap();
        let index = artifact_index(&project, &artifact).unwrap();
        let variable = |name: &str| Selection {
            root: name.into(),
            unit: Some("demo_ecu.c".into()),
            ecu: Some(ecu.id.clone()),
            ..Default::default()
        };
        let mut key = Key {
            generation: 1,
            revision: ElfArtifact::load(&project, index, MAX_ELF_BYTES)
                .unwrap()
                .revision(),
            artifact,
            selected: vec![variable("cal_fan_on_temp_c"), variable("cal_idle_rpm")],
            route: Probe {
                generation: 1,
                source: crate::capture::SOURCE,
                channel: ChannelId::new(0),
                master: CanId::standard(0x7f0).unwrap(),
                slave: CanId::standard(0x7f1).unwrap(),
                mode: Mode::Poll(0),
                identity: Some(Expected::Unverified),
                exclusive_confirmed: false,
                allocation_confirmed: false,
            },
            epk_extension: None,
            memory: ecu_memory(&ecu.daq.ranges).unwrap(),
            ieee: true,
            events: vec![None, None],
            meanings: Vec::new(),
            blocks: Vec::new(),
        };
        let problem = key.prepare(&project).unwrap_err();
        assert_eq!(
            problem,
            Problem::LeftOut(NotMeasured::OutsideRanges, vec![variable("cal_idle_rpm")]),
            "{problem}"
        );
        assert!(problem.to_string().contains("cal_idle_rpm"));
        key.selected.pop();
        key.events.pop();
        let stored = key.prepare(&project).unwrap();
        assert_eq!(stored.descriptors[0].unit, "");

        // With a conversion the project gets the value in its unit.
        let before = key.clone();
        key.meanings = vec![Meaning {
            conversion: Some(Conversion {
                factor: 0.1,
                offset: -40.0,
                unit: "°C".into(),
                ..Conversion::default()
            }),
            texts: Some([(-1, "Fault".into()), (3, "Warm".into())].into()),
        }];
        assert_ne!(key, before, "a new conversion needs a new plan");
        let plan = key.prepare(&project).unwrap();
        assert_eq!(plan.descriptors[0].unit, "°C");
        let labels = &plan.descriptors[0].labels;
        let labels: Vec<_> = labels.iter().map(|l| (l.raw, l.label.as_str())).collect();
        assert_eq!(labels, [(-1, "Fault"), (3, "Warm")]);
        let symbol = SymbolRef::Direct {
            selector: key.selected[0].key(),
        };
        let definitions = key.definitions().unwrap();
        let metadata = &definitions.metadata(&symbol).unwrap().metadata;
        assert_eq!(metadata.physical(500.0), Ok(10.0));
    }

    #[test]
    fn memory_and_epk_of_the_firmware_permit_measuring_but_not_writing() {
        use canexus_core::{can::CanId, event::ChannelId, xcp::calibration::WriteBlock};
        let dir = tempfile::tempdir().unwrap();
        let manifest = crate::demo_project::materialize(dir.path()).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let ecu = canexus_project::xcp_ecu::ecu_definitions(&project.objects)
            .into_iter()
            .find_map(Result::ok)
            .unwrap();
        let artifact = ecu.elf.clone().unwrap();
        let index = artifact_index(&project, &artifact).unwrap();
        let variable = |name: &str| Selection {
            root: name.into(),
            unit: Some("demo_ecu.c".into()),
            ecu: Some(ecu.id.clone()),
            ..Default::default()
        };
        let mut key = Key {
            generation: 1,
            revision: ElfArtifact::load(&project, index, MAX_ELF_BYTES)
                .unwrap()
                .revision(),
            artifact,
            selected: vec![variable("cal_fan_on_temp_c")],
            route: Probe {
                generation: 1,
                source: crate::capture::SOURCE,
                channel: ChannelId::new(0),
                master: CanId::standard(0x7f0).unwrap(),
                slave: CanId::standard(0x7f1).unwrap(),
                mode: Mode::Poll(0),
                identity: None,
                exclusive_confirmed: false,
                allocation_confirmed: false,
            },
            epk_extension: Some(3),
            memory: ecu_memory(&[]).unwrap(),
            ieee: true,
            events: vec![None],
            meanings: Vec::new(),
            blocks: Vec::new(),
        };
        let plan = key.prepare(&project).unwrap();
        assert_eq!(plan.route().identity, Expected::epk(0x8000_0014, 3, 32));
        assert_eq!(plan.write_type(1), Some(Err(WriteBlock::MeasureOnly)));
        // Entered numbers permit both.
        key.memory = ecu_memory(&ecu.daq.ranges).unwrap();
        let plan = key.prepare(&project).unwrap();
        assert!(matches!(plan.write_type(1), Some(Ok(_))));
        // A constant is not in the RAM of the ELF.
        key.memory = Memory::Firmware;
        key.selected = vec![variable("cal_idle_rpm")];
        assert_eq!(
            key.prepare(&project).unwrap_err(),
            Problem::LeftOut(NotMeasured::OutsideRanges, key.selected.clone())
        );
        // Without a check nothing is prepared.
        key.epk_extension = None;
        assert!(key.prepare(&project).is_err());
    }

    #[test]
    fn preparation_checks_build_and_mapping_and_revokes_on_owner_drop() {
        use canexus_core::{can::CanId, event::ChannelId, xcp::daq::ListSpec};
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(&manifest, "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n").unwrap();
        std::fs::write(
            dir.path().join("firmware.elf"),
            crate::xcp_fixture::identified_fixture(0x2000),
        )
        .unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let route = Probe {
            generation: 1,
            source: crate::capture::SOURCE,
            channel: ChannelId::new(0),
            master: CanId::standard(0x600).unwrap(),
            slave: CanId::standard(0x601).unwrap(),
            mode: Mode::Daq(ListSpec {
                list: 0,
                event: 3,
                timestamp: false,
                prescaler: 1,
            }),
            identity: Expected::new(128, &[0xab, 0xcd]),
            exclusive_confirmed: false,
            allocation_confirmed: false,
        };
        let artifact = ElfArtifact::load(&project, 0, MAX_ELF_BYTES).unwrap();
        let mut key = Key {
            generation: 1,
            revision: artifact.revision(),
            artifact: "firmware.elf".into(),
            route,
            selected: vec![Selection {
                root: "speed".into(),
                unit: Some("motor.c".into()),
                scope: Vec::new(),
                ..Default::default()
            }],
            epk_extension: None,
            memory: Memory::Entered(vec![ElementMap::new(
                0x2000,
                64,
                2,
                0x100,
                AddressGranularity::Byte,
            )
            .unwrap()]),
            ieee: false,
            events: Vec::new(),
            meanings: Vec::new(),
            blocks: Vec::new(),
        };
        let mut polling = key.clone();
        polling.events = vec![None];
        assert!(
            polling.prepare(&project).is_err(),
            "a DAQ route needs a rate"
        );
        polling.route.mode = Mode::Poll(0);
        polling.prepare(&project).unwrap();
        let plan = key.prepare(&project).unwrap();
        assert!(plan.current());
        let mut setup = Setup::default();
        let (send, receive) = mpsc::sync_channel(1);
        send.send(Ok(plan.clone())).unwrap();
        setup.pending = Some(receive);
        let ui = ProjectUi::with_store_path(None);
        setup.poll(&ui).unwrap();
        assert!(plan.current());
        drop(setup);
        assert!(!plan.current());
        key.memory = Memory::Entered(vec![ElementMap::new(
            0x3000,
            64,
            2,
            0x100,
            AddressGranularity::Byte,
        )
        .unwrap()]);
        assert_eq!(
            key.prepare(&project).unwrap_err(),
            Problem::LeftOut(NotMeasured::OutsideRanges, key.selected.clone()),
            "only the variables outside the ranges are named"
        );
        // A listed variable the firmware lacks does not stop the others.
        let known = key.selected.clone();
        let missing = Selection {
            root: "removed".into(),
            ..known[0].clone()
        };
        key.selected.push(missing.clone());
        assert_eq!(
            key.prepare(&project).unwrap_err(),
            Problem::LeftOut(NotMeasured::NotInFirmware, vec![missing])
        );
        key.selected = known;
        key.route.identity = Expected::new(128, &[0]);
        assert!(key
            .prepare(&project)
            .unwrap_err()
            .to_string()
            .contains("build changed"));
        // A new project revision must not reuse a selection key from the old build.
        let mut bytes = crate::xcp_fixture::identified_fixture(0x2000);
        bytes.push(0);
        std::fs::write(dir.path().join("firmware.elf"), bytes).unwrap();
        let reloaded = canexus_project::load(&manifest).unwrap();
        assert!(key
            .prepare(&reloaded)
            .unwrap_err()
            .to_string()
            .contains("revision changed"));
    }
}
