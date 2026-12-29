//! ECU setup in the Measurement setup dialog: firmware, route, identity and
//! DAQ defaults of the project's XCP ECUs. These are set once per project,
//! so they live here instead of on a page. Edits are staged as a project
//! draft; Save Project publishes them. No ECU communication is started.

use std::{collections::BTreeMap, path::PathBuf};

use canexus_core::symbol_search::a2l;
use canexus_project::{xcp_ecu, MAX_NAME_LEN};
use canexus_studio::design_system::components::{self, ButtonKind, StatusKind};
use eframe::egui;
use toml::{Table, Value};

use super::{
    ecu_create::{self, ResourceField},
    signal_list,
};
use crate::{
    file_picker::{FileFilter, FilePicker},
    project_ui::ProjectUi,
    toolbar_icons::ToolbarIcon,
};

/// The ECUs tab of the Measurement setup dialog.
#[derive(Default)]
pub(crate) struct EcuSetup {
    /// ECU shown in the editor.
    selected: Option<String>,
    form: Option<Form>,
    /// Whether `form` holds input that is not applied yet.
    edited: bool,
    /// Unapplied input of the ECUs not shown, by ECU ID.
    parked: BTreeMap<String, Form>,
    /// Project the forms belong to.
    project: Option<PathBuf>,
    create: Option<ecu_create::Draft>,
    message: Option<(StatusKind, String)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Identity {
    None,
    Epk,
    /// GET_ID build ID; kept as configured, not editable here.
    BuildId,
}

#[derive(Debug, Default, PartialEq)]
struct Range {
    elf_start: String,
    length: String,
    extension: String,
    ecu_start: String,
}

/// Editable copy of one ECU definition. Fields not shown here stay as they
/// are in the original table.
struct Form {
    id: String,
    original: Table,
    name: String,
    elf: ResourceField,
    a2l: ResourceField,
    can: bool,
    channel: String,
    master: String,
    slave: String,
    extended: bool,
    timeout_ms: u64,
    identity: Identity,
    /// Without an address, the check uses the EPK the ELF declares.
    epk_address: String,
    epk_length: u8,
    epk_extension: String,
    retry_initial_ms: u64,
    retry_max_ms: u64,
    event: String,
    prescaler: u8,
    with_measurement: bool,
    ieee754: bool,
    timestamp: bool,
    ranges: Vec<Range>,
    /// Named event channels offered as rates.
    events: Vec<xcp_ecu::DaqEvent>,
    /// Event channel per signal path; other signals use `event`.
    rates: std::collections::BTreeMap<String, u16>,
    /// Event channels being read from the A2L off the GUI thread.
    a2l_events: Option<A2lEvents>,
    /// Result of the last A2L import.
    a2l_note: Option<(StatusKind, String)>,
    /// Dialog for the place of the ELF on this computer.
    local_elf: FilePicker,
    /// RAM ranges being read from the ELF off the GUI thread.
    elf_ranges: Option<ElfRanges>,
    elf_note: Option<(StatusKind, String)>,
    error: Option<String>,
}

type ElfRanges = std::sync::mpsc::Receiver<Result<Vec<(u64, u64)>, String>>;

/// RAM of an ELF as entered ranges, at most as many as a definition can have.
fn ranges_from_elf(found: Vec<(u64, u64)>) -> Vec<Range> {
    super::dynamic::join_ranges(found, xcp_ecu::MAX_DAQ_RANGES)
        .into_iter()
        .map(|(start, length)| Range {
            elf_start: hex(start),
            length: length.to_string(),
            extension: "0".into(),
            ecu_start: String::new(),
        })
        .collect()
}

type A2lEvents = std::sync::mpsc::Receiver<Result<Vec<a2l::Event>, String>>;

/// Rates from A2L event channels, in file order, at most
/// [`xcp_ecu::MAX_DAQ_EVENTS`]; the second value tells whether some were left out.
fn rates_from_a2l(events: &[a2l::Event]) -> (Vec<xcp_ecu::DaqEvent>, bool) {
    let rates = events
        .iter()
        .take(xcp_ecu::MAX_DAQ_EVENTS)
        .map(|event| xcp_ecu::DaqEvent {
            id: event.number,
            name: event.name.chars().take(64).collect(),
        })
        .collect();
    (rates, events.len() > xcp_ecu::MAX_DAQ_EVENTS)
}

fn hex(value: impl Into<u64>) -> String {
    format!("{:X}", value.into())
}

fn parse_hex(field: &str, value: &str) -> Result<i64, String> {
    let value = value.trim();
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    i64::from_str_radix(digits, 16).map_err(|_| format!("{field}: enter a hexadecimal number"))
}

impl Form {
    fn new(id: &str, original: Table, ecu: &xcp_ecu::EcuDefinition) -> Self {
        let transport = ecu.transport.as_ref();
        let (identity, epk_address, epk_length, epk_extension) = match ecu.identity {
            xcp_ecu::IdentityContract::None => (Identity::None, String::new(), 32, "0".into()),
            xcp_ecu::IdentityContract::Epk {
                address,
                extension,
                length,
            } => (Identity::Epk, hex(address), length, hex(extension)),
            xcp_ecu::IdentityContract::EpkFromElf { extension } => {
                (Identity::Epk, String::new(), 32, hex(extension))
            }
            xcp_ecu::IdentityContract::VendorGetIdBuildId { .. } => {
                (Identity::BuildId, String::new(), 32, "0".into())
            }
        };
        Self {
            id: id.to_owned(),
            original,
            name: ecu.name.clone().unwrap_or_default(),
            elf: ResourceField {
                value: ecu.elf.clone().unwrap_or_default(),
                ..Default::default()
            },
            a2l: ResourceField {
                value: ecu.a2l.clone().unwrap_or_default(),
                ..Default::default()
            },
            can: transport.is_some(),
            channel: transport.map(|t| t.channel.clone()).unwrap_or_default(),
            master: transport.map(|t| hex(t.master_id)).unwrap_or_default(),
            slave: transport.map(|t| hex(t.slave_id)).unwrap_or_default(),
            extended: transport.is_some_and(|t| t.extended),
            timeout_ms: transport.map_or(1_000, |t| t.timeout_ms),
            identity,
            epk_address,
            epk_length,
            epk_extension,
            retry_initial_ms: ecu.connection.retry_initial_ms,
            retry_max_ms: ecu.connection.retry_max_ms,
            event: ecu.daq.event.map(|e| e.to_string()).unwrap_or_default(),
            prescaler: ecu.daq.prescaler,
            with_measurement: ecu.daq.start == xcp_ecu::DaqStart::WithMeasurement,
            ieee754: ecu.daq.ieee754,
            timestamp: ecu.daq.timestamp,
            ranges: ecu
                .daq
                .ranges
                .iter()
                .map(|range| Range {
                    elf_start: hex(range.elf_start),
                    length: range.length.to_string(),
                    extension: hex(range.extension),
                    ecu_start: range.ecu_start.map(hex).unwrap_or_default(),
                })
                .collect(),
            events: ecu.daq.events.clone(),
            rates: ecu.daq.rates.clone(),
            a2l_events: None,
            a2l_note: None,
            local_elf: FilePicker::default(),
            elf_ranges: None,
            elf_note: None,
            error: None,
        }
    }

    /// Follows a definition changed outside this form, for example a rate
    /// chosen in the Symbol Explorer. Without edits here the whole definition
    /// is taken; otherwise the rates are, and the other edits stay.
    fn adopt(&mut self, table: &Table) {
        if self.original == *table {
            return;
        }
        let parse = |table: &Table| {
            let text = toml::to_string(table).ok()?;
            xcp_ecu::parse_ecu(&self.id, &text).ok()
        };
        let Some(current) = parse(table) else {
            return;
        };
        let untouched = self
            .table()
            .is_ok_and(|edited| parse(&edited) == parse(&self.original));
        if untouched {
            *self = Self::new(&self.id.clone(), table.clone(), &current);
        } else {
            self.rates = current.daq.rates;
            self.original = table.clone();
        }
    }

    /// The original table with the edited fields replaced, validated.
    fn table(&self) -> Result<Table, String> {
        let mut table = self.original.clone();
        for (key, value) in [
            ("name", self.name.trim()),
            ("elf", self.elf.value.trim()),
            ("a2l", self.a2l.value.trim()),
        ] {
            if value.is_empty() {
                table.remove(key);
            } else {
                table.insert(key.into(), Value::String(value.into()));
            }
        }
        if self.can {
            let mut route = match table.remove("transport") {
                Some(Value::Table(route)) => route,
                _ => Table::new(),
            };
            route.insert("kind".into(), Value::String("xcp_can".into()));
            route.insert("channel".into(), Value::String(self.channel.clone()));
            route.insert(
                "master_id".into(),
                Value::Integer(parse_hex("Master CAN ID", &self.master)?),
            );
            route.insert(
                "slave_id".into(),
                Value::Integer(parse_hex("Slave CAN ID", &self.slave)?),
            );
            route.insert("extended".into(), Value::Boolean(self.extended));
            route.insert("timeout_ms".into(), Value::Integer(self.timeout_ms as i64));
            table.insert("transport".into(), Value::Table(route));
        } else {
            table.remove("transport");
        }
        match self.identity {
            Identity::None => {
                table.remove("identity");
            }
            Identity::Epk => {
                let mut identity = Table::new();
                identity.insert("kind".into(), Value::String("epk".into()));
                if !self.epk_address.trim().is_empty() {
                    identity.insert(
                        "address".into(),
                        Value::Integer(parse_hex("EPK address", &self.epk_address)?),
                    );
                    identity.insert("length".into(), Value::Integer(self.epk_length.into()));
                }
                let extension = parse_hex("EPK extension", &self.epk_extension)?;
                if extension != 0 {
                    identity.insert("extension".into(), Value::Integer(extension));
                }
                table.insert("identity".into(), Value::Table(identity));
            }
            Identity::BuildId => {}
        }
        let mut connection = match table.remove("connection") {
            Some(Value::Table(connection)) => connection,
            _ => Table::new(),
        };
        // Defaults stay implicit so an untouched definition is unchanged.
        let defaults = xcp_ecu::ConnectionSettings::default();
        for (key, value, default) in [
            (
                "retry_initial_ms",
                self.retry_initial_ms,
                defaults.retry_initial_ms,
            ),
            ("retry_max_ms", self.retry_max_ms, defaults.retry_max_ms),
        ] {
            if value != default || connection.contains_key(key) {
                connection.insert(key.into(), Value::Integer(value as i64));
            }
        }
        if !connection.is_empty() {
            table.insert("connection".into(), Value::Table(connection));
        }
        let mut daq = Table::new();
        if !self.event.trim().is_empty() {
            let event = self
                .event
                .trim()
                .parse::<u16>()
                .map_err(|_| "DAQ event: enter a channel number (0–65535)")?;
            daq.insert("event".into(), Value::Integer(event.into()));
        }
        daq.insert("prescaler".into(), Value::Integer(self.prescaler.into()));
        daq.insert(
            "start".into(),
            Value::String(
                if self.with_measurement {
                    "with_measurement"
                } else {
                    "manual"
                }
                .into(),
            ),
        );
        daq.insert("ieee754".into(), Value::Boolean(self.ieee754));
        daq.insert("timestamp".into(), Value::Boolean(self.timestamp));
        let ranges = self
            .ranges
            .iter()
            .map(|range| {
                let mut entry = Table::new();
                entry.insert(
                    "elf_start".into(),
                    Value::Integer(parse_hex("ELF start", &range.elf_start)?),
                );
                let length = range
                    .length
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| "Range length: enter a byte count".to_owned())?;
                entry.insert("length".into(), Value::Integer(length));
                if !range.extension.trim().is_empty() {
                    let extension = parse_hex("Extension", &range.extension)?;
                    if extension != 0 {
                        entry.insert("extension".into(), Value::Integer(extension));
                    }
                }
                if !range.ecu_start.trim().is_empty() {
                    entry.insert(
                        "ecu_start".into(),
                        Value::Integer(parse_hex("ECU start", &range.ecu_start)?),
                    );
                }
                Ok(Value::Table(entry))
            })
            .collect::<Result<Vec<_>, String>>()?;
        if !ranges.is_empty() {
            daq.insert("ranges".into(), Value::Array(ranges));
        }
        if !self.events.is_empty() {
            let events = self
                .events
                .iter()
                .map(|event| {
                    let mut entry = Table::new();
                    entry.insert("id".into(), Value::Integer(event.id.into()));
                    entry.insert("name".into(), Value::String(event.name.trim().into()));
                    Value::Table(entry)
                })
                .collect();
            daq.insert("events".into(), Value::Array(events));
        }
        if !self.rates.is_empty() {
            let rates = self
                .rates
                .iter()
                .map(|(path, event)| (path.clone(), Value::Integer((*event).into())))
                .collect();
            daq.insert("rates".into(), Value::Table(rates));
        }
        table.insert("daq".into(), Value::Table(daq));
        let text = toml::to_string(&table).map_err(|error| error.to_string())?;
        xcp_ecu::parse_ecu(&self.id, &text).map_err(|error| {
            format!(
                "{} is {}",
                error.field,
                match error.reason {
                    xcp_ecu::EcuErrorReason::Missing => "missing".to_owned(),
                    xcp_ecu::EcuErrorReason::OutOfRange => "out of range".to_owned(),
                    other => format!("invalid ({other:?})"),
                }
            )
        })?;
        Ok(table)
    }
}

/// Display name of an ECU, or its ID.
fn display_name<'a>(id: &'a str, table: &'a Result<Table, String>) -> &'a str {
    table
        .as_ref()
        .ok()
        .and_then(|table| table.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(id)
}

impl EcuSetup {
    /// Shows `ecu` the next time the tab is drawn. Unapplied input of the
    /// previous ECU is kept and returns with its ECU.
    pub(crate) fn select(&mut self, ecu: String) {
        if self.selected.as_ref() == Some(&ecu) {
            return;
        }
        if let Some(form) = self.form.take().filter(|_| self.edited) {
            self.parked.insert(form.id.clone(), form);
        }
        self.form = self.parked.remove(&ecu);
        self.edited = self.form.is_some();
        self.selected = Some(ecu);
        self.message = None;
    }

    /// Opens the Add ECU dialog the next time the tab is drawn.
    pub(crate) fn begin_create(&mut self, project: &ProjectUi) {
        self.create = project.open_project().map(ecu_create::Draft::new);
    }

    /// Drops forms of another project or of ECUs that no longer exist, and
    /// selects the first ECU if none is.
    fn sync(&mut self, project: &ProjectUi, tables: &[(String, Result<Table, String>)]) {
        let file = project
            .open_project()
            .map(|opened| opened.instance.project_file().to_owned());
        if self.project != file {
            // A selection requested for the new project survives.
            *self = Self {
                project: file,
                selected: self.selected.take(),
                ..Self::default()
            };
        }
        let exists = |id: &String| tables.iter().any(|(other, _)| other == id);
        self.parked.retain(|id, _| exists(id));
        if !self.selected.as_ref().is_some_and(exists) {
            self.selected = tables.first().map(|(id, _)| id.clone());
            self.form = None;
            self.edited = false;
        }
    }

    /// The project's ECUs as tree rows; `active` marks the shown ECU. Returns
    /// true when an ECU was chosen.
    pub(crate) fn tree(&mut self, ui: &mut egui::Ui, project: &ProjectUi, active: bool) -> bool {
        let tables = project.xcp_ecu_tables();
        self.sync(project, &tables);
        let mut chosen = None;
        for (index, (id, table)) in tables.iter().enumerate() {
            let selected = self.selected.as_ref() == Some(id);
            let mut label = display_name(id, table).to_owned();
            if self.parked.contains_key(id) || selected && self.edited {
                label.push_str(" *");
            }
            let response = ui
                .push_id(id, |ui| {
                    let last = index + 1 == tables.len();
                    components::nav_child(ui, active && selected, &label, last)
                })
                .inner;
            if response
                .on_hover_text(match table {
                    Ok(_) => format!("{label}\nID: {id}"),
                    Err(error) => format!("{id}: unreadable definition: {error}"),
                })
                .clicked()
            {
                chosen = Some(id.clone());
            }
        }
        chosen.is_some_and(|id| {
            self.select(id);
            true
        })
    }

    /// Shows the editor of the ECU selected in the tree.
    pub(crate) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        project: &mut ProjectUi,
        measuring: bool,
        measurements: &super::measure::EcuMeasurements,
    ) {
        let Some(opened) = project.open_project() else {
            ui.label("Open a project to configure its ECUs.");
            return;
        };
        let channels: Vec<String> = opened.definition.channels.keys().cloned().collect();
        let directory = opened.instance.context().project_dir().to_owned();
        let tables = project.xcp_ecu_tables();
        self.sync(project, &tables);
        if !tables.is_empty() {
            let mut auto_reload = project.auto_reload_elf();
            if ui
                .checkbox(&mut auto_reload, "Auto-reload firmware")
                .on_hover_text(
                    "Reload the ELF files of all ECUs automatically when they change on disk",
                )
                .changed()
            {
                project.set_auto_reload_elf(auto_reload);
            }
        }
        if let Some(draft) = &mut self.create {
            if draft.show(ui, project) {
                self.create = None;
                // Continue with the ECU that was just added, if any.
                let added = project
                    .xcp_ecu_tables()
                    .into_iter()
                    .map(|(id, _)| id)
                    .find(|id| !tables.iter().any(|(other, _)| other == id));
                if let Some(id) = added {
                    self.select(id);
                    ui.ctx().request_repaint();
                    return;
                }
            }
        }
        if tables.is_empty() {
            components::empty_state_with_icon(
                ui,
                ToolbarIcon::Network,
                "No ECU yet",
                "Add one with + next to ECUs: firmware ELF and XCP route. Pages then only need plots and value displays.",
            );
            return;
        }
        let Some(id) = self.selected.clone() else {
            return;
        };
        let table = match tables
            .iter()
            .find(|(other, _)| *other == id)
            .map(|(_, t)| t)
        {
            Some(Ok(table)) => table.clone(),
            Some(Err(error)) => {
                components::status(
                    ui,
                    StatusKind::Error,
                    &format!("Unreadable definition: {error}"),
                );
                return;
            }
            None => return,
        };
        if self.form.as_ref().is_none_or(|form| form.id != id) {
            let text = toml::to_string(&table).unwrap_or_default();
            match xcp_ecu::parse_ecu(&id, &text) {
                Ok(ecu) => self.form = Some(Form::new(&id, table.clone(), &ecu)),
                Err(error) => {
                    components::status(
                        ui,
                        StatusKind::Error,
                        &format!("Invalid definition: {} {:?}", error.field, error.reason),
                    );
                    return;
                }
            }
        }
        let form = self.form.as_mut().expect("set above");
        form.adopt(&table);
        if measuring {
            components::note(
                ui,
                "Applied signal rates restart a running DAQ; other changes apply to the next measurement after Save Project.",
            );
        }
        let shown = measurements.measured_paths(&id);
        let saved = signal_list::saved(project, &id);
        let staged = signal_list::staged(project, &id);
        // The test sends to the saved route, never to an unconfirmed edit.
        let hint = if self.edited || saved.is_none() || saved != staged {
            Some("Apply and Save Project first: the test uses the saved route.")
        } else if !measuring {
            Some("Start the measurement first.")
        } else {
            None
        };
        let saved_elf = table.get("elf").and_then(Value::as_str);
        let mut local = LocalElf {
            // A path that was only typed has no place to change yet.
            known: saved_elf == Some(form.elf.value.trim())
                && opened_elf(project, form.elf.value.trim()),
            path: project
                .local_elf(form.elf.value.trim())
                .map(std::path::Path::to_owned),
            busy: project.workspace_busy(),
            change: None,
        };
        form_ui(ui, form, &mut local, &channels, &directory, &shown, |ui| {
            signal_list::connection_test(ui, &id, hint);
        });
        if let Some(path) = local.change {
            let expression = form.elf.value.trim().to_owned();
            if let Err(error) = project.set_local_elf(expression, path) {
                form.error = Some(error);
            }
        }
        if local.busy {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        // Compare meaning, not formatting: key order and implicit defaults
        // are no change.
        let parsed = |table: &Table| {
            toml::to_string(table)
                .ok()
                .and_then(|text| xcp_ecu::parse_ecu(&id, &text).ok())
        };
        let current = form.table();
        let changed = current
            .as_ref()
            .is_ok_and(|edited| parsed(edited) != parsed(&table));
        // Invalid input cannot be applied, but it is input worth keeping.
        self.edited = changed || current.is_err();
        ui.add_space(4.0);
        let busy = project.workspace_busy();
        let (apply, revert) = ui
            .horizontal(|ui| {
                (
                    components::button(ui, ButtonKind::Primary, "Apply", changed && !busy)
                        .on_hover_text("Stage the change; Save Project writes the ECU file")
                        .clicked(),
                    components::button(ui, ButtonKind::Secondary, "Revert", self.edited).clicked(),
                )
            })
            .inner;
        if apply {
            match form.table().and_then(|edited| {
                project
                    .stage_xcp_ecu_edit(id.clone(), edited.clone())
                    .map(|()| edited)
            }) {
                Ok(edited) => {
                    form.original = edited;
                    form.error = None;
                    self.message = Some((
                        StatusKind::Success,
                        "Staged. Stop the measurement and use Save Project; the next measurement uses it.".into(),
                    ));
                }
                Err(error) => form.error = Some(error),
            }
        }
        if revert {
            self.form = None;
            self.message = None;
        }
        if let Some(form) = &self.form {
            if let Some(error) = &form.error {
                components::status(ui, StatusKind::Error, error);
            } else if let Err(error) = form.table() {
                components::status(ui, StatusKind::Warning, &error);
            }
        }
        if let Some((kind, message)) = &self.message {
            components::status(ui, *kind, message);
        }
    }
}

/// Label of an event channel: its name and number.
fn event_label(events: &[xcp_ecu::DaqEvent], id: u16) -> String {
    events.iter().find(|event| event.id == id).map_or_else(
        || format!("Event {id}"),
        |event| format!("{} (event {id})", event.name),
    )
}

/// Rates: named event channels, the default rate and the rate per signal.
/// Each rate in use becomes one DAQ list on the ECU.
fn rates_ui(ui: &mut egui::Ui, form: &mut Form, shown: &[String], directory: &std::path::Path) {
    if let Some(receiver) = &form.a2l_events {
        match receiver.try_recv() {
            Ok(Ok(events)) => {
                form.a2l_events = None;
                let (rates, truncated) = rates_from_a2l(&events);
                form.a2l_note = Some(if rates.is_empty() {
                    (
                        StatusKind::Warning,
                        "The A2L declares no XCP event channels.".into(),
                    )
                } else {
                    let count = rates.len();
                    form.events = rates;
                    (
                        StatusKind::Success,
                        if truncated {
                            format!(
                                "{count} event channels taken from the A2L (the first {count})."
                            )
                        } else {
                            format!("{count} event channels taken from the A2L.")
                        },
                    )
                });
            }
            Ok(Err(error)) => {
                form.a2l_events = None;
                form.a2l_note = Some((StatusKind::Error, format!("A2L: {error}")));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => form.a2l_events = None,
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("Rates").on_hover_text(
            "Event channels of the ECU (A2L EVENT), e.g. its 1 ms, 10 ms and 100 ms tasks. Each rate in use is measured as its own DAQ list (at most 8 at once).",
        );
        let a2l = form.a2l.value.trim().to_owned();
        if form.a2l_events.is_some() {
            ui.spinner();
            ui.small("Reading A2L…");
        } else if ui
            .add_enabled(
                !a2l.is_empty(),
                crate::toolbar_icons::icon_button(ToolbarIcon::Refresh, "Rates from A2L"),
            )
            .on_hover_text("Replace the rates with the XCP event channels declared in the A2L")
            .on_disabled_hover_text("Choose the A2L of this ECU first")
            .clicked()
        {
            let (sender, receiver) = std::sync::mpsc::channel();
            let path = directory.join(&a2l);
            std::thread::spawn(move || {
                let _ = sender.send(a2l::load(&path).map(|a2l| a2l.events));
            });
            form.a2l_events = Some(receiver);
            form.a2l_note = None;
        }
    });
    if let Some((kind, note)) = &form.a2l_note {
        components::status(ui, *kind, note);
    }
    let mut remove = None;
    for (index, event) in form.events.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            ui.small("Event");
            ui.add(egui::DragValue::new(&mut event.id).range(0..=u16::MAX));
            ui.small("Name");
            ui.add_sized(
                [240.0, ui.spacing().interact_size.y],
                egui::TextEdit::singleline(&mut event.name)
                    .char_limit(64)
                    .hint_text("10 ms"),
            );
            if ui
                .add(crate::toolbar_icons::icon_button(
                    ToolbarIcon::Close,
                    "Remove rate",
                ))
                .clicked()
            {
                remove = Some(index);
            }
        });
    }
    if let Some(index) = remove {
        let id = form.events.remove(index).id;
        form.rates.retain(|_, event| *event != id);
    }
    if form.events.len() < xcp_ecu::MAX_DAQ_EVENTS
        && ui
            .add(crate::toolbar_icons::icon_button(
                ToolbarIcon::Add,
                "Add rate",
            ))
            .clicked()
    {
        let id = (0..=u16::MAX)
            .find(|id| form.events.iter().all(|event| event.id != *id))
            .unwrap_or_default();
        form.events.push(xcp_ecu::DaqEvent {
            id,
            name: format!("Event {id}"),
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("Default rate")
            .on_hover_text("Used by every signal without its own rate. Without a default rate those signals are polled: read one after the other, at most ten times per second.");
        if form.events.is_empty() {
            ui.add(
                egui::TextEdit::singleline(&mut form.event)
                    .char_limit(5)
                    .desired_width(60.0)
                    .hint_text("event, e.g. 0"),
            );
        } else {
            let current = form.event.trim().parse::<u16>().ok();
            egui::ComboBox::from_id_salt("ecu-setup-default-rate")
                .selected_text(
                    current.map_or_else(|| "None · polling".to_owned(), |id| event_label(&form.events, id)),
                )
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(current.is_none(), "None · polling")
                        .clicked()
                    {
                        form.event.clear();
                    }
                    for event in &form.events {
                        if ui
                            .selectable_label(
                                current == Some(event.id),
                                event_label(&form.events, event.id),
                            )
                            .clicked()
                        {
                            form.event = event.id.to_string();
                        }
                    }
                });
        }
    });
    // Shown signals first, then configured rates of signals not shown now.
    let mut paths: Vec<&str> = shown.iter().map(String::as_str).collect();
    let hidden: Vec<String> = form
        .rates
        .keys()
        .filter(|path| !shown.contains(path))
        .cloned()
        .collect();
    if paths.is_empty() && hidden.is_empty() {
        ui.label(
            egui::RichText::new(
                "Signal rates appear here once signals of this ECU are in a plot or value display.",
            )
            .small()
            .color(ui.visuals().weak_text_color()),
        );
        return;
    }
    paths.extend(hidden.iter().map(String::as_str));
    let default = form.event.trim().parse::<u16>().ok();
    let default_text = default.map_or_else(
        || "No rate · polling".to_owned(),
        |id| format!("Default · {}", event_label(&form.events, id)),
    );
    let mut forget = None;
    egui::Grid::new("ecu-setup-signal-rates")
        .num_columns(3)
        .striped(true)
        .show(ui, |ui| {
            for path in paths {
                let visible = shown.iter().any(|other| other == path);
                let text = egui::RichText::new(path).monospace();
                ui.label(if visible { text } else { text.weak() })
                    .on_hover_text(if visible {
                        "Shown in a plot or value display"
                    } else {
                        "Not shown at the moment; its rate is kept"
                    });
                let current = form.rates.get(path).copied();
                let mut choice = current;
                egui::ComboBox::from_id_salt(("ecu-setup-rate", path))
                    .selected_text(
                        current.map_or_else(
                            || default_text.clone(),
                            |id| event_label(&form.events, id),
                        ),
                    )
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut choice, None, default_text.clone());
                        for event in &form.events {
                            ui.selectable_value(
                                &mut choice,
                                Some(event.id),
                                event_label(&form.events, event.id),
                            );
                        }
                    });
                if choice != current {
                    match choice {
                        Some(id) => {
                            form.rates.insert(path.to_owned(), id);
                        }
                        None => {
                            form.rates.remove(path);
                        }
                    }
                }
                if !visible
                    && ui
                        .add(crate::toolbar_icons::icon_button(
                            ToolbarIcon::Close,
                            "Forget this rate",
                        ))
                        .clicked()
                {
                    forget = Some(path.to_owned());
                }
                ui.end_row();
            }
        });
    if let Some(path) = forget {
        form.rates.remove(&path);
    }
}

/// Says where the memory comes from, and enters the RAM of the chosen ELF on
/// request.
fn elf_ranges_ui(
    ui: &mut egui::Ui,
    form: &mut Form,
    local: Option<&std::path::Path>,
    directory: &std::path::Path,
) {
    if let Some(receiver) = &form.elf_ranges {
        match receiver.try_recv() {
            Ok(result) => {
                form.elf_ranges = None;
                form.elf_note = Some(match result {
                    Ok(found) if found.is_empty() => (
                        StatusKind::Warning,
                        "The ELF allocates no writable memory.".into(),
                    ),
                    Ok(found) => {
                        form.ranges = ranges_from_elf(found);
                        (
                            StatusKind::Success,
                            format!(
                                "RAM ranges entered from the ELF: {}. They do not follow a new build.",
                                form.ranges.len()
                            ),
                        )
                    }
                    Err(error) => (StatusKind::Error, format!("ELF: {error}")),
                });
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => ui
                .ctx()
                .request_repaint_after(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => form.elf_ranges = None,
        }
    }
    let elf = form.elf.value.trim().to_owned();
    if form.elf_ranges.is_some() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.small("Reading ELF…");
        });
    } else if ui
        .add_enabled(
            !elf.is_empty(),
            crate::toolbar_icons::icon_button(ToolbarIcon::Refresh, "Enter RAM of the ELF"),
        )
        .on_hover_text("Enter the writable memory of the firmware ELF as ranges, so that Calibration Tables can write there")
        .on_disabled_hover_text("Choose the ELF of this ECU first")
        .clicked()
    {
        let (sender, receiver) = std::sync::mpsc::channel();
        let path = local.map_or_else(|| directory.join(&elf), std::path::Path::to_owned);
        std::thread::spawn(move || {
            let _ = sender.send(
                std::fs::read(&path)
                    .map_err(|error| error.to_string())
                    .and_then(|bytes| {
                        canexus_core::xcp::identity::elf_writable_ranges(&bytes)
                            .map_err(|error| format!("{error:?}"))
                    }),
            );
        });
        form.elf_ranges = Some(receiver);
        form.elf_note = None;
    }
    if let Some((kind, note)) = &form.elf_note {
        components::status(ui, *kind, note);
    } else if form.ranges.is_empty() && form.elf_ranges.is_none() {
        components::status(
            ui,
            StatusKind::Neutral,
            "Measures the whole RAM of the firmware, also after a new build. Writing needs an entered range.",
        );
    }
}

/// Where this computer has the ELF of the shown ECU.
struct LocalElf {
    /// Whether the project knows the ELF, so that it can have a place here.
    known: bool,
    path: Option<std::path::PathBuf>,
    busy: bool,
    /// The choice of the user; `Some(None)` returns to the project's path.
    change: Option<Option<std::path::PathBuf>>,
}

fn opened_elf(project: &ProjectUi, expression: &str) -> bool {
    project.open_project().is_some_and(|opened| {
        opened.resources.iter().any(|resource| {
            resource.kind == canexus_project::ResourceKind::Elf && resource.expression == expression
        })
    })
}

/// The place of the ELF on this computer. A choice applies at once, because
/// it changes no project file.
fn local_elf_ui(
    ui: &mut egui::Ui,
    picker: &mut FilePicker,
    local: &mut LocalElf,
    directory: &std::path::Path,
) {
    if !local.known {
        return;
    }
    const TITLE: &str = "Choose the ELF on this computer";
    ui.horizontal_wrapped(|ui| {
        ui.small("This computer").on_hover_text(
            "Where you have this firmware, if your build folder is another one. It applies at once, only to you, and is not part of the project. Signals and settings keep the path of the project.",
        );
        match &local.path {
            Some(path) => ui.small(path.display().to_string()),
            None => ui.weak("uses the path of the project"),
        };
        if components::button(ui, ButtonKind::Quiet, "Choose…", !local.busy)
            .on_hover_text(TITLE)
            .clicked()
        {
            picker.open(
                ui,
                TITLE,
                FileFilter {
                    extensions: ELF_EXTENSIONS,
                },
                "",
                local
                    .path
                    .as_deref()
                    .and_then(std::path::Path::parent)
                    .or(Some(directory)),
            );
        }
        if local.path.is_some()
            && components::button(ui, ButtonKind::Quiet, "Use the project's path", !local.busy)
                .clicked()
        {
            local.change = Some(None);
        }
    });
    if let Some(path) = picker.ui(ui) {
        local.change = Some(Some(path));
    }
}

const ELF_EXTENSIONS: &[&str] = &["elf", "axf", "out"];

fn form_ui(
    ui: &mut egui::Ui,
    form: &mut Form,
    local: &mut LocalElf,
    channels: &[String],
    directory: &std::path::Path,
    shown: &[String],
    connection_test: impl FnOnce(&mut egui::Ui),
) {
    components::section(ui, None, ToolbarIcon::Plugin, "Firmware", None, |ui| {
        components::text_field(
            ui,
            "Display name",
            egui::TextEdit::singleline(&mut form.name).char_limit(MAX_NAME_LEN),
            false,
        );
        if let Err(error) = form.elf.show(
            ui,
            directory,
            "ELF / DWARF",
            "Choose firmware ELF",
            ELF_EXTENSIONS,
        ) {
            form.error = Some(error);
        }
        local_elf_ui(ui, &mut form.local_elf, local, directory);
        if let Err(error) = form.a2l.show(ui, directory, "A2L", "Choose A2L", &["a2l"]) {
            form.error = Some(error);
        }
    });
    ui.add_space(4.0);
    components::section(
        ui,
        None,
        ToolbarIcon::Connect,
        "XCP route and identity",
        None,
        |ui| {
            components::checkbox(ui, &mut form.can, "XCP on Classic CAN");
            if form.can {
                egui::Grid::new("ecu-setup-route")
                    .num_columns(4)
                    .show(ui, |ui| {
                        ui.label("Logical channel");
                        egui::ComboBox::from_id_salt("ecu-setup-channel")
                            .selected_text(if form.channel.is_empty() {
                                "Select"
                            } else {
                                form.channel.as_str()
                            })
                            .show_ui(ui, |ui| {
                                for channel in channels {
                                    ui.selectable_value(
                                        &mut form.channel,
                                        channel.clone(),
                                        channel,
                                    );
                                }
                            });
                        ui.label("Timeout (ms)");
                        ui.add(
                            egui::DragValue::new(&mut form.timeout_ms)
                                .range(1..=xcp_ecu::MAX_TIMEOUT_MS),
                        );
                        ui.end_row();
                        ui.label("Master ID (hex)");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.master)
                                .char_limit(10)
                                .desired_width(80.0),
                        );
                        ui.label("Slave ID (hex)");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.slave)
                                .char_limit(10)
                                .desired_width(80.0),
                        );
                        ui.end_row();
                    });
                components::checkbox(ui, &mut form.extended, "Extended CAN IDs (29-bit)");
            }
            ui.horizontal_wrapped(|ui| {
            ui.label("Identity check").on_hover_text(
                "Proves before DAQ that the ECU runs the loaded firmware. Without it, values are measured but marked 'identity unchecked'.",
            );
            egui::ComboBox::from_id_salt("ecu-setup-identity")
                .selected_text(match form.identity {
                    Identity::None => "None",
                    Identity::Epk => "EPK (A2L ADDR_EPK)",
                    Identity::BuildId => "GET_ID build ID",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut form.identity, Identity::None, "None");
                    ui.selectable_value(&mut form.identity, Identity::Epk, "EPK (A2L ADDR_EPK)");
                });
        });
            match form.identity {
                Identity::Epk => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Address (hex)");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.epk_address)
                                .char_limit(10)
                                .hint_text("from the ELF")
                                .desired_width(110.0),
                        )
                        .on_hover_text(
                            "Leave it empty to use the EPK text of the firmware ELF, also after a new build. Enter address and length if the ELF does not name it.",
                        );
                        if !form.epk_address.trim().is_empty() {
                            ui.label("Length");
                            ui.add(egui::DragValue::new(&mut form.epk_length).range(1..=128));
                        }
                        ui.label("Extension (hex)");
                        ui.add(
                            egui::TextEdit::singleline(&mut form.epk_extension)
                                .char_limit(2)
                                .desired_width(28.0),
                        );
                    });
                }
                Identity::BuildId => {
                    components::note(
                        ui,
                        "Build-ID ECUs measure from the XCP Session Manager expert widget.",
                    );
                }
                Identity::None => {}
            }
            if form.can {
                connection_test(ui);
            }
        },
    );
    ui.add_space(4.0);
    components::section(
        ui,
        None,
        ToolbarIcon::Gauge,
        "Measurement (dynamic DAQ)",
        None,
        |ui| {
            ui.label(
                egui::RichText::new(
                    "Measures the XCP signals shown in plots and value displays: with a rate by DAQ, without one by polling.",
                )
                .small()
                .color(ui.visuals().weak_text_color()),
            );
            ui.horizontal_wrapped(|ui| {
            ui.label("Start");
            egui::ComboBox::from_id_salt("ecu-setup-start")
                .selected_text(if form.with_measurement { "With the measurement" } else { "Manually" })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut form.with_measurement, true, "With the measurement");
                    ui.selectable_value(&mut form.with_measurement, false, "Manually");
                });
        })
        .response
        .on_hover_text(
            "With the measurement: DAQ starts when the measurement starts and retries while the ECU does not answer. Manually: start it from the ECU chip in the status bar.",
        );
            rates_ui(ui, form, shown, directory);
            egui::Grid::new("ecu-setup-daq")
                .num_columns(4)
                .show(ui, |ui| {
                    ui.label("Prescaler");
                    ui.add(egui::DragValue::new(&mut form.prescaler).range(1..=255));
                    ui.end_row();
                    ui.label("Retry from (ms)");
                    ui.add(
                        egui::DragValue::new(&mut form.retry_initial_ms)
                            .range(1..=xcp_ecu::MAX_RETRY_MS),
                    );
                    ui.label("up to (ms)");
                    ui.add(
                        egui::DragValue::new(&mut form.retry_max_ms)
                            .range(1..=xcp_ecu::MAX_RETRY_MS),
                    );
                    ui.end_row();
                });
            ui.horizontal_wrapped(|ui| {
                components::checkbox(ui, &mut form.timestamp, "ECU timestamps");
                components::checkbox(ui, &mut form.ieee754, "IEEE-754 floats and 0/1 booleans");
            });
            ui.label("Address ranges").on_hover_text(
            "Without a range, the RAM of the firmware ELF is measured and nothing is written. With ranges, only variables inside them are measured, or written from a Calibration Table. Constants and read-only memory of the ELF are never written. Leave ECU start empty when the ECU uses the ELF addresses (TriCore and most 32-bit MCUs).",
        );
            elf_ranges_ui(ui, form, local.path.as_deref(), directory);
            let mut remove = None;
            let field =
                |ui: &mut egui::Ui, value: &mut String, width: f32, limit: usize, hint: &str| {
                    ui.add_sized(
                        [width, ui.spacing().interact_size.y],
                        egui::TextEdit::singleline(value)
                            .char_limit(limit)
                            .hint_text(hint),
                    );
                };
            for (index, range) in form.ranges.iter_mut().enumerate() {
                ui.horizontal_wrapped(|ui| {
                    ui.small("ELF start");
                    field(ui, &mut range.elf_start, 96.0, 16, "70000000");
                    ui.small("bytes");
                    field(ui, &mut range.length, 72.0, 10, "4096");
                    ui.small("ext");
                    field(ui, &mut range.extension, 28.0, 2, "0");
                    ui.small("ECU start");
                    field(ui, &mut range.ecu_start, 96.0, 8, "same");
                    if ui
                        .add(crate::toolbar_icons::icon_button(
                            ToolbarIcon::Close,
                            "Remove",
                        ))
                        .clicked()
                    {
                        remove = Some(index);
                    }
                });
            }
            if let Some(index) = remove {
                form.ranges.remove(index);
            }
            if form.ranges.len() < xcp_ecu::MAX_DAQ_RANGES
                && ui
                    .add(crate::toolbar_icons::icon_button(
                        ToolbarIcon::Add,
                        "Add range",
                    ))
                    .clicked()
            {
                form.ranges.push(Range::default());
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEMO: &str = include_str!("../../../assets/demo-project/canexus/ecus/demo_ecu.toml");

    fn form() -> Form {
        let table: Table = DEMO.parse().unwrap();
        let ecu = xcp_ecu::parse_ecu("demo_ecu", DEMO).unwrap();
        Form::new("demo_ecu", table, &ecu)
    }

    #[test]
    fn elf_ram_ranges_join_over_the_smallest_gaps() {
        let mut found: Vec<(u64, u64)> = (0..=xcp_ecu::MAX_DAQ_RANGES as u64)
            .map(|i| (0x7000_0000 + i * 0x1000, 0x100))
            .collect();
        found[4].0 += 0x800; // now 0x700 before range 5
        let ranges = ranges_from_elf(found);
        assert_eq!(ranges.len(), xcp_ecu::MAX_DAQ_RANGES);
        assert_eq!(ranges[0].elf_start, "70000000");
        assert_eq!(ranges[4].elf_start, "70004800");
        assert_eq!(ranges[4].length, 0x900.to_string());
        let mut form = form();
        form.ranges = ranges;
        form.table().unwrap();
    }

    #[test]
    fn unapplied_input_returns_with_its_ecu() {
        let mut setup = EcuSetup::default();
        setup.select("demo_ecu".into());
        setup.form = Some(form());
        setup.form.as_mut().unwrap().master = "123".into();
        setup.edited = true;
        setup.select("other".into());
        assert!(setup.form.is_none() && !setup.edited);
        setup.select("demo_ecu".into());
        assert_eq!(setup.form.as_ref().unwrap().master, "123");
        assert!(setup.edited && setup.parked.is_empty());

        // An untouched form is rebuilt from the definition instead.
        setup.edited = false;
        setup.select("other".into());
        assert!(setup.parked.is_empty());
    }

    #[test]
    fn tree_names_fall_back_to_the_id() {
        let named = Ok("name = 'Motor'".parse::<Table>().unwrap());
        assert_eq!(display_name("motor", &named), "Motor");
        assert_eq!(display_name("motor", &Ok(Table::new())), "motor");
        assert_eq!(display_name("motor", &Err("broken".into())), "motor");
    }

    #[test]
    fn unchanged_form_reproduces_the_definition() {
        let form = form();
        let edited = form.table().unwrap();
        let text = toml::to_string(&edited).unwrap();
        let before = xcp_ecu::parse_ecu("demo_ecu", DEMO).unwrap();
        let after = xcp_ecu::parse_ecu("demo_ecu", &text).unwrap();
        assert_eq!(before, after);
        let original: Table = DEMO.parse().unwrap();
        assert_eq!(edited, original, "an untouched form must not add keys");
    }

    #[test]
    fn edits_replace_only_their_fields_and_are_validated() {
        let mut form = form();
        let original = form.original.clone();
        form.with_measurement = false;
        form.event = "3".into();
        form.ranges.push(Range {
            elf_start: "0xD0000000".into(),
            length: "64".into(),
            ..Default::default()
        });
        let edited = form.table().unwrap();
        let ecu = xcp_ecu::parse_ecu("demo_ecu", &toml::to_string(&edited).unwrap()).unwrap();
        assert_eq!(ecu.daq.start, xcp_ecu::DaqStart::Manual);
        assert_eq!(ecu.daq.event, Some(3));
        assert_eq!(ecu.daq.ranges.len(), 2);
        assert_eq!(
            ecu.identity,
            xcp_ecu::IdentityContract::EpkFromElf { extension: 0 }
        );
        assert_eq!(ecu.connection.mode, xcp_ecu::ConnectionMode::Manual);

        // An entered EPK keeps its numbers; an emptied address follows the ELF.
        form.epk_address = "80000014".into();
        let edited = form.table().unwrap();
        let ecu = xcp_ecu::parse_ecu("demo_ecu", &toml::to_string(&edited).unwrap()).unwrap();
        let entered = xcp_ecu::IdentityContract::Epk {
            address: 0x8000_0014,
            extension: 0,
            length: 32,
        };
        assert_eq!(ecu.identity, entered);
        let mut again = Form::new("demo_ecu", edited, &ecu);
        again.epk_address = " ".into();
        assert_eq!(again.table().unwrap()["identity"], original["identity"]);

        form.ranges[1].length = "0".into();
        assert!(form.table().is_err(), "zero-length range must be rejected");
        form.ranges[1].length = "64".into();
        form.master = "xyz".into();
        assert!(form.table().unwrap_err().contains("Master CAN ID"));
    }

    #[test]
    fn signal_rates_and_events_are_written_and_validated() {
        let mut form = form();
        form.rates.insert("vehicle_speed_kmh".into(), 2);
        form.rates.remove("battery_voltage_v");
        let edited = form.table().unwrap();
        let ecu = xcp_ecu::parse_ecu("demo_ecu", &toml::to_string(&edited).unwrap()).unwrap();
        assert_eq!(ecu.daq.event_of("vehicle_speed_kmh"), Some(2));
        assert_eq!(ecu.daq.event_of("battery_voltage_v"), Some(0));
        assert_eq!(ecu.daq.events.len(), 3);
        // Two rates on the same event channel are refused.
        form.events[1].id = 0;
        assert!(form.table().unwrap_err().contains("daq.events.id"));
        form.events[1].id = 1;
        form.events[1].name = " ".into();
        assert!(form.table().unwrap_err().contains("daq.events.name"));
        // Without named rates and rates nothing extra is written.
        form.events.clear();
        form.rates.clear();
        let edited = form.table().unwrap();
        let daq = edited["daq"].as_table().unwrap();
        assert!(!daq.contains_key("events") && !daq.contains_key("rates"));
    }

    #[test]
    fn a_rate_chosen_elsewhere_is_not_overwritten_by_the_form() {
        let mut changed: Table = DEMO.parse().unwrap();
        changed["daq"]["rates"]
            .as_table_mut()
            .unwrap()
            .insert("vehicle_speed_kmh".into(), Value::Integer(1));
        let rate = |form: &Form| form.rates.get("vehicle_speed_kmh").copied();
        let mut untouched = form();
        untouched.adopt(&changed);
        assert_eq!(rate(&untouched), Some(1));
        assert_eq!(untouched.table().unwrap(), changed);
        // Unapplied edits of other fields stay.
        let mut edited = form();
        edited.name = "Renamed".into();
        edited.adopt(&changed);
        assert_eq!(rate(&edited), Some(1));
        assert_eq!(edited.name, "Renamed");
    }

    #[test]
    fn a2l_event_channels_become_rates() {
        let event = |number: u16, name: &str| a2l::Event {
            number,
            name: name.into(),
            short_name: None,
            cycle: Some((10, 6)),
        };
        let (rates, truncated) =
            rates_from_a2l(&[event(0, "100ms time synchronous"), event(2, "1ms")]);
        assert!(!truncated);
        assert_eq!(
            rates,
            [
                xcp_ecu::DaqEvent {
                    id: 0,
                    name: "100ms time synchronous".into()
                },
                xcp_ecu::DaqEvent {
                    id: 2,
                    name: "1ms".into()
                },
            ]
        );
        let many: Vec<_> = (0..300).map(|n| event(n, "e")).collect();
        let (rates, truncated) = rates_from_a2l(&many);
        assert!(truncated);
        assert_eq!(rates.len(), xcp_ecu::MAX_DAQ_EVENTS);
    }

    #[test]
    fn identity_none_removes_the_identity_table() {
        let mut form = form();
        form.identity = Identity::None;
        let edited = form.table().unwrap();
        assert!(!edited.contains_key("identity"));
    }
}
