//! Signal plot: one shared time axis, zoom/pan, cursor readout and
//! min/max decimation (REQ-PLOT-001, REQ-PLOT-002, REQ-SIG-009).
//!
//! The pure parts ([`decimate`], [`build_frame`], [`zoom`], [`pan`]) are
//! headless and unit-tested. The store snapshot copies only the visible
//! retained windows (plus edge neighbours); decimation outside the lock
//! bounds drawing cost by the plot width and number of series.

use crate::{
    project_pages,
    toolbar_icons::ToolbarIcon,
    value_scale::ValueScale,
    xy_plot::{time_text, Pairing, XyPreferences},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanId},
    event::{Observed, RawEventId},
    measurement::{
        frame_source::{CanopenSignal, CanopenSignalKey},
        runtime::Bus,
        MeasurementObjectKey as SignalKey, MeasurementReading, MeasurementScalar,
    },
    statistics::{summarize, SampleStatistics},
    time::{EventTimestamp, TimestampQuality},
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
    TypographyRole,
};
use eframe::egui::{self, Align2, Color32, FontId, Pos2, Rect, Sense, Shape, Stroke};
use serde::{Deserialize, Serialize};

use crate::signal_store::{Freshness, Sample, Series, SignalHub, StoreState};

/// Shortest and longest visible time span in seconds.
pub(crate) const MIN_SPAN_S: f64 = 1e-3;
pub(crate) const MAX_SPAN_S: f64 = 1e6;
const DEFAULT_FOLLOW_WINDOW_S: f64 = 30.0;
/// Gutter for the Y-axis title and tick labels.
const LEFT_MARGIN: f32 = 76.0;
/// Strip below the plot that shows all retained data.
const OVERVIEW_HEIGHT: f32 = 36.0;
const OVERVIEW_GAP: f32 = 4.0;
/// Shorter plots keep their height instead of showing the overview.
const MIN_HEIGHT_WITH_OVERVIEW: f32 = 150.0;
/// The overview reads the complete history, so it refreshes less often.
const OVERVIEW_INTERVAL: Duration = Duration::from_millis(250);
/// Pointer distance at which cursors and window edges can be grabbed.
const GRAB_DISTANCE: f32 = 6.0;
/// Wheel distance that one press of `+` or `-` stands for.
const KEY_ZOOM: f32 = 200.0;
/// Largest pointer distance at which a click selects a trace.
const TRACE_HIT_DISTANCE: f32 = 8.0;
const BOTTOM_MARGIN: f32 = 20.0;
/// Legend column beside the traces: initial, smallest and largest share.
const LEGEND_WIDTH: f32 = 220.0;
const MIN_LEGEND_WIDTH: f32 = 96.0;
const MAX_LEGEND_FRACTION: f32 = 0.45;
/// Largest share while the legend also shows measurement columns.
const MAX_WIDE_LEGEND_FRACTION: f32 = 0.6;
const LEGEND_COLUMN_WIDTH: f32 = 70.0;
const LEGEND_COLUMN_GAP: f32 = 4.0;
/// Row menu and warning icon.
const LEGEND_ACTIONS_WIDTH: f32 = 42.0;
/// Colour key, name, value and row actions of a legend with columns; a
/// narrower legend scrolls sideways.
const LEGEND_FIXED_WIDTH: f32 = 150.0;
/// Draggable strip between the legend and the plot.
const SPLITTER_WIDTH: f32 = 6.0;

/// One point of a decimated trace.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// Seconds.
    pub t: f64,
    /// Physical value.
    pub v: f64,
}

/// Whether a sample can be drawn (decoded and finite).
pub(crate) fn plottable(sample: &Sample) -> bool {
    sample.valid()
        && sample.value().is_finite()
        && sample.t.is_finite()
        && sample.observation.timestamp.quality != TimestampQuality::Discontinuous
}

/// A projected timeline is not a clock correlation. Never join consecutive
/// samples across a domain, resolution or explicit clock discontinuity.
pub(crate) fn clock_break(previous: EventTimestamp, next: EventTimestamp) -> bool {
    next.delta_ticks(previous).is_none_or(|delta| delta < 0)
}

/// Gap marker: a point with a `NaN` value breaks the line.
#[must_use]
pub fn is_gap(point: &Point) -> bool {
    point.v.is_nan()
}

fn push_gap(out: &mut Vec<Point>, t: f64) {
    if out.last().is_some_and(|last| !is_gap(last)) {
        out.push(Point { t, v: f64::NAN });
    }
}

/// Reduces the samples of `[t0, t1]` to at most `8 * columns` points.
///
/// If the window holds no more than `2 * columns` samples they are returned
/// unchanged (plus one neighbour on each side so lines reach the edges).
/// Otherwise every pixel column keeps its first, minimum, maximum and last
/// plottable sample in time order, so spikes inside a column are never lost.
/// Invalid, non-finite and clock-discontinuous samples are gaps: they appear
/// as a marker point with `NaN` value ([`is_gap`]) and never take part in the extrema.
/// Each retained extremum carries its contiguous valid-run identity so a
/// reduced column cannot draw through an invalid sample.
#[must_use]
pub fn decimate(samples: &[Sample], t0: f64, t1: f64, columns: usize) -> Vec<Point> {
    if columns == 0
        || t1.partial_cmp(&t0) != Some(std::cmp::Ordering::Greater)
        || samples.is_empty()
    {
        return Vec::new();
    }
    let first = samples.partition_point(|sample| sample.t < t0);
    let last = samples.partition_point(|sample| sample.t <= t1);
    let count = last.saturating_sub(first);
    if count <= columns.saturating_mul(2) {
        let start = first.saturating_sub(1);
        let end = (last + 1).min(samples.len());
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        let mut previous = None;
        for sample in &samples[start..end] {
            if plottable(sample) {
                let timestamp = sample.observation.timestamp;
                if previous.is_some_and(|last| clock_break(last, timestamp)) {
                    push_gap(&mut out, sample.t);
                }
                previous = Some(timestamp);
                out.push(Point {
                    t: sample.t,
                    v: sample.value(),
                });
            } else {
                previous = None;
                push_gap(&mut out, sample.t);
            }
        }
        return out;
    }
    let scale = columns as f64 / (t1 - t0);
    let mut out = Vec::with_capacity(columns.saturating_mul(8).min(count));
    let mut run = 0_usize;
    let mut last_run = None;
    let mut bucket: Option<(usize, [(Point, usize); 4])> = None;
    let mut previous = None;
    for sample in &samples[first..last] {
        if !plottable(sample) {
            previous = None;
            run += 1;
            continue;
        }
        let timestamp = sample.observation.timestamp;
        if previous.is_some_and(|last| clock_break(last, timestamp)) {
            run += 1;
        }
        previous = Some(timestamp);
        let column = (((sample.t - t0) * scale) as usize).min(columns - 1);
        let point = Point {
            t: sample.t,
            v: sample.value(),
        };
        match &mut bucket {
            Some((current, extrema)) if *current == column => {
                if point.v < extrema[1].0.v {
                    extrema[1] = (point, run);
                }
                if point.v > extrema[2].0.v {
                    extrema[2] = (point, run);
                }
                extrema[3] = (point, run);
            }
            _ => {
                if let Some((_, extrema)) = bucket.take() {
                    flush(&mut out, extrema, &mut last_run);
                }
                bucket = Some((column, [(point, run); 4]));
            }
        }
    }
    if let Some((_, extrema)) = bucket {
        flush(&mut out, extrema, &mut last_run);
    }
    if last_run.is_some_and(|last| last != run) {
        push_gap(&mut out, samples[last - 1].t);
    }
    out
}

fn flush(out: &mut Vec<Point>, mut extrema: [(Point, usize); 4], last_run: &mut Option<usize>) {
    extrema.sort_by(|(a, ar), (b, br)| a.t.total_cmp(&b.t).then(ar.cmp(br)));
    for (point, run) in extrema {
        if last_run.is_some_and(|last| last != run) {
            push_gap(out, point.t);
        }
        if out.last() != Some(&point) {
            out.push(point);
        }
        *last_run = Some(run);
    }
}

/// New follow-mode window after a wheel step; the right edge stays live.
#[must_use]
pub fn zoom_follow_window(window: f64, scroll_y: f32) -> f64 {
    let view = zoom((0.0, window), 1.0, scroll_y);
    view.1 - view.0
}

/// Zooms `view` around the time at `anchor` (0 = left edge, 1 = right edge).
///
/// Positive `scroll_y` (wheel up) zooms in. The anchored time stays put.
#[must_use]
pub fn zoom(view: (f64, f64), anchor: f64, scroll_y: f32) -> (f64, f64) {
    let span = view.1 - view.0;
    let new_span = (span * (-f64::from(scroll_y) * 0.0015).exp()).clamp(MIN_SPAN_S, MAX_SPAN_S);
    let anchor = anchor.clamp(0.0, 1.0);
    let at = view.0 + span * anchor;
    let start = at - new_span * anchor;
    (start, start + new_span)
}

/// Shifts `view` by a fraction of its span (positive moves later in time).
#[must_use]
pub fn pan(view: (f64, f64), fraction: f64) -> (f64, f64) {
    let shift = (view.1 - view.0) * fraction;
    (view.0 + shift, view.1 + shift)
}

/// How several signals share the plot area.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneMode {
    /// One frame; every signal is scaled to its own min/max.
    Overlay,
    /// One lane per signal, each normalised to its own min/max.
    Lanes,
}

/// Side of the plot area that holds the legend.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegendSide {
    /// Left of the traces.
    #[default]
    Left,
    /// Right of the traces.
    Right,
}

impl LegendSide {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Optional legend column with a measurement of each signal.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LegendColumn {
    /// Value at measurement cursor A.
    CursorA,
    /// Value at measurement cursor B.
    CursorB,
    /// Smallest sample.
    Minimum,
    /// Largest sample.
    Maximum,
    /// Arithmetic sample mean.
    Mean,
    /// Last minus first sample.
    Difference,
    /// Number of valid samples.
    Count,
}

impl LegendColumn {
    /// Every column in display order.
    const ALL: [Self; 7] = [
        Self::CursorA,
        Self::CursorB,
        Self::Minimum,
        Self::Maximum,
        Self::Mean,
        Self::Difference,
        Self::Count,
    ];
    /// Shown while measuring if the user chose no column.
    const MEASURING: [Self; 4] = [Self::Minimum, Self::Maximum, Self::Mean, Self::Difference];

    fn title(self) -> &'static str {
        match self {
            Self::CursorA => "A",
            Self::CursorB => "B",
            Self::Minimum => "Min",
            Self::Maximum => "Max",
            Self::Mean => "Mean",
            Self::Difference => "Δ",
            Self::Count => "n",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::CursorA => "Value at cursor A",
            Self::CursorB => "Value at cursor B",
            Self::Minimum => "Minimum",
            Self::Maximum => "Maximum",
            Self::Mean => "Arithmetic sample mean",
            Self::Difference => "Difference, last − first sample",
            Self::Count => "Number of valid samples",
        }
    }

    fn needs_cursors(self) -> bool {
        matches!(self, Self::CursorA | Self::CursorB)
    }

    fn text(self, result: &RangeSummary) -> String {
        let missing = || "–".to_owned();
        let value = |value: Option<f64>| value.map_or_else(missing, format_value);
        let stats = result.statistics;
        match self {
            Self::CursorA => value(result.ends[0]),
            Self::CursorB => value(result.ends[1]),
            Self::Minimum => value(stats.map(|stats| stats.minimum)),
            Self::Maximum => value(stats.map(|stats| stats.maximum)),
            Self::Mean => value(stats.map(|stats| stats.mean)),
            Self::Difference => stats.map_or_else(missing, |stats| {
                stats
                    .endpoint_difference
                    .map_or_else(|| "overflow".to_owned(), format_value)
            }),
            Self::Count => stats.map_or(0, |stats| stats.count).to_string(),
        }
    }
}

/// Widget area below the toolbar, split into legend, splitter and plot.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BodyLayout {
    legend: Rect,
    splitter: Rect,
    plot: Rect,
}

/// Places the legend beside the plot. The legend never takes more than
/// [`MAX_LEGEND_FRACTION`] of the width, so narrow widgets keep their traces.
fn body_layout(body: Rect, side: LegendSide, wanted: f32, columns: usize) -> BodyLayout {
    let width = legend_width(body.width(), wanted, columns);
    let column = |left: f32, right: f32| {
        Rect::from_min_max(Pos2::new(left, body.top()), Pos2::new(right, body.bottom()))
    };
    let (l, r) = (body.left(), body.right());
    match side {
        LegendSide::Left => BodyLayout {
            legend: column(l, l + width),
            splitter: column(l + width, l + width + SPLITTER_WIDTH),
            plot: column(l + width + SPLITTER_WIDTH, r),
        },
        LegendSide::Right => BodyLayout {
            legend: column(r - width, r),
            splitter: column(r - width - SPLITTER_WIDTH, r - width),
            plot: column(l, r - width - SPLITTER_WIDTH),
        },
    }
}

/// Extra legend width for the measurement columns, including the space that
/// their fixed value and action cells take from the name.
fn columns_width(columns: usize) -> f32 {
    if columns == 0 {
        return 0.0;
    }
    50.0 + columns as f32 * (LEGEND_COLUMN_WIDTH + LEGEND_COLUMN_GAP)
}

/// Legend width for `wanted` points of name and value plus the columns.
fn legend_width(available: f32, wanted: f32, columns: usize) -> f32 {
    let fraction = if columns == 0 {
        MAX_LEGEND_FRACTION
    } else {
        MAX_WIDE_LEGEND_FRACTION
    };
    let max = (available * fraction).max(0.0);
    (wanted + columns_width(columns)).clamp(MIN_LEGEND_WIDTH.min(max), max)
}

/// Stable signal binding, independent of the catalog's runtime import ID.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DbcSignalBinding {
    /// Absolute DBC path, or None for the bundled demo.
    pub(crate) path: Option<PathBuf>,
    /// None means all channels; otherwise the exact configured channel.
    #[serde(with = "crate::channel_names::optional")]
    pub(crate) channel: Option<u32>,
    pub(crate) message: u32,
    pub(crate) extended: bool,
    pub(crate) signal: String,
}

impl DbcSignalBinding {
    pub(crate) fn can_id(&self) -> Option<CanId> {
        if self.extended {
            CanId::extended(self.message)
        } else {
            CanId::standard(u16::try_from(self.message).ok()?)
        }
    }

    fn valid(&self) -> bool {
        self.can_id().is_some()
            && !self.signal.is_empty()
            && self.signal.len() <= 1024
            && self
                .path
                .as_ref()
                .is_none_or(|path| path.is_absolute() && path.as_os_str().len() <= 8192)
    }
}

/// A portable provider-specific object selection. Providers have distinct,
/// strict field sets; none uses another provider's IDs as placeholders.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum SignalBinding {
    Dbc(DbcSignalBinding),
    Xcp(canexus_core::measurement::xcp::XcpSignalReference),
    Canopen(#[serde(with = "crate::channel_names::canopen")] CanopenSignal),
    Computed(ComputedBinding),
    Uds(canexus_core::measurement::UdsSignalKey),
}

/// A computed signal of the project.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComputedBinding {
    /// ID of its file.
    pub(crate) computed: String,
}

impl SignalBinding {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Dbc(binding) => binding.valid(),
            Self::Xcp(_) => true,
            Self::Canopen(signal) => CanopenSignalKey::new(signal.clone()).is_some(),
            Self::Uds(signal) => {
                [&signal.ecu, &signal.source, &signal.field, &signal.layout]
                    .into_iter()
                    .all(|text| !text.trim().is_empty() && text.len() <= 4096)
                    && signal.unit.len() <= 1024
            }
            Self::Computed(signal) => canexus_project::valid_page_name(&signal.computed),
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::Dbc(binding) => format!(
                "{} · {} · 0x{:X} {} · {}",
                binding.path.as_ref().map_or_else(
                    || "Bundled demo".to_owned(),
                    |path| path.display().to_string(),
                ),
                binding.channel.map_or_else(
                    || "all channels".to_owned(),
                    |channel| format!("channel {channel}"),
                ),
                binding.message,
                if binding.extended {
                    "extended"
                } else {
                    "standard"
                },
                binding.signal,
            ),
            Self::Xcp(binding) => binding.label(),
            Self::Canopen(signal) => format!(
                "{} · channel {} · node {} · {:04X}:{:02X} {}",
                signal.resource,
                signal.channel,
                signal.node,
                signal.index,
                signal.subindex,
                signal.name
            ),
            Self::Uds(signal) => format!(
                "UDS · {} · {} · 0x{:04X} · {}",
                signal.ecu, signal.source, signal.did, signal.field
            ),
            Self::Computed(signal) => format!("Computed · {}", signal.computed),
        }
    }
}

/// Display settings for one stable binding, independent of decoded data.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignalDisplay {
    #[serde(default)]
    pub(crate) hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) y_range: Option<(f64, f64)>,
    /// Bar and thresholds in a Numeric Display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scale: Option<ValueScale>,
}

impl SignalDisplay {
    fn valid(self) -> bool {
        self.y_range.is_none_or(|(lo, hi)| valid_y_range(lo, hi))
            && self.scale.is_none_or(ValueScale::valid)
    }
}

/// Associates display settings with an entry in the binding list. The index
/// is meaningful only within the containing preference object and is not
/// saved: a stored entry holds its own settings, see [`StoredBinding`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BindingDisplay {
    pub(crate) binding_index: usize,
    pub(crate) settings: SignalDisplay,
}

fn enabled() -> bool {
    true
}

#[allow(clippy::trivially_copy_pass_by_ref)] // Signature required by serde.
fn is_enabled(value: &bool) -> bool {
    *value
}

/// One saved signal with its own display settings, so that removing or adding
/// other signals, also by a merge, cannot assign them to another signal.
#[derive(Deserialize, Serialize)]
struct StoredBinding {
    #[serde(flatten)]
    binding: SignalBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display: Option<SignalDisplay>,
}

/// Saved form of [`PlotPreferences`].
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredPlot {
    lanes: LaneMode,
    follow: bool,
    follow_window: f64,
    #[serde(default, skip_serializing_if = "LegendSide::is_default")]
    legend: LegendSide,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    legend_columns: Vec<LegendColumn>,
    #[serde(default = "enabled", skip_serializing_if = "is_enabled")]
    overview: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    numeric_precision: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    bars: bool,
    #[serde(default, skip_serializing_if = "Pairing::is_default")]
    xy_pairing: Pairing,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    xy_max_gap_ms: Option<u32>,
    #[serde(default = "enabled", skip_serializing_if = "is_enabled")]
    xy_line: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bindings: Vec<StoredBinding>,
}

impl From<PlotPreferences> for StoredPlot {
    fn from(value: PlotPreferences) -> Self {
        let mut bindings: Vec<_> = value
            .bindings
            .into_iter()
            .map(|binding| StoredBinding {
                binding,
                display: None,
            })
            .collect();
        for entry in value.binding_display {
            if let Some(binding) = bindings.get_mut(entry.binding_index) {
                binding.display = Some(entry.settings);
            }
        }
        Self {
            lanes: value.lanes,
            follow: value.follow,
            follow_window: value.follow_window,
            legend: value.legend,
            legend_columns: value.legend_columns,
            overview: value.overview,
            numeric_precision: value.numeric_precision,
            bars: value.bars,
            xy_pairing: value.xy.pairing,
            xy_max_gap_ms: value.xy.max_gap_ms,
            xy_line: value.xy.line,
            bindings,
        }
    }
}

impl From<StoredPlot> for PlotPreferences {
    fn from(value: StoredPlot) -> Self {
        let binding_display = value
            .bindings
            .iter()
            .enumerate()
            .filter_map(|(binding_index, stored)| {
                Some(BindingDisplay {
                    binding_index,
                    settings: stored.display?,
                })
            })
            .collect();
        Self {
            lanes: value.lanes,
            follow: value.follow,
            follow_window: value.follow_window,
            legend: value.legend,
            legend_columns: value.legend_columns,
            overview: value.overview,
            numeric_precision: value.numeric_precision,
            bars: value.bars,
            xy: XyPreferences {
                pairing: value.xy_pairing,
                max_gap_ms: value.xy_max_gap_ms,
                line: value.xy_line,
            },
            bindings: value
                .bindings
                .into_iter()
                .map(|stored| stored.binding)
                .collect(),
            binding_display,
        }
    }
}

/// Plot preferences, independent of the current data epoch.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(from = "StoredPlot", into = "StoredPlot")]
pub(crate) struct PlotPreferences {
    pub(crate) lanes: LaneMode,
    pub(crate) follow: bool,
    pub(crate) follow_window: f64,
    pub(crate) legend: LegendSide,
    /// Chosen measurement columns of the legend.
    pub(crate) legend_columns: Vec<LegendColumn>,
    /// Shows the strip with the complete retained time range.
    pub(crate) overview: bool,
    /// Decimal precision for Numeric Display; absent means automatic formatting.
    pub(crate) numeric_precision: Option<usize>,
    /// Shows a bar beside each value of a Numeric Display.
    pub(crate) bars: bool,
    /// How an XY Plot combines and draws its signals.
    pub(crate) xy: XyPreferences,
    pub(crate) bindings: Vec<SignalBinding>,
    pub(crate) binding_display: Vec<BindingDisplay>,
}

impl Default for PlotPreferences {
    fn default() -> Self {
        Self {
            lanes: LaneMode::Overlay,
            follow: true,
            follow_window: DEFAULT_FOLLOW_WINDOW_S,
            legend: LegendSide::default(),
            legend_columns: Vec::new(),
            overview: true,
            numeric_precision: None,
            bars: false,
            xy: XyPreferences::default(),
            bindings: Vec::new(),
            binding_display: Vec::new(),
        }
    }
}

impl PlotPreferences {
    /// ECU signals among the bindings, in display order.
    pub(crate) fn xcp_signals(
        &self,
        ecus: &crate::project_pages::EcuRoutes,
    ) -> Vec<canexus_core::measurement::xcp::XcpSignalKey> {
        self.bindings
            .iter()
            .filter_map(|binding| match binding {
                SignalBinding::Xcp(signal) => ecus.key(signal),
                SignalBinding::Dbc(_)
                | SignalBinding::Canopen(_)
                | SignalBinding::Uds(_)
                | SignalBinding::Computed(_) => None,
            })
            .collect()
    }

    pub(crate) fn valid(&self) -> bool {
        (MIN_SPAN_S..=MAX_SPAN_S).contains(&self.follow_window)
            && self.numeric_precision.is_none_or(|digits| digits <= 9)
            && self.xy.valid()
            && (1..self.legend_columns.len())
                .all(|end| !self.legend_columns[..end].contains(&self.legend_columns[end]))
            && self.bindings.len() <= crate::signal_store::MAX_SELECTED
            && self.bindings.iter().all(SignalBinding::valid)
            && self.binding_display.len() <= self.bindings.len()
            && self
                .binding_display
                .iter()
                .all(|entry| entry.binding_index < self.bindings.len() && entry.settings.valid())
            && self
                .binding_display
                .iter()
                .map(|entry| entry.binding_index)
                .collect::<HashSet<_>>()
                .len()
                == self.binding_display.len()
            && self
                .bindings
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                == self.bindings.len()
    }
}

/// What a pointer drag inside the plot changes, fixed when it starts.
#[derive(Clone, Debug, PartialEq)]
enum PlotDrag {
    /// Moves the time range.
    Time,
    /// Moves the value range of one signal.
    Values(SignalKey),
    /// Selects the area to zoom into, from this corner.
    Area(Pos2),
    /// Moves measurement cursor A.
    CursorA,
    /// Moves measurement cursor B.
    CursorB,
}

/// Part of the overview window held by the pointer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Grab {
    Start,
    End,
    /// Whole window, held this many seconds after its start.
    Window(f64),
}

impl Grab {
    /// Window after moving the held part to time `t`. The whole window stays
    /// inside `extent` while it fits.
    fn apply(self, view: (f64, f64), extent: (f64, f64), t: f64) -> (f64, f64) {
        match self {
            Self::Start => (t.min(view.1 - MIN_SPAN_S), view.1),
            Self::End => (view.0, t.max(view.0 + MIN_SPAN_S)),
            Self::Window(offset) => {
                let span = view.1 - view.0;
                let mut start = t - offset;
                if span <= extent.1 - extent.0 {
                    start = start.clamp(extent.0, (extent.1 - span).max(extent.0));
                }
                (start, start + span)
            }
        }
    }
}

/// Decimated traces of the complete retained history.
#[derive(Debug)]
struct Overview {
    generation: Option<u64>,
    columns: usize,
    extent: (f64, f64),
    series: Vec<SeriesId>,
    traces: Vec<Trace>,
    built: Instant,
    cost: Duration,
}

/// User-controlled plot view state.
#[derive(Debug)]
pub struct PlotState {
    /// Vertical arrangement.
    pub lanes: LaneMode,
    /// Keep the right edge at the newest data.
    pub follow: bool,
    /// Visible span while following, in seconds.
    pub follow_window: f64,
    /// Side of the traces that shows the legend.
    pub legend: LegendSide,
    /// Chosen legend columns; see [`PlotState::columns`].
    legend_columns: Vec<LegendColumn>,
    legend_width: f32,
    /// Signal chosen by the user; see [`PlotState::active_index`].
    active: Option<SeriesId>,
    drag: Option<PlotDrag>,
    /// Shows the strip with the complete retained time range.
    pub show_overview: bool,
    overview: Option<Overview>,
    overview_grab: Option<Grab>,
    /// Explicit view when not following; `None` fits all data.
    pub view: Option<(f64, f64)>,
    cursor_t: Option<f64>,
    /// Time under the pointer in another plot.
    pub(crate) shared_t: Option<f64>,
    measurement: Option<(f64, f64)>,
    data_generation: Option<u64>,
    pinned_t: Option<f64>,
    pinned_event: Option<RawEventId>,
    inspection: Option<(u64, RawEventId)>,
    link_status: Option<String>,
    /// None selects the standalone view; Some filters the shared decoded series.
    selection: Option<HashSet<SignalKey>>,
    hidden: HashSet<SignalKey>,
    manual_y: HashMap<SignalKey, (f64, f64)>,
    /// Shows the "+ Signal" button (project plots that can take bindings).
    pub(crate) offers_add: bool,
    /// Signals in the order the user added them; the legend and the lanes keep
    /// it, whichever signal arrives first.
    pub(crate) order: Vec<SignalKey>,
    /// A measurement runs, so missing values are unexpected.
    pub(crate) measuring: bool,
    add_requested: bool,
    /// Signal the user started to drag out of the legend.
    dragged: Option<SignalKey>,
}

impl Default for PlotState {
    fn default() -> Self {
        Self {
            lanes: LaneMode::Overlay,
            follow: true,
            follow_window: DEFAULT_FOLLOW_WINDOW_S,
            legend: LegendSide::default(),
            legend_columns: Vec::new(),
            legend_width: LEGEND_WIDTH,
            active: None,
            drag: None,
            show_overview: true,
            overview: None,
            overview_grab: None,
            view: None,
            cursor_t: None,
            shared_t: None,
            measurement: None,
            data_generation: None,
            pinned_t: None,
            pinned_event: None,
            inspection: None,
            link_status: None,
            selection: None,
            hidden: HashSet::new(),
            manual_y: HashMap::new(),
            offers_add: false,
            order: Vec::new(),
            measuring: false,
            add_requested: false,
            dragged: None,
        }
    }
}

/// Centered call to action shown inside the plot area without bindings.
fn show_empty_bindings(ui: &mut egui::Ui) {
    ui.add_space(crate::design_system::Spacing::GutterLg.points());
    ui.vertical_centered(|ui| {
        ds::empty_state(
            ui,
            "No signals yet. Choose + Signal, or drop signals from an explorer here.",
        );
    });
}

impl PlotState {
    /// True once after the "+ Signal" button was pressed.
    pub(crate) fn take_add_request(&mut self) -> bool {
        std::mem::take(&mut self.add_requested)
    }

    /// Time shown for the pointer in this plot, for the other plots.
    pub(crate) fn pointer_time(&self) -> Option<f64> {
        self.cursor_t.map(|time| self.pinned_t.unwrap_or(time))
    }

    /// Time of the values in the legend, `None` for the latest ones.
    fn shown_time(&self, view: (f64, f64)) -> Option<f64> {
        let shared = self
            .shared_t
            .filter(|time| (view.0..=view.1).contains(time));
        self.pinned_t.or(self.cursor_t).or(shared)
    }

    /// The signal whose drag out of the legend started since the last call.
    pub(crate) fn take_dragged(&mut self) -> Option<SignalKey> {
        self.dragged.take()
    }

    pub(crate) fn set_selection(&mut self, keys: HashSet<SignalKey>) {
        if self.selection.as_ref() != Some(&keys) {
            self.pinned_t = None;
            self.pinned_event = None;
            self.inspection = None;
            self.link_status = None;
        }
        self.hidden.retain(|key| keys.contains(key));
        self.manual_y.retain(|key, _| keys.contains(key));
        self.selection = Some(keys);
    }

    /// Returns only display configuration, never samples or cursor state.
    pub(crate) fn display_settings(&self, key: &SignalKey) -> SignalDisplay {
        SignalDisplay {
            hidden: self.hidden.contains(key),
            y_range: self.manual_y.get(key).copied(),
            scale: None,
        }
    }

    /// Applies a stable binding's settings after resolving its current decoder key.
    pub(crate) fn set_display_settings(&mut self, key: &SignalKey, settings: SignalDisplay) {
        if settings.hidden {
            self.hidden.insert(key.clone());
        } else {
            self.hidden.remove(key);
        }
        if let Some((lo, hi)) = settings.y_range.filter(|&(lo, hi)| valid_y_range(lo, hi)) {
            self.manual_y.insert(key.clone(), (lo, hi));
        } else {
            self.manual_y.remove(key);
        }
    }

    fn includes(&self, key: &SignalKey) -> bool {
        self.selection
            .as_ref()
            .is_none_or(|keys| keys.contains(key))
    }

    /// Restores follow mode with the default window.
    pub fn reset_view(&mut self) {
        self.follow = true;
        self.follow_window = DEFAULT_FOLLOW_WINDOW_S;
        self.reset_session();
    }

    /// Drops data-specific state without changing saved display preferences.
    pub(crate) fn reset_session(&mut self) {
        self.view = None;
        self.cursor_t = None;
        self.measurement = None;
        self.pinned_t = None;
        self.pinned_event = None;
        self.inspection = None;
        self.link_status = None;
    }

    pub(crate) fn preferences(&self) -> PlotPreferences {
        PlotPreferences {
            lanes: self.lanes,
            follow: self.follow,
            follow_window: self.follow_window,
            legend: self.legend,
            legend_columns: self.legend_columns.clone(),
            overview: self.show_overview,
            numeric_precision: None,
            bars: false,
            xy: XyPreferences::default(),
            bindings: Vec::new(),
            binding_display: Vec::new(),
        }
    }

    pub(crate) fn restore_preferences(&mut self, preferences: &PlotPreferences) {
        self.reset_session();
        self.hidden.clear();
        self.manual_y.clear();
        self.lanes = preferences.lanes;
        self.follow = preferences.follow;
        self.follow_window = preferences.follow_window;
        self.legend = preferences.legend;
        self.legend_columns.clone_from(&preferences.legend_columns);
        self.show_overview = preferences.overview;
    }

    fn sync_generation(&mut self, generation: u64) {
        if self.data_generation.is_some_and(|old| old != generation) {
            self.cursor_t = None;
            self.measurement = None;
            self.pinned_t = None;
            self.pinned_event = None;
            self.inspection = None;
            self.link_status = None;
        }
        self.data_generation = Some(generation);
    }

    /// Moves a pinned cursor only when the exact raw event is retained.
    /// No nearest-time or foreign-clock approximation is allowed. Returns
    /// whether it was.
    ///
    /// With `by_time`, the time of the frame is enough if no sample comes from
    /// it.
    pub fn focus_frame(
        &mut self,
        hub: &SignalHub,
        event: &Observed<CanFrame>,
        by_time: bool,
    ) -> bool {
        hub.with_state(|state| {
            self.sync_generation(state.data_generation());
            let time = if self.selection.is_some() {
                state.time_for_selected_event(event, |key| self.includes(key))
            } else {
                state.time_for_event(event)
            };
            let exact = time.is_some();
            let time = time.or_else(|| state.time_of_frame(event).filter(|_| by_time));
            if let Some(time) = time {
                let view = self.resolve_view(data_extent(state, self));
                let span = view.1 - view.0;
                self.follow = false;
                self.view = Some((time - span / 2.0, time + span / 2.0));
                self.pinned_t = Some(time);
                self.pinned_event = exact.then_some(event.id);
                let (source, sequence) = (event.id.source.get(), event.id.sequence);
                self.link_status = Some(if exact {
                    format!("Linked raw source {source} / sequence {sequence}")
                } else {
                    format!("Time of raw source {source} / sequence {sequence}; no sample of it")
                });
            } else {
                self.pinned_t = None;
                self.pinned_event = None;
                self.link_status = Some(if by_time {
                    "The time of this frame is not known in this plot.".to_owned()
                } else {
                    "Exact decoded sample is not retained.".to_owned()
                });
            }
            time.is_some()
        })
    }

    #[cfg(test)]
    pub(crate) fn pinned_frame(&self) -> Option<RawEventId> {
        self.pinned_event
    }

    /// Takes an explicit Inspector request if its dataset is still current.
    pub fn take_inspection(&mut self, hub: &SignalHub) -> Option<(u64, RawEventId)> {
        let (generation, id) = self.inspection.take()?;
        hub.with_state(|state| (state.data_generation() == generation).then_some((generation, id)))
    }

    /// Reports whether the raw frame was available to the Inspector.
    pub fn report_link(&mut self, message: &str) {
        self.link_status = Some(message.to_owned());
    }

    /// Fits all retained data and stops following.
    pub fn fit(&mut self) {
        self.follow = false;
        self.view = None;
    }

    /// `B`: gives every signal its own band, scaled to its values, so no two
    /// traces overlap. The time range is unchanged.
    pub fn arrange_in_bands(&mut self) {
        self.lanes = LaneMode::Lanes;
        self.manual_y.clear();
    }

    /// `F`: scales every signal to the full plot height. The time range is
    /// unchanged.
    pub fn fit_signals(&mut self) {
        self.lanes = LaneMode::Overlay;
        self.manual_y.clear();
    }

    /// Handles the plain `B`, `F`, `+` and `-` keys for the plot under the pointer, or
    /// the one with keyboard focus. Any other focused widget, such as a text
    /// field, keeps its keys.
    fn handle_keys(&mut self, ui: &egui::Ui, body: Rect, plot: egui::Id, view: (f64, f64)) {
        let active = match ui.memory(|memory| memory.focused()) {
            Some(focused) => focused == plot,
            None => ui.rect_contains_pointer(body),
        };
        if !active {
            return;
        }
        let (bands, fit) = ui.input_mut(|input| {
            (
                input.consume_key(egui::Modifiers::NONE, egui::Key::B),
                input.consume_key(egui::Modifiers::NONE, egui::Key::F),
            )
        });
        if bands {
            self.arrange_in_bands();
        }
        if fit {
            self.fit_signals();
        }
        let steps = ui.input_mut(|input| {
            let mut count = |key| input.count_and_consume_key(egui::Modifiers::NONE, key) as f32;
            count(egui::Key::Plus) + count(egui::Key::Equals) - count(egui::Key::Minus)
        });
        if steps != 0.0 {
            self.zoom_time(view, 0.5, steps * KEY_ZOOM);
        }
        if bands || fit || steps != 0.0 {
            // This frame is already painted with the previous arrangement.
            ui.ctx().request_repaint();
        }
    }

    /// Visible time range for the given data extent.
    #[must_use]
    pub fn resolve_view(&self, data: Option<(f64, f64)>) -> (f64, f64) {
        let (min, max) = data.unwrap_or((0.0, 1.0));
        if self.follow {
            let end = max.max(min + self.follow_window);
            return (end - self.follow_window, end);
        }
        match self.view {
            Some(view) => view,
            None if max > min => (min, max),
            None => (min - 0.5, min + 0.5),
        }
    }
}

/// A decimated signal ready to draw.
#[derive(Debug)]
pub struct Trace {
    /// Palette slot.
    pub color: usize,
    /// Decimated valid points inside the view.
    pub points: Vec<Point>,
    /// Value range of the decimated points (equal to the true visible range).
    pub y: Option<(f64, f64)>,
}

impl Trace {
    fn new(color: usize, samples: &[Sample], view: (f64, f64), columns: usize) -> Self {
        let points = decimate(samples, view.0, view.1, columns);
        let y = points.iter().filter(|point| !is_gap(point)).fold(
            None,
            |acc: Option<(f64, f64)>, point| {
                Some(acc.map_or((point.v, point.v), |(lo, hi)| {
                    (lo.min(point.v), hi.max(point.v))
                }))
            },
        );
        Self { color, points, y }
    }
}

/// Legend line of one signal.
#[derive(Debug)]
pub struct LegendEntry {
    /// Signal identity.
    pub key: SignalKey,
    /// Bus the samples came from; `None` before the first sample.
    bus: Option<Bus>,
    /// Signal name, with its bus when the same signal arrives on several.
    label: String,
    /// Palette slot.
    pub color: usize,
    /// `Message.Signal [unit]`.
    pub title: String,
    /// Physical unit used on the independent vertical scale.
    pub unit: String,
    /// Value (and label) at the cursor, or the latest value.
    pub readout: String,
    sample: Option<(RawEventId, f64)>,
    /// Samples currently retained.
    pub samples: usize,
    /// Observations without a valid reading, including explicit gaps.
    pub invalid: u64,
    timestamp: Option<(EventTimestamp, f64)>,
    /// Samples evicted from the ring.
    pub evicted: u64,
    /// Latest value freshness.
    pub freshness: Freshness,
    /// How the shown value belongs to the cursor, `None` for the latest one.
    at_cursor: Option<AtCursor>,
}

/// A value is held from its sample to the next one.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AtCursor {
    /// Time from the sample to the cursor.
    age: f64,
    /// Time from the cursor to the next sample.
    next: Option<f64>,
    /// Another sample was due before the cursor.
    late: bool,
}

impl AtCursor {
    fn new(state: &StoreState, series: &Series, sample: &Sample, cursor: f64) -> Self {
        let samples = series.samples();
        let next = samples.partition_point(|sample| sample.t <= cursor);
        let age = cursor - sample.t;
        Self {
            age,
            next: samples.get(next).map(|sample| sample.t - cursor),
            late: age > state.update_deadline(&series.meta.key),
        }
    }

    fn text(self) -> String {
        let next = self.next.map_or_else(
            || "no later one yet".to_owned(),
            |next| format!("next one {} after it", time_text(next)),
        );
        format!(
            "Value of the last sample, {} before the cursor; {next}",
            time_text(self.age)
        )
    }
}

/// One plotted series: the same signal may arrive on several buses.
type SeriesId = (SignalKey, Option<Bus>);

impl LegendEntry {
    fn id(&self) -> SeriesId {
        (self.key.clone(), self.bus)
    }

    fn is(&self, id: &SeriesId) -> bool {
        self.key == id.0 && self.bus == id.1
    }
}

/// Everything the painter needs for one frame.
#[derive(Debug)]
pub struct Frame {
    /// One trace per selected signal, in selection order.
    pub traces: Vec<Trace>,
    /// One legend entry per selected signal.
    pub legend: Vec<LegendEntry>,
    /// Visible time range.
    pub view: (f64, f64),
    mixed_clock_domains: bool,
    measurements: Vec<RangeSummary>,
}

/// Formats a physical value compactly.
#[must_use]
pub fn format_value(value: f64) -> String {
    if !value.is_finite() {
        return "n/a".to_owned();
    }
    let magnitude = value.abs();
    if magnitude == 0.0 {
        "0".to_owned()
    } else if !(1e-4..1e7).contains(&magnitude) {
        format!("{value:.4e}")
    } else {
        let text = format!("{value:.4}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

/// Shared quality-aware readout for Graphics, Numeric and Signal Explorer.
/// Preserve exact integer and boolean values instead of rounding through f64.
pub(crate) fn reading_text(reading: MeasurementReading, precision: Option<usize>) -> String {
    match reading {
        MeasurementReading::Valid { physical, .. } => match physical {
            MeasurementScalar::Signed(value) => value.to_string(),
            MeasurementScalar::Unsigned(value) => value.to_string(),
            MeasurementScalar::Bool(value) => value.to_string(),
            _ => {
                let value = physical.as_f64();
                if !value.is_finite() {
                    "invalid".to_owned()
                } else {
                    precision.map_or_else(
                        || format_value(value),
                        |digits| format!("{value:.digits$}", digits = digits.min(9)),
                    )
                }
            }
        },
        MeasurementReading::Invalid | MeasurementReading::InvalidRaw(_) => "invalid".to_owned(),
        MeasurementReading::Stale => "stale".to_owned(),
        MeasurementReading::Unavailable => "unavailable".to_owned(),
        MeasurementReading::Gap => "gap".to_owned(),
    }
}

/// Render original clock facts separately from the projected timeline.
pub(crate) fn clock_text(timestamp: EventTimestamp) -> String {
    format!(
        "Clock {} · {} ticks × {}/{} ns · {} · {:?}",
        timestamp.domain.get(),
        timestamp.ticks,
        timestamp.resolution.numerator_ns(),
        timestamp.resolution.denominator(),
        timestamp.origin.display_text(),
        timestamp.quality
    )
}

/// Value and provider metadata shared by all native measurement readouts.
pub(crate) fn sample_text(
    series: &Series,
    sample: &Sample,
    unit: &str,
    precision: Option<usize>,
) -> String {
    let mut text = reading_text(sample.observation.reading, precision);
    if sample.valid() && sample.value().is_finite() {
        if !unit.is_empty() {
            text.push(' ');
            text.push_str(unit);
        }
        if let Some(label) = series.label_of(sample) {
            text.push_str(&format!(" ({label})"));
        }
    }
    text
}

/// Original finite samples in an inclusive measurement interval.
#[derive(Debug)]
struct RangeSamples {
    values: Vec<f64>,
    invalid: usize,
    outside_extent: bool,
    /// Values at the start and end of the range as given (cursors A and B).
    ends: [Option<f64>; 2],
}

#[derive(Debug)]
struct RangeSummary {
    statistics: Option<SampleStatistics>,
    invalid: usize,
    outside_extent: bool,
    /// Values at the start and end of the range as given (cursors A and B).
    ends: [Option<f64>; 2],
}

impl RangeSamples {
    fn summarize(self) -> RangeSummary {
        RangeSummary {
            statistics: summarize(&self.values).ok(),
            invalid: self.invalid,
            outside_extent: self.outside_extent,
            ends: self.ends,
        }
    }
}

/// Copies only samples inside the interval, never drawing neighbours or
/// interpolated values. Invalid samples are excluded and counted explicitly.
fn range_samples(samples: &VecDeque<Sample>, range: (f64, f64)) -> RangeSamples {
    let (lo, hi) = (range.0.min(range.1), range.0.max(range.1));
    let first = samples.partition_point(|sample| sample.t < lo);
    let last = samples.partition_point(|sample| sample.t <= hi);
    let mut values = Vec::with_capacity(last - first);
    let mut invalid = 0;
    for sample in samples.range(first..last) {
        if plottable(sample) {
            values.push(sample.value());
        } else {
            invalid += 1;
        }
    }
    let outside_extent = samples.front().is_none_or(|sample| lo < sample.t)
        || samples.back().is_none_or(|sample| hi > sample.t);
    RangeSamples {
        values,
        invalid,
        outside_extent,
        ends: [None; 2],
    }
}

/// Store data copied out under the lock, before decimation.
#[derive(Debug)]
pub struct Capture {
    view: (f64, f64),
    legend: Vec<LegendEntry>,
    windows: Vec<(usize, Vec<Sample>)>,
    measurements: Vec<RangeSamples>,
}

fn data_extent(state: &StoreState, plot: &PlotState) -> Option<(f64, f64)> {
    let extent = state
        .series()
        .iter()
        .filter(|series| plot.includes(&series.meta.key))
        .filter_map(Series::time_range)
        .fold(None, |acc: Option<(f64, f64)>, (lo, hi)| {
            Some(acc.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))))
        });
    match (extent, state.newest_time()) {
        (Some((lo, hi)), Some(newest)) => Some((lo, hi.max(newest))),
        (None, Some(newest)) => Some((0.0, newest)),
        (extent, None) => extent,
    }
}

/// Copies visible windows and optional measurement samples under the store lock.
/// Both are bounded by the retained ring capacity; reductions run afterwards.
#[must_use]
pub fn capture(state: &StoreState, plot: &PlotState, cursor: Option<f64>) -> Capture {
    let view = plot.resolve_view(data_extent(state, plot));
    let mut windows = Vec::new();
    let mut legend = Vec::new();
    let mut measurements = Vec::new();
    let statistics = plot.statistics_range(view);
    let xcp = state.xcp_catalog();
    for series in state
        .series()
        .iter()
        .filter(|series| plot.includes(&series.meta.key))
    {
        let samples = series.samples();
        if let Some(range) = statistics {
            let mut result = range_samples(samples, range);
            result.ends = [range.0, range.1].map(|t| {
                series
                    .sample_at(t)
                    .filter(|sample| plottable(sample))
                    .map(Sample::value)
            });
            measurements.push(result);
        }
        let first = samples.partition_point(|sample| sample.t < view.0);
        let last = samples.partition_point(|sample| sample.t <= view.1);
        let range = first.saturating_sub(1)..(last + 1).min(samples.len());
        let window = if plot.hidden.contains(&series.meta.key) {
            Vec::new()
        } else {
            samples.range(range).copied().collect()
        };
        windows.push((series.meta.color, window));
        let shown = match (plot.pinned_event, cursor) {
            (Some(id), Some(t)) => {
                let first = samples.partition_point(|sample| sample.t < t);
                let last = samples.partition_point(|sample| sample.t <= t);
                samples
                    .range(first..last)
                    .find(|sample| sample.event_id() == Some(id))
            }
            (None, Some(t)) => series.sample_at(t),
            (_, None) => series.latest(),
        };
        let physical_unit = xcp
            .iter()
            .find(|meta| meta.key == series.meta.key)
            .map_or(series.meta.unit.as_str(), |meta| meta.unit.as_str());
        let unit = if physical_unit.is_empty() {
            String::new()
        } else {
            format!(" [{physical_unit}]")
        };
        let bus = format!(
            " @{} · {}",
            series.bus.label(),
            series.meta.key.source_label()
        );
        let name = state.signal_name(&series.meta.key);
        legend.push(LegendEntry {
            key: series.meta.key.clone(),
            bus: Some(series.bus),
            label: name.clone(),
            color: series.meta.color,
            title: format!("{}.{}{}{}", series.meta.message_name, name, unit, bus),
            unit: physical_unit.to_owned(),
            readout: shown.map_or_else(
                || "no data".to_owned(),
                |sample| sample_text(series, sample, physical_unit, None),
            ),
            sample: shown.and_then(|sample| Some((sample.event_id()?, sample.t))),
            timestamp: shown.map(|sample| (sample.observation.timestamp, sample.t)),
            at_cursor: shown
                .zip(cursor.filter(|_| plot.pinned_event.is_none()))
                .map(|(sample, cursor)| AtCursor::new(state, series, sample, cursor)),
            samples: series.len(),
            invalid: series.invalid(),
            evicted: series.evicted(),
            freshness: state.freshness(series),
        });
    }
    for meta in state
        .selection()
        .iter()
        .filter(|meta| plot.includes(&meta.key))
    {
        if state
            .series()
            .iter()
            .any(|series| series.meta.key == meta.key)
        {
            continue;
        }
        windows.push((meta.color, Vec::new()));
        if statistics.is_some() {
            measurements.push(RangeSamples {
                values: Vec::new(),
                invalid: 0,
                outside_extent: true,
                ends: [None; 2],
            });
        }
        let name = state.signal_name(&meta.key);
        legend.push(LegendEntry {
            key: meta.key.clone(),
            bus: None,
            label: name.clone(),
            color: meta.color,
            title: format!(
                "{}.{} · {}",
                meta.message_name,
                name,
                meta.key.source_label()
            ),
            unit: meta.unit.clone(),
            readout: if state.object_available(&meta.key) {
                "no data".to_owned()
            } else {
                "unavailable".to_owned()
            },
            sample: None,
            timestamp: None,
            samples: 0,
            invalid: 0,
            evicted: 0,
            freshness: if state.object_available(&meta.key) {
                Freshness::NoData
            } else {
                Freshness::Unavailable
            },
            at_cursor: None,
        });
    }
    let place = |key: &SignalKey| {
        let own = plot.order.iter().position(|known| known == key);
        let any = state.selection().iter().position(|meta| meta.key == *key);
        (own.unwrap_or(usize::MAX), any)
    };
    let mut order: Vec<usize> = (0..legend.len()).collect();
    // Stable: series of one signal keep the order of their channels.
    order.sort_by_cached_key(|&index| place(&legend[index].key));
    let mut legend = arranged(legend, &order);
    let windows = arranged(windows, &order);
    let measurements = if measurements.len() == order.len() {
        arranged(measurements, &order)
    } else {
        measurements
    };
    for index in 0..legend.len() {
        let entry: &LegendEntry = &legend[index];
        let repeated = legend.iter().filter(|other| other.key == entry.key).count() > 1;
        if let Some(bus) = entry.bus.filter(|_| repeated) {
            legend[index].label = format!("{} @{}", entry.label, bus.label());
        }
    }
    Capture {
        view,
        legend,
        windows,
        measurements,
    }
}

/// `items` in the order of `order`, a permutation of their positions.
fn arranged<T>(items: Vec<T>, order: &[usize]) -> Vec<T> {
    let mut items: Vec<_> = items.into_iter().map(Some).collect();
    order
        .iter()
        .filter_map(|&index| items.get_mut(index)?.take())
        .collect()
}

impl Capture {
    /// Decimates the copied windows to `columns` pixel columns.
    #[must_use]
    pub fn into_frame(self, columns: usize) -> Frame {
        let view = self.view;
        let mut clocks = self.windows.iter().flat_map(|(_, samples)| {
            samples
                .iter()
                .map(|sample| sample.observation.timestamp.domain)
        });
        let mixed_clock_domains = clocks
            .next()
            .is_some_and(|first| clocks.any(|domain| domain != first));
        let traces = self
            .windows
            .into_iter()
            .map(|(color, samples)| Trace::new(color, &samples, view, columns))
            .collect();
        Frame {
            traces,
            legend: self.legend,
            view,
            mixed_clock_domains,
            measurements: self
                .measurements
                .into_iter()
                .map(RangeSamples::summarize)
                .collect(),
        }
    }
}

#[cfg(test)]
/// Builds the decimated traces and legend from the store.
///
/// `columns` is the plot width in pixels; `cursor` the hovered time, if any.
#[must_use]
pub fn build_frame(
    state: &StoreState,
    plot: &PlotState,
    columns: usize,
    cursor: Option<f64>,
) -> Frame {
    capture(state, plot, cursor).into_frame(columns)
}

/// Theme-aware signal colour; the hue is the same in both themes.
#[must_use]
pub fn palette(slot: usize, dark: bool) -> Color32 {
    crate::design_system::signal_style(
        slot,
        if dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        },
    )
    .color
}

/// Rounds `raw` up to 1, 2 or 5 times a power of ten.
#[must_use]
pub fn nice_step(raw: f64) -> f64 {
    if !(raw.is_finite() && raw > 0.0) {
        return 1.0;
    }
    let exponent = raw.log10().floor();
    let base = 10f64.powf(exponent);
    let fraction = raw / base;
    let nice = if fraction <= 1.0 {
        1.0
    } else if fraction <= 2.0 {
        2.0
    } else if fraction <= 5.0 {
        5.0
    } else {
        10.0
    };
    nice * base
}

impl PlotState {
    /// Draws the plot and returns signals the user removed via the legend.
    pub fn show(&mut self, ui: &mut egui::Ui, hub: &SignalHub) -> Vec<SignalKey> {
        design_system::native_scope(ui, |ui| self.show_native(ui, hub)).inner
    }

    fn show_native(&mut self, ui: &mut egui::Ui, hub: &SignalHub) -> Vec<SignalKey> {
        let mut removed = Vec::new();
        let mut measure_visible = false;
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            let window_id = ui.scope_id().with("plot-window-seconds");
            if self.offers_add && crate::signals::add_signal_button(ui) {
                self.add_requested = true;
            }
            ds::checkbox(ui, &mut self.follow, "Follow live").on_hover_text(
                "Keep the right edge at the newest data. Dragging the plot stops following.",
            );
            ui.separator();
            // Segmented pair: the two lane modes touch each other.
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if ds::toggle_button(ui, self.lanes == LaneMode::Overlay, "Overlay", true)
                    .on_hover_text("Independent signal scales; no shared physical Y axis. F: overlay all signals, each fitted to the full height")
                    .clicked()
                {
                    self.lanes = LaneMode::Overlay;
                }
                if ds::toggle_button(ui, self.lanes == LaneMode::Lanes, "Lanes", true)
                    .on_hover_text("One independent physical scale per signal and bus. B: arrange all signals in fitted lanes")
                    .clicked()
                {
                    self.lanes = LaneMode::Lanes;
                }
            });
            ui.separator();
            if ds::button(ui, ButtonKind::Quiet, "Fit all", true).clicked() {
                self.fit();
            }
            if ds::button(ui, ButtonKind::Quiet, "Fit Y axes", true).clicked() {
                self.manual_y.clear();
            }
            if ds::button(ui, ButtonKind::Quiet, "Reset view", true).clicked() {
                self.reset_view();
            }
            ds::form_menu(ui, "Legend", |ui| self.legend_settings(ui))
                .response
                .on_hover_text("Side and measurement columns of the legend");
            if ds::toggle_button(ui, self.show_overview, "Overview", true)
                .on_hover_text("Show all retained data below the plot")
                .clicked()
            {
                self.show_overview = !self.show_overview;
            }
            if ds::button(ui, ButtonKind::Secondary, "Measure visible range", true).clicked() {
                measure_visible = true;
            }
            if self.measurement.is_some()
                && ds::button(ui, ButtonKind::Quiet, "Clear measurement", true).clicked()
            {
                self.measurement = None;
            }
            if self.pinned_t.is_some()
                && ds::button(ui, ButtonKind::Quiet, "Clear pinned cursor", true).clicked()
            {
                self.pinned_t = None;
                self.pinned_event = None;
                self.link_status = None;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // The window width is measured below; show the previous frame's value.
                if let Some(window) = ui.data(|data| data.get_temp::<String>(window_id)) {
                    ui.monospace(window).on_hover_text(
                        "Visible time window\n\
                             Wheel or + / -: zoom time\n\
                             Wheel on the Y axis: zoom values, double-click: automatic\n\
                             Drag: pan · Shift+drag: zoom to area\n\
                             Click: pin cursor · Double-click: reset view",
                    );
                }
            });
        });
        let available = ui.available_width();
        let legend = legend_width(available, self.legend_width, self.columns().len());
        let width = (available - legend - SPLITTER_WIDTH - LEFT_MARGIN).max(1.0);
        if let Some((a, b)) = &mut self.measurement {
            ui.horizontal_wrapped(|ui| {
                ui.label("Cursor A");
                let previous = *a;
                ui.add(egui::DragValue::new(a).speed(0.01).suffix(" s"));
                if !a.is_finite() {
                    *a = previous;
                }
                ui.label("Cursor B");
                let previous = *b;
                ui.add(egui::DragValue::new(b).speed(0.01).suffix(" s"));
                if !b.is_finite() {
                    *b = previous;
                }
                ui.monospace(format!("Δt (B − A): {} s", format_value(*b - *a)));
                ui.weak("Drag A and B in the plot");
            });
        }
        let (captured, extent) = hub.with_state(|state| {
            self.sync_generation(state.data_generation());
            self.hidden
                .retain(|key| state.selection().iter().any(|meta| &meta.key == key));
            self.manual_y
                .retain(|key, _| state.selection().iter().any(|meta| &meta.key == key));
            if measure_visible {
                self.measurement = Some(self.resolve_view(data_extent(state, self)));
            }
            let extent = data_extent(state, self);
            let time = self.shown_time(self.resolve_view(extent));
            (capture(state, self, time), extent)
        });
        let frame = captured.into_frame(width as usize);
        let window_text = format!("Window: {} s", format_value(frame.view.1 - frame.view.0));
        ui.data_mut(|data| {
            data.insert_temp(ui.scope_id().with("plot-window-seconds"), window_text);
        });
        if let Some(message) = &self.link_status {
            ui.label(message);
        }
        if let Some(time) = self.pinned_t {
            ui.label(format!("Pinned cursor: {} s", format_value(time)));
            if self.pinned_event.is_some() {
                ui.weak("Readouts show only samples from the linked raw frame.");
            }
        }
        if frame.legend.is_empty() {
            show_empty_bindings(ui);
            return removed;
        }
        if frame.mixed_clock_domains {
            ui.weak("Multiple source clocks · displayed timeline is not proof of synchronization.");
        }
        let counters = hub.counters();
        if counters.queue_dropped_frames > 0
            || counters.queue_dropped_samples > 0
            || counters.provider_dropped_samples > 0
            || counters.clock_mismatch > 0
            || counters.out_of_order > 0
            || counters.untimed > 0
            || counters.series_limit > 0
        {
            ds::status(
                ui,
                StatusKind::Warning,
                "Signal data is incomplete; see Signals counters.",
            );
        }
        let size = egui::vec2(
            ui.available_width().max(1.0),
            ui.available_height().max(1.0),
        );
        let (body, _) = ui.allocate_exact_size(size, Sense::hover());
        let columns = self.columns().len();
        let mut layout = body_layout(body, self.legend, self.legend_width, columns);
        let splitter = ui
            .interact(
                layout.splitter,
                ui.scope_id().with("plot-legend-splitter"),
                Sense::drag(),
            )
            .on_hover_and_drag_cursor(egui::CursorIcon::ResizeHorizontal);
        if let Some(pointer) = splitter
            .interact_pointer_pos()
            .filter(|_| splitter.dragged())
        {
            let wanted = match self.legend {
                LegendSide::Left => pointer.x - body.left(),
                LegendSide::Right => body.right() - pointer.x,
            };
            let wanted = wanted - SPLITTER_WIDTH / 2.0 - columns_width(columns);
            self.legend_width = (legend_width(body.width(), wanted, columns)
                - columns_width(columns))
            .max(MIN_LEGEND_WIDTH);
            layout = body_layout(body, self.legend, self.legend_width, columns);
        }
        let tokens = design_system::theme_for(ui.visuals());
        ui.painter().vline(
            layout.splitter.center().x,
            body.y_range(),
            if splitter.hovered() || splitter.dragged() {
                Stroke::new(2.0, ui.visuals().selection.stroke.color)
            } else {
                Stroke::new(1.0, tokens.outline_variant)
            },
        );
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt("plot-legend-column")
                .max_rect(layout.legend)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(layout.legend));
                self.show_legend(ui, &frame, &mut removed);
            },
        );
        let mut outer = layout.plot;
        let overview = extent
            .filter(|(lo, hi)| {
                self.show_overview && hi > lo && outer.height() >= MIN_HEIGHT_WITH_OVERVIEW
            })
            .map(|extent| {
                let top = outer.bottom() - OVERVIEW_HEIGHT;
                let strip = Rect::from_min_max(Pos2::new(outer.left(), top), outer.max);
                outer.max.y = top - OVERVIEW_GAP;
                (extent, strip)
            });
        let response = ui.interact(
            outer,
            ui.scope_id().with("plot-area"),
            Sense::click_and_drag(),
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Canvas,
                true,
                "Signal plot. B: arrange signals in lanes. F: fit all signals. Plus and minus: zoom time.",
            )
        });
        self.handle_keys(ui, body, response.id, frame.view);
        let plot = Rect::from_min_max(
            Pos2::new(
                outer.left() + LEFT_MARGIN.min(outer.width() * 0.35),
                outer.top() + 2.0,
            ),
            Pos2::new(outer.right() - 4.0, outer.bottom() - BOTTOM_MARGIN),
        );
        if !plot.is_positive() {
            return removed;
        }
        self.interact(ui, &response, plot, &frame);
        if let Some((extent, strip)) = overview {
            let strip = Rect::from_x_y_ranges(plot.x_range(), strip.y_range());
            self.overview_strip(ui, hub, &frame, extent, strip);
        }
        if let Some(pos) = response
            .interact_pointer_pos()
            .filter(|pos| response.clicked() && plot.contains(*pos))
        {
            if let Some(id) = self.signal_at(&frame, plot, pos) {
                self.active = Some(id);
            }
        }
        paint(ui, plot, outer, &frame, self, self.shown_time(frame.view));
        if let Some(PlotDrag::Area(start)) = &self.drag {
            if let Some(pos) = response.interact_pointer_pos() {
                let area = Rect::from_two_pos(*start, pos).intersect(plot);
                let color = ui.visuals().selection.stroke.color;
                ui.painter().rect(
                    area,
                    0.0,
                    color.gamma_multiply(0.2),
                    Stroke::new(1.0, color),
                    egui::StrokeKind::Inside,
                );
            }
        }
        if let Some((a, b)) = self.measurement {
            let painter = ui.painter_at(plot);
            let span = frame.view.1 - frame.view.0;
            for (label, time, offset, align) in [
                ("A", a, 4.0, Align2::LEFT_BOTTOM),
                ("B", b, -4.0, Align2::RIGHT_BOTTOM),
            ] {
                if (frame.view.0..=frame.view.1).contains(&time) {
                    let x = plot.left() + ((time - frame.view.0) / span) as f32 * plot.width();
                    painter.line_segment(
                        [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
                        Stroke::new(2.0, ui.visuals().selection.stroke.color),
                    );
                    painter.text(
                        Pos2::new(x + offset, plot.bottom() - 3.0),
                        align,
                        label,
                        FontId::monospace(12.0),
                        ui.visuals().text_color(),
                    );
                }
            }
        }
        removed
    }

    /// One line per signal: colour key, name, value at the cursor and menu.
    fn show_legend(&mut self, ui: &mut egui::Ui, frame: &Frame, removed: &mut Vec<SignalKey>) {
        // A frame captured before a toolbar change may lack the statistics.
        let columns = if frame.measurements.is_empty() {
            Vec::new()
        } else {
            self.columns()
        };
        egui::ScrollArea::new([!columns.is_empty(), true])
            .id_salt("plot-legend")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                if !columns.is_empty() {
                    let needed = LEGEND_FIXED_WIDTH + columns_width(columns.len());
                    ui.set_width(ui.available_width().max(needed));
                    self.show_legend_header(ui, &columns);
                }
                let active = self.active_index(&frame.legend);
                for (index, (entry, trace)) in frame.legend.iter().zip(&frame.traces).enumerate() {
                    let row = LegendRow {
                        entry,
                        trace,
                        active: active == Some(index),
                        columns: &columns,
                        result: frame.measurements.get(index),
                    };
                    ui.push_id((&entry.key, index), |ui| {
                        self.show_legend_entry(ui, &row, removed);
                    });
                }
            });
    }

    fn show_legend_header(&self, ui: &mut egui::Ui, columns: &[LegendColumn]) {
        let (title, range) = if self.measurement.is_some() {
            ("A … B", "between cursors A and B")
        } else {
            ("Visible range", "in the visible time range")
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = LEGEND_COLUMN_GAP;
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                legend_cell(ui, LEGEND_ACTIONS_WIDTH, |_| {});
                for column in columns.iter().rev() {
                    legend_cell(ui, LEGEND_COLUMN_WIDTH, |ui| {
                        ui.weak(column.title()).on_hover_text(format!(
                            "{} {range}, from retained samples",
                            column.description()
                        ));
                    });
                }
                legend_cell(ui, LEGEND_COLUMN_WIDTH, |ui| {
                    ui.weak("Value").on_hover_text(
                        "At the pointer in any plot or at the pinned cursor, otherwise the latest",
                    );
                });
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(title).weak()).truncate())
                        .on_hover_text(format!("Statistics {range}"));
                });
            });
        });
    }

    fn legend_settings(&mut self, ui: &mut egui::Ui) {
        ds::radio(ui, &mut self.legend, LegendSide::Left, "Left of the plot");
        ds::radio(ui, &mut self.legend, LegendSide::Right, "Right of the plot");
        ui.separator();
        ui.strong("Columns")
            .on_hover_text("Between cursors A and B while measuring, otherwise the visible range");
        for column in LegendColumn::ALL {
            let mut shown = self.legend_columns.contains(&column);
            let label = format!("{} · {}", column.title(), column.description());
            if ds::checkbox(ui, &mut shown, &label).changed() {
                self.legend_columns.retain(|other| *other != column);
                if shown {
                    self.legend_columns.push(column);
                }
            }
        }
    }

    fn show_legend_entry(
        &mut self,
        ui: &mut egui::Ui,
        row: &LegendRow<'_>,
        removed: &mut Vec<SignalKey>,
    ) {
        let LegendRow {
            entry,
            trace,
            active,
            columns,
            result,
        } = *row;
        let color = palette(entry.color, ui.visuals().dark_mode);
        let name = entry.label.as_str();
        let mut visible = !self.hidden.contains(&entry.key);
        let range = self.y_range(entry, trace);
        let manual = self.manual_y.contains_key(&entry.key);
        let details = |ui: &mut egui::Ui| {
            ui.label(&entry.title);
            ui.monospace(&entry.readout);
            if let Some((lo, hi)) = range {
                ui.label(format!(
                    "Y: {} … {} {}{}",
                    format_value(lo),
                    format_value(hi),
                    entry.unit,
                    if manual { " (manual)" } else { "" }
                ));
            }
            ui.weak(format!("{} samples retained", entry.samples));
            if let Some((timestamp, time)) = entry.timestamp {
                ui.weak(format!("Sample {} s", format_value(time)));
                ui.weak(clock_text(timestamp));
            }
            if let Some(at) = entry.at_cursor {
                ui.weak(at.text());
            }
            if entry.evicted > 0 {
                ui.weak(format!("{} older samples evicted", entry.evicted));
            }
            if let Some(result) = result.filter(|_| !columns.is_empty()) {
                if result.invalid > 0 {
                    ui.weak(format!(
                        "Statistics: {} non-plottable samples excluded",
                        result.invalid
                    ));
                }
                if result.outside_extent {
                    ui.weak("Statistics: range extends beyond retained samples");
                }
            }
        };
        let warning = legend_warning(entry, self.measuring);
        if active {
            let row = Rect::from_min_size(
                ui.available_rect_before_wrap().min,
                egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
            );
            let fill = design_system::theme_for(ui.visuals()).surface_container_highest;
            ui.painter().rect_filled(row, 3.0, fill);
        }
        // Everything stays on one line; long texts are cut and shown on hover.
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = LEGEND_COLUMN_GAP;
            if color_key(ui, color, visible, name).clicked() {
                visible = !visible;
                if visible {
                    self.hidden.remove(&entry.key);
                } else {
                    self.hidden.insert(entry.key.clone());
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let menu_name = format!("Y scale and actions for {name}");
                let mut actions = |ui: &mut egui::Ui| {
                    let menu = ds::form_menu(ui, egui::RichText::new("…").small(), |ui| {
                        self.legend_menu(ui, entry, trace, removed);
                    });
                    menu.response.clone().accessible_name(menu_name.clone());
                    menu.response.on_hover_text(menu_name.as_str());
                    if let Some(warning) = &warning {
                        warning_icon(ui, warning);
                    }
                };
                if columns.is_empty() {
                    actions(ui);
                } else {
                    // Fixed cells keep the numbers of all rows aligned.
                    legend_cell(ui, LEGEND_ACTIONS_WIDTH, actions);
                }
                let number = |ui: &mut egui::Ui, text: &str| {
                    let text = egui::RichText::new(text).monospace();
                    ui.add(egui::Label::new(text).truncate())
                };
                if let Some(result) = result.filter(|_| visible) {
                    for column in columns.iter().rev() {
                        legend_cell(ui, LEGEND_COLUMN_WIDTH, |ui| {
                            let text = column.text(result);
                            number(ui, &text).on_hover_text(format!(
                                "{}: {text} {}",
                                column.description(),
                                entry.unit
                            ));
                        });
                    }
                }
                if visible {
                    // The value yields to the name when the legend is narrow.
                    let width = if columns.is_empty() {
                        ui.available_width() * 0.6
                    } else {
                        LEGEND_COLUMN_WIDTH
                    };
                    // The widest value so far keeps its room, so that the name
                    // does not change with the number of digits.
                    let widest_id = ui.scope_id().with(("widest-value", &entry.key));
                    let font = egui::TextStyle::Monospace.resolve(ui.style());
                    let widest = ui
                        .painter()
                        .layout_no_wrap(entry.readout.clone(), font, Color32::PLACEHOLDER)
                        .size()
                        .x
                        .max(ui.data(|data| data.get_temp(widest_id)).unwrap_or(0.0))
                        .min(width);
                    // Not for texts like "no data", which numbers replace.
                    if entry.freshness == Freshness::Fresh {
                        ui.data_mut(|data| data.insert_temp(widest_id, widest));
                    }
                    let value = |ui: &mut egui::Ui| {
                        ui.set_min_width(widest);
                        number(ui, &entry.readout).on_hover_ui(details);
                    };
                    if columns.is_empty() {
                        ui.allocate_ui_with_layout(
                            egui::vec2(width, ui.available_height()),
                            egui::Layout::right_to_left(egui::Align::Center),
                            value,
                        );
                    } else {
                        legend_cell(ui, width, value);
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    // A cut path keeps its telling end: `speed` of `engine.speed`.
                    let font = egui::TextStyle::Body.resolve(ui.style());
                    let full = ui
                        .painter()
                        .layout_no_wrap(name.to_owned(), font, Color32::PLACEHOLDER)
                        .size()
                        .x;
                    let shown = if full > ui.available_width() {
                        telling_end(name)
                    } else {
                        name
                    };
                    let mut text = egui::RichText::new(shown);
                    if !visible {
                        text = text.weak();
                    } else if active {
                        text = text.strong();
                    }
                    let label = egui::Label::new(text)
                        .truncate()
                        .selectable(false)
                        .sense(Sense::click_and_drag());
                    let response = ui.add(label);
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::Role::RadioButton,
                            true,
                            active,
                            format!("Y axis for {name}"),
                        )
                    });
                    let marker =
                        crate::design_system::signal_style_for(entry.color, ui.visuals()).marker;
                    // Without room the marker is left out, never drawn over the value.
                    if !marker.label().is_empty() && ui.available_width() > 24.0 {
                        ui.add(
                            egui::Label::new(egui::RichText::new(marker.label()).weak()).truncate(),
                        );
                    }
                    if response.has_focus() {
                        let stroke = ui.visuals().selection.stroke;
                        ui.painter().rect_stroke(
                            response.rect.expand(1.0),
                            2.0,
                            stroke,
                            egui::StrokeKind::Outside,
                        );
                    }
                    if response.drag_started() {
                        self.dragged = Some(entry.key.clone());
                    }
                    let hover = |ui: &mut egui::Ui| {
                        details(ui);
                        if self.offers_add {
                            ui.weak(
                                "Drag to another plot or value display to move; hold Ctrl to copy",
                            );
                        }
                    };
                    if response.on_hover_ui(hover).clicked() {
                        self.active = Some(entry.id());
                    }
                });
            });
        });
    }

    fn legend_menu(
        &mut self,
        ui: &mut egui::Ui,
        entry: &LegendEntry,
        trace: &Trace,
        removed: &mut Vec<SignalKey>,
    ) {
        ui.strong("Y scale");
        let mut auto = !self.manual_y.contains_key(&entry.key);
        ds::checkbox(ui, &mut auto, "Automatic");
        if auto {
            self.manual_y.remove(&entry.key);
        } else {
            let previous = self.y_range(entry, trace).unwrap_or((0.0, 1.0));
            let (mut lo, mut hi) = previous;
            ds::numeric_field(ui, "Minimum", egui::DragValue::new(&mut lo));
            ds::numeric_field(ui, "Maximum", egui::DragValue::new(&mut hi));
            if valid_y_range(lo, hi) {
                self.manual_y.insert(entry.key.clone(), (lo, hi));
            } else {
                self.manual_y.insert(entry.key.clone(), previous);
                ds::status(ui, StatusKind::Error, "Minimum must be below maximum");
            }
            ui.weak(&entry.unit);
        }
        ui.separator();
        if let Some((key, ecu)) = entry.key.as_xcp().and_then(|key| Some((key, key.ecu()?))) {
            if ds::button(ui, ButtonKind::Quiet, "Unit, conversion, texts…", true).clicked() {
                crate::project_pages::conversion_dialog::open(ecu.as_str(), key.name(), None);
                ui.close();
            }
            project_pages::measurement_lists::add_menu(ui, ecu.as_str(), key.symbol());
        }
        if let Some((id, _)) = entry.sample {
            if ds::button(ui, ButtonKind::Quiet, "Inspect sample", true).clicked() {
                self.inspection = self.data_generation.map(|generation| (generation, id));
                ui.close();
            }
        }
        if ds::button(ui, ButtonKind::Quiet, "Remove", true).clicked() {
            self.hidden.remove(&entry.key);
            self.manual_y.remove(&entry.key);
            removed.push(entry.key.clone());
            ui.close();
        }
    }

    /// Signal under a click: the lane's signal, or in overlay mode the nearest
    /// trace within [`TRACE_HIT_DISTANCE`].
    fn signal_at(&self, frame: &Frame, plot: Rect, pos: Pos2) -> Option<SeriesId> {
        let shown: Vec<_> = frame
            .traces
            .iter()
            .zip(&frame.legend)
            .filter(|(_, entry)| !self.hidden.contains(&entry.key))
            .collect();
        if self.lanes == LaneMode::Lanes {
            let index = (0..shown.len())
                .find(|index| signal_area(plot, self.lanes, *index, shown.len()).contains(pos))?;
            return Some(shown[index].1.id());
        }
        let inner = value_area(plot);
        let (t0, t1) = frame.view;
        let mut best: Option<(f32, &LegendEntry)> = None;
        for (trace, entry) in shown {
            let Some((lo, hi)) = self.y_range(entry, trace) else {
                continue;
            };
            let place = |point: &Point| {
                Pos2::new(
                    plot.left() + ((point.t - t0) / (t1 - t0)) as f32 * plot.width(),
                    inner.bottom() - axis_fraction(point.v, lo, hi) * inner.height(),
                )
            };
            for segment in trace.points.split(is_gap) {
                // A lone sample is its own, zero-length line.
                let last = segment.len().saturating_sub(1);
                for (index, point) in segment.iter().enumerate() {
                    if index == last && index > 0 {
                        break;
                    }
                    let next = &segment[(index + 1).min(last)];
                    let distance = segment_distance(place(point), place(next), pos);
                    if distance <= TRACE_HIT_DISTANCE && best.is_none_or(|(d, _)| distance < d) {
                        best = Some((distance, entry));
                    }
                }
            }
        }
        best.map(|(_, entry)| entry.id())
    }

    /// Legend columns to show now. Measuring without a chosen column shows the
    /// basic statistics; cursor columns need the measurement cursors.
    fn columns(&self) -> Vec<LegendColumn> {
        let measuring = self.measurement.is_some();
        if measuring && self.legend_columns.is_empty() {
            return LegendColumn::MEASURING.to_vec();
        }
        LegendColumn::ALL
            .into_iter()
            .filter(|column| self.legend_columns.contains(column))
            .filter(|column| measuring || !column.needs_cursors())
            .collect()
    }

    /// Range of the statistics: between the cursors, otherwise the visible
    /// range if a column shows it.
    fn statistics_range(&self, view: (f64, f64)) -> Option<(f64, f64)> {
        self.measurement
            .or_else(|| (!self.columns().is_empty()).then_some(view))
    }

    /// Index of the signal whose scale labels the Y axis: the selected one, or
    /// the first shown signal while none is selected or it is hidden.
    fn active_index(&self, legend: &[LegendEntry]) -> Option<usize> {
        let shown = |entry: &LegendEntry| !self.hidden.contains(&entry.key);
        let find = |matches: &dyn Fn(&LegendEntry, &SeriesId) -> bool| {
            let id = self.active.as_ref()?;
            legend
                .iter()
                .position(|entry| shown(entry) && matches(entry, id))
        };
        find(&LegendEntry::is)
            // The bus becomes known only with the first sample.
            .or_else(|| find(&|entry, id| entry.key == id.0))
            .or_else(|| legend.iter().position(shown))
    }

    /// Manual range of a signal, otherwise the range of its visible samples.
    fn y_range(&self, entry: &LegendEntry, trace: &Trace) -> Option<(f64, f64)> {
        self.manual_y
            .get(&entry.key)
            .copied()
            .or_else(|| trace.y.and_then(padded_y_range))
    }

    /// Zooms the time range; while following, the right edge stays live.
    fn zoom_time(&mut self, view: (f64, f64), anchor: f64, scroll: f32) {
        if self.follow {
            self.follow_window = zoom_follow_window(self.follow_window, scroll);
        } else {
            self.view = Some(zoom(view, anchor, scroll));
        }
    }

    /// Indices of the shown signals in drawing order.
    fn shown(&self, frame: &Frame) -> Vec<usize> {
        (0..frame.legend.len())
            .filter(|index| !self.hidden.contains(&frame.legend[*index].key))
            .collect()
    }

    /// Signal whose Y axis is at height `y`, with its area and value range.
    fn axis_at(&self, frame: &Frame, plot: Rect, y: f32) -> Option<(SignalKey, Rect, (f64, f64))> {
        let shown = self.shown(frame);
        let (index, area) = match self.lanes {
            LaneMode::Overlay => (self.active_index(&frame.legend)?, plot),
            LaneMode::Lanes => shown.iter().enumerate().find_map(|(lane, index)| {
                let area = signal_area(plot, self.lanes, lane, shown.len());
                area.y_range().contains(y).then_some((*index, area))
            })?,
        };
        let entry = &frame.legend[index];
        let range = self.y_range(entry, &frame.traces[index])?;
        Some((entry.key.clone(), value_area(area), range))
    }

    /// Measurement cursor within reach of `pos`.
    fn cursor_at(&self, view: (f64, f64), plot: Rect, pos: Pos2) -> Option<PlotDrag> {
        let (a, b) = self.measurement?;
        let distance = |t: f64| (time_to_x(t, view, plot) - pos.x).abs();
        let (drag, reach) = if distance(a) < distance(b) {
            (PlotDrag::CursorA, distance(a))
        } else {
            (PlotDrag::CursorB, distance(b))
        };
        (plot.contains(pos) && reach <= GRAB_DISTANCE).then_some(drag)
    }

    fn interact(&mut self, ui: &egui::Ui, response: &egui::Response, plot: Rect, frame: &Frame) {
        let view = frame.view;
        let on_axis = |pos: &Pos2| pos.x < plot.left() && plot.y_range().contains(pos.y);
        if response.double_clicked() {
            match response.interact_pointer_pos().filter(on_axis) {
                Some(pos) => {
                    if let Some((key, ..)) = self.axis_at(frame, plot, pos.y) {
                        self.manual_y.remove(&key);
                    }
                }
                None => self.reset_view(),
            }
            return;
        }
        let pointer = response.hover_pos();
        let hover = pointer.filter(|pos| plot.contains(*pos));
        self.cursor_t = hover.map(|pos| x_to_time(pos.x, view, plot));
        if response.clicked() && self.cursor_t.is_some() {
            self.pinned_t = self.cursor_t;
            self.pinned_event = None;
            self.link_status = None;
        }
        let scroll = ui.input(|input| input.smooth_scroll_delta.y);
        if scroll != 0.0 {
            if let Some(pos) = pointer.filter(on_axis) {
                if let Some((key, area, range)) = self.axis_at(frame, plot, pos.y) {
                    let anchor = f64::from((area.bottom() - pos.y) / area.height().max(1.0));
                    if let Some(range) = zoom_values(range, anchor, scroll) {
                        self.manual_y.insert(key, range);
                    }
                }
            } else if let Some(pos) = hover {
                let anchor = f64::from((pos.x - plot.left()) / plot.width().max(1.0));
                self.zoom_time(view, anchor, scroll);
            }
        }
        if response.drag_started() {
            let (origin, shift) =
                ui.input(|input| (input.pointer.press_origin(), input.modifiers.shift));
            self.drag = origin.map(|origin| {
                if on_axis(&origin) {
                    self.axis_at(frame, plot, origin.y)
                        .map_or(PlotDrag::Time, |(key, ..)| PlotDrag::Values(key))
                } else if shift {
                    PlotDrag::Area(plot.clamp(origin))
                } else {
                    self.cursor_at(view, plot, origin).unwrap_or(PlotDrag::Time)
                }
            });
        }
        if matches!(self.drag, Some(PlotDrag::CursorA | PlotDrag::CursorB))
            || pointer.is_some_and(|pos| self.cursor_at(view, plot, pos).is_some())
        {
            ui.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        } else if pointer.is_some_and(|pos| on_axis(&pos)) {
            ui.set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        let position = response.interact_pointer_pos();
        if response.dragged() {
            let delta = response.drag_delta();
            match (self.drag.clone(), position) {
                (Some(PlotDrag::Time), _) if delta.x != 0.0 => {
                    self.follow = false;
                    let fraction = -f64::from(delta.x / plot.width().max(1.0));
                    self.view = Some(pan(self.view.unwrap_or(view), fraction));
                }
                (Some(PlotDrag::Values(key)), _) if delta.y != 0.0 => {
                    let range = frame
                        .legend
                        .iter()
                        .zip(&frame.traces)
                        .find(|(entry, _)| entry.key == key)
                        .and_then(|(entry, trace)| self.y_range(entry, trace));
                    let lanes = match self.lanes {
                        LaneMode::Overlay => 1,
                        LaneMode::Lanes => self.shown(frame).len(),
                    };
                    let height = value_area(signal_area(plot, self.lanes, 0, lanes)).height();
                    if let Some((lo, hi)) = range {
                        let (lo, hi) = pan((lo, hi), f64::from(delta.y / height.max(1.0)));
                        if valid_y_range(lo, hi) {
                            self.manual_y.insert(key, (lo, hi));
                        }
                    }
                }
                (Some(drag @ (PlotDrag::CursorA | PlotDrag::CursorB)), Some(pos)) => {
                    let t = x_to_time(pos.x.clamp(plot.left(), plot.right()), view, plot);
                    if let Some((a, b)) = &mut self.measurement {
                        *(if drag == PlotDrag::CursorA { a } else { b }) = t;
                    }
                }
                _ => {}
            }
        }
        if response.drag_stopped() {
            if let (Some(PlotDrag::Area(start)), Some(end)) = (self.drag.take(), position) {
                self.zoom_to_area(frame, plot, start, plot.clamp(end));
            }
            self.drag = None;
        }
    }

    /// Shows only the selected area: its time range and, unless the selection
    /// is flat, its value range for every signal it covers.
    fn zoom_to_area(&mut self, frame: &Frame, plot: Rect, start: Pos2, end: Pos2) {
        let area = Rect::from_two_pos(start, end);
        if area.height() >= TRACE_HIT_DISTANCE {
            let shown = self.shown(frame);
            for (lane, index) in shown.iter().enumerate() {
                let lane = signal_area(plot, self.lanes, lane, shown.len());
                if !lane.contains(start) {
                    continue;
                }
                let entry = &frame.legend[*index];
                let Some((lo, hi)) = self.y_range(entry, &frame.traces[*index]) else {
                    continue;
                };
                let inner = value_area(lane);
                let value = |y: f32| {
                    let y = y.clamp(lane.top(), lane.bottom());
                    lo + (hi - lo) * f64::from((inner.bottom() - y) / inner.height().max(1.0))
                };
                let range = (value(area.bottom()), value(area.top()));
                if valid_y_range(range.0, range.1) {
                    self.manual_y.insert(entry.key.clone(), range);
                }
            }
        }
        if area.width() >= TRACE_HIT_DISTANCE {
            let from = x_to_time(area.left(), frame.view, plot);
            let to = x_to_time(area.right(), frame.view, plot);
            self.follow = false;
            self.view = Some((from, to.max(from + MIN_SPAN_S)));
        }
    }

    /// Rebuilds the overview when its data changed and it is old enough. The
    /// store is locked for one series at a time, and slow rebuilds run less
    /// often, so the strip never takes a large share of the frame time.
    fn refresh_overview(
        &mut self,
        ctx: &egui::Context,
        hub: &SignalHub,
        frame: &Frame,
        extent: (f64, f64),
        columns: usize,
    ) {
        let series: Vec<_> = self
            .shown(frame)
            .into_iter()
            .map(|index| frame.legend[index].id())
            .collect();
        if let Some(old) = &self.overview {
            let same = old.generation == self.data_generation
                && old.columns == columns
                && old.series == series;
            if same && old.extent == extent {
                return;
            }
            let wait = OVERVIEW_INTERVAL.max(old.cost * 20);
            if let Some(rest) = wait.checked_sub(old.built.elapsed()).filter(|_| same) {
                ctx.request_repaint_after(rest);
                return;
            }
        }
        let started = Instant::now();
        let traces = series
            .iter()
            .map(|(key, bus)| {
                let (color, samples) = hub
                    .with_state(|state| {
                        let series = state
                            .series()
                            .iter()
                            .find(|series| &series.meta.key == key && Some(series.bus) == *bus)?;
                        let samples: Vec<_> = series.samples().iter().copied().collect();
                        Some((series.meta.color, samples))
                    })
                    .unwrap_or_default();
                Trace::new(color, &samples, extent, columns)
            })
            .collect();
        self.overview = Some(Overview {
            generation: self.data_generation,
            columns,
            extent,
            series,
            traces,
            built: Instant::now(),
            cost: started.elapsed(),
        });
    }

    /// Strip with all retained data. The highlighted window is the visible
    /// time range and can be moved, resized or placed by a click.
    fn overview_strip(
        &mut self,
        ui: &egui::Ui,
        hub: &SignalHub,
        frame: &Frame,
        extent: (f64, f64),
        strip: Rect,
    ) {
        self.refresh_overview(ui.ctx(), hub, frame, extent, strip.width() as usize);
        let response = ui.interact(
            strip,
            ui.scope_id().with("plot-overview"),
            Sense::click_and_drag(),
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Canvas,
                true,
                "Overview of all retained data. Drag the window to move the plot.",
            )
        });
        let edges = [frame.view.0, frame.view.1]
            .map(|t| time_to_x(t, extent, strip).clamp(strip.left(), strip.right()));
        let grab_at = |x: f32| {
            let [start, end] = edges.map(|edge| (edge - x).abs());
            if start.min(end) <= GRAB_DISTANCE {
                if start < end {
                    Grab::Start
                } else {
                    Grab::End
                }
            } else if (edges[0]..=edges[1]).contains(&x) {
                Grab::Window(x_to_time(x, extent, strip) - frame.view.0)
            } else {
                Grab::Window((frame.view.1 - frame.view.0) / 2.0)
            }
        };
        if response.double_clicked() {
            self.fit();
        } else if response.drag_started() {
            let origin = ui.input(|input| input.pointer.press_origin());
            self.overview_grab = origin.map(|origin| grab_at(origin.x));
        }
        let held = if response.clicked() && !response.double_clicked() {
            Some(Grab::Window((frame.view.1 - frame.view.0) / 2.0))
        } else {
            self.overview_grab.filter(|_| response.dragged())
        };
        if let (Some(grab), Some(pos)) = (held, response.interact_pointer_pos()) {
            let t = x_to_time(pos.x.clamp(strip.left(), strip.right()), extent, strip);
            self.follow = false;
            self.view = Some(grab.apply(frame.view, extent, t));
        }
        if let Some(pos) = response.hover_pos() {
            let icon = match self.overview_grab.unwrap_or_else(|| grab_at(pos.x)) {
                Grab::Start | Grab::End => egui::CursorIcon::ResizeHorizontal,
                Grab::Window(_) => egui::CursorIcon::Grab,
            };
            ui.set_cursor_icon(icon);
            let scroll = ui.input(|input| input.smooth_scroll_delta.y);
            if scroll != 0.0 {
                self.zoom_time(frame.view, 0.5, scroll);
            }
        }
        if response.drag_stopped() {
            self.overview_grab = None;
        }

        let tokens = design_system::theme_for(ui.visuals());
        let painter = ui.painter_at(strip);
        painter.rect_filled(strip, 0.0, tokens.surface_container_lowest);
        let inner = strip.shrink2(egui::vec2(0.0, 3.0));
        for trace in self.overview.iter().flat_map(|overview| &overview.traces) {
            let Some((lo, hi)) = trace.y.and_then(padded_y_range) else {
                continue;
            };
            let color = palette(trace.color, ui.visuals().dark_mode);
            for segment in trace.points.split(is_gap) {
                let place = |point: &Point| {
                    Pos2::new(
                        time_to_x(point.t, extent, strip),
                        inner.bottom() - axis_fraction(point.v, lo, hi) * inner.height(),
                    )
                };
                match segment {
                    [] => {}
                    [point] => {
                        painter.circle_filled(place(point), 1.5, color);
                    }
                    points => {
                        let points = points.iter().map(place).collect();
                        painter.add(Shape::line(points, Stroke::new(1.0, color)));
                    }
                }
            }
        }
        let shade = tokens.surface.gamma_multiply(0.7);
        let [start, end] = edges;
        for range in [strip.left()..=start, end..=strip.right()] {
            painter.rect_filled(Rect::from_x_y_ranges(range, strip.y_range()), 0.0, shade);
        }
        let window = Rect::from_x_y_ranges(start..=end.max(start + 2.0), strip.y_range());
        let accent = ui.visuals().selection.stroke.color;
        painter.rect_stroke(
            window,
            0.0,
            Stroke::new(1.5, accent),
            egui::StrokeKind::Inside,
        );
        for t in self.measurement.iter().flat_map(|(a, b)| [*a, *b]) {
            painter.vline(
                time_to_x(t, extent, strip),
                strip.y_range(),
                Stroke::new(1.0, ui.visuals().text_color()),
            );
        }
    }
}

/// Horizontal position of time `t` when `view` spans `area`.
fn time_to_x(t: f64, view: (f64, f64), area: Rect) -> f32 {
    area.left() + axis_fraction(t, view.0, view.1) * area.width()
}

/// Time at horizontal position `x` when `view` spans `area`.
fn x_to_time(x: f32, view: (f64, f64), area: Rect) -> f64 {
    view.0 + (view.1 - view.0) * f64::from((x - area.left()) / area.width().max(1.0))
}

/// Zooms a value range around `anchor` (0 = bottom, 1 = top), or `None` when
/// the result would exceed the precision or range of `f64`.
pub(crate) fn zoom_values((lo, hi): (f64, f64), anchor: f64, scroll: f32) -> Option<(f64, f64)> {
    let anchor = anchor.clamp(0.0, 1.0);
    let span = (hi - lo) * (-f64::from(scroll) * 0.0015).exp();
    let at = lo + (hi - lo) * anchor;
    let range = (at - span * anchor, at + span * (1.0 - anchor));
    let resolvable = span > 1e-12 * lo.abs().max(hi.abs());
    (resolvable && valid_y_range(range.0, range.1)).then_some(range)
}

/// Everything one legend line shows.
#[derive(Clone, Copy)]
struct LegendRow<'a> {
    entry: &'a LegendEntry,
    trace: &'a Trace,
    active: bool,
    columns: &'a [LegendColumn],
    result: Option<&'a RangeSummary>,
}

/// The end of a signal path that still tells signals apart: the last name, with
/// the array indices before it (`[2].speed` of `wheels[2].speed`).
pub(crate) fn telling_end(name: &str) -> &str {
    let Some((mut parent, _)) = name.rsplit_once('.') else {
        return name;
    };
    let dot = parent.len();
    while let Some(open) = parent
        .strip_suffix(']')
        .and_then(|_| parent.rfind('['))
        .filter(|&open| open > 0)
    {
        parent = &parent[..open];
    }
    if parent.len() == dot {
        &name[dot + 1..]
    } else {
        &name[parent.len()..]
    }
}

/// Right-aligned legend cell of fixed width.
fn legend_cell(ui: &mut egui::Ui, width: f32, contents: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, ui.available_height()),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            contents(ui);
        },
    );
}

/// Reasons to distrust a legend value, or `None` for fresh valid data. States
/// that the readout already spells out are not repeated.
fn legend_warning(entry: &LegendEntry, measuring: bool) -> Option<String> {
    let mut reasons = Vec::new();
    let left_out = entry.key.as_xcp().and_then(project_pages::not_measured);
    if let Some(left_out) = left_out.filter(|_| measuring) {
        return Some(format!("Not measured: {}", left_out.reason()));
    }
    // Whether values arrive now says nothing about an earlier one.
    match entry.freshness {
        _ if entry.at_cursor.is_some() => {
            reasons.extend(entry.at_cursor.filter(|at| at.late).map(|at| {
                format!(
                    "No sample here: the value is {} older than the cursor",
                    time_text(at.age)
                )
            }));
        }
        Freshness::Stale => reasons.push("Stale".to_owned()),
        // After a measurement was stopped that is expected.
        Freshness::Unavailable
            if measuring && !entry.readout.eq_ignore_ascii_case("unavailable") =>
        {
            reasons.push("Unavailable".to_owned());
        }
        _ => {}
    }
    if entry.invalid > 0 {
        reasons.push(format!("{} non-valid readings", entry.invalid));
    }
    (!reasons.is_empty()).then(|| reasons.join(" · "))
}

fn warning_icon(ui: &mut egui::Ui, text: &str) {
    let size = crate::toolbar_icons::SMALL_BUTTON_ICON_SIZE;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    crate::toolbar_icons::paint_icon(
        ui.painter(),
        ToolbarIcon::Warning,
        rect.center(),
        size / 16.0,
        Stroke::new(1.5, StatusKind::Warning.foreground(ui.visuals())),
    );
    response.on_hover_text(text);
}

/// Legend colour key that also toggles its trace: filled while shown,
/// outlined while hidden.
fn color_key(ui: &mut egui::Ui, color: Color32, visible: bool, name: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, true, visible, format!("Show {name}"))
    });
    let swatch = rect.shrink(2.0);
    if visible {
        ui.painter().rect_filled(swatch, 2.0, color);
    } else {
        ui.painter().rect_stroke(
            swatch,
            2.0,
            Stroke::new(1.5, color),
            egui::StrokeKind::Inside,
        );
    }
    if response.hovered() || response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            3.0,
            ui.visuals().selection.stroke,
            egui::StrokeKind::Inside,
        );
    }
    response.on_hover_text(if visible { "Hide trace" } else { "Show trace" })
}

/// Checks a physical axis without accepting non-finite or overflowing spans.
pub(crate) fn valid_y_range(lo: f64, hi: f64) -> bool {
    lo.is_finite() && hi.is_finite() && hi > lo && (hi - lo).is_finite()
}

/// Gives constant traces a finite, non-zero range without changing sample values.
pub(crate) fn padded_y_range((mut lo, mut hi): (f64, f64)) -> Option<(f64, f64)> {
    if (hi - lo).abs() < f64::EPSILON * hi.abs().max(1.0) {
        let pad = (lo.abs() * 0.05).max(0.5);
        lo -= pad;
        hi += pad;
    }
    valid_y_range(lo, hi).then_some((lo, hi))
}

/// Bounds off-screen coordinates before conversion to the native painter's f32.
pub(crate) fn axis_fraction(value: f64, lo: f64, hi: f64) -> f32 {
    ((value - lo) / (hi - lo)).clamp(-4096.0, 4096.0) as f32
}

/// Distance from `pos` to the line between `a` and `b`, which may coincide.
fn segment_distance(a: Pos2, b: Pos2, pos: Pos2) -> f32 {
    let line = b - a;
    let along = ((pos - a).dot(line) / line.length_sq().max(f32::EPSILON)).clamp(0.0, 1.0);
    (a + line * along).distance(pos)
}

/// Area of the `index`th of `count` shown signals.
fn signal_area(plot: Rect, lanes: LaneMode, index: usize, count: usize) -> Rect {
    if lanes == LaneMode::Overlay {
        return plot;
    }
    let count = count.max(1) as f32;
    let gap = lane_gap(plot, count);
    let height = (plot.height() - gap * (count - 1.0)) / count;
    Rect::from_min_size(
        Pos2::new(plot.left(), plot.top() + index as f32 * (height + gap)),
        egui::vec2(plot.width(), height),
    )
}

fn lane_gap(plot: Rect, count: f32) -> f32 {
    3.0_f32.min(plot.height() / (2.0 * count))
}

/// Part of a signal area that its value range spans.
fn value_area(area: Rect) -> Rect {
    area.shrink2(egui::vec2(0.0, area.height() * 0.05))
}

/// Tick values with labels for one Y scale: round steps about `spacing` points
/// apart, or both ends when the scale is too short for a round step.
pub(crate) fn y_ticks(lo: f64, hi: f64, height: f32, spacing: f32) -> Vec<(f64, String)> {
    let step = nice_step((hi - lo) / f64::from(height / spacing).max(1.0));
    let first = (lo / step).ceil();
    let last = (hi / step).floor();
    let count = last - first + 1.0;
    // Neighbouring steps collapse once the range nears f64 precision.
    if !(2.0..=100.0).contains(&count) || first + 1.0 == first {
        return vec![(lo, format_value(lo)), (hi, format_value(hi))];
    }
    let decimals = (-step.log10().floor()).max(0.0) as usize;
    (0..count as usize)
        .map(|index| {
            // Adding zero turns -0 into 0.
            let value = (first + index as f64) * step + 0.0;
            let text = if decimals > 6 || value.abs() >= 1e7 {
                format!("{value:.3e}")
            } else {
                format!("{value:.decimals$}")
            };
            (value, text)
        })
        .collect()
}

/// Draws title, tick labels and grid lines of one signal's Y scale.
fn paint_y_axis(
    painter: &egui::Painter,
    outer: Rect,
    area: Rect,
    (lo, hi): (f64, f64),
    entry: &LegendEntry,
    (color, grid): (Color32, Stroke),
) {
    let font = TypographyRole::MonoSm.font();
    let inner = value_area(area);
    for (value, text) in y_ticks(lo, hi, inner.height(), 32.0) {
        let y = inner.bottom() - axis_fraction(value, lo, hi) * inner.height();
        painter.hline(area.x_range(), y, grid);
        painter.hline(area.left() - 4.0..=area.left(), y, Stroke::new(1.0, color));
        let galley = painter.layout_no_wrap(text, font.clone(), color);
        let half = galley.size().y / 2.0;
        // Keep edge labels inside their own lane.
        let center = y.max(area.top() + half).min(area.bottom() - half);
        painter.galley(
            Pos2::new(area.left() - 6.0 - galley.size().x, center - half),
            galley,
            color,
        );
    }
    // The longest title that fits runs vertically along the outer edge.
    let name = entry.label.as_str();
    let titles = if entry.unit.is_empty() {
        vec![name.to_owned()]
    } else {
        vec![format!("{name} [{}]", entry.unit), entry.unit.clone()]
    };
    let title = titles
        .into_iter()
        .map(|text| painter.layout_no_wrap(text, font.clone(), color))
        .find(|galley| galley.size().x <= area.height());
    if let Some(title) = title {
        let pos = Pos2::new(outer.left() + 2.0, area.center().y + title.size().x / 2.0);
        painter.add(
            egui::epaint::TextShape::new(pos, title, color)
                .with_angle(-std::f32::consts::FRAC_PI_2),
        );
    }
}

fn paint(
    ui: &egui::Ui,
    plot: Rect,
    outer: Rect,
    frame: &Frame,
    state: &PlotState,
    cursor: Option<f64>,
) {
    let painter = ui.painter_at(outer);
    let visuals = ui.visuals();
    if !plot.is_positive() {
        return;
    }
    let tokens = design_system::theme_for(visuals);
    let grid = Stroke::new(1.0, tokens.outline_variant);
    let text_color = tokens.on_surface_variant;
    let font = TypographyRole::MonoSm.font();
    painter.rect_filled(plot, 0.0, tokens.surface_container_lowest);

    let (t0, t1) = frame.view;
    let span = t1 - t0;
    let x_of = |t: f64| plot.left() + (((t - t0) / span) as f32) * plot.width();
    // Time axis: nice ticks, about one per 90 px.
    let step = nice_step(span / (f64::from(plot.width()) / 90.0).max(1.0));
    let decimals = (-step.log10().floor()).max(0.0) as usize;
    let mut tick = (t0 / step).ceil() * step;
    let mut guard = 0;
    while tick <= t1 && guard < 200 {
        let x = x_of(tick);
        painter.line_segment(
            [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
            grid,
        );
        painter.text(
            Pos2::new(x, plot.bottom() + 3.0),
            Align2::CENTER_TOP,
            format!("{tick:.decimals$}s"),
            font.clone(),
            text_color,
        );
        tick += step;
        guard += 1;
    }
    painter.rect_stroke(plot, 2.0, grid, egui::StrokeKind::Inside);

    let visible = || {
        frame
            .traces
            .iter()
            .zip(&frame.legend)
            .filter(|(_, entry)| !state.hidden.contains(&entry.key))
    };
    let count = visible().count();
    let active = state
        .active_index(&frame.legend)
        .map(|index| frame.legend[index].id());
    if state.lanes == LaneMode::Lanes {
        for index in 1..count {
            let y = signal_area(plot, state.lanes, index, count).top()
                - lane_gap(plot, count as f32) / 2.0;
            painter.hline(plot.x_range(), y, grid);
        }
    }
    // The active signal comes last so that no other trace covers it.
    let mut order: Vec<_> = visible().enumerate().collect();
    let is_active = |entry: &LegendEntry| active.as_ref().is_some_and(|id| entry.is(id));
    order.sort_by_key(|(_, (_, entry))| is_active(entry));
    for (index, (trace, entry)) in order {
        let area = signal_area(plot, state.lanes, index, count);
        let Some((lo, hi)) = state.y_range(entry, trace) else {
            continue;
        };
        let is_active = is_active(entry);
        let width = if is_active && count > 1 { 2.5 } else { 1.5 };
        let inner = value_area(area);
        let y_of = |v: f64| inner.bottom() - axis_fraction(v, lo, hi) * inner.height();
        let color = palette(trace.color, visuals.dark_mode);
        if is_active || state.lanes == LaneMode::Lanes {
            paint_y_axis(&painter, outer, area, (lo, hi), entry, (color, grid));
        }
        let clipped = painter.with_clip_rect(inner.intersect(plot));
        // Gap markers split the polyline into segments.
        for segment in trace.points.split(is_gap) {
            let points: Vec<Pos2> = segment
                .iter()
                .map(|point| Pos2::new(x_of(point.t), y_of(point.v)))
                .collect();
            match points.len() {
                0 => {}
                1 => {
                    clipped.circle_filled(points[0], 2.5, color);
                }
                _ => {
                    use crate::design_system::SignalMarker;
                    let marker =
                        crate::design_system::signal_style_for(trace.color, visuals).marker;
                    if marker != SignalMarker::None {
                        // Bound markers per segment instead of drawing one per sample.
                        let stride = points.len().div_ceil(12).max(1);
                        for point in points.iter().step_by(stride) {
                            if marker == SignalMarker::Circle {
                                clipped.circle_stroke(*point, 3.0, Stroke::new(1.5, color));
                            } else {
                                clipped.rect_stroke(
                                    Rect::from_center_size(*point, egui::vec2(5.0, 5.0)),
                                    0.0,
                                    Stroke::new(1.5, color),
                                    egui::StrokeKind::Inside,
                                );
                            }
                        }
                    }
                    clipped.add(Shape::line(points, Stroke::new(width, color)));
                }
            }
        }
    }
    if let Some(t) = cursor.filter(|t| (t0..=t1).contains(t)) {
        let x = x_of(t);
        let stroke = Stroke::new(1.0, visuals.text_color());
        painter.line_segment(
            [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
            stroke,
        );
        let text = format!("t = {t:.3} s");
        let text = painter.layout_no_wrap(text, font, visuals.text_color());
        let right = x + 4.0 + text.size().x <= outer.right();
        let left = if right {
            x + 4.0
        } else {
            x - 4.0 - text.size().x
        };
        let at = Pos2::new(left, plot.top() + 2.0);
        painter.galley(at, text, visuals.text_color());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal_store::{test_support::observed, NO_LABEL};
    use canexus_core::{
        can::CanFrameFlags,
        measurement::{MeasurementObservation, MeasurementReading, MeasurementScalar},
    };

    fn reading(value: f64) -> MeasurementReading {
        MeasurementReading::Valid {
            raw: Some(MeasurementScalar::Unsigned(0)),
            physical: MeasurementScalar::Float(value),
        }
    }

    fn sample(t: f64, value: f64) -> Sample {
        let frame = CanFrame::new(
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            0,
            &[],
        )
        .unwrap();
        let event = observed(frame, 0, 0, 0);
        Sample {
            observation: MeasurementObservation::from_frame(&event, reading(value)),
            t,
            label: NO_LABEL,
        }
    }

    #[test]
    fn empty_plot_renders_call_to_action_headless() {
        let hub = SignalHub::with_capacity(8).unwrap();
        let mut plot = PlotState::default();
        let ctx = egui::Context::default();
        crate::design_system::legacy_host::configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for _ in 0..2 {
                let mut removed = None;
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    removed = Some(plot.show(ui, &hub));
                });
                output.textures_delta.clear();
                assert!(removed.unwrap().is_empty());
            }
        }
    }

    #[test]
    fn a_cut_legend_name_keeps_its_array_index() {
        assert_eq!(telling_end("engine.speed"), "speed");
        assert_eq!(telling_end("wheels[2].speed"), "[2].speed");
        assert_eq!(telling_end("car.map[1][3].x"), "[1][3].x");
        assert_eq!(telling_end("cells[7]"), "cells[7]");
        assert_eq!(telling_end("a.cells[7]"), "cells[7]");
    }

    #[test]
    fn legend_sits_beside_the_plot_on_either_side() {
        for width in [200.0, 300.0, 1200.0] {
            let body = Rect::from_min_size(Pos2::new(10.0, 20.0), egui::vec2(width, 200.0));
            let left = body_layout(body, LegendSide::Left, LEGEND_WIDTH, 0);
            assert_eq!(left.legend.left(), body.left());
            assert!(left.legend.right() < left.plot.left());
            assert_eq!(left.plot.right(), body.right());
            let right = body_layout(body, LegendSide::Right, LEGEND_WIDTH, 0);
            assert_eq!(right.plot.left(), body.left());
            assert!(right.plot.right() < right.legend.left());
            assert_eq!(right.legend.right(), body.right());
            for layout in [left, right] {
                assert!(layout.legend.width() <= width * MAX_LEGEND_FRACTION + 0.01);
                assert!(layout.plot.width() > layout.legend.width());
                assert_eq!(layout.plot.height(), body.height());
            }
        }
        assert_eq!(legend_width(1200.0, 1.0, 0), MIN_LEGEND_WIDTH);
        assert_eq!(legend_width(1000.0, 1e6, 0), 450.0);
        assert_eq!(legend_width(1000.0, 200.0, 2), 200.0 + columns_width(2));
        assert_eq!(legend_width(1000.0, 200.0, 7), 600.0);
    }

    /// Hub with two selected demo signals and decoded samples.
    fn demo_hub() -> (SignalHub, Vec<SignalKey>) {
        use crate::dbc_library::{import_text, ChannelScope, DbcLibrary, DEMO_DBC};
        use crate::signal_store::{test_support::virtual_frames, Decoder, SeriesMeta};
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(
                import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let slots = library.snapshot();
        let hub = SignalHub::with_capacity(4096).unwrap();
        let keys = hub.with_state(|state| {
            state.set_dbc(slots.clone());
            let can_id = CanId::standard(0x123).unwrap();
            let message = slots[0].entry.message(can_id).unwrap();
            for index in 0..2 {
                state
                    .select(SeriesMeta::new(
                        id.get(),
                        can_id,
                        &message.message,
                        &message.message.signals[index],
                    ))
                    .unwrap();
            }
            Decoder::default().process(state, &virtual_frames(500));
            state
                .selection()
                .iter()
                .map(|meta| meta.key.clone())
                .collect()
        });
        (hub, keys)
    }

    fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn b_and_f_keys_arrange_signals_only_in_the_plot_under_the_pointer() {
        let (hub, keys) = demo_hub();
        let mut plot = PlotState::default();
        let ctx = egui::Context::default();
        crate::design_system::legacy_host::configure_theme(&ctx);
        let mut text = String::new();
        let mut run = |plot: &mut PlotState, focus_text: bool, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 500.0))),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let field = ui.text_edit_singleline(&mut text);
                if focus_text {
                    field.request_focus();
                } else {
                    field.surrender_focus();
                }
                assert!(plot.show(ui, &hub).is_empty());
            });
            output.textures_delta.clear();
        };
        let none = egui::Modifiers::NONE;
        let press = |key| vec![key_event(key, none)];
        let view = (0.1, 0.2);
        plot.follow = false;
        plot.view = Some(view);
        plot.manual_y.insert(keys[0].clone(), (-5.0, 5.0));

        // Pointer outside: the key belongs to something else.
        run(&mut plot, false, Vec::new());
        run(&mut plot, false, press(egui::Key::B));
        assert_eq!(plot.lanes, LaneMode::Overlay);

        let over = vec![egui::Event::PointerMoved(Pos2::new(600.0, 300.0))];
        run(&mut plot, false, over);
        run(&mut plot, false, Vec::new());
        // Ctrl+B is the bookmark shortcut, and a text field keeps its letters.
        let command = vec![key_event(egui::Key::B, egui::Modifiers::COMMAND)];
        run(&mut plot, false, command);
        assert_eq!(plot.lanes, LaneMode::Overlay);
        run(&mut plot, true, Vec::new());
        run(&mut plot, true, press(egui::Key::B));
        assert_eq!(plot.lanes, LaneMode::Overlay);
        assert!(plot.manual_y.contains_key(&keys[0]));

        run(&mut plot, false, Vec::new());
        run(&mut plot, false, press(egui::Key::B));
        assert_eq!(plot.lanes, LaneMode::Lanes);
        assert!(plot.manual_y.is_empty());
        plot.manual_y.insert(keys[0].clone(), (-5.0, 5.0));
        run(&mut plot, false, press(egui::Key::F));
        assert_eq!(plot.lanes, LaneMode::Overlay);
        assert!(plot.manual_y.is_empty());
        // Only the vertical arrangement changes.
        assert_eq!(plot.view, Some(view));
        assert!(!plot.follow);
    }

    #[test]
    fn legend_and_lanes_keep_the_order_of_the_user() {
        let (hub, _) = demo_hub();
        let mut plot = PlotState::default();
        let names = |plot: &PlotState| {
            hub.with_state(|state| {
                let frame = build_frame(state, plot, 50, None);
                let colors: Vec<_> = frame.traces.iter().map(|trace| trace.color).collect();
                let legend: Vec<_> = frame.legend.iter().map(|entry| entry.color).collect();
                assert_eq!(colors, legend, "a trace keeps its legend entry");
                let keys: Vec<_> = frame.legend.into_iter().map(|entry| entry.key).collect();
                keys
            })
        };
        let mut order = names(&plot);
        order.dedup();
        assert!(order.len() > 1);
        order.reverse();
        plot.order.clone_from(&order);
        let mut shown = names(&plot);
        shown.dedup();
        assert_eq!(shown, order);
    }

    #[test]
    fn legend_entries_take_one_line_whatever_they_report() {
        let (hub, _) = demo_hub();
        let mut plot = PlotState::default();
        let mut frame = hub.with_state(|state| build_frame(state, &plot, 50, None));
        let noisy = &mut frame.legend[0];
        noisy.freshness = Freshness::Stale;
        noisy.invalid = 3;
        noisy.readout = "123456789.1234 km/h (a very long value label)".to_owned();
        assert_eq!(
            legend_warning(noisy, true).as_deref(),
            Some("Stale · 3 non-valid readings")
        );
        plot.hidden.insert(frame.legend[1].key.clone());
        let result = range_samples(&VecDeque::new(), (0.0, 1.0)).summarize();
        let ctx = egui::Context::default();
        crate::design_system::legacy_host::configure_theme(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let measuring = LegendColumn::MEASURING;
            for (width, columns) in [
                (MIN_LEGEND_WIDTH, &measuring[..0]),
                (LEGEND_WIDTH, &measuring[..0]),
                (LEGEND_FIXED_WIDTH + columns_width(4), &measuring[..]),
            ] {
                ui.set_max_width(width);
                for (entry, trace) in frame.legend.iter().zip(&frame.traces) {
                    let height = ui
                        .push_id((&entry.key, width as u32), |ui| {
                            let row = LegendRow {
                                entry,
                                trace,
                                active: true,
                                columns,
                                result: Some(&result),
                            };
                            plot.show_legend_entry(ui, &row, &mut Vec::new());
                        })
                        .response
                        .rect
                        .height();
                    let line = ui.spacing().interact_size.y;
                    assert!(height <= line * 1.5, "{height} > one line of {line}");
                }
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn y_ticks_are_round_inside_the_range_and_never_empty() {
        let values = |lo, hi| {
            y_ticks(lo, hi, 320.0, 32.0)
                .into_iter()
                .map(|(_, text)| text)
                .collect::<Vec<_>>()
        };
        assert_eq!(values(-1.0, 1.0).first().unwrap(), "-1.0");
        assert!(values(-1.0, 1.0).contains(&"0.0".to_owned()));
        assert_eq!(values(14.05, 14.15)[0], "14.05");
        for (lo, hi) in [
            (0.0, 1e-9),
            (1577.0, 2283.0),
            (-1e12, 1e12),
            (1e15, 1e15 + 1.0),
            (-1e300, 1e300),
        ] {
            for height in [1.0, 40.0, 900.0] {
                let ticks = y_ticks(lo, hi, height, 32.0);
                assert!((2..=100).contains(&ticks.len()), "{lo} {hi} {height}");
                let margin = (hi - lo) * 1e-6;
                assert!(ticks
                    .iter()
                    .all(|(v, _)| *v >= lo - margin && *v <= hi + margin));
            }
        }
    }

    #[test]
    fn y_axis_follows_the_selected_signal_and_skips_hidden_ones() {
        let (hub, keys) = demo_hub();
        let mut plot = PlotState::default();
        plot.fit();
        let frame = hub.with_state(|state| build_frame(state, &plot, 50, None));
        let index = |id: &SeriesId| frame.legend.iter().position(|e| e.is(id)).unwrap();
        assert_eq!(plot.active_index(&frame.legend), Some(0));
        plot.active = Some(frame.legend[1].id());
        assert_eq!(plot.active_index(&frame.legend), Some(1));
        plot.hidden.insert(frame.legend[1].key.clone());
        assert_eq!(plot.active_index(&frame.legend), Some(0));
        plot.hidden.extend(keys.iter().cloned());
        assert_eq!(plot.active_index(&frame.legend), None);
        plot.hidden.clear();

        // Lanes select by area, overlay by distance to a trace.
        let area = Rect::from_min_size(Pos2::ZERO, egui::vec2(400.0, 200.0));
        plot.lanes = LaneMode::Lanes;
        let hit = |plot: &PlotState, y| plot.signal_at(&frame, area, Pos2::new(200.0, y));
        assert_eq!(index(&hit(&plot, 20.0).unwrap()), 0);
        assert_eq!(index(&hit(&plot, 180.0).unwrap()), 1);
        plot.lanes = LaneMode::Overlay;
        // Constant traces: the first at mid height, the second near the bottom.
        let (_, value) = frame.traces[1].y.unwrap();
        plot.manual_y
            .insert(frame.legend[1].key.clone(), (value, value + 1.0));
        assert_eq!(index(&hit(&plot, 100.0).unwrap()), 0);
        assert_eq!(index(&hit(&plot, 188.0).unwrap()), 1);
        assert_eq!(hit(&plot, 30.0), None);
    }

    #[test]
    fn overview_window_moves_resizes_and_stays_inside_the_data() {
        let extent = (0.0, 100.0);
        let view = (40.0, 60.0);
        assert_eq!(Grab::Start.apply(view, extent, 10.0), (10.0, 60.0));
        assert_eq!(Grab::End.apply(view, extent, 90.0), (40.0, 90.0));
        assert_eq!(Grab::Window(5.0).apply(view, extent, 55.0), (50.0, 70.0));
        assert_eq!(Grab::Window(5.0).apply(view, extent, 1.0), (0.0, 20.0));
        assert_eq!(Grab::Window(5.0).apply(view, extent, 99.0), (80.0, 100.0));
        // Edges never cross, and an oversized window still moves.
        let (start, end) = Grab::Start.apply(view, extent, 80.0);
        assert!(start < end);
        let (start, end) = Grab::End.apply(view, extent, 0.0);
        assert!(start < end);
        let wide = Grab::Window(0.0).apply((0.0, 200.0), extent, 10.0);
        assert_eq!(wide, (10.0, 210.0));
    }

    #[test]
    fn overview_covers_all_retained_samples_and_is_reused_while_unchanged() {
        let (hub, _) = demo_hub();
        let mut plot = PlotState {
            follow: false,
            view: Some((0.1, 0.2)),
            ..PlotState::default()
        };
        let (frame, extent) = hub.with_state(|state| {
            plot.sync_generation(state.data_generation());
            (
                build_frame(state, &plot, 50, None),
                data_extent(state, &plot).unwrap(),
            )
        });
        let ctx = egui::Context::default();
        plot.refresh_overview(&ctx, &hub, &frame, extent, 50);
        let overview = plot.overview.as_ref().unwrap();
        let built = overview.built;
        assert_eq!(overview.traces.len(), 2);
        for trace in &overview.traces {
            assert!(trace.points.len() <= 50 * 8);
            assert!(trace.points.first().unwrap().t < 0.1);
            assert!(trace.points.last().unwrap().t > 0.2);
        }
        plot.refresh_overview(&ctx, &hub, &frame, extent, 50);
        assert_eq!(plot.overview.as_ref().unwrap().built, built);
        plot.hidden.insert(frame.legend[0].key.clone());
        plot.refresh_overview(&ctx, &hub, &frame, extent, 50);
        assert_eq!(plot.overview.as_ref().unwrap().traces.len(), 1);
    }

    #[test]
    fn value_zoom_keeps_the_anchor_and_rejects_unusable_ranges() {
        let (lo, hi) = zoom_values((0.0, 100.0), 0.25, 200.0).unwrap();
        assert!(hi - lo < 100.0);
        assert!((lo + (hi - lo) * 0.25 - 25.0).abs() < 1e-9);
        assert!(zoom_values((1.0, 1.0 + 1e-15), 0.5, 200.0).is_none());
        assert!(zoom_values((-1e308, 0.7e308), 0.5, -1e4).is_none());
    }

    #[test]
    fn area_zoom_sets_time_and_values_and_cursors_can_be_grabbed() {
        let (hub, _) = demo_hub();
        let mut plot = PlotState {
            follow: false,
            view: Some((0.0, 4.0)),
            ..PlotState::default()
        };
        let frame = hub.with_state(|state| build_frame(state, &plot, 50, None));
        let area = Rect::from_min_size(Pos2::ZERO, egui::vec2(400.0, 200.0));
        for entry in &frame.legend {
            plot.manual_y.insert(entry.key.clone(), (0.0, 90.0));
        }
        // The value range covers 180 of 200 points, 10 below the top.
        plot.zoom_to_area(
            &frame,
            area,
            Pos2::new(100.0, 100.0),
            Pos2::new(300.0, 10.0),
        );
        assert_eq!(plot.view, Some((1.0, 3.0)));
        for entry in &frame.legend {
            let (lo, hi) = plot.manual_y[&entry.key];
            assert!((lo - 45.0).abs() < 1e-3 && (hi - 90.0).abs() < 1e-3);
        }
        // A flat selection changes only the time range.
        let values = plot.manual_y.clone();
        plot.zoom_to_area(&frame, area, Pos2::new(0.0, 50.0), Pos2::new(100.0, 52.0));
        assert_eq!(plot.view, Some((0.0, 1.0)));
        assert_eq!(plot.manual_y, values);

        plot.measurement = Some((1.0, 3.0));
        let at = |x| plot.cursor_at((0.0, 4.0), area, Pos2::new(x, 50.0));
        assert_eq!(at(103.0), Some(PlotDrag::CursorA));
        assert_eq!(at(297.0), Some(PlotDrag::CursorB));
        assert_eq!(at(200.0), None);
    }

    #[test]
    fn the_same_signal_on_two_buses_keeps_separate_legend_entries() {
        let (hub, _) = demo_hub();
        let mut plot = PlotState::default();
        let mut frame = hub.with_state(|state| build_frame(state, &plot, 50, None));
        let key = frame.legend[0].key.clone();
        frame.legend[1].key = key.clone();
        frame.legend[1].bus = None;
        plot.active = Some(frame.legend[1].id());
        assert_eq!(plot.active_index(&frame.legend), Some(1));
        plot.active = Some(frame.legend[0].id());
        assert_eq!(plot.active_index(&frame.legend), Some(0));
    }

    #[test]
    fn legend_columns_follow_the_choice_and_the_measurement() {
        let (hub, _) = demo_hub();
        let mut plot = PlotState::default();
        plot.fit();
        let frame = |plot: &PlotState| hub.with_state(|state| build_frame(state, plot, 50, None));
        assert!(plot.columns().is_empty());
        assert!(frame(&plot).measurements.is_empty());
        // A measurement shows the basic statistics without any setup.
        plot.measurement = Some((0.1, 0.3));
        assert_eq!(plot.columns(), LegendColumn::MEASURING);
        // A choice wins and keeps the fixed order.
        plot.legend_columns = vec![LegendColumn::Count, LegendColumn::CursorA];
        assert_eq!(plot.columns(), [LegendColumn::CursorA, LegendColumn::Count]);
        let measured = frame(&plot);
        assert_eq!(LegendColumn::CursorA.text(&measured.measurements[0]), "9");
        let count = |frame: &Frame| frame.measurements[0].statistics.unwrap().count;
        // Without cursors the visible range counts and cursor columns vanish.
        plot.measurement = None;
        assert_eq!(plot.columns(), [LegendColumn::Count]);
        assert!(count(&frame(&plot)) > count(&measured));

        let preferences = plot.preferences();
        assert!(preferences.valid());
        let encoded = serde_json::to_string(&preferences).unwrap();
        let decoded: PlotPreferences = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, preferences);
        let mut repeated = preferences;
        repeated.legend_columns = vec![LegendColumn::Mean; 2];
        assert!(!repeated.valid());

        let empty = range_samples(&VecDeque::new(), (0.0, 1.0)).summarize();
        assert_eq!(LegendColumn::Mean.text(&empty), "–");
        assert_eq!(LegendColumn::Count.text(&empty), "0");
    }

    #[test]
    fn legend_side_round_trips_and_defaults_to_the_left() {
        let old = r#"{"lanes":"overlay","follow":true,"follow_window":30.0}"#;
        let mut preferences: PlotPreferences = serde_json::from_str(old).unwrap();
        assert_eq!(preferences.legend, LegendSide::Left);
        assert!(!serde_json::to_string(&preferences)
            .unwrap()
            .contains("legend"));
        preferences.legend = LegendSide::Right;
        let encoded = serde_json::to_string(&preferences).unwrap();
        let mut plot = PlotState::default();
        plot.restore_preferences(&serde_json::from_str(&encoded).unwrap());
        assert_eq!(plot.preferences(), preferences);
    }

    fn ring(values: impl Iterator<Item = (f64, f64)>) -> Vec<Sample> {
        values.map(|(t, v)| sample(t, v)).collect()
    }

    #[test]
    fn small_windows_are_returned_unchanged_with_edge_neighbours() {
        let samples = ring((0..10).map(|i| (f64::from(i), f64::from(i) * 2.0)));
        let points = decimate(&samples, 3.0, 6.0, 100);
        // Samples 2..=7 (one neighbour each side), no reduction.
        assert_eq!(points.len(), 6);
        assert_eq!(points[0].t, 2.0);
        assert_eq!(points[5].t, 7.0);
    }

    #[test]
    fn decimation_preserves_column_minimum_and_maximum_and_is_bounded() {
        // 100k samples, a single spike and a single dip in the middle of
        // otherwise smooth data, drawn into 100 columns.
        let n = 100_000;
        let mut values: Vec<(f64, f64)> = (0..n)
            .map(|i| (f64::from(i) * 1e-3, (f64::from(i) * 0.01).sin()))
            .collect();
        values[40_321].1 = 50.0;
        values[77_777].1 = -50.0;
        let samples = ring(values.iter().copied());
        let columns = 100;
        let points = decimate(&samples, 0.0, 100.0, columns);
        assert!(points.len() <= columns * 5, "{}", points.len());
        assert!(points.windows(2).all(|w| w[0].t <= w[1].t));
        let max = points.iter().map(|p| p.v).fold(f64::MIN, f64::max);
        let min = points.iter().map(|p| p.v).fold(f64::MAX, f64::min);
        assert_eq!(max, 50.0);
        assert_eq!(min, -50.0);
        // Every column's true extrema are present.
        for column in 0..columns {
            let lo_t = column as f64;
            let in_column = |p: &&(f64, f64)| p.0 >= lo_t && p.0 < lo_t + 1.0;
            let true_max = values
                .iter()
                .filter(in_column)
                .map(|p| p.1)
                .fold(f64::MIN, f64::max);
            let true_min = values
                .iter()
                .filter(in_column)
                .map(|p| p.1)
                .fold(f64::MAX, f64::min);
            let got: Vec<f64> = points
                .iter()
                .filter(|p| p.t >= lo_t && p.t < lo_t + 1.0)
                .map(|p| p.v)
                .collect();
            assert!(got.contains(&true_max), "column {column} lost its maximum");
            assert!(got.contains(&true_min), "column {column} lost its minimum");
        }
    }

    #[test]
    fn invalid_samples_are_gaps_and_empty_inputs_are_safe() {
        let mut samples = ring((0..4).map(|i| (f64::from(i), 1.0)));
        samples[1].observation.reading = MeasurementReading::Invalid;
        let points = decimate(&samples, 0.0, 3.0, 10);
        let values: Vec<bool> = points.iter().map(is_gap).collect();
        assert_eq!(values, [false, true, false, false]);
        assert!(decimate(&samples, 0.0, 3.0, 0).is_empty());
        assert!(decimate(&samples, 3.0, 3.0, 10).is_empty());
        assert!(decimate(&[], 0.0, 1.0, 10).is_empty());
    }

    #[test]
    fn decimated_column_never_connects_across_an_invalid_sample() {
        let mut samples = ring((0..20).map(|i| (f64::from(i), f64::from(i))));
        samples[10].observation.reading = MeasurementReading::Invalid;
        let points = decimate(&samples, 0.0, 20.0, 1);
        assert!(points.len() <= 8);
        assert!(points.iter().any(is_gap));
        assert!(points.iter().any(|point| point.v == 0.0));
        assert!(points.iter().any(|point| point.v == 19.0));
        for segment in points.split(is_gap) {
            assert!(
                !segment.iter().any(|point| point.t < 10.0)
                    || !segment.iter().any(|point| point.t > 10.0)
            );
        }
    }

    #[test]
    fn typed_readouts_distinguish_quality_and_keep_integer_precision() {
        for (reading, expected) in [
            (MeasurementReading::Invalid, "invalid"),
            (MeasurementReading::Stale, "stale"),
            (MeasurementReading::Unavailable, "unavailable"),
            (MeasurementReading::Gap, "gap"),
        ] {
            assert_eq!(reading_text(reading, None), expected);
        }
        let integer = MeasurementReading::Valid {
            raw: Some(MeasurementScalar::Unsigned(u64::MAX)),
            physical: MeasurementScalar::Unsigned(u64::MAX),
        };
        assert_eq!(reading_text(integer, Some(2)), u64::MAX.to_string());
        assert_eq!(reading_text(reading(12.345), Some(2)), "12.35");
        assert_eq!(reading_text(reading(f64::NAN), None), "invalid");
    }

    #[test]
    fn both_plot_paths_break_at_domain_changes_and_clock_discontinuities() {
        let mut samples = ring((0..20).map(|i| (f64::from(i), f64::from(i))));
        for sample in &mut samples[10..] {
            sample.observation.timestamp.domain = canexus_core::time::ClockDomainId::new(9);
        }
        samples[14].observation.timestamp.quality = TimestampQuality::Discontinuous;
        let original = samples.clone();
        for columns in [1, 100] {
            let points = decimate(&samples, 0.0, 20.0, columns);
            assert!(points.len() <= columns * 8);
            assert!(points.iter().any(is_gap));
            for segment in points.split(is_gap) {
                for boundary in [10.0, 14.0] {
                    assert!(
                        !segment.iter().any(|point| point.t < boundary)
                            || !segment.iter().any(|point| point.t >= boundary)
                    );
                }
            }
            assert!(points.iter().all(|point| is_gap(point) || point.t != 14.0));
        }
        assert_eq!(samples, original);
        let text = clock_text(samples[14].observation.timestamp);
        assert!(text.contains("Clock 9"));
        assert!(text.contains("Discontinuous"));
        let frame = Capture {
            view: (0.0, 20.0),
            legend: Vec::new(),
            windows: vec![(0, samples)],
            measurements: Vec::new(),
        }
        .into_frame(10);
        assert!(frame.mixed_clock_domains);
    }

    #[test]
    fn non_finite_samples_are_gaps_in_both_paths_and_never_enter_the_range() {
        // Raw path.
        let mut samples = ring((0..6).map(|i| (f64::from(i), f64::from(i))));
        samples[2].observation.reading = reading(f64::INFINITY);
        samples[4].observation.reading = reading(f64::NAN);
        let points = decimate(&samples, 0.0, 5.0, 50);
        assert_eq!(points.iter().filter(|p| is_gap(p)).count(), 2);
        assert!(points.iter().all(|p| is_gap(p) || p.v.is_finite()));
        // Decimated path: many samples, infinities scattered.
        let mut many = ring((0..10_000).map(|i| (f64::from(i) * 1e-3, f64::from(i % 7))));
        for index in (0..10_000).step_by(97) {
            many[index].observation.reading = reading(if index % 2 == 0 {
                f64::INFINITY
            } else {
                f64::NAN
            });
        }
        let points = decimate(&many, 0.0, 10.0, 20);
        assert!(points.len() <= 20 * 8);
        assert!(points.iter().any(is_gap));
        assert!(points
            .iter()
            .filter(|p| !is_gap(p))
            .all(|p| p.v.is_finite() && (0.0..=6.0).contains(&p.v)));
        // The y range only covers finite points.
        let trace = Capture {
            view: (0.0, 10.0),
            legend: Vec::new(),
            windows: vec![(0, many)],
            measurements: Vec::new(),
        }
        .into_frame(20)
        .traces
        .remove(0);
        assert_eq!(trace.y, Some((0.0, 6.0)));
    }

    #[test]
    fn manual_axis_projection_stays_finite_for_extreme_offscreen_samples() {
        assert_eq!(axis_fraction(2.0, 0.0, 4.0), 0.5);
        assert!(axis_fraction(f64::MAX, 0.0, 1e-300).is_finite());
        assert!(axis_fraction(-f64::MAX, 0.0, 1e-300).is_finite());
    }

    #[test]
    #[ignore = "opt-in release-mode decimation benchmark"]
    fn benchmark_decimation_high_rate() {
        let mut samples =
            ring((0..1_000_000).map(|i| (f64::from(i) * 1e-5, (f64::from(i) * 0.01).sin())));
        for index in (0..samples.len()).step_by(97) {
            samples[index].observation.reading = MeasurementReading::Invalid;
        }
        for columns in [640, 1280, 2560] {
            let start = std::time::Instant::now();
            let mut points = 0;
            for _ in 0..20 {
                let output = decimate(std::hint::black_box(&samples), 0.0, 10.0, columns);
                assert!(output.len() <= columns * 8);
                points += std::hint::black_box(output).len();
            }
            println!(
                "samples={} columns={columns} iterations=20 points={points} elapsed_ms={:.3}",
                samples.len(),
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    #[test]
    fn follow_mode_zoom_changes_the_window() {
        let window = DEFAULT_FOLLOW_WINDOW_S;
        assert!(zoom_follow_window(window, 200.0) < window);
        assert!(zoom_follow_window(window, -200.0) > window);
        assert_eq!(zoom_follow_window(window, 0.0), window);
        assert!((zoom_follow_window(1e9, -1e3) - MAX_SPAN_S).abs() < 1e-6);
    }

    #[test]
    fn zoom_keeps_the_anchored_time_and_clamps_the_span() {
        let view = (10.0, 20.0);
        let zoomed = zoom(view, 0.25, 200.0);
        let before = view.0 + 10.0 * 0.25;
        let after = zoomed.0 + (zoomed.1 - zoomed.0) * 0.25;
        assert!((before - after).abs() < 1e-9);
        assert!(zoomed.1 - zoomed.0 < 10.0);
        let tiny = zoom((0.0, 0.002), 0.5, 1e6);
        assert!((tiny.1 - tiny.0 - MIN_SPAN_S).abs() < 1e-12);
        let huge = zoom((0.0, 1e5), 0.5, -1e6);
        assert!((huge.1 - huge.0 - MAX_SPAN_S).abs() < 1e-6);
        assert_eq!(pan((0.0, 10.0), 0.5), (5.0, 15.0));
    }

    #[test]
    fn follow_view_tracks_newest_data_and_fit_covers_all() {
        let mut plot = PlotState::default();
        // Not yet a full window: starts at the first sample.
        assert_eq!(plot.resolve_view(Some((0.0, 5.0))), (0.0, 30.0));
        assert_eq!(plot.resolve_view(Some((0.0, 100.0))), (70.0, 100.0));
        plot.fit();
        assert_eq!(plot.resolve_view(Some((2.0, 8.0))), (2.0, 8.0));
        plot.view = Some((3.0, 4.0));
        assert_eq!(plot.resolve_view(Some((2.0, 8.0))), (3.0, 4.0));
        plot.reset_view();
        assert!(plot.follow && plot.view.is_none());
    }

    #[test]
    fn frame_for_demo_signals_has_bounded_traces_legend_and_cursor_readout() {
        use crate::dbc_library::{import_text, ChannelScope, DbcLibrary, DEMO_DBC};
        use crate::signal_store::{test_support::virtual_frames, Decoder, SeriesMeta, StoreState};
        use canexus_core::can::CanId;
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(
                import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let snapshot = library.snapshot();
        let mut state = StoreState::new(4096);
        state.set_dbc(snapshot.clone());
        let message_id = CanId::standard(0x123).unwrap();
        let message = snapshot[0].entry.message(message_id).unwrap();
        for index in 0..2 {
            state
                .select(SeriesMeta::new(
                    id.get(),
                    message_id,
                    &message.message,
                    &message.message.signals[index],
                ))
                .unwrap();
        }
        Decoder::default().process(&mut state, &virtual_frames(500));
        let mut plot = PlotState::default();
        plot.fit();
        let frame = build_frame(&state, &plot, 50, Some(1.0));
        assert_eq!(frame.traces.len(), 2);
        assert_eq!(frame.legend.len(), 2);
        for trace in &frame.traces {
            assert!(trace.points.len() <= 50 * 4);
            assert_eq!(trace.y, Some((trace.points[0].v, trace.points[0].v)));
        }
        assert_eq!(frame.legend[0].readout, "9 %");
        assert_eq!(frame.legend[1].readout, "52 (Sport)");
        assert_eq!(
            frame.legend[0].title,
            format!(
                "EngineStatus.Throttle [%] @{} · DBC #{}",
                state.series()[0].bus.label(),
                id.get()
            )
        );
        let at = frame.legend[0].at_cursor.unwrap();
        assert!(!at.late && at.age >= 0.0 && at.next.is_some(), "{at:?}");
        assert_eq!(legend_warning(&frame.legend[0], true), None);
        // Behind the last sample its value is old, however fresh the signal is.
        let frame = build_frame(&state, &plot, 50, Some(1000.0));
        let late = legend_warning(&frame.legend[0], true).unwrap();
        assert!(late.starts_with("No sample here: the value is "), "{late}");
        assert!(frame.legend[0]
            .at_cursor
            .unwrap()
            .text()
            .ends_with("no later one yet"));
        // Without a cursor the latest value is shown; fresh data is not stale.
        let frame = build_frame(&state, &plot, 50, None);
        assert_eq!(frame.legend[0].readout, "9 %");
        assert_eq!(frame.legend[0].freshness, Freshness::Fresh);
        assert_eq!(frame.view.0, 0.0);

        let first = frame.legend[0].key.clone();
        let second = frame.legend[1].key.clone();
        let mut a = PlotState::default();
        let mut b = PlotState::default();
        a.set_selection(HashSet::from([first.clone()]));
        b.set_selection(HashSet::from([second.clone()]));
        a.view = Some((0.1, 0.2));
        a.follow = false;
        let a_frame = build_frame(&state, &a, 50, None);
        let b_frame = build_frame(&state, &b, 50, None);
        assert_eq!(a_frame.legend.len(), 1);
        assert_eq!(b_frame.legend.len(), 1);
        assert_eq!(a_frame.legend[0].key, first);
        assert_eq!(b_frame.legend[0].key, second);
        assert_eq!(a_frame.view, (0.1, 0.2));
        assert_ne!(a_frame.view, b_frame.view);
    }

    #[test]
    fn measurement_uses_inclusive_original_range_and_excludes_invalid_samples() {
        let mut invalid = sample(3.0, 1000.0);
        invalid.observation.reading = MeasurementReading::Invalid;
        let samples = VecDeque::from([
            sample(0.0, 999.0),
            sample(1.0, 4.0),
            sample(2.0, -2.0),
            invalid,
            sample(4.0, 8.0),
            sample(5.0, 2.0),
            sample(6.0, f64::NAN),
            sample(7.0, -999.0),
        ]);
        let result = range_samples(&samples, (6.0, 1.0)).summarize();
        let stats = result.statistics.unwrap();
        assert_eq!(stats.count, 4);
        assert_eq!(stats.minimum, -2.0);
        assert_eq!(stats.maximum, 8.0);
        assert_eq!(stats.mean, 3.0);
        assert_eq!(stats.endpoint_difference, Some(-2.0));
        assert_eq!(result.invalid, 2);
        assert!(!result.outside_extent);

        let empty = range_samples(&samples, (8.0, 9.0)).summarize();
        assert!(empty.statistics.is_none());
        assert!(empty.outside_extent);
        let invalid = range_samples(&samples, (3.0, 3.0)).summarize();
        assert!(invalid.statistics.is_none());
        assert_eq!(invalid.invalid, 1);
    }

    #[test]
    fn new_dataset_invalidates_measurement_and_hover_cursor() {
        let mut store = StoreState::new(8);
        let mut plot = PlotState::default();
        plot.sync_generation(store.data_generation());
        plot.measurement = Some((1.0, 2.0));
        plot.cursor_t = Some(1.5);
        plot.sync_generation(store.data_generation());
        assert_eq!(plot.measurement, Some((1.0, 2.0)));
        store.reset_data();
        plot.sync_generation(store.data_generation());
        assert!(plot.measurement.is_none());
        assert!(plot.cursor_t.is_none());
    }

    #[test]
    fn manual_and_automatic_y_ranges_reject_invalid_spans() {
        assert!(valid_y_range(-1.0, 1.0));
        assert!(!valid_y_range(1.0, 1.0));
        assert!(!valid_y_range(2.0, 1.0));
        assert!(!valid_y_range(f64::NAN, 1.0));
        assert!(!valid_y_range(-f64::MAX, f64::MAX));
        assert_eq!(padded_y_range((0.0, 0.0)), Some((-0.5, 0.5)));
        assert_eq!(padded_y_range((-2.0, 3.0)), Some((-2.0, 3.0)));
        assert_eq!(padded_y_range((f64::INFINITY, f64::INFINITY)), None);
    }

    #[test]
    fn nice_steps_and_value_formatting() {
        assert_eq!(nice_step(0.7), 1.0);
        assert_eq!(nice_step(1.5), 2.0);
        assert_eq!(nice_step(33.0), 50.0);
        assert_eq!(nice_step(-1.0), 1.0);
        assert_eq!(format_value(9.0), "9");
        assert_eq!(format_value(4240.5), "4240.5");
        assert_eq!(format_value(f64::NAN), "n/a");
        assert!(format_value(1.0e9).contains('e'));
    }

    #[test]
    fn a_signal_keeps_its_reference_hue_in_both_themes() {
        for slot in 0..16 {
            for dark in [true, false] {
                assert_eq!(
                    palette(slot, dark),
                    crate::design_system::reference_signal_color(slot, !dark)
                );
            }
        }
    }

    #[test]
    fn saved_display_settings_stay_with_their_signal_when_lines_are_merged() {
        let signal = |name: &str| {
            SignalBinding::Dbc(DbcSignalBinding {
                path: None,
                channel: None,
                message: 0x123,
                extended: false,
                signal: name.into(),
            })
        };
        let settings = SignalDisplay {
            hidden: true,
            y_range: Some((-5.0, 100.0)),
            scale: Some(ValueScale {
                from: 0.0,
                to: 200.0,
                error_below: None,
                warning_below: None,
                warning_above: Some(130.0),
                error_above: Some(180.0),
            }),
        };
        let preferences = PlotPreferences {
            bindings: vec![signal("Speed"), signal("Torque")],
            binding_display: vec![BindingDisplay {
                binding_index: 1,
                settings,
            }],
            ..PlotPreferences::default()
        };
        let text = canexus_project::widget_payload::encode(&preferences).unwrap();
        let restored: PlotPreferences = serde_json::from_str(&text).unwrap();
        assert_eq!(restored, preferences);
        // Another person removed the first signal: its line is gone.
        let merged: Vec<_> = text
            .lines()
            .filter(|line| !line.contains("Speed"))
            .collect();
        assert_eq!(merged.len() + 1, text.lines().count());
        let restored: PlotPreferences = serde_json::from_str(&merged.join("\n")).unwrap();
        assert_eq!(restored.bindings, [signal("Torque")]);
        assert_eq!(restored.binding_display[0].binding_index, 0);
        assert_eq!(restored.binding_display[0].settings, settings);
        // Fields no provider knows are still refused.
        let unknown = text.replacen("\"signal\"", "\"other\": 1, \"signal\"", 1);
        assert!(serde_json::from_str::<PlotPreferences>(&unknown).is_err());
    }

    #[test]
    fn plot_session_reset_preserves_preferences_but_not_cursors() {
        let preferences = PlotPreferences {
            lanes: LaneMode::Lanes,
            follow: false,
            follow_window: 12.5,
            legend: LegendSide::Right,
            legend_columns: vec![LegendColumn::Mean],
            overview: false,
            numeric_precision: None,
            bars: false,
            xy: XyPreferences::default(),
            bindings: Vec::new(),
            binding_display: Vec::new(),
        };
        let mut plot = PlotState::default();
        plot.restore_preferences(&preferences);
        plot.pinned_t = Some(1.0);
        plot.measurement = Some((1.0, 2.0));
        plot.view = Some((0.0, 2.0));
        plot.reset_session();
        assert_eq!(plot.preferences(), preferences);
        assert!(plot.pinned_t.is_none());
        assert!(plot.measurement.is_none());
        assert!(plot.view.is_none());
    }
    #[test]
    fn live_and_recorded_replay_have_identical_measurements_and_raw_identity() {
        use crate::{
            dbc_library::{import_text, ChannelScope, DbcLibrary},
            offline_source::{open_recording, OfflinePlayer, Progress, POLL_BATCH},
            recording_fixtures::{frame, record},
            signal_store::{FeedOrigin, SeriesMeta},
        };
        use canexus_core::recording::{
            reader::CancelToken,
            replay::{ReplayState, Speed},
        };
        use std::{
            sync::Arc,
            thread,
            time::{Duration, Instant},
        };

        let dir = tempfile::tempdir().unwrap();
        let recording = record(dir.path(), 700, 8192);
        let mut library = DbcLibrary::default();
        let dbc_id = library.allocate_id();
        let dbc = "BO_ 356 M: 3 X\n SG_ V : 0|8@1+ (0.5,-10) [-10|120] \"V\" X\n";
        library
            .add(
                import_text(dbc_id, "fixture".into(), None, dbc, false).unwrap(),
                ChannelScope::All,
            )
            .unwrap();
        let hub = SignalHub::with_capacity(64).unwrap();
        let slots = library.snapshot();
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&slots));
            let can_id = CanId::standard(356).unwrap();
            let message = slots[0].entry.message(can_id).unwrap();
            state
                .select(SeriesMeta::new(
                    dbc_id.get(),
                    can_id,
                    &message.message,
                    &message.message.signals[0],
                ))
                .unwrap();
        });

        let collect = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let samples = hub.with_state(|state| {
                    state
                        .series()
                        .first()
                        .map(|series| series.samples().iter().copied().collect::<Vec<_>>())
                });
                if let Some(samples) = samples.filter(|samples| samples.len() == 3) {
                    return samples;
                }
                assert!(
                    Instant::now() < deadline,
                    "decoder did not receive expected samples"
                );
                thread::sleep(Duration::from_millis(5));
            }
        };
        let live_frames: Vec<_> = (0..700).map(frame).collect();
        let (_service, live) = crate::signal_store::live_fixture(&hub);
        live.submit(&live_frames);
        let live = collect();
        let mut plot = PlotState {
            measurement: Some((0.0, 0.7)),
            ..PlotState::default()
        };
        let live_frame = hub.with_state(|state| build_frame(state, &plot, 20, None));
        let live_stats = live_frame.measurements[0].statistics.unwrap();
        assert_eq!(live_stats.count, 3);
        assert_eq!(live_stats.minimum, 40.0);
        assert_eq!(live_stats.maximum, 40.0);
        assert_eq!(live_stats.mean, 40.0);
        assert_eq!(live_stats.endpoint_difference, Some(0.0));

        assert!(hub.set_active_origin(FeedOrigin::Replay));
        let opened = open_recording(
            &recording,
            &CancelToken::new(),
            &Arc::new(Progress::default()),
        )
        .unwrap();
        let mut player = OfflinePlayer::new(opened.source, opened.frames, POLL_BATCH).unwrap();
        player
            .set_signal_feed(Some(hub.feed(FeedOrigin::Replay)))
            .unwrap();
        player.set_speed(Duration::ZERO, Speed::Unbounded);
        player.play(Duration::ZERO);
        for _ in 0..10_000 {
            player.poll(Duration::ZERO);
            if player.status(Duration::ZERO).state == ReplayState::Finished {
                break;
            }
        }
        assert_eq!(player.status(Duration::ZERO).state, ReplayState::Finished);
        let replay = collect();
        assert_eq!(
            live, replay,
            "sample times, raw values and source identities"
        );
        let replay_frame = hub.with_state(|state| build_frame(state, &plot, 20, None));
        assert_eq!(replay_frame.measurements[0].statistics, Some(live_stats));
        let event = frame(356);
        plot.focus_frame(&hub, &event, false);
        assert_eq!(plot.pinned_event, Some(event.id));
        let linked = hub.with_state(|state| build_frame(state, &plot, 20, plot.pinned_t));
        assert_eq!(linked.legend[0].sample.map(|(id, _)| id), Some(event.id));
        // Another message at the same time has no sample here, only a time.
        let time = plot.pinned_t.unwrap();
        let mut other = event;
        let id = canexus_core::can::CanId::standard(0x7).unwrap();
        other.value = canexus_core::can::CanFrame::new(id, event.value.flags(), 0, &[]).unwrap();
        assert!(!plot.focus_frame(&hub, &other, false));
        assert_eq!(plot.pinned_t, None);
        assert!(plot.focus_frame(&hub, &other, true));
        assert!((plot.pinned_t.unwrap() - time).abs() < 1e-9);
        assert_eq!(plot.pinned_event, None);
        assert_eq!(hub.counters().queue_dropped_frames, 0);
    }
}
