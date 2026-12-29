//! Dialog for the unit, factor, offset and texts of an ECU variable
//! (REQ-CAL-011).
//!
//! Tables, plots and the array widget [`open`] it; the host draws the one
//! dialog. The change goes the way of all conversions, see [`limits`].

use std::cell::RefCell;

use canexus_core::xcp::{metadata::Points, scalar::RawValue};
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

/// How the physical value is calculated.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Way {
    #[default]
    Factor,
    Reciprocal,
    Table,
    Single,
}

impl Way {
    const ALL: [Self; 4] = [Self::Factor, Self::Reciprocal, Self::Table, Self::Single];

    const fn is_table(self) -> bool {
        matches!(self, Self::Table | Self::Single)
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Factor => "Stored value × factor + offset",
            Self::Reciprocal => "Factor / stored value + offset",
            Self::Table => "Table, with lines between the points",
            Self::Single => "Table, only these values",
        }
    }

    const fn hint(self) -> &'static str {
        match self {
            Self::Factor => "The usual calculation",
            Self::Reciprocal => "For example a speed the ECU stores as the time of one turn",
            Self::Table => "For example the temperature of a sensor",
            Self::Single => "For example the ratio of each gear",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Fields {
    unit: String,
    way: Way,
    factor: String,
    offset: String,
    /// One line `stored physical` each.
    points: String,
    /// One line `value = text` each.
    texts: String,
}

impl Fields {
    fn of(meaning: &Meaning) -> Self {
        let mut fields = Self::default();
        if let Some(conversion) = &meaning.conversion {
            fields.unit.clone_from(&conversion.unit);
            if let Some(table) = &conversion.table {
                fields.way = if table.is_single() {
                    Way::Single
                } else {
                    Way::Table
                };
                for [stored, physical] in table.as_slice() {
                    fields.points.push_str(&format!("{stored} {physical}\n"));
                }
            } else {
                if conversion.reciprocal {
                    fields.way = Way::Reciprocal;
                }
                fields.factor = conversion.factor.to_string();
                fields.offset = conversion.offset.to_string();
            }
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

    /// The typed table, or what is wrong with it. A spreadsheet copies its
    /// cells with tabs between them.
    fn table(&self) -> Result<Points, String> {
        let mut points = Vec::new();
        for (number, line) in (1..).zip(self.points.lines()) {
            let mut parts = line
                .split(|c: char| c.is_whitespace() || c == ';')
                .filter(|part| !part.is_empty())
                .map(|part| part.parse::<f64>().ok().filter(|part| part.is_finite()));
            let point = match (parts.next(), parts.next(), parts.next()) {
                (None, ..) => continue,
                (Some(Some(stored)), Some(Some(physical)), None) => [stored, physical],
                _ => {
                    return Err(format!(
                        "Table, line {number}: write a stored and a physical value like 100 12.5"
                    ))
                }
            };
            points.push(point);
        }
        let points = Points::try_from(points).map_err(|error| format!("Table: {error}"))?;
        Ok(points.single(self.way == Way::Single))
    }

    /// The typed conversion, or what is wrong with it.
    fn conversion(&self) -> Result<Conversion, String> {
        let number = |text: &str, default: f64, wrong: &str| match limits::parse(text) {
            Ok(number) => Ok(number.unwrap_or(default)),
            Err(()) => Err(wrong.to_owned()),
        };
        let mut conversion = Conversion {
            unit: self.unit.trim().to_owned(),
            ..Conversion::default()
        };
        if self.way.is_table() {
            conversion.table = Some(self.table()?);
        } else {
            conversion.reciprocal = self.way == Way::Reciprocal;
            conversion.factor = number(&self.factor, 1.0, "Factor: enter a number such as 0.1")?;
            conversion.offset = number(&self.offset, 0.0, "Offset: enter a number such as -40")?;
        }
        if conversion.factor == 0.0 {
            return Err("The factor must not be 0".to_owned());
        }
        if !conversion.valid() {
            return Err("The unit is too long or has characters that cannot be shown".to_owned());
        }
        Ok(conversion)
    }
}

/// A stored value that has a physical one: with a table, one between its ends.
fn example_of(conversion: &Conversion) -> RawValue {
    let Some(table) = &conversion.table else {
        return EXAMPLE;
    };
    let middle = table.as_slice()[table.as_slice().len() / 2][0];
    #[allow(clippy::cast_possible_truncation)]
    if middle.fract() == 0.0 && middle.abs() < 1e15 {
        RawValue::Signed(middle as i64)
    } else {
        RawValue::Float64Bits(middle.to_bits())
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
            None => ("For example,", example_of(&conversion)),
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
                for (unusable, what) in self.unusable.into_iter().zip(["conversion", "texts"]) {
                    if unusable {
                        let text = format!("The {what} in the project cannot be used.");
                        ds::status(ui, StatusKind::Error, &text);
                    }
                }
                ds::combo(ui, "way", "Physical value", self.fields.way.name(), |ui| {
                    for way in Way::ALL {
                        ui.selectable_value(&mut self.fields.way, way, way.name())
                            .on_hover_text(way.hint());
                    }
                });
                let mut enter = false;
                let numbers = if self.fields.way.is_table() { 1 } else { 3 };
                for (label, text, hint, limit) in [
                    ("Unit", &mut self.fields.unit, "none", MAX_UNIT_BYTES),
                    ("Factor", &mut self.fields.factor, "1", 32),
                    ("Offset", &mut self.fields.offset, "0", 32),
                ]
                .into_iter()
                .take(numbers)
                {
                    let edit = egui::TextEdit::singleline(text)
                        .hint_text(hint)
                        .char_limit(limit);
                    let field = ds::text_field(ui, label, edit, false);
                    if std::mem::take(&mut self.focus) {
                        field.request_focus();
                    }
                    enter |= entered(ui, &field);
                }
                if self.fields.way.is_table() {
                    let between = if self.fields.way == Way::Single {
                        "Other stored values have no physical one."
                    } else {
                        "Between the points is a straight line, outside is no value."
                    };
                    lines(
                        ui,
                        "Stored and physical value",
                        &mut self.fields.points,
                        "0 150\n1023 -40",
                        &format!(
                            "One point per line, for example copied from a spreadsheet. {between}"
                        ),
                    );
                }
                lines(
                    ui,
                    "Texts",
                    &mut self.fields.texts,
                    "0 = Off\n1 = On",
                    "Text of a stored value, one per line. They replace the names of the firmware.",
                );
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

/// Field for entries with a line each.
fn lines(ui: &mut egui::Ui, label: &str, text: &mut String, hint: &str, hover: &str) {
    let name = ui.label(label);
    egui::ScrollArea::vertical()
        .id_salt(label)
        .max_height(140.0)
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(text)
                    .font(TypographyRole::MonoMd.font())
                    .hint_text(hint)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY),
            )
            .labelled_by(name.id)
            .on_hover_text(hover);
        });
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
    fn a_table_is_typed_one_point_per_line() {
        let metadata = "[metadata.\"temp\"]\nunit = \"°C\"\ntable = [[0, 150], [1000, -50]]\n";
        limits::set_for_test(metadata, "ecu");
        let mut dialog = Dialog::new("ecu", "temp", Some(RawValue::Unsigned(500)));
        assert_eq!(dialog.fields.way, Way::Table);
        assert_eq!(dialog.fields.points, "0 150\n1000 -50\n");
        assert_eq!(dialog.change(), Ok(Change::default()));
        assert_eq!(dialog.example().unwrap(), "The ECU value 500 is 50 °C");
        dialog.stored = Some(RawValue::Unsigned(1001));
        let example = dialog.example().unwrap();
        assert_eq!(example, "The ECU value 1001 is outside the table");
        dialog.stored = None;
        assert_eq!(dialog.example().unwrap(), "For example, 1000 is -50 °C");
        // As copied from a spreadsheet.
        dialog.fields.points = "0\t150\r\n\r\n 500; 0\n1000\t-50.5".into();
        let conversion = dialog.change().unwrap().conversion.unwrap();
        assert_eq!(
            conversion.table.unwrap().as_slice(),
            [[0.0, 150.0], [500.0, 0.0], [1000.0, -50.5]]
        );
        for (wrong, reason) in [
            ("0 150\n1000", "Table, line 2: write a stored and"),
            ("0 1 2\n1 2 3", "Table, line 1: write a stored and"),
            ("0 1,5\n1 2", "Table, line 1: write a stored and"),
            ("0 150", "Table: a table needs 2 to 1024 points"),
            (
                "1 150\n0 1",
                "Table: the stored values of the table must rise",
            ),
            ("0 1\n1 2\n2 0", "Table: the physical values of the table"),
        ] {
            dialog.fields.points = wrong.into();
            let error = dialog.change().unwrap_err();
            assert!(error.starts_with(reason), "{error}");
        }
        // Only the values of the points.
        dialog.fields.points = "0 150\n1000 -50.5".into();
        dialog.fields.way = Way::Single;
        let conversion = dialog.change().unwrap().conversion.unwrap();
        assert!(conversion.table.as_ref().unwrap().is_single());
        dialog.stored = Some(RawValue::Unsigned(1000));
        assert_eq!(dialog.example().unwrap(), "The ECU value 1000 is -50.5 °C");
        dialog.stored = Some(RawValue::Unsigned(500));
        assert_eq!(
            dialog.example().unwrap(),
            "The ECU value 500 is not in the table"
        );
        let meaning = Meaning {
            conversion: Some(conversion),
            ..Meaning::default()
        };
        assert_eq!(Fields::of(&meaning).way, Way::Single);
        // Another way does not need the points.
        dialog.fields.way = Way::Reciprocal;
        let conversion = dialog.change().unwrap().conversion.unwrap();
        assert!(conversion.reciprocal && conversion.table.is_none());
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
