//! Where the points of an axis come from: an array of the ECU, or fixed ones
//! that only the software and its A2L file know (REQ-CAL-003, REQ-CAL-004).

use canexus_core::symbol_search::a2l;
use canexus_project::xcp_conversions::MAX_UNIT_BYTES;
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
    TypographyRole,
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use super::{super::Selection, grid::MAX_COLUMNS, Role};
use crate::parameter_set_menu::{entered, safe_button};

/// Points of one axis.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub(super) enum Source {
    Fixed(FixedPoints),
    /// Array of the same ECU that holds them.
    Array(Selection),
}

impl Source {
    pub(super) const fn array(&self) -> Option<&Selection> {
        match self {
            Self::Fixed(_) => None,
            Self::Array(selection) => Some(selection),
        }
    }

    pub(super) fn label(&self) -> String {
        match self {
            Self::Fixed(fixed) => fixed.label(),
            Self::Array(selection) => selection.label(),
        }
    }
}

/// Points that are the same in every ECU, in the unit of the axis.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "Saved", into = "Saved")]
pub(super) struct FixedPoints {
    pub(super) points: Vec<f64>,
    pub(super) unit: String,
}

/// One line for all points, so that a change is one line in Git.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    points: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    unit: String,
}

impl From<FixedPoints> for Saved {
    fn from(fixed: FixedPoints) -> Self {
        Self {
            points: fixed.text(),
            unit: fixed.unit,
        }
    }
}

impl TryFrom<Saved> for FixedPoints {
    type Error = String;

    fn try_from(saved: Saved) -> Result<Self, String> {
        Self::parse(&saved.points, &saved.unit)
    }
}

impl From<&a2l::FixedAxis> for FixedPoints {
    fn from(axis: &a2l::FixedAxis) -> Self {
        Self {
            points: axis.points.clone(),
            unit: axis.unit.clone(),
        }
    }
}

impl FixedPoints {
    /// Numbers with spaces, tabs, line breaks or semicolons between them, as
    /// a spreadsheet copies them.
    pub(super) fn parse(text: &str, unit: &str) -> Result<Self, String> {
        let mut points = Vec::new();
        for part in text
            .split(|c: char| c.is_whitespace() || c == ';')
            .filter(|part| !part.is_empty())
        {
            if points.len() == MAX_COLUMNS as usize {
                return Err(format!("More than {MAX_COLUMNS} points"));
            }
            let point: Option<f64> = part.parse().ok().filter(|point: &f64| point.is_finite());
            points.push(point.ok_or_else(|| {
                let part: String = part.chars().take(24).collect();
                if part.contains(',') {
                    format!("{part}: write decimals with a point, and a space between numbers")
                } else {
                    format!("{part} is not a number")
                }
            })?);
        }
        if points.is_empty() {
            return Err("Enter the points".into());
        }
        let unit = unit.trim();
        if unit.len() > MAX_UNIT_BYTES || unit.chars().any(char::is_control) {
            return Err("The unit is too long or has control characters".into());
        }
        Ok(Self {
            points,
            unit: unit.into(),
        })
    }

    fn text(&self) -> String {
        let points: Vec<_> = self.points.iter().map(f64::to_string).collect();
        points.join(" ")
    }

    /// `500 to 6500 rpm`
    pub(super) fn label(&self) -> String {
        let (Some(first), Some(last)) = (self.points.first(), self.points.last()) else {
            return String::new();
        };
        match self.unit.as_str() {
            "" => format!("{first} to {last}"),
            unit => format!("{first} to {last} {unit}"),
        }
    }

    /// Why an axis with `count` points cannot use these.
    pub(super) fn problem(&self, count: u32) -> Option<String> {
        let len = self.points.len();
        if len != count as usize {
            return Some(format!("{count} points are needed, these are {len}"));
        }
        (!self.points.windows(2).all(|pair| pair[0] < pair[1]))
            .then(|| "Its values do not rise".into())
    }
}

/// Dialog for the points of one axis.
#[derive(Debug)]
pub(super) struct Dialog {
    pub(super) role: Role,
    count: u32,
    points: String,
    unit: String,
    /// The state the dialog started with.
    saved: (String, String),
    focus: bool,
}

/// What the user did with the dialog.
#[derive(Debug, PartialEq)]
pub(super) enum Answer {
    Open,
    Cancel,
    Apply(FixedPoints),
}

impl Dialog {
    pub(super) fn new(role: Role, count: u32, axis: Option<&Source>) -> Self {
        let (points, unit) = match axis {
            Some(Source::Fixed(fixed)) => (fixed.text(), fixed.unit.clone()),
            _ => Default::default(),
        };
        Self {
            role,
            count,
            saved: (points.clone(), unit.clone()),
            points,
            unit,
            focus: true,
        }
    }

    fn fixed(&self) -> Result<FixedPoints, String> {
        let fixed = FixedPoints::parse(&self.points, &self.unit)?;
        match fixed.problem(self.count) {
            Some(problem) => Err(problem),
            None => Ok(fixed),
        }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context, id: egui::Id) -> Answer {
        let mut answer = Answer::Open;
        let title = if self.role == Role::Rows {
            "Points of the rows"
        } else {
            "Points of the columns"
        };
        let modal = ds::dialog(ctx, id, title, |ui| {
            design_system::native_scope(ui, |ui| {
                ui.set_width(380.0);
                let label = ui.label(format!("{} points, rising", self.count));
                let field = egui::ScrollArea::vertical()
                    .max_height(140.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.points)
                                .font(TypographyRole::MonoMd.font())
                                .hint_text("500 1000 1500 2000")
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        )
                    })
                    .inner
                    .labelled_by(label.id)
                    .on_hover_text("Also pasted from a spreadsheet, as a row or a column");
                if std::mem::take(&mut self.focus) {
                    field.request_focus();
                }
                let edit = egui::TextEdit::singleline(&mut self.unit)
                    .hint_text("none")
                    .char_limit(MAX_UNIT_BYTES);
                let unit = ds::text_field(ui, "Unit", edit, false);
                let enter = entered(ui, &unit);
                let fixed = self.fixed();
                match &fixed {
                    Ok(fixed) => {
                        ui.weak(fixed.label());
                    }
                    Err(_) if self.points.trim().is_empty() => {
                        ui.weak("The ECU does not store these points.");
                    }
                    Err(reason) => {
                        ds::status(ui, StatusKind::Error, reason);
                    }
                }
                ui.horizontal(|ui| {
                    if safe_button(ui, "Cancel") {
                        answer = Answer::Cancel;
                    }
                    let apply = ds::button(ui, ButtonKind::Primary, "Apply", fixed.is_ok());
                    if let (true, Ok(fixed)) = (apply.clicked() || enter, fixed) {
                        answer = Answer::Apply(fixed);
                    }
                });
            });
        });
        // A click beside the dialog or Escape must not lose typed values.
        let typed = self.points != self.saved.0 || self.unit != self.saved.1;
        if answer == Answer::Open && !typed && modal.should_close() {
            answer = Answer::Cancel;
        }
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_are_typed_or_pasted_and_saved_in_one_line() {
        let fixed = FixedPoints::parse("-0.5\t1\r\n2.25; 1e3", " rpm ").unwrap();
        assert_eq!(fixed.points, [-0.5, 1.0, 2.25, 1000.0]);
        assert_eq!(fixed.label(), "-0.5 to 1000 rpm");
        let source = Source::Fixed(fixed);
        let text = serde_json::to_string(&source).unwrap();
        assert_eq!(text, r#"{"points":"-0.5 1 2.25 1000","unit":"rpm"}"#);
        assert_eq!(serde_json::from_str::<Source>(&text).unwrap(), source);
        for (text, reason) in [
            (" ", "Enter the points"),
            ("1 x", "x is not a number"),
            ("1 inf", "inf is not a number"),
            (
                "1,5 2",
                "1,5: write decimals with a point, and a space between numbers",
            ),
        ] {
            assert_eq!(FixedPoints::parse(text, ""), Err(reason.into()));
        }
        let many = "1 ".repeat(MAX_COLUMNS as usize + 1);
        assert!(FixedPoints::parse(&many, "").is_err());
        assert!(FixedPoints::parse("1", &"x".repeat(65)).is_err());
        assert!(serde_json::from_str::<Source>(r#"{"points":"1 x"}"#).is_err());
    }

    #[test]
    fn an_array_is_saved_as_before() {
        let text = r#"{"root":"speed","unit":"a.c","scope":[],"ecu":"ecu"}"#;
        let source: Source = serde_json::from_str(text).unwrap();
        assert_eq!(source.array().unwrap().root, "speed");
        assert_eq!(serde_json::to_string(&source).unwrap(), text);
    }

    #[test]
    fn the_dialog_needs_one_rising_point_per_column() {
        let mut dialog = Dialog::new(Role::Columns, 3, None);
        for (points, problem) in [
            ("1 2", Some("3 points are needed, these are 2")),
            ("1 2 2", Some("Its values do not rise")),
            ("1 2 3", None),
        ] {
            dialog.points = points.into();
            assert_eq!(dialog.fixed().err().as_deref(), problem);
        }
        let source = Source::Fixed(dialog.fixed().unwrap());
        assert_eq!(Dialog::new(Role::Rows, 3, Some(&source)).points, "1 2 3");
    }
}
