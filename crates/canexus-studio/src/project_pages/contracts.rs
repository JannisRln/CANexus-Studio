//! Settings of the built-in widgets by the level they belong to (ADR-015).
//!
//! Personal is how somebody looks at the data. Which data is shown, and
//! everything with an effect on a bus, a route or an ECU, is the project's.

use canexus_project::contract::{Contract, Setting, Shape};
use canexus_project::{Provider, WidgetInstance};

use super::{
    encode_view, read_view, Home, Panel, DIAGNOSTICS_KIND, GENERATOR_KIND, NETWORK_KIND, XY_KIND,
};
use crate::plugin_ui::NATIVE_WIDGET_KIND;

const TRACE: &[Setting<'static>] = &[
    Setting::project("fixed", Shape::Value, "Trace mode"),
    Setting::personal("columns", "Columns"),
    Setting::personal("side_tools", "Tool position"),
    Setting::personal("tools_far_edge", "Tool position"),
    Setting::personal("preferences.chronological", "Filters and sorting"),
    Setting::personal("preferences.fixed", "Filters and sorting"),
    Setting::personal("preferences.time_mode", "Time format"),
    Setting::personal("preferences.time_age", "Time format"),
    Setting::personal("preferences.time_utc", "Time format"),
    Setting::personal("preferences.number_base", "Number format"),
    Setting::personal("preferences.profile", "View profile"),
    Setting::personal("preferences.profile_columns", "Columns"),
    Setting::personal("preferences.summary", "Signal preview"),
    Setting::personal("preferences.change_highlight_s", "Change highlight"),
    Setting::personal("preferences.change_highlight_ms", "Change highlight"),
    Setting::personal("preferences.changed_only", "Filters and sorting"),
    Setting::personal("preferences.changed_unknown", "Filters and sorting"),
    Setting::personal("preferences.hide_xcp", "Filters and sorting"),
    Setting::project(
        "preferences.time_filter_version",
        Shape::Value,
        "Filter version",
    ),
    Setting::project("objects.filters", Shape::Object, "Filter groups"),
    Setting::personal("preferences.groups.on", "Active filter groups"),
    Setting::personal("preferences.groups.bypass", "Active filter groups"),
    Setting::project("preferences.provider", Shape::Value, "Plugin view"),
    Setting::project("preferences.pins", Shape::Sequence, "Pinned signals"),
    Setting::project(
        "preferences.summary_signals",
        Shape::Sequence,
        "Summary signals",
    ),
    Setting::project(
        "preferences.message_colors",
        Shape::Sequence,
        "Message colors",
    ),
    Setting::project("preferences.observers", Shape::Sequence, "Observers"),
];

const PLOT: &[Setting<'static>] = &[
    Setting::project("lanes", Shape::Value, "Lanes"),
    Setting::project("numeric_precision", Shape::Value, "Precision"),
    Setting::project("bindings", Shape::Sequence, "Signals"),
    Setting::project("xy_pairing", Shape::Value, "Pairs"),
    Setting::project("xy_max_gap_ms", Shape::Value, "Pairs"),
    Setting::personal("xy_line", "Line"),
    Setting::personal("bars", "Bars"),
    Setting::personal("follow", "Time range"),
    Setting::personal("follow_window", "Time range"),
    Setting::personal("legend", "Legend"),
    Setting::personal("legend_columns", "Legend"),
    Setting::personal("overview", "Overview"),
];

const CANOPEN: &[Setting<'static>] = &[
    Setting::project("timeout_ms", Shape::Value, "Timeout"),
    Setting::project("bindings", Shape::Sequence, "Device descriptions"),
    Setting::personal("node", "Selection"),
    Setting::personal("index", "Selection"),
    Setting::personal("subindex", "Selection"),
    Setting::personal("filter", "Filter"),
    Setting::personal("descriptions", "Shown area"),
    Setting::personal("live", "Shown area"),
];

const J1939: &[Setting<'static>] = &[
    Setting::project("channel", Shape::Value, "Channel"),
    Setting::project("ecu", Shape::Value, "ECU"),
    Setting::project("own_address", Shape::Value, "Own address"),
    Setting::personal("previous", "Shown faults"),
    Setting::personal("search", "Filter"),
    Setting::personal("conflicts", "Filter"),
];

/// Route, assumptions about the payload and signals: all of it decides what
/// is sent or how data is read.
const XCP: &[Setting<'static>] = &[
    Setting::project("channel", Shape::Value, "Channel"),
    Setting::project("logical_channel", Shape::Value, "Channel"),
    Setting::project("request_id", Shape::Value, "Request ID"),
    Setting::project("response_id", Shape::Value, "Response ID"),
    Setting::project("extended", Shape::Value, "Extended IDs"),
    Setting::project("artifact", Shape::Value, "Symbol file"),
    Setting::project("selected", Shape::Sequence, "Signals"),
    Setting::project("event", Shape::Value, "Event"),
    Setting::project("list", Shape::Value, "DAQ list"),
    Setting::project("prescaler", Shape::Value, "Prescaler"),
    Setting::project("max_dto", Shape::Value, "DTO size"),
    Setting::project("timestamp_bytes", Shape::Value, "Time stamp"),
    Setting::project("context_mode", Shape::Value, "ECU"),
    Setting::project("context_ecu", Shape::Value, "ECU"),
    Setting::project("context_ecus", Shape::Sequence, "ECUs"),
];

/// `live` reads from the ECU again and again.
const XCP_ARRAY: &[Setting<'static>] = &[
    Setting::project("column_axis", Shape::Atomic, "Axes"),
    Setting::project("array", Shape::Atomic, "Array"),
    Setting::project("row_axis", Shape::Atomic, "Axes"),
    Setting::project("column_input", Shape::Atomic, "Operating point"),
    Setting::project("row_input", Shape::Atomic, "Operating point"),
    Setting::project("live", Shape::Value, "Periodic reading"),
    Setting::personal("columns", "Values per row"),
    Setting::personal("hex", "Number format"),
    Setting::personal("stored", "Number format"),
    Setting::personal("heat", "Cell colors"),
    Setting::personal("chart", "Chart"),
    Setting::personal("follow", "Shown area"),
];

const GENERATOR: &[Setting<'static>] = &[
    Setting::project("format", Shape::Value, "Format"),
    Setting::project("schema_version", Shape::Value, "Format"),
    Setting::project("groups", Shape::Sequence, "Groups"),
    Setting::project("messages", Shape::Sequence, "Messages"),
    Setting::project("sequences", Shape::Sequence, "Sequences"),
];

/// Until plugins hand over their own declarations, only the binding is saved.
const NATIVE: &[Setting<'static>] = &[
    Setting::project("plugin", Shape::Value, "Plugin"),
    Setting::project("panel", Shape::Value, "Plugin"),
    Setting::project("state_version", Shape::Value, "Plugin"),
];

/// Contracts and complete configurations of the widgets of this desktop.
pub(crate) struct Contracts<'a> {
    /// Folder and channels of the project, which saved settings refer to.
    pub(crate) home: &'a Home,
}

impl Provider for Contracts<'_> {
    fn contract(&self, kind: &str) -> Contract<'_> {
        Contract::new(match kind {
            "builtin.trace" => TRACE,
            "builtin.graphics" | "builtin.numeric" | XY_KIND | "builtin.xcp.calibration" => PLOT,
            "builtin.canopen" => CANOPEN,
            NETWORK_KIND | DIAGNOSTICS_KIND => J1939,
            "builtin.xcp.array" => XCP_ARRAY,
            GENERATOR_KIND => GENERATOR,
            NATIVE_WIDGET_KIND => NATIVE,
            kind if kind.starts_with("builtin.xcp.") => XCP,
            _ => &[],
        })
    }

    fn complete(&self, widget: &WidgetInstance) -> Option<String> {
        // The slot is a placeholder: no renderer is opened here.
        let view = read_view(widget, self.home, Some(Panel::Canopen)).ok()?;
        encode_view(&view, self.home).ok()
    }
}

#[cfg(test)]
#[path = "contracts_tests.rs"]
mod tests;
