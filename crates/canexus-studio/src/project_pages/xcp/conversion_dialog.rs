//! Dialog for the unit, factor, offset and texts of an ECU variable
//! (REQ-CAL-011).
//!
//! Tables, plots and the array widget [`open`] it; the host draws the one
//! dialog. The change goes the way of all conversions, see [`limits`].

use std::cell::RefCell;

use canexus_core::xcp::scalar::RawValue;
use canexus_project::{
    xcp_conversions::{Conversion, MAX_UNIT_BYTES},
    xcp_labels::{self, Labels},
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
    TypographyRole,
};
use eframe::egui;

use super::limits::{self, Meaning};
use crate::{
    parameter_set_menu::{entered, safe_button},
    project_ui::ProjectUi,
};

/// Stored value of the example if the one of the ECU is not known.
const EXAMPLE: RawValue = RawValue::Unsigned(100);

#[derive(Clone, Debug, Default, PartialEq)]
struct Fields {
    unit: String,
    /// The stored value divides the factor.
    reciprocal: bool,
    factor: String,
    offset: String,
    /// One line `value = text` each.
    texts: String,
}

impl Fields {
    fn of(meaning: &Meaning) -> Self {
        let mut fields = Self::default();
        if let Some(conversion) = &meaning.conversion {
            fields.unit.clone_from(&conversion.unit);
            fields.reciprocal = conversion.reciprocal;
            fields.factor = conversion.factor.to_string();
            fields.offset = conversion.offset.to_string();
        }
        for (value, text) in meaning.texts.iter().flatten() {
            fields.texts.push_str(&format!("{value} = {text}\n"));
        }
        fields
    }

    /// The typed texts, or what is wrong with them.
    fn labels(&self) -> Result<Labels, String> {
        let mut labels = Labels::new();
        for (number, line) in (1..).zip(self.texts.lines()) {
            if line.trim().is_empty() {
                continue;
            }
            let (value, text) = line
                .split_once('=')
                .and_then(|(value, text)| Some((whole(value.trim())?, text.trim())))
                .filter(|(_, text)| !text.is_empty())
                .ok_or_else(|| format!("Texts, line {number}: write it like 0 = Off"))?;
            if labels.insert(value, text.to_owned()).is_some() {
                return Err(format!("Texts, line {number}: {value} has a text already"));
            }
            if !xcp_labels::valid(&labels) {
                return Err(format!(
                    "Texts, line {number}: up to {} texts of at most {} bytes are possible",
                    xcp_labels::MAX_LABELS,
                    xcp_labels::MAX_LABEL_BYTES
                ));
            }
        }
        Ok(labels)
    }

    /// The typed conversion, or what is wrong with it.
    fn conversion(&self) -> Result<Conversion, &'static str> {
        let number = |text: &str, default: f64, wrong: &'static str| match limits::parse(text) {
            Ok(number) => Ok(number.unwrap_or(default)),
            Err(()) => Err(wrong),
        };
        let conversion = Conversion {
            reciprocal: self.reciprocal,
            factor: number(&self.factor, 1.0, "Factor: enter a number such as 0.1")?,
            offset: number(&self.offset, 0.0, "Offset: enter a number such as -40")?,
            unit: self.unit.trim().to_owned(),
        };
        if conversion.factor == 0.0 {
            return Err("The factor must not be 0");
        }
        if !conversion.valid() {
            return Err("The unit is too long or has characters that cannot be shown");
        }
        Ok(conversion)
    }
}

/// A whole number, decimal or `0x`.
fn whole(text: &str) -> Option<i64> {
    match text.strip_prefix("0x").or(text.strip_prefix("0X")) {
        Some(digits) => i64::from_str_radix(digits, 16).ok().filter(|n| *n >= 0),
        None => text.parse().ok(),
    }
}

/// What to change in the project; `None` stays.
#[derive(Clone, Debug, Default, PartialEq)]
struct Change {
    conversion: Option<Conversion>,
    texts: Option<Labels>,
}

#[derive(Clone, Debug)]
struct Dialog {
    ecu: String,
    /// Variable or array that has the conversion and the texts.
    path: String,
    /// Value the ECU had when the dialog was opened.
    stored: Option<RawValue>,
    fields: Fields,
    /// The usable state of the project.
    saved: Meaning,
    /// The project has a conversion or texts that cannot be used.
    unusable: [bool; 2],
    /// A change was requested; its result is known in the next frame.
    requested: bool,
    /// The first field gets the focus once.
    focus: bool,
}

thread_local! {
    static OPEN: RefCell<Option<Dialog>> = const { RefCell::new(None) };
}

impl Dialog {
    fn new(ecu: &str, path: &str, stored: Option<RawValue>) -> Self {
        let path = limits::meaning_place(ecu, path);
        let unusable = [
            matches!(limits::conversion_of_path(ecu, &path), Some(Err(_))),
            matches!(limits::texts_of_path(ecu, &path), Some(Err(_))),
        ];
        let saved = limits::meaning_of_path(ecu, &path);
        Self {
            ecu: ecu.to_owned(),
            path,
            stored,
            fields: Fields::of(&saved),
            saved,
            unusable,
            requested: false,
            focus: true,
        }
    }

    /// The typed state as far as it differs from the project.
    fn change(&self) -> Result<Change, String> {
        let conversion = self.fields.conversion()?;
        let texts = self.fields.labels()?;
        let same_conversion =
            !self.unusable[0] && self.saved.conversion.clone().unwrap_or_default() == conversion;
        let same_texts = !self.unusable[1] && self.saved.texts.clone().unwrap_or_default() == texts;
        Ok(Change {
            conversion: (!same_conversion).then_some(conversion),
            texts: (!same_texts).then_some(texts),
        })
    }

    /// What the typed state makes of the value of the ECU.
    fn example(&self) -> Result<String, String> {
        let conversion = self.fields.conversion()?;
        let texts = self.fields.labels()?;
        let (what, stored) = match self.stored {
            Some(stored) => ("The ECU value", stored),
            None => ("For example,", EXAMPLE),
        };
        let physical = limits::physical_text(&conversion, stored);
        let whole = match stored {
            RawValue::Unsigned(value) => i64::try_from(value).ok(),
            RawValue::Signed(value) => Some(value),
            RawValue::Bool(value) => Some(value.into()),
            RawValue::Float32Bits(_) | RawValue::Float64Bits(_) => None,
        };
        let text = whole
            .and_then(|value| texts.get(&value))
            .map_or_else(String::new, |text| format!(" ({text})"));
        Ok(format!("{what} {stored} is {physical}{text}"))
    }

    fn request(&mut self, change: Change) {
        if let Some(conversion) = change.conversion {
            limits::request_conversion(&self.ecu, &self.path, conversion);
        }
        if let Some(texts) = change.texts {
            limits::request_texts(&self.ecu, &self.path, texts);
        }
        self.requested = true;
    }

    /// Whether the dialog stays open.
    fn show(&mut self, ctx: &egui::Context) -> bool {
        let refused = limits::problem().filter(|(path, _)| *path == self.path);
        if std::mem::take(&mut self.requested) && refused.is_none() {
            return false;
        }
        let mut open = true;
        let id = egui::Id::unique("xcp-conversion-dialog");
        let modal = ds::dialog(ctx, id, "Unit, conversion and texts", |ui| {
            design_system::native_scope(ui, |ui| {
                ui.set_width(380.0);
                ui.add(egui::Label::new(egui::RichText::new(&self.path).strong()).truncate())
                    .on_hover_text(format!("{} of {}", self.path, self.ecu));
                ui.weak(if self.fields.reciprocal {
                    "Physical value = factor / stored value + offset"
                } else {
                    "Physical value = stored value × factor + offset"
                });
                for (unusable, what) in self.unusable.into_iter().zip(["conversion", "texts"]) {
                    if unusable {
                        let text = format!("The {what} in the project cannot be used.");
                        ds::status(ui, StatusKind::Error, &text);
                    }
                }
                let mut enter = false;
                for (label, text, hint, limit) in [
                    ("Unit", &mut self.fields.unit, "none", MAX_UNIT_BYTES),
                    ("Factor", &mut self.fields.factor, "1", 32),
                    ("Offset", &mut self.fields.offset, "0", 32),
                ] {
                    let edit = egui::TextEdit::singleline(text)
                        .hint_text(hint)
                        .char_limit(limit);
                    let field = ds::text_field(ui, label, edit, false);
                    if std::mem::take(&mut self.focus) {
                        field.request_focus();
                    }
                    enter |= entered(ui, &field);
                }
                ds::checkbox(
                    ui,
                    &mut self.fields.reciprocal,
                    "Divide the factor by the stored value",
                )
                .on_hover_text("For example a speed the ECU stores as the time of one turn");
                let label = ui.label("Texts");
                egui::ScrollArea::vertical()
                    .max_height(140.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.fields.texts)
                                .font(TypographyRole::MonoMd.font())
                                .hint_text("0 = Off\n1 = On")
                                .desired_rows(4)
                                .desired_width(f32::INFINITY),
                        )
                        .labelled_by(label.id)
                        .on_hover_text("Text of a stored value, one per line. They replace the names of the firmware.");
                    });
                let change = self.change();
                match self.example() {
                    Ok(example) => ui.weak(example),
                    Err(reason) => ds::status(ui, StatusKind::Error, &reason),
                };
                if let Some((_, reason)) = &refused {
                    ds::status(ui, StatusKind::Error, reason);
                }
                ui.weak("A running measurement restarts to use it.");
                ui.horizontal(|ui| {
                    if safe_button(ui, "Cancel") {
                        open = false;
                    }
                    let has = self.saved != Meaning::default() || self.unusable != [false; 2];
                    if ds::button(ui, ButtonKind::Secondary, "Remove", has)
                        .on_hover_text("Show stored values without a unit and own texts again")
                        .on_disabled_hover_text("There is nothing to remove")
                        .clicked()
                    {
                        self.request(Change {
                            conversion: Some(Conversion::default()),
                            texts: Some(Labels::new()),
                        });
                    }
                    let ready = change
                        .as_ref()
                        .is_ok_and(|change| *change != Change::default());
                    let apply = ds::button(ui, ButtonKind::Primary, "Apply", ready).clicked();
                    if let (true, Ok(change)) = (ready && (apply || enter), change) {
                        self.request(change);
                    }
                });
            });
        });
        if self.requested {
            ctx.request_repaint();
        }
        // A click beside the dialog or Escape must not lose typed values.
        let typed = self.fields != Fields::of(&self.saved);
        open && (typed || !modal.should_close())
    }
}

/// Opens the dialog for a variable; an element shares conversion and texts of
/// its array unless it has its own. `stored` is the value of the ECU, if known.
pub(crate) fn open(ecu: &str, path: &str, stored: Option<RawValue>) {
    OPEN.set(Some(Dialog::new(ecu, path, stored)));
}

/// Draws the open dialog. Before [`limits::apply`], which takes the change
/// into the project.
pub(crate) fn show(ctx: &egui::Context, project: &ProjectUi) {
    let Some(mut dialog) = OPEN.take() else {
        return;
    };
    if project.open_project().is_some() && dialog.show(ctx) {
        OPEN.set(Some(dialog));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const METADATA: &str = "[metadata.\"map\"]\nfactor = 0.5\noffset = -40\nunit = \"°C\"\n\
        [metadata.\"map[3]\"]\nunit = \"K\"\n\
        [metadata.\"zero\"]\nfactor = 0\n";

    fn fields(unit: &str, factor: &str, offset: &str) -> Fields {
        Fields {
            unit: unit.into(),
            factor: factor.into(),
            offset: offset.into(),
            ..Fields::default()
        }
    }

    #[test]
    fn empty_fields_are_the_default_and_wrong_ones_say_why() {
        assert_eq!(fields("", "", " ").conversion(), Ok(Conversion::default()));
        let volt = fields(" V ", "0.1", "-4").conversion().unwrap();
        assert_eq!(
            (volt.factor, volt.offset, volt.unit.as_str()),
            (0.1, -4.0, "V")
        );
        for (wrong, start) in [
            (fields("V", "0,1", ""), "Factor"),
            (fields("V", "1", "x"), "Offset"),
            (fields("V", "0", ""), "The factor"),
            (fields("a\nb", "1", ""), "The unit"),
            (fields(&"°".repeat(40), "1", ""), "The unit"),
        ] {
            assert!(wrong.conversion().unwrap_err().starts_with(start));
        }
    }

    #[test]
    fn an_element_opens_the_conversion_of_its_array() {
        limits::set_for_test(METADATA, "ecu");
        let whole = Dialog::new("ecu", "map[1][2]", Some(RawValue::Unsigned(100)));
        assert_eq!(whole.path, "map");
        assert_eq!(whole.fields, fields("°C", "0.5", "-40"));
        assert_eq!(whole.change(), Ok(Change::default()));
        assert_eq!(whole.example().unwrap(), "The ECU value 100 is 10 °C");
        assert_eq!(Dialog::new("ecu", "map[3]", None).path, "map[3]");
        // Without a conversion the array gets it, not one element.
        let mut new = Dialog::new("ecu", "table[4]", None);
        assert_eq!(new.path, "table");
        assert_eq!(new.change(), Ok(Change::default()));
        new.fields.factor = "2".into();
        let change = new.change().unwrap();
        assert_eq!(change.conversion.unwrap().factor, 2.0);
        assert_eq!(change.texts, None);
        assert_eq!(new.example().unwrap(), "For example, 100 is 200");
    }

    #[test]
    fn an_unusable_conversion_can_be_replaced_by_none() {
        limits::set_for_test(METADATA, "ecu");
        let dialog = Dialog::new("ecu", "zero", None);
        assert_eq!(dialog.unusable, [true, false]);
        let change = dialog.change().unwrap();
        assert_eq!(change.conversion, Some(Conversion::default()));
        assert_eq!(change.texts, None);
    }

    #[test]
    fn texts_are_typed_one_per_line() {
        let metadata = "[metadata.\"state\".labels]\n0 = \"Off\"\n-1 = \"Fault\"\n";
        limits::set_for_test(metadata, "ecu");
        let mut dialog = Dialog::new("ecu", "state[2]", Some(RawValue::Bool(true)));
        assert_eq!(dialog.path, "state");
        assert_eq!(dialog.fields.texts, "-1 = Fault\n0 = Off\n");
        assert_eq!(dialog.change(), Ok(Change::default()));
        dialog.fields.texts = "0=Off\n\n 0x1 = On = open ".into();
        let change = dialog.change().unwrap();
        assert_eq!(change.conversion, None);
        let texts = [(0, "Off".to_owned()), (1, "On = open".to_owned())];
        assert_eq!(change.texts, Some(texts.into()));
        assert_eq!(
            dialog.example().unwrap(),
            "The ECU value 1 is 1 (On = open)"
        );
        for (wrong, reason) in [
            ("0 = Off\n1", "Texts, line 2: write it like 0 = Off"),
            ("1.5 = Half", "Texts, line 1: write it like 0 = Off"),
            ("0 =", "Texts, line 1: write it like 0 = Off"),
            ("0 = Off\n0x0 = On", "Texts, line 2: 0 has a text already"),
        ] {
            dialog.fields.texts = wrong.into();
            assert_eq!(dialog.change().unwrap_err(), reason);
        }
        dialog.fields.texts = "x".repeat(200);
        dialog.fields.texts.insert_str(0, "1 = ");
        assert!(dialog.change().unwrap_err().contains("up to 256 texts"));
    }
}
