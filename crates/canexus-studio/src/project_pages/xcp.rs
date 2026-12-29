//! XCP workspace with offline drafts, passive analysis and authorized sessions.
//!
//! Physical commands run only on the authorized capture worker. Offline ELF work is bounded and runs off the GUI thread.

mod address_names;
mod array;
mod blocks;
#[cfg(test)]
mod builds_tests;
pub(crate) mod calibration;
pub(crate) mod conversion_dialog;
mod dynamic;
mod ecu_create;
mod ecu_from_a2l;
mod ecu_setup;
mod explorer;
pub(crate) mod from_a2l;
mod history;
pub(crate) mod limits;
mod link;
mod link_check;
mod measure;
pub(crate) mod measurement_lists;
pub(crate) mod parameter_sets;
mod resolution;
mod routes;
mod signal_list;
mod simulation;
mod symbol_index;
mod trend;
mod variable_search;
mod workflow;

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::{
    cell::RefCell,
    collections::HashSet,
    rc::{Rc, Weak},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use canexus_core::xcp::{
    dwarf::{Catalog, Fact, Kind},
    identity::elf_build_id,
    metadata::{self, is_plain, path_text, resolve_path, Step, SymbolKey},
    scalar::Codec,
};
use canexus_project::{
    xcp_context::{self, BindingContext, ContextMode, Effective},
    ElfArtifact, FileRevision, LoadedProject, ResourceKind, ResourceStatus, MAX_ELF_BYTES,
};
use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, StatusKind},
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::{capture::Snapshot, project_ui::ProjectUi};

pub(crate) use array::{set_input_values, ArrayInput, ArrayView, InputValue};
pub(crate) use ecu_setup::EcuSetup;
pub(crate) use measure::{
    EcuMeasurements, Inputs as MeasureInputs, Request as MeasureRequest, ShownArray,
};
pub(crate) use routes::{EcuRoutes, Routes};
pub(crate) use signal_list::{
    not_measured, set_measured_signals, take_setup_request, take_signal_removals, By as MeasuredBy,
    Place as SignalPlace,
};
pub(crate) use variable_search::{
    searchable_ecus, VariableSearch, MAX_RESULTS as MAX_VARIABLE_RESULTS,
};

/// Most values that one step adds or a saved widget holds. Bounds the work
/// of a choice such as `[*]`, not what an ECU measures.
const MAX_SELECTIONS: usize = 4096;
const MAX_CONFIG_BYTES: usize = 12_000;
const MAX_SEARCH_BYTES: usize = 512;
const MAX_WORKERS: usize = 2;

/// Running ELF workers of the application.
#[cfg(not(test))]
fn workers() -> &'static AtomicUsize {
    static WORKERS: AtomicUsize = AtomicUsize::new(0);
    &WORKERS
}

/// Every test has its own workers, so none takes them away from another.
#[cfg(test)]
fn workers() -> &'static AtomicUsize {
    thread_local! {
        static WORKERS: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
    }
    WORKERS.with(|workers| *workers)
}

/// Exact logical selector, never an address or artifact-local DIE ID.
#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(try_from = "StoredSelection", into = "StoredSelection")]
struct Selection {
    root: String,
    /// Only if several compilation units define the name.
    unit: Option<String>,
    scope: Vec<String>,
    steps: Vec<Step>,
    ecu: Option<String>,
    expected: Option<ScalarFacts>,
}

/// Saved form of [`Selection`]; the variable as in [`metadata::StoredSymbol`].
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredSelection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    steps: Vec<Step>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ecu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected: Option<ScalarFacts>,
}

impl From<Selection> for StoredSelection {
    fn from(selection: Selection) -> Self {
        let metadata::StoredSymbol {
            signal,
            root,
            scope,
            steps,
            unit,
        } = (&selection.key()).into();
        Self {
            signal,
            root,
            scope,
            steps,
            unit,
            ecu: selection.ecu,
            expected: selection.expected,
        }
    }
}

impl TryFrom<StoredSelection> for Selection {
    type Error = &'static str;

    fn try_from(stored: StoredSelection) -> Result<Self, Self::Error> {
        let symbol = metadata::StoredSymbol {
            signal: stored.signal,
            root: stored.root,
            scope: stored.scope,
            steps: stored.steps,
            unit: stored.unit,
        };
        let key = SymbolKey::try_from(symbol)?;
        Ok(Self {
            root: key.root,
            unit: key.unit,
            scope: key.scope.unwrap_or_default(),
            steps: key.steps,
            ecu: stored.ecu,
            expected: stored.expected,
        })
    }
}

impl Selection {
    fn key(&self) -> SymbolKey {
        SymbolKey {
            root: self.root.clone(),
            unit: self.unit.clone(),
            scope: Some(self.scope.clone()),
            steps: self.steps.clone(),
        }
    }

    fn from_key(key: SymbolKey, ecu: Option<String>) -> Option<Self> {
        if !key.is_valid() {
            return None;
        }
        let result = Self {
            root: key.root,
            unit: key.unit,
            scope: key.scope?,
            steps: key.steps,
            ecu,
            expected: None,
        };
        (serde_json::to_string(&result).ok()?.len() <= 2048).then_some(result)
    }

    fn label(&self) -> String {
        path_text(&self.scope, &self.root, &self.steps)
    }

    /// Whether this variable is of another compilation unit than `unit`. A
    /// name that only one unit defines has none.
    fn other_unit(&self, unit: &str) -> bool {
        self.unit
            .as_deref()
            .is_some_and(|own| !metadata::names_unit(own, unit) && !metadata::names_unit(unit, own))
    }

    fn compatible(&self, facts: &ScalarFacts) -> Result<(), String> {
        if self.expected.as_ref().is_some_and(|old| old != facts) {
            return Err("Type or layout changed · review binding".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ScalarFacts {
    bytes: usize,
    representation: String,
    type_name: String,
    read_only: bool,
    layout: Vec<u64>,
    /// Lowest bit and width of a bitfield in the integer read for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bits: Option<(u8, u8)>,
}

impl ScalarFacts {
    /// Size and encoding for the details of a variable.
    fn layout_label(&self) -> String {
        let bits = match self.bits {
            None => String::new(),
            Some((first, 1)) => format!(" · bit {first}"),
            Some((first, width)) => format!(" · bits {first}–{}", first + width - 1),
        };
        format!("{} B · {}{bits}", self.bytes, self.representation)
    }

    /// Type as in the source; a bitfield shows its width.
    fn typed(&self, ty: String) -> String {
        match self.bits {
            Some((_, width)) => format!("{ty} : {width}"),
            None => ty,
        }
    }
}

fn scalar_facts(catalog: &Catalog<'_>, selection: &Selection) -> Result<ScalarFacts, String> {
    let cursor =
        metadata::Cursor::for_selector(catalog, &selection.key()).map_err(resolution_reason)?;
    facts_from(catalog, cursor, selection)
}

/// Plain reason why a variable has no measurable address.
fn resolution_reason(error: metadata::ResolutionError) -> String {
    use metadata::ResolutionError as E;
    match error {
        E::UnavailableLocation => {
            "No fixed address: the firmware only declares this variable here, keeps it on the stack or in a register, or it was optimized out".into()
        }
        E::AmbiguousVariable => {
            "Several variables have this name · choose the one you mean again".into()
        }
        E::NotAPointer => "This is no longer a pointer with a plain address".into(),
        E::Opaque(opaque) => opaque.to_string(),
        E::MissingType => "The firmware has no type with this name".into(),
        E::AmbiguousType => "Several different types have this name · cannot tell them apart".into(),
        error => format!("{error:?}"),
    }
}

/// [`scalar_facts`] of a root variable already proven to be the only match
/// of the selection.
fn root_scalar_facts(
    catalog: &Catalog<'_>,
    root: &canexus_core::xcp::dwarf::Node<'_>,
    selection: &Selection,
) -> Result<ScalarFacts, String> {
    let cursor = metadata::Cursor::root(catalog, root).map_err(resolution_reason)?;
    facts_from(catalog, cursor, selection)
}

/// Facts of the value that the selection's steps lead to from `cursor`.
fn facts_from<'c, 'e>(
    catalog: &'c Catalog<'e>,
    mut cursor: metadata::Cursor<'c, 'e>,
    selection: &Selection,
) -> Result<ScalarFacts, String> {
    // The object before every step, and the value last.
    let mut objects = Vec::with_capacity(selection.steps.len() + 1);
    objects.push(cursor.place(catalog).map_err(resolution_reason)?);
    for step in &selection.steps {
        cursor = match step {
            Step::Target { as_type } => cursor
                .follow(catalog, as_type.as_deref())
                .map(|(_, target)| target),
            step => cursor.step(catalog, step),
        }
        .map_err(resolution_reason)?;
        objects.push(cursor.place(catalog).map_err(resolution_reason)?);
    }
    let resolved = objects.pop().ok_or("Missing variable")?;
    let ty = resolved.ty();
    let pointer = ty.kind == Kind::Pointer;
    let codec = match ty.kind {
        Kind::BaseType | Kind::Enumeration => {
            Codec::for_reading(catalog, &resolved).map_err(|error| {
                if ty.kind == Kind::Enumeration {
                    "The firmware does not describe how this enum is stored".into()
                } else {
                    format!("{error:?}")
                }
            })?
        }
        Kind::Pointer if is_plain(catalog, resolved.selected_type()) => {
            Codec::for_address(catalog, resolved.byte_size())
                .map_err(|_| "Pointers of this size cannot be measured")?
        }
        kind => return Err(format!("{kind:?} values cannot be measured")),
    };
    // From the value back to the variable. A pointer starts a new object, so
    // offsets after it count from there.
    let mut layout = Vec::new();
    let mut end = resolved.address_candidate();
    let mut size = resolved.byte_size();
    for (parent, step) in objects.iter().zip(&selection.steps).rev() {
        layout.push(parent.byte_size());
        if matches!(step, Step::Target { .. }) {
            layout.extend([0, size]);
            end = parent.address_candidate();
        } else {
            if parent.ty().kind == Kind::Array {
                let extents = catalog
                    .array_extents(parent.ty().id)
                    .map_err(|e| format!("{e:?}"))?;
                layout.push(extents.len() as u64);
                layout.extend(extents);
            } else {
                layout.push(0);
            }
            layout.push(
                end.checked_sub(parent.address_candidate())
                    .ok_or("Invalid member offset")?,
            );
        }
        size = parent.byte_size();
    }
    let facts = ScalarFacts {
        layout,
        type_name: if pointer {
            catalog.type_label(Fact::Value(resolved.selected_type()))
        } else {
            String::from_utf8_lossy(ty.name.unwrap_or_default()).into_owned()
        },
        // A written pointer would move everything behind it, and a written
        // bitfield would overwrite its neighbours.
        read_only: resolved.read_only() || pointer || codec.bits().is_some(),
        bits: codec.bits().map(|bits| (bits.shift(), bits.width())),
        bytes: codec.kind().bytes(),
        representation: format!("{:?} / {:?}", codec.kind(), codec.order()),
    };
    selection.compatible(&facts)?;
    Ok(facts)
}

/// Enumerator names of a measured enum; empty for other types.
fn value_labels(
    catalog: &Catalog<'_>,
    selection: &Selection,
) -> Vec<canexus_core::dbc::import::DbcValueEntry> {
    resolve_path(catalog, &selection.key())
        .map(|path| canexus_core::xcp::scalar::enum_labels(catalog, &path.value))
        .unwrap_or_default()
}

use symbol_index::{Index, Page, Request};
#[cfg(test)]
fn inspect(project: &LoadedProject, request: Request) -> Result<Page, String> {
    symbol_index::inspect(Some(project), request, None, &Default::default())
}

fn artifact_index(project: &LoadedProject, expression: &str) -> Option<usize> {
    let mut matches = project
        .resources
        .iter()
        .filter(|resource| resource.kind == ResourceKind::Elf && resource.expression == expression);
    let resource = matches.next()?;
    (resource.status == ResourceStatus::Present && matches.next().is_none())
        .then_some(resource.index)
}

struct WorkerPermit(&'static AtomicUsize);

const WORKERS_BUSY: &str = "ELF workers busy. Retry when an inspection finishes.";

impl Drop for Job {
    fn drop(&mut self) {
        self.progress.cancel.cancel();
    }
}

impl WorkerPermit {
    fn acquire() -> Result<Self, String> {
        let workers = workers();
        workers
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_WORKERS).then_some(current + 1)
            })
            .map_err(|_| WORKERS_BUSY.to_owned())?;
        Ok(Self(workers))
    }
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
struct Job {
    since: Instant,
    progress: Arc<symbol_index::Progress>,
    artifact: String,
    receiver: mpsc::Receiver<Result<Page, String>>,
}

impl Job {
    fn start(
        project: Option<LoadedProject>,
        request: Request,
        ctx: egui::Context,
        cache: Option<Arc<Index>>,
        permit: WorkerPermit,
    ) -> Result<Self, String> {
        let artifact = request.artifact.clone();
        let progress = Arc::new(symbol_index::Progress::default());
        let worker = progress.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("xcp-elf-inspect".into())
            .spawn(move || {
                let _permit = permit;
                let _ = sender.send(symbol_index::inspect(
                    project.as_ref(),
                    request,
                    cache,
                    &worker,
                ));
                ctx.request_repaint();
            })
            .map_err(|error| format!("Cannot start ELF worker: {error}"))?;
        Ok(Self {
            since: Instant::now(),
            artifact,
            receiver,
            progress,
        })
    }
}

/// Logical ECU IDs that the open project defines as valid ECU objects.
fn project_ecus(project: Option<&LoadedProject>) -> std::collections::BTreeSet<String> {
    project
        .map(|loaded| {
            canexus_project::xcp_ecu::ecu_definitions(&loaded.objects)
                .into_iter()
                .filter_map(Result::ok)
                .map(|ecu| ecu.id)
                .collect()
        })
        .unwrap_or_default()
}

/// The XCP-on-CAN transport configured for one project ECU, if valid.
fn ecu_transport(
    project: &LoadedProject,
    ecu: &str,
) -> Option<canexus_project::xcp_ecu::XcpCanTransport> {
    canexus_project::xcp_ecu::ecu_definitions(&project.objects)
        .into_iter()
        .filter_map(Result::ok)
        .find(|definition| definition.id == ecu)
        .and_then(|definition| definition.transport)
}

fn ecu_route(project: &LoadedProject, ecu: &str) -> Option<routes::Route> {
    canexus_project::xcp_ecu::ecu_definitions(&project.objects)
        .into_iter()
        .filter_map(Result::ok)
        .find(|definition| definition.id == ecu)
        .and_then(|definition| routes::route_of(&definition, project).ok())
}

/// Measurement binding of an ELF variable for plots and value displays:
/// the ECU's firmware, logical channel position and XCP route.
fn plot_binding(
    project: &LoadedProject,
    artifact: &str,
    selection: &Selection,
) -> Result<crate::plot::SignalBinding, String> {
    use canexus_core::measurement::xcp::XcpSignalReference;
    let ecu = selection
        .ecu
        .as_deref()
        .ok_or("Choose the ECU of this firmware first.")?;
    let definition = canexus_project::xcp_ecu::ecu_definitions(&project.objects)
        .into_iter()
        .filter_map(Result::ok)
        .find(|definition| definition.id == ecu)
        .ok_or_else(|| format!("ECU {ecu} is not in the project."))?;
    if definition.elf.as_deref() != Some(artifact) {
        return Err(format!("ECU {ecu} uses another firmware."));
    }
    routes::route_of(&definition, project).map_err(|error| format!("{ecu}: {error}"))?;
    let ecu = canexus_core::xcp::sessions::EcuKey::new(ecu).map_err(|_| "Invalid ECU ID")?;
    let signal =
        XcpSignalReference::new(ecu, selection.key()).ok_or("Invalid measurement object")?;
    Ok(crate::plot::SignalBinding::Xcp(signal))
}

/// ECU column text: the binding's own ECU, never the current context.
fn binding_ecu_label(
    selection: &Selection,
    effective: &Effective,
    known: &std::collections::BTreeSet<String>,
) -> String {
    match selection.ecu.as_deref() {
        None => "Unassigned".into(),
        Some(ecu) => match xcp_context::classify(ecu, effective, known) {
            BindingContext::InContext => ecu.into(),
            BindingContext::OutOfContext => format!("{ecu} (outside context)"),
            BindingContext::MissingEcu => format!("{ecu} (ECU not in project)"),
        },
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Tab {
    Symbols,
    #[default]
    Setup,
    Packets,
    Link,
    Trend,
    Simulation,
}

/// Runtime state is not persisted. A clone during workspace capture shares
/// this instance only; reloading or duplicating a widget starts a new runtime.
#[derive(Debug, Default)]
struct Runtime {
    /// The widget's fixed tool, chosen by its catalog kind.
    tab: Tab,
    /// Page-local working-set link (see [`link`]).
    link: link::Membership,
    simulation: simulation::Demo,
    check: link_check::Check,
    trend: trend::Preview,
    search: String,
    explorer: explorer::Explorer,
    /// Kept across artifact changes; never persisted.
    rail: explorer::Rail,
    symbol_generation: u64,
    page: Option<Page>,
    /// Lightweight, revision-bound facts retained after releasing the browser.
    checked: Vec<(Selection, Result<ScalarFacts, String>)>,
    last_index_use: Option<Instant>,
    elf_generation: u64,
    elf_revision: Option<FileRevision>,
    attempted_artifact: Option<String>,
    job: Option<Job>,
    message: Option<String>,
    focus: Option<usize>,
    ecu_create: Option<ecu_create::Draft>,
}

/// Portable, backwards-compatible configuration of the existing XCP widget.
/// Saved selectors, route and payload assumptions never establish permission.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct XcpView {
    #[serde(with = "crate::channel_names")]
    channel: u32,
    request_id: String,
    response_id: String,
    extended: bool,
    artifact: Option<String>,
    selected: Vec<Selection>,
    /// Source IDs belong to the capture runtime, never to the project file.
    #[serde(skip)]
    source: String,
    logical_channel: Option<String>,
    event: String,
    list: String,
    prescaler: u8,
    max_dto: u8,
    timestamp_bytes: u8,
    /// ECU context (REQ-XCP-UX-002): absent means inherited from the page.
    #[serde(skip_serializing_if = "Option::is_none")]
    context_mode: Option<ContextKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_ecu: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    context_ecus: Vec<String>,
    #[serde(skip)]
    from_ecu: FromEcu,
    #[serde(skip)]
    runtime: Rc<RefCell<Runtime>>,
}

/// CAN route as [`XcpView`] keeps it: channel, master, slave, 29-bit IDs.
type ViewRoute = (u32, String, String, bool);

/// What the definition of the chosen ECU says. A widget uses these values
/// but does not save them.
#[derive(Clone, Debug, Default, PartialEq)]
struct FromEcu {
    route: Option<ViewRoute>,
    artifact: Option<String>,
}

/// Validated widths and DAQ plan shared from the draft card to the readiness card.
type DraftFacts = (
    Option<Vec<usize>>,
    Option<Result<Vec<Placement>, &'static str>>,
);

/// Vertical gap between widget cards.
fn components_gap() -> f32 {
    design_system::Spacing::GutterSm.points()
}

/// Persisted spelling of the widget ECU context mode.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum ContextKind {
    Inherited,
    Explicit,
    Multiple,
}

fn ecu_key_valid(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

impl Default for XcpView {
    fn default() -> Self {
        Self {
            channel: 0,
            request_id: String::new(),
            response_id: String::new(),
            extended: false,
            artifact: None,
            selected: Vec::new(),
            source: String::new(),
            logical_channel: None,
            event: String::new(),
            list: String::new(),
            prescaler: 1,
            max_dto: 8,
            timestamp_bytes: 0,
            context_mode: None,
            context_ecu: None,
            context_ecus: Vec::new(),
            from_ecu: FromEcu::default(),
            runtime: Rc::default(),
        }
    }
}

/// Shared part of an XCP widget configuration (see [`link`]).
#[derive(Clone, Debug, PartialEq)]
struct WorkingSet {
    channel: u32,
    request_id: String,
    response_id: String,
    extended: bool,
    artifact: Option<String>,
    selected: Vec<Selection>,
    source: String,
    logical_channel: Option<String>,
    event: String,
    list: String,
    prescaler: u8,
    max_dto: u8,
    timestamp_bytes: u8,
}

impl Default for WorkingSet {
    fn default() -> Self {
        XcpView::default().working_set()
    }
}

/// A plot, value display or calibration table of the open project.
pub(crate) type GraphicsTarget = (crate::Panel, String, crate::signals::DisplayKind);

thread_local! {
    /// Plots and value displays of the open project, set by the host before
    /// widgets render, so the Symbol Explorer can offer them as destinations.
    static GRAPHICS: RefCell<Vec<GraphicsTarget>> = const { RefCell::new(Vec::new()) };
    /// Bindings the Symbol Explorer asked to add; drained by the host.
    static GRAPHICS_ADD: RefCell<Vec<(crate::Panel, Vec<crate::plot::SignalBinding>)>> =
        const { RefCell::new(Vec::new()) };
    static LINKS: RefCell<link::Registry<WorkingSet, Runtime>> =
        RefCell::new(link::Registry::default());
    static INDEX_USERS: RefCell<Vec<Weak<RefCell<Runtime>>>> = const { RefCell::new(Vec::new()) };
    /// Firmware indices in use, so another consumer (Symbol Explorer or
    /// "+ Signal" picker) reuses one instead of building a second.
    static SHARED_INDICES: RefCell<Vec<SharedIndex>> = const { RefCell::new(Vec::new()) };
}

/// A firmware index held by some consumer, with the project generations it
/// was built for.
struct SharedIndex {
    artifact: String,
    elf_generation: u64,
    symbol_generation: u64,
    index: std::sync::Weak<Index>,
}

/// Offers `index` of `artifact` to other consumers.
fn share_index(artifact: &str, project: &ProjectUi, index: &Arc<Index>) {
    SHARED_INDICES.with_borrow_mut(|shared| {
        shared.retain(|entry| entry.index.strong_count() > 0 && entry.artifact != artifact);
        shared.push(SharedIndex {
            artifact: artifact.to_owned(),
            elf_generation: project.elf_generation(),
            symbol_generation: project.symbol_generation(),
            index: Arc::downgrade(index),
        });
    });
}

/// A current index of `artifact` that another consumer still holds.
fn shared_index(artifact: &str, project: &ProjectUi) -> Option<Arc<Index>> {
    SHARED_INDICES.with_borrow(|shared| {
        shared
            .iter()
            .filter(|entry| {
                entry.artifact == artifact
                    && entry.elf_generation == project.elf_generation()
                    && entry.symbol_generation == project.symbol_generation()
            })
            .find_map(|entry| entry.index.upgrade())
            .filter(|index| index.current())
    })
}

/// Publishes the project's plots and value displays for this frame.
pub(crate) fn set_graphics_targets(targets: Vec<GraphicsTarget>) {
    GRAPHICS.set(targets);
}

/// Bindings to add to plots and value displays since the last call.
pub(crate) fn take_graphics_additions() -> Vec<(crate::Panel, Vec<crate::plot::SignalBinding>)> {
    GRAPHICS_ADD.take()
}

const INDEX_IDLE: Duration = Duration::from_secs(60);

/// Release hidden or no longer needed index consumers on the application tick.
pub(crate) fn release_idle_indices(force: bool) {
    INDEX_USERS.with_borrow_mut(|users| {
        users.retain(|weak| {
            let Some(runtime) = weak.upgrade() else {
                return false;
            };
            if let Ok(mut state) = runtime.try_borrow_mut() {
                if force
                    || state
                        .last_index_use
                        .is_some_and(|at| at.elapsed() >= INDEX_IDLE)
                {
                    state.job = None;
                    state.page = None;
                    state.last_index_use = None;
                    state.explorer.release_rows();
                    if force {
                        state.checked.clear();
                        state.elf_revision = None;
                        state.attempted_artifact = None;
                    }
                }
            }
            true
        });
    });
}

fn use_index(runtime: &Rc<RefCell<Runtime>>, ctx: &egui::Context) {
    INDEX_USERS.with_borrow_mut(|users| {
        users.retain(|weak| weak.strong_count() > 0);
        let weak = Rc::downgrade(runtime);
        if !users.iter().any(|existing| existing.ptr_eq(&weak)) {
            users.push(weak);
        }
    });
    runtime.borrow_mut().last_index_use = Some(Instant::now());
    ctx.request_repaint_after(INDEX_IDLE);
}

/// Secondary explanation on demand: a small info marker with hover text, so
/// widgets do not show permanent paragraphs.
fn hint(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let size = crate::toolbar_icons::SMALL_BUTTON_ICON_SIZE;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    crate::toolbar_icons::paint_icon(
        ui.painter(),
        ToolbarIcon::Info,
        rect.center(),
        size / 16.0,
        egui::Stroke::new(1.2, ui.visuals().weak_text_color()),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    response.on_hover_text(text)
}

/// Fixed tool of an XCP widget kind; `None` for an unknown kind.
fn tool_for_kind(kind: &str) -> Option<Tab> {
    match kind {
        "builtin.xcp.symbols" => Some(Tab::Symbols),
        "builtin.xcp.daq" => Some(Tab::Setup),
        "builtin.xcp.session" => Some(Tab::Link),
        "builtin.xcp.packets" => Some(Tab::Packets),
        "builtin.xcp.preview" => Some(Tab::Trend),
        "builtin.xcp.virtual_ecu" => Some(Tab::Simulation),
        _ => None,
    }
}

const DTO_SIZES: [u8; 8] = [8, 12, 16, 20, 24, 32, 48, 64];

#[derive(Default)]
struct PacketScan {
    frames: bool,
    route: bool,
    format: bool,
}

impl PacketScan {
    fn accepts(&mut self, route: bool, format: bool, identifier: bool) -> bool {
        self.frames = true;
        self.route |= route;
        self.format |= route && format;
        route && format && identifier
    }

    fn empty_hint(&self) -> &'static str {
        if !self.frames {
            "No frames on this page. Start a capture or open a recorded CAN page."
        } else if !self.route {
            "No frames on this channel and source. Choose a pair from Observed routes."
        } else if !self.format {
            "Only the other CAN ID format appears on this route. Check Extended ID (29-bit)."
        } else {
            "Neither CAN ID appears on this route in the selected format. Check the hex IDs or browse another page."
        }
    }
}

impl XcpView {
    pub(super) fn open_tool(&self, kind: &str) {
        let mut state = self.runtime.borrow_mut();
        state.tab = tool_for_kind(kind).unwrap_or_default();
    }

    /// Shared part of the configuration; the ECU context is the link key.
    fn working_set(&self) -> WorkingSet {
        WorkingSet {
            channel: self.channel,
            request_id: self.request_id.clone(),
            response_id: self.response_id.clone(),
            extended: self.extended,
            artifact: self.artifact.clone(),
            selected: self.selected.clone(),
            source: self.source.clone(),
            logical_channel: self.logical_channel.clone(),
            event: self.event.clone(),
            list: self.list.clone(),
            prescaler: self.prescaler,
            max_dto: self.max_dto,
            timestamp_bytes: self.timestamp_bytes,
        }
    }

    fn adopt(&mut self, set: WorkingSet) {
        let WorkingSet {
            channel,
            request_id,
            response_id,
            extended,
            artifact,
            selected,
            source,
            logical_channel,
            event,
            list,
            prescaler,
            max_dto,
            timestamp_bytes,
        } = set;
        self.channel = channel;
        self.request_id = request_id;
        self.response_id = response_id;
        self.extended = extended;
        self.artifact = artifact;
        self.selected = selected;
        self.source = source;
        self.logical_channel = logical_channel;
        self.event = event;
        self.list = list;
        self.prescaler = prescaler;
        self.max_dto = max_dto;
        self.timestamp_bytes = timestamp_bytes;
    }

    fn link_key(&self, page: &str) -> Option<link::LinkKey> {
        if page.is_empty() {
            return None;
        }
        let context = match self.context()? {
            ContextMode::Inherited => "inherited".to_owned(),
            ContextMode::Explicit(ecu) => format!("ecu:{ecu}"),
            ContextMode::Multiple(ecus) => {
                format!(
                    "multiple:{}",
                    ecus.into_iter().collect::<Vec<_>>().join(",")
                )
            }
        };
        Some(link::LinkKey {
            page: page.to_owned(),
            context,
        })
    }

    fn view_route(&self) -> ViewRoute {
        (
            self.channel,
            self.request_id.clone(),
            self.response_id.clone(),
            self.extended,
        )
    }

    fn set_view_route(&mut self, route: Option<ViewRoute>) {
        (
            self.channel,
            self.request_id,
            self.response_id,
            self.extended,
        ) = route.unwrap_or_default();
    }

    /// Takes the route and firmware of the chosen ECU from its definition,
    /// except where the user has set another one here.
    fn follow_ecu(&mut self, project: Option<&LoadedProject>) {
        let now = match (self.effective_context(), project) {
            (Effective::Single { ecu, .. }, Some(project)) => {
                canexus_project::xcp_ecu::ecu_definitions(&project.objects)
                    .into_iter()
                    .filter_map(Result::ok)
                    .find(|definition| definition.id == ecu)
                    .map(|definition| FromEcu {
                        route: routes::route_of(&definition, project).ok().map(|route| {
                            (
                                route.channel.get(),
                                format!("{:X}", route.master.raw()),
                                format!("{:X}", route.slave.raw()),
                                route.master.is_extended(),
                            )
                        }),
                        artifact: definition.elf,
                    })
                    .unwrap_or_default()
            }
            _ => FromEcu::default(),
        };
        let route = self.view_route();
        let unset = self.request_id.is_empty() && self.response_id.is_empty();
        if self.from_ecu.route.as_ref() == Some(&route) || (unset && now.route.is_some()) {
            self.set_view_route(now.route.clone());
        }
        if self.artifact.is_none() || self.artifact == self.from_ecu.artifact {
            self.artifact.clone_from(&now.artifact);
        }
        self.from_ecu = now;
    }

    /// The configuration to save: without what the ECU definition says.
    pub(super) fn portable(&self) -> Self {
        let mut saved = self.clone();
        if self.from_ecu.route.as_ref() == Some(&self.view_route()) {
            saved.set_view_route(None);
        }
        if self.artifact == self.from_ecu.artifact {
            saved.artifact = None;
        }
        saved
    }

    /// Adopt newer page edits before drawing; join or switch slots as needed.
    fn link_before(&mut self, page: &str) {
        let key = self.link_key(page);
        let runtime = Rc::clone(&self.runtime);
        LINKS.with_borrow_mut(|links| {
            let mut state = runtime.borrow_mut();
            if state.link.key != key {
                if let Some(old) = state.link.key.take() {
                    links.leave(&old, &runtime);
                }
                state.link = link::Membership::default();
                let Some(key) = key else {
                    return;
                };
                drop(state);
                let joined = links.join(&key, &self.working_set(), &runtime);
                let mut state = runtime.borrow_mut();
                match joined {
                    link::Join::Founded => state.link.linked = true,
                    link::Join::Adopt(set) => {
                        drop(state);
                        self.adopt(set);
                        state = runtime.borrow_mut();
                        state.link.linked = true;
                    }
                    link::Join::Differs => {}
                }
                state.link.seen = links.generation(&key).unwrap_or(0);
                state.link.key = Some(key);
                return;
            }
            let (Some(key), true) = (key, state.link.linked) else {
                return;
            };
            if let Some((generation, set)) = links.newer(&key, state.link.seen) {
                state.link.seen = generation;
                drop(state);
                self.adopt(set);
            }
        });
    }

    /// Publish this widget's edits made while drawing.
    fn link_after(&self) {
        let mut state = self.runtime.borrow_mut();
        let Some(key) = state.link.key.clone().filter(|_| state.link.linked) else {
            return;
        };
        if let Some(generation) =
            LINKS.with_borrow_mut(|links| links.publish(&key, self.working_set()))
        {
            state.link.seen = generation;
        }
    }

    /// Explicit adoption of the page working set after a stored difference.
    fn link_adopt(&mut self) {
        let runtime = Rc::clone(&self.runtime);
        let Some(key) = runtime.borrow().link.key.clone() else {
            return;
        };
        if let Some((generation, set)) = LINKS.with_borrow_mut(|links| links.adopt(&key, &runtime))
        {
            self.adopt(set);
            let mut state = runtime.borrow_mut();
            state.link.linked = true;
            state.link.seen = generation;
        }
    }

    /// Typed context; `None` for an inconsistent stored combination.
    fn context(&self) -> Option<ContextMode> {
        let mode = match (
            self.context_mode,
            &self.context_ecu,
            self.context_ecus.as_slice(),
        ) {
            (None | Some(ContextKind::Inherited), None, []) => ContextMode::Inherited,
            (Some(ContextKind::Explicit), Some(ecu), []) => ContextMode::Explicit(ecu.clone()),
            (Some(ContextKind::Multiple), None, ecus) => {
                let set: std::collections::BTreeSet<_> = ecus.iter().cloned().collect();
                if set.len() != ecus.len() {
                    return None;
                }
                ContextMode::Multiple(set)
            }
            _ => return None,
        };
        mode.validate().ok()?;
        let keys_valid = match &mode {
            ContextMode::Inherited => true,
            ContextMode::Explicit(ecu) => ecu_key_valid(ecu),
            ContextMode::Multiple(ecus) => ecus.iter().all(|e| ecu_key_valid(e)),
        };
        keys_valid.then_some(mode)
    }

    fn set_context(&mut self, mode: ContextMode) {
        (self.context_mode, self.context_ecu, self.context_ecus) = match mode {
            ContextMode::Inherited => (None, None, Vec::new()),
            ContextMode::Explicit(ecu) => (Some(ContextKind::Explicit), Some(ecu), Vec::new()),
            ContextMode::Multiple(ecus) => (
                Some(ContextKind::Multiple),
                None,
                ecus.into_iter().collect(),
            ),
        };
    }

    /// Effective context. Pages do not yet store a default ECU, so an
    /// inherited context is unassigned until that page field exists.
    fn effective_context(&self) -> Effective {
        Effective::resolve(None, &self.context().unwrap_or_default())
    }

    pub(super) fn valid(&self) -> bool {
        self.context().is_some()
            && self
                .selected
                .iter()
                .all(|s| s.ecu.as_deref().is_none_or(ecu_key_valid))
            && self.request_id.len() <= 8
            && self.response_id.len() <= 8
            && self.source.len() <= 20
            && self
                .logical_channel
                .as_ref()
                .is_none_or(|value| !value.is_empty() && value.len() <= 512)
            && self.event.len() <= 5
            && self.list.len() <= 5
            && self.prescaler != 0
            && DTO_SIZES.contains(&self.max_dto)
            && matches!(self.timestamp_bytes, 0 | 1 | 2 | 4)
            && self
                .artifact
                .as_ref()
                .is_none_or(|value| value.len() <= 4096)
            && self.selected.len() <= MAX_SELECTIONS
            && self
                .selected
                .iter()
                .all(|selection| selection.key().is_valid())
            && self
                .selected
                .iter()
                .map(|s| (&s.root, &s.unit, &s.scope, &s.steps, &s.ecu))
                .collect::<HashSet<_>>()
                .len()
                == self.selected.len()
            && serde_json::to_string(self).is_ok_and(|value| value.len() <= MAX_CONFIG_BYTES)
    }

    fn route(&self) -> Result<(u32, u32, Option<u64>), &'static str> {
        if self.request_id.is_empty() && self.response_id.is_empty() {
            return Err("Enter master and slave CAN IDs in hex to monitor packets.");
        }
        let parse = |value: &str| {
            let id = u32::from_str_radix(value.trim(), 16).ok()?;
            (id <= if self.extended { 0x1fff_ffff } else { 0x7ff }).then_some(id)
        };
        let request = parse(&self.request_id).ok_or(if self.extended {
            "Master ID must be hex from 0 to 1FFFFFFF"
        } else {
            "Master ID must be hex from 0 to 7FF"
        })?;
        let response = parse(&self.response_id).ok_or(if self.extended {
            "Slave ID must be hex from 0 to 1FFFFFFF"
        } else {
            "Slave ID must be hex from 0 to 7FF"
        })?;
        if request == response {
            return Err("Master and slave identifiers must differ");
        }
        let source = if self.source.is_empty() {
            None
        } else {
            Some(
                self.source
                    .parse()
                    .map_err(|_| "Invalid capture source ID")?,
            )
        };
        Ok((request, response, source))
    }

    /// One-line session context (REQ-XCP-UX-002 header): ECU context, project
    /// channel, CAN route and firmware, each stated as configured, never as
    /// verified ECU state.
    /// Shows whether this widget shares the page working set; returns `true`
    /// when the user explicitly adopts the page set.
    fn link_status(&self, ui: &mut egui::Ui, state: &Runtime) -> bool {
        let Some(key) = state.link.key.as_ref() else {
            return false;
        };
        let members = LINKS.with_borrow_mut(|links| links.members(key));
        if state.link.linked {
            // Sharing is the normal case; the context line explains it on hover.
            let _ = members;
            return false;
        }
        let mut adopt = false;
        ui.horizontal_wrapped(|ui| {
            components::status_chip(
                ui,
                StatusKind::Warning,
                ToolbarIcon::Warning,
                "Independent settings",
            );
            ui.weak("This widget's saved route, firmware or draft differs from the other XCP widgets on this page.");
            adopt = ui
                .add(icon_button(ToolbarIcon::Import, "Use page settings"))
                .on_hover_text("Replace this widget's route, firmware and draft with the page's shared XCP settings")
                .clicked();
        });
        adopt
    }

    fn context_line(&self, ui: &mut egui::Ui, project: &ProjectUi) {
        let ecu = match self.context().unwrap_or_default() {
            ContextMode::Inherited => "No ECU context".to_owned(),
            ContextMode::Explicit(ecu) => format!("ECU {ecu}"),
            ContextMode::Multiple(ecus) => format!("{} ECUs", ecus.len()),
        };
        let channel = self.logical_channel.as_deref().map_or_else(
            || "No project channel".to_owned(),
            |name| format!("Channel {name}"),
        );
        let route = match self.route() {
            Ok((master, slave, _)) => format!(
                "{} · {master:X} → {slave:X}",
                workflow::can_name(self.channel)
            ),
            Err(_) => "No CAN route".to_owned(),
        };
        let firmware = match self.artifact.as_deref() {
            Some(artifact) if project.open_project().is_some() => artifact
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(artifact)
                .to_owned(),
            _ => "No firmware".to_owned(),
        };
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!("{ecu}  ·  {firmware}  ·  {route}"))
                    .small()
                    .color(ui.visuals().weak_text_color()),
            )
            .truncate(),
        )
        .on_hover_text(format!(
            "{ecu} · {channel} · {route} · {firmware}\n\
             Route, firmware and measurement list are shared with the other XCP widgets on this page. \
             The ECU identity is verified only when DAQ starts."
        ));
    }

    /// Facts of the guided workflow (firmware, signals, measurement, route,
    /// session). Reads state only; it never connects or transmits.
    fn workflow_facts(
        &self,
        project: &ProjectUi,
        generation: u64,
        tx: Option<&crate::capture::TxLink>,
    ) -> workflow::Facts {
        use workflow::{Capture, Session};
        let firmware = self
            .artifact
            .as_deref()
            .filter(|_| project.open_project().is_some())
            .map(|a| a.rsplit(['/', '\\']).next().unwrap_or(a).to_owned());
        // A current, loaded ELF snapshot counts; the browser index itself may
        // be released while the session runs.
        let inspected = firmware.is_some() && self.current_artifact(project).is_some();
        let ecu = match self.effective_context() {
            Effective::Single { ecu, .. } => Some(ecu),
            _ => {
                let mut ecus = self.selected.iter().filter_map(|s| s.ecu.clone());
                let first = ecus.next();
                first.filter(|first| ecus.all(|other| &other == first))
            }
        };
        let defined = ecu
            .zip(project.open_project())
            .and_then(|(ecu, opened)| ecu_route(opened, &ecu));
        let (capture, session) = match tx {
            None => (Capture::Stopped, Session::Idle),
            Some(link) => {
                let (armed, status) = link.probe_status();
                let target = link.target();
                let session = match (&status.probe, &status.phase) {
                    (Some(_), crate::send_engine::xcp::Phase::Measuring { .. }) => {
                        Session::Measuring
                    }
                    (Some(_), _) if status.busy() => Session::Busy,
                    _ => Session::Idle,
                };
                let capture = if !armed {
                    Capture::NotArmed
                } else if !target.is_physical() {
                    Capture::Ready {
                        channel: crate::virtual_xcp::CHANNEL.get(),
                        simulated: true,
                    }
                } else {
                    let channels = target.transmit_channels();
                    // The ECU's own channel, the chosen one, or the only one.
                    [
                        defined.map(|route| route.channel.get()),
                        Some(self.channel),
                        (channels.len() == 1).then(|| channels[0]),
                    ]
                    .into_iter()
                    .flatten()
                    .find(|channel| channels.contains(channel))
                    .map_or(Capture::AmbiguousChannel, |channel| Capture::Ready {
                        channel,
                        simulated: false,
                    })
                };
                (capture, session)
            }
        };
        let route_ready = match &capture {
            Capture::Ready { channel, .. } => link_check::proposal(self, generation)
                .is_some_and(|probe| probe.channel.get() == *channel),
            _ => false,
        };
        let configured = self
            .route()
            .ok()
            .map(|(master, slave, _)| (master, slave, self.extended));
        let simulated = matches!(
            capture,
            Capture::Ready {
                simulated: true,
                ..
            }
        )
        .then_some((
            u32::from(crate::virtual_xcp::MASTER_ID),
            u32::from(crate::virtual_xcp::SLAVE_ID),
            false,
        ));
        let known_ids = if route_ready {
            configured
        } else {
            simulated
                .or(defined.map(|r| (r.master.raw(), r.slave.raw(), r.master.is_extended())))
                .or(configured)
        };
        workflow::Facts {
            firmware,
            inspected,
            signals: self.selected.len(),
            capture,
            route_ready,
            known_ids,
            session,
        }
    }

    /// Applies a route the user chose in the workflow. Nothing is sent.
    fn use_route(&mut self, route: &workflow::Route) {
        let before = (
            self.channel,
            self.request_id.clone(),
            self.response_id.clone(),
            self.extended,
            self.source.clone(),
        );
        self.channel = route.channel;
        self.request_id = format!("{:X}", route.master);
        self.response_id = format!("{:X}", route.slave);
        self.extended = route.extended;
        self.source = crate::capture::SOURCE.get().to_string();
        if !self.valid() {
            (
                self.channel,
                self.request_id,
                self.response_id,
                self.extended,
                self.source,
            ) = before;
        }
    }

    /// Whether the explicit route already uses the ECU's configured IDs.
    fn uses_transport(&self, transport: &canexus_project::xcp_ecu::XcpCanTransport) -> bool {
        let parse = |text: &str| u32::from_str_radix(text.trim(), 16).ok();
        parse(&self.request_id) == Some(transport.master_id)
            && parse(&self.response_id) == Some(transport.slave_id)
            && self.extended == transport.extended
    }

    /// Copies only the CAN IDs; the logical project channel is resolved to
    /// hardware by the local channel map, so channel and source stay as set.
    fn apply_transport(&mut self, transport: &canexus_project::xcp_ecu::XcpCanTransport) {
        self.request_id = format!("{:X}", transport.master_id);
        self.response_id = format!("{:X}", transport.slave_id);
        self.extended = transport.extended;
    }

    fn route_controls(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        // Reject an over-budget edit without destroying the previous portable configuration.
        let before = (
            self.channel,
            self.request_id.clone(),
            self.response_id.clone(),
            self.extended,
            self.source.clone(),
        );
        let route_state = match self.route() {
            Ok((_, _, Some(_))) => (StatusKind::Success, "Route explicit"),
            Ok(_) => (StatusKind::Info, "Any source · monitor only"),
            Err(_) if self.request_id.is_empty() && self.response_id.is_empty() => {
                (StatusKind::Neutral, "Not configured")
            }
            Err(_) => (StatusKind::Warning, "Incomplete"),
        };
        // The route is set once per ECU; keep it folded unless it needs input.
        let summary = match self.route() {
            Ok((master, slave, source)) => format!(
                "{} · {master:X} → {slave:X} · {}",
                workflow::can_name(self.channel),
                source.map_or_else(|| "monitor only".to_owned(), |s| format!("source {s}"))
            ),
            Err(_) => route_state.1.to_owned(),
        };
        let header = egui::RichText::new(format!("CAN route · {summary}"))
            .color(route_state.0.foreground(ui.visuals()));
        egui::CollapsingHeader::new(header)
            .id_salt("xcp-can-route")
            .default_open(self.route().is_err())
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    // Desktop channels are shown 1-based (CAN 1 = id 0).
                    let mut shown = self.channel.saturating_add(1);
                    components::numeric_field(
                        ui,
                        "Channel",
                        egui::DragValue::new(&mut shown)
                            .range(1..=crate::send_engine::MAX_DESKTOP_CHANNELS)
                            .prefix("CAN "),
                    );
                    self.channel = shown.saturating_sub(1);
                    components::text_field(
                        ui,
                        "Master CAN ID (hex)",
                        egui::TextEdit::singleline(&mut self.request_id)
                            .char_limit(8)
                            .desired_width(80.0),
                        false,
                    );
                    components::text_field(
                        ui,
                        "Slave CAN ID (hex)",
                        egui::TextEdit::singleline(&mut self.response_id)
                            .char_limit(8)
                            .desired_width(80.0),
                        false,
                    );
                    components::checkbox(ui, &mut self.extended, "Extended ID (29-bit)");
                });
                ui.horizontal_wrapped(|ui| {
                    components::text_field(
                        ui,
                        "Capture source ID (decimal)",
                        egui::TextEdit::singleline(&mut self.source)
                            .char_limit(20)
                            .hint_text("Any (monitor only)")
                            .desired_width(140.0),
                        false,
                    );
                    egui::ComboBox::from_id_salt("xcp-observed-route")
                        .selected_text("Observed routes")
                        .show_ui(ui, |ui| {
                            if ui
                                .add(icon_button(
                                    ToolbarIcon::Reveal,
                                    "Any source (monitor only)",
                                ))
                                .clicked()
                            {
                                self.source.clear();
                            }
                            let mut routes = HashSet::new();
                            for row in snapshot.rows.iter().rev() {
                                let route = (row.id.source.get(), row.channel.get());
                                if routes.insert(route) {
                                    if ui
                                        .button(format!("Source {} · {}", route.0, workflow::can_name(route.1)))
                                        .clicked()
                                    {
                                        self.source = route.0.to_string();
                                        self.channel = route.1;
                                    }
                                    if routes.len() == 32 {
                                        break;
                                    }
                                }
                            }
                            if routes.is_empty() {
                                ui.label("No observed routes on the current page");
                            }
                        });
                    if ui
                        .add(icon_button(ToolbarIcon::Network, "Simulated ECU route"))
                        .on_hover_text(format!(
                            "Virtual CAN {}: master {:X}, slave {:X}, 11-bit. Answered by the simulated demo ECU during a virtual capture.",
                            crate::virtual_xcp::CHANNEL.get() + 1,
                            crate::virtual_xcp::MASTER_ID,
                            crate::virtual_xcp::SLAVE_ID,
                        ))
                        .clicked()
                    {
                        self.channel = crate::virtual_xcp::CHANNEL.get();
                        self.request_id = format!("{:X}", crate::virtual_xcp::MASTER_ID);
                        self.response_id = format!("{:X}", crate::virtual_xcp::SLAVE_ID);
                        self.extended = false;
                        self.source = crate::capture::SOURCE.get().to_string();
                    }
                    if let Err(message) = self.route() {
                        let kind = if self.request_id.is_empty() && self.response_id.is_empty() {
                            StatusKind::Info
                        } else {
                            StatusKind::Warning
                        };
                        components::status(ui, kind, message);
                    }
                });
            });
        if (
            self.channel,
            &self.request_id,
            &self.response_id,
            self.extended,
            &self.source,
        ) != (before.0, &before.1, &before.2, before.3, &before.4)
            && !self.valid()
        {
            (
                self.channel,
                self.request_id,
                self.response_id,
                self.extended,
                self.source,
            ) = before;
            ui.label("Route edit exceeds the portable configuration or input limit.");
        }
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        page: &str,
        snapshot: &Snapshot,
        project: &mut ProjectUi,
        tx: Option<&crate::capture::TxLink>,
    ) {
        self.follow_ecu(project.open_project());
        self.link_before(page);
        if matches!(self.runtime.borrow().tab, Tab::Symbols) {
            use_index(&self.runtime, ui.ctx());
        }
        design_system::native_scope(ui, |ui| self.show_contents(ui, page, snapshot, project, tx));
        self.link_after();
    }

    fn show_contents(
        &mut self,
        ui: &mut egui::Ui,
        page: &str,
        snapshot: &Snapshot,
        project: &mut ProjectUi,
        tx: Option<&crate::capture::TxLink>,
    ) {
        let runtime = Rc::clone(&self.runtime);
        let mut state = runtime.borrow_mut();
        let mut dynamic_active = false;
        // The virtual capture hosts a simulated ECU; nothing leaves the host.
        let simulated = tx.is_some_and(|link| !link.target().is_physical());
        let session = tx
            .map(|link| (link, link.probe_status().1))
            .filter(|(_, status)| status.busy());
        if let Some((_, status)) = &session {
            dynamic_active = status
                .probe
                .is_some_and(|p| matches!(p.mode, crate::send_engine::xcp::Mode::Dynamic(..)));
        }
        // The variable browser shows no session controls: the status bar
        // owns starting and stopping the measurement.
        let session = session.filter(|_| state.tab != Tab::Symbols);
        if state.tab != Tab::Symbols {
            components::toolbar_group(ui, |ui| {
                if let Some((link, status)) = session {
                    components::status_chip(
                        ui,
                        if simulated {
                            StatusKind::Info
                        } else {
                            StatusKind::Warning
                        },
                        ToolbarIcon::Connect,
                        if simulated {
                            "Simulated XCP session active"
                        } else {
                            "Physical XCP session active"
                        },
                    );
                    state.check.toolbar(ui, link, &status);
                } else if state.tab == Tab::Link && simulated {
                    components::status_chip(
                        ui,
                        StatusKind::Info,
                        ToolbarIcon::Network,
                        "Virtual CAN · simulated ECU",
                    );
                } else if state.tab == Tab::Link && tx.is_some() {
                    components::status_chip(
                        ui,
                        StatusKind::Warning,
                        ToolbarIcon::Warning,
                        "Physical CAN",
                    );
                } else if state.simulation.active() {
                    components::status_chip(
                        ui,
                        StatusKind::Success,
                        ToolbarIcon::Gauge,
                        state.simulation.label(),
                    );
                }
            });
            self.context_line(ui, project);
        }
        let adopt = self.link_status(ui, &state);
        if adopt {
            drop(state);
            self.link_adopt();
            state = runtime.borrow_mut();
        }
        if state.tab == Tab::Link {
            let facts = self.workflow_facts(project, snapshot.epoch, tx);
            ui.add_space(4.0);
            if let Some(route) = workflow::show(ui, &facts) {
                self.use_route(&route);
            }
        }
        if state.tab != Tab::Symbols {
            ui.separator();
        }
        if matches!(state.tab, Tab::Setup | Tab::Link) {
            self.ecu_creation_controls(ui, &mut state, project);
        }
        self.poll(&mut state, project);
        // The link check needs the inspected build ID even when no Symbol
        // Explorer of this widget ran the inspection.
        if state.tab == Tab::Link && state.job.is_none() {
            let revision = self
                .current_artifact(project)
                .and_then(|index| project.elf_revision(index));
            if revision.is_some()
                && (state.elf_revision != revision || state.attempted_artifact != self.artifact)
            {
                self.start(&mut state, project, ui.ctx(), explorer::Go::Stay);
            }
        }
        state.check.dynamic.refresh(project, self);
        if state.tab != Tab::Link {
            state.check.clear_confirmation();
        }
        if !matches!(state.tab, Tab::Simulation | Tab::Symbols) {
            self.route_controls(ui, snapshot);
            ui.add_space(components_gap());
        }
        match state.tab {
            Tab::Setup | Tab::Symbols => {
                let height = ui.available_height();
                egui::ScrollArea::vertical()
                    .show(ui, |ui| {
                        state.explorer.viewport = (ui.cursor().top(), height);
                        // Browsing and adding signals stays possible while
                        // DAQ runs: the measurement follows the plots.
                        let locked = dynamic_active && state.tab == Tab::Setup;
                        if locked {
                            ui.label("Stop DAQ and disconnect before changing firmware or symbols. Closing the widget can leave the ECU transmitting.");
                        }
                        ui.add_enabled_ui(!locked, |ui| self.setup(ui, &mut state, project));
                    })
                    .inner
            }
            Tab::Link => {
                let Runtime {
                    check,
                    page: elf_page,
                    ..
                } = &mut *state;
                let firmware = link_check::Firmware {
                    build: elf_page.as_ref().and_then(|elf| elf.build_id.as_deref()),
                    epk: elf_page.as_ref().and_then(|elf| elf.epk.as_ref()),
                };
                if let Some(pid) = egui::ScrollArea::vertical()
                    .id_salt("xcp-link")
                    .show(ui, |ui| {
                        components::section(
                            ui,
                            None,
                            ToolbarIcon::Connect,
                            if simulated {
                                "Simulated ECU · virtual Classic CAN"
                            } else {
                                "Physical ECU · Classic CAN"
                            },
                            None,
                            |ui| check.show(ui, self, snapshot.epoch, tx, firmware, project),
                        )
                    })
                    .inner
                {
                    if let Some(key) = self.link_key(page) {
                        LINKS.with_borrow_mut(|links| links.request_preview(&key, pid));
                    }
                }
            }
            Tab::Packets => self.packets(ui, snapshot),
            Tab::Trend => {
                if let Some(key) = state.link.key.clone().filter(|_| state.link.linked) {
                    let seen = state.link.preview_seen;
                    if let Some((generation, pid)) =
                        LINKS.with_borrow(|links| links.preview(&key, seen))
                    {
                        state.link.preview_seen = generation;
                        state.trend.select_classic_pid(pid);
                    }
                }
                egui::ScrollArea::vertical()
                    .id_salt("xcp-trend")
                    .show(ui, |ui| {
                        components::section(
                            ui,
                            None,
                            ToolbarIcon::Plot,
                            "Passive signal preview",
                            Some((StatusKind::Neutral, "Slave RX only · raw")),
                            |ui| state.trend.show(ui, self, snapshot),
                        )
                    });
            }
            Tab::Simulation => {
                egui::ScrollArea::vertical()
                    .id_salt("xcp-demo")
                    .show(ui, |ui| state.simulation.show(ui));
            }
        }
    }

    fn current_artifact(&self, project: &ProjectUi) -> Option<usize> {
        let opened = project.open_project()?;
        let index = artifact_index(opened, self.artifact.as_deref()?)?;
        project.elf_snapshot_current(index).then_some(index)
    }

    fn poll(&self, state: &mut Runtime, project: &ProjectUi) {
        let revision = self
            .current_artifact(project)
            .and_then(|index| project.elf_revision(index));
        let same_firmware = revision.is_some()
            && state.elf_revision == revision
            && state.elf_generation == project.elf_generation()
            && state.attempted_artifact == self.artifact
            && state.page.as_ref().is_none_or(|page| page.index.current());
        let current = same_firmware && state.symbol_generation == project.symbol_generation();
        if !current {
            let page = state.page.take();
            let had_results = page.is_some();
            let had_job = state.job.take().is_some();
            if had_results || had_job || state.elf_revision.is_some() {
                if same_firmware {
                    state.explorer.refresh(page.as_ref());
                    state.message = None;
                } else {
                    state.explorer.reset_results();
                    state.message = Some(
                        "ELF selection or resource changed. Waiting for current firmware.".into(),
                    );
                }
            }
            state.checked.clear();
            state.elf_revision = None;
            state.attempted_artifact = None;
            state.elf_generation = project.elf_generation();
            state.symbol_generation = project.symbol_generation();
        }
        let Some(job) = state.job.as_ref() else {
            return;
        };
        let result = match job.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("ELF worker stopped unexpectedly".into()),
        };
        let matching = current && Some(&job.artifact) == self.artifact.as_ref();
        state.job = None;
        if !matching {
            state.message = Some("Discarded result for an obsolete ELF selection.".into());
            return;
        }
        match result {
            Ok(mut page) if page.index.current() => {
                state.explorer.accept(&mut page);
                state.checked = page
                    .request
                    .selected
                    .iter()
                    .filter_map(|s| page.facts(s).map(|facts| (s.clone(), facts.clone())))
                    .collect();
                share_index(&page.request.artifact, project, &page.index);
                state.page = Some(page);
                state.message = None;
            }
            Ok(_) => {
                state.page = None;
                state.elf_revision = None;
                state.explorer.reset_results();
                state.message = Some("ELF changed during inspection.".into());
            }
            Err(error) => {
                if state.page.as_ref().is_some_and(|p| !p.index.current()) {
                    state.page = None;
                    state.explorer.reset_results();
                }
                state.message = Some(error);
            }
        }
    }

    fn start(
        &self,
        state: &mut Runtime,
        project: &ProjectUi,
        ctx: &egui::Context,
        go: explorer::Go,
    ) {
        if state.job.is_some() {
            return;
        }
        let Some(revision) = self
            .current_artifact(project)
            .and_then(|index| project.elf_revision(index))
        else {
            return;
        };
        if state.search.len() > MAX_SEARCH_BYTES {
            state.message = Some("Search exceeds 512 UTF-8 bytes".into());
            return;
        }
        let generation = project.elf_generation();
        let generation_symbols = project.symbol_generation();
        let objects = project.symbol_catalog();
        let shared = self
            .artifact
            .as_deref()
            .and_then(|artifact| shared_index(artifact, project));
        let Some((project, artifact)) = project.open_project().zip(self.artifact.clone()) else {
            return;
        };
        // Before the list decides where it goes: a refused request is repeated.
        let permit = match WorkerPermit::acquire() {
            Ok(permit) => permit,
            Err(message) => {
                state.message = Some(message);
                // The first request of a firmware is repeated in every frame.
                ctx.request_repaint_after(Duration::from_millis(30));
                return;
            }
        };
        let (offset, around) = state
            .explorer
            .request(state.page.as_ref(), &state.search, go);
        let request = Request {
            artifact,
            filter: state.search.clone(),
            view: state.explorer.view.clone(),
            offset,
            limit: symbol_index::WINDOW,
            around,
            selected: self.selected.clone(),
        };
        let cache = state
            .page
            .as_ref()
            .filter(|p| {
                p.request.artifact == request.artifact
                    && state.elf_generation == generation
                    && state.elf_revision == Some(revision)
                    && p.index.current()
                    && state.symbol_generation == generation_symbols
            })
            .map(|p| p.index.clone())
            .or(shared);
        let project = cache.is_none().then(|| {
            let mut snapshot = project.clone();
            if let Some(objects) = objects {
                snapshot.objects.clone_from(objects)
            }
            snapshot
        });
        // Validation also uses an index, even if the browser is not visible.
        INDEX_USERS.with_borrow_mut(|users| {
            let weak = Rc::downgrade(&self.runtime);
            users.retain(|entry| entry.strong_count() > 0);
            if !users.iter().any(|entry| entry.ptr_eq(&weak)) {
                users.push(weak);
            }
        });
        state.last_index_use = Some(Instant::now());
        ctx.request_repaint_after(INDEX_IDLE);
        match Job::start(project, request, ctx.clone(), cache, permit) {
            Ok(job) => {
                if state.elf_generation != generation || state.elf_revision != Some(revision) {
                    state.page = None;
                }
                state.elf_generation = generation;
                state.elf_revision = Some(revision);
                state.attempted_artifact.clone_from(&self.artifact);
                state.symbol_generation = generation_symbols;
                state.job = Some(job);
                state.message = None;
            }
            Err(message) => state.message = Some(message),
        }
    }

    /// Project configuration only; the physical route remains independently authorized.
    fn ecu_creation_controls(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut Runtime,
        project: &mut ProjectUi,
    ) {
        if let Some(opened) = project.open_project() {
            ui.horizontal_wrapped(|ui| {
                if components::button(
                    ui,
                    ButtonKind::Secondary,
                    "Add ECU…",
                    !project.workspace_busy() && state.ecu_create.is_none(),
                )
                .clicked()
                {
                    state.ecu_create = Some(ecu_create::Draft::new(opened));
                }
                let pending = project.symbol_catalog().map_or(0, |catalog| {
                    catalog
                        .files()
                        .keys()
                        .filter(|id| {
                            id.0 == canexus_project::discovery::Kind::Ecus
                                && !opened.objects.files().contains_key(*id)
                        })
                        .count()
                });
                if pending > 0 {
                    components::status(
                        ui,
                        StatusKind::Info,
                        &format!("{pending} new ECU draft(s) — Save Project to publish"),
                    );
                }
            });
            if state.tab == Tab::Link {
                self.context_controls(ui, opened);
                if let Some(ContextMode::Explicit(ecu)) = self.context() {
                    if let Some(transport) = ecu_transport(opened, &ecu) {
                        if !self.uses_transport(&transport) {
                            let ids = format!(
                                "master {:X} / slave {:X}{}",
                                transport.master_id,
                                transport.slave_id,
                                if transport.extended { " (29-bit)" } else { "" }
                            );
                            ui.horizontal_wrapped(|ui| {
                                if components::button(
                                    ui,
                                    ButtonKind::Secondary,
                                    "Use ECU route",
                                    true,
                                )
                                .on_hover_text(format!(
                                    "{ecu} is configured with {ids}. Copy these CAN IDs into the route; channel and capture source stay unchanged."
                                ))
                                .clicked()
                                {
                                    self.apply_transport(&transport);
                                }
                                ui.weak(format!("{ecu}: {ids}"));
                            });
                        }
                    }
                }
            }
        }
        if state
            .ecu_create
            .as_mut()
            .is_some_and(|draft| draft.show(ui, project))
        {
            state.ecu_create = None;
        }
    }

    /// ECU context selector. Changing it affects only new bindings and the
    /// ECU column presentation; existing bindings keep their ECU.
    fn context_controls(&mut self, ui: &mut egui::Ui, opened: &LoadedProject) {
        let known = project_ecus(Some(opened));
        let current = self.context().unwrap_or_default();
        let label = match &current {
            ContextMode::Inherited => "Inherit page default".to_owned(),
            ContextMode::Explicit(ecu) => ecu.clone(),
            ContextMode::Multiple(ecus) => format!("{} ECUs", ecus.len()),
        };
        let mut next = current.clone();
        ui.horizontal_wrapped(|ui| {
            ui.label("ECU context").on_hover_text(
                "Logical project ECU for new measurements. Existing measurements keep their ECU; the live session uses the CAN route.",
            );
            egui::ComboBox::from_id_salt("xcp-ecu-context")
                .selected_text(label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut next, ContextMode::Inherited, "Inherit page default");
                    for ecu in &known {
                        ui.selectable_value(&mut next, ContextMode::Explicit(ecu.clone()), ecu);
                    }
                    if known.len() > 1 {
                        let all: std::collections::BTreeSet<_> = known
                            .iter()
                            .take(xcp_context::MAX_CONTEXT_ECUS)
                            .cloned()
                            .collect();
                        let multiple = matches!(next, ContextMode::Multiple(_));
                        if ui.selectable_label(multiple, "Multiple ECUs").clicked() && !multiple {
                            next = ContextMode::Multiple(all);
                        }
                    }
                });
            if let ContextMode::Multiple(ecus) = &mut next {
                for ecu in &known {
                    let mut on = ecus.contains(ecu);
                    if ui.checkbox(&mut on, ecu).changed() {
                        if on && ecus.len() < xcp_context::MAX_CONTEXT_ECUS {
                            ecus.insert(ecu.clone());
                        } else if !on && ecus.len() > 1 {
                            ecus.remove(ecu);
                        }
                    }
                }
            }
            let unknown = xcp_context::unknown_context_ecus(&current, &known);
            if !unknown.is_empty() {
                components::status(
                    ui,
                    StatusKind::Warning,
                    &format!("Not defined in project: {}", unknown.join(", ")),
                );
            }
            match self.effective_context() {
                Effective::Unassigned => {}
                Effective::Multiple(_) => {
                    ui.small("New measurements need an explicit ECU; existing ones keep theirs.");
                }
                Effective::Single { .. } => {}
            }
        });
        if next != current {
            let old = (
                self.context_mode,
                self.context_ecu.clone(),
                self.context_ecus.clone(),
            );
            self.set_context(next);
            if !self.valid() {
                (self.context_mode, self.context_ecu, self.context_ecus) = old;
            }
        }
    }

    /// One compact line choosing the ECU whose variables are browsed: its
    /// firmware and route come from the ECU setup, not from this page.
    fn ecu_picker(
        &mut self,
        ui: &mut egui::Ui,
        state: &mut Runtime,
        project: &mut ProjectUi,
        ecus: &[canexus_project::xcp_ecu::EcuDefinition],
    ) -> (bool, Option<FileRevision>) {
        let selected = match self.effective_context() {
            Effective::Single { ecu, .. } => ecus.iter().position(|e| e.id == ecu),
            _ => None,
        }
        .filter(|&index| ecus[index].elf == self.artifact);
        let label = |ecu: &canexus_project::xcp_ecu::EcuDefinition| {
            ecu.name.clone().unwrap_or_else(|| ecu.id.clone())
        };
        let mut chosen = selected;
        ui.horizontal(|ui| {
            ui.label("ECU");
            egui::ComboBox::from_id_salt("xcp-symbol-ecu")
                .selected_text(
                    chosen.map_or_else(|| "Choose an ECU".to_owned(), |i| label(&ecus[i])),
                )
                .show_ui(ui, |ui| {
                    for (index, ecu) in ecus.iter().enumerate() {
                        ui.selectable_value(&mut chosen, Some(index), label(ecu));
                    }
                });
            if let Some(index) = chosen {
                let elf = ecus[index].elf.as_deref().unwrap_or_default();
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(elf.rsplit(['/', '\\']).next().unwrap_or(elf))
                            .small()
                            .color(ui.visuals().weak_text_color()),
                    )
                    .truncate(),
                )
                .on_hover_text(format!("Firmware {elf} · change it in the ECU setup"));
            }
        });
        if chosen.is_none() && ecus.len() == 1 {
            chosen = Some(0);
        }
        if chosen != selected {
            if let Some(index) = chosen {
                let old = (
                    self.artifact.clone(),
                    self.context_mode,
                    self.context_ecu.clone(),
                    self.context_ecus.clone(),
                );
                self.artifact.clone_from(&ecus[index].elf);
                self.set_context(ContextMode::Explicit(ecus[index].id.clone()));
                if !self.valid() {
                    (
                        self.artifact,
                        self.context_mode,
                        self.context_ecu,
                        self.context_ecus,
                    ) = old;
                    state.message = Some("Project widget configuration limit reached.".into());
                } else if self.artifact != old.0 {
                    state.page = None;
                    state.job = None;
                    state.checked.clear();
                    state.explorer.reset_results();
                    state.message = None;
                }
            }
        }
        let revision = self
            .current_artifact(project)
            .and_then(|index| project.elf_revision(index));
        if self.artifact.is_some() && revision.is_none() {
            components::status(
                ui,
                StatusKind::Warning,
                "Firmware unavailable or changed. Reload the project or fix the ECU setup.",
            );
        }
        (revision.is_some(), revision)
    }

    fn setup(&mut self, ui: &mut egui::Ui, state: &mut Runtime, project: &mut ProjectUi) {
        if project.open_project().is_none() {
            components::empty_state_with_icon(
                ui,
                ToolbarIcon::OpenProject,
                "No project open",
                "Open a project containing an ELF resource to select measurement symbols.",
            );
            return;
        }
        let device = state.tab == Tab::Setup;
        let ecus: Vec<_> = project
            .open_project()
            .map(|opened| {
                canexus_project::xcp_ecu::ecu_definitions(&opened.objects)
                    .into_iter()
                    .filter_map(Result::ok)
                    .filter(|ecu| ecu.elf.is_some())
                    .collect()
            })
            .unwrap_or_default();
        let (current, revision) = if !device && !ecus.is_empty() {
            self.ecu_picker(ui, state, project, &ecus)
        } else {
            components::section(
                ui,
                device.then_some(1),
                ToolbarIcon::Plugin,
                if device {
                    "Device and firmware"
                } else {
                    "Firmware"
                },
                None,
                |ui| {
                    let Some(opened) = project.open_project() else {
                        return (false, None);
                    };
                    if state.tab == Tab::Setup {
                        self.context_controls(ui, opened);
                        let old_channel = self.logical_channel.clone();
                        ui.horizontal_wrapped(|ui| {
                        ui.label("Project logical channel").on_hover_text(
                            "Portable draft reference. The observed route is not a verified mapping.",
                        );
                        egui::ComboBox::from_id_salt("xcp-logical-channel")
                            .selected_text(
                                self.logical_channel.as_deref().unwrap_or("Not assigned"),
                            )
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.logical_channel,
                                    None,
                                    "Not assigned",
                                );
                                for name in opened.definition.channels.keys() {
                                    ui.selectable_value(
                                        &mut self.logical_channel,
                                        Some(name.clone()),
                                        name,
                                    );
                                }
                            });
                        if self
                            .logical_channel
                            .as_ref()
                            .is_some_and(|name| !opened.definition.channels.contains_key(name))
                        {
                            ui.label("Saved logical channel is missing");
                        }
                    });
                        if old_channel != self.logical_channel && !self.valid() {
                            self.logical_channel = old_channel;
                            state.message = Some(
                                "Logical channel exceeds the portable configuration limit.".into(),
                            );
                        }
                    }
                    let has_elf = opened
                        .resources
                        .iter()
                        .any(|resource| resource.kind == ResourceKind::Elf);
                    if !has_elf {
                        components::note(ui, "Add a firmware ELF with DWARF debug information to the project resources and reload the project. Packet monitor works without an ELF.");
                    }
                    let before = self.artifact.clone();
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("Firmware");
                        egui::ComboBox::from_id_salt("xcp-elf")
                            .selected_text(
                                self.artifact.as_deref().unwrap_or("Select a project ELF"),
                            )
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.artifact,
                                    None,
                                    "Select a project ELF",
                                );
                                for resource in &opened.resources {
                                    if resource.kind == ResourceKind::Elf {
                                        ui.selectable_value(
                                            &mut self.artifact,
                                            Some(resource.expression.clone()),
                                            format!(
                                                "{} ({:?})",
                                                resource.expression, resource.status
                                            ),
                                        );
                                    }
                                }
                            });
                        let mut auto_reload = project.auto_reload_elf();
                        if ui
                            .checkbox(&mut auto_reload, "Auto-reload")
                            .on_hover_text(
                                "Reload the ELF automatically when the file changes on disk",
                            )
                            .changed()
                        {
                            project.set_auto_reload_elf(auto_reload);
                        }
                    });
                    if before != self.artifact {
                        if !self.valid() {
                            self.artifact = before;
                            state.message =
                                Some("Project widget configuration limit reached.".into());
                        } else {
                            state.page = None;
                            state.job = None;
                            state.checked.clear();
                            state.explorer.reset_results();
                            state.message = None;
                        }
                    }
                    let revision = self
                        .current_artifact(project)
                        .and_then(|index| project.elf_revision(index));
                    let current = revision.is_some();
                    if has_elf && self.artifact.is_some() && !current {
                        components::status(ui, StatusKind::Warning, "ELF unavailable, ambiguous or changed. Reload the project or select a present resource.");
                    }

                    (current, revision)
                },
            )
        };
        if state.tab != Tab::Setup
            && current
            && (state.elf_revision != revision || state.attempted_artifact != self.artifact)
        {
            self.start(state, project, ui.ctx(), explorer::Go::Stay);
        }
        // The DAQ Configuration tool widget relies on a linked Symbol Explorer
        // widget instead of embedding a second browser.
        if state.tab != Tab::Setup {
            let widget = ui.max_rect();
            if ui.rect_contains_pointer(widget)
                && ui.input_mut(|i| i.consume_shortcut(&explorer::RAIL_SHORTCUT))
            {
                state.rail.toggle();
            }
            let expanded = state.tab == Tab::Setup && !state.rail.collapsed();
            let region = ui
                .scope(|ui| self.browser(ui, state, project, current))
                .response
                .rect;
            if expanded
                && ui.input(|i| {
                    i.pointer.any_click()
                        && i.pointer
                            .interact_pos()
                            .is_some_and(|pos| widget.contains(pos) && !region.contains(pos))
                })
            {
                state.rail.click_outside();
            }
        }
        if project.open_project().is_none() || state.tab != Tab::Setup {
            return;
        }
        ui.add_space(components_gap());
        let mut shared: Option<DraftFacts> = None;
        components::card_columns(ui, 2, 460.0, |ui, card| {
            if card == 0 {
                let draft_state = if self.selected.is_empty() {
                    (StatusKind::Neutral, "Empty")
                } else {
                    (StatusKind::Neutral, "Draft")
                };
                shared = Some(components::section(
                    ui,
                    Some(2),
                    ToolbarIcon::Table,
                    "Measurement draft",
                    Some(draft_state),
                    |ui| {
                        let old_assumptions = (
                            self.event.clone(),
                            self.list.clone(),
                            self.prescaler,
                            self.max_dto,
                            self.timestamp_bytes,
                        );
                        ui.horizontal_wrapped(|ui| {
                            let event = ui.label("Event channel").on_hover_text(
                                "Event and list IDs are explicit ECU facts; no event period or address mapping is inferred from ELF.",
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut self.event)
                                    .char_limit(5)
                                    .desired_width(84.0)
                                    .hint_text("Unknown"),
                            )
                            .labelled_by(event.id);
                            let list = ui.label("DAQ list");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.list)
                                    .char_limit(5)
                                    .desired_width(84.0)
                                    .hint_text("Unknown"),
                            )
                            .labelled_by(list.id);
                            let prescaler = ui.label("Prescaler");
                            ui.add(egui::DragValue::new(&mut self.prescaler).range(1..=255))
                                .labelled_by(prescaler.id);
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Assumed MAX_DTO").on_hover_text(
                                "Packing preview: absolute PID, 1-byte header, packed scalar entries, no splitting. Assumptions only, not negotiated capabilities.",
                            );
                            egui::ComboBox::from_id_salt("xcp-max-dto")
                                .selected_text(if self.max_dto == 8 {
                                    "8 B (Classic / FD)".into()
                                } else {
                                    format!("{} B (FD)", self.max_dto)
                                })
                                .show_ui(ui, |ui| {
                                    for size in DTO_SIZES {
                                        ui.selectable_value(
                                            &mut self.max_dto,
                                            size,
                                            format!("{size} B"),
                                        );
                                    }
                                });
                            ui.label("First ODT timestamp");
                            egui::ComboBox::from_id_salt("xcp-timestamp")
                                .selected_text(format!("{} B", self.timestamp_bytes))
                                .show_ui(ui, |ui| {
                                    for size in [0, 1, 2, 4] {
                                        ui.selectable_value(
                                            &mut self.timestamp_bytes,
                                            size,
                                            format!("{size} B"),
                                        );
                                    }
                                });
                        });
                        if (
                            &self.event,
                            &self.list,
                            self.prescaler,
                            self.max_dto,
                            self.timestamp_bytes,
                        ) != (
                            &old_assumptions.0,
                            &old_assumptions.1,
                            old_assumptions.2,
                            old_assumptions.3,
                            old_assumptions.4,
                        ) && !self.valid()
                        {
                            (
                                self.event,
                                self.list,
                                self.prescaler,
                                self.max_dto,
                                self.timestamp_bytes,
                            ) = old_assumptions;
                            ui.label(
                                "Draft edit exceeds the portable configuration or input limit.",
                            );
                        }
                        let facts: Vec<_> = self
                            .selected
                            .iter()
                            .map(|selection| {
                                state
                                    .page
                                    .as_ref()
                                    .and_then(|page| page.facts(selection))
                                    .or_else(|| {
                                        state
                                            .checked
                                            .iter()
                                            .find(|(s, _)| s == selection)
                                            .map(|(_, facts)| facts)
                                    })
                            })
                            .collect();
                        let widths: Option<Vec<_>> = facts
                            .iter()
                            .map(|fact| {
                                fact.and_then(|result| result.as_ref().ok())
                                    .map(|fact| fact.bytes)
                            })
                            .collect();
                        let plan = widths
                            .as_ref()
                            .map(|widths| pack(widths, self.max_dto, self.timestamp_bytes));
                        let mut selected_action = None;
                        ui.horizontal_wrapped(|ui| {
                            ui.label(format!("{} measurements", self.selected.len()));
                            if ui
                                .add_enabled(
                                    current && state.job.is_none() && !self.selected.is_empty(),
                                    icon_button(ToolbarIcon::Apply, "Validate selection"),
                                )
                                .clicked()
                            {
                                selected_action = Some(Edit::Validate);
                            }
                            if let Some(index) =
                                state.focus.filter(|&index| index < self.selected.len())
                            {
                                if ui
                                    .add_enabled(
                                        index > 0,
                                        icon_button(ToolbarIcon::ArrowUp, "Move up"),
                                    )
                                    .clicked()
                                {
                                    selected_action = Some(Edit::Move(index, index - 1));
                                }
                                if ui
                                    .add_enabled(
                                        index + 1 < self.selected.len(),
                                        icon_button(ToolbarIcon::ArrowDown, "Move down"),
                                    )
                                    .clicked()
                                {
                                    selected_action = Some(Edit::Move(index, index + 1));
                                }
                                if ui
                                    .add(icon_button(ToolbarIcon::Delete, "Remove selected"))
                                    .clicked()
                                {
                                    selected_action = Some(Edit::Remove(index));
                                }
                            }
                        });
                        if self.selected.is_empty() {
                            components::empty_state_with_icon(
                                ui,
                                ToolbarIcon::Add,
                                "No measurements yet",
                                "Add static scalar symbols from a Symbol Explorer widget on this page (Widgets > XCP). No target access occurs."
                            );
                        } else {
                            egui::ScrollArea::both()
                                .id_salt("xcp-selected")
                                .max_height(220.0)
                                .show(ui, |ui| {
                                    components::table(ui, "xcp-draft-grid", true, |ui| {
                                        let effective = self.effective_context();
                                        let known = project_ecus(project.open_project());
                                        for heading in [
                                            "Measurement",
                                            "ECU",
                                            "Compilation unit",
                                            "ELF facts",
                                            "ODT",
                                            "Offset",
                                        ] {
                                            components::table_header(ui, heading);
                                        }
                                        ui.end_row();
                                        for (index, selection) in self.selected.iter().enumerate() {
                                            ui.push_id(index, |ui| {
                                                if ui
                                                    .selectable_label(
                                                        state.focus == Some(index),
                                                        selection.label(),
                                                    )
                                                    .clicked()
                                                {
                                                    state.focus = Some(index);
                                                }
                                                ui.label(binding_ecu_label(
                                                    selection, &effective, &known,
                                                ));
                                                ui.label(
                                                    selection.unit.as_deref().unwrap_or_default(),
                                                );
                                                match facts[index] {
                                                    Some(Ok(fact)) => ui.label(fact.layout_label()),
                                                    Some(Err(error)) => ui.label(error),
                                                    None => ui.label("Not validated / stale"),
                                                };
                                                let placement = plan
                                                    .as_ref()
                                                    .and_then(|plan| plan.as_ref().ok())
                                                    .and_then(|plan| plan.get(index));
                                                ui.label(placement.map_or_else(
                                                    || "—".into(),
                                                    |entry| entry.odt.to_string(),
                                                ));
                                                ui.label(placement.map_or_else(
                                                    || "—".into(),
                                                    |entry| entry.offset.to_string(),
                                                ));
                                            });
                                            ui.end_row();
                                        }
                                    });
                                });
                        }
                        match &plan {
                            Some(Ok(entries)) if !entries.is_empty() => {
                                let odts = entries.last().map_or(0, |entry| entry.odt + 1);
                                let bytes: usize =
                                    widths.as_ref().map_or(0, |widths| widths.iter().sum());
                                ui.label(format!("Estimated: {odts} ODTs · {bytes} signal bytes per acquisition cycle (excludes PID, clock and CAN padding)."));
                            }
                            Some(Err(error)) => {
                                ui.label(*error);
                            }
                            _ => {}
                        }
                        match selected_action {
                            Some(Edit::Validate) => {
                                self.start(state, project, ui.ctx(), explorer::Go::Stay)
                            }
                            Some(Edit::Move(from, to)) => {
                                self.selected.swap(from, to);
                                state.focus = Some(to);
                            }
                            Some(Edit::Remove(index)) => {
                                self.selected.remove(index);
                                state.focus = None;
                            }
                            None => {}
                        }
                        (widths, plan)
                    },
                ));
                return;
            }
            let Some((widths, plan)) = shared.as_ref() else {
                return;
            };
            let (widths, plan) = (widths.clone(), plan.clone());
            components::section(
                ui,
                Some(3),
                ToolbarIcon::Apply,
                "Offline draft check",
                None,
                |ui| {
                    let Some(opened) = project.open_project() else {
                        return;
                    };
                    let route = self.route().is_ok_and(|(_, _, source)| source.is_some());
                    let logical_channel = self
                        .logical_channel
                        .as_ref()
                        .is_some_and(|name| opened.definition.channels.contains_key(name));
                    let next = if !logical_channel {
                        Some("Select a project logical channel under Device and firmware.")
                    } else if !current {
                        Some("Select an available firmware ELF.")
                    } else if self.selected.is_empty() {
                        Some("Inspect the ELF and add at least one measurement.")
                    } else if widths.is_none() {
                        Some("Validate selection and resolve any errors in the ELF facts column.")
                    } else if let Some(Err(message)) = &plan {
                        Some(*message)
                    } else if self.event.parse::<u16>().is_err() {
                        Some("Enter the ECU event channel as a decimal number from 0 to 65535.")
                    } else if self.list.parse::<u16>().is_err() {
                        Some("Enter the DAQ list as a decimal number from 0 to 65535.")
                    } else if !route {
                        Some("Choose an observed source and enter distinct master and slave IDs.")
                    } else {
                        None
                    };
                    if let Some(step) = next {
                        components::status_with_icon(
                            ui,
                            StatusKind::Info,
                            ToolbarIcon::Newer,
                            &format!("Next: {step}"),
                        );
                    } else {
                        components::status(
                            ui,
                            StatusKind::Success,
                            "Offline inputs complete. ECU compatibility remains unverified.",
                        );
                    }
                    let item = |ok: bool| {
                        if ok {
                            StatusKind::Success
                        } else {
                            StatusKind::Warning
                        }
                    };
                    components::check_item(
                        ui,
                        item(logical_channel),
                        "Project channel",
                        if logical_channel {
                            "selected · runtime mapping not verified"
                        } else {
                            "not assigned or missing"
                        },
                    );
                    components::check_item(
                        ui,
                        item(current),
                        "Firmware",
                        if current {
                            "ELF available · identity unverified"
                        } else {
                            "no available ELF selected"
                        },
                    );
                    let measured = widths.is_some() && !self.selected.is_empty();
                    components::check_item(
                        ui,
                        item(measured),
                        "Measurements",
                        if measured {
                            "validated against the ELF"
                        } else {
                            "none added or not validated"
                        },
                    );
                    let target =
                        self.event.parse::<u16>().is_ok() && self.list.parse::<u16>().is_ok();
                    components::check_item(
                        ui,
                        item(route),
                        "CAN route",
                        if route {
                            "explicit capture source, channel and IDs"
                        } else {
                            "incomplete · select exact source and IDs"
                        },
                    );
                    components::check_item(
                        ui,
                        item(target),
                        "List / event",
                        if target {
                            "entered · ECU support unknown"
                        } else {
                            "not specified"
                        },
                    );
                    hint(ui, "The offline draft does not configure the ECU: connect and start DAQ in the XCP Session Manager. \
                        Save Project stores the portable draft only; capture source IDs, target addresses, permissions and values are never saved.");
                },
            );
        });
    }
    fn packets(&self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        let route = self.route();
        let summary = match (&route, snapshot.receiver_loss) {
            (Err(_), _) => (StatusKind::Neutral, "Route incomplete"),
            (Ok(_), 0) => (StatusKind::Success, "No capture loss"),
            (Ok(_), _) => (StatusKind::Warning, "Capture loss"),
        };
        components::section(
            ui,
            None,
            ToolbarIcon::Columns,
            "Passive CAN / CAN FD packet monitor",
            Some(summary),
            |ui| {
                hint(ui, "Current raw CAN page only. No connection or calibration commands are sent. DTO candidates are not decoded.");
                if route.is_ok() {
                    components::property_rows(
                        ui,
                        &[
                            ("Capture generation", snapshot.epoch.to_string()),
                            ("Receiver loss", snapshot.receiver_loss.to_string()),
                            ("Page", format!("{} frames", snapshot.rows.len())),
                        ],
                    );
                }
                if snapshot.receiver_loss != 0 {
                    components::status(
                        ui,
                        StatusKind::Warning,
                        "Capture loss present: this packet view cannot prove complete ECU state.",
                    );
                }
            },
        );
        let Ok((request, response, source)) = route else {
            return;
        };
        ui.add_space(components_gap());
        let mut scan = PacketScan::default();
        let matching: Vec<_> = snapshot
            .rows
            .iter()
            .rev()
            .filter(|event| {
                let id = event.value.id();
                scan.accepts(
                    event.channel.get() == self.channel
                        && source.is_none_or(|source| event.id.source.get() == source),
                    id.is_extended() == self.extended,
                    id.raw() == request || id.raw() == response,
                )
            })
            .take(128)
            .collect();
        if matching.is_empty() {
            components::empty_state_with_icon(
                ui,
                ToolbarIcon::Columns,
                "No packets",
                scan.empty_hint(),
            );
            return;
        }
        ui.small(format!("{} matching packets (latest first, max 128). Raw timestamps are source-local; no clock synchronization claimed.", matching.len()));
        let height = components::table_row_content_height(ui);
        egui::ScrollArea::horizontal()
            .id_salt("xcp-packet-columns")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (width, heading) in PACKET_COLUMNS {
                        packet_cell(ui, width, height, heading.to_owned());
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("xcp-packet-rows")
                    .auto_shrink([false, false])
                    .show_rows(ui, height, matching.len(), |ui, visible| {
                        for event in &matching[visible] {
                            let master = event.value.id().raw() == request;
                            let packet = if event.value.flags().remote {
                                "Remote frame (not XCP)"
                            } else {
                                packet_label(master, event.value.data().first().copied())
                            };
                            let values = [
                                format!("{} / {}", event.id.source.get(), event.id.sequence),
                                event.channel.get().to_string(),
                                event.timestamp.ticks.to_string(),
                                format!("{:?}", event.timestamp.quality),
                                format!(
                                    "{} {:?}",
                                    if master { "Master" } else { "Slave" },
                                    event.direction
                                ),
                                format!(
                                    "{:X} {:?}",
                                    event.value.id().raw(),
                                    event.value.flags().format
                                ),
                                packet.to_owned(),
                                crate::diagnostics::hex(event.value.data()),
                            ];
                            ui.horizontal(|ui| {
                                for ((width, _), value) in PACKET_COLUMNS.iter().zip(values) {
                                    packet_cell(ui, *width, height, value);
                                }
                            });
                        }
                    });
            });
    }
}

enum Edit {
    Validate,
    Move(usize, usize),
    Remove(usize),
}

const PACKET_COLUMNS: [(f32, &str); 8] = [
    (148.0, "Source / sequence"),
    (84.0, "Channel"),
    (152.0, "Raw ticks"),
    (144.0, "Clock quality"),
    (144.0, "Route / direction"),
    (160.0, "CAN ID / format"),
    (220.0, "Packet candidate"),
    (320.0, "Data"),
];

fn packet_cell(ui: &mut egui::Ui, width: f32, height: f32, text: String) {
    ui.add_sized([width, height], egui::Label::new(&text).truncate())
        .on_hover_text(text);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Placement {
    odt: usize,
    /// Byte offset in logical DTO, including PID and optional timestamp.
    offset: usize,
}

/// Hypothetical dense packing only. No ECU capability or predefined layout
/// is implied, and scalar values are never split between ODTs.
fn pack(widths: &[usize], max_dto: u8, timestamp: u8) -> Result<Vec<Placement>, &'static str> {
    if !DTO_SIZES.contains(&max_dto) || !matches!(timestamp, 0 | 1 | 2 | 4) {
        return Err("Unsupported preview payload assumptions");
    }
    let capacity = usize::from(max_dto);
    let mut odt = 0;
    let mut offset = 1 + usize::from(timestamp);
    let mut entries = Vec::with_capacity(widths.len());
    for &width in widths {
        if !matches!(width, 1 | 2 | 4 | 8) || width + 1 > capacity {
            return Err(
                "A scalar does not fit in one DTO. Select a larger assumed MAX_DTO or remove it.",
            );
        }
        if offset + width > capacity {
            if entries.is_empty() {
                return Err("First measurement does not fit beside the timestamp. Reorder the draft or change the preview assumptions.");
            }
            odt += 1;
            offset = 1;
        }
        entries.push(Placement { odt, offset });
        offset += width;
    }
    Ok(entries)
}

fn packet_label(master: bool, pid: Option<u8>) -> &'static str {
    match (master, pid) {
        (_, None) => "Empty (not XCP)",
        (true, Some(0xff)) => "CONNECT candidate",
        (true, Some(0xfe)) => "DISCONNECT candidate",
        (true, Some(0xda)) => "GET_DAQ_PROCESSOR_INFO",
        (true, Some(0xd9)) => "GET_DAQ_RESOLUTION_INFO",
        (true, Some(0xdf)) => "GET_DAQ_LIST_MODE",
        (true, Some(0xde)) => "START_STOP_DAQ_LIST",
        (true, Some(_)) => "Command candidate",
        (false, Some(0xff)) => "Positive CTO candidate",
        (false, Some(0xfe)) => "Error CTO candidate",
        (false, Some(0xfd)) => "Event packet candidate",
        (false, Some(0xfc)) => "Service packet candidate",
        (false, Some(_)) => "DTO candidate (layout unknown)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::xcp_fixture as fixture;

    #[test]
    fn ecu_route_copies_only_can_ids_from_the_ecu_transport() {
        let transport = canexus_project::xcp_ecu::XcpCanTransport {
            channel: "can1".into(),
            master_id: 0x7fd,
            slave_id: 0x7fe,
            extended: false,
            timeout_ms: 250,
        };
        let mut view = XcpView {
            channel: 3,
            request_id: "7F0".into(),
            response_id: "7F1".into(),
            source: "17".into(),
            ..XcpView::default()
        };
        assert!(!view.uses_transport(&transport));
        view.apply_transport(&transport);
        assert!(view.uses_transport(&transport));
        assert_eq!(
            (view.request_id.as_str(), view.response_id.as_str()),
            ("7FD", "7FE")
        );
        // Hardware channel and capture source remain operator choices.
        assert_eq!((view.channel, view.source.as_str()), (3, "17"));
        assert!(view.valid());
        view.extended = true;
        assert!(!view.uses_transport(&transport));
    }

    #[test]
    fn manager_repairs_only_confirmed_alias_and_rejects_ambiguous_targets() {
        use std::{
            fs,
            time::{Duration, Instant},
        };
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let manifest = base.join("canexus.toml");
        fs::write(&manifest, "schema_version=1\n[project]\nname='Motor'").unwrap();
        fs::write(base.join("motor.elf"), fixture::dwarf_fixture(0x2000)).unwrap();
        for (root, content) in [
            ("ecus", "elf='motor.elf'"),
            (
                "symbols",
                "ecu='motor'\n[aliases]\nrpm='missing' # retained",
            ),
            ("measurements", "ecu='motor'\n[signals]\n'alias:rpm'=true"),
        ] {
            let path = base.join("canexus").join(root);
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("motor.toml"),
                format!("schema_version=1\nid='motor'\n{content}\n"),
            )
            .unwrap();
        }
        let mut ui = ProjectUi::with_store_path(None);
        ui.request_open(&manifest.display().to_string());
        let wait = |ui: &mut ProjectUi| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while ui.is_loading() {
                ui.poll();
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
        };
        wait(&mut ui);
        let request = Request {
            artifact: "motor.elf".into(),
            filter: "speed".into(),
            view: Default::default(),
            offset: 0,
            limit: symbol_index::WINDOW,
            around: None,
            selected: vec![],
        };
        let page = inspect(ui.open_project().unwrap(), request.clone()).unwrap();
        let index = &page.index;
        let binding = &index.owners.bindings[0];
        assert_eq!(binding.uses.len(), 1);
        assert!(binding.status(index).is_err());
        let row = |name: &str| index.row(index.find(name)[0]).unwrap();
        assert!(binding.proposed(&ui, index, &row("duplicate")).is_err());
        let proposed = binding.proposed(&ui, index, &row("motor.speed")).unwrap();
        assert!(!ui.configuration_dirty());
        let owner = base.join("canexus/symbols/motor.toml");
        let consumer = base.join("canexus/measurements/motor.toml");
        let original = fs::read(&consumer).unwrap();
        ui.stage_symbol_edit(binding.owner.clone(), proposed)
            .unwrap();
        assert!(fs::read_to_string(&owner).unwrap().contains("missing"));
        let view = XcpView {
            artifact: Some(request.artifact.clone()),
            ..Default::default()
        };
        let mut state = Runtime {
            elf_generation: ui.elf_generation(),
            elf_revision: ui.elf_revision(0),
            attempted_artifact: Some(request.artifact.clone()),
            symbol_generation: ui.symbol_generation(),
            page: Some(page),
            ..Default::default()
        };
        ui.request_project_save(None).unwrap();
        wait(&mut ui);
        view.poll(&mut state, &ui);
        assert!(state.page.is_none());
        assert!(state.message.is_none(), "{:?}", state.message);
        assert_eq!(fs::read(consumer).unwrap(), original);
        assert!(fs::read_to_string(owner).unwrap().contains("# retained"));
        let loaded = canexus_project::load(&manifest).unwrap();
        let updated = inspect(&loaded, request).unwrap();
        assert_eq!(updated.index.owners.bindings[0].path, "motor.speed");
        updated.index.owners.bindings[0]
            .status(&updated.index)
            .unwrap();
        state.page = Some(updated);
        state.elf_generation = state.elf_generation.wrapping_add(1);
        view.poll(&mut state, &ui);
        assert!(state.page.is_none());
        assert!(state.message.as_deref().unwrap().contains("ELF"));
    }

    #[test]
    fn native_widget_renders_empty_loaded_and_packet_views_in_both_themes() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(
            &manifest,
            "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
        ).unwrap();
        std::fs::write(
            dir.path().join("firmware.elf"),
            fixture::dwarf_fixture(0x2000),
        )
        .unwrap();

        let ctx = egui::Context::default();
        let mut project = ProjectUi::with_store_path(None);
        let mut view = XcpView::default();
        let snapshot = Snapshot::default();
        let render = |view: &mut XcpView, project: &mut ProjectUi, ctx: &egui::Context| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_min_size(egui::vec2(640.0, 420.0));
                view.show(ui, "page", &snapshot, project, None);
            });
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        render(&mut view, &mut project, &ctx);
        project.request_open(&manifest.display().to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        while project.is_loading() {
            let _ = project.poll();
            assert!(Instant::now() < deadline, "project load timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(project.open_project().is_some());
        view.artifact = Some("firmware.elf".into());
        view.selected.push(Selection {
            root: "speed".into(),
            unit: Some("motor.c".into()),
            scope: Vec::new(),
            ..Default::default()
        });
        // Use the real resource worker and poll, exactly as the widget does.
        view.start(
            &mut view.runtime.borrow_mut(),
            &project,
            &ctx,
            explorer::Go::Stay,
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while view.runtime.borrow().job.is_some() {
            view.poll(&mut view.runtime.borrow_mut(), &project);
            assert!(Instant::now() < deadline, "ELF inspection timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(view.runtime.borrow().page.is_some());
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for density in [
                design_system::Density::Compact,
                design_system::Density::Comfortable,
            ] {
                design_system::configure_density(&ctx, density);
                view.runtime.borrow_mut().tab = Tab::Symbols;
                let texts = render(&mut view, &mut project, &ctx);
                // The reference check runs inside the Symbol Explorer once the
                // ELF is inspected; there is no separate resolution widget.
                assert!(
                    texts
                        .iter()
                        .any(|t| t.starts_with("Reference check · all 1 compatible")),
                    "{texts:?}"
                );
                view.runtime.borrow_mut().tab = Tab::Setup;
                render(&mut view, &mut project, &ctx);
                view.request_id = "600".into();
                view.response_id = "601".into();
                view.runtime.borrow_mut().tab = Tab::Link;
                render(&mut view, &mut project, &ctx);
                view.runtime.borrow_mut().tab = Tab::Trend;
                render(&mut view, &mut project, &ctx);
                view.runtime.borrow_mut().tab = Tab::Simulation;
                render(&mut view, &mut project, &ctx);
                view.runtime.borrow_mut().tab = Tab::Packets;
                render(&mut view, &mut project, &ctx);
            }
        }
        assert_eq!(view.selected.len(), 1);
        // A saved reference that no longer exists in the ELF is offered for
        // repair in the same section, without a separate widget.
        view.selected.push(Selection {
            root: "renamed_away".into(),
            unit: Some("motor.c".into()),
            scope: Vec::new(),
            ..Default::default()
        });
        view.runtime.borrow_mut().tab = Tab::Symbols;
        let texts = render(&mut view, &mut project, &ctx);
        assert!(
            texts
                .iter()
                .any(|t| t == "Reference check · 1 of 2 to repair"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.starts_with("renamed_away")),
            "{texts:?}"
        );
    }

    #[test]
    fn explorer_shows_and_changes_the_rate_of_measured_signals() {
        use canexus_core::{can::CanId, event::ChannelId, measurement::xcp::XcpSignalKey};

        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(&manifest, "schema_version=1\n[project]\nname='Motor'").unwrap();
        std::fs::write(dir.path().join("motor.elf"), fixture::dwarf_fixture(0x2000)).unwrap();
        let ecus = dir.path().join("canexus/ecus");
        std::fs::create_dir_all(&ecus).unwrap();
        std::fs::write(
            ecus.join("motor.toml"),
            "schema_version=1\nid='motor'\nelf='motor.elf'\n[daq]\nevent=0\n\
             [[daq.events]]\nid=0\nname='10 ms'\n[[daq.events]]\nid=1\nname='100 ms'\n",
        )
        .unwrap();
        let mut project = ProjectUi::with_store_path(None);
        project.request_open(&manifest.display().to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        while project.is_loading() {
            let _ = project.poll();
            assert!(Instant::now() < deadline, "project load timed out");
            thread::sleep(Duration::from_millis(2));
        }
        let panel = crate::Panel::ProjectWidget(1);
        let selection = Selection {
            root: "speed".into(),
            ..Default::default()
        };
        let key = XcpSignalKey::new(
            "motor.elf".into(),
            Some(canexus_core::xcp::sessions::EcuKey::new("motor").unwrap()),
            ChannelId::new(0),
            CanId::standard(0x600).unwrap(),
            CanId::standard(0x601).unwrap(),
            selection.key(),
        )
        .unwrap();
        set_graphics_targets(vec![(
            panel,
            "Plot".into(),
            crate::signals::DisplayKind::Graphics,
        )]);
        set_measured_signals(vec![(
            SignalPlace {
                title: "Plot".into(),
                page: None,
                panel: Some(panel),
                by: signal_list::By::Display,
            },
            vec![key],
        )]);
        let ctx = egui::Context::default();
        let snapshot = Snapshot::default();
        let new_view = || {
            let view = XcpView::default();
            view.runtime.borrow_mut().tab = Tab::Symbols;
            view
        };
        let frame = |view: &mut XcpView, project: &mut ProjectUi, measured: bool| {
            view.runtime.borrow_mut().explorer.measured = measured;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_min_size(egui::vec2(440.0, 700.0));
                view.show(ui, "page", &snapshot, project, None);
            });
            output.textures_delta.clear();
            let texts = output.shapes.iter();
            let texts = texts.filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            });
            texts.collect::<Vec<_>>()
        };
        let render = |view: &mut XcpView, project: &mut ProjectUi, measured: bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let texts = frame(view, project, measured);
                let state = view.runtime.borrow();
                if state.page.is_some()
                    && state.job.is_none()
                    && texts.iter().any(|text| text == "10 ms" || text == "100 ms")
                {
                    return texts;
                }
                let message = state.message.clone();
                drop(state);
                assert!(Instant::now() < deadline, "no rate shown: {message:?}");
                thread::sleep(Duration::from_millis(2));
            }
        };
        let has = |texts: &[String], text: &str| texts.iter().any(|t| t == text);
        let mut view = new_view();
        let browse = render(&mut view, &mut project, false);
        assert!(has(&browse, "Measured (1)"), "{browse:?}");
        assert!(has(&browse, "10 ms"), "{browse:?}");
        let list = render(&mut view, &mut project, true);
        assert!(has(&list, "1 signal · 1 rate"), "{list:?}");
        assert!(has(&list, "Plot"), "{list:?}");

        // Other views read their firmware just when the list asks again for
        // its ECU: the request is repeated.
        for measured in [false, true] {
            let mut view = new_view();
            render(&mut view, &mut project, measured);
            {
                let mut state = view.runtime.borrow_mut();
                state.page = None;
                state.explorer.view.ecu = None;
            }
            let others: Vec<_> = (0..MAX_WORKERS)
                .map(|_| loop {
                    match WorkerPermit::acquire() {
                        Ok(permit) => break permit,
                        Err(_) => thread::sleep(Duration::from_millis(1)),
                    }
                })
                .collect();
            frame(&mut view, &mut project, measured);
            assert!(view.runtime.borrow().job.is_none());
            drop(others);
            render(&mut view, &mut project, measured);
        }

        // A new rate is staged for saving and keeps the loaded symbols.
        let generation = project.symbol_generation();
        signal_list::stage_rate(&mut project, "motor", &["speed".into()], Some(1)).unwrap();
        assert_eq!(project.symbol_generation(), generation);
        assert!(project.configuration_dirty());
        let list = render(&mut view, &mut project, true);
        assert!(has(&list, "100 ms"), "{list:?}");
        assert!(
            list.iter()
                .any(|t| t.starts_with("Changed rates are not saved")),
            "{list:?}"
        );
        // An ECU outside the project is refused.
        signal_list::stage_rate(&mut project, "other", &["speed".into()], Some(1)).unwrap_err();
        set_graphics_targets(Vec::new());
        set_measured_signals(Vec::new());
    }

    #[test]
    fn rows_expand_to_array_elements_and_whole_structs() {
        use canexus_signal_engine::fixture::{encoding, Fixture, Ty};

        let mut firmware = Fixture::default();
        let word = firmware.base("uint16_t", 2, encoding::UNSIGNED);
        let pointer = firmware.add(Ty::Pointer(word));
        let gains = firmware.array(word, &[2, 2]);
        let wheel = firmware.record("Wheel", &[("speed", word), ("gain", gains)]);
        let wheels = firmware.array(wheel, &[4]);
        let car = firmware.record("Car", &[("id", word), ("next", pointer), ("rear", wheel)]);
        let big = firmware.array(word, &[100]);
        let unit = firmware.unit("car.c");
        firmware.variable(unit, "wheels", wheels, Some(0x2000));
        firmware.variable(unit, "car", car, Some(0x3000));
        firmware.variable(unit, "big", big, Some(0x4000));
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(
            &manifest,
            "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("firmware.elf"), firmware.elf()).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let page = |filter: &str| {
            let request = Request {
                artifact: "firmware.elf".into(),
                filter: filter.into(),
                view: symbol_index::View {
                    tree: Some(false),
                    ..Default::default()
                },
                offset: 0,
                limit: symbol_index::WINDOW,
                around: None,
                selected: Vec::new(),
            };
            inspect(&project, request).unwrap()
        };
        let values = |filter: &str, name: &str, elements: &[&str]| {
            let page = page(filter);
            let id = page
                .candidates
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("{name} is not listed"))
                .id;
            let elements: Vec<String> = elements.iter().map(|e| (*e).to_owned()).collect();
            let generic = page.rows[id].concrete_path.is_some();
            let result = page.index.values(id, generic, &elements, 32);
            if let Ok(values) = &result {
                // Every value is a complete, measurable selection.
                for (&row, path) in values.rows.iter().zip(&values.paths) {
                    let row = page.index.row(row).unwrap();
                    assert_eq!(&row.name, path);
                    page.index.validate(&row.selection.unwrap()).unwrap();
                }
            }
            result
        };

        // Favorites are found by name, also in an index with other rows.
        let names = ["wheels", "wheels[0].speed", "gone"].map(str::to_owned);
        let mut request = page("").request;
        request.view.only = Some(std::sync::Arc::new(names.into()));
        let favorites = inspect(&project, request).unwrap();
        let found: Vec<_> = favorites
            .candidates
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(found, ["wheels", "wheels[0].speed"]);

        // Several elements of one member, by range and singly.
        assert_eq!(
            values("speed", "wheels[*].speed", &["0-1, 3"])
                .unwrap()
                .paths,
            ["wheels[0].speed", "wheels[1].speed", "wheels[3].speed"]
        );
        // The array row itself offers its elements; each brings its struct.
        let two = values("wheels", "wheels", &["1-2"]).unwrap();
        assert_eq!(two.paths.len(), 10);
        assert_eq!(two.paths[0], "wheels[1].speed");
        assert_eq!(two.paths[9], "wheels[2].gain[1][1]");
        assert_eq!(values("wheels", "wheels", &["*"]).unwrap().paths.len(), 20);
        // Every dimension is chosen separately.
        assert_eq!(
            values("gain", "wheels[*].gain[*][*]", &["3", "", "1"])
                .unwrap()
                .paths,
            ["wheels[3].gain[0][1]", "wheels[3].gain[1][1]"]
        );
        // An exact element keeps its index and offers only the inner array.
        assert_eq!(
            values("wheels[2].gain", "wheels[2].gain", &["0", "*"])
                .unwrap()
                .paths,
            ["wheels[2].gain[0][0]", "wheels[2].gain[0][1]"]
        );
        // A whole struct; its pointer is counted, not silently dropped.
        let car = values("car", "car", &[]).unwrap();
        assert_eq!(car.paths.len(), 6);
        assert_eq!(car.skipped, 1);
        assert_eq!(car.paths[..2], ["car.id", "car.rear.speed"]);
        // Too many values are refused, a part of them works.
        assert!(values("big", "big", &["*"])
            .unwrap_err()
            .starts_with("More than 32 values"));
        assert_eq!(values("big", "big", &["68-99"]).unwrap().paths.len(), 32);
        for wrong in ["100", "3-1", "x", ",", "0-18446744073709551615"] {
            assert!(values("big", "big", &[wrong]).is_err(), "{wrong}");
        }
        // Chosen itself, a pointer is a value.
        assert_eq!(values("next", "car.next", &[]).unwrap().paths, ["car.next"]);
    }

    #[test]
    fn function_locals_need_an_explicit_opt_in() {
        use canexus_signal_engine::fixture::{encoding, Fixture, Item};

        let mut firmware = Fixture::default();
        let ty = firmware.base("uint32_t", 4, encoding::UNSIGNED);
        let unit = firmware.unit("motor.c");
        firmware.variable(unit, "speed", ty, Some(0x2000));
        firmware.units[unit].items.push(Item::Function {
            name: "control_task".into(),
            items: vec![
                Item::Variable {
                    name: "speed_filter".into(),
                    ty,
                    address: Some(0x2010),
                },
                Item::Variable {
                    name: "scratch".into(),
                    ty,
                    address: None,
                },
            ],
        });
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(
            &manifest,
            "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("firmware.elf"), firmware.elf()).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let search = |filter: &str, locals: bool| {
            let request = Request {
                artifact: "firmware.elf".into(),
                filter: filter.into(),
                view: symbol_index::View {
                    locals,
                    ..Default::default()
                },
                offset: 0,
                limit: symbol_index::WINDOW,
                around: None,
                selected: Vec::new(),
            };
            inspect(&project, request).unwrap()
        };
        let names = |page: &Page| -> Vec<String> {
            page.candidates.iter().map(|c| c.name.clone()).collect()
        };

        // Browsing and searching list every variable with a fixed address,
        // including static function variables, which are measurable.
        let page = search("", false);
        assert_eq!(names(&page), ["speed", "control_task::speed_filter"]);
        assert!(page.candidates.iter().all(|c| c.facts.is_ok()));
        assert_eq!(search("speed_filter", false).total, 1);
        // Hidden matches are reported instead of a plain "no matches".
        let hidden = search("scratch", false);
        assert_eq!((hidden.total, hidden.hidden_locals), (0, 1));
        assert_eq!(search("absent", false).hidden_locals, 0);

        // The opt-in lists the stack variable, still without an address.
        let shown = search("", true);
        assert_eq!(shown.total, 3);
        let row = |name: &str| shown.candidates.iter().find(|c| c.name == name).unwrap();
        let scratch = row("control_task::scratch");
        assert!(scratch.facts.is_err() && shown.index.is_local(scratch.id));
        assert!(!shown.index.is_local(row("control_task::speed_filter").id));
    }

    /// Owner report: globals declared in a header, statics sharing their name
    /// with many function locals, and enums could not be measured.
    #[test]
    fn bitfields_are_measurable_and_never_written() {
        use canexus_core::xcp::{calibration::*, metadata::*, scalar::*, *};
        use canexus_signal_engine::fixture::{encoding, Fixture, Member, Ty};

        let mut firmware = Fixture::default();
        let word = firmware.base("unsigned int", 4, encoding::UNSIGNED);
        let member = |name: &str, first, width| Member {
            name: Some(name.into()),
            ty: word,
            offset: 0,
            bits: Some((first, width)),
        };
        let flags = firmware.add(Ty::Struct {
            name: Some("FLAGS_T".into()),
            size: 4,
            members: vec![member("gear", 3, 4), member("mode", 14, 5)],
        });
        let unit = firmware.unit("main.c");
        firmware.variable(unit, "status", flags, Some(0x2000));
        let bytes = firmware.elf();
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(
            &manifest,
            "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("firmware.elf"), &bytes).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let page = inspect(
            &project,
            Request {
                artifact: "firmware.elf".into(),
                filter: "status.".into(),
                view: symbol_index::View {
                    access: symbol_index::Access::Scalar,
                    ..Default::default()
                },
                offset: 0,
                limit: symbol_index::WINDOW,
                around: None,
                selected: Vec::new(),
            },
        )
        .unwrap();
        let rows: Vec<_> = page
            .candidates
            .iter()
            .map(|c| page.index.row(c.id).unwrap())
            .map(|row| {
                let facts = row.facts.unwrap();
                assert!(facts.read_only);
                (row.leaf, row.ty, row.address, facts.layout_label())
            })
            .collect();
        let row = |leaf: &str, ty: &str, address: &str, layout: &str| {
            (leaf.into(), ty.into(), address.into(), layout.into())
        };
        assert_eq!(
            rows,
            [
                row(
                    "gear",
                    "unsigned int : 4",
                    "0x2000",
                    "1 B · Unsigned(One) / LittleEndian · bits 3–6"
                ),
                // Crosses a byte, so its aligned word is read.
                row(
                    "mode",
                    "unsigned int : 5",
                    "0x2000",
                    "4 B · Unsigned(Four) / LittleEndian · bits 14–18"
                ),
            ]
        );

        let maps = [calibration::MemoryMap {
            mapping: ElementMap::new(0x2000, 0x2000, 0, 0x2000, AddressGranularity::Byte).unwrap(),
            readable: true,
            writable: true,
        }];
        let mut session = CalibrationSession::new(
            &bytes,
            Definitions::default(),
            calibration::Config {
                endpoint: 1,
                maps: &maps,
                identity_contract: None,
                max_cto: 8,
                max_dto: 8,
                padding: Padding::AllowTrailing,
                dwarf_limits: Default::default(),
                ieee754_and_canonical_bool: false,
            },
        )
        .unwrap();
        let symbol = |row: usize| SymbolRef::Direct {
            selector: page.candidates[row].selection.as_ref().unwrap().key(),
        };
        let symbols = [symbol(0), symbol(1)];
        let signals: Vec<_> = symbols
            .iter()
            .zip(1..)
            .map(|(symbol, id)| dynamic_daq::Signal { id, symbol })
            .collect();
        let plan = session
            .prepare_daq_with(&signals, identity::DaqIdentity::Unverified, &bytes)
            .unwrap();
        // The neighbours of the field are set and do not count.
        let sample = plan.decode_poll(1, &[0b1101_0111]).unwrap();
        assert_eq!(sample.raw, Ok(RawValue::Unsigned(0b1010)));
        assert_eq!(sample.physical, Ok(10.0));
        let sample = plan.decode_poll(2, &[0xff, 0x7f, 0xfd, 0xff]).unwrap();
        assert_eq!(sample.raw, Ok(RawValue::Unsigned(0b10101)));
        let context = calibration::TxContext {
            endpoint: 1,
            revision: 1,
            armed: true,
        };
        assert_eq!(
            session.prepare_raw_write(&symbols[0], RawValue::Unsigned(1), context),
            Err(calibration::Error::UnsupportedType)
        );
    }

    /// Two people build the same sources in their own folders and with their
    /// own changes. What one saves, the other finds and would save the same.
    #[test]
    fn saved_variables_do_not_depend_on_who_built_the_firmware() {
        use canexus_signal_engine::fixture::{encoding, Fixture, Item};

        let build = |folder: &str, separator: &str, shift: u64| {
            let mut firmware = Fixture::default();
            let ty = firmware.base("short unsigned int", 2, encoding::UNSIGNED);
            let record = firmware.record("ENGINE_T", &[("speed", ty), ("load", ty)]);
            for (file, address) in [("main.c", 0x1000), ("can.c", 0x2000), ("lin.c", 0x3000)] {
                let unit = firmware.unit(&[folder, "src", file].join(separator));
                // Defined in one file, used in all of them.
                firmware.units[unit].items.push(Item::Extern {
                    name: "engine".into(),
                    ty: record,
                    address: (file == "main.c").then_some(0x100 + shift),
                });
                if file != "main.c" {
                    firmware.variable(unit, "counter", ty, Some(address + shift));
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let manifest = dir.path().join("canexus.toml");
            let text = "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n";
            std::fs::write(&manifest, text).unwrap();
            std::fs::write(dir.path().join("firmware.elf"), firmware.elf()).unwrap();
            let project = canexus_project::load(&manifest).unwrap();
            (dir, project)
        };
        let saved = |project: &LoadedProject, filter: &str| {
            let request = Request {
                artifact: "firmware.elf".into(),
                filter: filter.into(),
                view: symbol_index::View {
                    access: symbol_index::Access::Scalar,
                    ..Default::default()
                },
                offset: 0,
                limit: symbol_index::WINDOW,
                around: None,
                selected: Vec::new(),
            };
            let page = inspect(project, request).unwrap();
            let mut found: Vec<_> = page
                .candidates
                .iter()
                .map(|row| {
                    let selection = row.selection.clone().unwrap();
                    let text = serde_json::to_string(&selection).unwrap();
                    let read: Selection = serde_json::from_str(&text).unwrap();
                    assert_eq!(read, selection);
                    (text, page.index.row(row.id).unwrap().address)
                })
                .collect();
            found.sort();
            (page.index.clone(), found)
        };
        let (_anna, first) = build("/home/anna/ecu", "/", 0);
        let (_ben, second) = build("D:\\work\\ecu", "\\", 0x40);
        let (_, speed) = saved(&first, "engine.speed");
        assert_eq!(
            speed,
            [(r#"{"signal":"engine.speed"}"#.into(), "0x100".into())]
        );
        assert_eq!(
            saved(&second, "engine.speed").1,
            [(r#"{"signal":"engine.speed"}"#.into(), "0x140".into())]
        );
        // Two files have a variable of this name: the file name tells them
        // apart, the folder of the build does not matter.
        let (_, counters) = saved(&first, "counter");
        let texts = [
            r#"{"signal":"counter","unit":"can.c"}"#,
            r#"{"signal":"counter","unit":"lin.c"}"#,
        ];
        assert_eq!(
            counters.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
            texts
        );
        let (index, others) = saved(&second, "counter");
        assert_eq!(
            others.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
            texts
        );
        for (text, address) in texts.iter().zip(["0x2040", "0x3040"]) {
            let selection: Selection = serde_json::from_str(text).unwrap();
            let resolved = metadata::resolve(index.catalog(), &selection.key()).unwrap();
            assert_eq!(format!("0x{:X}", resolved.address_candidate()), address);
        }
        // Without the file it is not clear which one is meant: never guess.
        let any: Selection = serde_json::from_str(r#"{"signal":"counter"}"#).unwrap();
        assert!(matches!(
            metadata::resolve(index.catalog(), &any.key()),
            Err(metadata::ResolutionError::AmbiguousVariable)
        ));
    }

    #[test]
    fn a_widget_takes_route_and_firmware_of_its_ecu_without_saving_them() {
        let dir = tempfile::tempdir().unwrap();
        let write = |channel: &str, elf: &str| {
            let text = "schema_version = 1\n[project]\nname = \"p\"\n[resources]\nelf = [\"a.elf\", \"b.elf\"]\n\
                 [channels.a]\ntype = \"can\"\nbitrate = 500000\n[channels.b]\ntype = \"can\"\nbitrate = 500000\n";

            std::fs::write(dir.path().join("canexus.toml"), text).unwrap();
            std::fs::create_dir_all(dir.path().join("canexus/ecus")).unwrap();
            let ecu = format!(
                "schema_version = 1\nid = \"motor\"\nelf = \"{elf}\"\n[transport]\nkind = \"xcp_can\"\n\
                 channel = \"{channel}\"\nmaster_id = 0x600\nslave_id = 0x601\nextended = false\ntimeout_ms = 1000\n"
            );
            std::fs::write(dir.path().join("canexus/ecus/motor.toml"), ecu).unwrap();
            canexus_project::load(&dir.path().join("canexus.toml")).unwrap()
        };
        let mut view = XcpView {
            context_mode: Some(ContextKind::Explicit),
            context_ecu: Some("motor".into()),
            ..XcpView::default()
        };
        let saved = serde_json::to_string(&view.portable()).unwrap();
        view.follow_ecu(Some(&write("a", "a.elf")));
        assert_eq!(view.view_route(), (0, "600".into(), "601".into(), false));
        assert_eq!(view.artifact.as_deref(), Some("a.elf"));
        assert_eq!(serde_json::to_string(&view.portable()).unwrap(), saved);
        view.follow_ecu(Some(&write("b", "b.elf")));
        assert_eq!(view.view_route(), (1, "600".into(), "601".into(), false));
        assert_eq!(view.artifact.as_deref(), Some("b.elf"));
        assert_eq!(serde_json::to_string(&view.portable()).unwrap(), saved);
        // A route set here is kept, and saved.
        view.request_id = "700".into();
        view.follow_ecu(Some(&write("a", "a.elf")));
        assert_eq!(view.request_id, "700");
        assert_eq!(view.portable().request_id, "700");
        assert_eq!(view.portable().artifact, None);
    }

    #[test]
    fn header_globals_frequent_statics_and_enums_are_measurable() {
        use canexus_signal_engine::fixture::{encoding, Fixture, Item, Ty};

        let mut firmware = Fixture::default();
        let u16_ty = firmware.base("short unsigned int", 2, encoding::UNSIGNED);
        let state = firmware.add(Ty::Enum {
            size: 4,
            variants: vec![("ON".into(), 1), ("OFF".into(), 0), ("ALIAS".into(), 1)],
        });
        let engine = firmware.record("ENGINE_T", &[("e_State", state), ("u16_Rpm", u16_ty)]);
        let external = |address| Item::Extern {
            name: "t_Global".into(),
            ty: engine,
            address,
        };
        // One `static` in a header becomes one variable per including file.
        for file in 0..70u64 {
            let unit = firmware.unit(&format!("file{file}.c"));
            let items = &mut firmware.units[unit].items;
            items.push(external((file == 40).then_some(0x2000)));
            items.push(Item::Variable {
                name: "t_Engine".into(),
                ty: engine,
                address: Some(0x3000 + file * 8),
            });
            items.push(Item::Function {
                name: "run".into(),
                items: vec![Item::Block {
                    items: vec![Item::Variable {
                        name: "t_Engine".into(),
                        ty: engine,
                        address: None,
                    }],
                }],
            });
        }
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(
            &manifest,
            "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("firmware.elf"), firmware.elf()).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let search = |filter: &str, locals: bool| {
            let request = Request {
                artifact: "firmware.elf".into(),
                filter: filter.into(),
                view: symbol_index::View {
                    locals,
                    access: if locals {
                        symbol_index::Access::All
                    } else {
                        symbol_index::Access::Scalar
                    },
                    ..Default::default()
                },
                offset: 0,
                limit: symbol_index::WINDOW,
                around: None,
                selected: Vec::new(),
            };
            inspect(&project, request).unwrap()
        };

        // Listed once, at its definition, not once per including file.
        let page = search("t_Global.e_State", false);
        assert_eq!(page.total, 1);
        let row = &page.candidates[0];
        assert_eq!(row.facts.as_ref().unwrap().bytes, 4);
        let selection = row.selection.as_ref().unwrap();
        // The only definition of the name, so no file is needed to tell it.
        assert_eq!(selection.unit, None);
        assert_eq!(page.index.source_of(selection).as_deref(), Some("file40.c"));
        assert_eq!(page.index.row(row.id).unwrap().address, "0x2000");
        let labels: Vec<_> = value_labels(page.index.catalog(), selection)
            .into_iter()
            .map(|entry| (entry.raw, entry.label))
            .collect();
        assert_eq!(labels, [(0, "OFF".into()), (1, "ON".into())]);

        // The value can be measured, but not written.
        {
            use canexus_core::xcp::{calibration::*, metadata::*, scalar::*, *};
            let bytes = firmware.elf();
            let maps = [calibration::MemoryMap {
                mapping: ElementMap::new(0x2000, 0x2000, 0, 0x2000, AddressGranularity::Byte)
                    .unwrap(),
                readable: true,
                writable: true,
            }];
            let mut session = CalibrationSession::new(
                &bytes,
                Definitions::default(),
                calibration::Config {
                    endpoint: 1,
                    maps: &maps,
                    identity_contract: None,
                    max_cto: 8,
                    max_dto: 8,
                    padding: Padding::AllowTrailing,
                    dwarf_limits: Default::default(),
                    ieee754_and_canonical_bool: false,
                },
            )
            .unwrap();
            let symbol = SymbolRef::Direct {
                selector: selection.key(),
            };
            let signal = dynamic_daq::Signal {
                id: 1,
                symbol: &symbol,
            };
            session
                .prepare_daq_with(&[signal], identity::DaqIdentity::Unverified, &bytes)
                .unwrap();
            let context = calibration::TxContext {
                endpoint: 1,
                revision: 1,
                armed: true,
            };
            assert_eq!(
                session.prepare_raw_write(&symbol, RawValue::Unsigned(1), context),
                Err(calibration::Error::UnsupportedType)
            );
        }

        // Every static keeps its own address, whatever else has its name, and
        // is listed without any filter like other measurements.
        let page = search("", false);
        assert!(page.candidates.iter().any(|c| c.name == "t_Engine.u16_Rpm"));
        let page = search("t_Engine.u16_Rpm", false);
        assert_eq!(page.total, 70);
        assert!(page.candidates.iter().all(|c| c.facts.is_ok()));

        // Function locals stay unavailable and say why.
        let page = search("t_Engine.e_State", true);
        assert_eq!(page.total, 140);
        let local = (page.candidates.iter())
            .find(|c| page.index.is_local(c.id))
            .unwrap();
        assert!(local.selection.is_none());
        assert!(local
            .facts
            .as_ref()
            .unwrap_err()
            .contains("without a fixed address"));
    }

    #[test]
    fn vendor_note_does_not_block_offline_dwarf_search_or_resolution() {
        use canexus_core::xcp::identity::ElfIdentityError;

        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(
            &manifest,
            "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
        )
        .unwrap();
        let path = dir.path().join("firmware.elf");
        let bytes = fixture::vendor_note_fixture(0x2000);
        assert_eq!(elf_build_id(&bytes), Err(ElfIdentityError::InvalidNote));
        std::fs::write(&path, bytes).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let selection = Selection {
            root: "speed".into(),
            unit: Some("motor.c".into()),
            scope: Vec::new(),
            ..Default::default()
        };
        let request = Request {
            artifact: "firmware.elf".into(),
            filter: "speed".into(),
            view: Default::default(),
            offset: 0,
            limit: symbol_index::WINDOW,
            around: None,
            selected: vec![selection.clone()],
        };
        let page = inspect(&project, request.clone()).unwrap();
        assert_eq!(page.total, 1);
        assert!(page.index.complete);
        assert_eq!(page.facts(&selection).unwrap().as_ref().unwrap().bytes, 4);
        assert!(page.build_id.is_none());
        assert_eq!(
            page.index.build_identity_error,
            Some(ElfIdentityError::InvalidNote)
        );
        let cached = symbol_index::inspect(
            None,
            request.clone(),
            Some(page.index.clone()),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(cached.total, page.total);
        assert!(cached.build_id.is_none());
        assert_eq!(
            cached.index.build_identity_error,
            page.index.build_identity_error
        );

        // A new revision with a valid build ID must clear the old diagnostic.
        std::fs::write(&path, fixture::identified_fixture(0x3000)).unwrap();
        assert!(inspect(&project, request.clone()).is_err());
        let reloaded = canexus_project::load(&manifest).unwrap();
        let page = inspect(&reloaded, request).unwrap();
        assert_eq!(page.build_id.as_deref(), Some(&[0xab, 0xcd][..]));
        assert!(page.index.build_identity_error.is_none());
    }

    #[test]
    fn actual_project_elf_catalog_resolves_static_scalars_and_rejects_ambiguous_or_dynamic() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(&manifest, "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n").unwrap();
        std::fs::write(
            dir.path().join("firmware.elf"),
            fixture::dwarf_fixture(0x2000),
        )
        .unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let selection = Selection {
            root: "speed".into(),
            unit: Some("motor.c".into()),
            scope: Vec::new(),
            ..Default::default()
        };
        let request = Request {
            artifact: "firmware.elf".into(),
            filter: String::new(),
            view: Default::default(),
            offset: 0,
            limit: symbol_index::WINDOW,
            around: None,
            selected: vec![selection.clone()],
        };
        let page = inspect(&project, request.clone()).unwrap();
        assert_eq!(page.total, 7);
        assert_eq!(page.facts(&selection).unwrap().as_ref().unwrap().bytes, 4);
        assert!(page
            .candidates
            .iter()
            .filter(|row| row.name == "duplicate")
            .all(|row| row.facts.is_err()));
        assert!(page
            .candidates
            .iter()
            .find(|row| row.name == "register_only")
            .unwrap()
            .facts
            .is_err());
        let search = Request {
            filter: "speed".into(),
            ..request.clone()
        };
        let page = inspect(&project, search.clone()).unwrap();
        // A retained index generation answers identically without rebuilding.
        let reused =
            symbol_index::inspect(None, search, Some(page.index.clone()), &Default::default())
                .unwrap();
        assert!(reused.index.complete);
        assert_eq!(reused.total, page.total);
        assert!(reused
            .candidates
            .iter()
            .zip(&page.candidates)
            .all(|(a, b)| a.id == b.id && a.name == b.name && a.facts == b.facts));
        assert_eq!(reused.index.find("speed").len(), 1);
        let cancelled = symbol_index::Progress::default();
        cancelled.cancel.cancel();
        assert!(symbol_index::inspect(Some(&project), request.clone(), None, &cancelled).is_err());
        assert_eq!(page.total, 3);
        assert!(page.candidates.iter().any(|c| c.name == "motor.speed"));
        assert!(page
            .candidates
            .iter()
            .any(|c| c.name == "control::motor.speed"));
        // The name is enough here, but a unit from an earlier build is found.
        let shown = page.candidates[0].selection.as_ref().unwrap();
        assert_eq!((shown.root.as_str(), &shown.unit), ("speed", &None));
        // A replaced artifact is refused under the original project snapshot.
        let mut bytes = fixture::dwarf_fixture(0x3000);
        bytes.push(0);
        std::fs::write(dir.path().join("firmware.elf"), bytes).unwrap();
        assert!(inspect(&project, request.clone()).is_err());
        let reloaded = canexus_project::load(&manifest).unwrap();
        assert_eq!(
            inspect(&reloaded, request)
                .unwrap()
                .facts(&selection)
                .unwrap()
                .as_ref()
                .unwrap()
                .bytes,
            4
        );
    }

    #[test]
    fn every_xcp_kind_fixes_exactly_one_tool() {
        for (kind, tab) in [
            ("builtin.xcp.daq", Tab::Setup),
            ("builtin.xcp.symbols", Tab::Symbols),
            ("builtin.xcp.session", Tab::Link),
            ("builtin.xcp.packets", Tab::Packets),
            ("builtin.xcp.preview", Tab::Trend),
            ("builtin.xcp.virtual_ecu", Tab::Simulation),
        ] {
            let view = XcpView::default();
            view.open_tool(kind);
            let state = view.runtime.borrow();
            assert_eq!(state.tab, tab, "{kind}");
        }
        assert_eq!(tool_for_kind("builtin.xcp.monitor"), None);
    }

    #[test]
    fn tool_widgets_on_one_page_share_route_firmware_and_draft() {
        let mut daq = XcpView {
            request_id: "7E0".into(),
            response_id: "7E8".into(),
            ..XcpView::default()
        };
        daq.link_before("xcp-share");
        // A freshly added widget adopts the live page set.
        let mut packets = XcpView::default();
        packets.link_before("xcp-share");
        assert_eq!(packets.request_id, "7E0");
        assert!(packets.runtime.borrow().link.linked);
        // An edit in one widget reaches the other on its next frame.
        packets.response_id = "7E9".into();
        packets.link_after();
        daq.link_before("xcp-share");
        assert_eq!(daq.response_id, "7E9");
        // Another page or another explicit ECU context is a separate set.
        let mut other = XcpView::default();
        other.link_before("other-page");
        assert!(other.request_id.is_empty());
        let mut explicit = XcpView {
            context_mode: Some(ContextKind::Explicit),
            context_ecu: Some("motor".into()),
            ..XcpView::default()
        };
        explicit.link_before("xcp-share");
        assert!(explicit.request_id.is_empty());
    }

    #[test]
    fn differing_saved_widget_stays_independent_until_explicit_adoption() {
        let mut first = XcpView {
            request_id: "600".into(),
            ..XcpView::default()
        };
        first.link_before("xcp-differs");
        let mut second = XcpView {
            request_id: "700".into(),
            ..XcpView::default()
        };
        second.link_before("xcp-differs");
        assert_eq!(second.request_id, "700");
        assert!(!second.runtime.borrow().link.linked);
        // Its edits do not leak into the page set.
        second.link_after();
        first.link_before("xcp-differs");
        assert_eq!(first.request_id, "600");
        second.link_adopt();
        assert_eq!(second.request_id, "600");
        assert!(second.runtime.borrow().link.linked);
    }

    #[test]
    fn widget_runtime_is_shared_only_by_internal_capture_clone_not_serialized_duplicate() {
        let view = XcpView::default();
        view.runtime.borrow_mut().tab = Tab::Packets;
        let copy = view.clone();
        assert_eq!(copy.runtime.borrow().tab, Tab::Packets);
        assert!(Rc::ptr_eq(&view.runtime, &copy.runtime));
        let duplicate: XcpView =
            serde_json::from_str(&serde_json::to_string(&view).unwrap()).unwrap();
        assert_eq!(duplicate.runtime.borrow().tab, Tab::Setup);
        assert!(!Rc::ptr_eq(&view.runtime, &duplicate.runtime));
    }

    #[test]
    fn legacy_monitor_settings_remain_readable() {
        let view: XcpView = serde_json::from_str(
            r#"{"channel":2,"request_id":"600","response_id":"601","extended":false}"#,
        )
        .unwrap();
        assert!(view.valid());
        assert_eq!(view.route(), Ok((0x600, 0x601, None)));
        assert_eq!(view.prescaler, 1);
        assert!(view.selected.is_empty());
    }

    #[test]
    fn monitor_explains_the_closest_match_on_the_same_route() {
        let mut scan = PacketScan::default();
        assert!(scan.empty_hint().contains("No frames on this page"));
        assert!(!scan.accepts(false, true, true));
        assert!(scan.empty_hint().contains("Observed routes"));
        assert!(!scan.accepts(true, false, true));
        assert!(scan.empty_hint().contains("Extended ID"));
        assert!(!scan.accepts(true, true, false));
        assert!(!scan.accepts(false, false, false));
        assert!(scan.empty_hint().contains("hex IDs"));
        assert!(scan.accepts(true, true, true));
    }

    #[test]
    fn route_is_source_qualified_and_never_guesses_an_invalid_id() {
        let mut view = XcpView {
            request_id: "600".into(),
            response_id: "600".into(),
            source: "42".into(),
            ..XcpView::default()
        };
        assert!(view.route().is_err());
        view.response_id = "800".into();
        assert!(view.route().is_err());
        view.extended = true;
        assert_eq!(view.route(), Ok((0x600, 0x800, Some(42))));
        view.source = "-1".into();
        assert!(view.route().is_err());
    }

    #[test]
    fn draft_packing_accounts_for_pid_timestamp_and_scalar_boundaries() {
        assert_eq!(
            pack(&[2, 4, 1], 8, 2).unwrap(),
            vec![
                Placement { odt: 0, offset: 3 },
                Placement { odt: 1, offset: 1 },
                Placement { odt: 1, offset: 5 },
            ]
        );
        assert_eq!(
            pack(&[8, 4], 16, 4).unwrap(),
            vec![
                Placement { odt: 0, offset: 5 },
                Placement { odt: 1, offset: 1 },
            ]
        );
        assert!(pack(&[8], 8, 0).is_err());
        assert!(pack(&[4], 8, 4).is_err());
        assert!(pack(&[0], 8, 0).is_err());
        assert!(pack(&[1], 9, 0).is_err());
    }

    #[test]
    fn packet_labels_do_not_claim_confirmed_state_or_decoded_dto() {
        assert_eq!(
            packet_label(false, Some(0)),
            "DTO candidate (layout unknown)"
        );
        assert_eq!(packet_label(false, Some(0xff)), "Positive CTO candidate");
        assert_eq!(packet_label(true, Some(0xde)), "START_STOP_DAQ_LIST");
        assert_eq!(packet_label(true, None), "Empty (not XCP)");
    }

    #[test]
    fn saved_draft_has_logical_identity_only_and_rejects_duplicate_selectors() {
        let selection = Selection {
            root: "speed".into(),
            unit: Some("motor.c".into()),
            scope: vec!["motor".into()],
            ..Default::default()
        };
        let mut view = XcpView {
            artifact: Some("build/firmware.elf".into()),
            source: "12345".into(),
            logical_channel: Some("CAN1".into()),
            selected: vec![selection.clone()],
            ..XcpView::default()
        };
        assert!(view.valid());
        let saved = serde_json::to_string(&view).unwrap();
        assert!(!saved.contains("runtime"));
        assert!(!saved.contains("address"));
        assert!(!saved.contains("12345"));
        let restored: XcpView = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.selected, vec![selection.clone()]);
        assert!(restored.runtime.borrow().page.is_none());
        assert!(restored.source.is_empty());
        assert_eq!(restored.logical_channel.as_deref(), Some("CAN1"));
        view.selected.push(selection);
        assert!(!view.valid());
    }

    #[test]
    fn ecu_context_is_optional_compatible_and_never_rewrites_bindings() {
        // A legacy payload without context fields stays inherited and its
        // serialization does not gain new keys (no-op save stays byte-stable).
        let legacy = XcpView::default();
        let saved = serde_json::to_string(&legacy).unwrap();
        assert!(!saved.contains("context_"));
        assert_eq!(legacy.context(), Some(ContextMode::Inherited));
        assert_eq!(legacy.effective_context(), Effective::Unassigned);

        let mut view = XcpView::default();
        view.set_context(ContextMode::Explicit("motor".into()));
        assert!(view.valid());
        assert_eq!(
            view.effective_context().target_for_new_binding(),
            Some("motor")
        );
        let restored: XcpView =
            serde_json::from_str(&serde_json::to_string(&view).unwrap()).unwrap();
        assert_eq!(
            restored.context(),
            Some(ContextMode::Explicit("motor".into()))
        );

        // An existing binding keeps its ECU when the context changes.
        view.selected.push(Selection {
            root: "rpm".into(),
            unit: Some("engine.c".into()),
            ecu: Some("motor".into()),
            ..Default::default()
        });
        view.set_context(ContextMode::Explicit("battery".into()));
        assert_eq!(view.selected[0].ecu.as_deref(), Some("motor"));
        let known: std::collections::BTreeSet<String> =
            ["motor", "battery"].map(String::from).into_iter().collect();
        assert_eq!(
            binding_ecu_label(&view.selected[0], &view.effective_context(), &known),
            "motor (outside context)"
        );
        let only_battery: std::collections::BTreeSet<String> =
            std::iter::once("battery".to_owned()).collect();
        assert_eq!(
            binding_ecu_label(&view.selected[0], &view.effective_context(), &only_battery),
            "motor (ECU not in project)"
        );

        // Multiple: no implicit target for new bindings.
        view.set_context(ContextMode::Multiple(known.clone()));
        assert!(view.valid());
        assert_eq!(view.effective_context().target_for_new_binding(), None);
    }

    #[test]
    fn inconsistent_or_invalid_ecu_context_is_rejected() {
        for json in [
            r#"{"context_mode":"explicit"}"#,
            r#"{"context_ecu":"motor"}"#,
            r#"{"context_mode":"multiple","context_ecus":[]}"#,
            r#"{"context_mode":"multiple","context_ecus":["a","a"]}"#,
            r#"{"context_mode":"explicit","context_ecu":"bad key"}"#,
            r#"{"context_mode":"inherited","context_ecus":["a"]}"#,
        ] {
            let view: XcpView = serde_json::from_str(json).unwrap();
            assert!(!view.valid(), "{json}");
        }
        assert!(serde_json::from_str::<XcpView>(r#"{"context_mode":"always"}"#).is_err());
        let mut view = XcpView::default();
        view.selected.push(Selection {
            root: "rpm".into(),
            unit: Some("engine.c".into()),
            ecu: Some("with space".into()),
            ..Default::default()
        });
        assert!(!view.valid());
    }
}
