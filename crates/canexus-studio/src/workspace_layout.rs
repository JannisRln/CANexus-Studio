//! Machine-local persistence for the preview's built-in workspace panes.

use std::{
    collections::HashSet,
    env,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use craft_ui::{
    docking::{Floating, Layout, Monitor, Node},
    layout::{SplitAxis, SplitSize},
};
use serde::{Deserialize, Serialize};

use crate::plot::PlotPreferences;
use crate::trace_controls::{Column, TracePreferences};
use crate::Panel;

const VERSION_DOCKED: u32 = 1;
const VERSION_FLOATING: u32 = 2;
// Also bounds the additional per-pane, per-mode filter expressions.
const MAX_BYTES: u64 = 256 * 1024;
const MAX_DEPTH: usize = 8;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TraceColumns {
    /// Opt-in; omitted while hidden, so older saved views stay unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) sequence: bool,
    pub(crate) time: bool,
    pub(crate) channel: bool,
    pub(crate) id: bool,
    pub(crate) format: bool,
    pub(crate) data: bool,
    pub(crate) count: bool,
    pub(crate) cycle: bool,
    // Added with REQ-TRACE-003/015; layouts saved before them lack these keys.
    pub(crate) delta: bool,
    pub(crate) dir: bool,
    pub(crate) name: bool,
    pub(crate) dlc: bool,
    pub(crate) length: bool,
    pub(crate) flags: bool,
    #[serde(deserialize_with = "deserialize_order")]
    pub(crate) order: Vec<Column>,
    pub(crate) width_sequence: f32,
    pub(crate) width_time: f32,
    pub(crate) width_channel: f32,
    pub(crate) width_id: f32,
    pub(crate) width_format: f32,
    pub(crate) width_data: f32,
    pub(crate) width_count: f32,
    pub(crate) width_cycle: f32,
    pub(crate) width_delta: f32,
    pub(crate) width_dir: f32,
    pub(crate) width_name: f32,
    pub(crate) width_dlc: f32,
    pub(crate) width_length: f32,
    pub(crate) width_flags: f32,
    /// Semantic interpretation column; omitted while it has its default, so
    /// layouts without it keep their saved form.
    #[serde(
        default = "default_interpretation_width",
        skip_serializing_if = "is_default_interpretation_width"
    )]
    pub(crate) width_interpretation: f32,
    #[serde(
        default = "default_age_width",
        skip_serializing_if = "is_default_age_width"
    )]
    pub(crate) width_age: f32,
    #[serde(
        default = "default_status_width",
        skip_serializing_if = "is_default_status_width"
    )]
    pub(crate) width_status: f32,
    #[serde(
        default = "default_change_width",
        skip_serializing_if = "is_default_change_width"
    )]
    pub(crate) width_change: f32,
    #[serde(
        default = "default_change_width",
        skip_serializing_if = "is_default_change_width"
    )]
    pub(crate) width_reference: f32,
    /// Shared by all plugin-computed columns, which exist only while their
    /// provider is active; not part of a saved layout.
    #[serde(skip, default = "default_plugin_width")]
    pub(crate) width_plugin: f32,
}

const DEFAULT_INTERPRETATION_WIDTH: f32 = 320.0;
const DEFAULT_AGE_WIDTH: f32 = 80.0;
const DEFAULT_STATUS_WIDTH: f32 = 110.0;
const DEFAULT_CHANGE_WIDTH: f32 = 260.0;
const DEFAULT_PLUGIN_WIDTH: f32 = 130.0;

fn default_plugin_width() -> f32 {
    DEFAULT_PLUGIN_WIDTH
}

fn default_change_width() -> f32 {
    DEFAULT_CHANGE_WIDTH
}

#[allow(clippy::trivially_copy_pass_by_ref, clippy::float_cmp)]
fn is_default_change_width(width: &f32) -> bool {
    *width == DEFAULT_CHANGE_WIDTH
}

fn default_age_width() -> f32 {
    DEFAULT_AGE_WIDTH
}

#[allow(clippy::trivially_copy_pass_by_ref, clippy::float_cmp)]
fn is_default_age_width(width: &f32) -> bool {
    *width == DEFAULT_AGE_WIDTH
}

fn default_status_width() -> f32 {
    DEFAULT_STATUS_WIDTH
}

#[allow(clippy::trivially_copy_pass_by_ref, clippy::float_cmp)]
fn is_default_status_width(width: &f32) -> bool {
    *width == DEFAULT_STATUS_WIDTH
}

fn default_interpretation_width() -> f32 {
    DEFAULT_INTERPRETATION_WIDTH
}

#[allow(clippy::trivially_copy_pass_by_ref, clippy::float_cmp)]
fn is_default_interpretation_width(width: &f32) -> bool {
    *width == DEFAULT_INTERPRETATION_WIDTH
}

const DEFAULT_COLUMN_ORDER: [Column; 14] = [
    Column::Sequence,
    Column::Time,
    Column::Delta,
    Column::Channel,
    Column::Dir,
    Column::Id,
    Column::Name,
    Column::Format,
    Column::Flags,
    Column::Dlc,
    Column::Length,
    Column::Data,
    Column::Count,
    Column::Cycle,
];

/// Migrates a column order saved before REQ-TRACE-015 by appending the newer
/// columns it lacks; invalid orders stay invalid and are rejected by `validate`.
fn deserialize_order<'de, D>(deserializer: D) -> Result<Vec<Column>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut order = Vec::<Column>::deserialize(deserializer)?;
    // Bounded before migration: a valid order never exceeds the column count.
    if order.len() <= DEFAULT_COLUMN_ORDER.len() {
        for column in DEFAULT_COLUMN_ORDER {
            let newer = matches!(
                column,
                Column::Delta
                    | Column::Dir
                    | Column::Name
                    | Column::Dlc
                    | Column::Length
                    | Column::Flags
            );
            if newer && !order.contains(&column) {
                order.push(column);
            }
        }
    }
    Ok(order)
}
pub(crate) const DEFAULT_DATA_WIDTH: f32 = 240.0;
const MIN_COLUMN_WIDTH: f32 = 40.0;
const MAX_COLUMN_WIDTH: f32 = 500.0;
// Keep the dropdown bounded; the entire workspace file is capped at 16 KiB.
// Named presets can be deleted to free slots when this limit is reached.
const MAX_PRESETS: usize = 16;
const MAX_PRESET_NAME_CHARS: usize = 48;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ColumnPreset {
    pub(crate) name: String,
    pub(crate) columns: TraceColumns,
}

pub(crate) fn save_preset(
    presets: &mut Vec<ColumnPreset>,
    name: &str,
    columns: &TraceColumns,
) -> Result<(), &'static str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_PRESET_NAME_CHARS {
        return Err("Enter a preset name of 1 to 48 characters.");
    }
    if presets
        .iter()
        .any(|preset| preset.name.to_lowercase() == name.to_lowercase())
    {
        return Err("A preset with that name already exists.");
    }
    if presets.len() >= MAX_PRESETS {
        return Err("The workspace already has 16 column presets.");
    }
    columns
        .validate()
        .map_err(|_| "The current column layout is invalid.")?;
    presets.push(ColumnPreset {
        name: name.to_owned(),
        columns: columns.clone(),
    });
    Ok(())
}

impl Default for TraceColumns {
    fn default() -> Self {
        Self {
            sequence: false,
            time: true,
            channel: true,
            id: true,
            format: true,
            data: true,
            count: true,
            cycle: true,
            delta: false,
            // Hidden by default: opt-in via Columns, so existing views keep
            // their row shape. Enabled columns persist with the layout.
            dir: false,
            name: false,
            dlc: false,
            length: false,
            flags: false,
            order: DEFAULT_COLUMN_ORDER.to_vec(),
            width_sequence: 112.0,
            width_time: 90.0,
            width_channel: 72.0,
            width_id: 100.0,
            width_format: 85.0,
            width_data: DEFAULT_DATA_WIDTH,
            width_count: 72.0,
            width_cycle: 90.0,
            width_delta: 100.0,
            width_dir: 52.0,
            width_name: 150.0,
            width_dlc: 48.0,
            width_length: 64.0,
            width_flags: 100.0,
            width_interpretation: DEFAULT_INTERPRETATION_WIDTH,
            width_age: DEFAULT_AGE_WIDTH,
            width_status: DEFAULT_STATUS_WIDTH,
            width_change: DEFAULT_CHANGE_WIDTH,
            width_reference: DEFAULT_CHANGE_WIDTH,
            width_plugin: DEFAULT_PLUGIN_WIDTH,
        }
    }
}

impl TraceColumns {
    /// Defaults of the standalone fixture workspace, whose native checks
    /// identify rows by their sequence number.
    pub(crate) fn fixture() -> Self {
        Self {
            sequence: true,
            ..Self::default()
        }
    }

    /// An engineering-oriented layout with decoded names, direction and DLC.
    /// The existing column preset and persistence contracts remain unchanged.
    pub(crate) fn analysis() -> Self {
        Self {
            dir: true,
            name: true,
            dlc: true,
            ..Self::default()
        }
    }

    pub(crate) fn visible(&self, column: crate::trace_controls::Column) -> bool {
        use crate::trace_controls::Column;
        match column {
            Column::Sequence => self.sequence,
            Column::Time => self.time,
            Column::Channel => self.channel,
            Column::Id => self.id,
            Column::Format => self.format,
            Column::Data => self.data,
            Column::Count => self.count,
            Column::Cycle => self.cycle,
            Column::Delta => self.delta,
            Column::Dir => self.dir,
            Column::Name => self.name,
            Column::Dlc => self.dlc,
            Column::Length => self.length,
            Column::Flags => self.flags,
            // Shown by the Semantic profile, never part of a Classic layout.
            Column::Interpretation
            | Column::Age
            | Column::Status
            | Column::Change
            | Column::Reference
            | Column::Plugin { .. } => false,
        }
    }

    pub(crate) fn visible_mut(
        &mut self,
        column: crate::trace_controls::Column,
    ) -> Option<&mut bool> {
        use crate::trace_controls::Column;
        match column {
            Column::Sequence => Some(&mut self.sequence),
            Column::Time => Some(&mut self.time),
            Column::Channel => Some(&mut self.channel),
            Column::Id => Some(&mut self.id),
            Column::Format => Some(&mut self.format),
            Column::Data => Some(&mut self.data),
            Column::Count => Some(&mut self.count),
            Column::Cycle => Some(&mut self.cycle),
            Column::Delta => Some(&mut self.delta),
            Column::Dir => Some(&mut self.dir),
            Column::Name => Some(&mut self.name),
            Column::Dlc => Some(&mut self.dlc),
            Column::Length => Some(&mut self.length),
            Column::Flags => Some(&mut self.flags),
            Column::Interpretation
            | Column::Age
            | Column::Status
            | Column::Change
            | Column::Reference
            | Column::Plugin { .. } => None,
        }
    }

    pub(crate) fn width(&self, column: Column) -> f32 {
        match column {
            Column::Sequence => self.width_sequence,
            Column::Time => self.width_time,
            Column::Channel => self.width_channel,
            Column::Id => self.width_id,
            Column::Format => self.width_format,
            Column::Data => self.width_data,
            Column::Count => self.width_count,
            Column::Cycle => self.width_cycle,
            Column::Delta => self.width_delta,
            Column::Dir => self.width_dir,
            Column::Name => self.width_name,
            Column::Dlc => self.width_dlc,
            Column::Length => self.width_length,
            Column::Flags => self.width_flags,
            Column::Interpretation => self.width_interpretation,
            Column::Age => self.width_age,
            Column::Status => self.width_status,
            Column::Change => self.width_change,
            Column::Reference => self.width_reference,
            Column::Plugin { .. } => self.width_plugin,
        }
    }

    pub(crate) fn width_mut(&mut self, column: Column) -> &mut f32 {
        match column {
            Column::Sequence => &mut self.width_sequence,
            Column::Time => &mut self.width_time,
            Column::Channel => &mut self.width_channel,
            Column::Id => &mut self.width_id,
            Column::Format => &mut self.width_format,
            Column::Data => &mut self.width_data,
            Column::Count => &mut self.width_count,
            Column::Cycle => &mut self.width_cycle,
            Column::Delta => &mut self.width_delta,
            Column::Dir => &mut self.width_dir,
            Column::Name => &mut self.width_name,
            Column::Dlc => &mut self.width_dlc,
            Column::Length => &mut self.width_length,
            Column::Flags => &mut self.width_flags,
            Column::Interpretation => &mut self.width_interpretation,
            Column::Age => &mut self.width_age,
            Column::Status => &mut self.width_status,
            Column::Change => &mut self.width_change,
            Column::Reference => &mut self.width_reference,
            Column::Plugin { .. } => &mut self.width_plugin,
        }
    }

    pub(crate) fn move_column(&mut self, source: Column, target: Column) -> bool {
        let Some(source_index) = self.order.iter().position(|&column| column == source) else {
            return false;
        };
        let Some(target_index) = self.order.iter().position(|&column| column == target) else {
            return false;
        };
        if source_index == target_index {
            return false;
        }
        self.order.swap(source_index, target_index);
        true
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.order.len() != DEFAULT_COLUMN_ORDER.len()
            || self
                .order
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != DEFAULT_COLUMN_ORDER.len()
            || DEFAULT_COLUMN_ORDER
                .iter()
                .any(|column| !self.order.contains(column))
        {
            return Err(invalid(
                "Trace column order must contain every column exactly once",
            ));
        }
        if DEFAULT_COLUMN_ORDER
            .iter()
            .chain(&[
                Column::Interpretation,
                Column::Age,
                Column::Status,
                Column::Change,
                Column::Reference,
            ])
            .any(|&column| {
                let width = self.width(column);
                !width.is_finite() || !(MIN_COLUMN_WIDTH..=MAX_COLUMN_WIDTH).contains(&width)
            })
        {
            return Err(invalid(
                "Trace column widths must be between 40 and 500 pixels",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct SavedWorkspace {
    pub(crate) layout: Layout<Panel>,
    pub(crate) trace_columns: TraceColumns,
    pub(crate) comparison_columns: TraceColumns,
    pub(crate) column_presets: Vec<ColumnPreset>,
    pub(crate) trace_preferences: Option<TracePreferences>,
    pub(crate) comparison_preferences: Option<TracePreferences>,
    pub(crate) plot_preferences: Option<PlotPreferences>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedLayout {
    version: u32,
    // An explicitly null root means the user closed every pane.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    root: Option<SavedNode>,
    // Version 1 intentionally has no float field. Keeping presence distinct from
    // an empty list lets the reader reject v1 files that could lose float panes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    floating: Option<Vec<SavedFloating>>,
    #[serde(default)]
    trace_columns: TraceColumns,
    #[serde(default)]
    comparison_columns: TraceColumns,
    #[serde(default)]
    column_presets: Vec<ColumnPreset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trace_preferences: Option<TracePreferences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comparison_preferences: Option<TracePreferences>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plot_preferences: Option<PlotPreferences>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedFloating {
    id: u64,
    root: SavedNode,
    rect: [f32; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native: Option<[f32; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitor: Option<SavedMonitor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    monitor_size: Option<[f32; 2]>,
    #[serde(default, skip_serializing_if = "is_false")]
    minimized: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedMonitor {
    name: Option<String>,
    rect: [f32; 4],
    scale: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_area: Option<[f32; 4]>,
}

fn is_false(value: &bool) -> bool {
    !value
}

impl SavedFloating {
    fn from_floating(floating: &Floating<Panel>) -> io::Result<Self> {
        Ok(Self {
            id: floating.id,
            root: SavedNode::from_node(&floating.root, 1)?,
            rect: floating.rect,
            native: floating.native,
            monitor: floating.monitor.as_ref().map(SavedMonitor::from_monitor),
            monitor_size: floating.monitor_size,
            minimized: floating.minimized,
        })
    }

    fn into_floating(self) -> io::Result<Floating<Panel>> {
        Ok(Floating {
            id: self.id,
            root: self.root.into_node(1)?,
            rect: self.rect,
            native: self.native,
            monitor: self.monitor.map(SavedMonitor::into_monitor),
            monitor_size: self.monitor_size,
            minimized: self.minimized,
        })
    }
}

impl SavedMonitor {
    fn from_monitor(monitor: &Monitor) -> Self {
        Self {
            name: monitor.name.clone(),
            rect: monitor.rect,
            scale: monitor.scale,
            work_area: monitor.work_area,
        }
    }

    fn into_monitor(self) -> Monitor {
        Monitor {
            name: self.name,
            rect: self.rect,
            scale: self.scale,
            work_area: self.work_area,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SavedNode {
    Split {
        axis: Axis,
        size: Size,
        first: Box<SavedNode>,
        second: Box<SavedNode>,
    },
    Tabs {
        panels: Vec<PanelId>,
        active: PanelId,
    },
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PanelId {
    Trace,
    ComparisonTrace,
    Inspector,
    Diagnostics,
    Canopen,
    Signals,
    Plot,
    Send,
    Trigger,
    BusStatistics,
    AccessAudit,
    ProjectWidget(u16),
}

impl From<Panel> for PanelId {
    fn from(value: Panel) -> Self {
        match value {
            Panel::Trace => Self::Trace,
            Panel::ComparisonTrace => Self::ComparisonTrace,
            Panel::Inspector => Self::Inspector,
            Panel::Diagnostics => Self::Diagnostics,
            Panel::Canopen => Self::Canopen,
            Panel::Signals => Self::Signals,
            Panel::Plot => Self::Plot,
            Panel::Send => Self::Send,
            Panel::Trigger => Self::Trigger,
            Panel::BusStatistics => Self::BusStatistics,
            Panel::AccessAudit => Self::AccessAudit,
            Panel::ProjectWidget(id) => Self::ProjectWidget(id),
        }
    }
}

impl From<PanelId> for Panel {
    fn from(value: PanelId) -> Self {
        match value {
            PanelId::Trace => Self::Trace,
            PanelId::ComparisonTrace => Self::ComparisonTrace,
            PanelId::Inspector => Self::Inspector,
            PanelId::Diagnostics => Self::Diagnostics,
            PanelId::Canopen => Self::Canopen,
            PanelId::Signals => Self::Signals,
            PanelId::Plot => Self::Plot,
            PanelId::Send => Self::Send,
            PanelId::Trigger => Self::Trigger,
            PanelId::BusStatistics => Self::BusStatistics,
            PanelId::AccessAudit => Self::AccessAudit,
            PanelId::ProjectWidget(id) => Self::ProjectWidget(id),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Size {
    Ratio(f32),
    FixedFirst(f32),
    FixedSecond(f32),
}

impl SavedNode {
    fn from_node(node: &Node<Panel>, depth: usize) -> io::Result<Self> {
        check_depth(depth)?;
        match node {
            Node::Split {
                axis,
                size,
                first,
                second,
            } => Ok(Self::Split {
                axis: match axis {
                    SplitAxis::Horizontal => Axis::Horizontal,
                    SplitAxis::Vertical => Axis::Vertical,
                },
                size: match size {
                    SplitSize::Ratio(value) => Size::Ratio(*value),
                    SplitSize::FixedFirst(value) => Size::FixedFirst(*value),
                    SplitSize::FixedSecond(value) => Size::FixedSecond(*value),
                },
                first: Box::new(Self::from_node(first, depth + 1)?),
                second: Box::new(Self::from_node(second, depth + 1)?),
            }),
            Node::Tabs { panels, active } => {
                let active = *panels
                    .get(*active)
                    .ok_or_else(|| invalid("Pane group has no valid active pane"))?;
                Ok(Self::Tabs {
                    panels: panels.iter().copied().map(PanelId::from).collect(),
                    active: active.into(),
                })
            }
            _ => Err(invalid(
                "Workspace persistence supports split and tab panes",
            )),
        }
    }

    fn into_node(self, depth: usize) -> io::Result<Node<Panel>> {
        check_depth(depth)?;
        match self {
            Self::Split {
                axis,
                size,
                first,
                second,
            } => Ok(Node::Split {
                axis: match axis {
                    Axis::Horizontal => SplitAxis::Horizontal,
                    Axis::Vertical => SplitAxis::Vertical,
                },
                size: match size {
                    Size::Ratio(value) => SplitSize::Ratio(value),
                    Size::FixedFirst(value) => SplitSize::FixedFirst(value),
                    Size::FixedSecond(value) => SplitSize::FixedSecond(value),
                },
                first: Box::new(first.into_node(depth + 1)?),
                second: Box::new(second.into_node(depth + 1)?),
            }),
            Self::Tabs { panels, active } => {
                let active = panels
                    .iter()
                    .position(|&id| id == active)
                    .ok_or_else(|| invalid("Pane group has no valid active pane"))?;
                Ok(Node::Tabs {
                    panels: panels.into_iter().map(Panel::from).collect(),
                    active,
                })
            }
        }
    }
}

fn check_depth(depth: usize) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid("Workspace pane nesting limit exceeded"));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn validate(layout: &Layout<Panel>) -> io::Result<()> {
    if layout
        .panels()
        .iter()
        .any(|panel| matches!(**panel, Panel::ProjectWidget(_)))
    {
        return Err(invalid(
            "Project widgets must be saved in the project manifest",
        ));
    }
    let mut floating_ids = HashSet::new();
    if layout
        .floating
        .iter()
        .any(|floating| !floating_ids.insert(floating.id))
    {
        return Err(invalid("Floating window IDs must be unique"));
    }
    layout
        .validate()
        .map_err(|error| invalid(format!("Invalid pane layout: {error}")))
}

fn absolute_env(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Per-user state directory shared by all CANexus Studio state files
/// (workspace layout, local channel map). Never inside an ECU project.
///
/// `LOCALAPPDATA/CANexus Studio` on Windows, otherwise
/// `$XDG_STATE_HOME/canexus-studio` or `~/.local/state/canexus-studio`.
pub(crate) fn state_dir() -> Option<PathBuf> {
    state_dir_from(cfg!(windows), absolute_env)
}

/// Pure form of [`state_dir`] with injectable platform and environment.
fn state_dir_from(windows: bool, env: impl Fn(&str) -> Option<PathBuf>) -> Option<PathBuf> {
    Some(if windows {
        env("LOCALAPPDATA")?.join("CANexus Studio")
    } else {
        env("XDG_STATE_HOME")
            .or_else(|| env("HOME").map(|home| home.join(".local/state")))?
            .join("canexus-studio")
    })
}

pub(crate) fn default_path() -> Option<PathBuf> {
    Some(state_dir()?.join("workspace-layout.json"))
}

pub(crate) fn load(path: &Path) -> io::Result<Option<SavedWorkspace>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("Workspace layout file is too large"));
    }
    let saved: SavedLayout =
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
    saved.trace_columns.validate()?;
    saved.comparison_columns.validate()?;
    validate_presets(&saved.column_presets)?;
    if let Some(preferences) = &saved.trace_preferences {
        validate_preferences(preferences)?;
    }
    if let Some(preferences) = &saved.comparison_preferences {
        validate_preferences(preferences)?;
    }
    if saved
        .plot_preferences
        .as_ref()
        .is_some_and(|preferences| !preferences.valid())
    {
        return Err(invalid("Invalid plot preferences or signal bindings"));
    }
    let floating = match (saved.version, saved.floating) {
        (VERSION_DOCKED, None) => Vec::new(),
        (VERSION_DOCKED, Some(_)) => {
            return Err(invalid(
                "Version 1 workspace layouts cannot contain floating panes",
            ));
        }
        (VERSION_FLOATING, Some(floating)) => floating
            .into_iter()
            .map(SavedFloating::into_floating)
            .collect::<io::Result<Vec<_>>>()?,
        (VERSION_FLOATING, None) => {
            return Err(invalid(
                "Version 2 workspace layouts must contain floating panes",
            ));
        }
        (version, _) => {
            return Err(invalid(format!(
                "Unsupported workspace layout version {version}"
            )));
        }
    };
    let layout = Layout {
        root: saved.root.map(|node| node.into_node(1)).transpose()?,
        floating,
    };
    validate(&layout)?;
    Ok(Some(SavedWorkspace {
        layout,
        trace_columns: saved.trace_columns,
        comparison_columns: saved.comparison_columns,
        column_presets: saved.column_presets,
        trace_preferences: saved.trace_preferences,
        comparison_preferences: saved.comparison_preferences,
        plot_preferences: saved.plot_preferences,
    }))
}

#[cfg(test)]
fn save(
    path: &Path,
    layout: &Layout<Panel>,
    trace_columns: &TraceColumns,
    comparison_columns: &TraceColumns,
    column_presets: &[ColumnPreset],
) -> io::Result<()> {
    save_with_trace_preferences(
        path,
        layout,
        trace_columns,
        comparison_columns,
        column_presets,
        None,
        None,
    )
}

#[cfg(test)]
pub(crate) fn save_with_trace_preferences(
    path: &Path,
    layout: &Layout<Panel>,
    trace_columns: &TraceColumns,
    comparison_columns: &TraceColumns,
    column_presets: &[ColumnPreset],
    trace_preferences: Option<&TracePreferences>,
    comparison_preferences: Option<&TracePreferences>,
) -> io::Result<()> {
    save_with_preferences(
        path,
        layout,
        trace_columns,
        comparison_columns,
        column_presets,
        (trace_preferences, comparison_preferences, None),
    )
}

pub(crate) fn save_with_preferences(
    path: &Path,
    layout: &Layout<Panel>,
    trace_columns: &TraceColumns,
    comparison_columns: &TraceColumns,
    column_presets: &[ColumnPreset],
    preferences: (
        Option<&TracePreferences>,
        Option<&TracePreferences>,
        Option<PlotPreferences>,
    ),
) -> io::Result<()> {
    let (trace_preferences, comparison_preferences, plot_preferences) = preferences;
    if plot_preferences
        .as_ref()
        .is_some_and(|preferences| !preferences.valid())
    {
        return Err(invalid("Invalid plot preferences or signal bindings"));
    }
    validate(layout)?;
    trace_columns.validate()?;
    comparison_columns.validate()?;
    validate_presets(column_presets)?;
    if let Some(preferences) = trace_preferences {
        validate_preferences(preferences)?;
    }
    if let Some(preferences) = comparison_preferences {
        validate_preferences(preferences)?;
    }
    let version = if layout.floating.is_empty() {
        VERSION_DOCKED
    } else {
        VERSION_FLOATING
    };
    let floating = if layout.floating.is_empty() {
        None
    } else {
        Some(
            layout
                .floating
                .iter()
                .map(SavedFloating::from_floating)
                .collect::<io::Result<Vec<_>>>()?,
        )
    };
    let saved = SavedLayout {
        version,
        root: layout
            .root
            .as_ref()
            .map(|node| SavedNode::from_node(node, 1))
            .transpose()?,
        floating,
        trace_columns: trace_columns.clone(),
        comparison_columns: comparison_columns.clone(),
        column_presets: column_presets.to_vec(),
        trace_preferences: trace_preferences.cloned(),
        comparison_preferences: comparison_preferences.cloned(),
        plot_preferences,
    };
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| invalid("Workspace layout needs a parent directory"))?;
    fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    let bytes = serde_json::to_vec_pretty(&saved).map_err(|error| {
        io::Error::new(
            error.io_error_kind().unwrap_or(io::ErrorKind::InvalidData),
            error,
        )
    })?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("Workspace layout file is too large"));
    }
    use std::io::Write;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub(crate) fn validate_preferences(preferences: &TracePreferences) -> io::Result<()> {
    preferences.chronological.validate().map_err(invalid)?;
    preferences.fixed.validate().map_err(invalid)?;
    preferences.groups.validate().map_err(invalid)
}

fn validate_presets(presets: &[ColumnPreset]) -> io::Result<()> {
    if presets.len() > MAX_PRESETS {
        return Err(invalid("Workspace supports at most 16 column presets"));
    }
    let mut names = std::collections::HashSet::new();
    for preset in presets {
        let normalized = preset.name.trim().to_lowercase();
        if normalized.is_empty()
            || preset.name.chars().count() > MAX_PRESET_NAME_CHARS
            || normalized != preset.name.to_lowercase()
            || !names.insert(normalized)
        {
            return Err(invalid(
                "Column preset names must be unique and 1 to 48 characters",
            ));
        }
        preset.columns.validate()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn state_dir_prefers_xdg_then_home_and_requires_absolute_paths() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| PathBuf::from(v))
            }
        };
        assert_eq!(
            state_dir_from(false, env(&[("XDG_STATE_HOME", "/x"), ("HOME", "/h")])),
            Some(PathBuf::from("/x/canexus-studio"))
        );
        assert_eq!(
            state_dir_from(false, env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.local/state/canexus-studio"))
        );
        assert_eq!(state_dir_from(false, env(&[])), None);
        assert_eq!(
            state_dir_from(true, env(&[("LOCALAPPDATA", "/l")])),
            Some(PathBuf::from("/l/CANexus Studio"))
        );
        assert_eq!(state_dir_from(true, env(&[("HOME", "/h")])), None);
    }

    use super::*;
    use crate::default_layout;

    fn save_layout(path: &Path, layout: &Layout<Panel>) -> io::Result<()> {
        save(
            path,
            layout,
            &TraceColumns::default(),
            &TraceColumns::default(),
            &[],
        )
    }

    fn loaded_layout(path: &Path) -> io::Result<Option<Layout<Panel>>> {
        Ok(load(path)?.map(|saved| saved.layout))
    }

    #[test]
    fn split_tabs_and_closed_panes_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state").join("layout.json");
        assert_eq!(loaded_layout(&path).unwrap(), None);

        let split = crate::default_layout();
        save_layout(&path, &split).unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert!(!contents.contains("\"trace_preferences\""));
        assert!(!contents.contains("\"comparison_preferences\""));
        assert_eq!(loaded_layout(&path).unwrap(), Some(split));

        let mut trace_columns = TraceColumns {
            data: false,
            count: false,
            width_data: 210.0,
            ..TraceColumns::default()
        };
        trace_columns.move_column(Column::Data, Column::Sequence);
        let comparison_columns = TraceColumns {
            id: false,
            ..TraceColumns::default()
        };
        let mut presets = Vec::new();
        save_preset(&mut presets, "High throughput", &trace_columns).unwrap();
        save(
            &path,
            &default_layout(),
            &trace_columns,
            &comparison_columns,
            &presets,
        )
        .unwrap();
        let saved = load(&path).unwrap().unwrap();
        assert_eq!(saved.trace_columns, trace_columns);
        assert_eq!(saved.comparison_columns, comparison_columns);
        assert_eq!(saved.column_presets, presets);

        for root in [
            Some(Node::Split {
                axis: SplitAxis::Horizontal,
                size: SplitSize::Ratio(0.5),
                first: Box::new(Node::Tabs {
                    panels: vec![Panel::Trace],
                    active: 0,
                }),
                second: Box::new(Node::Tabs {
                    panels: vec![Panel::ComparisonTrace],
                    active: 0,
                }),
            }),
            Some(Node::Tabs {
                panels: vec![Panel::Trace, Panel::Inspector],
                active: 1,
            }),
            Some(Node::Tabs {
                panels: vec![Panel::Inspector],
                active: 0,
            }),
            None,
        ] {
            let layout = Layout {
                root,
                floating: vec![],
            };
            save_layout(&path, &layout).unwrap();
            assert_eq!(loaded_layout(&path).unwrap(), Some(layout));
        }
    }

    #[test]
    fn loads_version_one_layouts_that_only_name_the_original_trace_panel() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        fs::write(
            &path,
            r#"{"version":1,"root":{"kind":"tabs","panels":["trace","inspector"],"active":"trace"}}"#,
        )
        .unwrap();
        assert_eq!(
            loaded_layout(&path).unwrap(),
            Some(Layout {
                root: Some(Node::Tabs {
                    panels: vec![Panel::Trace, Panel::Inspector],
                    active: 0,
                }),
                floating: vec![],
            })
        );
        let saved = load(&path).unwrap().unwrap();
        assert_eq!(saved.trace_columns, TraceColumns::default());
        assert_eq!(saved.comparison_columns, TraceColumns::default());
        assert!(saved.column_presets.is_empty());
        assert_eq!(saved.trace_preferences, None);
        assert_eq!(saved.comparison_preferences, None);
    }

    #[test]
    fn docked_layouts_stay_v1_and_floating_layouts_round_trip_as_v2() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");

        save_layout(&path, &default_layout()).unwrap();
        let docked_text = fs::read_to_string(&path).unwrap();
        assert!(docked_text.contains("\"version\": 1"));
        assert!(!docked_text.contains("\"floating\""));

        let mut first =
            Floating::single(vec![Panel::Trace], 0, [60.0, 70.0, 480.0, 320.0]).with_id(41);
        first.native = Some([100.0, 120.0, 400.0, 300.0]);
        first.monitor = Some(Monitor {
            name: Some("Display A".into()),
            rect: [0.0, 0.0, 1920.0, 1080.0],
            scale: 1.0,
            work_area: Some([0.0, 0.0, 1920.0, 1040.0]),
        });
        first.monitor_size = Some([1920.0, 1080.0]);
        first.minimized = true;
        let second = Floating::new(
            Node::Split {
                axis: SplitAxis::Vertical,
                size: SplitSize::Ratio(0.6),
                first: Box::new(Node::Tabs {
                    panels: vec![Panel::Inspector, Panel::Diagnostics],
                    active: 1,
                }),
                second: Box::new(Node::Tabs {
                    panels: vec![Panel::Plot],
                    active: 0,
                }),
            },
            [240.0, 180.0, 640.0, 480.0],
        )
        .with_id(42);
        let floating_only = Layout {
            root: None,
            floating: vec![first, second],
        };

        save_layout(&path, &floating_only).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 2"));
        assert!(text.contains("\"floating\""));
        let saved = loaded_layout(&path).unwrap().unwrap();
        assert_eq!(saved, floating_only);
        assert_eq!(saved.floating[0].id, 41);
        assert_eq!(saved.floating[1].id, 42);
        assert_eq!(saved.floating[0].native, Some([100.0, 120.0, 400.0, 300.0]));
        assert_eq!(
            saved.floating[0].monitor.as_ref().unwrap().name.as_deref(),
            Some("Display A")
        );
        assert_eq!(saved.floating[0].monitor_size, Some([1920.0, 1080.0]));
        assert!(saved.floating[0].minimized);

        let with_secondary = Layout {
            root: Some(Node::Tabs {
                panels: vec![Panel::Send],
                active: 0,
            }),
            floating: vec![Floating::single(
                vec![Panel::ComparisonTrace],
                0,
                [20.0, 30.0, 360.0, 240.0],
            )
            .with_id(43)],
        };
        save_layout(&path, &with_secondary).unwrap();
        assert_eq!(loaded_layout(&path).unwrap(), Some(with_secondary));
    }

    #[test]
    fn rejects_version_one_float_fields_and_invalid_v2_floating_data() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        for input in [
            r#"{"version":1,"root":null,"floating":[]}"#,
            r#"{"version":1,"root":null,"floating":[{"id":1,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"rect":[10,20,300,200]}]}"#,
            r#"{"version":2,"root":null}"#,
            r#"{"version":3,"root":null,"floating":[]}"#,
            r#"{"version":2,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"floating":[{"id":1,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"rect":[10,20,300,200]}]}"#,
            r#"{"version":2,"root":null,"floating":[{"id":1,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"rect":[10,20,-1,200]}]}"#,
            r#"{"version":2,"root":null,"floating":[{"id":1,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"rect":[10,20,300,200],"native":[10,20,300,0]}]}"#,
            r#"{"version":2,"root":null,"floating":[{"id":1,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"rect":[10,20,300,200],"monitor":{"name":"display","rect":[0,0,1920,1080],"scale":0}}]}"#,
            r#"{"version":2,"root":null,"floating":[{"id":1,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"rect":[10,20,300,200]},{"id":1,"root":{"kind":"tabs","panels":["inspector"],"active":"inspector"},"rect":[20,30,300,200]}]}"#,
        ] {
            fs::write(&path, input).unwrap();
            assert_eq!(
                load(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{input}"
            );
        }

        let duplicate_panels = Layout {
            root: Some(Node::Tabs {
                panels: vec![Panel::Trace],
                active: 0,
            }),
            floating: vec![Floating::single(
                vec![Panel::Inspector, Panel::Inspector],
                0,
                [0.0, 0.0, 300.0, 200.0],
            )],
        };
        assert_eq!(
            save_layout(&path, &duplicate_panels).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn layouts_saved_before_signals_and_plot_still_load_and_new_panels_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        // The layout of the previous release: no Signals or Plot panel.
        fs::write(
            &path,
            r#"{"version":1,"root":{"kind":"split","axis":"horizontal","size":{"ratio":0.7},"first":{"kind":"tabs","panels":["trace"],"active":"trace"},"second":{"kind":"tabs","panels":["inspector","diagnostics"],"active":"inspector"}}}"#,
        )
        .unwrap();
        let old = loaded_layout(&path).unwrap().unwrap();
        assert!(!old.contains(&Panel::Signals) && !old.contains(&Panel::Plot));
        assert!(old.contains(&Panel::Diagnostics));
        assert!(load(&path).unwrap().is_some());

        let current = crate::default_layout();
        assert!(current.contains(&Panel::Signals) && current.contains(&Panel::Plot));
        save_layout(&path, &current).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"signals\"") && text.contains("\"plot\""));
        assert_eq!(loaded_layout(&path).unwrap(), Some(current));
    }

    #[test]
    fn layouts_saved_before_send_load_and_the_send_panel_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        // The layout of the previous release: no Send panel.
        fs::write(
            &path,
            r#"{"version":1,"root":{"kind":"split","axis":"horizontal","size":{"ratio":0.7},"first":{"kind":"tabs","panels":["trace","signals","plot"],"active":"trace"},"second":{"kind":"tabs","panels":["inspector","diagnostics"],"active":"inspector"}}}"#,
        )
        .unwrap();
        let old = loaded_layout(&path).unwrap().unwrap();
        assert!(!old.contains(&Panel::Send));
        assert!(old.contains(&Panel::Diagnostics) && old.contains(&Panel::Signals));
        assert!(load(&path).unwrap().is_some());

        // The default layout groups Send with Inspector and Diagnostics.
        let current = crate::default_layout();
        assert!(current.contains(&Panel::Send));
        let Some(Node::Split { second, .. }) = &current.root else {
            panic!("default layout splits the workspace");
        };
        assert_eq!(
            **second,
            Node::Tabs {
                panels: vec![
                    Panel::Inspector,
                    Panel::Diagnostics,
                    Panel::Send,
                    Panel::Trigger,
                    Panel::BusStatistics
                ],
                active: 0,
            }
        );
        save_layout(&path, &current).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("\"send\""));
        assert_eq!(loaded_layout(&path).unwrap(), Some(current));
    }

    #[test]
    fn layouts_saved_before_trigger_load_without_it_and_the_trigger_panel_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        // The layout of the previous release: Send, but no Trigger panel.
        fs::write(
            &path,
            r#"{"version":1,"root":{"kind":"split","axis":"horizontal","size":{"ratio":0.7},"first":{"kind":"tabs","panels":["trace","signals","plot"],"active":"trace"},"second":{"kind":"tabs","panels":["inspector","diagnostics","send"],"active":"inspector"}}}"#,
        )
        .unwrap();
        let old = loaded_layout(&path).unwrap().unwrap();
        assert!(!old.contains(&Panel::Trigger));
        assert!(old.contains(&Panel::Send) && old.contains(&Panel::Diagnostics));
        assert!(load(&path).unwrap().is_some());

        let current = crate::default_layout();
        assert!(current.contains(&Panel::Trigger));
        save_layout(&path, &current).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("\"trigger\""));
        assert_eq!(loaded_layout(&path).unwrap(), Some(current));
    }

    #[test]
    fn layouts_saved_with_the_even_trace_split_keep_their_ratio_and_default_favours_trace() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        // Earlier releases split Trace and Comparison Trace 50/50; a saved
        // layout must keep that user-visible choice.
        fs::write(
            &path,
            r#"{"version":1,"root":{"kind":"split","axis":"vertical","size":{"ratio":0.5},"first":{"kind":"tabs","panels":["trace"],"active":"trace"},"second":{"kind":"tabs","panels":["comparison_trace"],"active":"comparison_trace"}}}"#,
        )
        .unwrap();
        let Some(Node::Split { size, .. }) = loaded_layout(&path).unwrap().unwrap().root else {
            panic!("saved layout is a split");
        };
        assert_eq!(size, SplitSize::Ratio(0.5));

        let Some(Node::Split { first, .. }) = crate::default_layout().root else {
            panic!("default layout splits the workspace");
        };
        let Node::Split { size, .. } = *first else {
            panic!("default layout stacks the Trace panels");
        };
        assert!(matches!(size, SplitSize::Ratio(ratio) if ratio > 0.5));
    }

    #[test]
    fn canopen_panel_round_trips_docked_and_floating_without_changing_old_layouts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        let old = crate::default_layout();
        assert!(!old.contains(&Panel::Canopen));
        save_layout(&path, &old).unwrap();
        assert_eq!(loaded_layout(&path).unwrap(), Some(old));

        let docked = Layout {
            root: Some(Node::Tabs {
                panels: vec![Panel::Trace, Panel::Canopen],
                active: 1,
            }),
            floating: Vec::new(),
        };
        save_layout(&path, &docked).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("\"canopen\""));
        assert_eq!(loaded_layout(&path).unwrap(), Some(docked));

        let floating = Layout {
            root: None,
            floating: vec![
                Floating::single(vec![Panel::Canopen], 0, [60.0, 70.0, 480.0, 320.0]).with_id(51),
            ],
        };
        save_layout(&path, &floating).unwrap();
        assert_eq!(loaded_layout(&path).unwrap(), Some(floating));
    }

    #[test]
    fn layout_without_diagnostics_restores_and_diagnostics_round_trips() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        // A version 1 layout saved before the Diagnostics panel existed.
        fs::write(
            &path,
            r#"{"version":1,"root":{"kind":"tabs","panels":["trace","comparison_trace","inspector"],"active":"inspector"}}"#,
        )
        .unwrap();
        let layout = loaded_layout(&path).unwrap().unwrap();
        assert!(!layout.contains(&Panel::Diagnostics));
        assert!(layout.contains(&Panel::Inspector));

        let with_diagnostics = crate::default_layout();
        assert!(with_diagnostics.contains(&Panel::Diagnostics));
        save_layout(&path, &with_diagnostics).unwrap();
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("\"diagnostics\""));
        assert_eq!(loaded_layout(&path).unwrap(), Some(with_diagnostics));
    }

    #[test]
    fn saves_independent_preferences_and_retains_an_edited_invalid_expression() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        let mut primary = TracePreferences::default();
        primary.chronological.id = "12G".into(); // Keep an invalid in-progress edit verbatim.
        primary.chronological.sort = Column::Id;
        primary.chronological.descending = true;
        primary.fixed.data = "=12 A?".into();
        primary.fixed.sort = Column::Data;
        let mut comparison = TracePreferences::default();
        comparison.chronological.sequence = "10..20".into();
        comparison.fixed.sort = Column::Count;
        save_with_trace_preferences(
            &path,
            &default_layout(),
            &TraceColumns::default(),
            &TraceColumns::default(),
            &[],
            Some(&primary),
            Some(&comparison),
        )
        .unwrap();
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("\"trace_preferences\""));
        assert!(contents.contains("\"comparison_preferences\""));
        let saved = load(&path).unwrap().unwrap();
        assert_eq!(saved.trace_preferences, Some(primary));
        assert_eq!(saved.comparison_preferences, Some(comparison));
    }

    #[test]
    fn rejects_oversized_filter_without_replacing_saved_layout() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        save_layout(&path, &default_layout()).unwrap();
        let before = fs::read(&path).unwrap();
        let mut preferences = TracePreferences::default();
        preferences.fixed.data = "x".repeat(513);
        assert_eq!(
            save_with_trace_preferences(
                &path,
                &default_layout(),
                &TraceColumns::default(),
                &TraceColumns::default(),
                &[],
                Some(&preferences),
                Some(&TracePreferences::default()),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::InvalidData,
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn preset_names_are_unique_and_duplicate_saves_preserve_the_original() {
        let mut presets = Vec::new();
        let compact = TraceColumns {
            data: false,
            width_sequence: 72.0,
            ..TraceColumns::default()
        };
        save_preset(&mut presets, "Compact", &compact).unwrap();
        assert_eq!(
            save_preset(&mut presets, " compact ", &TraceColumns::default()),
            Err("A preset with that name already exists.")
        );
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].columns, compact);
    }

    #[test]
    fn rejects_invalid_state_without_replacing_valid_layout() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        let layout = crate::default_layout();
        save_layout(&path, &layout).unwrap();
        let malformed = Layout {
            root: Some(Node::Tabs {
                panels: vec![Panel::Trace, Panel::Trace],
                active: 0,
            }),
            floating: vec![],
        };
        assert_eq!(
            save_layout(&path, &malformed).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(loaded_layout(&path).unwrap(), Some(layout));

        for input in [
            r#"{"version":1}"#,
            r#"{"version":2,"root":null}"#,
            r#"{"version":1,"root":{"kind":"tabs","panels":["trace"],"active":"inspector"}}"#,
            r#"{"version":1,"root":{"kind":"tabs","panels":["trace","trace"],"active":"trace"}}"#,
            r#"{"version":1,"root":{"kind":"tabs","panels":["other"],"active":"other"}}"#,
            r#"{"version":1,"root":{"kind":"split","axis":"horizontal","size":{"ratio":2},"first":{"kind":"tabs","panels":["trace"],"active":"trace"},"second":{"kind":"tabs","panels":["inspector"],"active":"inspector"}}}"#,
            r#"{"version":1,"root":null,"trace_columns":{"order":["sequence","sequence"]}}"#,
            r#"{"version":1,"root":null,"trace_columns":{"order":["unknown"]}}"#,
            r#"{"version":1,"root":null,"trace_columns":{"width_id":39.0}}"#,
            r#"{"version":1,"root":null,"comparison_columns":{"width_cycle":501.0}}"#,
            r#"{"version":1,"root":null,"trace_columns":{"width_time":80.0,"unknown":true}}"#,
            r#"{"version":1,"root":null,"column_presets":[{"name":"Compact","columns":{}},{"name":"compact","columns":{}}]}"#,
        ] {
            fs::write(&path, input).unwrap();
            assert_eq!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }

        fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert_eq!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn preserves_corrupt_and_future_layout_bytes_until_clean_layout_is_saved() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");

        for input in [
            br#"{"version":1,"root":{"kind":"tabs","panels":["trace"],"active":"inspector"}}"#
                .as_slice(),
            br#"{"version":2,"root":null}"#.as_slice(),
        ] {
            fs::write(&path, input).unwrap();
            let original = fs::read(&path).unwrap();

            assert_eq!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&path).unwrap(), original);

            // The existing Save Layout path can recover the same destination
            // with a valid, current-version workspace after a failed restore.
            save_layout(&path, &default_layout()).unwrap();
            let recovered = load(&path).unwrap().unwrap();
            assert_eq!(recovered.layout, default_layout());
        }
    }

    #[test]
    fn layouts_saved_before_the_new_trace_columns_still_load() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        let old_order = r#"["sequence","time","channel","id","format","data","count","cycle"]"#;
        fs::write(
            &path,
            format!(
                r#"{{"version":1,"root":null,
                "trace_columns":{{"time":false,"width_id":120.0,"order":{old_order}}},
                "column_presets":[{{"name":"Old","columns":{{"order":{old_order}}}}}]}}"#
            ),
        )
        .unwrap();
        let saved = load(&path).unwrap().unwrap();
        let columns = saved.trace_columns;
        assert!(!columns.time);
        assert_eq!(columns.width_id, 120.0);
        // Older columns keep their order; newer ones are appended.
        assert_eq!(
            columns.order[..8],
            [
                Column::Sequence,
                Column::Time,
                Column::Channel,
                Column::Id,
                Column::Format,
                Column::Data,
                Column::Count,
                Column::Cycle,
            ]
        );
        assert_eq!(columns.order.len(), DEFAULT_COLUMN_ORDER.len());
        for column in [
            Column::Delta,
            Column::Dir,
            Column::Name,
            Column::Dlc,
            Column::Length,
            Column::Flags,
        ] {
            assert!(columns.order.contains(&column), "{column:?}");
        }
        // Sensible defaults for the new columns.
        assert!(!columns.dir && !columns.name && !columns.dlc);
        assert!(
            !columns.delta && !columns.length && !columns.flags,
            "new columns are opt-in"
        );
        assert_eq!(saved.column_presets[0].columns.order, columns.order);
    }

    #[test]
    fn new_trace_columns_round_trip_and_partial_orders_stay_invalid() {
        let mut columns = TraceColumns {
            flags: true,
            width_name: 220.0,
            ..TraceColumns::default()
        };
        columns.move_column(Column::Name, Column::Time);
        let json = serde_json::to_string(&columns).unwrap();
        let back: TraceColumns = serde_json::from_str(&json).unwrap();
        assert_eq!(back, columns);
        assert!(back.validate().is_ok());
        let partial: TraceColumns =
            serde_json::from_str(r#"{"order":["sequence","time","id"]}"#).unwrap();
        assert!(partial.validate().is_err());
        let wide: TraceColumns = serde_json::from_str(r#"{"width_flags":9999.0}"#).unwrap();
        assert!(wide.validate().is_err());
    }

    #[test]
    fn plot_preferences_round_trip_and_reject_invalid_windows() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.json");
        let layout = default_layout();
        save_layout(&path, &layout).unwrap();
        assert!(load(&path).unwrap().unwrap().plot_preferences.is_none());
        let preferences = PlotPreferences {
            lanes: crate::plot::LaneMode::Lanes,
            follow: false,
            follow_window: 12.5,
            legend: crate::plot::LegendSide::Right,
            legend_columns: vec![crate::plot::LegendColumn::Mean],
            overview: false,
            numeric_precision: Some(4),
            binding_display: vec![crate::plot::BindingDisplay {
                binding_index: 0,
                settings: crate::plot::SignalDisplay {
                    hidden: true,
                    y_range: Some((-5.0, 100.0)),
                },
            }],
            bindings: vec![crate::plot::SignalBinding::Dbc(
                crate::plot::DbcSignalBinding {
                    path: None,
                    channel: Some(0),
                    message: 0x123,
                    extended: false,
                    signal: "Throttle".into(),
                },
            )],
        };
        let columns = TraceColumns::default();
        save_with_preferences(
            &path,
            &layout,
            &columns,
            &columns,
            &[],
            (None, None, Some(preferences.clone())),
        )
        .unwrap();
        assert_eq!(
            load(&path).unwrap().unwrap().plot_preferences,
            Some(preferences.clone())
        );
        let invalid = PlotPreferences {
            follow_window: -1.0,
            ..preferences.clone()
        };
        assert!(save_with_preferences(
            &path,
            &layout,
            &columns,
            &columns,
            &[],
            (None, None, Some(invalid)),
        )
        .is_err());
        assert_eq!(
            load(&path).unwrap().unwrap().plot_preferences,
            Some(preferences)
        );
    }
}
