//! XY Plot: signals drawn over another signal instead of over time
//! (REQ-VIEW-004).
//!
//! Signals are rarely sampled at the same moment. Each Y sample gets the X
//! value of its time by a rule the user can see and choose, with how far the
//! two are apart. Without a common clock there is no such value, so nothing
//! is drawn.

use canexus_core::{
    event::RawEventId, measurement::MeasurementObjectKey as SignalKey, time::EventTimestamp,
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ChromeKind, StatusKind},
    TypographyRole,
};
use eframe::egui::{self, Align2, Color32, Pos2, Rect, Sense, Stroke};
use serde::{Deserialize, Serialize};

use crate::{
    plot::{
        axis_fraction, clock_break, format_value, padded_y_range, palette, plottable, telling_end,
        valid_y_range, y_ticks, zoom_values, PlotState, MAX_SPAN_S, MIN_SPAN_S,
    },
    signal_store::{Freshness, Sample, Series, SignalHub, StoreState},
    signals::add_signal_button,
    toolbar_icons::{compact_icon, icon_button, ToolbarIcon},
};

/// Room for the numbers left of and below the drawing area.
const LEFT: f32 = 76.0;
const BOTTOM: f32 = 38.0;
const LANE_GAP: f32 = 8.0;
/// Distance from the pointer at which a point is read out.
const HIT_DISTANCE: f32 = 10.0;
/// Largest gap of X in intervals of X, if the user sets none.
const AUTO_INTERVALS: f64 = 3.0;
/// The same while the interval is not known.
const AUTO_FALLBACK_S: f64 = 1.0;
const MAX_GAP_MS: u32 = 3_600_000;

/// Where the X value of a Y sample comes from.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Pairing {
    /// On the straight line between the X samples before and after it.
    #[default]
    Interpolate,
    /// The last X sample before it.
    Hold,
}

impl Pairing {
    const ALL: [Self; 2] = [Self::Interpolate, Self::Hold];

    #[allow(clippy::trivially_copy_pass_by_ref)] // Signature required by serde.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn name(self) -> &'static str {
        match self {
            Self::Interpolate => "Between the X samples",
            Self::Hold => "Last X sample",
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Interpolate => {
                "X at the time of Y, on the straight line between the X samples before and after it"
            }
            Self::Hold => "For X values without anything between them, such as a gear or a state",
        }
    }
}

/// How an XY Plot combines and draws its signals.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct XyPreferences {
    pub(crate) pairing: Pairing,
    /// X samples further apart have no value between them; `None` follows the
    /// rate of X.
    pub(crate) max_gap_ms: Option<u32>,
    /// Joins the points in the order of time.
    pub(crate) line: bool,
}

impl Default for XyPreferences {
    fn default() -> Self {
        Self {
            pairing: Pairing::default(),
            max_gap_ms: None,
            line: true,
        }
    }
}

impl XyPreferences {
    pub(crate) fn valid(&self) -> bool {
        self.max_gap_ms
            .is_none_or(|ms| (1..=MAX_GAP_MS).contains(&ms))
    }
}

/// One sample; `value` is not a number where there is none.
#[derive(Clone, Copy, Debug)]
struct Reading {
    t: f64,
    value: f64,
    stamp: EventTimestamp,
    event: Option<RawEventId>,
}

impl Reading {
    fn of(sample: &Sample) -> Self {
        Self {
            t: sample.t,
            value: if plottable(sample) {
                sample.value()
            } else {
                f64::NAN
            },
            stamp: sample.observation.timestamp,
            event: sample.event_id(),
        }
    }

    fn same_clock(self, other: Self) -> bool {
        self.stamp.domain == other.stamp.domain && self.stamp.resolution == other.stamp.resolution
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pair {
    x: f64,
    y: f64,
    t: f64,
    /// Time of the next Y sample.
    until: f64,
    /// Time to the nearest X sample.
    apart: f64,
    /// Nothing leads here from the pair before.
    broken: bool,
    event: Option<RawEventId>,
}

#[derive(Debug, Default, PartialEq)]
struct Pairs {
    points: Vec<Pair>,
    /// Y samples without an X value close enough.
    left_out: usize,
    /// Y samples of another clock than X.
    other_clock: usize,
    apart: f64,
}

/// Gap of X above which it has no value, from the samples themselves.
fn automatic_gap(x: &[Reading]) -> f64 {
    let mut steps: Vec<f64> = x.windows(2).map(|two| two[1].t - two[0].t).collect();
    steps.retain(|step| *step > 0.0);
    if steps.is_empty() {
        return AUTO_FALLBACK_S;
    }
    let middle = steps.len() / 2;
    *steps.select_nth_unstable_by(middle, f64::total_cmp).1 * AUTO_INTERVALS
}

/// The X value at the time of `y`, and how far the nearest sample is.
/// `next` is the position of the first X sample after `y`.
fn x_at(
    x: &[Reading],
    next: usize,
    y: Reading,
    pairing: Pairing,
    max_gap: f64,
) -> Option<(f64, f64)> {
    let before = *x.get(next.checked_sub(1)?)?;
    let since = y.t - before.t;
    if since == 0.0 {
        return Some((before.value, 0.0));
    }
    if pairing == Pairing::Hold {
        return (since <= max_gap).then_some((before.value, since));
    }
    let after = *x.get(next)?;
    let gap = after.t - before.t;
    if gap > max_gap || clock_break(before.stamp, after.stamp) {
        return None;
    }
    let value = before.value + (after.value - before.value) * (since / gap);
    Some((value, since.min(after.t - y.t)))
}

/// Gives each Y sample its X value. Both are in the order of time.
fn pair(x: &[Reading], y: &[Reading], pairing: Pairing, max_gap: f64) -> Pairs {
    let mut pairs = Pairs::default();
    let mut next = 0;
    let mut broken = true;
    let mut last: Option<Reading> = None;
    for &sample in y {
        if let Some(pair) = pairs
            .points
            .last_mut()
            .filter(|pair| pair.until.is_infinite())
        {
            pair.until = sample.t;
        }
        while x.get(next).is_some_and(|x| x.t <= sample.t) {
            next += 1;
        }
        broken |= last.is_some_and(|last| clock_break(last.stamp, sample.stamp));
        last = Some(sample);
        if !sample.value.is_finite() {
            broken = true;
            continue;
        }
        let nearest = next.checked_sub(1).or((!x.is_empty()).then_some(0));
        if nearest.is_some_and(|index| !x[index].same_clock(sample)) {
            pairs.other_clock += 1;
            broken = true;
            continue;
        }
        match x_at(x, next, sample, pairing, max_gap) {
            Some((value, apart)) if value.is_finite() => {
                pairs.apart = pairs.apart.max(apart);
                pairs.points.push(Pair {
                    x: value,
                    y: sample.value,
                    t: sample.t,
                    until: f64::INFINITY,
                    apart,
                    broken,
                    event: sample.event,
                });
                broken = false;
            }
            _ => {
                // The next X sample can still come.
                let waiting = pairing == Pairing::Interpolate
                    && next == x.len()
                    && x.last().is_some_and(|x| sample.t - x.t <= max_gap);
                pairs.left_out += usize::from(!waiting);
                broken = true;
            }
        }
    }
    pairs
}

/// A signal of the plot, copied out of the store.
struct Curve {
    key: SignalKey,
    /// End of the name that tells signals apart, and all of it.
    label: String,
    name: String,
    unit: String,
    color: usize,
    latest: String,
    current: bool,
    readings: Vec<Reading>,
    /// Older samples of the shown time are no longer in memory.
    cut: bool,
}

impl Pairs {
    /// The pair that holds at a time.
    fn at(&self, time: f64) -> Option<&Pair> {
        let next = self.points.partition_point(|pair| pair.t <= time);
        let pair = self.points.get(next.checked_sub(1)?)?;
        (time < pair.until).then_some(pair)
    }
}

impl Curve {
    fn title(&self) -> String {
        if self.unit.is_empty() {
            self.label.clone()
        } else {
            format!("{} [{}]", self.label, self.unit)
        }
    }
}

/// Copies the signals under the store lock. The rings bound the size.
fn curves(state: &StoreState, keys: &[SignalKey], from: f64) -> Vec<Curve> {
    let xcp = state.xcp_catalog();
    let one = |key: &SignalKey| {
        let meta = state.selection().iter().find(|meta| meta.key == *key)?;
        // A signal that arrives on several channels is drawn once.
        let series = state.series().iter().find(|one| one.meta.key == *key);
        let unit = xcp
            .iter()
            .find(|meta| meta.key == *key)
            .map_or(meta.unit.clone(), |meta| meta.unit.clone());
        let samples = series.map(Series::samples);
        let readings = samples.map_or_else(Vec::new, |samples| {
            // One more before the range, so its start has an X value.
            let first = samples.partition_point(|sample| sample.t < from);
            let range = first.saturating_sub(1)..samples.len();
            samples.range(range).map(Reading::of).collect()
        });
        let latest = series.and_then(Series::latest);
        let oldest = series.and_then(Series::time_range).map(|range| range.0);
        let name = state.signal_name(key);
        Some(Curve {
            key: key.clone(),
            label: telling_end(&name).to_owned(),
            name: match key.as_dbc() {
                Some(_) => format!("{}.{name}", meta.message_name),
                None => name,
            },
            unit,
            color: series.map_or(meta.color, |series| series.meta.color),
            latest: latest.map_or_else(
                || "no data".to_owned(),
                |sample| format_value(Reading::of(sample).value),
            ),
            current: series.is_some_and(|series| state.freshness(series) == Freshness::Fresh),
            readings,
            cut: series.is_some_and(|series| series.evicted() > 0)
                && oldest.is_some_and(|oldest| oldest > from),
        })
    };
    keys.iter().filter_map(one).collect()
}

/// Shown ranges of the axes after the user zoomed or moved them.
#[derive(Clone, Debug, PartialEq)]
struct Zoom {
    x: (f64, f64),
    /// One for each lane.
    y: Vec<(f64, f64)>,
}

/// View of one XY Plot.
#[derive(Debug, Default)]
pub(crate) struct XyState {
    pub(crate) preferences: XyPreferences,
    zoom: Option<Zoom>,
}

impl XyState {
    pub(crate) fn new(preferences: XyPreferences) -> Self {
        Self {
            preferences,
            zoom: None,
        }
    }
}

/// What the user did.
#[derive(Default)]
pub(crate) struct Actions {
    pub(crate) add: bool,
    pub(crate) removed: Vec<SignalKey>,
    pub(crate) dragged: Option<SignalKey>,
    /// New signal of the X axis.
    pub(crate) x: Option<SignalKey>,
    pub(crate) inspect: Option<(u64, RawEventId)>,
    /// Time of the point under the pointer.
    pub(crate) pointer: Option<f64>,
}

fn range(values: impl Iterator<Item = f64>) -> Option<(f64, f64)> {
    let (lo, hi) = values.fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), value| {
        (lo.min(value), hi.max(value))
    });
    let (lo, hi) = padded_y_range((lo, hi))?;
    let margin = (hi - lo) * 0.07;
    valid_y_range(lo - margin, hi + margin).then_some((lo - margin, hi + margin))
}

/// Signals with the same unit share a scale; each unit has its own drawing
/// area, so no curve is read on the scale of another unit.
fn lanes(curves: &[Curve]) -> Vec<Vec<usize>> {
    let mut lanes: Vec<Vec<usize>> = Vec::new();
    for (index, curve) in curves.iter().enumerate() {
        match lanes
            .iter_mut()
            .find(|lane| curves[lane[0]].unit == curve.unit)
        {
            Some(lane) => lane.push(index),
            None => lanes.push(vec![index]),
        }
    }
    lanes
}

pub(crate) fn show(
    ui: &mut egui::Ui,
    hub: &SignalHub,
    keys: &[SignalKey],
    state: &mut XyState,
    time: &mut PlotState,
    shared: Option<f64>,
) -> Actions {
    design_system::native_scope(ui, |ui| {
        let mut actions = Actions::default();
        toolbar(ui, state, time, &mut actions);
        let (generation, mut curves) = hub.with_state(|store| {
            let newest = store.newest_time().unwrap_or(0.0);
            let from = if time.follow {
                newest - time.follow_window
            } else {
                f64::NEG_INFINITY
            };
            (store.data_generation(), curves(store, keys, from))
        });
        if curves.is_empty() {
            ds::empty_state(
                ui,
                "No signals yet. Choose + Signal, or drop signals from an explorer here. The first one is the X axis.",
            );
            return actions;
        }
        let x = curves.remove(0);
        let max_gap = state
            .preferences
            .max_gap_ms
            .map_or_else(|| automatic_gap(&x.readings), |ms| f64::from(ms) / 1e3);
        let pairs: Vec<Pairs> = curves
            .iter()
            .map(|y| pair(&x.readings, &y.readings, state.preferences.pairing, max_gap))
            .collect();
        egui::ScrollArea::vertical()
            .id_salt("xy-signals")
            .max_height((ui.available_height() * 0.35).max(48.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                signal_row(ui, &x, None, max_gap, &mut actions);
                for (curve, pairs) in curves.iter().zip(&pairs) {
                    signal_row(ui, curve, Some(pairs), max_gap, &mut actions);
                }
            });
        if curves.is_empty() {
            ds::empty_state(
                ui,
                "This signal is the X axis. Add another one, it is drawn over it.",
            );
            return actions;
        }
        if let Some((hit, inspect)) = drawing(ui, &x, &curves, &pairs, state, shared) {
            actions.pointer = Some(hit.t);
            actions.inspect = hit
                .event
                .filter(|_| inspect)
                .map(|event| (generation, event));
        }
        actions
    })
    .inner
}

fn toolbar(ui: &mut egui::Ui, state: &mut XyState, time: &mut PlotState, actions: &mut Actions) {
    ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
        actions.add = add_signal_button(ui);
        ui.separator();
        ds::checkbox(ui, &mut time.follow, "Last")
            .on_hover_text("Show only the newest data. Off: all retained data");
        ui.add_enabled(
            time.follow,
            egui::DragValue::new(&mut time.follow_window)
                .range(MIN_SPAN_S..=MAX_SPAN_S)
                .speed(0.1)
                .suffix(" s"),
        );
        ui.separator();
        let settings = &mut state.preferences;
        ds::form_menu(ui, "Pairs", |ui| {
            ui.label("X value of a Y sample");
            for pairing in Pairing::ALL {
                ui.radio_value(&mut settings.pairing, pairing, pairing.name())
                    .on_hover_text(pairing.hint());
            }
            ui.separator();
            let mut automatic = settings.max_gap_ms.is_none();
            ds::checkbox(ui, &mut automatic, "Largest gap of X from its rate").on_hover_text(
                "Three intervals of X. In a longer gap X has no value, and Y samples are left out",
            );
            if automatic {
                settings.max_gap_ms = None;
            } else {
                let mut gap = settings.max_gap_ms.unwrap_or(100);
                ds::numeric_field(
                    ui,
                    "Largest gap of X",
                    egui::DragValue::new(&mut gap)
                        .range(1..=MAX_GAP_MS)
                        .suffix(" ms"),
                );
                settings.max_gap_ms = Some(gap);
            }
        })
        .response
        .on_hover_text("How samples of different times are combined");
        if ds::toggle_button(ui, settings.line, "Line", true)
            .on_hover_text("Join the points in the order of time")
            .clicked()
        {
            settings.line = !settings.line;
        }
        if ds::button(ui, ds::ButtonKind::Quiet, "Fit", state.zoom.is_some())
            .on_hover_text("Show all points again")
            .on_disabled_hover_text("All points are shown")
            .clicked()
        {
            state.zoom = None;
        }
    });
}

pub(crate) fn time_text(seconds: f64) -> String {
    if seconds < 1.0 {
        format!("{} ms", format_value((seconds * 1e5).round() / 1e2))
    } else {
        format!("{} s", format_value((seconds * 1e2).round() / 1e2))
    }
}

/// What to say about the pairs of a signal, and the explanation.
fn pairs_text(pairs: &Pairs, max_gap: f64) -> (StatusKind, String, String) {
    if pairs.points.is_empty() && pairs.other_clock > 0 {
        return (
            StatusKind::Error,
            "Another clock than X: not drawn".to_owned(),
            "The times of the two signals cannot be compared, so no value of X belongs to a value of this signal.".to_owned(),
        );
    }
    if pairs.points.is_empty() && pairs.left_out == 0 {
        return (
            StatusKind::Neutral,
            "no pairs yet".to_owned(),
            String::new(),
        );
    }
    let mut text = format!("{} pairs, ", pairs.points.len());
    if pairs.apart > 0.0 {
        text.push_str(&format!("up to {} apart", time_text(pairs.apart)));
    } else {
        text.push_str("sampled together");
    }
    let mut hover =
        "Largest time between a value of this signal and the nearest sample of X.".to_owned();
    let mut kind = StatusKind::Neutral;
    let left_out = pairs.left_out + pairs.other_clock;
    if left_out > 0 {
        text.push_str(&format!(" · {left_out} left out"));
        hover.push_str(&format!(
            "\nLeft out: X has no value then, its samples are missing or more than {} apart.",
            time_text(max_gap)
        ));
        if left_out > pairs.points.len() / 10 {
            kind = StatusKind::Warning;
        }
    }
    if pairs.other_clock > 0 {
        hover.push_str("\nSome samples have another clock than X.");
    }
    (kind, text, hover)
}

/// One line for a signal; the X axis has no `pairs`.
fn signal_row(
    ui: &mut egui::Ui,
    curve: &Curve,
    pairs: Option<&Pairs>,
    max_gap: f64,
    actions: &mut Actions,
) {
    ui.push_id(&curve.key, |ui| {
        ui.horizontal(|ui| {
            let (mark, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), Sense::hover());
            if pairs.is_some() {
                let color = palette(curve.color, ui.visuals().dark_mode);
                ui.painter().rect_filled(mark.shrink(2.0), 2.0, color);
            } else {
                let font = TypographyRole::MonoMd.font();
                let color = ui.visuals().text_color();
                ui.painter()
                    .text(mark.center(), Align2::CENTER_CENTER, "X", font, color);
            }
            let name = ui
                .add(
                    egui::Label::new(curve.title())
                        .selectable(false)
                        .sense(Sense::click_and_drag()),
                )
                .on_hover_text(format!(
                    "{}\n{}\nDrag to another display to move; hold Ctrl to copy",
                    curve.name,
                    if pairs.is_some() {
                        "Drawn over the X axis"
                    } else {
                        "X axis"
                    }
                ));
            if name.drag_started() {
                actions.dragged = Some(curve.key.clone());
            }
            let latest = egui::RichText::new(&curve.latest).font(TypographyRole::MonoMd.font());
            ui.label(if curve.current {
                latest.strong()
            } else {
                latest.weak()
            });
            let menu = |ui: &mut egui::Ui, actions: &mut Actions| {
                if ui
                    .add_enabled(
                        pairs.is_some(),
                        icon_button(ToolbarIcon::Plot, "Use as X axis"),
                    )
                    .on_disabled_hover_text("This signal is the X axis")
                    .clicked()
                {
                    actions.x = Some(curve.key.clone());
                    ui.close();
                }
                if ui
                    .add(icon_button(ToolbarIcon::Delete, "Remove"))
                    .on_hover_text("Remove this signal from the plot")
                    .clicked()
                {
                    actions.removed.push(curve.key.clone());
                    ui.close();
                }
            };
            ds::context_menu(&name, |ui| menu(ui, actions));
            let more = compact_icon(
                ui,
                ToolbarIcon::More,
                &format!("Actions for {}", curve.name),
                "Actions",
            );
            egui::Popup::menu(&more).show(|ui| menu(ui, actions));
            if let Some(pairs) = pairs {
                let (kind, mut text, mut hover) = pairs_text(pairs, max_gap);
                if curve.cut {
                    text.push_str(" · older ones not in memory");
                    hover.push_str("\nThe signal store keeps only the newest samples of each signal. A recording has all of them.");
                }
                let color = match kind {
                    StatusKind::Neutral => ui.visuals().weak_text_color(),
                    kind => kind.foreground(ui.visuals()),
                };
                let label =
                    ui.add(egui::Label::new(egui::RichText::new(text).color(color)).truncate());
                if !hover.is_empty() {
                    label.on_hover_text(hover);
                }
            }
        });
    });
}

/// Areas and scales of what is drawn.
struct Axes {
    x: (f64, f64),
    /// Area and scale of each lane.
    lanes: Vec<(Rect, (f64, f64))>,
}

impl Axes {
    fn point(&self, lane: usize, x: f64, y: f64) -> Pos2 {
        let (area, (lo, hi)) = self.lanes[lane];
        Pos2::new(
            area.left() + axis_fraction(x, self.x.0, self.x.1) * area.width(),
            area.bottom() - axis_fraction(y, lo, hi) * area.height(),
        )
    }
}

/// Draws the points, with marks at the `shared` time. Returns the point under
/// the pointer and whether the user wants to see it in the Trace.
fn drawing(
    ui: &mut egui::Ui,
    x: &Curve,
    curves: &[Curve],
    pairs: &[Pairs],
    state: &mut XyState,
    shared: Option<f64>,
) -> Option<(Pair, bool)> {
    let outer = ui.available_rect_before_wrap();
    let plot = Rect::from_min_max(
        outer.min + egui::vec2(LEFT, 4.0),
        outer.max - egui::vec2(4.0, BOTTOM),
    );
    let response = ui.allocate_rect(outer, Sense::click_and_drag());
    if !plot.is_positive() {
        return None;
    }
    let points: usize = pairs.iter().map(|pairs| pairs.points.len()).sum();
    response.widget_info(|| {
        let names: Vec<_> = curves.iter().map(Curve::title).collect();
        let text = format!("{} over {}: {points} points", names.join(", "), x.title());
        egui::WidgetInfo::labeled(egui::Role::Image, true, text)
    });
    let lanes = lanes(curves);
    if state
        .zoom
        .as_ref()
        .is_some_and(|zoom| zoom.y.len() != lanes.len())
    {
        state.zoom = None;
    }
    let all = pairs.iter().flat_map(|pairs| &pairs.points);
    let fitted = Zoom {
        x: range(all.map(|pair| pair.x)).unwrap_or((0.0, 1.0)),
        y: lanes
            .iter()
            .map(|lane| {
                let values = lane.iter().flat_map(|&index| &pairs[index].points);
                range(values.map(|pair| pair.y)).unwrap_or((0.0, 1.0))
            })
            .collect(),
    };
    let shown = state.zoom.clone().unwrap_or(fitted);
    #[allow(clippy::cast_precision_loss)]
    let count = lanes.len() as f32;
    let height = ((plot.height() - LANE_GAP * (count - 1.0)) / count).max(1.0);
    let axes = Axes {
        x: shown.x,
        lanes: shown
            .y
            .iter()
            .enumerate()
            .map(|(index, scale)| {
                #[allow(clippy::cast_precision_loss)]
                let top = plot.top() + index as f32 * (height + LANE_GAP);
                let area = Rect::from_min_size(
                    Pos2::new(plot.left(), top),
                    egui::vec2(plot.width(), height),
                );
                (area, *scale)
            })
            .collect(),
    };
    zoom(ui, &response, &axes, shown, state);

    let painter = ui.painter_at(outer);
    let tokens = design_system::theme_for(ui.visuals());
    let dark = ui.visuals().dark_mode;
    let surface = tokens.surface_container_lowest;
    for (lane, (area, _)) in lanes.iter().zip(&axes.lanes) {
        painter.rect_filled(*area, 0.0, surface);
        let title = match lane.as_slice() {
            [one] => curves[*one].title(),
            [first, ..] => match curves[*first].unit.as_str() {
                "" => "no unit".to_owned(),
                unit => unit.to_owned(),
            },
            [] => String::new(),
        };
        scales(&painter, outer, &axes, *area, &title, &tokens);
    }
    let bottom = Pos2::new(plot.center().x, outer.bottom() - 2.0);
    let font = TypographyRole::MonoSm.font();
    let color = tokens.on_surface_variant;
    painter.text(bottom, Align2::CENTER_BOTTOM, x.title(), font, color);
    if points == 0 {
        let font = TypographyRole::BodyMd.font();
        let text = "No pairs to draw";
        painter.text(plot.center(), Align2::CENTER_CENTER, text, font, color);
        return None;
    }
    for (lane, members) in lanes.iter().enumerate() {
        let painter = painter.with_clip_rect(axes.lanes[lane].0);
        for &index in members {
            let color = palette(curves[index].color, dark);
            let places = pairs[index]
                .points
                .iter()
                .map(|pair| (axes.point(lane, pair.x, pair.y), pair.broken));
            curve(&painter, places, state.preferences.line, color);
            if let Some(last) = pairs[index].points.last() {
                // Where the signals are now.
                let at = axes.point(lane, last.x, last.y);
                painter.circle(at, 5.0, color, Stroke::new(2.0, surface));
            }
        }
    }
    let ring = Stroke::new(2.0, tokens.on_surface);
    if let Some(time) = shared {
        for (lane, members) in lanes.iter().enumerate() {
            let area = axes.lanes[lane].0;
            let painter = painter.with_clip_rect(area);
            for pair in members.iter().filter_map(|&index| pairs[index].at(time)) {
                painter.circle_stroke(axes.point(lane, pair.x, pair.y), 7.0, ring);
            }
        }
        let at = Pos2::new(plot.right(), outer.bottom() - 2.0);
        let font = TypographyRole::MonoSm.font();
        let text = format!("t = {time:.3} s");
        painter.text(at, Align2::RIGHT_BOTTOM, text, font, tokens.on_surface);
    }
    let (lane, index, hit) = nearest(&response, &axes, &lanes, pairs)?;
    let at = axes.point(lane, hit.x, hit.y);
    painter.circle_stroke(at, 7.0, ring);
    let inspect = response.double_clicked();
    let y = &curves[index];
    let value =
        |curve: &Curve, value| format!("{} = {} {}", curve.label, format_value(value), curve.unit);
    let apart = if hit.apart == 0.0 {
        "Both sampled at the same time".to_owned()
    } else {
        format!("Nearest sample of X {} away", time_text(hit.apart))
    };
    let mut text = format!(
        "{}\n{}\nat {:.4} s\n{apart}",
        value(x, hit.x),
        value(y, hit.y),
        hit.t
    );
    if hit.event.is_some() {
        text.push_str("\nDouble-click: show the frame in the Trace");
    }
    response.on_hover_text_at_pointer(text);
    Some((hit, inspect))
}

/// The point under the pointer: its lane, its signal and the pair.
fn nearest(
    response: &egui::Response,
    axes: &Axes,
    lanes: &[Vec<usize>],
    pairs: &[Pairs],
) -> Option<(usize, usize, Pair)> {
    let pointer = response.hover_pos()?;
    let lane = axes
        .lanes
        .iter()
        .position(|(area, _)| area.contains(pointer))?;
    lanes[lane]
        .iter()
        .flat_map(|&index| pairs[index].points.iter().map(move |pair| (index, pair)))
        .map(|(index, pair)| {
            let distance = axes.point(lane, pair.x, pair.y).distance(pointer);
            (distance, index, pair)
        })
        .filter(|(distance, ..)| *distance <= HIT_DISTANCE)
        .min_by(|one, other| one.0.total_cmp(&other.0))
        .map(|(_, index, pair)| (lane, index, *pair))
}

/// Applies the wheel, dragging and the double click beside a point.
fn zoom(
    ui: &egui::Ui,
    response: &egui::Response,
    axes: &Axes,
    mut shown: Zoom,
    state: &mut XyState,
) {
    let mut changed = false;
    if response.dragged() {
        let delta = response.drag_delta();
        let lane = response.interact_pointer_pos().and_then(|pointer| {
            axes.lanes
                .iter()
                .position(|(area, _)| area.y_range().contains(pointer.y))
        });
        if let Some(lane) = lane.filter(|_| delta != egui::Vec2::ZERO) {
            let area = axes.lanes[lane].0;
            let moved = |(lo, hi): (f64, f64), share: f32| {
                let by = (hi - lo) * f64::from(share);
                (lo + by, hi + by)
            };
            shown.x = moved(shown.x, -delta.x / area.width());
            shown.y[lane] = moved(shown.y[lane], delta.y / area.height());
            changed = true;
        }
    }
    let scroll = ui.input(|input| input.smooth_scroll_delta.y);
    if let Some(pointer) = response.hover_pos().filter(|_| scroll != 0.0) {
        let lane = axes
            .lanes
            .iter()
            .position(|(area, _)| area.y_range().contains(pointer.y));
        let area = axes.lanes[lane.unwrap_or(0)].0;
        // On the numbers of an axis only that axis changes.
        if pointer.x >= area.left() {
            let anchor = f64::from((pointer.x - area.left()) / area.width());
            if let Some(range) = zoom_values(shown.x, anchor, scroll) {
                shown.x = range;
                changed = true;
            }
        }
        if let Some(lane) = lane {
            let anchor = f64::from((area.bottom() - pointer.y) / area.height());
            if let Some(range) = zoom_values(shown.y[lane], anchor, scroll) {
                shown.y[lane] = range;
                changed = true;
            }
        }
    }
    if changed && valid_y_range(shown.x.0, shown.x.1) {
        state.zoom = Some(shown);
        ui.ctx().request_repaint();
    }
}

/// Grid, numbers and title of a lane, and the numbers of X below the last.
fn scales(
    painter: &egui::Painter,
    outer: Rect,
    axes: &Axes,
    area: Rect,
    title: &str,
    tokens: &design_system::ThemeTokens,
) {
    let grid = Stroke::new(1.0, tokens.outline_variant);
    let color = tokens.on_surface_variant;
    let font = TypographyRole::MonoSm.font();
    let last = axes.lanes.last().is_some_and(|lane| lane.0 == area);
    let (lo, hi) = axes.x;
    for (value, text) in y_ticks(lo, hi, area.width(), 90.0) {
        let x = area.left() + axis_fraction(value, lo, hi) * area.width();
        painter.vline(x, area.y_range(), grid);
        if last {
            let at = Pos2::new(x, area.bottom() + 3.0);
            painter.text(at, Align2::CENTER_TOP, text, font.clone(), color);
        }
    }
    let scale = axes.lanes.iter().find(|lane| lane.0 == area);
    let (lo, hi) = scale.map_or((0.0, 1.0), |lane| lane.1);
    for (value, text) in y_ticks(lo, hi, area.height(), 32.0) {
        let y = area.bottom() - axis_fraction(value, lo, hi) * area.height();
        painter.hline(area.x_range(), y, grid);
        let at = Pos2::new(area.left() - 6.0, y);
        painter.text(at, Align2::RIGHT_CENTER, text, font.clone(), color);
    }
    painter.rect_stroke(area, 2.0, grid, egui::StrokeKind::Inside);
    let title = painter.layout_no_wrap(title.to_owned(), font, color);
    if title.size().x <= area.height() {
        let at = Pos2::new(outer.left() + 2.0, area.center().y + title.size().x / 2.0);
        painter.add(
            egui::epaint::TextShape::new(at, title, color).with_angle(-std::f32::consts::FRAC_PI_2),
        );
    }
}

/// Draws the points of a signal. A point on the place of the one before it
/// changes nothing that can be seen.
fn curve(
    painter: &egui::Painter,
    places: impl Iterator<Item = (Pos2, bool)>,
    line: bool,
    color: Color32,
) {
    let mut part: Vec<Pos2> = Vec::new();
    let finish = |part: &mut Vec<Pos2>| match part.as_slice() {
        [] => {}
        [only] => {
            painter.circle_filled(*only, 2.0, color);
            part.clear();
        }
        _ => {
            let stroke = Stroke::new(2.0, color);
            painter.add(egui::Shape::line(std::mem::take(part), stroke));
        }
    };
    for (at, broken) in places {
        if broken || !line {
            finish(&mut part);
        }
        if part.last().is_none_or(|last| last.distance(at) >= 0.5) {
            part.push(at);
        }
    }
    finish(&mut part);
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::time::{
        ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution,
    };

    fn on_clock(clock: u64, samples: &[(f64, f64)]) -> Vec<Reading> {
        let one = |&(t, value): &(f64, f64)| Reading {
            t,
            value,
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            stamp: EventTimestamp::new(
                (t * 1e9) as u64,
                ClockDomainId::new(clock),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            event: None,
        };
        samples.iter().map(one).collect()
    }

    fn points(pairs: &Pairs) -> Vec<(f64, f64)> {
        pairs.points.iter().map(|pair| (pair.x, pair.y)).collect()
    }

    #[test]
    fn x_is_taken_at_the_time_of_y() {
        let x = on_clock(1, &[(0.0, 0.0), (1.0, 10.0), (2.0, 30.0)]);
        let y = on_clock(1, &[(0.25, 1.0), (1.0, 2.0), (1.5, 3.0), (2.5, 4.0)]);
        let pairs = pair(&x, &y, Pairing::Interpolate, 1.5);
        assert_eq!(points(&pairs), [(2.5, 1.0), (10.0, 2.0), (20.0, 3.0)]);
        assert_eq!(pairs.apart, 0.5);
        // The next X sample can still come, so nothing is missing yet.
        assert_eq!(pairs.left_out, 0);
        let pairs = pair(&x, &y, Pairing::Hold, 1.5);
        let expected = [(0.0, 1.0), (10.0, 2.0), (10.0, 3.0), (30.0, 4.0)];
        assert_eq!(points(&pairs), expected);
        assert_eq!(pairs.apart, 0.5);
        let y_at = |time| pairs.at(time).map(|pair| pair.y);
        assert_eq!(
            [0.1, 0.25, 1.4, 9.0].map(y_at),
            [None, Some(1.0), Some(2.0), Some(4.0)]
        );
    }

    #[test]
    fn a_gap_of_x_has_no_values_and_breaks_the_line() {
        let x = on_clock(1, &[(0.0, 0.0), (1.0, 1.0), (5.0, 5.0), (6.0, 6.0)]);
        let y = on_clock(1, &[(0.5, 1.0), (3.0, 2.0), (5.5, 3.0), (9.0, 4.0)]);
        for pairing in Pairing::ALL {
            let pairs = pair(&x, &y, pairing, 1.5);
            assert_eq!(pairs.points.len(), 2, "{pairing:?}");
            assert!(pairs.points[1].broken);
            assert_eq!(pairs.left_out, 2);
            assert!(pairs.at(2.9).is_some());
            assert!(pairs.at(3.1).is_none(), "left out");
        }
        // An unusable X or Y value is a gap as well.
        let x = on_clock(1, &[(0.0, 0.0), (1.0, f64::NAN), (2.0, 2.0)]);
        let y = on_clock(1, &[(0.0, 1.0), (1.5, 1.0), (2.0, f64::NAN), (2.0, 1.0)]);
        let pairs = pair(&x, &y, Pairing::Interpolate, 1.5);
        assert_eq!(points(&pairs), [(0.0, 1.0), (2.0, 1.0)]);
        assert!(pairs.points[1].broken);
        assert_eq!(pairs.left_out, 1);
    }

    #[test]
    fn signals_of_different_clocks_are_never_paired() {
        let x = on_clock(1, &[(0.0, 0.0), (1.0, 1.0)]);
        let y = on_clock(2, &[(0.0, 1.0), (0.5, 2.0)]);
        for pairing in Pairing::ALL {
            let pairs = pair(&x, &y, pairing, 1.5);
            assert!(pairs.points.is_empty());
            assert_eq!(pairs.other_clock, 2);
            let (kind, text, _) = pairs_text(&pairs, 1.5);
            assert_eq!(kind, StatusKind::Error);
            assert_eq!(text, "Another clock than X: not drawn");
        }
        assert!(pair(&[], &y, Pairing::Hold, 1.0).points.is_empty());
    }

    #[test]
    fn the_largest_gap_follows_the_rate_of_x() {
        let x = on_clock(1, &[(0.0, 0.0), (0.1, 0.0), (0.2, 0.0), (5.0, 0.0)]);
        assert!((automatic_gap(&x) - 0.3).abs() < 1e-9);
        assert_eq!(automatic_gap(&x[..1]), AUTO_FALLBACK_S);
        assert!(XyPreferences::default().valid());
        let none = XyPreferences {
            max_gap_ms: Some(0),
            ..XyPreferences::default()
        };
        assert!(!none.valid());
    }

    #[test]
    fn what_was_left_out_is_said() {
        let x = on_clock(1, &[(0.0, 0.0), (1.0, 1.0), (9.0, 1.0)]);
        let y = on_clock(1, &[(0.5, 1.0), (4.0, 2.0)]);
        let pairs = pair(&x, &y, Pairing::Interpolate, 2.0);
        let (kind, text, hover) = pairs_text(&pairs, 2.0);
        assert_eq!(kind, StatusKind::Warning);
        assert_eq!(text, "1 pairs, up to 500 ms apart · 1 left out");
        assert!(hover.contains("more than 2 s apart"));
    }

    #[test]
    fn each_unit_has_its_own_scale() {
        let curve = |unit: &str| Curve {
            key: SignalKey::dbc(
                canexus_core::dbc::DbcSourceId::new(1),
                canexus_core::can::CanId::standard(1).unwrap(),
                unit.into(),
            ),
            label: String::new(),
            name: String::new(),
            unit: unit.into(),
            color: 0,
            latest: String::new(),
            current: true,
            readings: Vec::new(),
            cut: false,
        };
        let curves = [curve("rpm"), curve("V"), curve("rpm"), curve("")];
        assert_eq!(lanes(&curves), [vec![0, 2], vec![1], vec![3]]);
        assert_eq!(range([].into_iter()), None);
        let (lo, hi) = range([5.0, 5.0].into_iter()).unwrap();
        assert!(lo < 5.0 && hi > 5.0);
    }
}
