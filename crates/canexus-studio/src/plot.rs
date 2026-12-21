//! Signal plot: one shared time axis, zoom/pan, cursor readout and
//! min/max decimation (REQ-PLOT-001, REQ-PLOT-002, REQ-SIG-009).
//!
//! The pure parts ([`decimate`], [`build_frame`], [`zoom`], [`pan`]) are
//! headless and unit-tested. The store snapshot copies only the visible
//! retained windows (plus edge neighbours); decimation outside the lock
//! bounds drawing cost by the plot width and number of series.

use crate::toolbar_icons::{small_icon_button, ToolbarIcon};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
};

use canexus_core::{
    can::{CanFrame, CanId},
    event::{Observed, RawEventId},
    measurement::{MeasurementObjectKey as SignalKey, MeasurementReading, MeasurementScalar},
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
const MIN_SPAN_S: f64 = 1e-3;
const MAX_SPAN_S: f64 = 1e6;
const DEFAULT_FOLLOW_WINDOW_S: f64 = 30.0;
const LEFT_MARGIN: f32 = 58.0;
/// Overlay-mode cue drawn vertically in the Y-axis gutter.
const OVERLAY_Y_CUE: &str = "independent Y scales";
/// Fallback cue when the plot is too short for [`OVERLAY_Y_CUE`].
const OVERLAY_Y_CUE_SHORT: &str = "indep. Y";
const BOTTOM_MARGIN: f32 = 20.0;
const MIN_PLOT_HEIGHT: f32 = 120.0;

/// One point of a decimated trace.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// Seconds.
    pub t: f64,
    /// Physical value.
    pub v: f64,
}

/// Whether a sample can be drawn (decoded and finite).
fn plottable(sample: &Sample) -> bool {
    sample.valid()
        && sample.value().is_finite()
        && sample.t.is_finite()
        && sample.observation.timestamp.quality != TimestampQuality::Discontinuous
}

/// A projected timeline is not a clock correlation. Never join consecutive
/// samples across a domain, resolution or explicit clock discontinuity.
fn clock_break(previous: EventTimestamp, next: EventTimestamp) -> bool {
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

/// Stable signal binding, independent of the catalog's runtime import ID.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DbcSignalBinding {
    /// Absolute DBC path, or None for the bundled demo.
    pub(crate) path: Option<PathBuf>,
    /// None means all channels; otherwise the exact configured channel.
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

/// A portable provider-specific object selection. DBC and XCP have distinct,
/// strict field sets; neither uses the other provider's IDs as placeholders.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(untagged)]
pub(crate) enum SignalBinding {
    Dbc(DbcSignalBinding),
    Xcp(canexus_core::measurement::xcp::XcpSignalBinding),
}

impl SignalBinding {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Dbc(binding) => binding.valid(),
            Self::Xcp(binding) => binding.resolve().is_some(),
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
}

impl SignalDisplay {
    fn valid(self) -> bool {
        self.y_range.is_none_or(|(lo, hi)| valid_y_range(lo, hi))
    }
}

/// Associates display settings with an entry in the serialized binding list.
/// The index is meaningful only within the containing preference object.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BindingDisplay {
    pub(crate) binding_index: usize,
    pub(crate) settings: SignalDisplay,
}

/// Plot preferences, independent of the current data epoch.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlotPreferences {
    pub(crate) lanes: LaneMode,
    pub(crate) follow: bool,
    pub(crate) follow_window: f64,
    /// Decimal precision for Numeric Display; absent means automatic formatting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) numeric_precision: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) bindings: Vec<SignalBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) binding_display: Vec<BindingDisplay>,
}

impl Default for PlotPreferences {
    fn default() -> Self {
        Self {
            lanes: LaneMode::Overlay,
            follow: true,
            follow_window: DEFAULT_FOLLOW_WINDOW_S,
            numeric_precision: None,
            bindings: Vec::new(),
            binding_display: Vec::new(),
        }
    }
}

impl PlotPreferences {
    /// ECU signals among the bindings, in display order.
    pub(crate) fn xcp_signals(&self) -> Vec<canexus_core::measurement::xcp::XcpSignalKey> {
        self.bindings
            .iter()
            .filter_map(|binding| match binding {
                SignalBinding::Xcp(binding) => binding.resolve(),
                SignalBinding::Dbc(_) => None,
            })
            .collect()
    }

    pub(crate) fn valid(&self) -> bool {
        (MIN_SPAN_S..=MAX_SPAN_S).contains(&self.follow_window)
            && self.numeric_precision.is_none_or(|digits| digits <= 9)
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

/// User-controlled plot view state.
#[derive(Debug)]
pub struct PlotState {
    /// Vertical arrangement.
    pub lanes: LaneMode,
    /// Keep the right edge at the newest data.
    pub follow: bool,
    /// Visible span while following, in seconds.
    pub follow_window: f64,
    /// Explicit view when not following; `None` fits all data.
    pub view: Option<(f64, f64)>,
    cursor_t: Option<f64>,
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
}

impl Default for PlotState {
    fn default() -> Self {
        Self {
            lanes: LaneMode::Overlay,
            follow: true,
            follow_window: DEFAULT_FOLLOW_WINDOW_S,
            view: None,
            cursor_t: None,
            measurement: None,
            data_generation: None,
            pinned_t: None,
            pinned_event: None,
            inspection: None,
            link_status: None,
            selection: None,
            hidden: HashSet::new(),
            manual_y: HashMap::new(),
        }
    }
}

/// Centered call to action shown inside the plot area without bindings.
fn show_empty_bindings(ui: &mut egui::Ui) {
    ui.add_space(crate::design_system::Spacing::GutterLg.points());
    ui.vertical_centered(|ui| {
        ds::empty_state(ui, "No signal bindings. Add signals in Signal Explorer.");
        ds::empty_state(ui, "Drop selected Explorer signals here.");
    });
}

impl PlotState {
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
            numeric_precision: None,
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
    /// No nearest-time or foreign-clock approximation is allowed.
    pub fn focus_frame(&mut self, hub: &SignalHub, event: &Observed<CanFrame>) {
        hub.with_state(|state| {
            self.sync_generation(state.data_generation());
            let time = if self.selection.is_some() {
                state.time_for_selected_event(event, |key| self.includes(key))
            } else {
                state.time_for_event(event)
            };
            if let Some(time) = time {
                let view = self.resolve_view(data_extent(state, self));
                let span = view.1 - view.0;
                self.follow = false;
                self.view = Some((time - span / 2.0, time + span / 2.0));
                self.pinned_t = Some(time);
                self.pinned_event = Some(event.id);
                self.link_status = Some(format!(
                    "Linked raw source {} / sequence {}",
                    event.id.source.get(),
                    event.id.sequence
                ));
            } else {
                self.pinned_t = None;
                self.pinned_event = None;
                self.link_status = Some("Exact decoded sample is not retained.".to_owned());
            }
        });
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

/// Legend line of one signal.
#[derive(Debug)]
pub struct LegendEntry {
    /// Signal identity.
    pub key: SignalKey,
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
}

#[derive(Debug)]
struct RangeSummary {
    statistics: Option<SampleStatistics>,
    invalid: usize,
    outside_extent: bool,
}

impl RangeSamples {
    fn summarize(self) -> RangeSummary {
        RangeSummary {
            statistics: summarize(&self.values).ok(),
            invalid: self.invalid,
            outside_extent: self.outside_extent,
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
    let xcp = state.xcp_catalog();
    for series in state
        .series()
        .iter()
        .filter(|series| plot.includes(&series.meta.key))
    {
        let samples = series.samples();
        if let Some(range) = plot.measurement {
            measurements.push(range_samples(samples, range));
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
        legend.push(LegendEntry {
            key: series.meta.key.clone(),
            color: series.meta.color,
            title: format!(
                "{}.{}{}{}",
                series.meta.message_name,
                series.meta.key.name(),
                unit,
                bus
            ),
            unit: physical_unit.to_owned(),
            readout: shown.map_or_else(
                || "no data".to_owned(),
                |sample| sample_text(series, sample, physical_unit, None),
            ),
            sample: shown.and_then(|sample| Some((sample.event_id()?, sample.t))),
            timestamp: shown.map(|sample| (sample.observation.timestamp, sample.t)),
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
        if plot.measurement.is_some() {
            measurements.push(RangeSamples {
                values: Vec::new(),
                invalid: 0,
                outside_extent: true,
            });
        }
        legend.push(LegendEntry {
            key: meta.key.clone(),
            color: meta.color,
            title: format!(
                "{}.{} · {}",
                meta.message_name,
                meta.key.name(),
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
        });
    }
    Capture {
        view,
        legend,
        windows,
        measurements,
    }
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
            .map(|(color, samples)| {
                let points = decimate(&samples, view.0, view.1, columns);
                let y = points.iter().filter(|point| !is_gap(point)).fold(
                    None,
                    |acc: Option<(f64, f64)>, point| {
                        Some(acc.map_or((point.v, point.v), |(lo, hi)| {
                            (lo.min(point.v), hi.max(point.v))
                        }))
                    },
                );
                Trace { color, points, y }
            })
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

/// Theme-aware signal hue. Light retains the previous palette pending approval
/// of the contrast-corrected V2 candidate; dark uses the V2 reference hues.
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
            ds::checkbox(ui, &mut self.follow, "Follow live").on_hover_text(
                "Keep the right edge at the newest data. Dragging the plot stops following.",
            );
            ui.separator();
            // Segmented pair: the two lane modes touch each other.
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                if ds::toggle_button(ui, self.lanes == LaneMode::Overlay, "Overlay", true)
                    .on_hover_text("Independent signal scales; no shared physical Y axis")
                    .clicked()
                {
                    self.lanes = LaneMode::Overlay;
                }
                if ds::toggle_button(ui, self.lanes == LaneMode::Lanes, "Lanes", true)
                    .on_hover_text("One independent physical scale per signal and bus")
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
                    ui.monospace(window)
                        .on_hover_text("Visible time window. Wheel: zoom · Drag: pan · Click: pin");
                }
            });
        });
        let width = (ui.available_width() - LEFT_MARGIN).max(1.0);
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
            });
        }
        let captured = hub.with_state(|state| {
            self.sync_generation(state.data_generation());
            self.hidden
                .retain(|key| state.selection().iter().any(|meta| &meta.key == key));
            self.manual_y
                .retain(|key, _| state.selection().iter().any(|meta| &meta.key == key));
            if measure_visible {
                self.measurement = Some(self.resolve_view(data_extent(state, self)));
            }
            capture(state, self, self.pinned_t.or(self.cursor_t))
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
        // The plot keeps most of the height; the legend scrolls instead.
        let available = ui.available_height();
        let legend_height = (available * 0.3)
            .min(available - MIN_PLOT_HEIGHT)
            .clamp(24.0, 160.0);
        egui::ScrollArea::vertical()
            .id_salt("plot-legend")
            .max_height(legend_height)
            .show(ui, |ui| {
                for (entry, trace) in frame.legend.iter().zip(&frame.traces) {
                    ui.horizontal_wrapped(|ui| {
                        let mut visible = !self.hidden.contains(&entry.key);
                        if ds::checkbox(ui, &mut visible, "Show").changed() {
                            if visible {
                                self.hidden.remove(&entry.key);
                            } else {
                                self.hidden.insert(entry.key.clone());
                            }
                        }
                        let (swatch, _) =
                            ui.allocate_exact_size(egui::vec2(12.0, 12.0), Sense::hover());
                        ui.painter().rect_filled(
                            swatch,
                            2.0,
                            palette(entry.color, ui.visuals().dark_mode),
                        );
                        ui.label(&entry.title);
                        let marker =
                            crate::design_system::signal_style_for(entry.color, ui.visuals())
                                .marker;
                        if !marker.label().is_empty() {
                            ui.weak(marker.label());
                        }
                        ui.monospace(&entry.readout)
                            .on_hover_text(format!("{} samples retained", entry.samples));
                        if let Some((timestamp, time)) = entry.timestamp {
                            ui.weak(format!(
                                "sample {} s · clock {} · {:?}",
                                format_value(time),
                                timestamp.domain.get(),
                                timestamp.quality
                            ))
                            .on_hover_text(clock_text(timestamp));
                        }
                        if let Some((id, _)) = entry.sample {
                            if ui
                                .add(small_icon_button(ToolbarIcon::Search, "Inspect sample"))
                                .clicked()
                            {
                                self.inspection =
                                    self.data_generation.map(|generation| (generation, id));
                            }
                        }
                        if entry.freshness == Freshness::Stale {
                            ds::status(ui, StatusKind::Warning, "Stale");
                        } else if entry.freshness == Freshness::Unavailable
                            && !entry.readout.eq_ignore_ascii_case("unavailable")
                        {
                            // The readout already says so; never repeat it.
                            ds::status(ui, StatusKind::Warning, "Unavailable");
                        } else if entry.freshness == Freshness::NoData
                            && !entry.readout.eq_ignore_ascii_case("no data")
                        {
                            ds::status(ui, StatusKind::Neutral, "No data");
                        }
                        if let Some((lo, hi)) = self
                            .manual_y
                            .get(&entry.key)
                            .copied()
                            .or_else(|| trace.y.and_then(padded_y_range))
                        {
                            ui.monospace(format!(
                                "Y: {} … {} {}",
                                format_value(lo),
                                format_value(hi),
                                entry.unit
                            ));
                        }
                        ds::menu(ui, "Y scale", |ui| {
                            let mut auto = !self.manual_y.contains_key(&entry.key);
                            ds::checkbox(ui, &mut auto, "Automatic");
                            if auto {
                                self.manual_y.remove(&entry.key);
                            } else {
                                let previous = self
                                    .manual_y
                                    .get(&entry.key)
                                    .copied()
                                    .or_else(|| trace.y.and_then(padded_y_range))
                                    .unwrap_or((0.0, 1.0));
                                let (mut lo, mut hi) = previous;
                                ds::numeric_field(ui, "Minimum", egui::DragValue::new(&mut lo));
                                ds::numeric_field(ui, "Maximum", egui::DragValue::new(&mut hi));
                                if valid_y_range(lo, hi) {
                                    self.manual_y.insert(entry.key.clone(), (lo, hi));
                                } else {
                                    self.manual_y.insert(entry.key.clone(), previous);
                                    ds::status(
                                        ui,
                                        StatusKind::Error,
                                        "Minimum must be below maximum",
                                    );
                                }
                                ui.weak(&entry.unit);
                            }
                        });
                        if entry.invalid > 0 {
                            ui.colored_label(
                                ui.visuals().warn_fg_color,
                                format!("{} non-valid readings", entry.invalid),
                            );
                        }
                        if entry.evicted > 0 {
                            ui.weak(format!("{} older samples evicted", entry.evicted));
                        }
                        if ds::button(ui, ButtonKind::Quiet, "Remove", true).clicked() {
                            self.hidden.remove(&entry.key);
                            self.manual_y.remove(&entry.key);
                            removed.push(entry.key.clone());
                        }
                    });
                }
            });
        if let Some((a, b)) = self.measurement {
            ui.label(format!(
                "A: {} s · B: {} s · Δt (B − A): {} s",
                format_value(a),
                format_value(b),
                format_value(b - a)
            ));
            ui.weak("Retained samples only; arithmetic sample mean; delta = last − first.");
            egui::CollapsingHeader::new("Measurement results")
                .default_open(true)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(120.0)
                        .show(ui, |ui| {
                            for (entry, result) in frame.legend.iter().zip(&frame.measurements) {
                                ui.label(&entry.title);
                                if let Some(stats) = result.statistics {
                                    let delta = stats
                                        .endpoint_difference
                                        .map_or_else(|| "overflow".to_owned(), format_value);
                                    ui.monospace(format!(
                                        "n={} · min={} · max={} · mean={} · Δ={}",
                                        stats.count,
                                        format_value(stats.minimum),
                                        format_value(stats.maximum),
                                        format_value(stats.mean),
                                        delta
                                    ));
                                } else {
                                    ui.label("No valid samples in range");
                                }
                                if result.invalid > 0 {
                                    ui.weak(format!(
                                        "{} non-plottable samples excluded",
                                        result.invalid
                                    ));
                                }
                                if result.outside_extent {
                                    ui.weak("Range extends beyond retained sample extent");
                                }
                            }
                        });
                });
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
        let (outer, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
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
        self.interact(ui, &response, plot, frame.view);
        paint(
            ui,
            plot,
            outer,
            &frame,
            self,
            self.pinned_t.or(self.cursor_t),
        );
        if let Some((a, b)) = self.measurement {
            let painter = ui.painter_at(plot);
            let span = frame.view.1 - frame.view.0;
            for (label, time) in [("A", a), ("B", b)] {
                if (frame.view.0..=frame.view.1).contains(&time) {
                    let x = plot.left() + ((time - frame.view.0) / span) as f32 * plot.width();
                    painter.line_segment(
                        [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
                        Stroke::new(2.0, ui.visuals().selection.stroke.color),
                    );
                    painter.text(
                        Pos2::new(x, plot.bottom() - 3.0),
                        Align2::CENTER_BOTTOM,
                        label,
                        FontId::monospace(12.0),
                        ui.visuals().text_color(),
                    );
                }
            }
        }
        removed
    }

    fn interact(&mut self, ui: &egui::Ui, response: &egui::Response, plot: Rect, view: (f64, f64)) {
        let span = view.1 - view.0;
        if response.double_clicked() {
            self.reset_view();
            return;
        }
        let hover = response.hover_pos().filter(|pos| plot.contains(*pos));
        self.cursor_t = hover
            .map(|pos| view.0 + span * f64::from((pos.x - plot.left()) / plot.width().max(1.0)));
        if response.clicked() && self.cursor_t.is_some() {
            self.pinned_t = self.cursor_t;
            self.pinned_event = None;
            self.link_status = None;
        }
        if let Some(pos) = hover {
            let scroll = ui.input(|input| input.smooth_scroll_delta.y);
            if scroll != 0.0 {
                let anchor = f64::from((pos.x - plot.left()) / plot.width().max(1.0));
                if self.follow {
                    // The right edge stays live; only the window changes.
                    self.follow_window = zoom_follow_window(self.follow_window, scroll);
                } else {
                    self.view = Some(zoom(view, anchor, scroll));
                }
            }
        }
        if response.dragged() {
            let dx = response.drag_delta().x;
            if dx != 0.0 {
                self.follow = false;
                let fraction = -f64::from(dx / plot.width().max(1.0));
                self.view = Some(pan(self.view.unwrap_or(view), fraction));
            }
        }
    }
}

/// Checks a physical axis without accepting non-finite or overflowing spans.
fn valid_y_range(lo: f64, hi: f64) -> bool {
    lo.is_finite() && hi.is_finite() && hi > lo && (hi - lo).is_finite()
}

/// Gives constant traces a finite, non-zero range without changing sample values.
fn padded_y_range((mut lo, mut hi): (f64, f64)) -> Option<(f64, f64)> {
    if (hi - lo).abs() < f64::EPSILON * hi.abs().max(1.0) {
        let pad = (lo.abs() * 0.05).max(0.5);
        lo -= pad;
        hi += pad;
    }
    valid_y_range(lo, hi).then_some((lo, hi))
}

/// Bounds off-screen coordinates before conversion to the native painter's f32.
fn axis_fraction(value: f64, lo: f64, hi: f64) -> f32 {
    ((value - lo) / (hi - lo)).clamp(-4096.0, 4096.0) as f32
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
    let count = visible().count().max(1);
    let gap = 3.0_f32.min(plot.height() / (2.0 * count as f32));
    let lane_height = (plot.height() - gap * (count as f32 - 1.0)) / count as f32;
    for (index, (trace, entry)) in visible().enumerate() {
        let area = match state.lanes {
            LaneMode::Overlay => plot,
            LaneMode::Lanes => {
                let top = plot.top() + index as f32 * (lane_height + gap);
                let lane = Rect::from_min_size(
                    Pos2::new(plot.left(), top),
                    egui::vec2(plot.width(), lane_height),
                );
                if index > 0 {
                    painter.line_segment(
                        [
                            Pos2::new(lane.left(), top - gap / 2.0),
                            Pos2::new(lane.right(), top - gap / 2.0),
                        ],
                        grid,
                    );
                }
                lane
            }
        };
        let Some((lo, hi)) = state
            .manual_y
            .get(&entry.key)
            .copied()
            .or_else(|| trace.y.and_then(padded_y_range))
        else {
            continue;
        };
        let inner = area.shrink2(egui::vec2(0.0, area.height() * 0.05));
        let y_of = |v: f64| inner.bottom() - axis_fraction(v, lo, hi) * inner.height();
        let color = palette(trace.color, visuals.dark_mode);
        if state.lanes == LaneMode::Lanes {
            let middle = inner.center().y;
            painter.line_segment(
                [
                    Pos2::new(inner.left(), middle),
                    Pos2::new(inner.right(), middle),
                ],
                grid,
            );
            painter.text(
                Pos2::new(outer.left() + 2.0, inner.top()),
                Align2::LEFT_TOP,
                format!("{} {}", format_value(hi), entry.unit),
                font.clone(),
                text_color,
            );
            painter.text(
                Pos2::new(outer.left() + 2.0, inner.bottom()),
                Align2::LEFT_BOTTOM,
                format!("{} {}", format_value(lo), entry.unit),
                font.clone(),
                text_color,
            );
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
                    clipped.add(Shape::line(points, Stroke::new(1.5, color)));
                }
            }
        }
    }
    if state.lanes == LaneMode::Overlay {
        // The gutter is narrower than the cue, so it runs vertically along the
        // Y axis and falls back to a short form when the plot is short.
        let galley = |text: &str| painter.layout_no_wrap(text.to_owned(), font.clone(), text_color);
        let mut cue = galley(OVERLAY_Y_CUE);
        if cue.size().x > plot.height() {
            cue = galley(OVERLAY_Y_CUE_SHORT);
        }
        if cue.size().x <= plot.height() {
            let pos = Pos2::new(outer.left() + 2.0, plot.center().y + cue.size().x / 2.0);
            painter.add(
                egui::epaint::TextShape::new(pos, cue, text_color)
                    .with_angle(-std::f32::consts::FRAC_PI_2),
            );
        }
    }
    if let Some(t) = cursor.filter(|t| (t0..=t1).contains(t)) {
        let x = x_of(t);
        let stroke = Stroke::new(1.0, visuals.text_color());
        painter.line_segment(
            [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
            stroke,
        );
        painter.text(
            Pos2::new(x + 4.0, plot.top() + 2.0),
            Align2::LEFT_TOP,
            format!("t = {t:.3} s"),
            font,
            visuals.text_color(),
        );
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
            observation: MeasurementObservation::from_dbc_frame(&event, reading(value)),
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
    fn light_palette_slots_are_distinct_within_the_selection_limit() {
        let colors: std::collections::HashSet<_> =
            (0..16).map(|slot| palette(slot, false)).collect();
        assert_eq!(colors.len(), 16);
    }

    #[test]
    fn dark_palette_matches_the_reference_hues() {
        for slot in 0..16 {
            assert_eq!(
                palette(slot, true),
                crate::design_system::reference_signal_color(slot, false)
            );
        }
    }

    #[test]
    fn plot_session_reset_preserves_preferences_but_not_cursors() {
        let preferences = PlotPreferences {
            lanes: LaneMode::Lanes,
            follow: false,
            follow_window: 12.5,
            numeric_precision: None,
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
        plot.focus_frame(&hub, &event);
        assert_eq!(plot.pinned_event, Some(event.id));
        let linked = hub.with_state(|state| build_frame(state, &plot, 20, plot.pinned_t));
        assert_eq!(linked.legend[0].sample.map(|(id, _)| id), Some(event.id));
        assert_eq!(hub.counters().queue_dropped_frames, 0);
    }
}
