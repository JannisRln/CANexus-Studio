//! Project-owned page tabs and the adapter to the existing Craft renderers.
//! The portable model is authoritative. Dynamic renderer keys remain stable for the open project.

use crate::toolbar_icons::{compact_icon, icon_atom, icon_button, paint_icon, BUTTON_ICON_SIZE};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

use canexus_project::{
    interactive_generator::{GeneratorConfig, WIDGET_KIND as GENERATOR_KIND},
    DockAxis, DockNode, FloatingGroup, LoadedProject, WidgetInstance, WorkspaceCommand,
    WorkspaceDefinition, WorkspacePage, MAX_WORKSPACE_PAGES, MAX_WORKSPACE_WIDGETS,
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
};
use canexus_studio::toolbar_icons::{toolbar_icon, ToolbarIcon};
use craft_ui::{
    docking::{Floating, Layout, Node},
    layout::{SplitAxis, SplitSize},
};
use eframe::egui;

#[path = "page_windows.rs"]
mod page_windows;
pub(crate) use page_windows::{PageWindow, WindowCommand, WindowPlacement, WindowTarget};
use serde::{Deserialize, Serialize};

use crate::{
    canopen_panel::ViewPreferences as CanopenPreferences,
    capture::Snapshot,
    channel_names::ChannelNames,
    command_palette,
    generator_panel::{
        triggers::{Definition, Source},
        ActiveJobs, GeneratorWidget,
    },
    j1939_widgets::{J1939View, J1939Widget, OpenDiagnostics, DIAGNOSTICS_KIND, NETWORK_KIND},
    panel_label,
    plot::PlotPreferences,
    plugin_ui::{NativeWidget, NativeWidgetType, PluginUi, NATIVE_WIDGET_KIND},
    signals::DisplayKind,
    trace_controls::TracePreferences,
    trace_projection::TraceMode,
    workspace_layout::{self, TraceColumns},
    CommandId, Panel, Trace,
};

#[derive(Clone, Copy)]
struct Builtin {
    kind: &'static str,
    label: &'static str,
    measurement: bool,
    /// Catalog submenu; `None` lists the widget at the top level.
    group: Option<&'static str>,
    /// Smallest useful size in characters and lines (ADR-015).
    least: [u16; 2],
}

/// Smallest useful size of a widget that states none, such as a plugin's.
const LEAST_TEXT: [u16; 2] = [28, 6];

impl Builtin {
    const fn new(kind: &'static str, label: &'static str) -> Self {
        Self {
            kind,
            label,
            measurement: false,
            group: None,
            least: LEAST_TEXT,
        }
    }

    const fn least(mut self, characters: u16, lines: u16) -> Self {
        self.least = [characters, lines];
        self
    }

    const fn in_group(mut self, group: &'static str) -> Self {
        self.group = Some(group);
        self
    }

    const fn in_measurement(mut self) -> Self {
        self.measurement = true;
        self
    }
}

/// Catalog submenu of the XCP tool widgets and the XCP page template.
const XCP_GROUP: &str = "XCP";

/// Signals over another signal instead of over time.
const XY_KIND: &str = "builtin.xy";
/// Comparison of the selected frame with a reference frame.
const DIFFERENCE_KIND: &str = "builtin.trace_difference";

/// Display participation is opt-in and does not establish a data route.
const CATALOG: &[Builtin] = &[
    Builtin::new("builtin.trace", "Trace")
        .in_measurement()
        .least(36, 6),
    Builtin::new(
        "builtin.measurement_configuration",
        "Measurement Configuration",
    )
    .least(36, 6),
    Builtin::new("builtin.database", "Database"),
    Builtin::new("builtin.inspector", "Inspector"),
    Builtin::new(DIFFERENCE_KIND, "Frame Difference").least(32, 8),
    Builtin::new("builtin.graphics", "Graphics")
        .in_measurement()
        .least(36, 9),
    Builtin::new("builtin.numeric", "Numeric Display")
        .in_measurement()
        .least(28, 6),
    Builtin::new(XY_KIND, "XY Plot")
        .in_measurement()
        .least(36, 10),
    Builtin::new("builtin.signals", "Signal Explorer").least(32, 9),
    Builtin::new("builtin.canopen", "CANopen Network Explorer").least(36, 8),
    Builtin::new(NETWORK_KIND, "J1939 Network Explorer"),
    Builtin::new(DIAGNOSTICS_KIND, "J1939 Diagnostics"),
    Builtin::new("builtin.xcp.calibration", "Calibration Table")
        .in_measurement()
        .in_group(XCP_GROUP)
        .least(36, 6),
    Builtin::new("builtin.xcp.array", "XCP Array")
        .in_measurement()
        .in_group(XCP_GROUP)
        .least(32, 7),
    Builtin::new("builtin.xcp.daq", "DAQ Configuration").in_group(XCP_GROUP),
    Builtin::new("builtin.xcp.symbols", "Symbol Explorer")
        .in_group(XCP_GROUP)
        .least(38, 10),
    Builtin::new("builtin.xcp.session", "XCP Session Manager")
        .in_group(XCP_GROUP)
        .least(32, 7),
    Builtin::new("builtin.xcp.packets", "XCP Packet Monitor")
        .in_group(XCP_GROUP)
        .least(36, 6),
    Builtin::new("builtin.xcp.preview", "XCP Signal Preview").in_group(XCP_GROUP),
    Builtin::new("builtin.xcp.virtual_ecu", "Virtual ECU").in_group(XCP_GROUP),
    Builtin::new("builtin.diagnostics", "Diagnostics").least(36, 8),
    Builtin::new("builtin.odx", "ODX Browser").least(32, 9),
    Builtin::new(GENERATOR_KIND, "Interactive Generator"),
    Builtin::new("builtin.send", "Transmit"),
    Builtin::new("builtin.trigger", "Trigger"),
    Builtin::new("builtin.bus_statistics", "Bus Statistics").in_measurement(),
    Builtin::new("builtin.access_audit", "Access & Audit"),
    Builtin::new("builtin.scripts", "Script Manager"),
    Builtin::new("builtin.write_console", "Write Console").least(28, 4),
];

/// Words people search a widget by that its name does not contain.
fn search_words(kind: &str) -> &'static str {
    match kind {
        "builtin.trace" => "messages frames log",
        "builtin.database" => "dbc messages",
        DIFFERENCE_KIND => "compare diff reference trace",
        "builtin.graphics" => "plot chart curve oscilloscope",
        "builtin.numeric" => "value data gauge bar",
        XY_KIND => "x/y scatter lissajous characteristic curve chart graph",
        "builtin.canopen" => "nmt sdo pdo eds dcf heartbeat emergency",
        NETWORK_KIND => "ecu address claim pgn",
        DIAGNOSTICS_KIND => "dm1 dm2 dtc spn fmi trouble codes faults",
        "builtin.odx" => "uds pdx odx-d rdbi readdatabyidentifier did ecu parameters",
        "builtin.diagnostics" => "uds iso-tp isotp ecu did vin dtc trouble codes faults",
        GENERATOR_KIND => "simulate cyclic signals",
        "builtin.send" => "send raw frame message cyclic",
        "builtin.xcp.symbols" => "elf variables",
        "builtin.xcp.calibration" => "parameters",
        "builtin.scripts" => "python automation",
        "builtin.write_console" => "output print log",
        _ => "",
    }
}

/// Shared icon for a built-in widget kind, used wherever widgets are offered
/// and on their dock tabs.
pub(crate) fn widget_icon(kind: &str) -> ToolbarIcon {
    match kind {
        "builtin.trace" => ToolbarIcon::Table,
        "builtin.measurement_configuration" => ToolbarIcon::Settings,
        "builtin.database" => ToolbarIcon::Table,
        "builtin.inspector" => ToolbarIcon::Properties,
        DIFFERENCE_KIND => ToolbarIcon::Columns,
        "builtin.graphics" | XY_KIND => ToolbarIcon::Plot,
        "builtin.numeric" | "builtin.xcp.virtual_ecu" => ToolbarIcon::Gauge,
        "builtin.xcp.daq" => ToolbarIcon::Table,
        "builtin.xcp.calibration" => ToolbarIcon::Edit,
        "builtin.xcp.array" => ToolbarIcon::Table,
        "builtin.xcp.session" => ToolbarIcon::Network,
        "builtin.xcp.packets" => ToolbarIcon::Columns,
        "builtin.xcp.preview" => ToolbarIcon::Plot,
        "builtin.signals" | "builtin.odx" => ToolbarIcon::Tree,
        "builtin.canopen" | NETWORK_KIND => ToolbarIcon::Network,
        "builtin.xcp.symbols" => ToolbarIcon::Search,
        "builtin.diagnostics" | DIAGNOSTICS_KIND => ToolbarIcon::Pulse,
        "builtin.send" | GENERATOR_KIND => ToolbarIcon::Send,
        "builtin.trigger" => ToolbarIcon::Bolt,
        "builtin.bus_statistics" => ToolbarIcon::Bars,
        "builtin.access_audit" => ToolbarIcon::Shield,
        "builtin.scripts" => ToolbarIcon::Code,
        "builtin.write_console" => ToolbarIcon::Terminal,
        _ => ToolbarIcon::Plugin,
    }
}

/// The smallest useful size of a widget kind in characters and lines.
pub(crate) fn least_text(kind: &str) -> [u16; 2] {
    builtin(kind).map_or(LEAST_TEXT, |entry| entry.least)
}

/// Page file name and title used by "Create first page".
const FIRST_PAGE_ID: &str = "main";
const FIRST_PAGE_NAME: &str = "Main";

/// Widgets offered directly on an empty page; the first one is the primary action.
const QUICK_WIDGETS: [&str; 4] = [
    "builtin.trace",
    "builtin.graphics",
    "builtin.signals",
    "builtin.measurement_configuration",
];

fn builtin(kind: &str) -> Option<&'static Builtin> {
    CATALOG.iter().find(|entry| entry.kind == kind)
}

fn measurement_widgets(
    model: &WorkspaceDefinition,
) -> impl Iterator<Item = (&WorkspacePage, &WidgetInstance, &'static str)> {
    model.pages().iter().flat_map(|page| {
        page.widgets.iter().filter_map(move |widget| {
            let entry = builtin(&widget.kind)?;
            entry.measurement.then_some((page, widget, entry.label))
        })
    })
}

pub(crate) fn measurement_widget_list(ui: &mut egui::Ui, model: &WorkspaceDefinition) {
    egui::CollapsingHeader::new("Measurement widgets")
        .id_salt("measurement-widgets")
        .show(ui, |ui| {
            let mut widgets = measurement_widgets(model).peekable();
            if widgets.peek().is_none() {
                ui.label("Add a measurement widget such as Trace to a project page.");
                return;
            }
            ui.label("Project inventory only. Data routing is not configured here.");
            for (page, widget, label) in widgets {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(&widget.title);
                    ui.label(label);
                    ui.label(format!("{} · {}", page.name, widget.id));
                });
            }
        });
}

fn catalog_matches(kind: &str, label: &str, query: &str) -> bool {
    let label = label.to_ascii_lowercase();
    let query = query.to_ascii_lowercase();
    query.split_whitespace().all(|word| {
        kind.contains(word)
            || label.contains(word)
            || (kind == "builtin.database" && "dbc".contains(word))
    })
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TraceView {
    fixed: bool,
    columns: TraceColumns,
    preferences: TracePreferences,
    side_tools: bool,
    // Existing projects use side_tools alone for left (true) or top (false).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    tools_far_edge: bool,
    /// Only in a saved view: the open one has the groups in `preferences`.
    #[serde(skip_serializing_if = "TraceObjects::is_empty")]
    objects: TraceObjects,
}

/// Parts of a Trace that the project saves in files of their own.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct TraceObjects {
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    filters: crate::trace_filter_files::Files,
}

impl TraceObjects {
    fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }
}

impl Default for TraceView {
    fn default() -> Self {
        Self {
            fixed: false,
            columns: TraceColumns::default(),
            preferences: crate::TraceControls::default().preferences(),
            side_tools: false,
            tools_far_edge: false,
            objects: TraceObjects::default(),
        }
    }
}

impl TraceView {
    pub(crate) fn from_trace(trace: &Trace) -> Self {
        Self {
            fixed: trace.mode == TraceMode::Fixed,
            columns: trace.columns.clone(),
            preferences: trace.controls.preferences(),
            side_tools: trace.tool_edge.is_side(),
            tools_far_edge: trace.tool_edge.is_far(),
            objects: TraceObjects::default(),
        }
    }

    fn validate(&self) -> Result<(), String> {
        self.columns.validate().map_err(|error| error.to_string())?;
        workspace_layout::validate_preferences(&self.preferences).map_err(|error| error.to_string())
    }

    pub(crate) fn restore(self, trace: &mut Trace, _comparison: bool) {
        let bookmarks = std::rc::Rc::clone(&trace.bookmarks);
        trace.query.reset();
        *trace = Trace {
            columns: self.columns,
            mode: if self.fixed {
                TraceMode::Fixed
            } else {
                TraceMode::Chronological
            },
            tool_edge: crate::trace_filter_ui::Edge::from_axes(
                self.side_tools,
                self.tools_far_edge,
            ),
            // A new widget starts with the filter editor collapsed (REQ-UX-025);
            // active filters re-open it below so filtering is never hidden.
            filters_open: false,
            bookmarks,
            ..Trace::default()
        };
        trace.controls.restore_preferences(self.preferences);
        trace.filters_open |= crate::has_active_filters(trace);
    }
}

const MAX_TRACES_PER_PAGE: usize = 16;

#[derive(Clone, Default)]
pub(crate) struct Views {
    pub(crate) primary: TraceView,
    pub(crate) comparison: TraceView,
    pub(crate) extras: Vec<(Panel, TraceView)>,
    pub(crate) plot: PlotPreferences,
    pub(crate) graphics: Vec<(Panel, PlotPreferences)>,
    pub(crate) canopen: CanopenPreferences,
}

mod contracts;
mod personal;
pub(crate) use contracts::Contracts;
use personal::{PersonalChanges, PersonalState};
mod j1939;
mod placement;
mod reveal;
mod xcp;
use placement::{NewPage, PageTemplate, Placement};
pub(crate) use xcp::{
    calibration, conversion_dialog, from_a2l, limits, measurement_lists, not_measured,
    parameter_sets, release_idle_indices, searchable_ecus, set_graphics_targets, set_input_values,
    set_measured_signals, take_graphics_additions, take_setup_request, take_signal_removals,
    ArrayInput, EcuMeasurements, EcuRoutes, EcuSetup, InputValue, MeasureInputs, MeasureRequest,
    MeasuredBy, Routes, ShownArray, SignalPlace, VariableSearch, MAX_VARIABLE_RESULTS,
};
use xcp::{ArrayView, XcpView};

#[derive(Clone)]
enum View {
    Trace(Box<TraceView>),
    Plot(PlotPreferences),
    Numeric(PlotPreferences),
    Calibration(PlotPreferences),
    Xy(PlotPreferences),
    Canopen(CanopenPreferences),
    Stateless,
    Inspector,
    Difference,
    MeasurementConfiguration,
    Database(crate::project_ui::DatabaseViewState),
    Xcp(Box<XcpView>),
    XcpArray(Box<ArrayView>),
    J1939(Box<J1939Widget>),
    Scripts,
    WriteConsole,
    Native(NativeWidget),
    Generator(Box<GeneratorWidget>),
    Unavailable(String),
}

/// Presentation of a view with signal bindings.
fn display_kind(view: &View) -> Option<DisplayKind> {
    match view {
        View::Plot(_) => Some(DisplayKind::Graphics),
        View::Numeric(_) => Some(DisplayKind::Numeric),
        View::Calibration(_) => Some(DisplayKind::Calibration),
        View::Xy(_) => Some(DisplayKind::Xy),
        _ => None,
    }
}

#[derive(Clone)]
pub(crate) struct Binding {
    panel: Panel,
    instance: WidgetInstance,
    view: View,
    // Preserve the exact provider payload unless its decoded settings change.
    baseline: String,
    /// Differs from the project default for this person.
    personal: bool,
}

impl Binding {
    pub(crate) fn panel(&self) -> Panel {
        self.panel
    }
    pub(crate) fn title(&self) -> &str {
        &self.instance.title
    }

    pub(crate) fn icon(&self) -> ToolbarIcon {
        widget_icon(&self.instance.kind)
    }

    pub(crate) fn least_text(&self) -> [u16; 2] {
        least_text(&self.instance.kind)
    }

    /// The Interactive Generator of this widget with the widget's identity.
    pub(crate) fn generator(&mut self) -> Option<(&str, &mut GeneratorWidget)> {
        match &mut self.view {
            View::Generator(widget) => Some((&self.instance.id, widget)),
            _ => None,
        }
    }

    pub(crate) fn is_inspector(&self) -> bool {
        matches!(self.view, View::Inspector)
    }

    pub(crate) fn is_difference(&self) -> bool {
        matches!(self.view, View::Difference)
    }

    /// Whether it shows the selected frame of a Trace.
    pub(crate) fn follows_trace(&self) -> bool {
        self.is_inspector() || self.is_difference()
    }

    pub(crate) fn is_trace(&self) -> bool {
        matches!(self.view, View::Trace(_))
    }

    pub(crate) fn is_measurement_configuration(&self) -> bool {
        matches!(self.view, View::MeasurementConfiguration)
    }

    pub(crate) fn database_view(&self) -> Option<&crate::project_ui::DatabaseViewState> {
        match &self.view {
            View::Database(view) => Some(view),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_extra(
        &mut self,
        ui: &mut egui::Ui,
        page: &str,
        snapshot: &Snapshot,
        tx: Option<&crate::capture::TxLink>,
        project: &mut crate::project_ui::ProjectUi,
        plugins: &mut PluginUi,
        console: &mut crate::write_console::Host,
        signals: &crate::signals::SignalWorkspace,
        inspector_source: &mut Panel,
    ) {
        match &mut self.view {
            View::WriteConsole => console.show(ui),
            View::Database(view) => {
                if project.database_configuration(ui, view, signals) {
                    *inspector_source = self.panel;
                }
            }
            View::Xcp(view) => view.show(ui, page, snapshot, project, tx),
            View::XcpArray(view) => view.show(ui, project),
            View::J1939(widget) => widget.show(ui, &self.instance.kind, snapshot, tx),
            View::Scripts => project.show_scripts(ui),
            View::Native(binding) => plugins.render_docked(ui, &self.instance.id, binding),
            View::Unavailable(reason) => {
                ui.heading(&self.instance.title);
                ui.label(reason.as_str());
                ui.label("The original widget type, ID and configuration remain in the project.");
            }
            _ => {
                ui.label("Widget renderer unavailable.");
            }
        }
    }
}

fn encode<T: Serialize>(value: &T) -> Result<String, String> {
    canexus_project::widget_payload::encode(value)
}

fn decode<T: Default + for<'de> Deserialize<'de>>(configuration: &str) -> Result<T, String> {
    if configuration.is_empty() {
        Ok(T::default())
    } else {
        serde_json::from_str(configuration).map_err(|error| error.to_string())
    }
}

pub(crate) fn portable_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err("Empty project-relative signal binding".into());
    }
    let parts: Result<Vec<_>, _> = path
        .components()
        .map(|component| match component {
            Component::Normal(value) => value
                .to_str()
                .filter(|part| !part.contains(['\\', ':']))
                .ok_or("Signal path is not portable"),
            _ => Err("Signal path must be project-relative"),
        })
        .collect();
    Ok(PathBuf::from(parts?.join("/")))
}

/// Folder and channels of a project: what saved settings refer to.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Home {
    pub(crate) directory: PathBuf,
    pub(crate) channels: ChannelNames,
}

impl Home {
    pub(crate) fn of(project: &LoadedProject) -> Self {
        Self {
            directory: project.instance.context().project_dir().to_path_buf(),
            channels: ChannelNames::of(project),
        }
    }

    /// How the project saves the path of one of its files.
    pub(crate) fn stored(&self, path: &Path) -> Result<PathBuf, String> {
        let relative = path.strip_prefix(&self.directory);
        portable_path(relative.map_err(|_| "The file is outside this project")?)
    }

    /// The path of a file from a saved one.
    pub(crate) fn opened(&self, path: &Path) -> Result<PathBuf, String> {
        Ok(self.directory.join(portable_path(path)?))
    }

    /// Whether folder and channels are still those of the project.
    pub(crate) fn is_of(&self, project: &LoadedProject) -> bool {
        self.directory == project.instance.context().project_dir() && self.channels.are_of(project)
    }
}

/// A folder without channels.
#[cfg(test)]
impl<T: AsRef<Path>> From<T> for Home {
    fn from(directory: T) -> Self {
        Self {
            directory: directory.as_ref().to_path_buf(),
            channels: ChannelNames::default(),
        }
    }
}

fn portable_plot(mut value: PlotPreferences, home: &Home) -> Result<PlotPreferences, String> {
    if !value.valid() {
        return Err("Invalid graphics configuration".into());
    }
    for binding in &mut value.bindings {
        let crate::plot::SignalBinding::Dbc(binding) = binding else {
            continue;
        };
        if let Some(path) = &binding.path {
            let relative = path.strip_prefix(&home.directory).map_err(|_| {
                "Graphics uses a DBC outside this project; remove that binding before saving"
            })?;
            binding.path = Some(portable_path(relative)?);
        }
    }
    Ok(value)
}

fn decode_plot(configuration: &str, home: &Home) -> Result<PlotPreferences, String> {
    let mut value: PlotPreferences = home.channels.scope(|| decode(configuration))?;
    for binding in &mut value.bindings {
        let crate::plot::SignalBinding::Dbc(binding) = binding else {
            continue;
        };
        if let Some(path) = &binding.path {
            let relative = portable_path(path)?;
            binding.path = Some(home.directory.join(relative));
        }
    }
    if !value.valid() {
        return Err("Invalid graphics configuration".into());
    }
    Ok(value)
}

fn static_kind(panel: Panel) -> Option<&'static str> {
    Some(match panel {
        Panel::Trace | Panel::ComparisonTrace => "builtin.trace",
        Panel::Inspector => "builtin.inspector",
        Panel::Diagnostics => "builtin.diagnostics",
        Panel::Odx => "builtin.odx",
        Panel::Canopen => "builtin.canopen",
        Panel::Signals => "builtin.signals",
        Panel::Plot => "builtin.graphics",
        Panel::Send => "builtin.send",
        Panel::Trigger => "builtin.trigger",
        Panel::BusStatistics => "builtin.bus_statistics",
        Panel::AccessAudit => "builtin.access_audit",
        Panel::ProjectWidget(_) => return None,
    })
}

fn candidate(kind: &str, used: &HashSet<Panel>) -> Option<Panel> {
    [
        Panel::Diagnostics,
        Panel::Odx,
        Panel::Canopen,
        Panel::Signals,
        Panel::Plot,
        Panel::Send,
        Panel::Trigger,
        Panel::BusStatistics,
        Panel::AccessAudit,
    ]
    .into_iter()
    .find(|panel| static_kind(*panel) == Some(kind) && !used.contains(panel))
}

fn read_view(instance: &WidgetInstance, home: &Home, slot: Option<Panel>) -> Result<View, String> {
    home.channels.scope(|| decode_view(instance, home, slot))
}

fn decode_view(
    instance: &WidgetInstance,
    home: &Home,
    slot: Option<Panel>,
) -> Result<View, String> {
    if instance.configuration_version != 1 {
        return Err("Unsupported widget configuration version".into());
    }
    let config = &instance.configuration;
    match instance.kind.as_str() {
        GENERATOR_KIND => Ok(View::Generator(Box::new(GeneratorWidget::new(
            GeneratorConfig::from_widget(instance)?,
        )))),
        NATIVE_WIDGET_KIND => {
            let binding: NativeWidget =
                serde_json::from_str(config).map_err(|error| error.to_string())?;
            if !binding.valid() {
                return Err("Invalid native plugin widget reference".into());
            }
            Ok(View::Native(binding))
        }
        "builtin.trace" => {
            let mut value: TraceView = decode(config)?;
            let files = std::mem::take(&mut value.objects).filters;
            let opened = |path: &Path| home.opened(path);
            value.preferences.groups.put_files(files, &opened);
            value.validate()?;
            // Match the live renderer's normalization before taking its projection
            // baseline. Keep the original portable WidgetInstance configuration:
            // opening legacy settings must not stage a migration.
            let mut controls = crate::TraceControls::default();
            controls.restore_preferences(value.preferences);
            value.preferences = controls.preferences();
            Ok(View::Trace(Box::new(value)))
        }
        "builtin.measurement_configuration" if config.is_empty() => {
            Ok(View::MeasurementConfiguration)
        }
        "builtin.measurement_configuration" => {
            Err("Measurement Configuration does not accept instance settings".into())
        }
        "builtin.database" if config.is_empty() => Ok(View::Database(Default::default())),
        "builtin.database" => Err("Database does not accept instance settings".into()),
        "builtin.inspector" if config.is_empty() => Ok(View::Inspector),
        "builtin.inspector" => Err("Unsupported Inspector configuration".into()),
        DIFFERENCE_KIND if config.is_empty() => Ok(View::Difference),
        DIFFERENCE_KIND => Err("Frame Difference does not accept instance settings".into()),
        "builtin.graphics" => Ok(View::Plot(decode_plot(config, home)?)),
        "builtin.numeric" => Ok(View::Numeric(decode_plot(config, home)?)),
        "builtin.xcp.calibration" => Ok(View::Calibration(decode_plot(config, home)?)),
        XY_KIND => Ok(View::Xy(decode_plot(config, home)?)),
        "builtin.canopen" if slot.is_some() => {
            let mut value: CanopenPreferences = decode(config)?;
            value.project_dir = Some(home.directory.clone());
            if !value.valid() { return Err("Invalid CANopen configuration".into()); }
            Ok(View::Canopen(value))
        }
        "builtin.xcp.array" => {
            let value: ArrayView = decode(config)?;
            if !value.valid() {
                return Err("Invalid XCP Array configuration".into());
            }
            Ok(View::XcpArray(Box::new(value)))
        }
        kind if kind.starts_with("builtin.xcp.") && builtin(kind).is_some() => {
            let value: XcpView = decode(config)?;
            if !value.valid() { return Err("Invalid XCP identifier configuration".into()); }
            value.open_tool(&instance.kind);
            Ok(View::Xcp(Box::new(value)))
        }
        NETWORK_KIND | DIAGNOSTICS_KIND => {
            let value: J1939View = decode(config)?;
            if !value.valid() {
                return Err("Invalid J1939 widget configuration".into());
            }
            Ok(View::J1939(Box::new(value.into())))
        }
        "builtin.scripts" if config.is_empty() => Ok(View::Scripts),
        "builtin.scripts" => Err("Unsupported Script Manager configuration".into()),
        "builtin.write_console" if config.is_empty() => Ok(View::WriteConsole),
        "builtin.write_console" => Err("Write Console does not accept instance settings".into()),
        _ if slot.is_some() && config.is_empty() => Ok(View::Stateless),
        _ if slot.is_some() => Err("This renderer does not support the saved configuration".into()),
        _ if builtin(&instance.kind).is_some() => Err(
            "No additional full renderer slot is available on this page. Move the widget to another page.".into()
        ),
        _ => Err("Widget provider is not installed or not supported by this desktop build".into()),
    }
}

fn encode_view(view: &View, home: &Home) -> Result<String, String> {
    home.channels.scope(|| view_text(view, home))
}

fn view_text(view: &View, home: &Home) -> Result<String, String> {
    match view {
        View::Trace(value) => {
            let mut value = value.as_ref().clone();
            value.validate()?;
            let stored = |path: &Path| {
                if !path.starts_with(&home.directory) {
                    return Err("Trace uses a DBC outside this project; remove that filter binding before saving".into());
                }
                home.stored(path)
            };
            value.objects.filters = value.preferences.groups.take_files(&stored)?;
            encode(&value)
        }
        View::Plot(value) | View::Numeric(value) | View::Calibration(value) | View::Xy(value) => {
            encode(&portable_plot(value.clone(), home)?)
        }
        View::Canopen(value) => {
            if !value.valid() {
                return Err("Invalid CANopen configuration".into());
            }
            encode(value)
        }
        View::Xcp(value) => encode(&value.portable()),
        View::XcpArray(value) => encode(value),
        View::J1939(value) => encode(&value.view),
        View::Native(value) => encode(value),
        View::Generator(widget) => widget.config().encode(),
        View::Scripts
        | View::WriteConsole
        | View::Stateless
        | View::Inspector
        | View::Difference
        | View::MeasurementConfiguration
        | View::Database(_)
        | View::Unavailable(_) => Ok(String::new()),
    }
}

/// Runtime-only keys are not persisted; the portable widget ID is authoritative.
/// Do not recycle keys during an open project, including after a page move.
#[derive(Clone, Default)]
struct WidgetSlots {
    ids: HashMap<String, u16>,
    next: u32,
}

impl WidgetSlots {
    fn panel(&mut self, id: &str) -> Result<Panel, String> {
        if let Some(&slot) = self.ids.get(id) {
            return Ok(Panel::ProjectWidget(slot));
        }
        let slot = u16::try_from(self.next)
            .map_err(|_| "Widget key space exhausted; reopen the project")?;
        self.next += 1;
        self.ids.insert(id.to_owned(), slot);
        Ok(Panel::ProjectWidget(slot))
    }

    fn retain(&mut self, model: &WorkspaceDefinition) {
        let ids: HashSet<_> = model
            .pages()
            .iter()
            .flat_map(|page| page.widgets.iter().map(|widget| widget.id.as_str()))
            .collect();
        self.ids.retain(|id, _| ids.contains(id.as_str()));
    }

    fn contains(&self, panel: Panel) -> bool {
        matches!(panel, Panel::ProjectWidget(slot) if self.ids.values().any(|&value| value == slot))
    }
}

fn projected_binding(
    instance: WidgetInstance,
    slots: &mut WidgetSlots,
    used: &mut HashSet<Panel>,
    home: &Home,
    allow_trace: bool,
) -> Result<Binding, String> {
    let slot = candidate(&instance.kind, used);
    let view = if instance.kind == "builtin.trace" && !allow_trace {
        View::Unavailable("Trace limit reached (16 per page)".into())
    } else {
        read_view(&instance, home, slot).unwrap_or_else(View::Unavailable)
    };
    let panel = match &view {
        View::Unavailable(_)
        | View::MeasurementConfiguration
        | View::Database(_)
        | View::Inspector
        | View::Difference
        | View::Xcp(_)
        | View::XcpArray(_)
        | View::J1939(_)
        | View::Scripts
        | View::WriteConsole
        | View::Native(_)
        | View::Generator(_)
        | View::Trace(_)
        | View::Plot(_)
        | View::Numeric(_)
        | View::Calibration(_)
        | View::Xy(_) => slots.panel(&instance.id)?,
        _ => slot.ok_or("Widget has no renderer slot")?,
    };
    used.insert(panel);
    let baseline = encode_view(&view, home)?;
    Ok(Binding {
        panel,
        instance,
        view,
        baseline,
        personal: false,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Graph {
    root: Option<String>,
    nodes: Vec<DockNode>,
    floating: Vec<FloatingGroup>,
}

fn import_node(
    page: &WorkspacePage,
    id: &str,
    bindings: &[Binding],
) -> Result<Node<Panel>, String> {
    let node = page
        .nodes
        .iter()
        .find(|node| node.id() == id)
        .ok_or("Missing dock node")?;
    Ok(match node {
        DockNode::Tabs {
            widgets, active, ..
        } => Node::Tabs {
            panels: widgets
                .iter()
                .map(|id| {
                    bindings
                        .iter()
                        .find(|binding| binding.instance.id == *id)
                        .map(Binding::panel)
                        .ok_or("Missing widget binding")
                })
                .collect::<Result<_, _>>()?,
            active: *active,
        },
        DockNode::Split {
            axis,
            ratio_per_mille,
            first,
            second,
            ..
        } => Node::Split {
            axis: match axis {
                DockAxis::Horizontal => SplitAxis::Horizontal,
                DockAxis::Vertical => SplitAxis::Vertical,
            },
            size: SplitSize::Ratio(f32::from(*ratio_per_mille) / 1000.0),
            first: Box::new(import_node(page, first, bindings)?),
            second: Box::new(import_node(page, second, bindings)?),
        },
    })
}

fn export_node(
    node: &Node<Panel>,
    nodes: &mut Vec<DockNode>,
    bindings: &[Binding],
) -> Result<String, String> {
    let id = format!("node-{}", nodes.len());
    // Reserve the identity before descending.
    let index = nodes.len();
    nodes.push(DockNode::Tabs {
        id: id.clone(),
        widgets: Vec::new(),
        active: 0,
    });
    let encoded = match node {
        Node::Tabs { panels, active } => DockNode::Tabs {
            id: id.clone(),
            widgets: panels
                .iter()
                .map(|panel| {
                    bindings
                        .iter()
                        .find(|binding| binding.panel == *panel)
                        .map(|binding| binding.instance.id.clone())
                        .ok_or("Missing widget binding")
                })
                .collect::<Result<_, _>>()?,
            active: *active,
        },
        Node::Split {
            axis,
            size,
            first,
            second,
        } => {
            let SplitSize::Ratio(ratio) = size else {
                return Err(
                    "Fixed-pixel dock splits cannot yet be saved in a portable project layout"
                        .into(),
                );
            };
            if !ratio.is_finite() || !(0.0..=1.0).contains(ratio) {
                return Err("Invalid dock ratio".into());
            }
            DockNode::Split {
                id: id.clone(),
                axis: match axis {
                    SplitAxis::Horizontal => DockAxis::Horizontal,
                    SplitAxis::Vertical => DockAxis::Vertical,
                },
                ratio_per_mille: (ratio * 1000.0).round().clamp(1.0, 999.0) as u16,
                first: export_node(first, nodes, bindings)?,
                second: export_node(second, nodes, bindings)?,
            }
        }
        _ => return Err("This dock node cannot yet be saved in the project layout".into()),
    };
    nodes[index] = encoded;
    Ok(id)
}

fn graph(layout: &Layout<Panel>, bindings: &[Binding]) -> Result<Graph, String> {
    layout.validate().map_err(|error| error.to_string())?;
    let mut nodes = Vec::new();
    let root = layout
        .root
        .as_ref()
        .map(|node| export_node(node, &mut nodes, bindings))
        .transpose()?;
    let mut floating = Vec::new();
    for window in &layout.floating {
        let root = export_node(&window.root, &mut nodes, bindings)?;
        let [_, _, width, height] = window.rect;
        if !width.is_finite() || !height.is_finite() {
            return Err("Invalid floating window dimensions".into());
        }
        floating.push(FloatingGroup {
            root,
            width: width.round().clamp(64.0, 16384.0) as u32,
            height: height.round().clamp(64.0, 16384.0) as u32,
        });
    }
    Ok(Graph {
        root,
        nodes,
        floating,
    })
}

struct Projection {
    layout: Layout<Panel>,
    bindings: Vec<Binding>,
    views: Views,
    graph: Graph,
}

pub(crate) struct DetachedPage {
    pub(crate) window: PageWindow,
    pub(crate) layout: Layout<Panel>,
    pub(crate) bindings: Vec<Binding>,
    pub(crate) canopen: crate::canopen_panel::CanopenPanel,
    pub(crate) inspector_source: Panel,
    pub(crate) maximized: Option<Panel>,
    pub(crate) initial_size: Option<[u32; 2]>,
    pub(crate) initial_position: Option<[i32; 2]>,
    new_page: NewPage,
    graph: Graph,
    views: Views,
}

fn empty_projection() -> Projection {
    Projection {
        layout: Layout {
            root: None,
            floating: Vec::new(),
        },
        bindings: Vec::new(),
        views: Views::default(),
        graph: Graph {
            root: None,
            nodes: Vec::new(),
            floating: Vec::new(),
        },
    }
}

fn root_projection(
    model: &WorkspaceDefinition,
    home: &Home,
    slots: &mut WidgetSlots,
) -> Result<Projection, String> {
    if WindowPlacement::root_has_pages(model) {
        project(active_page(model), home, slots)
    } else {
        Ok(empty_projection())
    }
}

fn build_detached(
    model: &WorkspaceDefinition,
    windows: &WindowPlacement,
    home: &Home,
    slots: &mut WidgetSlots,
    previous: &mut Vec<DetachedPage>,
) -> Result<Vec<DetachedPage>, String> {
    // All projections must succeed before retiring any live window.
    let projections = windows
        .groups()
        .iter()
        .map(|window| {
            let page = model
                .pages()
                .iter()
                .find(|page| page.id == window.active)
                .ok_or("Detached window has no active page")?;
            Ok::<_, String>((window.clone(), project(page, home, slots)?))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(projections
        .into_iter()
        .map(|(window, projection)| {
            let inspector = projection
                .views
                .extras
                .first()
                .map_or(Panel::Trace, |(panel, _)| *panel);
            let mut detached = previous
                .iter()
                .position(|old| old.window.id == window.id)
                .map(|index| previous.remove(index))
                .unwrap_or_else(|| DetachedPage {
                    initial_size: window.size,
                    initial_position: window.position,
                    new_page: NewPage::default(),
                    window: window.clone(),
                    layout: Layout {
                        root: None,
                        floating: Vec::new(),
                    },
                    bindings: Vec::new(),
                    graph: projection.graph.clone(),
                    views: Views::default(),
                    canopen: Default::default(),
                    inspector_source: inspector,
                    maximized: None,
                });
            if detached.window.active != window.active || detached.bindings.is_empty() {
                detached
                    .canopen
                    .restore_view_preferences(projection.views.canopen.clone());
                detached.inspector_source = inspector;
                detached.maximized = None;
            }
            detached.window = window;
            detached.layout = projection.layout;
            detached.bindings = projection.bindings;
            detached.graph = projection.graph;
            detached.views = projection.views;
            if !detached.layout.contains(&detached.inspector_source) {
                detached.inspector_source = inspector;
            }
            detached.maximized = detached
                .maximized
                .filter(|panel| detached.layout.contains(panel));
            detached
        })
        .collect())
}

fn combined_views(mut root: Views, detached: &[DetachedPage]) -> Views {
    for window in detached {
        root.extras.extend(window.views.extras.iter().cloned());
        root.graphics.extend(window.views.graphics.iter().cloned());
    }
    root
}

fn project(
    page: &WorkspacePage,
    home: &Home,
    slots: &mut WidgetSlots,
) -> Result<Projection, String> {
    let mut used = HashSet::new();
    let mut trace_count = 0;
    // Minimized widgets keep their portable instance but get no renderer,
    // view state or subscriptions until restored.
    let bindings = page
        .widgets
        .iter()
        .filter(|instance| !page.minimized.contains(&instance.id))
        .cloned()
        .map(|instance| {
            if instance.kind == "builtin.trace" {
                trace_count += 1;
            }
            projected_binding(
                instance,
                slots,
                &mut used,
                home,
                trace_count <= MAX_TRACES_PER_PAGE,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut views = Views::default();
    for binding in &bindings {
        match (&binding.view, binding.panel) {
            (View::Trace(value), panel) => views.extras.push((panel, value.as_ref().clone())),
            (
                View::Plot(value)
                | View::Numeric(value)
                | View::Calibration(value)
                | View::Xy(value),
                panel,
            ) => views.graphics.push((panel, value.clone())),
            (View::Canopen(value), Panel::Canopen) => views.canopen = value.clone(),
            _ => {}
        }
    }
    let root = page
        .root
        .as_ref()
        .map(|id| import_node(page, id, &bindings))
        .transpose()?;
    let floating = page
        .floating_groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            Ok::<_, String>(Floating {
                id: index as u64 + 1,
                root: import_node(page, &group.root, &bindings)?,
                rect: [
                    48.0 + index as f32 * 16.0,
                    64.0 + index as f32 * 16.0,
                    group.width as f32,
                    group.height as f32,
                ],
                native: None,
                monitor: None,
                monitor_size: None,
                minimized: false,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let layout = Layout { root, floating };
    let graph = graph(&layout, &bindings)?;
    Ok(Projection {
        layout,
        bindings,
        views,
        graph,
    })
}

fn empty_page(id: &str, name: &str) -> WorkspacePage {
    WorkspacePage {
        id: id.into(),
        name: name.into(),
        floating: false,
        root: None,
        widgets: Vec::new(),
        nodes: Vec::new(),
        floating_groups: Vec::new(),
        minimized: Vec::new(),
        anchors: Vec::new(),
    }
}

fn widget(id: &str, kind: &str, title: &str) -> WidgetInstance {
    WidgetInstance {
        id: id.into(),
        kind: kind.into(),
        title: title.into(),
        configuration_version: 1,
        configuration: String::new(),
    }
}

#[cfg(test)]
fn tabs(id: &str, widgets: &[&str]) -> DockNode {
    DockNode::Tabs {
        id: id.into(),
        widgets: widgets.iter().map(|id| (*id).into()).collect(),
        active: 0,
    }
}

#[cfg(test)]
fn tab_page(id: &str, name: &str, widgets: Vec<WidgetInstance>) -> WorkspacePage {
    let ids = widgets
        .iter()
        .map(|widget| widget.id.as_str())
        .collect::<Vec<_>>();
    let root = tabs("root", &ids);
    WorkspacePage {
        root: Some("root".into()),
        widgets,
        nodes: vec![root],
        ..empty_page(id, name)
    }
}

/// Page file stem of the XCP page template; `xcp-2`, ... when taken.
const XCP_PAGE_ID: &str = "xcp";

/// Editable XCP page template: Symbol Explorer on the left, DAQ Configuration
/// in the centre, session and monitoring tools below.
/// Every widget is an ordinary catalog instance with fresh IDs; the page is
/// saved like any other page and nothing connects or transmits on creation.
fn xcp_workspace_page(id: &str) -> Result<WorkspacePage, String> {
    let mut widgets = Vec::new();
    let mut add = |kind: &str| -> Result<String, String> {
        let entry = builtin(kind).ok_or("Unknown XCP widget kind")?;
        let mut instance = widget("", kind, entry.label);
        instance.id = fresh_id()?;
        let id = instance.id.clone();
        widgets.push(instance);
        Ok(id)
    };
    // Pages hold what is looked at: variables, plots, values and parameters. ECU
    // setup lives in the Measurement setup dialog, the DAQ list follows the
    // plots, and session, packet and DAQ widgets are optional expert tools
    // from the widget catalog (DEV-DEC-056).
    let symbols = add("builtin.xcp.symbols")?;
    let plot = add("builtin.graphics")?;
    let values = add("builtin.numeric")?;
    let calibration = add("builtin.xcp.calibration")?;
    let group = |id: &str, widgets: Vec<String>| DockNode::Tabs {
        id: id.into(),
        widgets,
        active: 0,
    };
    Ok(WorkspacePage {
        root: Some("root".into()),
        widgets,
        nodes: vec![
            DockNode::Split {
                id: "root".into(),
                axis: DockAxis::Horizontal,
                ratio_per_mille: 280,
                first: "explorer".into(),
                second: "measurement".into(),
            },
            group("explorer", vec![symbols]),
            DockNode::Split {
                id: "measurement".into(),
                axis: DockAxis::Vertical,
                ratio_per_mille: 680,
                first: "plot".into(),
                second: "lower".into(),
            },
            group("plot", vec![plot]),
            DockNode::Split {
                id: "lower".into(),
                axis: DockAxis::Horizontal,
                ratio_per_mille: 400,
                first: "values".into(),
                second: "calibration".into(),
            },
            group("values", vec![values]),
            group("calibration", vec![calibration]),
        ],
        ..empty_page(id, "XCP Workspace")
    })
}

/// Representative multi-page fixture for renderer and lifecycle regressions.
#[cfg(test)]
pub(crate) fn sample_project_workspace() -> Result<WorkspaceDefinition, String> {
    let analysis = WorkspacePage {
        root: Some("root".into()),
        widgets: vec![
            widget("trace-1", "builtin.trace", "Trace"),
            widget("trace-2", "builtin.trace", "Comparison Trace"),
            widget("inspector-1", "builtin.inspector", "Inspector"),
            widget("signals-1", "builtin.signals", "Signal Explorer"),
            widget("stats-1", "builtin.bus_statistics", "Bus Statistics"),
            widget("send-1", "builtin.send", "Transmit"),
            widget("trigger-1", "builtin.trigger", "Trigger"),
        ],
        nodes: vec![
            DockNode::Split {
                id: "root".into(),
                axis: DockAxis::Horizontal,
                ratio_per_mille: 730,
                first: "traces".into(),
                second: "tools".into(),
            },
            DockNode::Split {
                id: "traces".into(),
                axis: DockAxis::Vertical,
                ratio_per_mille: 550,
                first: "primary".into(),
                second: "comparison".into(),
            },
            tabs("primary", &["trace-1"]),
            tabs("comparison", &["trace-2", "signals-1"]),
            tabs("tools", &["inspector-1", "stats-1", "send-1", "trigger-1"]),
        ],
        ..empty_page("analysis", "Analysis")
    };
    WorkspaceDefinition::new(
        "analysis".into(),
        vec![
            analysis,
            tab_page(
                "measurement",
                "Measurement",
                vec![
                    widget("graphics-1", "builtin.graphics", "Graphics"),
                    widget("signals-2", "builtin.signals", "Signal Explorer"),
                ],
            ),
            tab_page(
                "xcp",
                "XCP",
                vec![
                    widget("xcp-1", "builtin.xcp.daq", "DAQ Configuration"),
                    widget("xcp-2", "builtin.xcp.session", "XCP Session Manager"),
                ],
            ),
            tab_page(
                "canopen",
                "CANopen",
                vec![widget(
                    "canopen-1",
                    "builtin.canopen",
                    "CANopen Network Explorer",
                )],
            ),
            tab_page(
                "diagnostics",
                "Diagnostics",
                vec![widget(
                    "diagnostics-1",
                    "builtin.diagnostics",
                    "Diagnostics",
                )],
            ),
        ],
    )
    .map_err(|error| error.to_string())
}

// The portable model requires an active page. This private, empty sentinel is
// never shown, persisted or used for navigation; the first user-named page
// replaces it. Existing saved pages are projected unchanged.
fn unconfigured_workspace() -> Result<WorkspaceDefinition, String> {
    WorkspaceDefinition::new(
        "workspace".into(),
        vec![empty_page("workspace", "Workspace")],
    )
    .map_err(|error| error.to_string())
}

fn active_page(model: &WorkspaceDefinition) -> &WorkspacePage {
    model
        .pages()
        .iter()
        .find(|page| page.id == model.active_page())
        .expect("validated active page")
}

fn fresh_id() -> Result<String, String> {
    canexus_project::new_workspace_id()
}

fn target_tabs(page: &WorkspacePage) -> String {
    page.nodes
        .iter()
        .find_map(|node| match node {
            DockNode::Tabs { id, .. } => Some(id.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "root".into())
}

/// A drag carries the stable page identity, never an index into a mutable list.
#[derive(Clone)]
enum PageDrop {
    Page(String),
    Widget(WidgetTabDrag),
}

/// A transfer is scoped to the page from which the user initiated the drag.
#[derive(Clone)]
struct WidgetTabDrag {
    source: String,
    widget: String,
}

fn reorder_page_on_tab(
    model: &WorkspaceDefinition,
    source: &str,
    target: &str,
) -> Option<WorkspaceCommand> {
    let source_index = model.pages().iter().position(|page| page.id == source)?;
    let target_index = model.pages().iter().position(|page| page.id == target)?;
    (source_index != target_index).then(|| WorkspaceCommand::ReorderPage {
        page: source.to_owned(),
        index: target_index,
    })
}

/// Why `widget` cannot be added to `target`; `total` counts all pages.
fn capacity_reason(
    total: usize,
    widget: &WidgetInstance,
    target: &WorkspacePage,
) -> Option<&'static str> {
    if total >= MAX_WORKSPACE_WIDGETS {
        Some("The project has the maximum number of widgets.")
    } else if widget_room(widget, target) {
        None
    } else if widget.kind == "builtin.trace" {
        Some("The page has the maximum number of Traces.")
    } else {
        Some("This widget is already on the page.")
    }
}

fn widget_room(widget: &WidgetInstance, target: &WorkspacePage) -> bool {
    let count = target
        .widgets
        .iter()
        .filter(|item| item.kind == widget.kind)
        .count();
    match widget.kind.as_str() {
        "builtin.trace" => count < MAX_TRACES_PER_PAGE,
        "builtin.inspector"
        | DIFFERENCE_KIND
        | "builtin.graphics"
        | "builtin.numeric"
        | XY_KIND
        | "builtin.xcp.calibration"
        | "builtin.xcp.array"
        | "builtin.xcp.symbols"
        | "builtin.xcp.daq"
        | "builtin.xcp.session"
        | "builtin.xcp.packets"
        | "builtin.xcp.preview"
        | "builtin.xcp.virtual_ecu"
        | "builtin.measurement_configuration"
        | "builtin.database"
        | "builtin.scripts"
        | GENERATOR_KIND
        | NETWORK_KIND
        | DIAGNOSTICS_KIND => true,
        _ => count == 0 || builtin(&widget.kind).is_none(),
    }
}

/// Resolve against the current model, not the snapshot at drag start.
fn move_widget_on_tab(
    model: &WorkspaceDefinition,
    windows: &WindowPlacement,
    drag: &WidgetTabDrag,
    target: &str,
) -> Option<WorkspaceCommand> {
    if !windows.visible_source(model, &drag.source) || drag.source == target {
        return None;
    }
    let source = model.pages().iter().find(|page| page.id == drag.source)?;
    let target = model.pages().iter().find(|page| page.id == target)?;
    let widget = source
        .widgets
        .iter()
        .find(|widget| widget.id == drag.widget)?;
    widget_room(widget, target).then(|| WorkspaceCommand::MoveWidget {
        widget: widget.id.clone(),
        page: target.id.clone(),
        tabs: target_tabs(target),
    })
}

/// Actions from any Page tab strip. All mutations run through the same App
/// transaction and capture-before-change path.
pub(crate) enum PageAction {
    Workspace(WorkspaceCommand),
    Window(WindowCommand),
    /// Insert the editable XCP page template (REQ-XCP-UX-001) and select it.
    AddXcpWorkspace,
    /// Duplicate a widget next to the original on its own page.
    DuplicateWidget(String),
    /// Dock a minimized widget again, where it was when minimized if possible.
    RestoreWidget(String),
    /// Show a widget: its page, docked and in front.
    Reveal(String),
    /// Show J1939 Diagnostics for an ECU on the page of this widget.
    J1939Diagnostics(String, OpenDiagnostics),
    /// Ask for a widget name or a delete confirmation; changes nothing yet.
    Dialog(WidgetDialog),
    /// Make the personal view of this page the default for everybody.
    PublishView(String),
    /// Give up the personal view of a page.
    ResetPage(String),
    /// Give up the personal view of a widget.
    ResetWidget(String),
}

/// Modal widget dialogs, shown once per frame by the main window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WidgetDialog {
    Rename {
        widget: String,
        draft: String,
    },
    /// Moves or copies the widget to the page `target`.
    Move {
        widget: String,
        target: String,
    },
    Delete {
        widget: String,
    },
}

impl WidgetDialog {
    pub(crate) fn widget(&self) -> &str {
        match self {
            Self::Rename { widget, .. } | Self::Move { widget, .. } | Self::Delete { widget } => {
                widget
            }
        }
    }
}

#[cfg(test)]
fn tabs_of<'a>(page: &'a WorkspacePage, widget: &str) -> Option<(&'a str, &'a [String])> {
    page.nodes.iter().find_map(|node| match node {
        DockNode::Tabs { id, widgets, .. } if widgets.iter().any(|w| w == widget) => {
            Some((id.as_str(), widgets.as_slice()))
        }
        _ => None,
    })
}

/// Render a pending widget dialog in the viewport of `ctx`. Returns the
/// confirmed workspace command: a rename, or the explicit permanent deletion.
pub(crate) fn show_widget_dialog(
    pending: &mut Option<WidgetDialog>,
    model: &WorkspaceDefinition,
    ctx: &egui::Context,
) -> Option<WorkspaceCommand> {
    let dialog = pending.as_mut()?;
    let widget = dialog.widget().to_owned();
    let Some(instance) = model
        .pages()
        .iter()
        .flat_map(|page| &page.widgets)
        .find(|instance| instance.id == widget)
        .cloned()
    else {
        *pending = None;
        return None;
    };
    let mut command = None;
    let mut close = false;
    let modal = egui::Modal::new(egui::Id::unique("widget-dialog").with(&widget)).show(ctx, |ui| {
        ui.set_min_width(320.0);
        match dialog {
            WidgetDialog::Rename { draft, .. } => {
                ui.heading("Rename widget");
                let field = ds::text_field(
                    ui,
                    "Widget name",
                    egui::TextEdit::singleline(draft).char_limit(256),
                    false,
                );
                if !field.has_focus() && ui.memory(|memory| memory.focused().is_none()) {
                    field.request_focus();
                }
                let title = draft.trim().to_owned();
                let valid = valid_widget_title(&title);
                if !valid {
                    ds::note(ui, "Enter a nonempty name of at most 256 bytes.");
                }
                let changed = valid && title != instance.title;
                let enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
                ui.add_space(design_system::Spacing::GutterSm.points());
                ui.horizontal(|ui| {
                    if (ds::button(ui, ButtonKind::Primary, "Rename", changed).clicked() || enter)
                        && changed
                    {
                        command = Some(WorkspaceCommand::RenameWidget {
                            widget: widget.clone(),
                            title,
                        });
                    }
                    close |= ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked();
                });
            }
            WidgetDialog::Move { target, .. } => {
                (command, close) = move_widget_contents(ui, model, &instance, target);
            }
            WidgetDialog::Delete { .. } => {
                ui.heading("Delete widget?");
                ui.label(format!(
                    "\"{}\" and its settings are removed from the page. Minimize keeps a \
                         widget instead. The page file changes when the project is saved.",
                    instance.title
                ));
                ui.add_space(design_system::Spacing::GutterSm.points());
                ui.horizontal(|ui| {
                    if ds::icon_button(
                        ui,
                        ButtonKind::Destructive,
                        ToolbarIcon::Delete,
                        "Delete widget",
                        true,
                    )
                    .clicked()
                    {
                        command = Some(WorkspaceCommand::RemoveWidget {
                            widget: widget.clone(),
                        });
                    }
                    let cancel = ds::button(ui, ButtonKind::Secondary, "Cancel", true);
                    // Keyboard focus starts on the safe choice. A focused widget also
                    // keeps Escape in egui's input, so Escape cancels like the button.
                    if ui.memory(|memory| memory.focused().is_none()) {
                        cancel.request_focus();
                    }
                    close |= cancel.clicked();
                });
            }
        }
    });
    if close || command.is_some() || modal.should_close() {
        *pending = None;
    }
    command
}

/// Body of the "Move widget" dialog: the keyboard way to another page.
/// Returns the confirmed command and whether the dialog was cancelled.
fn move_widget_contents(
    ui: &mut egui::Ui,
    model: &WorkspaceDefinition,
    instance: &WidgetInstance,
    target: &mut String,
) -> (Option<WorkspaceCommand>, bool) {
    let mut command = None;
    let mut cancelled = false;
    ui.heading("Move widget");
    let source = model
        .pages()
        .iter()
        .find(|page| page.widgets.iter().any(|widget| widget.id == instance.id));
    let others: Vec<_> = model
        .pages()
        .iter()
        .filter(|page| source.is_some_and(|source| source.id != page.id))
        .collect();
    if others.is_empty() {
        ds::note(
            ui,
            "The project has no other page. Create one with + first.",
        );
    } else {
        ui.label(format!("\"{}\" to page:", instance.title));
        if others.iter().all(|page| &page.id != target) {
            target.clone_from(&others[0].id);
        }
        egui::ScrollArea::vertical()
            .id_salt("move-widget-target")
            .max_height(INLINE_CHOICE_HEIGHT)
            .show(ui, |ui| {
                for page in &others {
                    let choice = ui.radio_value(target, page.id.clone(), &page.name);
                    if ui.memory(|memory| memory.focused().is_none()) {
                        choice.request_focus();
                    }
                }
            });
    }
    let target = others.iter().find(|page| &page.id == target);
    let room = target.is_some_and(|page| widget_room(instance, page));
    let total: usize = model.pages().iter().map(|page| page.widgets.len()).sum();
    if target.is_some() && !room {
        ds::note(ui, "This page already has a widget of this kind.");
    }
    ui.add_space(design_system::Spacing::GutterSm.points());
    ui.horizontal(|ui| {
        let moved = ds::button(ui, ButtonKind::Primary, "Move", room).clicked();
        let copied = ds::button(
            ui,
            ButtonKind::Secondary,
            "Copy",
            room && total < MAX_WORKSPACE_WIDGETS,
        )
        .on_hover_text("Keep this widget and put a copy on the other page.")
        .clicked();
        if let Some(target) = target {
            if moved {
                command = Some(WorkspaceCommand::MoveWidget {
                    widget: instance.id.clone(),
                    page: target.id.clone(),
                    tabs: target_tabs(target),
                });
            } else if copied {
                match fresh_id() {
                    Ok(new_id) => {
                        command = Some(WorkspaceCommand::DuplicateWidget {
                            widget: instance.id.clone(),
                            new_id,
                            title: instance.title.clone(),
                            page: target.id.clone(),
                            tabs: target_tabs(target),
                        });
                    }
                    Err(error) => {
                        ui.label(error);
                    }
                }
            }
        }
        cancelled = ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked();
    });
    (command, cancelled)
}

/// Validate a draft against the portable workspace label contract.
fn valid_widget_title(title: &str) -> bool {
    !title.trim().is_empty() && title.len() <= 256 && !title.chars().any(char::is_control)
}

/// Shared "More" menu entries of a widget: rename, duplicate, move and the only
/// path to permanent deletion. Used by the tab strip, the maximized chrome
/// row and the minimized-widget toolbar.
fn widget_more_entries(
    ui: &mut egui::Ui,
    widget: &WidgetInstance,
    minimized: bool,
    personal: bool,
) -> Option<PageAction> {
    let mut action = None;
    if minimized
        && ui
            .add(icon_button(ToolbarIcon::Restore, "Restore widget"))
            .clicked()
    {
        action = Some(PageAction::RestoreWidget(widget.id.clone()));
        ui.close();
    }
    if ui.add(icon_button(ToolbarIcon::Edit, "Rename…")).clicked() {
        action = Some(PageAction::Dialog(WidgetDialog::Rename {
            widget: widget.id.clone(),
            draft: widget.title.clone(),
        }));
        ui.close();
    }
    if ui
        .add(icon_button(ToolbarIcon::Copy, "Duplicate"))
        .clicked()
    {
        action = Some(PageAction::DuplicateWidget(widget.id.clone()));
        ui.close();
    }
    if ui
        .add(icon_button(ToolbarIcon::Detach, "Move to page…"))
        .on_hover_text("Move or copy this widget to another page")
        .clicked()
    {
        action = Some(PageAction::Dialog(WidgetDialog::Move {
            widget: widget.id.clone(),
            target: String::new(),
        }));
        ui.close();
    }
    if ui
        .add_enabled(
            personal,
            icon_button(ToolbarIcon::Reset, "Reset to project default"),
        )
        .on_hover_text("Discard your own position and view settings of this widget")
        .on_disabled_hover_text("This widget shows the project default")
        .clicked()
    {
        action = Some(PageAction::ResetWidget(widget.id.clone()));
        ui.close();
    }
    ui.separator();
    if ui
        .add(icon_button(ToolbarIcon::Delete, "Delete widget…"))
        .on_hover_text("Permanently remove this widget and its settings from the page")
        .clicked()
    {
        action = Some(PageAction::Dialog(WidgetDialog::Delete {
            widget: widget.id.clone(),
        }));
        ui.close();
    }
    action
}

/// Toolbar of the page's minimized widgets. A click restores a widget; its
/// context menu offers the shared widget actions. A widget in `sending` shows
/// that it still transmits (REQ-UX-028). Hidden when empty.
fn minimized_toolbar(
    ui: &mut egui::Ui,
    page: &WorkspacePage,
    personal: &PersonalChanges,
    sending: &ActiveJobs,
) -> Option<PageAction> {
    if page.minimized.is_empty() {
        return None;
    }
    let mut action = None;
    egui::ScrollArea::horizontal()
        .id_salt(("minimized-widgets", &page.id))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.weak("Minimized");
                for id in &page.minimized {
                    let Some(widget) = page.widgets.iter().find(|widget| &widget.id == id) else {
                        continue;
                    };
                    ui.push_id(id, |ui| {
                        let chip = ui
                            .add(icon_button(widget_icon(&widget.kind), &widget.title))
                            .on_hover_text(
                                "Click to restore this widget; right-click for more actions",
                            );
                        if chip.clicked() {
                            action = Some(PageAction::RestoreWidget(widget.id.clone()));
                        }
                        ds::form_context_menu(&chip, |ui| {
                            if let Some(chosen) = widget_more_entries(ui, widget, true, personal.widget(id)) {
                                action = Some(chosen);
                            }
                        });
                        if let Some(jobs) = sending.get(id) {
                            let text = format!("Sending ({jobs})");
                            ds::status(ui, StatusKind::Success, &text).on_hover_text(
                                "This widget keeps sending while it is minimized. Restore it to stop its frames, or use Measurement > Stop all transmission.",
                            );
                        }
                    });
                }
            });
        });
    action
}

fn drop_on_page(
    model: &WorkspaceDefinition,
    windows: &WindowPlacement,
    drop: &PageDrop,
    target: &str,
) -> Option<PageAction> {
    match drop {
        PageDrop::Page(source) => {
            if source == target {
                return None;
            }
            let source_window = windows.window_for(source);
            let target_window = windows.window_for(target);
            if source_window == target_window {
                reorder_page_on_tab(model, source, target).map(PageAction::Workspace)
            } else {
                Some(PageAction::Window(WindowCommand::Move {
                    page: source.clone(),
                    target: target_window.map_or(WindowTarget::Main, WindowTarget::Existing),
                    onto: Some(target.to_owned()),
                }))
            }
        }
        PageDrop::Widget(source) => {
            move_widget_on_tab(model, windows, source, target).map(PageAction::Workspace)
        }
    }
}

fn window_menu(ui: &mut egui::Ui, page: &str, windows: &WindowPlacement) -> Option<WindowCommand> {
    let source = windows.window_for(page);
    let mut command = None;
    if source.is_some()
        && ui
            .add(icon_button(ToolbarIcon::Dock, "Return page to main window"))
            .clicked()
    {
        command = Some(WindowCommand::Move {
            page: page.to_owned(),
            target: WindowTarget::Main,
            onto: None,
        });
        ui.close();
    }
    if ui
        .add(icon_button(
            ToolbarIcon::Detach,
            "Detach page to new window",
        ))
        .clicked()
    {
        command = Some(WindowCommand::Move {
            page: page.to_owned(),
            target: WindowTarget::New,
            onto: None,
        });
        ui.close();
    }
    for target in windows.groups() {
        if Some(target.id) == source {
            continue;
        }
        if ui
            .button(format!("Move page to window {}", target.id))
            .clicked()
        {
            command = Some(WindowCommand::Move {
                page: page.to_owned(),
                target: WindowTarget::Existing(target.id),
                onto: None,
            });
            ui.close();
        }
    }
    command
}

/// Shared page creation form. The originating host owns the transaction.
/// Bounded height of an inline choice list inside a menu, in logical points.
const INLINE_CHOICE_HEIGHT: f32 = 160.0;

/// Minimum width kept for page tabs before the page actions collapse.
const MIN_TAB_WIDTH: f32 = 240.0;
/// Width reserved for the collapsed `Page` overflow button.
const OVERFLOW_WIDTH: f32 = 84.0;

/// Width split of a page strip row between tabs and right-aligned actions.
struct ActionBudget {
    id: egui::Id,
    collapsed: bool,
    measure: bool,
    tabs_width: f32,
}

impl ActionBudget {
    /// Plan the row from the previously measured width of the full action group.
    fn new(ui: &egui::Ui, id: egui::Id, collapsible: bool) -> Self {
        let spacing = ui.spacing().item_spacing.x;
        let plus = ui.spacing().interact_size.y + spacing;
        let available = ui.available_width();
        let full = ui.ctx().data(|d| d.get_temp::<f32>(id)).unwrap_or(520.0);
        let collapsed = collapsible && available - plus - full - spacing < MIN_TAB_WIDTH;
        let actions = if !collapsible {
            0.0
        } else if collapsed {
            OVERFLOW_WIDTH
        } else {
            full
        };
        Self {
            id,
            collapsed,
            measure: collapsible && !collapsed,
            tabs_width: (available - plus - actions - spacing).max(0.0),
        }
    }

    /// Render the actions right-aligned in the remaining row width.
    fn show(self, ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
        // A scope with an explicit rectangle never triggers the wrapping of the
        // chrome row, unlike a nested allocation spanning the remaining width.
        let start = ui.cursor().min;
        let rect = egui::Rect::from_min_max(
            start,
            egui::pos2(
                ui.max_rect().right().max(start.x),
                start.y + ui.spacing().interact_size.y,
            ),
        );
        let width = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
                |ui| {
                    contents(ui);
                    ui.min_rect().width()
                },
            )
            .inner;
        if self.measure {
            let width = width + ui.spacing().item_spacing.x;
            ui.ctx().data_mut(|d| d.insert_temp(self.id, width));
        }
    }
}

/// The one menu button of a page strip. Its fields stay open on a click.
fn page_actions_menu(ui: &mut egui::Ui, page: &str, contents: impl FnOnce(&mut egui::Ui)) {
    let menu = ds::form_menu(ui, icon_atom(ToolbarIcon::More, BUTTON_ICON_SIZE), contents);
    menu.response
        .on_hover_text(format!(
            "Page {page}: rename, duplicate, move, detach or delete"
        ))
        .accessible_name("Page actions");
}

/// File name proposed for a page title: lowercase ASCII words joined by `-`.
/// Empty if the title has no usable character; the user can edit it.
pub(crate) fn page_file_name(title: &str) -> String {
    let mut name = String::new();
    for character in title.chars().flat_map(char::to_lowercase) {
        let mut buffer = [0; 4];
        let text = match character {
            'ä' => "ae",
            'ö' => "oe",
            'ü' => "ue",
            'ß' => "ss",
            'a'..='z' => &*character.encode_utf8(&mut buffer),
            '0'..='9' | '_' if !name.is_empty() => &*character.encode_utf8(&mut buffer),
            _ if name.is_empty() || name.ends_with('-') => "",
            _ => "-",
        };
        if name.len() + text.len() > 64 {
            break;
        }
        name.push_str(text);
    }
    name.truncate(name.trim_end_matches('-').len());
    name
}

fn create_page_menu(
    ui: &mut egui::Ui,
    model: Option<&WorkspaceDefinition>,
    new: &mut NewPage,
) -> Option<WorkspacePage> {
    let mut created = None;
    let focus_id = ui.make_persistent_id("page-create-initial-focus");
    let menu = ds::form_menu(ui, "+", |ui| {
        ui.strong("New page");
        // The file name follows the title until the user edits it.
        let follows = new.name == page_file_name(&new.title);
        let title_field = ds::text_field(
            ui,
            "Display title",
            egui::TextEdit::singleline(&mut new.title)
                .char_limit(128)
                .hint_text("Engine analysis"),
            false,
        );
        if follows && title_field.changed() {
            new.name = page_file_name(&new.title);
        }
        // Type immediately after opening; focus is requested once per opening.
        let focused_once = ui
            .ctx()
            .data(|data| data.get_temp::<bool>(focus_id))
            .is_some();
        if !focused_once {
            title_field.request_focus();
            ui.ctx().data_mut(|data| data.insert_temp(focus_id, true));
        }
        let name_field = ds::text_field(
            ui,
            "Page file name",
            egui::TextEdit::singleline(&mut new.name)
                .char_limit(64)
                .hint_text("engine-analysis"),
            false,
        );
        ui.label("Start with");
        for template in PageTemplate::ALL {
            let label = format!("{}: {}", template.label(), template.contents());
            if ui.radio_value(&mut new.template, template, label).clicked()
                && (new.title.trim().is_empty()
                    || PageTemplate::ALL
                        .iter()
                        .any(|other| other.title() == new.title))
            {
                // Propose a name, but never replace one the user typed.
                let follows = new.name == page_file_name(&new.title);
                new.title = template.title().to_owned();
                if follows {
                    new.name = page_file_name(&new.title);
                }
            }
        }
        let valid = canexus_project::valid_page_name(&new.name);
        let duplicate =
            model.is_some_and(|model| model.pages().iter().any(|page| page.id == new.name));
        let page_count = model.map_or(0, |model| model.pages().len());
        if duplicate {
            ds::status(ui, StatusKind::Error, "This page file name already exists.");
        } else if !valid && !new.name.is_empty() {
            ds::status(
                ui,
                StatusKind::Warning,
                "Use lowercase letters, digits, - and _. Start with a letter.",
            );
        }
        let can_create = valid && !duplicate && page_count < MAX_WORKSPACE_PAGES;
        let submitted = (name_field.lost_focus() || title_field.lost_focus())
            && ui.input(|input| input.key_pressed(egui::Key::Enter));
        if ds::button(ui, ButtonKind::Primary, "Create page", can_create).clicked()
            || (submitted && can_create)
        {
            let title = match new.title.trim() {
                "" => new.name.as_str(),
                title => title,
            };
            match new.template.page(&new.name, title) {
                Ok(page) => {
                    created = Some(page);
                    *new = NewPage::default();
                    ui.close();
                }
                Err(error) => {
                    ds::status(ui, StatusKind::Error, &error);
                }
            }
        }
    });
    if menu.inner.is_none() {
        // Closed: the next opening focuses the title field again.
        ui.ctx().data_mut(|data| data.remove::<bool>(focus_id));
    }
    menu.response.on_hover_text("Create page");
    created
}

/// Menu drafts are local to the individual page and popup, never shared across tabs.
#[derive(Clone)]
struct PageMenuDraft {
    title: String,
    file: String,
    copy: String,
}

fn page_menu(
    ui: &mut egui::Ui,
    page: &WorkspacePage,
    model: &WorkspaceDefinition,
    windows: &WindowPlacement,
    personal: &PersonalChanges,
) -> Option<PageAction> {
    let draft_id = ui.make_persistent_id(("page-menu-draft", &page.id));
    let mut draft = ui
        .ctx()
        .data_mut(|data| data.get_temp::<PageMenuDraft>(draft_id))
        .unwrap_or_else(|| PageMenuDraft {
            title: page.name.clone(),
            file: page.id.clone(),
            copy: String::new(),
        });
    let mut action = None;
    ds::icon_menu(ui, ToolbarIcon::Edit, "Rename", |ui| {
        ds::text_field(
            ui,
            "Display title",
            egui::TextEdit::singleline(&mut draft.title).char_limit(128),
            false,
        );
        if ds::button(
            ui,
            ButtonKind::Primary,
            "Rename display title",
            !draft.title.trim().is_empty() && draft.title != page.name,
        )
        .clicked()
        {
            action = Some(PageAction::Workspace(WorkspaceCommand::RenamePage {
                page: page.id.clone(),
                name: draft.title.trim().to_owned(),
            }));
            ui.close();
        }
        ui.separator();
        ui.collapsing("Page file identity", |ui| {
            let valid = canexus_project::valid_page_name(&draft.file)
                && model.pages().iter().all(|other| other.id != draft.file);
            let invalid = draft.file != page.id && !valid;
            ds::text_field(
                ui,
                "Page file name",
                egui::TextEdit::singleline(&mut draft.file).char_limit(64),
                invalid,
            );
            if ds::button(ui, ButtonKind::Primary, "Rename page file", valid).clicked() {
                action = Some(PageAction::Workspace(WorkspaceCommand::RenamePageFile {
                    page: page.id.clone(),
                    new_id: draft.file.clone(),
                }));
                ui.close();
            }
        });
    });
    let supported = page.widgets.iter().all(|widget| {
        widget.configuration_version == 1
            && (widget.kind == NATIVE_WIDGET_KIND || builtin(&widget.kind).is_some())
    });
    let widget_count: usize = model.pages().iter().map(|page| page.widgets.len()).sum();
    ui.add_enabled_ui(
        supported
            && model.pages().len() < MAX_WORKSPACE_PAGES
            && widget_count + page.widgets.len() <= MAX_WORKSPACE_WIDGETS,
        |ui| {
            ds::icon_menu(ui, ToolbarIcon::Copy, "Duplicate page", |ui| {
                let valid = canexus_project::valid_page_name(&draft.copy)
                    && model.pages().iter().all(|other| other.id != draft.copy);
                let invalid = !draft.copy.is_empty() && !valid;
                ds::text_field(
                    ui,
                    "New page file name (required)",
                    egui::TextEdit::singleline(&mut draft.copy).char_limit(64),
                    invalid,
                );
                if ds::button(ui, ButtonKind::Primary, "Create copy", valid).clicked() {
                    let ids = page
                        .widgets
                        .iter()
                        .map(|widget| fresh_id().map(|id| (widget.id.clone(), id)))
                        .collect::<Result<Vec<_>, _>>();
                    match ids {
                        Ok(widget_ids) => {
                            action = Some(PageAction::Workspace(WorkspaceCommand::DuplicatePage {
                                page: page.id.clone(),
                                id: draft.copy.clone(),
                                name: draft.copy.clone(),
                                widget_ids,
                            }));
                            ui.close();
                        }
                        Err(error) => {
                            ui.label(error);
                        }
                    }
                }
            })
            .response
            .on_disabled_hover_text("Unsupported widget provider or workspace limit reached");
        },
    );
    ui.separator();
    if let Some(chosen) = personal::page_entries(ui, page, personal) {
        action = Some(chosen);
    }
    ui.separator();
    if let Some(command) = window_menu(ui, &page.id, windows) {
        action = Some(PageAction::Window(command));
    }
    let index = model
        .pages()
        .iter()
        .position(|other| other.id == page.id)
        .expect("page in model");
    if ui
        .add_enabled(index > 0, icon_button(ToolbarIcon::Older, "Move page left"))
        .clicked()
    {
        action = Some(PageAction::Workspace(WorkspaceCommand::ReorderPage {
            page: page.id.clone(),
            index: index - 1,
        }));
        ui.close();
    }
    if ui
        .add_enabled(
            index + 1 < model.pages().len(),
            icon_button(ToolbarIcon::Newer, "Move page right"),
        )
        .clicked()
    {
        action = Some(PageAction::Workspace(WorkspaceCommand::ReorderPage {
            page: page.id.clone(),
            index: index + 1,
        }));
        ui.close();
    }
    ui.separator();
    ds::icon_menu(ui, ToolbarIcon::Delete, "Delete page", |ui| {
        ui.label(format!("Remove {} and its widgets?", page.name));
        if ds::button(ui, ButtonKind::Destructive, "Confirm delete", true).clicked() {
            action = Some(PageAction::Workspace(WorkspaceCommand::RemovePage {
                page: page.id.clone(),
                discard_widgets: true,
            }));
            ui.close();
        }
    });
    if action.is_some() {
        ui.ctx()
            .data_mut(|data| data.remove::<PageMenuDraft>(draft_id));
    } else {
        ui.ctx().data_mut(|data| data.insert_temp(draft_id, draft));
    }
    action
}

/// Presentation-only requests emitted by widget chrome.
pub(crate) enum WidgetChromeAction {
    ToggleMaximize(Panel),
    /// A workspace action: minimize, duplicate or a widget dialog.
    Page(PageAction),
}

fn minimize_action(binding: &Binding) -> WidgetChromeAction {
    WidgetChromeAction::Page(PageAction::Workspace(WorkspaceCommand::MinimizeWidget {
        widget: binding.instance.id.clone(),
    }))
}

/// Side length of one square chrome icon button (matches `toolbar_icon`).
fn widget_chrome_icon_side(ui: &egui::Ui) -> f32 {
    ui.spacing().interact_size.y.max(24.0)
}

/// Width reserved for the three icon actions at the right edge of the chrome.
fn widget_chrome_actions_width(ui: &egui::Ui) -> f32 {
    3.0 * widget_chrome_icon_side(ui) + 3.0 * ui.spacing().item_spacing.x
}

pub(crate) fn widget_chrome(
    ui: &mut egui::Ui,
    binding: &Binding,
    page: &str,
    maximized: bool,
) -> Option<WidgetChromeAction> {
    let mut action = None;
    // The dock tab strip already names the widget, so the chrome is one slim
    // row: an unlabelled drag handle on the left and compact icon actions on
    // the right.
    ui.horizontal(|ui| {
        let side = widget_chrome_icon_side(ui);
        let handle_width = (ui.available_width() - widget_chrome_actions_width(ui)).max(0.0);
        let (_, handle) =
            ui.allocate_exact_size(egui::vec2(handle_width, side), egui::Sense::drag());
        handle.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, binding.title()));
        let handle = handle.on_hover_text("Drag to another page tab to move this widget");
        handle.dnd_set_drag_payload(PageDrop::Widget(WidgetTabDrag {
            source: page.to_owned(),
            widget: binding.instance.id.clone(),
        }));
        if toolbar_icon(
            ui,
            ToolbarIcon::Minimize,
            &format!("Minimize widget {}", binding.title()),
            "Minimize to the page toolbar; settings and measurement are kept",
            None,
            true,
        )
        .clicked()
        {
            action = Some(minimize_action(binding));
        }
        let (icon, label) = if maximized {
            (ToolbarIcon::Restore, "Restore")
        } else {
            (ToolbarIcon::Maximize, "Maximize")
        };
        if toolbar_icon(
            ui,
            icon,
            &format!("{label} {}", binding.title()),
            &format!("{label} this widget"),
            None,
            true,
        )
        .clicked()
        {
            action = Some(WidgetChromeAction::ToggleMaximize(binding.panel));
        }
        let more = toolbar_icon(
            ui,
            ToolbarIcon::More,
            &format!("More actions for {}", binding.title()),
            "Rename, duplicate, move or delete this widget",
            None,
            true,
        );
        egui::Popup::menu(&more).show(|ui| {
            if let Some(chosen) =
                widget_more_entries(ui, &binding.instance, false, binding.personal)
            {
                action = Some(WidgetChromeAction::Page(chosen));
            }
        });
    });
    action
}

/// Widget actions shown at the end of the dock tab strip: a drag grip for
/// moving the widget to another page tab, Maximize and Close. They replace the
/// separate chrome row, so the widget body starts directly under its tab.
pub(crate) fn widget_header_actions(
    ui: &mut egui::Ui,
    binding: &Binding,
    page: &str,
) -> Option<WidgetChromeAction> {
    let mut action = None;
    let title = binding.title();
    // The header shares its parent with the widget body; a dedicated id scope
    // keeps its automatic ids from colliding with the body's first controls.
    // The dock may lay a group header out more than once in a single pass, so
    // each repeat gets its own scope instead of reusing the previous ids.
    let scope = ui
        .scope_id()
        .with(("widget-header-actions", &binding.instance.id));
    let pass = ui.ctx().cumulative_pass_nr();
    let repeat = ui.ctx().data_mut(|data| {
        let seen = data.get_temp_mut_or_insert_with(scope, || (pass, 0_u32));
        if seen.0 == pass {
            seen.1 += 1;
        } else {
            *seen = (pass, 0);
        }
        seen.1
    });
    ui.push_id((scope, repeat), |ui| {
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let side = ui.spacing().interact_size.y.clamp(18.0, 22.0);
            let (rect, grip) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::drag());
            grip.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::Role::Button,
                    true,
                    format!("Move {title} to another page"),
                )
            });
            let color = if grip.hovered() || grip.dragged() {
                ui.visuals().strong_text_color()
            } else {
                ui.visuals().weak_text_color()
            };
            paint_icon(
                ui.painter(),
                ToolbarIcon::Grip,
                rect.center(),
                0.8,
                egui::Stroke::new(1.5, color),
            );
            let grip = grip
                .on_hover_cursor(egui::CursorIcon::Grab)
                .on_hover_text("Drag onto another page tab to move this widget");
            grip.dnd_set_drag_payload(PageDrop::Widget(WidgetTabDrag {
                source: page.to_owned(),
                widget: binding.instance.id.clone(),
            }));
            if compact_icon(
                ui,
                ToolbarIcon::Minimize,
                &format!("Minimize widget {title}"),
                "Minimize to the page toolbar; settings and measurement are kept",
            )
            .clicked()
            {
                action = Some(minimize_action(binding));
            }
            if compact_icon(
                ui,
                ToolbarIcon::Maximize,
                &format!("Maximize {title}"),
                "Maximize this widget",
            )
            .clicked()
            {
                action = Some(WidgetChromeAction::ToggleMaximize(binding.panel));
            }
            let more = compact_icon(
                ui,
                ToolbarIcon::More,
                &format!("More actions for {title}"),
                "Rename, duplicate, move or delete this widget",
            );
            egui::Popup::menu(&more).show(|ui| {
                if let Some(chosen) =
                    widget_more_entries(ui, &binding.instance, false, binding.personal)
                {
                    action = Some(WidgetChromeAction::Page(chosen));
                }
            });
        });
    });
    action
}

pub(crate) struct ProjectPages {
    model: WorkspaceDefinition,
    unconfigured: bool,
    home: Home,
    pub(crate) bindings: Vec<Binding>,
    slots: WidgetSlots,
    graph: Graph,
    new_page: NewPage,
    /// Pending rename or delete confirmation; never changes the model itself.
    dialog: Option<WidgetDialog>,
    maximized: Option<Panel>,
    windows: WindowPlacement,
    pub(crate) detached: Vec<DetachedPage>,
    /// J1939 widgets with their answers by widget ID, while a page is rebuilt
    /// or the widget is hidden.
    j1939: HashMap<String, J1939Widget>,
    personal: PersonalState,
}

fn capture_projection(
    old_page: &WorkspacePage,
    old_bindings: &[Binding],
    old_graph: &Graph,
    layout: &Layout<Panel>,
    views: &Views,
    home: &Home,
) -> Result<(WorkspacePage, Vec<Binding>, Graph), String> {
    let mut bindings = old_bindings.to_vec();
    // A widget that left the dock without an explicit command is minimized,
    // never silently dropped: only an explicit delete removes an instance.
    let mut minimized = old_page.minimized.clone();
    let mut parked = Vec::new();
    bindings.retain(|binding| {
        let docked = layout.contains(&binding.panel);
        if !docked && old_page.widgets.iter().any(|w| w.id == binding.instance.id) {
            minimized.push(binding.instance.id.clone());
            parked.push(binding.instance.clone());
        }
        docked
    });
    // Preserve the model's instance order; append newly opened legacy widgets.
    for panel in layout.panels().into_iter().copied() {
        if bindings.iter().any(|binding| binding.panel == panel) {
            continue;
        }
        let kind = static_kind(panel).ok_or("Missing dynamic widget instance")?;
        let id = fresh_id()?;
        let instance = WidgetInstance {
            id,
            kind: kind.into(),
            title: panel_label(&panel).into(),
            configuration_version: 1,
            configuration: String::new(),
        };
        let view = read_view(&instance, home, Some(panel))?;
        let baseline = encode_view(&view, home)?;
        bindings.push(Binding {
            panel,
            instance,
            view,
            baseline,
            personal: false,
        });
    }
    for binding in &mut bindings {
        match binding.panel {
            Panel::Trace => binding.view = View::Trace(Box::new(views.primary.clone())),
            Panel::ComparisonTrace => {
                binding.view = View::Trace(Box::new(views.comparison.clone()))
            }
            Panel::Plot => binding.view = View::Plot(views.plot.clone()),
            Panel::Canopen => binding.view = View::Canopen(views.canopen.clone()),
            Panel::ProjectWidget(_) if display_kind(&binding.view).is_some() => {
                if let Some((_, settings)) = views
                    .graphics
                    .iter()
                    .find(|(panel, _)| *panel == binding.panel)
                {
                    if let View::Plot(value)
                    | View::Numeric(value)
                    | View::Calibration(value)
                    | View::Xy(value) = &mut binding.view
                    {
                        value.clone_from(settings);
                    }
                }
            }
            Panel::ProjectWidget(_) if matches!(binding.view, View::Trace(_)) => {
                if let Some((_, settings)) = views
                    .extras
                    .iter()
                    .find(|(panel, _)| *panel == binding.panel)
                {
                    binding.view = View::Trace(Box::new(settings.clone()));
                }
            }
            _ => {}
        }
        let encoded = encode_view(&binding.view, home)?;
        if encoded != binding.baseline {
            binding.instance.configuration.clone_from(&encoded);
            binding.baseline = encoded;
        }
    }
    let graph = graph(layout, &bindings)?;
    let mut page = old_page.clone();
    // Keep the page's instance order; minimized instances stay unchanged.
    let mut widgets: Vec<WidgetInstance> = old_page
        .widgets
        .iter()
        .filter_map(|old| {
            bindings
                .iter()
                .map(|binding| &binding.instance)
                .chain(&parked)
                .find(|instance| instance.id == old.id)
                .cloned()
                .or_else(|| old_page.minimized.contains(&old.id).then(|| old.clone()))
        })
        .collect();
    for binding in &bindings {
        if !widgets
            .iter()
            .any(|widget| widget.id == binding.instance.id)
        {
            widgets.push(binding.instance.clone());
        }
    }
    page.widgets = widgets;
    page.minimized = minimized;
    if &graph != old_graph {
        page.root.clone_from(&graph.root);
        page.nodes.clone_from(&graph.nodes);
        page.floating_groups.clone_from(&graph.floating);
    }
    Ok((page, bindings, graph))
}

impl ProjectPages {
    pub(crate) fn open(
        model: Option<WorkspaceDefinition>,
        home: impl Into<Home>,
    ) -> Result<(Self, Layout<Panel>, Views), String> {
        Self::open_with_windows(model, home, WindowPlacement::default())
    }

    pub(crate) fn open_with_windows(
        model: Option<WorkspaceDefinition>,
        home: impl Into<Home>,
        mut windows: WindowPlacement,
    ) -> Result<(Self, Layout<Panel>, Views), String> {
        let home = home.into();
        let unconfigured = model.is_none();
        let mut model = match model {
            Some(model) => model,
            None => unconfigured_workspace()?,
        };
        windows.reconcile(&mut model)?;
        let mut slots = WidgetSlots::default();
        let projection = root_projection(&model, &home, &mut slots)?;
        let detached = build_detached(&model, &windows, &home, &mut slots, &mut Vec::new())?;
        let views = combined_views(projection.views, &detached);
        Ok((
            Self {
                model,
                unconfigured,
                home,
                bindings: projection.bindings,
                slots,
                graph: projection.graph,
                new_page: NewPage::default(),
                dialog: None,
                maximized: None,
                windows,
                detached,
                j1939: HashMap::new(),
                personal: PersonalState::default(),
            },
            projection.layout,
            views,
        ))
    }

    pub(crate) fn dock_id(&self) -> egui::Id {
        egui::Id::unique((
            "project-workspace",
            &self.home.directory,
            self.model.active_page(),
        ))
    }
    pub(crate) fn render_parts(&mut self) -> (&WorkspaceDefinition, &mut [Binding]) {
        (&self.model, &mut self.bindings)
    }

    /// Minimized widgets of one kind on every page.
    pub(crate) fn minimized<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a str> {
        self.model.pages().iter().flat_map(move |page| {
            let of_kind = move |id: &&String| {
                let mut widgets = page.widgets.iter();
                widgets.any(|widget| widget.id == **id && widget.kind == kind)
            };
            page.minimized.iter().filter(of_kind).map(String::as_str)
        })
    }

    /// Whether a widget exists on any page, shown or not.
    pub(crate) fn contains_widget(&self, id: &str) -> bool {
        self.model
            .pages()
            .iter()
            .flat_map(|page| &page.widgets)
            .any(|widget| widget.id == id)
            || self
                .bindings
                .iter()
                .chain(self.detached.iter().flat_map(|page| &page.bindings))
                .any(|binding| binding.instance.id == id)
    }

    /// All Interactive Generators, also those on pages that are not shown.
    pub(crate) fn generators(&self) -> Vec<Source<'_>> {
        let open: BTreeMap<_, _> = self
            .bindings
            .iter()
            .chain(self.detached.iter().flat_map(|page| &page.bindings))
            .filter_map(|binding| match &binding.view {
                View::Generator(widget) => Some((binding.instance.id.as_str(), widget.config())),
                _ => None,
            })
            .collect();
        self.model
            .pages()
            .iter()
            .flat_map(|page| &page.widgets)
            .filter(|widget| widget.kind == GENERATOR_KIND)
            .map(|widget| Source {
                widget: &widget.id,
                title: &widget.title,
                definition: open
                    .get(widget.id.as_str())
                    .map_or(Definition::Saved(&widget.configuration), |config| {
                        Definition::Open(config)
                    }),
            })
            .collect()
    }

    pub(crate) fn model(&self) -> &WorkspaceDefinition {
        &self.model
    }

    pub(crate) fn windows(&self) -> &WindowPlacement {
        &self.windows
    }

    /// The OS window identity must not depend on the selected Page.
    pub(crate) fn window_namespace(&self) -> egui::Id {
        egui::Id::unique(("project-page-windows", &self.home.directory))
    }

    pub(crate) fn observe_window(&mut self, id: u64, size: [u32; 2], position: Option<[i32; 2]>) {
        self.windows.observe(id, size, position);
    }

    pub(crate) fn has_root_pages(&self) -> bool {
        self.has_pages() && WindowPlacement::root_has_pages(&self.model)
    }

    /// Guidance for an empty main work area, or `None` when widgets are shown.
    pub(crate) fn root_empty_hint(&self) -> Option<String> {
        if !self.has_pages() {
            return Some("Create a page with + in the page strip to start.".into());
        }
        if !self.has_root_pages() {
            return Some("All pages are in detached windows.".into());
        }
        let page = active_page(&self.model);
        page.widgets
            .is_empty()
            .then(|| format!("{} is empty. Add widgets from the Widgets menu.", page.name))
    }

    /// First page file name not used yet: `main`, then `main-2`, `main-3`, ...
    fn first_page_id(&self) -> String {
        let taken = |id: &str| self.model.pages().iter().any(|page| page.id == id);
        if !taken(FIRST_PAGE_ID) {
            return FIRST_PAGE_ID.into();
        }
        (2..=MAX_WORKSPACE_PAGES + 1)
            .map(|index| format!("{FIRST_PAGE_ID}-{index}"))
            .find(|id| !taken(id))
            .unwrap_or_else(|| FIRST_PAGE_ID.into())
    }

    /// Command behind "Create first page": a named page the user can rename later.
    pub(crate) fn first_page_command(&self) -> WorkspaceCommand {
        WorkspaceCommand::AddPage {
            id: self.first_page_id(),
            name: FIRST_PAGE_NAME.into(),
        }
    }

    /// Context-specific first actions for an empty main work area (REQ-UX-025).
    ///
    /// Shows nothing while the active root page has widgets. Every action reuses
    /// the page strip and widget catalog commands; there is no second insertion path.
    pub(crate) fn empty_work_area(&self, ui: &mut egui::Ui, busy: bool) -> Option<PageAction> {
        let hint = self.root_empty_hint()?;
        let mut action = None;
        ui.vertical_centered(|ui| {
            if !self.has_pages() {
                ui.heading("No pages yet");
                ui.label(
                    "Pages hold Trace, Graphics and other widgets and are saved with the project.",
                );
                ui.add_space(8.0);
                if ds::button(ui, ButtonKind::Primary, "Create first page", !busy)
                    .on_hover_text("Creates the page \"Main\". Rename it from its tab menu.")
                    .on_disabled_hover_text("Wait for the project operation to finish.")
                    .clicked()
                {
                    action = Some(PageAction::Workspace(self.first_page_command()));
                }
                ui.add_space(4.0);
                ui.weak("Or use + in the page strip to choose the page name.");
            } else if !self.has_root_pages() {
                ui.label(hint);
                ui.weak("Return them from the page strip's Detached windows menu.");
            } else {
                let page = active_page(&self.model);
                ui.heading(format!("{} is empty", page.name));
                ui.label("Add a first widget:");
                ui.add_space(8.0);
                // One centred row; its width is known after the first pass, which
                // is discarded. Without room for it, one button per line.
                let width_id = ui.make_persistent_id("empty-page-actions-width");
                let measured: Option<f32> = ui.ctx().data(|data| data.get_temp(width_id));
                if measured.is_some_and(|width| width > ui.available_width()) {
                    for kind in QUICK_WIDGETS {
                        self.quick_widget(ui, kind, busy, &mut action);
                    }
                } else {
                    let row = ui.horizontal(|ui| {
                        let width = measured.unwrap_or_default();
                        ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
                        let start = ui.cursor().left();
                        for kind in QUICK_WIDGETS {
                            self.quick_widget(ui, kind, busy, &mut action);
                        }
                        ui.min_rect().right() - start
                    });
                    if measured.is_none_or(|width| (width - row.inner).abs() > 0.5) {
                        ui.ctx()
                            .data_mut(|data| data.insert_temp(width_id, row.inner));
                        ui.ctx()
                            .request_discard("width of the first widget buttons");
                    }
                }
                ui.add_space(4.0);
                ui.weak("All widgets, including plugins: Widgets menu.");
            }
        });
        action
    }

    /// One of the widgets offered on an empty page.
    fn quick_widget(
        &self,
        ui: &mut egui::Ui,
        kind: &str,
        busy: bool,
        action: &mut Option<PageAction>,
    ) {
        let Some(entry) = builtin(kind) else {
            return;
        };
        let unavailable = self.builtin_widget_unavailable(kind);
        let style = if kind == QUICK_WIDGETS[0] {
            ButtonKind::Primary
        } else {
            ButtonKind::Secondary
        };
        let clicked = ds::icon_button(
            ui,
            style,
            widget_icon(kind),
            entry.label,
            !busy && unavailable.is_none(),
        )
        .on_disabled_hover_text(unavailable.unwrap_or("Wait for the project operation to finish."))
        .clicked();
        if clicked {
            if let Ok(command) = self.builtin_widget_command(kind) {
                *action = Some(PageAction::Workspace(command));
            }
        }
    }

    pub(crate) fn contains_visible_panel(&self, root: &Layout<Panel>, panel: Panel) -> bool {
        root.contains(&panel)
            || self
                .detached
                .iter()
                .any(|page| page.layout.contains(&panel))
    }

    pub(crate) fn detached_trace_visible(
        &self,
        panel: Panel,
        inspectors: &HashMap<Panel, crate::property_inspector::InspectorState>,
    ) -> bool {
        self.detached.iter().any(|page| {
            let visible = |target| {
                page.maximized.map_or_else(
                    || crate::trace_panel_visible(&page.layout, target),
                    |maximized| maximized == target,
                )
            };
            visible(panel)
                || (page.layout.contains(&panel)
                    && page.bindings.iter().any(|binding| {
                        binding.follows_trace()
                            && visible(binding.panel)
                            && inspectors
                                .get(&binding.panel)
                                .map_or(page.inspector_source, |state| {
                                    state.source(page.inspector_source)
                                })
                                == panel
                    }))
        })
    }

    /// Maximization never changes the portable docking graph.
    pub(crate) fn maximized_panel(&self, layout: &Layout<Panel>) -> Option<Panel> {
        self.maximized.filter(|panel| layout.contains(panel))
    }

    pub(crate) fn toggle_maximized(&mut self, panel: Panel, layout: &Layout<Panel>) {
        if self.maximized == Some(panel) {
            self.maximized = None;
        } else if layout.contains(&panel)
            && self.bindings.iter().any(|binding| binding.panel == panel)
        {
            self.maximized = Some(panel);
        }
    }

    /// The page order, not HashMap iteration order, determines default Trace targets.
    pub(crate) fn trace_panels(&self) -> impl Iterator<Item = Panel> + '_ {
        self.bindings
            .iter()
            .filter_map(|binding| matches!(binding.view, View::Trace(_)).then_some(binding.panel))
    }

    /// The plots and value displays on every page of the project, as saved in
    /// the page model, except widgets shown in one of the `live` panels: their
    /// current signals come from the open views.
    pub(crate) fn displays_outside(&self, live: &[Panel]) -> Vec<(SignalPlace, PlotPreferences)> {
        let shown: HashSet<&str> = self
            .bindings
            .iter()
            .chain(self.detached.iter().flat_map(|page| &page.bindings))
            .filter(|binding| live.contains(&binding.panel))
            .map(|binding| binding.instance.id.as_str())
            .collect();
        self.model
            .pages()
            .iter()
            .flat_map(|page| page.widgets.iter().map(move |widget| (page, widget)))
            .filter(|(_, widget)| !shown.contains(widget.id.as_str()))
            .filter(|(_, widget)| {
                matches!(
                    widget.kind.as_str(),
                    "builtin.graphics" | "builtin.numeric" | XY_KIND | "builtin.xcp.calibration"
                )
            })
            .filter_map(|(page, widget)| {
                let preferences = decode_plot(&widget.configuration, &self.home).ok()?;
                let place = SignalPlace {
                    title: widget.title.clone(),
                    page: Some(page.name.clone()),
                    panel: None,
                    by: if widget.kind == "builtin.xcp.calibration" {
                        MeasuredBy::Function
                    } else {
                        MeasuredBy::Display
                    },
                };
                Some((place, preferences))
            })
            .collect()
    }

    /// Arrays of the XCP Array widgets on every page: open widgets give their
    /// current choice, hidden ones the saved one.
    pub(crate) fn xcp_arrays(&self) -> Vec<ShownArray> {
        let open: HashMap<&str, &Binding> = self
            .bindings
            .iter()
            .chain(self.detached.iter().flat_map(|page| &page.bindings))
            .map(|binding| (binding.instance.id.as_str(), binding))
            .collect();
        let widgets = self.model.pages().iter().flat_map(|page| &page.widgets);
        // Visible arrays first: a session holds a limited number.
        let (shown, hidden): (Vec<_>, Vec<_>) = widgets
            .filter(|widget| widget.kind == "builtin.xcp.array")
            .partition(|widget| open.contains_key(widget.id.as_str()));
        shown
            .into_iter()
            .chain(hidden)
            .flat_map(|widget| match open.get(widget.id.as_str()) {
                Some(Binding {
                    view: View::XcpArray(view),
                    ..
                }) => view.shown(),
                Some(_) => Vec::new(),
                None => decode::<ArrayView>(&widget.configuration)
                    .map(|view| view.shown())
                    .unwrap_or_default(),
            })
            .collect()
    }

    /// Signals of the operating points of the XCP Array widgets on every page.
    pub(crate) fn xcp_array_inputs(&self, routes: &Routes) -> Vec<ArrayInput> {
        let open: HashMap<&str, &Binding> = self
            .bindings
            .iter()
            .chain(self.detached.iter().flat_map(|page| &page.bindings))
            .map(|binding| (binding.instance.id.as_str(), binding))
            .collect();
        self.model
            .pages()
            .iter()
            .flat_map(|page| page.widgets.iter().map(move |widget| (page, widget)))
            .filter(|(_, widget)| widget.kind == "builtin.xcp.array")
            .flat_map(|(page, widget)| {
                let place = SignalPlace {
                    title: widget.title.clone(),
                    page: Some(page.name.clone()),
                    // The signal list cannot remove an input.
                    panel: None,
                    by: MeasuredBy::Function,
                };
                match open.get(widget.id.as_str()) {
                    Some(Binding {
                        view: View::XcpArray(view),
                        panel,
                        ..
                    }) => view.inputs(&place, Some(*panel), routes),
                    Some(_) => Vec::new(),
                    None => decode::<ArrayView>(&widget.configuration)
                        .map(|view| view.inputs(&place, None, routes))
                        .unwrap_or_default(),
                }
            })
            .collect()
    }

    /// Project folder that portable references are relative to.
    pub(crate) fn directory(&self) -> &Path {
        &self.home.directory
    }

    pub(crate) fn home(&self) -> &Home {
        &self.home
    }

    /// Shows the pages again after the channels of the project changed. The
    /// caller has captured what is shown: it was read with the old channels.
    pub(crate) fn set_channels(
        &mut self,
        channels: ChannelNames,
    ) -> Result<(Layout<Panel>, Views), String> {
        let old = std::mem::replace(&mut self.home.channels, channels);
        let model = self.model.clone();
        let shown = self.install_model(model, self.windows.clone(), self.unconfigured);
        if shown.is_err() {
            self.home.channels = old;
        }
        shown
    }

    /// EDS/DCF assignments of the CANopen Network Explorers on every page.
    /// `main` are those shown in the main window; detached windows give their
    /// own, and hidden pages the ones in the page model.
    pub(crate) fn canopen_device_bindings(
        &self,
        main: &[crate::canopen_description::binding::DeviceBinding],
    ) -> Vec<crate::canopen_description::binding::DeviceBinding> {
        fn shown(bindings: &[Binding]) -> Option<&str> {
            bindings
                .iter()
                .find(|binding| matches!(binding.view, View::Canopen(_)))
                .map(|binding| binding.instance.id.as_str())
        }
        let mut result = Vec::new();
        let mut live = HashSet::new();
        if let Some(id) = shown(&self.bindings) {
            live.insert(id);
            result.extend_from_slice(main);
        }
        for page in &self.detached {
            if let Some(id) = shown(&page.bindings) {
                live.insert(id);
                result.extend_from_slice(page.canopen.device_bindings());
            }
        }
        let hidden = self
            .model
            .pages()
            .iter()
            .flat_map(|page| &page.widgets)
            .filter(|widget| {
                widget.kind == "builtin.canopen" && !live.contains(widget.id.as_str())
            });
        for widget in hidden {
            let view = || decode::<CanopenPreferences>(&widget.configuration);
            if let Ok(view) = self.home.channels.scope(view) {
                if view.valid() {
                    result.extend(view.bindings);
                }
            }
        }
        result
    }

    pub(crate) fn graphics_panels(
        &self,
    ) -> impl Iterator<Item = (Panel, String, DisplayKind)> + '_ {
        self.bindings
            .iter()
            .chain(self.detached.iter().flat_map(|page| &page.bindings))
            .filter_map(|binding| {
                let kind = display_kind(&binding.view)?;
                Some((binding.panel, binding.title().to_owned(), kind))
            })
    }

    pub(crate) fn contains_dynamic_panel(&self, panel: Panel) -> bool {
        self.slots.contains(panel)
    }
    pub(crate) fn has_pages(&self) -> bool {
        !self.unconfigured
    }

    pub(crate) fn capture(&mut self, layout: &Layout<Panel>, views: &Views) -> Result<(), String> {
        if self.unconfigured {
            return if layout.root.is_none() && layout.floating.is_empty() {
                Ok(())
            } else {
                Err("Create a project page before adding widgets".into())
            };
        }
        // A widget that left the dock loses its renderer below.
        self.keep_j1939();
        let (active, mut pages) = self.model.clone().into_parts();
        let root = if self.has_root_pages() {
            let captured = capture_projection(
                active_page(&self.model),
                &self.bindings,
                &self.graph,
                layout,
                views,
                &self.home,
            )?;
            let index = pages
                .iter()
                .position(|page| page.id == active)
                .expect("active page");
            pages[index] = captured.0.clone();
            Some((captured.1, captured.2))
        } else {
            if layout.root.is_some() || !layout.floating.is_empty() {
                return Err("No page belongs to the main window".into());
            }
            None
        };
        let mut secondary = Vec::new();
        for window in &self.detached {
            let page = pages
                .iter_mut()
                .find(|page| page.id == window.window.active)
                .ok_or("Detached page disappeared")?;
            let mut view = views.clone();
            view.canopen = window.canopen.view_preferences();
            let (updated, bindings, graph) = capture_projection(
                page,
                &window.bindings,
                &window.graph,
                &window.layout,
                &view,
                &self.home,
            )?;
            *page = updated;
            secondary.push((bindings, graph));
        }
        let model = self
            .model
            .replace_layout(active, pages)
            .map_err(|error| error.to_string())?;
        self.slots.retain(&model);
        self.model = model;
        self.maximized = self.maximized.filter(|panel| layout.contains(panel));
        if let Some((bindings, graph)) = root {
            self.bindings = bindings;
            self.graph = graph;
        }
        for (window, (bindings, graph)) in self.detached.iter_mut().zip(secondary) {
            window.bindings = bindings;
            window.graph = graph;
        }
        Ok(())
    }

    pub(crate) fn apply(
        &mut self,
        command: WorkspaceCommand,
    ) -> Result<(Layout<Panel>, Views), String> {
        // The portable absence of pages is represented by None; keep the
        // synthetic empty host model private and never persist its sentinel ID.
        if !self.unconfigured && self.model.pages().len() == 1 {
            if let WorkspaceCommand::RemovePage {
                page,
                discard_widgets,
            } = &command
            {
                let last = &self.model.pages()[0];
                if &last.id == page {
                    if !discard_widgets && !last.widgets.is_empty() {
                        return Err("Nonempty page requires explicit removal confirmation".into());
                    }
                    return self.install_model(
                        unconfigured_workspace()?,
                        WindowPlacement::default(),
                        true,
                    );
                }
            }
        }
        let mut windows = self.windows.clone();
        if let WorkspaceCommand::RenamePageFile { page, new_id } = &command {
            windows.rename_page(page, new_id);
        }
        let model = if self.unconfigured {
            let page = match command {
                WorkspaceCommand::AddPage { id, name } => empty_page(&id, &name),
                WorkspaceCommand::InsertPage { page } => *page,
                _ => return Err("Create a project page first".into()),
            };
            WorkspaceDefinition::new(page.id.clone(), vec![page])
                .map_err(|error| error.to_string())?
        } else {
            let mut model = self.model.clone();
            model.apply(command).map_err(|error| error.to_string())?;
            model
        };
        self.install_model(model, windows, false)
    }

    pub(crate) fn apply_window(
        &mut self,
        command: WindowCommand,
    ) -> Result<(Layout<Panel>, Views), String> {
        if self.unconfigured {
            return Err("Create a project page first".into());
        }
        let mut windows = self.windows.clone();
        let mut model = self.model.clone();
        windows.apply(&mut model, command)?;
        self.install_model(model, windows, false)
    }

    /// Open a widget dialog; the model changes only when it is confirmed.
    pub(crate) fn open_dialog(&mut self, dialog: WidgetDialog) {
        self.dialog = Some(dialog);
    }

    /// Dock a minimized widget again; the page file records where it was.
    pub(crate) fn restore_widget(
        &mut self,
        widget: &str,
    ) -> Result<(Layout<Panel>, Views), String> {
        self.apply(WorkspaceCommand::RestoreWidget {
            widget: widget.to_owned(),
        })
    }

    /// Duplicate a widget, docked next to the original on its own page.
    pub(crate) fn duplicate_widget(
        &mut self,
        widget: &str,
    ) -> Result<(Layout<Panel>, Views), String> {
        let (page, instance) = self
            .model
            .pages()
            .iter()
            .find_map(|page| {
                page.widgets
                    .iter()
                    .find(|instance| instance.id == widget)
                    .map(|instance| (page, instance))
            })
            .ok_or("Unknown widget")?;
        let command = WorkspaceCommand::DuplicateWidget {
            widget: widget.to_owned(),
            new_id: fresh_id()?,
            title: format!("{} copy", instance.title),
            page: page.id.clone(),
            tabs: page
                .nodes
                .iter()
                .find_map(|node| match node {
                    DockNode::Tabs { id, widgets, .. }
                        if widgets.iter().any(|other| other == widget) =>
                    {
                        Some(id.clone())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| target_tabs(page)),
        };
        self.apply(command)
    }

    /// Render the pending widget dialog in the main window, unless its widget
    /// belongs to a page shown in a detached window, which renders it there.
    pub(crate) fn widget_dialog(&mut self, ctx: &egui::Context) -> Option<WorkspaceCommand> {
        let widget = self.dialog.as_ref().map(WidgetDialog::widget)?;
        let detached = self.model.pages().iter().any(|page| {
            page.widgets.iter().any(|instance| instance.id == widget)
                && self
                    .detached
                    .iter()
                    .any(|window| window.window.active == page.id)
        });
        if detached {
            return None;
        }
        show_widget_dialog(&mut self.dialog, &self.model, ctx)
    }

    /// Hand the pending dialog to the detached-window pass; give it back
    /// with [`Self::return_dialog`].
    pub(crate) fn take_dialog(&mut self) -> Option<WidgetDialog> {
        self.dialog.take()
    }

    pub(crate) fn return_dialog(&mut self, dialog: Option<WidgetDialog>) {
        if self.dialog.is_none() {
            self.dialog = dialog;
        }
    }

    /// Add an ordinary, editable page preconfigured with the XCP tool widgets.
    pub(crate) fn add_xcp_workspace(&mut self) -> Result<(Layout<Panel>, Views), String> {
        let existing: Vec<WorkspacePage> = if self.unconfigured {
            Vec::new()
        } else {
            self.model.pages().to_vec()
        };
        if existing.len() >= MAX_WORKSPACE_PAGES {
            return Err("Page limit reached".into());
        }
        let taken = |id: &str| existing.iter().any(|page| page.id == id);
        let id = std::iter::once(XCP_PAGE_ID.to_owned())
            .chain((2..=MAX_WORKSPACE_PAGES + 1).map(|index| format!("{XCP_PAGE_ID}-{index}")))
            .find(|id| !taken(id))
            .ok_or("No free XCP page file name")?;
        let page = xcp_workspace_page(&id)?;
        let total: usize = existing.iter().map(|page| page.widgets.len()).sum();
        if total + page.widgets.len() > MAX_WORKSPACE_WIDGETS {
            return Err("Widget or workspace instance limit reached.".into());
        }
        let mut pages = existing;
        pages.push(page);
        let model = if self.unconfigured {
            WorkspaceDefinition::new(id, pages)
        } else {
            self.model.replace_layout(id, pages)
        }
        .map_err(|error| error.to_string())?;
        self.install_model(model, self.windows.clone(), false)
    }

    fn install_model(
        &mut self,
        mut model: WorkspaceDefinition,
        mut windows: WindowPlacement,
        unconfigured: bool,
    ) -> Result<(Layout<Panel>, Views), String> {
        self.keep_j1939();
        windows.reconcile(&mut model)?;
        let mut slots = self.slots.clone();
        let projection = root_projection(&model, &self.home, &mut slots)?;
        let detached =
            build_detached(&model, &windows, &self.home, &mut slots, &mut self.detached)?;
        let views = combined_views(projection.views, &detached);
        slots.retain(&model);
        self.slots = slots;
        self.maximized = None;
        self.windows = windows;
        self.detached = detached;
        self.model = model;
        self.unconfigured = unconfigured;
        self.bindings = projection.bindings;
        self.graph = projection.graph;
        self.resume_j1939();
        Ok((projection.layout, views))
    }

    pub(crate) fn restore_saved(
        &mut self,
        saved: Option<WorkspaceDefinition>,
    ) -> Result<(Layout<Panel>, Views), String> {
        let unconfigured = saved.is_none();
        let model = match saved {
            Some(model) => self.personalized(&model),
            None => unconfigured_workspace()?,
        };
        self.install_model(model, self.windows.clone(), unconfigured)
    }

    /// Palette entries for the other pages of the main window and for every
    /// built-in widget. Both run the transactions of the page strip and the
    /// Widgets menu.
    /// Pages in the tab strip of the main window, in its order.
    fn strip(&self) -> impl Iterator<Item = &WorkspacePage> {
        let pages = self.model.pages().iter();
        pages.filter(|page| self.has_pages() && !page.floating)
    }

    /// Place of the shown page in the tab strip, from 1.
    pub(crate) fn shown_page_number(&self) -> Option<u8> {
        let shown = self.model.active_page();
        let index = self.strip().position(|page| page.id == shown)?;
        u8::try_from(index + 1).ok()
    }

    /// The page that a page command shows, or why it shows none.
    pub(crate) fn page_for(&self, id: CommandId) -> Result<&str, &'static str> {
        let strip: Vec<_> = self.strip().map(|page| page.id.as_str()).collect();
        let shown = strip
            .iter()
            .position(|page| *page == self.model.active_page());
        let count = strip.len();
        let index = match (id, shown) {
            (CommandId::Page(number), _) => usize::from(number).wrapping_sub(1),
            _ if count < 2 => return Err("The main window has no other page."),
            (CommandId::PreviousPage, Some(shown)) => (shown + count - 1) % count,
            (_, Some(shown)) => (shown + 1) % count,
            (_, None) => 0,
        };
        match strip.get(index) {
            Some(_) if shown == Some(index) => Err("This page is already shown."),
            Some(page) => Ok(page),
            None => Err("The main window has fewer pages."),
        }
    }

    pub(crate) fn palette_entries(
        &self,
        busy: Option<&'static str>,
    ) -> Vec<command_palette::Entry> {
        use command_palette::{Action, Category, Entry};
        let pages = (1..)
            .zip(self.strip())
            .filter(|(_, page)| page.id != self.model.active_page())
            .map(|(number, page)| Entry {
                // As a command it has a key.
                action: if CommandId::Page(number).name().is_empty() {
                    Action::OpenPage(page.id.clone())
                } else {
                    Action::Command(CommandId::Page(number))
                },
                category: Category::Pages,
                icon: ToolbarIcon::Newer,
                label: format!("Go to page {}", page.name),
                keywords: format!("switch open show {}", page.id),
                unavailable: busy,
            });
        // These two have a Show command that also adds the widget.
        let shown = ["builtin.bus_statistics", "builtin.access_audit"];
        let addable = CATALOG
            .iter()
            .filter(move |entry| !shown.contains(&entry.kind));
        let widgets = addable.map(|entry| Entry {
            action: Action::AddWidget(entry.kind),
            category: Category::Widgets,
            icon: widget_icon(entry.kind),
            label: format!("Add {}", entry.label),
            keywords: format!(
                "widget insert new {} {}",
                entry.kind,
                search_words(entry.kind)
            ),
            unavailable: busy.or_else(|| self.builtin_widget_unavailable(entry.kind)),
        });
        pages.chain(widgets).collect()
    }

    /// The caller commits the live dock arrangement before applying a command.
    /// Check the same catalog capacity for a built-in root-window command.
    pub(crate) fn builtin_widget_unavailable(&self, kind: &str) -> Option<&'static str> {
        if !self.has_root_pages() {
            return Some("Create or select a page in the main window first.");
        }
        let Some(Builtin { label, .. }) = builtin(kind) else {
            return Some("Widget is not registered.");
        };
        let page = active_page(&self.model);
        let total: usize = self
            .model
            .pages()
            .iter()
            .map(|page| page.widgets.len())
            .sum();
        capacity_reason(total, &widget("", kind, label), page)
    }

    /// The panel of `kind` on the shown page, if it is the only one.
    pub(crate) fn only_panel(&self, kind: &str) -> Option<Panel> {
        let mut found = self
            .bindings
            .iter()
            .filter(|binding| binding.instance.kind == kind);
        let panel = found.next()?.panel;
        found.next().is_none().then_some(panel)
    }

    /// Build the same page command used by the catalog, without a second insertion path.
    pub(crate) fn builtin_widget_command(&self, kind: &str) -> Result<WorkspaceCommand, String> {
        if let Some(reason) = self.builtin_widget_unavailable(kind) {
            return Err(reason.into());
        }
        let Builtin { label, .. } = builtin(kind).expect("catalog availability checked");
        let total = self
            .model
            .pages()
            .iter()
            .map(|page| page.widgets.len())
            .sum();
        builtin_add_command(
            active_page(&self.model),
            total,
            kind,
            label,
            Placement::Automatic,
        )
    }

    /// Offer the shared widget catalog for the root window's active page.
    pub(crate) fn widgets_menu(
        &self,
        ui: &mut egui::Ui,
        native: &[NativeWidgetType],
        busy: bool,
    ) -> Option<PageAction> {
        let page = self.has_root_pages().then(|| active_page(&self.model));
        widgets_menu(ui, &self.model, page, native, busy)
    }

    /// Return-to-main entries for detached windows.
    fn detached_windows_contents(&self, ui: &mut egui::Ui, action: &mut Option<PageAction>) {
        for window in self.windows.groups() {
            ui.label(format!("Window {}: {}", window.id, window.pages.join(", ")));
            if ui
                .button(format!("Return window {} pages to main", window.id))
                .clicked()
            {
                *action = Some(PageAction::Window(WindowCommand::Close(window.id)));
                ui.close();
            }
        }
    }

    /// Right end of the page strip: the widget count and one menu with
    /// everything that is done with the page now and then. The page tab offers
    /// the same menu on right-click.
    fn page_actions(&self, ui: &mut egui::Ui, collapsed: bool, action: &mut Option<PageAction>) {
        let detached = !self.windows.groups().is_empty();
        if !self.has_root_pages() {
            if !self.has_pages() {
                ui.add(
                    egui::Label::new(
                        "· create one with + or Create first page to add Trace, Graphics or other widgets.",
                    )
                    .truncate(),
                );
                ui.strong("No project pages yet");
            } else {
                if detached {
                    ui.menu_button("Detached windows", |ui| {
                        self.detached_windows_contents(ui, action);
                    });
                }
                ui.strong("No pages in the main window");
            }
            return;
        }
        let page = active_page(&self.model);
        page_actions_menu(ui, &page.name, |ui| {
            if let Some(chosen) =
                page_menu(ui, page, &self.model, &self.windows, &self.personal.changes)
            {
                *action = Some(chosen);
            }
            if detached {
                ui.separator();
                self.detached_windows_contents(ui, action);
            }
        });
        if collapsed {
            return;
        }
        let count = page.widgets.len();
        let count = format!("{count} {}", if count == 1 { "widget" } else { "widgets" });
        // The selected tab already shows the page name, so only the count is
        // drawn. A label's accessible name is its value, which
        // `Response::accessible_name` does not set.
        let summary = format!("{} | {count}", page.name);
        ui.weak(count)
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &summary));
    }

    pub(crate) fn controls(
        &mut self,
        ui: &mut egui::Ui,
        _native: &[NativeWidgetType],
        sending: &ActiveJobs,
    ) -> Option<PageAction> {
        let mut command = None;
        let mut window_action = None;
        // Page creation belongs to the page tab strip, including empty projects.
        // Page actions share the strip row; only the explicit move mode adds a row.
        design_system::native_scope(ui, |ui| {
            ds::chrome(ui, ChromeKind::PageStrip, |ui| {
                let budget = ActionBudget::new(
                    ui,
                    ui.make_persistent_id("workspace-page-actions-width"),
                    self.has_root_pages(),
                );
                egui::ScrollArea::horizontal()
                    .id_salt("workspace-page-tabs")
                    .max_width(budget.tabs_width)
                    .auto_shrink([true, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for page in self.model.pages() {
                                if !self.has_pages() || page.floating {
                                    continue;
                                }
                                ui.push_id(&page.id, |ui| {
                                    let active = page.id == self.model.active_page();
                                    let tab = ds::page_tab_with_sense(
                                        ui,
                                        active,
                                        &page.name,
                                        egui::Sense::click_and_drag(),
                                    );
                                    tab.clone().on_hover_text(format!(
                                        "Page: {}\nDrag to reorder; right-click for page actions",
                                        page.id
                                    ));
                                    if tab.clicked() && !active {
                                        command = Some(WorkspaceCommand::SelectPage {
                                            page: page.id.clone(),
                                        });
                                    }
                                    if ui.is_enabled() {
                                        tab.dnd_set_drag_payload(PageDrop::Page(page.id.clone()));
                                        if let Some(source) = tab.dnd_release_payload::<PageDrop>()
                                        {
                                            window_action = drop_on_page(
                                                &self.model,
                                                &self.windows,
                                                source.as_ref(),
                                                &page.id,
                                            );
                                        }
                                    }
                                    ds::form_context_menu(&tab, |ui| {
                                        if let Some(action) = page_menu(
                                            ui,
                                            page,
                                            &self.model,
                                            &self.windows,
                                            &self.personal.changes,
                                        ) {
                                            window_action = Some(action);
                                        }
                                    });
                                });
                            }
                        });
                    });
                let model = (!self.unconfigured).then_some(&self.model);
                if let Some(page) = create_page_menu(ui, model, &mut self.new_page) {
                    command = Some(WorkspaceCommand::InsertPage {
                        page: Box::new(page),
                    });
                }
                let collapsed = budget.collapsed;
                budget.show(ui, |ui| {
                    self.page_actions(ui, collapsed, &mut window_action);
                });
            });
        });
        if self.has_root_pages() {
            if let Some(chosen) = minimized_toolbar(
                ui,
                active_page(&self.model),
                &self.personal.changes,
                sending,
            ) {
                window_action = Some(chosen);
            }
        }
        window_action.or_else(|| command.map(PageAction::Workspace))
    }
}

/// Both window types consume the same verified plugin descriptors.
/// The same catalog and capacity checks apply to every originating page window.
fn widgets_menu(
    ui: &mut egui::Ui,
    model: &WorkspaceDefinition,
    page: Option<&WorkspacePage>,
    native: &[NativeWidgetType],
    busy: bool,
) -> Option<PageAction> {
    let Some(page) = page else {
        ds::button(ui, ButtonKind::Quiet, "Widgets", false)
            .on_disabled_hover_text("Create or select a page in this window first.");
        return None;
    };
    if busy {
        ds::button(ui, ButtonKind::Quiet, "Widgets", false)
            .on_disabled_hover_text("Wait for the project operation to finish.");
        return None;
    }
    let mut command = None;
    ds::form_menu(ui, "Widgets", |ui| {
        ui.label(format!("Insert into {}", page.name));
        // Kept for this session, so that several widgets can go to one side.
        let placement_id = egui::Id::unique("widget-catalog-placement");
        let mut placement = ui
            .ctx()
            .data(|data| data.get_temp::<Placement>(placement_id))
            .unwrap_or_default();
        ui.horizontal(|ui| {
            for choice in Placement::ALL {
                ui.selectable_value(&mut placement, choice, choice.label())
                    .on_hover_text(choice.help());
            }
        });
        ui.ctx()
            .data_mut(|data| data.insert_temp(placement_id, placement));
        ui.separator();
        let query_id = ui.make_persistent_id("widget-catalog-query");
        let mut query = ui
            .ctx()
            .data_mut(|data| data.get_temp::<String>(query_id))
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ds::text_field(
                ui,
                "Search widgets",
                egui::TextEdit::singleline(&mut query)
                    .char_limit(128)
                    .hint_text("Name or protocol")
                    .desired_width(160.0),
                false,
            );
            if ds::button(ui, ButtonKind::Quiet, "Clear search", true).clicked() {
                query.clear();
            }
        });
        let total = model.pages().iter().map(|page| page.widgets.len()).sum();
        let mut matches = 0;
        let searching = !query.trim().is_empty();
        let offer = |ui: &mut egui::Ui, entry: &Builtin| -> Option<WorkspaceCommand> {
            let instance = widget("", entry.kind, entry.label);
            let reason = capacity_reason(total, &instance, page);
            let clicked = ds::icon_button(
                ui,
                ButtonKind::Quiet,
                widget_icon(entry.kind),
                entry.label,
                reason.is_none(),
            )
            .on_disabled_hover_text(reason.unwrap_or_default())
            .clicked();
            if !clicked {
                return None;
            }
            match builtin_add_command(page, total, entry.kind, entry.label, placement) {
                Ok(add) => {
                    ui.close();
                    Some(add)
                }
                Err(error) => {
                    ui.label(error);
                    None
                }
            }
        };
        for entry in CATALOG
            .iter()
            .filter(|entry| entry.group.is_none() || searching)
        {
            if !catalog_matches(entry.kind, entry.label, &query) {
                continue;
            }
            matches += 1;
            if let Some(add) = offer(ui, entry) {
                command = Some(PageAction::Workspace(add));
            }
        }
        let template = catalog_matches("xcp template page", XCP_TEMPLATE_LABEL, &query);
        if searching && template {
            matches += 1;
            if xcp_template_button(ui, model, total) {
                command = Some(PageAction::AddXcpWorkspace);
                ui.close();
            }
        }
        if !searching {
            ui.separator();
            ds::icon_menu(ui, ToolbarIcon::Network, XCP_GROUP, |ui| {
                if xcp_template_button(ui, model, total) {
                    command = Some(PageAction::AddXcpWorkspace);
                    ui.close();
                }
                ui.separator();
                ui.weak(format!("Insert into {}", page.name));
                for entry in CATALOG
                    .iter()
                    .filter(|entry| entry.group == Some(XCP_GROUP))
                {
                    if let Some(add) = offer(ui, entry) {
                        command = Some(PageAction::Workspace(add));
                    }
                }
            });
            matches += 1;
        }
        if command.is_some() {
            query.clear();
        }
        if native
            .iter()
            .any(|item| catalog_matches(&item.binding.plugin, &item.title, &query))
        {
            ui.separator();
            ui.weak("Plugin widgets");
        }
        for item in native {
            if !catalog_matches(&item.binding.plugin, &item.title, &query) {
                continue;
            }
            matches += 1;
            if let Some(add) = native_add_button(ui, item, page, total, placement) {
                command = Some(PageAction::Workspace(add));
                query.clear();
            }
        }
        if matches == 0 {
            ds::empty_state(ui, "No matching widgets.");
        }
        ui.ctx().data_mut(|data| data.insert_temp(query_id, query));
    });
    command
}

/// Visible name of the XCP page template in the catalog.
const XCP_TEMPLATE_LABEL: &str = "XCP Workspace (new page)";

/// Catalog entry that creates the editable XCP page template.
fn xcp_template_button(ui: &mut egui::Ui, model: &WorkspaceDefinition, total: usize) -> bool {
    let room = model.pages().len() < MAX_WORKSPACE_PAGES && total + 7 <= MAX_WORKSPACE_WIDGETS;
    ds::icon_button(
        ui,
        ButtonKind::Quiet,
        ToolbarIcon::NewProject,
        XCP_TEMPLATE_LABEL,
        room,
    )
    .on_hover_text("New page with Symbol Explorer, DAQ Configuration, Session Manager, Packet Monitor, Signal Preview and Virtual ECU. Edit it like any page; nothing connects automatically.")
    .on_disabled_hover_text("Page or widget limit reached.")
    .clicked()
}

/// Build an instance command without changing the selected page or renderer state.
fn builtin_add_command(
    page: &WorkspacePage,
    total: usize,
    kind: &str,
    label: &str,
    placement: Placement,
) -> Result<WorkspaceCommand, String> {
    let mut instance = widget("", kind, label);
    if total >= MAX_WORKSPACE_WIDGETS || !widget_room(&instance, page) {
        return Err("Widget or workspace instance limit reached.".into());
    }
    instance.id = fresh_id()?;
    Ok(placement::add_command(page, instance, placement))
}

fn native_add_button(
    ui: &mut egui::Ui,
    widget: &NativeWidgetType,
    page: &WorkspacePage,
    total: usize,
    placement: Placement,
) -> Option<WorkspaceCommand> {
    if !ds::icon_button(
        ui,
        ButtonKind::Quiet,
        ToolbarIcon::Plugin,
        &widget.title,
        total < MAX_WORKSPACE_WIDGETS,
    )
    .on_hover_text(&widget.binding.plugin)
    .on_disabled_hover_text("Workspace instance limit reached.")
    .clicked()
    {
        return None;
    }
    let id = match fresh_id() {
        Ok(id) => id,
        Err(error) => {
            ui.label(error);
            return None;
        }
    };
    let configuration = match encode(&widget.binding) {
        Ok(value) => value,
        Err(error) => {
            ui.label(error);
            return None;
        }
    };
    ui.close();
    let instance = WidgetInstance {
        id,
        kind: NATIVE_WIDGET_KIND.into(),
        title: widget.title.clone(),
        configuration_version: 1,
        configuration,
    };
    Some(placement::add_command(page, instance, placement))
}

impl DetachedPage {
    /// Resolve the catalog target from this native window, not the root selection.
    pub(crate) fn widgets_menu(
        &self,
        ui: &mut egui::Ui,
        model: &WorkspaceDefinition,
        native: &[NativeWidgetType],
        busy: bool,
    ) -> Option<PageAction> {
        let page = model
            .pages()
            .iter()
            .find(|page| page.id == self.window.active);
        widgets_menu(ui, model, page, native, busy)
    }

    pub(crate) fn controls(
        &mut self,
        ui: &mut egui::Ui,
        model: &WorkspaceDefinition,
        windows: &WindowPlacement,
        personal: &PersonalChanges,
        _native: &[NativeWidgetType],
        sending: &ActiveJobs,
    ) -> Option<PageAction> {
        let mut action = None;
        let page = model
            .pages()
            .iter()
            .find(|page| page.id == self.window.active)?;
        design_system::native_scope(ui, |ui| {
            ds::chrome(ui, ChromeKind::PageStrip, |ui| {
                let budget = ActionBudget::new(
                    ui,
                    ui.make_persistent_id(("native-page-actions-width", self.window.id)),
                    true,
                );
                egui::ScrollArea::horizontal()
                    .id_salt(("native-page-tabs", self.window.id))
                    .max_width(budget.tabs_width)
                    .auto_shrink([true, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for id in &self.window.pages {
                                let Some(tab_page) =
                                    model.pages().iter().find(|page| page.id == *id)
                                else {
                                    continue;
                                };
                                ui.push_id(id, |ui| {
                                    let tab = ds::page_tab_with_sense(
                                        ui,
                                        id == &page.id,
                                        &tab_page.name,
                                        egui::Sense::click_and_drag(),
                                    );
                                    if tab.clicked() && id != &page.id {
                                        action = Some(PageAction::Window(WindowCommand::Select {
                                            window: self.window.id,
                                            page: id.clone(),
                                        }));
                                    }
                                    if ui.is_enabled() {
                                        tab.dnd_set_drag_payload(PageDrop::Page(id.clone()));
                                        if let Some(source) = tab.dnd_release_payload::<PageDrop>()
                                        {
                                            action =
                                                drop_on_page(model, windows, source.as_ref(), id);
                                        }
                                    }
                                    ds::form_context_menu(&tab, |ui| {
                                        if let Some(command) =
                                            page_menu(ui, tab_page, model, windows, personal)
                                        {
                                            action = Some(command);
                                        }
                                    });
                                });
                            }
                        });
                    });
                if let Some(page) = create_page_menu(ui, Some(model), &mut self.new_page) {
                    action = Some(PageAction::Window(WindowCommand::CreatePage {
                        window: self.window.id,
                        page: Box::new(page),
                    }));
                }
                let collapsed = budget.collapsed;
                let window_id = self.window.id;
                budget.show(ui, |ui| {
                    page_actions_menu(ui, &page.name, |ui| {
                        if ui
                            .add(icon_button(ToolbarIcon::Dock, "Return all pages to main"))
                            .clicked()
                        {
                            action = Some(PageAction::Window(WindowCommand::Close(window_id)));
                            ui.close();
                        }
                        ui.separator();
                        if let Some(command) = page_menu(ui, page, model, windows, personal) {
                            action = Some(command);
                        }
                    });
                    if collapsed {
                        return;
                    }
                    if ui
                        .add(icon_button(ToolbarIcon::Dock, "Return all pages to main"))
                        .clicked()
                    {
                        action = Some(PageAction::Window(WindowCommand::Close(window_id)));
                    }
                    ui.label(format!("Window {window_id} | {}", page.name));
                });
            });
        });
        if let Some(chosen) = minimized_toolbar(ui, page, personal, sending) {
            action = Some(chosen);
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_file_names_follow_titles_and_are_valid() {
        for (title, name) in [
            ("Engine analysis", "engine-analysis"),
            ("  Prüfstand: Größe & Öl ", "pruefstand-groesse-oel"),
            ("2. Fahrt_3", "fahrt_3"),
            ("CAN 1", "can-1"),
        ] {
            assert_eq!(page_file_name(title), name);
            assert!(canexus_project::valid_page_name(name));
        }
        assert_eq!(page_file_name("123 – …"), "");
        let long = page_file_name(&"wort ".repeat(40));
        assert!(long.len() <= 64 && canexus_project::valid_page_name(&long));
    }

    #[test]
    fn xcp_template_is_a_valid_page_of_independent_catalog_widgets() {
        let page = xcp_workspace_page("xcp").unwrap();
        let model = WorkspaceDefinition::new("xcp".into(), vec![page.clone()]).unwrap();
        assert_eq!(model.pages()[0].name, "XCP Workspace");
        let kinds: Vec<_> = page.widgets.iter().map(|w| w.kind.as_str()).collect();
        // Variables, a plot, values and parameters only; expert XCP widgets stay in the
        // catalog (DEV-DEC-056).
        assert_eq!(
            kinds,
            [
                "builtin.xcp.symbols",
                "builtin.graphics",
                "builtin.numeric",
                "builtin.xcp.calibration"
            ]
        );
        assert!(kinds.iter().all(|kind| builtin(kind).is_some()));
        let ids: HashSet<_> = page.widgets.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids.len(), page.widgets.len());
        for instance in &page.widgets {
            assert!(widget_room(instance, &page), "{}", instance.kind);
            assert!(read_view(instance, &".".into(), None).is_ok());
            assert_ne!(widget_icon(&instance.kind), ToolbarIcon::Plugin);
        }
        assert!(matches!(
            read_view(&page.widgets[0], &".".into(), None),
            Ok(View::Xcp(_))
        ));
    }

    #[test]
    fn j1939_widgets_keep_their_own_settings_across_save_and_reopen() {
        let directory = &Home::from(".");
        for kind in [NETWORK_KIND, DIAGNOSTICS_KIND] {
            assert_ne!(widget_icon(kind), ToolbarIcon::Plugin);
            // Two instances on one page, next to other widgets.
            let mut slots = WidgetSlots::default();
            let mut used = HashSet::new();
            let mut first = widget("a", kind, "A");
            first.configuration = r#"{"channel":1,"ecu":3,"previous":true}"#.into();
            let second = widget("b", kind, "B");
            let bindings = [first, second].map(|instance| {
                projected_binding(instance, &mut slots, &mut used, directory, true).unwrap()
            });
            assert_ne!(bindings[0].panel, bindings[1].panel);
            let saved = bindings.map(|binding| encode_view(&binding.view, directory).unwrap());
            assert_ne!(saved[0], saved[1]);
            for configuration in saved {
                let mut instance = widget("a", kind, "A");
                instance.configuration.clone_from(&configuration);
                let view = read_view(&instance, directory, None).unwrap();
                assert_eq!(encode_view(&view, directory).unwrap(), configuration);
            }
            for invalid in [r#"{"ecu":254}"#, r#"{"unknown":1}"#] {
                let mut instance = widget("a", kind, "A");
                instance.configuration = invalid.into();
                assert!(read_view(&instance, directory, None).is_err(), "{invalid}");
            }
        }
    }

    #[test]
    fn xcp_widgets_are_grouped_and_found_by_search() {
        assert!(CATALOG
            .iter()
            .filter(|entry| entry.kind.starts_with("builtin.xcp."))
            .all(|entry| entry.group == Some(XCP_GROUP)));
        assert!(CATALOG
            .iter()
            .filter(|entry| !entry.kind.starts_with("builtin.xcp."))
            .all(|entry| entry.group.is_none()));
        assert!(catalog_matches(
            "builtin.xcp.packets",
            "XCP Packet Monitor",
            "xcp packet"
        ));
        assert!(catalog_matches(
            "xcp template page",
            XCP_TEMPLATE_LABEL,
            "xcp workspace"
        ));
    }

    #[test]
    fn measurement_inventory_is_opt_in_and_preserves_instances_across_pages() {
        let model = sample_project_workspace().unwrap();
        let ids: Vec<_> = measurement_widgets(&model)
            .map(|(page, widget, _)| (page.id.as_str(), widget.id.as_str()))
            .collect();
        assert_eq!(
            ids,
            [
                ("analysis", "trace-1"),
                ("analysis", "trace-2"),
                ("analysis", "stats-1"),
                ("measurement", "graphics-1")
            ]
        );
        assert!(!Builtin::new("example", "Example").measurement);
        assert!(builtin("builtin.numeric").unwrap().measurement);
        assert!(
            !builtin("builtin.measurement_configuration")
                .unwrap()
                .measurement
        );
        assert!(measurement_widgets(&unconfigured_workspace().unwrap())
            .next()
            .is_none());
    }

    #[test]
    fn page_tab_reorder_uses_stable_ids_and_preserves_selection() {
        let mut model = sample_project_workspace().unwrap();
        let original = model.clone();
        let first = model.pages()[0].id.clone();
        let last = model.pages().last().unwrap().id.clone();
        assert!(reorder_page_on_tab(&model, &first, &first).is_none());
        assert!(reorder_page_on_tab(&model, "missing", &last).is_none());
        let command = reorder_page_on_tab(&model, &first, &last).unwrap();
        model.apply(command).unwrap();
        assert_eq!(model.pages().last().unwrap(), &original.pages()[0]);
        assert_eq!(model.active_page(), original.active_page());
        let command = reorder_page_on_tab(&model, &first, &original.pages()[1].id).unwrap();
        model.apply(command).unwrap();
        assert_eq!(model, original);
    }

    #[test]
    fn widget_tab_move_preserves_identity_and_rejects_stale_or_invalid_drops() {
        let mut model = sample_project_workspace().unwrap();
        let drag = WidgetTabDrag {
            source: "analysis".into(),
            widget: "trace-1".into(),
        };
        let widget = model.pages()[0]
            .widgets
            .iter()
            .find(|widget| widget.id == drag.widget)
            .unwrap()
            .clone();
        model
            .apply(WorkspaceCommand::AddPage {
                id: "target".into(),
                name: "Target".into(),
            })
            .unwrap();
        assert!(move_widget_on_tab(&model, &WindowPlacement::default(), &drag, "target").is_none());
        model
            .apply(WorkspaceCommand::SelectPage {
                page: drag.source.clone(),
            })
            .unwrap();
        assert!(
            move_widget_on_tab(&model, &WindowPlacement::default(), &drag, &drag.source).is_none()
        );
        assert!(
            move_widget_on_tab(&model, &WindowPlacement::default(), &drag, "missing").is_none()
        );
        let command =
            move_widget_on_tab(&model, &WindowPlacement::default(), &drag, "target").unwrap();
        model.apply(command).unwrap();
        let instances: Vec<_> = model
            .pages()
            .iter()
            .flat_map(|page| &page.widgets)
            .filter(|instance| instance.id == drag.widget)
            .collect();
        assert_eq!(instances, vec![&widget]);
        assert_eq!(model.pages().last().unwrap().widgets, vec![widget]);
        assert_eq!(model.active_page(), drag.source);
        assert!(move_widget_on_tab(&model, &WindowPlacement::default(), &drag, "target").is_none());
    }

    #[test]
    fn widget_transfer_respects_renderer_capacity() {
        let trace = widget("source", "builtin.trace", "Trace");
        let mut target = empty_page("target", "Target");
        for index in 0..MAX_TRACES_PER_PAGE {
            target
                .widgets
                .push(widget(&format!("trace-{index}"), "builtin.trace", "Trace"));
        }
        assert!(!widget_room(&trace, &target));
        assert!(target.widgets.pop().is_some());
        assert!(widget_room(&trace, &target));
        let inspector = widget("inspector", "builtin.inspector", "Inspector");
        assert!(widget_room(&inspector, &target));
        target.widgets.push(inspector.clone());
        assert!(widget_room(&inspector, &target));
    }

    #[test]
    fn widgets_with_their_own_settings_can_be_added_twice_to_a_page() {
        let directory = tempfile::tempdir().unwrap();
        for kind in [
            GENERATOR_KIND,
            NETWORK_KIND,
            DIAGNOSTICS_KIND,
            DIFFERENCE_KIND,
            "builtin.graphics",
        ] {
            let (mut pages, _, _) =
                ProjectPages::open(None, directory.path().to_path_buf()).unwrap();
            pages.apply(pages.first_page_command()).unwrap();
            for _ in 0..2 {
                assert_eq!(pages.builtin_widget_unavailable(kind), None, "{kind}");
                let command = pages.builtin_widget_command(kind).unwrap();
                pages.apply(command).unwrap();
            }
            let panels: HashSet<_> = pages.bindings.iter().map(Binding::panel).collect();
            assert_eq!(panels.len(), 2, "{kind}");
        }
    }

    #[test]
    fn odx_browser_and_diagnostics_have_separate_slots_after_reopening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let (mut pages, _, _) = ProjectPages::open(None, path.to_path_buf()).unwrap();
        pages.apply(pages.first_page_command()).unwrap();
        for kind in ["builtin.diagnostics", "builtin.odx"] {
            pages
                .apply(pages.builtin_widget_command(kind).unwrap())
                .unwrap();
        }
        let (restored, _, _) =
            ProjectPages::open(Some(pages.model().clone()), path.to_path_buf()).unwrap();
        assert_eq!(restored.only_panel("builtin.odx"), Some(Panel::Odx));
        assert_eq!(
            restored.only_panel("builtin.diagnostics"),
            Some(Panel::Diagnostics)
        );
        assert!(restored.builtin_widget_unavailable("builtin.odx").is_some());
    }

    #[test]
    fn inspector_instances_have_distinct_stable_widget_slots() {
        let directory = tempfile::tempdir().unwrap();
        let mut slots = WidgetSlots::default();
        let mut used = HashSet::new();
        let first = widget("inspector-a", "builtin.inspector", "Inspector A");
        let second = widget("inspector-b", "builtin.inspector", "Inspector B");
        let a = projected_binding(
            first.clone(),
            &mut slots,
            &mut used,
            &directory.path().into(),
            true,
        )
        .unwrap();
        let b = projected_binding(
            second,
            &mut slots,
            &mut used,
            &directory.path().into(),
            true,
        )
        .unwrap();
        assert!(a.is_inspector() && b.is_inspector());
        assert_ne!(a.panel(), b.panel());
        let moved = projected_binding(
            first,
            &mut slots,
            &mut HashSet::new(),
            &directory.path().into(),
            true,
        )
        .unwrap();
        assert_eq!(a.panel(), moved.panel());
    }

    #[test]
    fn device_assignments_of_hidden_pages_count_and_visible_ones_come_from_the_view() {
        use crate::canopen_description::binding::DeviceBinding;

        let device = |node| DeviceBinding {
            channel: 0,
            node,
            path: "drive.eds".into(),
        };
        let sample = sample_project_workspace().unwrap();
        let mut stored = sample.pages().to_vec();
        for widget in stored.iter_mut().flat_map(|page| &mut page.widgets) {
            if widget.kind == "builtin.canopen" {
                widget.configuration = encode(&CanopenPreferences {
                    bindings: vec![device(5)],
                    ..Default::default()
                })
                .unwrap();
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let open = |active: &str| {
            let model = WorkspaceDefinition::new(active.into(), stored.clone()).unwrap();
            ProjectPages::open(Some(model), directory.path().to_path_buf())
                .unwrap()
                .0
        };
        // The panel of the main window is stale while no page shows it.
        let hidden = open(sample.active_page());
        assert_eq!(hidden.canopen_device_bindings(&[device(9)]), [device(5)]);
        // An unsaved assignment in the visible explorer replaces the saved one.
        let visible = open("canopen");
        assert_eq!(visible.canopen_device_bindings(&[device(9)]), [device(9)]);
    }

    #[test]
    fn detached_pages_project_independent_widgets_and_restore_without_orphans() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, layout, mut views) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let trace = views.extras[0].0;
        views.extras[0].1.preferences.chronological.id = "123".into();
        pages.capture(&layout, &views).unwrap();
        let namespace = pages.window_namespace();
        let (layout, views) = pages
            .apply_window(WindowCommand::Move {
                page: "analysis".into(),
                target: WindowTarget::New,
                onto: None,
            })
            .unwrap();
        assert_eq!(pages.window_namespace(), namespace);
        assert!(pages.detached[0].layout.contains(&trace));
        assert!(!layout.contains(&trace));
        assert_eq!(views.extras[0].1.preferences.chronological.id, "123");
        let window = pages.detached[0].window.id;
        let (layout, views) = pages
            .apply_window(WindowCommand::Move {
                page: "measurement".into(),
                target: WindowTarget::Existing(window),
                onto: None,
            })
            .unwrap();
        assert_eq!(pages.detached.len(), 1);
        assert_eq!(pages.detached[0].window.pages, ["analysis", "measurement"]);
        assert!(!pages.contains_visible_panel(&layout, trace));
        assert!(pages.contains_dynamic_panel(trace));
        pages.capture(&layout, &views).unwrap();
        let (layout, views) = pages
            .apply_window(WindowCommand::Select {
                window,
                page: "analysis".into(),
            })
            .unwrap();
        assert!(pages.detached[0].layout.contains(&trace));
        assert_eq!(views.extras[0].0, trace);
        pages.capture(&layout, &views).unwrap();
        let saved = pages.model().clone();
        let placement = pages.windows().clone();
        let (restored, _, _) = ProjectPages::open_with_windows(
            Some(saved.clone()),
            directory.path().to_path_buf(),
            placement,
        )
        .unwrap();
        assert_eq!(restored.model(), &saved);
        assert_eq!(
            restored.detached[0].window.pages,
            ["analysis", "measurement"]
        );
        let (layout, _) = pages.apply_window(WindowCommand::Close(window)).unwrap();
        assert!(pages.detached.is_empty());
        assert!(layout.contains(&trace));
        assert!(pages.model().pages().iter().all(|page| !page.floating));
    }

    #[test]
    fn maximizing_is_reversible_and_never_changes_the_saved_dock_graph() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, layout, views) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let model = pages.model().clone();
        let panel = views.extras[0].0;
        pages.toggle_maximized(panel, &layout);
        assert_eq!(pages.maximized_panel(&layout), Some(panel));
        pages.capture(&layout, &views).unwrap();
        assert_eq!(pages.model(), &model);
        assert!(!pages.dirty(Some(&model)));
        pages.toggle_maximized(panel, &layout);
        assert_eq!(pages.maximized_panel(&layout), None);
        pages.toggle_maximized(panel, &layout);
        let (other, _) = pages
            .apply(WorkspaceCommand::SelectPage {
                page: "measurement".into(),
            })
            .unwrap();
        assert_eq!(pages.maximized_panel(&other), None);
        assert_eq!(pages.model().pages(), model.pages());
    }

    #[test]
    fn measurement_configuration_instances_have_independent_slots_and_no_portable_draft() {
        let directory = tempfile::tempdir().unwrap();
        let kind = "builtin.measurement_configuration";
        let first = widget("configuration-a", kind, "Measurement Configuration");
        let second = widget("configuration-b", kind, "Another configuration view");
        let mut slots = WidgetSlots::default();
        let mut used = HashSet::new();
        let first_binding = projected_binding(
            first.clone(),
            &mut slots,
            &mut used,
            &directory.path().into(),
            true,
        )
        .unwrap();
        let second_binding = projected_binding(
            second.clone(),
            &mut slots,
            &mut used,
            &directory.path().into(),
            true,
        )
        .unwrap();
        assert!(first_binding.is_measurement_configuration());
        assert!(second_binding.is_measurement_configuration());
        assert_ne!(first_binding.panel(), second_binding.panel());
        assert!(first_binding.baseline.is_empty());
        assert!(second_binding.baseline.is_empty());
        let mut target = empty_page("target", "Target");
        target.widgets.push(first.clone());
        assert!(widget_room(&second, &target));

        let restored = projected_binding(
            first,
            &mut slots,
            &mut HashSet::new(),
            &directory.path().into(),
            true,
        )
        .unwrap();
        assert_eq!(restored.panel(), first_binding.panel());
        let mut unsupported = second;
        unsupported.configuration = "{}".into();
        assert!(read_view(&unsupported, &directory.path().into(), None).is_err());
    }

    #[test]
    fn measurement_configuration_moves_duplicates_closes_and_restores() {
        configuration_widget_lifecycle("builtin.measurement_configuration");
    }

    #[test]
    fn database_moves_duplicates_closes_and_restores() {
        configuration_widget_lifecycle("builtin.database");
    }

    fn configuration_widget_lifecycle(kind: &str) {
        let directory = tempfile::tempdir().unwrap();
        let project_dir = directory.path().to_path_buf();
        let (mut pages, _, _) = ProjectPages::open(None, project_dir).unwrap();
        pages
            .apply(WorkspaceCommand::AddPage {
                id: "setup".into(),
                name: "Setup".into(),
            })
            .unwrap();
        pages
            .apply(WorkspaceCommand::AddWidget {
                page: "setup".into(),
                tabs: "root".into(),
                widget: widget("config", kind, "Measurement Configuration"),
            })
            .unwrap();
        let panel = pages.bindings[0].panel();
        pages
            .apply(WorkspaceCommand::AddPage {
                id: "analysis".into(),
                name: "Analysis".into(),
            })
            .unwrap();
        let (layout, _) = pages
            .apply(WorkspaceCommand::MoveWidget {
                widget: "config".into(),
                page: "analysis".into(),
                tabs: "root".into(),
            })
            .unwrap();
        assert!(layout.contains(&panel));
        let (layout, views) = pages
            .apply(WorkspaceCommand::DuplicateWidget {
                widget: "config".into(),
                new_id: "config-copy".into(),
                title: "Configuration copy".into(),
                page: "analysis".into(),
                tabs: "root".into(),
            })
            .unwrap();
        assert_eq!(pages.bindings.len(), 2);
        let copy = pages.bindings[1].panel();
        assert_ne!(panel, copy);
        assert!(layout.contains(&copy));
        pages.capture(&layout, &views).unwrap();
        let saved = pages.model().clone();
        assert!(saved
            .pages()
            .iter()
            .flat_map(|page| &page.widgets)
            .all(|widget| widget.configuration.is_empty()));
        pages
            .apply(WorkspaceCommand::RemoveWidget {
                widget: "config".into(),
            })
            .unwrap();
        assert!(!pages.contains_dynamic_panel(panel));
        assert!(pages.contains_dynamic_panel(copy));

        let (restored, layout, _) =
            ProjectPages::open(Some(saved.clone()), directory.path().to_path_buf()).unwrap();
        assert_eq!(restored.model(), &saved);
        assert_eq!(restored.bindings.len(), 2);
        assert!(restored
            .bindings
            .iter()
            .all(|binding| { binding.instance.kind == kind && layout.contains(&binding.panel()) }));
    }

    #[test]
    fn database_catalog_and_configuration_contract() {
        let kind = "builtin.database";
        let entry = builtin(kind).unwrap();
        assert_eq!(entry.label, "Database");
        assert!(!entry.measurement);
        assert!(catalog_matches(kind, entry.label, "dbc"));
        assert_ne!(widget_icon(kind), ToolbarIcon::Plugin);
        let mut instance = widget("database", kind, entry.label);
        let directory = tempfile::tempdir().unwrap();
        let view = read_view(&instance, &directory.path().into(), None).unwrap();
        assert!(matches!(view, View::Database(_)));
        assert!(encode_view(&view, &directory.path().into())
            .unwrap()
            .is_empty());
        instance.configuration = "{}".into();
        assert!(read_view(&instance, &directory.path().into(), None).is_err());
    }

    #[test]
    fn global_catalog_commands_target_the_originating_page_and_select_new_widgets() {
        let mut model = sample_project_workspace().unwrap();
        let root = model.active_page().to_owned();
        let page = model.pages().iter().find(|page| page.id != root).unwrap();
        let target = page.id.clone();
        let first = builtin_add_command(
            page,
            0,
            "builtin.numeric",
            "Numeric Display",
            Placement::Tab,
        )
        .unwrap();
        let WorkspaceCommand::AddWidgetBeside { widget, .. } = &first else {
            panic!("expected add command");
        };
        let first_id = widget.id.clone();
        model.apply(first).unwrap();
        let page = model.pages().iter().find(|page| page.id == target).unwrap();
        assert!(page.widgets.iter().any(|widget| widget.id == first_id));
        let second = builtin_add_command(
            page,
            0,
            "builtin.numeric",
            "Numeric Display",
            Placement::Tab,
        )
        .unwrap();
        let WorkspaceCommand::AddWidgetBeside { widget, .. } = &second else {
            panic!("expected add command");
        };
        assert_ne!(widget.id, first_id);
        let second_id = widget.id.clone();
        model.apply(second).unwrap();
        let page = model.pages().iter().find(|page| page.id == target).unwrap();
        assert!(page.widgets.iter().any(|widget| widget.id == second_id));
        assert!(page.nodes.iter().any(|node| matches!(
            node,
            DockNode::Tabs { widgets, active, .. } if widgets.get(*active) == Some(&second_id)
        )));
        assert_eq!(model.active_page(), root);
        assert!(builtin_add_command(
            page,
            MAX_WORKSPACE_WIDGETS,
            "builtin.trace",
            "Trace",
            Placement::Tab
        )
        .is_err());
    }

    #[test]
    fn catalog_search_matches_names_and_protocols_without_changing_widget_kinds() {
        assert!(catalog_matches(
            "builtin.xcp.packets",
            "XCP Packet Monitor",
            "XCP monitor"
        ));
        assert!(catalog_matches(
            "builtin.signals",
            "Signal Explorer",
            "explorer"
        ));
        assert!(catalog_matches("builtin.trace", "Trace", "  "));
        assert!(!catalog_matches("builtin.trace", "Trace", "CANopen"));
        assert!(!catalog_matches(
            "builtin.xcp.packets",
            "XCP Packet Monitor",
            "xcp trace"
        ));
    }

    #[test]
    fn rendering_page_controls_at_different_widths_preserves_the_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let original = pages.model().clone();
        let context = egui::Context::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            for density in [
                design_system::Density::Compact,
                design_system::Density::Comfortable,
            ] {
                design_system::configure_density(&context, density);
                for width in [320.0, 740.0, 1280.0] {
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 420.0),
                        )),
                        ..Default::default()
                    };
                    let mut output = context.run_ui(input, |ui| {
                        assert!(pages.controls(ui, &[], &ActiveJobs::new()).is_none());
                    });
                    output.textures_delta.clear();
                    assert_eq!(pages.model(), &original);
                }
            }
        }
    }

    #[test]
    fn widget_chrome_is_one_slim_icon_row_without_text_buttons() {
        let directory = tempfile::tempdir().unwrap();
        let (pages, _, _) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let binding = pages.bindings.first().unwrap().clone();
        let context = egui::Context::default();
        for density in [
            design_system::Density::Compact,
            design_system::Density::Comfortable,
        ] {
            design_system::configure_density(&context, density);
            for maximized in [false, true] {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 300.0),
                    )),
                    ..Default::default()
                };
                let mut height = 0.0;
                let mut width_reserved = 0.0;
                let mut output = context.run_ui(input, |ui| {
                    let top = ui.cursor().top();
                    width_reserved = widget_chrome_actions_width(ui);
                    assert!(widget_chrome(ui, &binding, "analysis", maximized).is_none());
                    height = ui.cursor().top() - top;
                });
                output.textures_delta.clear();
                assert!((24.0..40.0).contains(&height), "chrome row height {height}");
                assert!(width_reserved >= 48.0);
            }
        }
    }

    #[test]
    fn sample_workspace_has_editable_pages_and_round_trips_without_changes() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, layout, views) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        assert_eq!(pages.model().pages().len(), 5);
        assert_eq!(views.extras.len(), 2);
        assert!(views.extras.iter().all(|(panel, _)| layout.contains(panel)));
        assert!(!layout.contains(&Panel::Trace));
        assert!(!layout.contains(&Panel::ComparisonTrace));
        let original = pages.model().clone();
        pages.capture(&layout, &views).unwrap();
        assert_eq!(pages.model(), &original);
        assert!(!pages.dirty(Some(&original)));
    }

    #[test]
    fn empty_work_area_hint_follows_pages_and_widgets() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) = ProjectPages::open(None, directory.path().to_path_buf()).unwrap();
        assert_eq!(
            pages.root_empty_hint().as_deref(),
            Some("Create a page with + in the page strip to start.")
        );
        pages
            .apply(WorkspaceCommand::AddPage {
                id: "engine".into(),
                name: "Engine".into(),
            })
            .unwrap();
        assert_eq!(
            pages.root_empty_hint().as_deref(),
            Some("Engine is empty. Add widgets from the Widgets menu.")
        );
        pages
            .apply(WorkspaceCommand::AddWidget {
                page: "engine".into(),
                tabs: "root".into(),
                widget: widget("trace", "builtin.trace", "Trace"),
            })
            .unwrap();
        assert_eq!(pages.root_empty_hint(), None);
    }

    fn render_empty_work_area(pages: &ProjectPages) -> Option<PageAction> {
        let context = egui::Context::default();
        let mut action = None;
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            action = pages.empty_work_area(ui, false);
        });
        output.textures_delta.clear();
        action
    }

    #[test]
    fn first_page_command_uses_a_free_valid_page_name() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) = ProjectPages::open(None, directory.path().to_path_buf()).unwrap();
        let WorkspaceCommand::AddPage { id, name } = pages.first_page_command() else {
            panic!("expected AddPage");
        };
        assert_eq!((id.as_str(), name.as_str()), ("main", "Main"));
        assert!(canexus_project::valid_page_name(&id));
        pages.apply(pages.first_page_command()).unwrap();
        let WorkspaceCommand::AddPage { id, .. } = pages.first_page_command() else {
            panic!("expected AddPage");
        };
        assert_eq!(id, "main-2");
        assert!(canexus_project::valid_page_name(&id));
        pages.apply(pages.first_page_command()).unwrap();
        assert_eq!(active_page(pages.model()).id, "main-2");
    }

    #[test]
    fn empty_work_area_actions_follow_pages_and_widgets() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) = ProjectPages::open(None, directory.path().to_path_buf()).unwrap();
        // Rendering alone never mutates the project.
        assert!(render_empty_work_area(&pages).is_none());
        assert!(!pages.has_pages());
        pages.apply(pages.first_page_command()).unwrap();
        assert!(render_empty_work_area(&pages).is_none());
        // Every quick widget is registered and insertable on an empty page.
        for kind in QUICK_WIDGETS {
            assert!(builtin(kind).is_some(), "{kind}");
            assert_eq!(pages.builtin_widget_unavailable(kind), None, "{kind}");
        }
        let command = pages.builtin_widget_command(QUICK_WIDGETS[0]).unwrap();
        pages.apply(command).unwrap();
        assert_eq!(pages.root_empty_hint(), None);
        assert!(render_empty_work_area(&pages).is_none());
    }

    #[test]
    fn new_project_has_no_pages_or_widgets_until_explicit_creation() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, layout, views) =
            ProjectPages::open(None, directory.path().to_path_buf()).unwrap();
        assert!(!pages.has_pages());
        assert!(!pages.dirty(None));
        assert!(layout.root.is_none());
        assert!(layout.floating.is_empty());
        assert!(views.extras.is_empty());
        assert!(pages.bindings.is_empty());
        pages.capture(&layout, &views).unwrap();
        let (layout, _) = pages
            .apply(WorkspaceCommand::AddPage {
                id: "workspace".into(),
                name: "Workspace".into(),
            })
            .unwrap();
        assert!(pages.has_pages());
        assert!(pages.dirty(None));
        assert_eq!(pages.model().pages().len(), 1);
        assert!(layout.root.is_none());
        let (layout, views) = pages
            .apply(WorkspaceCommand::AddWidget {
                page: "workspace".into(),
                tabs: "root".into(),
                widget: widget("first-trace", "builtin.trace", "Trace"),
            })
            .unwrap();
        assert_eq!(views.extras.len(), 1);
        assert!(layout.root.is_some());
        let saved = pages.model().clone();
        assert!(pages
            .apply(WorkspaceCommand::RemovePage {
                page: "workspace".into(),
                discard_widgets: false,
            })
            .is_err());
        let (layout, views) = pages
            .apply(WorkspaceCommand::RemovePage {
                page: "workspace".into(),
                discard_widgets: true,
            })
            .unwrap();
        assert!(!pages.has_pages());
        assert!(pages.dirty(Some(&saved)));
        assert!(!pages.dirty(None));
        assert!(layout.root.is_none());
        assert!(views.extras.is_empty());
        let (layout, _) = pages.restore_saved(Some(saved)).unwrap();
        assert!(pages.has_pages());
        assert!(layout.root.is_some());
        let (layout, _) = pages.restore_saved(None).unwrap();
        assert!(!pages.has_pages());
        assert!(!pages.dirty(None));
        assert!(layout.root.is_none());
    }

    #[test]
    fn switching_pages_preserves_independent_trace_preferences_and_titles() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, layout, mut views) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let first = views.extras[0].0;
        let second = views.extras[1].0;
        views.extras[0].1.fixed = true;
        views.extras[0].1.preferences.chronological.id = "123".into();
        views.extras[1].1.preferences.chronological.id = "456".into();
        pages.capture(&layout, &views).unwrap();

        let (empty, blank_views) = pages
            .apply(WorkspaceCommand::AddPage {
                id: "custom".into(),
                name: "Custom".into(),
            })
            .unwrap();
        assert!(empty.root.is_none());
        assert!(blank_views.extras.is_empty());
        let (layout, mut views) = pages
            .apply(WorkspaceCommand::AddWidget {
                page: "custom".into(),
                tabs: "root".into(),
                widget: widget("custom-trace", "builtin.trace", "Independent Trace"),
            })
            .unwrap();
        let custom_panel = views.extras[0].0;
        views.extras[0].1.preferences.chronological.id = "789".into();
        pages.capture(&layout, &views).unwrap();

        let (_, analysis) = pages
            .apply(WorkspaceCommand::SelectPage {
                page: "analysis".into(),
            })
            .unwrap();
        assert_eq!(analysis.extras[0].0, first);
        assert_eq!(analysis.extras[1].0, second);
        assert!(analysis.extras[0].1.fixed);
        assert_eq!(analysis.extras[0].1.preferences.chronological.id, "123");
        assert_eq!(analysis.extras[1].1.preferences.chronological.id, "456");

        let (_, custom) = pages
            .apply(WorkspaceCommand::SelectPage {
                page: "custom".into(),
            })
            .unwrap();
        assert_eq!(custom.extras[0].0, custom_panel);
        assert_ne!(custom_panel, first);
        assert_eq!(custom.extras[0].1.preferences.chronological.id, "789");
        assert_eq!(pages.bindings[0].title(), "Independent Trace");
    }

    #[test]
    fn moving_and_duplicating_trace_uses_distinct_stable_keys() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, views) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let original = views.extras[0].0;
        pages
            .apply(WorkspaceCommand::AddPage {
                id: "target".into(),
                name: "Target".into(),
            })
            .unwrap();
        let (_, moved) = pages
            .apply(WorkspaceCommand::MoveWidget {
                widget: "trace-1".into(),
                page: "target".into(),
                tabs: "root".into(),
            })
            .unwrap();
        assert_eq!(moved.extras[0].0, original);
        let (_, duplicate) = pages
            .apply(WorkspaceCommand::DuplicateWidget {
                widget: "trace-1".into(),
                new_id: "trace-copy".into(),
                title: "Copy".into(),
                page: "target".into(),
                tabs: "root".into(),
            })
            .unwrap();
        assert_eq!(duplicate.extras[0].0, original);
        assert_ne!(duplicate.extras[1].0, original);
        let copy = duplicate.extras[1].0;
        pages
            .apply(WorkspaceCommand::RemoveWidget {
                widget: "trace-1".into(),
            })
            .unwrap();
        assert!(!pages.contains_dynamic_panel(original));
        assert!(pages.contains_dynamic_panel(copy));
    }

    #[test]
    fn multiple_graphics_round_trip_independent_preferences() {
        let directory = tempfile::tempdir().unwrap();
        let page = tab_page(
            "test",
            "Test",
            vec![
                widget("a", "builtin.graphics", "A"),
                widget("b", "builtin.graphics", "B"),
                widget("c", "builtin.numeric", "Values"),
            ],
        );
        let model = WorkspaceDefinition::new("test".into(), vec![page]).unwrap();
        let (mut pages, layout, mut views) =
            ProjectPages::open(Some(model), directory.path().to_path_buf()).unwrap();
        assert_eq!(views.graphics.len(), 3);
        assert!(pages
            .graphics_panels()
            .any(|(panel, _, kind)| kind == DisplayKind::Numeric && panel == views.graphics[2].0));
        let first = views.graphics[0].0;
        let second = views.graphics[1].0;
        assert_ne!(first, second);
        views.graphics[0].1.follow = false;
        views.graphics[1].1.follow_window = 10.0;
        pages.capture(&layout, &views).unwrap();
        let (_, restored) = pages.restore_saved(Some(pages.model().clone())).unwrap();
        assert_eq!(restored.graphics, views.graphics);
    }

    #[test]
    fn legacy_trace_projection_with_missing_elf_is_clean_until_edited() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("canexus.toml");
        let manifest = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\nelf = ['build/firmware.elf']\n";
        std::fs::write(&file, manifest).unwrap();
        let mut instance = widget("trace-a", "builtin.trace", "Trace");
        let mut legacy = TraceView::default();
        legacy.preferences.time_filter_version = 0;
        legacy.preferences.chronological.time_ms = "10..20".into();
        instance.configuration = serde_json::to_string(&legacy).unwrap();
        let page = tab_page("analysis", "Analysis", vec![instance.clone()]);
        let model = WorkspaceDefinition::new("analysis".into(), vec![page]).unwrap();
        let mut editor = canexus_project::WorkspaceEdit::open(&file).unwrap();
        editor.save(Some(&model)).unwrap();
        let page_file = directory
            .path()
            .join("canexus/pages/analysis/trace-trace-a.toml");
        let original = std::fs::read(&page_file).unwrap();

        let (loaded, mut editor) = canexus_project::WorkspaceEdit::open_project(&file).unwrap();
        assert!(loaded.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == canexus_project::DiagnosticCode::MissingResource
        }));
        let saved = loaded.definition.workspace;
        let (mut pages, layout, mut views) =
            ProjectPages::open(saved.clone(), directory.path().to_path_buf()).unwrap();
        let mut trace = Trace::default();
        views.extras[0].1.clone().restore(&mut trace, false);
        views.extras[0].1 = TraceView::from_trace(&trace);
        assert!(views.extras[0]
            .1
            .preferences
            .chronological
            .time_ms
            .is_empty());
        for _ in 0..2 {
            pages.capture(&layout, &views).unwrap();
            assert!(!pages.dirty(saved.as_ref()));
            assert_eq!(pages.model().pages()[0].widgets, vec![instance.clone()]);
        }

        let mut draft = editor.saved_draft().unwrap();
        draft.workspace = Some(pages.model().clone());
        assert!(editor.save_project(&draft).unwrap().files.is_empty());
        assert_eq!(std::fs::read(&page_file).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), manifest);

        // A filter is personal, the Trace mode is the project's.
        views.extras[0].1.preferences.chronological.id = "123".into();
        pages.capture(&layout, &views).unwrap();
        assert!(!pages.dirty(saved.as_ref()));
        views.extras[0].1.fixed = true;
        pages.capture(&layout, &views).unwrap();
        assert!(pages.dirty(saved.as_ref()));
        draft.workspace = Some(pages.model().clone());
        let report = editor.save_project(&draft).unwrap();
        assert!(report.is_complete());
        assert_eq!(report.files.len(), 1);
        assert_eq!(
            report.files[0].relative_path,
            "canexus/pages/analysis/trace-trace-a.toml"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), manifest);
    }

    #[test]
    fn trace_editor_edge_round_trips_and_accepts_legacy_placement() {
        use crate::trace_filter_ui::Edge;
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            let trace = Trace {
                tool_edge: edge,
                ..Trace::default()
            };
            let encoded = serde_json::to_string(&TraceView::from_trace(&trace)).unwrap();
            let saved: TraceView = serde_json::from_str(&encoded).unwrap();
            let mut restored = Trace::default();
            saved.restore(&mut restored, false);
            assert_eq!(restored.tool_edge, edge);
            assert_eq!(encoded.contains("tools_far_edge"), edge.is_far());
        }
        let mut restored = Trace::default();
        for (json, edge) in [(r#"{"side_tools":true}"#, Edge::Left), ("{}", Edge::Top)] {
            serde_json::from_str::<TraceView>(json)
                .unwrap()
                .restore(&mut restored, false);
            assert_eq!(restored.tool_edge, edge);
        }
    }

    #[test]
    fn named_trace_filter_groups_are_portable_and_mode_independent() {
        use crate::trace_filter_groups::{DbcBinding, FilterKind, Target};
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut view = TraceView::default();
        let key = view.preferences.groups.groups[0].key;
        let target = Target {
            id: 0x123,
            extended: false,
            channel: Some(0),
            dbc: Some(DbcBinding {
                path: Some(first.path().join("signals.dbc")),
                scope: Some(0),
                message: "Engine".into(),
                signal: Some("Speed".into()),
            }),
        };
        for kind in FilterKind::ALL {
            view.preferences
                .groups
                .add_targets(key, kind, std::slice::from_ref(&target))
                .unwrap();
        }
        view.preferences.groups.groups[0].name = "Engine signals".into();
        view.preferences.groups.groups[0].pass[0].condition = "> 42".into();
        let mut instance = widget("trace-a", "builtin.trace", "A");
        instance.configuration =
            encode_view(&View::Trace(Box::new(view)), &first.path().into()).unwrap();
        assert!(!instance
            .configuration
            .contains(&first.path().display().to_string()));
        let View::Trace(relocated) = read_view(&instance, &second.path().into(), None).unwrap()
        else {
            panic!("expected Trace configuration");
        };
        let groups = &relocated.preferences.groups;
        assert_eq!(groups.groups[0].name, "Engine signals");
        assert_eq!(groups.groups[0].pass[0].condition, "> 42");
        for rule in groups.groups[0].all_rules() {
            assert_eq!(
                rule.target.dbc.as_ref().unwrap().path,
                Some(second.path().join("signals.dbc"))
            );
        }
        let mut trace = Trace::default();
        relocated.restore(&mut trace, false);
        assert_eq!(
            trace.controls.get(TraceMode::Chronological).groups,
            trace.controls.get(TraceMode::Fixed).groups
        );
    }

    /// A filter file copied by hand into the folder of another Trace is a
    /// group of that Trace. Nothing in it refers to the first one.
    #[test]
    fn a_copied_filter_file_works_in_another_trace() {
        use crate::trace_filter_groups::{FilterKind, Target};
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("canexus.toml");
        let channels = |names: &[&str]| {
            let mut text = "schema_version = 1\n[project]\nname = 'ECU'\n".to_owned();
            for name in names {
                text += &format!("[channels.{name}]\ntype = 'can'\nbitrate = 500000\n");
            }
            std::fs::write(&project, text).unwrap();
            canexus_project::load(&project).unwrap()
        };
        let home = Home::of(&channels(&["body"]));
        let mut view = TraceView::default();
        let groups = &mut view.preferences.groups;
        let target = Target {
            id: 0x123,
            extended: false,
            channel: Some(0),
            dbc: None,
        };
        groups.add_targets(1, FilterKind::Stop, &[target]).unwrap();
        groups.groups[0].name = "Motor".into();
        groups.groups[0].enabled = true;
        groups.renamed(1);
        let name = format!("{}.toml", groups.groups[0].file);
        let mut a = widget("a", "builtin.trace", "A");
        a.configuration = encode_view(&View::Trace(Box::new(view)), &home).unwrap();
        let page = tab_page("main", "Main", vec![a, widget("b", "builtin.trace", "B")]);
        let model = WorkspaceDefinition::new("main".into(), vec![page]).unwrap();
        let mut editor = canexus_project::WorkspaceEdit::open(&project).unwrap();
        editor.save(Some(&model)).unwrap();
        let folder = directory.path().join("canexus/pages/main");
        let file = folder.join("trace-a/filters").join(&name);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "schema_version = 1\n\nname = \"Motor\"\n\nchannel = \"body\"\n\npass = [\n]\n\nstop = [\n  { id = \"0x123\" },\n]\n"
        );
        std::fs::create_dir_all(folder.join("trace-b/filters")).unwrap();
        std::fs::copy(&file, folder.join("trace-b/filters").join(&name)).unwrap();
        // Somebody else adds a channel that is counted first.
        let project = channels(&["aux", "body"]);
        let home = Home::of(&project);
        let opened = project.definition.workspace;
        let widgets = &opened.as_ref().unwrap().pages()[0].widgets;
        for (widget, enabled) in widgets.iter().zip([true, false]) {
            let View::Trace(view) = read_view(widget, &home, None).unwrap() else {
                panic!("expected Trace configuration");
            };
            let groups = &view.preferences.groups.groups;
            assert_eq!((groups.len(), groups[0].name.as_str()), (1, "Motor"));
            assert_eq!(groups[0].stop[0].target.channel, Some(1));
            // Which groups are on is not a part of the file.
            assert_eq!(groups[0].enabled, enabled);
        }
    }

    #[test]
    fn third_trace_has_independent_settings() {
        let directory = tempfile::tempdir().unwrap();
        let page = tab_page(
            "test",
            "Test",
            vec![
                widget("a", "builtin.trace", "A"),
                widget("b", "builtin.trace", "B"),
                widget("c", "builtin.trace", "C"),
            ],
        );
        let model = WorkspaceDefinition::new("test".into(), vec![page]).unwrap();
        let (mut pages, layout, mut views) =
            ProjectPages::open(Some(model), directory.path().to_path_buf()).unwrap();
        assert_eq!(views.extras.len(), 3);
        assert!(layout.contains(&views.extras[2].0));
        views.extras[2].1.preferences.chronological.id = "789".into();
        pages.capture(&layout, &views).unwrap();
        let restored = project(
            &pages.model().pages()[0],
            &directory.path().into(),
            &mut WidgetSlots::default(),
        )
        .unwrap();
        assert_eq!(
            restored.views.extras[2].1.preferences.chronological.id,
            "789"
        );
        assert_ne!(
            restored.views.extras[0].1.preferences.chronological.id,
            "789"
        );
    }

    #[test]
    fn independent_display_instances_and_unknown_plugin_payload_survive_capture() {
        let directory = tempfile::tempdir().unwrap();
        let mut unknown = widget("external", "vendor.widget", "External");
        unknown.configuration_version = 7;
        unknown.configuration = "opaque provider state".into();
        let page = tab_page(
            "test",
            "Test",
            vec![
                widget("values-a", "builtin.numeric", "Values A"),
                widget("values-b", "builtin.numeric", "Values B"),
                unknown.clone(),
            ],
        );
        let model = WorkspaceDefinition::new("test".into(), vec![page]).unwrap();
        let (mut pages, layout, mut views) =
            ProjectPages::open(Some(model), directory.path().to_path_buf()).unwrap();
        let first = pages.bindings[0].panel;
        assert_ne!(first, pages.bindings[1].panel);
        let (_, view) = views
            .graphics
            .iter_mut()
            .find(|(panel, _)| *panel == first)
            .unwrap();
        view.numeric_precision = Some(5);
        pages.capture(&layout, &views).unwrap();
        let widgets = &pages.model().pages()[0].widgets;
        assert!(widgets[0]
            .configuration
            .contains("\"numeric_precision\": 5"));
        assert!(widgets[1].configuration.is_empty());
        assert_eq!(widgets[2], unknown);
    }

    #[test]
    fn native_widget_identity_survives_detached_window_transfer_and_restore() {
        let directory = tempfile::tempdir().unwrap();
        let provider = NativeWidget {
            plugin: "example.echo".into(),
            panel: "counter".into(),
            state_version: 1,
        };
        let mut instance = widget("native-widget", NATIVE_WIDGET_KIND, "Native counter");
        instance.configuration = encode(&provider).unwrap();
        let model = WorkspaceDefinition::new(
            "first".into(),
            vec![
                tab_page("first", "First", vec![instance.clone()]),
                empty_page("second", "Second"),
            ],
        )
        .unwrap();
        let (mut pages, layout, views) =
            ProjectPages::open(Some(model), directory.path().to_path_buf()).unwrap();
        let key = pages.bindings[0].panel;
        pages.capture(&layout, &views).unwrap();
        let (layout, views) = pages
            .apply_window(WindowCommand::Move {
                page: "second".into(),
                target: WindowTarget::New,
                onto: None,
            })
            .unwrap();
        let window = pages.detached[0].window.id;
        pages.capture(&layout, &views).unwrap();
        let (layout, views) = pages
            .apply(WorkspaceCommand::MoveWidget {
                widget: instance.id.clone(),
                page: "second".into(),
                tabs: "root".into(),
            })
            .unwrap();
        assert!(!layout.contains(&key));
        assert!(pages.detached[0].layout.contains(&key));
        assert!(
            matches!(&pages.detached[0].bindings[0].view, View::Native(value) if value == &provider)
        );
        pages.capture(&layout, &views).unwrap();
        let (layout, views) = pages.apply_window(WindowCommand::Close(window)).unwrap();
        assert!(layout.contains(&key));
        pages.capture(&layout, &views).unwrap();
        assert_eq!(pages.model().pages()[1].widgets, vec![instance]);
    }

    #[test]
    fn native_widget_keeps_provider_and_identity_across_float_and_page_move() {
        let directory = tempfile::tempdir().unwrap();
        let provider = NativeWidget {
            plugin: "example.echo".into(),
            panel: "counter".into(),
            state_version: 1,
        };
        let mut instance = widget("native-widget", NATIVE_WIDGET_KIND, "Native counter");
        instance.configuration = encode(&provider).unwrap();
        let trace = widget("trace-widget", "builtin.trace", "Trace");
        let model = WorkspaceDefinition::new(
            "first".into(),
            vec![
                tab_page("first", "First", vec![instance.clone(), trace.clone()]),
                empty_page("second", "Second"),
            ],
        )
        .unwrap();
        let (mut pages, mut layout, views) =
            ProjectPages::open(Some(model), directory.path().to_path_buf()).unwrap();
        let key = pages.bindings[0].panel;
        assert!(matches!(&pages.bindings[0].view, View::Native(value) if value == &provider));
        layout
            .apply_with_permissions(
                craft_ui::docking::Action::Float {
                    panel: key,
                    rect: [48.0, 64.0, 640.0, 420.0],
                },
                crate::panel_permissions,
            )
            .unwrap();
        pages.capture(&layout, &views).unwrap();
        assert_eq!(
            pages.model().pages()[0].widgets,
            vec![instance.clone(), trace]
        );
        assert_eq!(pages.model().pages()[0].floating_groups.len(), 1);
        pages
            .apply(WorkspaceCommand::MoveWidget {
                widget: instance.id.clone(),
                page: "second".into(),
                tabs: "root".into(),
            })
            .unwrap();
        let (layout, views) = pages
            .apply(WorkspaceCommand::SelectPage {
                page: "second".into(),
            })
            .unwrap();
        assert_eq!(pages.bindings[0].panel, key);
        pages.capture(&layout, &views).unwrap();
        assert_eq!(pages.model().pages()[1].widgets, vec![instance.clone()]);

        // No plugin is activated by opening/restoring a portable page.
        let (restored, _, _) =
            ProjectPages::open(Some(pages.model().clone()), directory.path().to_path_buf())
                .unwrap();
        assert!(matches!(&restored.bindings[0].view, View::Native(value) if value == &provider));
        assert_eq!(restored.model().pages()[1].widgets, vec![instance]);
    }

    #[test]
    fn layout_change_preserves_widget_identity_and_persists_split_and_floating_intent() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, mut layout, views) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let before = pages.model().pages()[0].widgets.clone();
        let inspector = pages
            .bindings
            .iter()
            .find(|binding| binding.is_inspector())
            .unwrap()
            .panel();
        let Node::Split { size, .. } = layout.root.as_mut().unwrap() else {
            panic!("split expected")
        };
        *size = SplitSize::Ratio(0.65);
        layout
            .apply_with_permissions(
                craft_ui::docking::Action::Float {
                    panel: inspector,
                    rect: [48.0, 64.0, 640.0, 420.0],
                },
                crate::panel_permissions,
            )
            .unwrap();
        pages.capture(&layout, &views).unwrap();
        let page = &pages.model().pages()[0];
        assert_eq!(page.widgets, before);
        assert!(matches!(
            page.nodes[0],
            DockNode::Split {
                ratio_per_mille: 650,
                ..
            }
        ));
        assert_eq!(page.floating_groups[0].width, 640);
        let restored =
            project(page, &directory.path().into(), &mut WidgetSlots::default()).unwrap();
        let restored_inspector = restored
            .bindings
            .iter()
            .find(|binding| binding.is_inspector())
            .unwrap()
            .panel();
        assert!(restored.layout.floating[0].contains(&restored_inspector));
        assert!(restored.layout.floating[0].native.is_none());
    }

    #[test]
    fn minimizing_keeps_identity_and_settings_and_restores_the_same_widget() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let before = pages
            .bindings
            .iter()
            .find(|binding| binding.instance.id == "signals-1")
            .unwrap()
            .clone();
        let (layout, _) = pages
            .apply(WorkspaceCommand::MinimizeWidget {
                widget: "signals-1".into(),
            })
            .unwrap();
        assert!(!layout.contains(&before.panel()));
        assert!(pages
            .bindings
            .iter()
            .all(|binding| binding.instance.id != "signals-1"));
        let page = active_page(pages.model());
        assert_eq!(page.minimized, ["signals-1"]);
        let kept = page.widgets.iter().find(|w| w.id == "signals-1").unwrap();
        assert_eq!(kept, &before.instance);

        // Capturing the layout while minimized never drops the instance.
        let views = Views::default();
        pages.capture(&layout, &views).unwrap();
        assert!(active_page(pages.model())
            .widgets
            .iter()
            .any(|w| w.id == "signals-1"));

        let (layout, _) = pages
            .apply(WorkspaceCommand::RestoreWidget {
                widget: "signals-1".into(),
            })
            .unwrap();
        let after = pages
            .bindings
            .iter()
            .find(|binding| binding.instance.id == "signals-1")
            .unwrap();
        assert_eq!(after.panel(), before.panel());
        assert_eq!(after.instance, before.instance);
        assert!(layout.contains(&after.panel()));
        assert!(active_page(pages.model()).minimized.is_empty());
    }

    #[test]
    fn a_widget_leaving_the_dock_without_a_command_is_minimized_not_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, mut layout, views) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let panel = pages
            .bindings
            .iter()
            .find(|binding| binding.instance.id == "stats-1")
            .unwrap()
            .panel();
        layout
            .apply(craft_ui::docking::Action::Close { panel })
            .unwrap();
        pages.capture(&layout, &views).unwrap();
        let page = active_page(pages.model());
        assert_eq!(page.minimized, ["stats-1"]);
        assert!(page.widgets.iter().any(|w| w.id == "stats-1"));
    }

    #[test]
    fn duplicate_and_explicit_delete_are_separate_from_minimize() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let count = active_page(pages.model()).widgets.len();
        pages.duplicate_widget("trigger-1").unwrap();
        let page = active_page(pages.model());
        assert_eq!(page.widgets.len(), count + 1);
        let copy = page.widgets.last().unwrap();
        assert_eq!(copy.kind, "builtin.trigger");
        assert_eq!(copy.title, "Trigger copy");
        assert_ne!(copy.id, "trigger-1");

        // A dialog alone never changes the model.
        pages.open_dialog(WidgetDialog::Delete {
            widget: "trigger-1".into(),
        });
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            assert!(pages.widget_dialog(ui.ctx()).is_none());
        });
        output.textures_delta.clear();
        assert!(active_page(pages.model())
            .widgets
            .iter()
            .any(|w| w.id == "trigger-1"));
        pages
            .apply(WorkspaceCommand::MinimizeWidget {
                widget: "trigger-1".into(),
            })
            .unwrap();
        pages
            .apply(WorkspaceCommand::RemoveWidget {
                widget: "trigger-1".into(),
            })
            .unwrap();
        let page = active_page(pages.model());
        assert!(page.minimized.is_empty());
        assert!(page.widgets.iter().all(|w| w.id != "trigger-1"));
    }

    #[test]
    fn generator_widgets_exist_until_deleted_and_the_send_panel_stays_separate() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let page = active_page(pages.model()).clone();
        let mut ids = Vec::new();
        for _ in 0..2 {
            // As the catalog does it, which checks for room on the page.
            let command = pages.builtin_widget_command(GENERATOR_KIND).unwrap();
            let WorkspaceCommand::AddWidgetBeside { widget, .. } = &command else {
                panic!("expected add command");
            };
            ids.push(widget.id.clone());
            pages.apply(command).unwrap();
        }
        let generators = pages.bindings.iter_mut().filter_map(Binding::generator);
        assert_eq!(generators.count(), 2, "independent instances");
        // Its sequences, triggers and send lists have no replacement yet.
        assert!(pages.bindings.iter().any(
            |binding| binding.instance.kind == "builtin.send" && binding.panel() == Panel::Send
        ));

        // A trigger can use their rows wherever they are.
        let open = |pages: &ProjectPages| {
            let sources = pages.generators();
            let open = |s: &Source<'_>| matches!(s.definition, Definition::Open(_));
            assert!(sources.iter().map(|s| s.widget).eq(&ids));
            sources.iter().filter(|source| open(source)).count()
        };
        assert_eq!(open(&pages), 2);

        // Neither minimizing nor another page counts as a removal.
        pages
            .apply(WorkspaceCommand::MinimizeWidget {
                widget: ids[0].clone(),
            })
            .unwrap();
        let minimized: Vec<_> = pages.minimized(GENERATOR_KIND).collect();
        assert_eq!(minimized, [ids[0].as_str()]);
        assert_eq!(pages.minimized("builtin.send").count(), 0);
        let other = pages.model().pages().iter().find(|p| p.id != page.id);
        let other = other.unwrap().id.clone();
        pages
            .apply(WorkspaceCommand::SelectPage { page: other })
            .unwrap();
        assert!(ids.iter().all(|id| pages.contains_widget(id)));
        assert_eq!(open(&pages), 0, "read from the saved page");
        pages
            .apply(WorkspaceCommand::RemoveWidget {
                widget: ids[0].clone(),
            })
            .unwrap();
        assert!(!pages.contains_widget(&ids[0]));
        pages
            .apply(WorkspaceCommand::RemovePage {
                page: page.id,
                discard_widgets: true,
            })
            .unwrap();
        assert!(!pages.contains_widget(&ids[1]));
    }

    #[test]
    fn minimized_toolbar_lists_widgets_and_is_hidden_when_empty() {
        let mut page = sample_project_workspace().unwrap().pages()[0].clone();
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            assert!(
                minimized_toolbar(ui, &page, &PersonalChanges::default(), &ActiveJobs::new())
                    .is_none()
            );
        });
        output.textures_delta.clear();
        let mut workspace = WorkspaceDefinition::new(page.id.clone(), vec![page]).unwrap();
        workspace
            .apply(WorkspaceCommand::MinimizeWidget {
                widget: "send-1".into(),
            })
            .unwrap();
        page = workspace.pages()[0].clone();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            let top = ui.cursor().top();
            assert!(
                minimized_toolbar(ui, &page, &PersonalChanges::default(), &ActiveJobs::new())
                    .is_none()
            );
            assert!(ui.cursor().top() > top);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn a_minimized_widget_that_sends_says_so() {
        let mut page = sample_project_workspace().unwrap().pages()[0].clone();
        page.minimized = vec!["send-1".into(), "signals-1".into()];
        let texts = |sending: &ActiveJobs| {
            let context = egui::Context::default();
            let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                assert!(
                    minimized_toolbar(ui, &page, &PersonalChanges::default(), sending).is_none()
                );
            });
            output.textures_delta.clear();
            let texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            });
            texts
                .filter(|text| text.starts_with("Sending"))
                .collect::<Vec<_>>()
        };
        assert!(texts(&ActiveJobs::new()).is_empty());
        let sending = ActiveJobs::from([("send-1".to_owned(), 2), ("other".to_owned(), 1)]);
        assert_eq!(texts(&sending), ["Sending (2)"]);
    }

    #[test]
    fn restore_returns_a_widget_to_its_former_group_or_split_side() {
        let page = WorkspacePage {
            root: Some("split".into()),
            widgets: vec![
                widget("a", "builtin.signals", "A"),
                widget("b", "builtin.bus_statistics", "B"),
                widget("c", "builtin.trigger", "C"),
            ],
            nodes: vec![
                DockNode::Split {
                    id: "split".into(),
                    axis: DockAxis::Horizontal,
                    ratio_per_mille: 700,
                    first: "left".into(),
                    second: "right".into(),
                },
                tabs("left", &["a", "b"]),
                tabs("right", &["c"]),
            ],
            ..empty_page("main", "Main")
        };
        let model = WorkspaceDefinition::new("main".into(), vec![page]).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) =
            ProjectPages::open(Some(model), directory.path().to_path_buf()).unwrap();

        // Alone in the right group: comes back as a split to the right.
        for widget in ["c", "b"] {
            pages
                .apply(WorkspaceCommand::MinimizeWidget {
                    widget: widget.into(),
                })
                .unwrap();
        }
        assert_eq!(active_page(pages.model()).root.as_deref(), Some("left"));
        pages.restore_widget("c").unwrap();
        let page = active_page(pages.model());
        let root = page.root.clone().unwrap();
        let Some(DockNode::Split {
            axis,
            ratio_per_mille,
            first,
            second,
            ..
        }) = page.nodes.iter().find(|node| node.id() == root)
        else {
            panic!("restored split expected");
        };
        assert_eq!((*axis, *ratio_per_mille), (DockAxis::Horizontal, 700));
        assert_eq!(tabs_of(page, "a").unwrap().0, first);
        assert_eq!(tabs_of(page, "c").unwrap().0, second);

        // Shared a group with "a": comes back as a tab there.
        pages.restore_widget("b").unwrap();
        let page = active_page(pages.model());
        assert_eq!(tabs_of(page, "b").unwrap().0, tabs_of(page, "a").unwrap().0);
        assert!(page.minimized.is_empty());

        // The former place is part of the page model and survives reopening.
        pages
            .apply(WorkspaceCommand::MinimizeWidget { widget: "c".into() })
            .unwrap();
        let saved = pages.model().clone();
        let (mut pages, _, _) =
            ProjectPages::open(Some(saved), directory.path().to_path_buf()).unwrap();
        pages.restore_widget("c").unwrap();
        let page = active_page(pages.model());
        assert_ne!(tabs_of(page, "c").unwrap().0, tabs_of(page, "a").unwrap().0);
    }

    #[test]
    fn widget_dialogs_open_in_the_window_that_shows_the_widget() {
        let directory = tempfile::tempdir().unwrap();
        let (mut pages, _, _) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        pages
            .apply_window(WindowCommand::Move {
                page: "analysis".into(),
                target: WindowTarget::New,
                onto: None,
            })
            .unwrap();
        let detached = pages.detached[0].window.active.clone();
        let widget = pages
            .model()
            .pages()
            .iter()
            .find(|page| page.id == detached)
            .unwrap()
            .widgets[0]
            .id
            .clone();
        pages.open_dialog(WidgetDialog::Delete {
            widget: widget.clone(),
        });
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            // The main window leaves it to the detached window.
            assert!(pages.widget_dialog(ui.ctx()).is_none());
        });
        output.textures_delta.clear();
        let mut taken = pages.take_dialog();
        assert_eq!(
            taken.as_ref().map(WidgetDialog::widget),
            Some(widget.as_str())
        );
        let model = pages.model().clone();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            assert!(show_widget_dialog(&mut taken, &model, ui.ctx()).is_none());
        });
        output.textures_delta.clear();
        assert!(taken.is_some(), "an unanswered dialog stays open");
        pages.return_dialog(taken);
        assert!(pages.take_dialog().is_some());
    }

    #[test]
    fn escape_cancels_widget_dialogs_without_a_command() {
        let directory = tempfile::tempdir().unwrap();
        let (pages, _, _) = ProjectPages::open(
            Some(sample_project_workspace().unwrap()),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let model = pages.model().clone();
        let widget = model.pages()[0].widgets[0].id.clone();
        for dialog in [
            WidgetDialog::Delete {
                widget: widget.clone(),
            },
            WidgetDialog::Rename {
                widget: widget.clone(),
                draft: "Renamed".into(),
            },
        ] {
            let mut pending = Some(dialog);
            let context = egui::Context::default();
            let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                assert!(show_widget_dialog(&mut pending, &model, ui.ctx()).is_none());
            });
            output.textures_delta.clear();
            assert!(pending.is_some());
            let escape = egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            };
            let mut output = context.run_ui(escape, |ui| {
                assert!(show_widget_dialog(&mut pending, &model, ui.ctx()).is_none());
            });
            output.textures_delta.clear();
            assert!(pending.is_none(), "Escape closes the dialog");
        }
    }
}

#[cfg(test)]
mod demo_page_tests {
    use super::*;

    /// Every bundled demo widget configuration decodes, including the XCP
    /// plot, values and calibration table bound to the dynamic DAQ signals.
    #[test]
    fn bundled_demo_pages_decode_every_widget() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = crate::demo_project::materialize(dir.path()).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let workspace = project.definition.workspace.as_ref().unwrap();
        let mut xcp_bindings = 0;
        for page in workspace.pages() {
            for widget in &page.widgets {
                let slot = candidate(&widget.kind, &HashSet::new());
                let view = read_view(widget, &dir.path().into(), slot)
                    .unwrap_or_else(|error| panic!("{}: {error}", widget.kind));
                if let View::Plot(preferences)
                | View::Numeric(preferences)
                | View::Calibration(preferences) = view
                {
                    xcp_bindings += preferences
                        .bindings
                        .iter()
                        .filter(|binding| matches!(binding, crate::plot::SignalBinding::Xcp(_)))
                        .count();
                }
            }
        }
        // Four plotted, seven shown as values and one parameter.
        assert_eq!(xcp_bindings, 12);
    }
}
