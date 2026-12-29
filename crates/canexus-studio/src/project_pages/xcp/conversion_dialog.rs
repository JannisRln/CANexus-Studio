//! Dialog for the unit, factor and offset of an ECU variable (REQ-CAL-011).
//!
//! Tables, plots and the array widget [`open`] it; the host draws the one
//! dialog. The change goes the way of all conversions, see [`limits`].

use std::cell::RefCell;

use canexus_core::xcp::scalar::RawValue;
use canexus_project::xcp_conversions::{Conversion, MAX_UNIT_BYTES};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
};
use eframe::egui;

use super::limits;
use crate::{
    parameter_set_menu::{entered, safe_button},
    project_ui::ProjectUi,
};

/// Stored value of the example if the one of the ECU is not known.
const EXAMPLE: RawValue = RawValue::Unsigned(100);

#[derive(Clone, Debug, Default, PartialEq)]
struct Fields {
    unit: String,
    factor: String,
    offset: String,
}

impl Fields {
    fn of(conversion: &Conversion) -> Self {
        Self {
            unit: conversion.unit.clone(),
            factor: conversion.factor.to_string(),
            offset: conversion.offset.to_string(),
        }
    }

    /// The typed conversion, or what is wrong with it.
    fn conversion(&self) -> Result<Conversion, &'static str> {
        let number = |text: &str, default: f64, wrong: &'static str| match limits::parse(text) {
            Ok(number) => Ok(number.unwrap_or(default)),
            Err(()) => Err(wrong),
        };
        let conversion = Conversion {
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

#[derive(Clone, Debug)]
struct Dialog {
    ecu: String,
    /// Parameter or array that has the conversion.
    path: String,
    /// Value the ECU had when the dialog was opened.
    stored: Option<RawValue>,
    fields: Fields,
    /// State of the project; `None` without a usable conversion.
    saved: Option<Conversion>,
    unusable: bool,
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
        let path = limits::conversion_place(ecu, path);
        let saved = limits::conversion_of_path(ecu, &path);
        let unusable = matches!(saved, Some(Err(_)));
        let saved = saved.and_then(Result::ok);
        Self {
            ecu: ecu.to_owned(),
            path,
            stored,
            fields: saved.as_ref().map(Fields::of).unwrap_or_default(),
            saved,
            unusable,
            requested: false,
            focus: true,
        }
    }

    /// The conversion to request, if the fields differ from the project.
    fn change(&self) -> Result<Option<Conversion>, &'static str> {
        let conversion = self.fields.conversion()?;
        let same = !self.unusable && self.saved.clone().unwrap_or_default() == conversion;
        Ok((!same).then_some(conversion))
    }

    /// What the conversion makes of the value of the ECU.
    fn example(&self, conversion: &Conversion) -> String {
        let (what, stored) = match self.stored {
            Some(stored) => ("The ECU value", stored),
            None => ("For example,", EXAMPLE),
        };
        let physical = limits::physical_text(conversion, stored);
        format!("{what} {stored} is {physical}")
    }

    fn request(&mut self, conversion: Conversion) {
        limits::request_conversion(&self.ecu, &self.path, conversion);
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
        let modal = ds::dialog(ctx, id, "Unit and conversion", |ui| {
            design_system::native_scope(ui, |ui| {
                ui.set_width(380.0);
                ui.add(egui::Label::new(egui::RichText::new(&self.path).strong()).truncate())
                    .on_hover_text(format!("{} of {}", self.path, self.ecu));
                ui.weak("Physical value = stored value × factor + offset");
                if self.unusable {
                    let text = "The conversion in the project is not usable. Enter a new one.";
                    ds::status(ui, StatusKind::Error, text);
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
                let change = self.change();
                match self.fields.conversion() {
                    Ok(conversion) => ui.weak(self.example(&conversion)),
                    Err(reason) => ds::status(ui, StatusKind::Error, reason),
                };
                if let Some((_, reason)) = &refused {
                    ds::status(ui, StatusKind::Error, reason);
                }
                ui.weak("A running measurement restarts to use it.");
                ui.horizontal(|ui| {
                    if safe_button(ui, "Cancel") {
                        open = false;
                    }
                    let has = self.saved.is_some() || self.unusable;
                    if ds::button(ui, ButtonKind::Secondary, "Remove", has)
                        .on_hover_text("Show stored values without a unit again")
                        .on_disabled_hover_text("There is no conversion")
                        .clicked()
                    {
                        self.request(Conversion::default());
                    }
                    let ready = matches!(change, Ok(Some(_)));
                    let apply = ds::button(ui, ButtonKind::Primary, "Apply", ready).clicked();
                    if let (true, Ok(Some(conversion))) = (apply || enter, change) {
                        self.request(conversion);
                    }
                });
            });
        });
        if self.requested {
            ctx.request_repaint();
        }
        // A click beside the dialog or Escape must not lose typed values.
        let typed = self.fields != self.saved.as_ref().map(Fields::of).unwrap_or_default();
        open && (typed || !modal.should_close())
    }
}

/// Opens the dialog for a parameter; an element shares the conversion of its
/// array unless it has its own. `stored` is the value of the ECU, if known.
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
        assert_eq!(whole.change(), Ok(None));
        let shown = whole.example(whole.saved.as_ref().unwrap());
        assert_eq!(shown, "The ECU value 100 is 10 °C");
        assert_eq!(Dialog::new("ecu", "map[3]", None).path, "map[3]");
        // Without a conversion the array gets it, not one element.
        let mut new = Dialog::new("ecu", "table[4]", None);
        assert_eq!((new.path.as_str(), new.change()), ("table", Ok(None)));
        new.fields.factor = "2".into();
        let change = new.change().unwrap().unwrap();
        assert_eq!(new.example(&change), "For example, 100 is 200");
    }

    #[test]
    fn an_unusable_conversion_can_be_replaced_by_none() {
        limits::set_for_test(METADATA, "ecu");
        let dialog = Dialog::new("ecu", "zero", None);
        assert!(dialog.unusable && dialog.saved.is_none());
        assert_eq!(dialog.change(), Ok(Some(Conversion::default())));
    }
}
