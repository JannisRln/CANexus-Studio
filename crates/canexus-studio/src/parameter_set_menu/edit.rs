//! Dialog to change and remove single values of a parameter set without the
//! ECU (REQ-XCP-UX-009). A new value must fit the type the old one was saved
//! as and the limits of the project, as if it were written.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use canexus_core::xcp::scalar::{RawValue, ScalarType};
use canexus_project::xcp_dataset::ParameterSet;
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, StatusKind},
    TypographyRole,
};
use eframe::egui;

use super::{find, safe_button, shortened};
use crate::{
    project_pages::{
        limits,
        parameter_sets::{self, Request, Values},
    },
    toolbar_icons::ToolbarIcon,
};

/// Longest value a user can type.
const MAX_VALUE_CHARS: usize = 64;

/// What was typed for one set; applied together.
#[derive(Clone, Default)]
pub(super) struct Editor {
    set: String,
    query: String,
    /// Typed text of parameters and cells whose text is not the stored one.
    texts: BTreeMap<String, String>,
    removed: BTreeSet<String>,
    /// Every parameter and cell of exactly this state of the set.
    paths: Option<(Arc<ParameterSet>, Arc<[String]>)>,
}

/// The value a user typed; `None` if it is the stored one.
fn typed(
    set: &ParameterSet,
    path: &str,
    text: &str,
) -> Result<Option<(ScalarType, RawValue)>, String> {
    let entry = set.value(path).ok_or("The set does not have it any more")?;
    let kind = parameter_sets::editable(&entry)?;
    let value = parameter_sets::parse(text, kind)?;
    if parameter_sets::usable(&entry, kind) == Ok(value) {
        return Ok(None);
    }
    match limits::refusal(limits::of_path(&set.ecu, path), value) {
        Some(reason) => Err(reason),
        None => Ok(Some((kind, value))),
    }
}

impl Editor {
    pub(super) fn new(set: &str) -> Self {
        Self {
            set: set.to_owned(),
            ..Self::default()
        }
    }

    fn paths(&mut self, set: &Arc<ParameterSet>) -> Arc<[String]> {
        if let Some((known, paths)) = &self.paths {
            if Arc::ptr_eq(known, set) {
                return Arc::clone(paths);
            }
        }
        let lines = parameter_sets::compare(set, set);
        let paths: Arc<[String]> = lines.into_iter().map(|line| line.path).collect();
        self.paths = Some((Arc::clone(set), Arc::clone(&paths)));
        paths
    }

    /// Everything to change, or the first parameter that cannot be, and why.
    fn changes(&self, set: &ParameterSet) -> Result<Values, (String, String)> {
        let mut values = Values::default();
        for (path, text) in &self.texts {
            if self.removed.contains(path) {
                continue;
            }
            match typed(set, path, text) {
                Ok(Some(value)) => {
                    values.scalars.insert(path.clone(), value);
                }
                Ok(None) => {}
                Err(reason) => return Err((path.clone(), reason)),
            }
        }
        Ok(values)
    }

    /// Returns the editor while the dialog stays open.
    pub(super) fn show(
        mut self,
        ui: &egui::Ui,
        id: egui::Id,
        all: &[Arc<ParameterSet>],
    ) -> Option<Self> {
        let set = Arc::clone(find(all, &self.set)?);
        let mut open = true;
        let title = format!("Edit “{}”", shortened(&set.name));
        let modal = ds::dialog(ui.ctx(), id, &title, |ui| {
            design_system::native_scope(ui, |ui| {
                let width = (ui.ctx().content_rect().width() - 80.0).clamp(320.0, 680.0);
                ui.set_width(width);
                let hint = "Name of a parameter";
                ui.horizontal(|ui| {
                    ds::search_field(ui, id.with("query"), "Filter", &mut self.query, hint);
                });
                self.table(ui, id, &set);
                let changes = self.changes(&set);
                let count = match &changes {
                    Ok(values) => {
                        ui.weak("Save Project applies the change to the project folder. The ECU keeps its values.");
                        values.scalars.len() + self.removed.len()
                    }
                    Err((path, reason)) => {
                        ds::status(ui, StatusKind::Error, &format!("{path}: {reason}"));
                        0
                    }
                };
                ui.horizontal(|ui| {
                    if safe_button(ui, "Cancel") {
                        open = false;
                    }
                    let label = match count {
                        0 => "Apply".to_owned(),
                        1 => "Apply 1 change".to_owned(),
                        _ => format!("Apply {count} changes"),
                    };
                    let apply = ds::button(ui, ButtonKind::Primary, &label, count > 0).clicked();
                    if let (true, Ok(values)) = (apply, changes) {
                        parameter_sets::request(Request::Edit {
                            id: self.set.clone(),
                            ecu: set.ecu.clone(),
                            values,
                            removed: std::mem::take(&mut self.removed),
                        });
                        open = false;
                    }
                });
            });
        });
        // A click beside the dialog or Escape must not lose typed values.
        let untouched = self.texts.is_empty() && self.removed.is_empty();
        (open && !(untouched && modal.should_close())).then_some(self)
    }

    fn table(&mut self, ui: &mut egui::Ui, id: egui::Id, set: &Arc<ParameterSet>) {
        let query = self.query.trim().to_lowercase();
        let paths = self.paths(set);
        let shown: Vec<&String> = paths
            .iter()
            .filter(|path| query.is_empty() || path.to_lowercase().contains(&query))
            .collect();
        let height = ui.spacing().interact_size.y;
        let gap = 12.0;
        let [kind, value] = [72.0, 160.0];
        let button = height + 8.0;
        let name = ui.available_width()
            - (kind + value + button)
            - 4.0 * gap
            - ui.spacing().scroll.bar_width;
        let cell = |ui: &mut egui::Ui, width: f32, content: &mut dyn FnMut(&mut egui::Ui)| {
            let size = egui::vec2(width, height);
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(size, layout, |ui| {
                ui.set_min_size(size);
                content(ui);
            });
        };
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.horizontal(|ui| {
                for (width, text) in [(name, "Parameter"), (kind, "Type"), (value, "Value")] {
                    let text = egui::RichText::new(text).font(TypographyRole::LabelSm.font());
                    cell(ui, width, &mut |ui| {
                        ui.weak(text.clone());
                    });
                }
            });
            ui.separator();
            // A fixed height keeps the controls in place when the list changes.
            let room = (ui.ctx().content_rect().height() * 0.45).max(120.0);
            ui.allocate_ui(egui::vec2(ui.available_width(), room), |ui| {
                ui.set_min_height(room);
                if shown.is_empty() {
                    ds::empty_state(ui, "No parameter of the set has this name.");
                    return;
                }
                let area = egui::ScrollArea::vertical().auto_shrink([false, false]);
                area.show_rows(ui, height, shown.len(), |ui, range| {
                    for path in &shown[range] {
                        let removed = self.removed.contains(*path);
                        let entry = set.value(path);
                        ui.horizontal(|ui| {
                            cell(ui, name, &mut |ui| {
                                let mut text = egui::RichText::new(*path);
                                if removed {
                                    text = text.strikethrough().weak();
                                }
                                ui.add(egui::Label::new(text).truncate())
                                    .on_hover_text(*path);
                            });
                            cell(ui, kind, &mut |ui| {
                                let stored = entry.as_ref().and_then(|e| e.expected_type.as_ref());
                                ui.weak(stored.map_or("–", String::as_str));
                            });
                            cell(ui, value, &mut |ui| {
                                self.value(ui, id.with(("value", path)), set, path, removed);
                            });
                            // A cell of a stored array cannot be left out alone.
                            let removable = set.values.contains_key(*path);
                            self.row_button(ui, path, removable);
                        });
                    }
                });
            });
        });
    }

    fn value(
        &mut self,
        ui: &mut egui::Ui,
        id: egui::Id,
        set: &ParameterSet,
        path: &str,
        removed: bool,
    ) {
        let Some(entry) = set.value(path) else {
            ui.weak("not readable");
            return;
        };
        let stored = entry.number.to_string();
        if let Err(reason) = parameter_sets::editable(&entry) {
            let text = egui::RichText::new(stored).font(TypographyRole::MonoMd.font());
            ui.weak(text).on_hover_text(reason);
            return;
        }
        let mut text = self.texts.get(path).unwrap_or(&stored).clone();
        let state = typed(set, path, &text);
        let field = ui
            .scope(|ui| {
                if state.is_err() {
                    ds::mark_invalid(ui);
                }
                ui.add_enabled(
                    !removed,
                    ds::line_edit(&mut text)
                        .id(id)
                        .font(TypographyRole::MonoMd.font())
                        .char_limit(MAX_VALUE_CHARS)
                        .desired_width(f32::INFINITY),
                )
            })
            .inner;
        field
            .clone()
            .accessible_name(format!("Value of {path} in the set"));
        let field = match state {
            Err(reason) => field.on_hover_text(reason),
            Ok(Some(_)) => field.on_hover_text(format!("Saved: {stored}")),
            Ok(None) => field,
        };
        if field.changed() {
            if text == stored {
                self.texts.remove(path);
            } else {
                self.texts.insert(path.to_owned(), text);
            }
        }
    }

    /// Takes back what was done with a value, or leaves it out. The first also
    /// shows which rows are changed.
    fn row_button(&mut self, ui: &mut egui::Ui, path: &str, removable: bool) {
        let changed = self.removed.contains(path) || self.texts.contains_key(path);
        let (icon, name, hover) = match (changed, removable) {
            (true, _) => (ToolbarIcon::Reset, "Keep", "Back to the saved value"),
            (false, true) => (ToolbarIcon::Delete, "Remove", "Leave this value out"),
            (false, false) => return,
        };
        if !ds::bare_icon_button(ui, icon, &format!("{name} {path}"), true)
            .on_hover_text(hover)
            .clicked()
        {
            return;
        }
        if changed {
            self.removed.remove(path);
            self.texts.remove(path);
        } else {
            self.removed.insert(path.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::xcp::scalar::Width;
    use canexus_project::xcp_dataset::{Array, Entry, Number};

    fn set() -> ParameterSet {
        let entry = |number, kind: Option<&str>, converted| Entry {
            number,
            expected_type: kind.map(str::to_owned),
            converted,
        };
        ParameterSet {
            id: "winter".into(),
            name: "Winter".into(),
            ecu: "motor".into(),
            values: [
                (
                    "kp".into(),
                    entry(Number::Float(0.1), Some("float32"), false),
                ),
                (
                    "limit".into(),
                    entry(Number::Integer(3), Some("uint8"), false),
                ),
                ("untyped".into(), entry(Number::Integer(3), None, false)),
                (
                    "scaled".into(),
                    entry(Number::Float(9.0), Some("float32"), true),
                ),
            ]
            .into(),
            arrays: [(
                "map".into(),
                Array {
                    dimensions: vec![2],
                    numbers: vec![Number::Integer(1), Number::Integer(-2)],
                    expected_type: Some("int16".into()),
                    converted: false,
                },
            )]
            .into(),
        }
    }

    #[test]
    fn a_typed_value_must_fit_the_saved_type() {
        let set = set();
        let value = |path: &str, text: &str| typed(&set, path, text);
        assert_eq!(value("limit", " 3 "), Ok(None));
        assert_eq!(value("limit", "0x03"), Ok(None));
        assert_eq!(value("kp", "0.10"), Ok(None));
        let new = (ScalarType::Unsigned(Width::One), RawValue::Unsigned(200));
        assert_eq!(value("limit", "200"), Ok(Some(new)));
        let cell = (ScalarType::Signed(Width::Two), RawValue::Signed(5));
        assert_eq!(value("map[1]", "5"), Ok(Some(cell)));
        for (path, text) in [
            ("limit", "300"),
            ("limit", "1.5"),
            ("limit", ""),
            ("untyped", "4"),
            ("scaled", "4"),
            ("gone", "4"),
        ] {
            assert!(value(path, text).is_err(), "{path} = {text}");
        }
    }

    #[test]
    fn a_removed_value_does_not_have_to_fit() {
        let set = set();
        let mut editor = Editor::new("winter");
        editor.texts.insert("limit".into(), "300".into());
        editor.texts.insert("kp".into(), "0.2".into());
        assert_eq!(editor.changes(&set).unwrap_err().0, "limit");
        editor.removed.insert("limit".into());
        let values = editor.changes(&set).unwrap();
        assert_eq!(values.scalars.keys().collect::<Vec<_>>(), ["kp"]);
        assert_eq!(editor.paths(&Arc::new(set)).len(), 6);
    }
}
