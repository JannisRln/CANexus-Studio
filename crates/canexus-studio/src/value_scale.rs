//! Scale and thresholds of a value in a Numeric Display, its bar, and the
//! dialog that changes them (REQ-VIEW-002).

use canexus_core::measurement::MeasurementObjectKey as SignalKey;
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::{
    dbc_library::DbcSlot,
    parameter_set_menu::{entered, safe_button},
    plot::format_value,
    project_pages::limits,
};

/// Height of a bar in logical points.
const HEIGHT: f32 = 8.0;

/// Range of a bar and the thresholds of a value. A value at a threshold is
/// still inside.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ValueScale {
    pub(crate) from: f64,
    pub(crate) to: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error_below: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) warning_below: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) warning_above: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error_above: Option<f64>,
}

impl ValueScale {
    fn new(from: f64, to: f64) -> Self {
        Self {
            from,
            to,
            error_below: None,
            warning_below: None,
            warning_above: None,
            error_above: None,
        }
    }

    /// Thresholds in the order they must have on the scale.
    fn thresholds(self) -> [(Option<f64>, StatusKind); 4] {
        [
            (self.error_below, StatusKind::Error),
            (self.warning_below, StatusKind::Warning),
            (self.warning_above, StatusKind::Warning),
            (self.error_above, StatusKind::Error),
        ]
    }

    /// What is wrong with the scale, in words.
    fn problem(self) -> Option<&'static str> {
        if !(self.to - self.from).is_finite() || self.from >= self.to {
            return Some("The scale must end above its start");
        }
        let set: Vec<f64> = self.thresholds().into_iter().filter_map(|t| t.0).collect();
        if set.iter().any(|at| !(self.from..=self.to).contains(at)) {
            return Some("The thresholds must be on the scale");
        }
        if set.is_sorted() {
            None
        } else {
            Some("Order: error below, warning below, warning above, error above")
        }
    }

    pub(crate) fn valid(self) -> bool {
        self.problem().is_none()
    }

    /// The threshold a value has passed, and what to say about it.
    pub(crate) fn passed(self, value: f64) -> Option<(StatusKind, String)> {
        let below = |at: Option<f64>| at.filter(|at| value < *at).map(|at| ("Below", at));
        let above = |at: Option<f64>| at.filter(|at| value > *at).map(|at| ("Above", at));
        let error = below(self.error_below).or(above(self.error_above));
        let warning = below(self.warning_below).or(above(self.warning_above));
        let (kind, (side, at)) = error
            .map(|error| (StatusKind::Error, error))
            .or(warning.map(|warning| (StatusKind::Warning, warning)))?;
        Some((kind, format!("{side} {}", format_value(at))))
    }

    /// Place of a value on the scale from 0 to 1; the ends hold what is
    /// outside.
    fn share(self, value: f64) -> f32 {
        #[allow(clippy::cast_possible_truncation)]
        let share = ((value - self.from) / (self.to - self.from)) as f32;
        share.clamp(0.0, 1.0)
    }

    /// The scale in words, for a hint and for a screen reader.
    fn text(self, unit: &str) -> String {
        let number = |value| match unit {
            "" => format_value(value),
            unit => format!("{} {unit}", format_value(value)),
        };
        let mut text = format!("Scale {} to {}", format_value(self.from), number(self.to));
        for (at, name) in [
            (self.error_below, "Error below"),
            (self.warning_below, "Warning below"),
            (self.warning_above, "Warning above"),
            (self.error_above, "Error above"),
        ] {
            if let Some(at) = at {
                text.push_str(&format!("\n{name} {}", number(at)));
            }
        }
        text
    }
}

/// Range the database or the project declares for a signal.
pub(crate) fn declared(key: &SignalKey, slots: &[DbcSlot]) -> Option<ValueScale> {
    let (from, to) = if let Some(dbc) = key.as_dbc() {
        let slot = slots.iter().find(|slot| slot.entry.id == dbc.dbc)?;
        let mut messages = slot.entry.messages.iter();
        let message = &messages.find(|one| one.can_id == dbc.message)?.message;
        let signal = message.signals.iter().find(|one| one.name == dbc.signal)?;
        (signal.minimum, signal.maximum)
    } else {
        // Limits are stored values, shown is the converted one.
        let key = key.as_xcp()?;
        let limits = limits::of(key)?.ok()?;
        let ends = (limits.min?, limits.max?);
        match limits::conversion_of(key) {
            None => ends,
            Some(conversion) => {
                let conversion = conversion.ok()?;
                let one = conversion.to_physical(ends.0);
                let other = conversion.to_physical(ends.1);
                (one.min(other), one.max(other))
            }
        }
    };
    Some(ValueScale::new(from, to)).filter(|scale| scale.valid())
}

/// Draws the bar of a value. `value` is `None` without a usable one; a value
/// that is not current is gray.
pub(crate) fn bar(
    ui: &mut egui::Ui,
    width: f32,
    scale: ValueScale,
    value: Option<f64>,
    current: bool,
    unit: &str,
) {
    let height = ds::table_row_content_height(ui);
    let size = egui::vec2(width, height);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    let mut text = scale.text(unit);
    match value {
        Some(value) if value > scale.to => text.push_str("\nThe value is above the scale"),
        Some(value) if value < scale.from => text.push_str("\nThe value is below the scale"),
        _ => {}
    }
    if ui.is_rect_visible(rect) {
        let track = egui::Rect::from_center_size(rect.center(), egui::vec2(width, HEIGHT));
        let visuals = ui.visuals();
        let painter = ui.painter_at(rect);
        let at = |value: f64| track.left() + scale.share(value) * track.width();
        let radius = 2.0;
        painter.rect_filled(track, radius, StatusKind::Neutral.container(visuals).0);
        if let Some(value) = value {
            // From zero if the scale has it, so a sign can be seen.
            let start = at(0.0);
            let end = at(value);
            let fill =
                egui::Rect::from_x_y_ranges(start.min(end)..=start.max(end), track.y_range());
            let color = if !current {
                visuals.weak_text_color()
            } else {
                let kind = scale
                    .passed(value)
                    .map_or(StatusKind::Info, |passed| passed.0);
                kind.foreground(visuals)
            };
            painter.rect_filled(fill, radius, color);
            // A value at zero or at the start still has a place.
            painter.vline(end, track.y_range(), egui::Stroke::new(2.0, color));
        }
        if scale.from < 0.0 && scale.to > 0.0 {
            let line = egui::Stroke::new(1.0, visuals.weak_text_color());
            painter.vline(at(0.0), track.y_range(), line);
        }
        for (threshold, kind) in scale.thresholds() {
            if let Some(threshold) = threshold {
                let line = egui::Stroke::new(2.0, kind.foreground(visuals));
                painter.vline(at(threshold), track.y_range().expand(3.0), line);
            }
        }
        let outline = egui::Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color);
        painter.rect_stroke(track, radius, outline, egui::StrokeKind::Inside);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &text));
    response.on_hover_text(text);
}

/// Typed texts of the dialog, in the order of [`FIELDS`].
type Fields = [String; 6];

const FIELDS: [&str; 6] = [
    "Scale from",
    "Scale to",
    "Error below",
    "Warning below",
    "Warning above",
    "Error above",
];

fn fields_of(scale: Option<ValueScale>) -> Fields {
    let Some(scale) = scale else {
        return Fields::default();
    };
    [
        Some(scale.from),
        Some(scale.to),
        scale.error_below,
        scale.warning_below,
        scale.warning_above,
        scale.error_above,
    ]
    .map(|value| value.map_or_else(String::new, |value| value.to_string()))
}

/// The typed scale, or what is wrong with it.
fn read(fields: &Fields) -> Result<ValueScale, String> {
    let mut numbers = [None; 6];
    for ((number, text), name) in numbers.iter_mut().zip(fields).zip(FIELDS) {
        *number = limits::parse(text).map_err(|()| format!("{name}: enter a number"))?;
    }
    let [Some(from), Some(to), error_below, warning_below, warning_above, error_above] = numbers
    else {
        return Err("Enter the start and the end of the scale".to_owned());
    };
    let scale = ValueScale {
        from,
        to,
        error_below,
        warning_below,
        warning_above,
        error_above,
    };
    scale.problem().map_or(Ok(scale), |why| Err(why.to_owned()))
}

/// The open dialog of one table.
#[derive(Clone, Debug)]
pub(crate) struct Dialog {
    pub(crate) key: SignalKey,
    name: String,
    /// What the project has, and the texts the dialog started with.
    saved: Option<ValueScale>,
    start: Fields,
    fields: Fields,
    focus: bool,
}

/// What the dialog did in this frame.
pub(crate) enum Step {
    Open,
    Closed,
    /// The new scale of the signal; `None` removes its own one.
    Changed(Option<ValueScale>),
}

impl Dialog {
    /// `declared` is the range used without an own scale.
    pub(crate) fn new(
        key: SignalKey,
        name: String,
        saved: Option<ValueScale>,
        declared: Option<ValueScale>,
    ) -> Self {
        let start = fields_of(saved.or(declared));
        Self {
            key,
            name,
            saved,
            fields: start.clone(),
            start,
            focus: true,
        }
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context) -> Step {
        let mut step = Step::Open;
        let id = egui::Id::unique("value-scale-dialog");
        let modal = ds::dialog(ctx, id, "Scale and thresholds", |ui| {
            design_system::native_scope(ui, |ui| {
                ui.set_width(320.0);
                ui.add(egui::Label::new(egui::RichText::new(&self.name).strong()).truncate())
                    .on_hover_text(&self.name);
                let mut enter = false;
                for (name, text) in FIELDS.into_iter().zip(&mut self.fields) {
                    let hint = if name.starts_with("Scale") {
                        ""
                    } else {
                        "none"
                    };
                    let edit = egui::TextEdit::singleline(text)
                        .hint_text(hint)
                        .char_limit(32);
                    let field = ds::text_field(ui, name, edit, false);
                    if std::mem::take(&mut self.focus) {
                        field.request_focus();
                    }
                    enter |= entered(ui, &field);
                }
                let scale = read(&self.fields);
                match &scale {
                    Ok(_) => ui.weak("Only the display changes, nothing is written to the ECU."),
                    Err(reason) => ds::status(ui, StatusKind::Error, reason),
                };
                ui.horizontal(|ui| {
                    if safe_button(ui, "Cancel") {
                        step = Step::Closed;
                    }
                    if ds::button(ui, ButtonKind::Secondary, "Remove", self.saved.is_some())
                        .on_hover_text("Use the range of the database again, without thresholds")
                        .on_disabled_hover_text("There is nothing to remove")
                        .clicked()
                    {
                        step = Step::Changed(None);
                    }
                    let ready = scale.as_ref().is_ok_and(|new| Some(*new) != self.saved);
                    let apply = ds::button(ui, ButtonKind::Primary, "Apply", ready).clicked();
                    if let (true, Ok(scale)) = (ready && (apply || enter), scale) {
                        step = Step::Changed(Some(scale));
                    }
                });
            });
        });
        // A click beside the dialog or Escape must not lose typed values.
        if matches!(step, Step::Open) && self.fields == self.start && modal.should_close() {
            return Step::Closed;
        }
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine_speed() -> ValueScale {
        ValueScale {
            error_below: Some(300.0),
            warning_below: Some(600.0),
            warning_above: Some(6000.0),
            error_above: Some(7000.0),
            ..ValueScale::new(0.0, 8000.0)
        }
    }

    #[test]
    fn a_value_passes_the_nearest_threshold_beyond_it() {
        let scale = engine_speed();
        let of = |value| scale.passed(value);
        assert_eq!(of(3000.0), None);
        // At the threshold is still inside.
        assert_eq!(of(6000.0), None);
        assert_eq!(of(6000.5), Some((StatusKind::Warning, "Above 6000".into())));
        assert_eq!(of(7000.0), Some((StatusKind::Warning, "Above 6000".into())));
        assert_eq!(of(9000.0), Some((StatusKind::Error, "Above 7000".into())));
        assert_eq!(of(599.0), Some((StatusKind::Warning, "Below 600".into())));
        assert_eq!(of(0.0), Some((StatusKind::Error, "Below 300".into())));
        assert_eq!(of(f64::NAN), None);
    }

    #[test]
    fn the_bar_ends_where_the_scale_ends() {
        let scale = engine_speed();
        assert_eq!(scale.share(4000.0), 0.5);
        assert_eq!(scale.share(-10.0), 0.0);
        assert_eq!(scale.share(1e9), 1.0);
    }

    #[test]
    fn typed_scales_are_checked() {
        let fields = |texts: [&str; 6]| texts.map(str::to_owned);
        assert_eq!(
            read(&fields(["0", "8000", "300", "600", "6000", "7000"])),
            Ok(engine_speed())
        );
        assert_eq!(read(&fields_of(Some(engine_speed()))), Ok(engine_speed()));
        let wrong = |texts| read(&fields(texts)).unwrap_err();
        assert!(wrong(["", "8000", "", "", "", ""]).contains("start and the end"));
        assert!(wrong(["8", "8", "", "", "", ""]).contains("end above"));
        assert!(wrong(["0", "8", "", "", "9", ""]).contains("on the scale"));
        assert!(wrong(["0", "8", "", "", "7", "6"]).starts_with("Order"));
        assert_eq!(
            wrong(["0", "8", "", "x", "", ""]),
            "Warning below: enter a number"
        );
        assert!(!ValueScale::new(f64::NAN, 1.0).valid());
        assert!(!ValueScale::new(f64::MIN, f64::MAX).valid());
    }

    #[test]
    fn a_saved_scale_names_only_the_thresholds_it_has() {
        let scale = ValueScale {
            warning_above: Some(90.0),
            ..ValueScale::new(0.0, 100.0)
        };
        let text = serde_json::to_string(&scale).unwrap();
        assert_eq!(text, r#"{"from":0.0,"to":100.0,"warning_above":90.0}"#);
        assert_eq!(serde_json::from_str::<ValueScale>(&text).unwrap(), scale);
        assert!(serde_json::from_str::<ValueScale>(r#"{"from":0.0}"#).is_err());
    }
}
