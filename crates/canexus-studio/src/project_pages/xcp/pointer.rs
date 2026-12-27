//! XCP Pointer widget: where a pointer of an ECU points to and what is there.
//!
//! The types come from the firmware and are shown before anything is read.
//! "Read pointer" reads only its value, "Read target" also the object behind
//! it, and each further pointer is followed by its own click (REQ-ELF-007,
//! REQ-XCP-ELF-009). The state lives in [`super::pointers`]; the project
//! stores only which pointer is shown.

use std::{cell::RefCell, rc::Rc, time::Duration};

use canexus_core::xcp::{
    calibration::{
        Content, Field, ObjectType, Pointee, PointerFault, PreparedPointer, MAX_HOPS, MAX_POINTERS,
    },
    scalar::RawValue,
};
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use super::{
    measure::ShownPointer,
    picker::{Picker, What},
    pointers::{self, hex, Pointer},
    symbol_index::Access,
    Selection,
};
use crate::{project_ui::ProjectUi, toolbar_icons::ToolbarIcon};

/// What the picker of this widget offers.
const POINTERS: What = What {
    access: Access::Pointer,
    title: "Choose pointer",
    hint: "Name or path of a pointer",
    search: "Search pointers",
    none: "No pointers match.",
};

const OFFLINE: &str = "The ECU is not measured now";

/// Saved settings of the widget.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PointerView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pointer: Option<Selection>,
    #[serde(skip)]
    picker: Rc<RefCell<Option<Picker>>>,
}

/// What the user clicked while the widget was drawn.
enum Action {
    Follow(u32),
    Back(usize),
}

impl PointerView {
    /// The pointer this widget needs from its ECU.
    pub(crate) fn shown(&self) -> Option<ShownPointer> {
        self.pointer.clone().map(ShownPointer)
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, project: &ProjectUi) {
        let picker = Rc::clone(&self.picker);
        let mut picker = picker.borrow_mut();
        design_system::native_scope(ui, |ui| self.contents(ui, project, &mut picker));
        let id = ui.scope_id().with("pointer-picker");
        if let Some(open) = &mut *picker {
            let (open, chosen) = open.show(ui.ctx(), id, project);
            if chosen.is_some() {
                self.pointer = chosen;
                *picker = None;
            } else if !open {
                *picker = None;
            }
        }
    }

    fn contents(&mut self, ui: &mut egui::Ui, project: &ProjectUi, picker: &mut Option<Picker>) {
        let Some(key) = &self.pointer else {
            ds::empty_state_with_icon(
                ui,
                ToolbarIcon::Target,
                "No pointer chosen",
                "Show where a pointer of an ECU points to, read what is there and follow the pointers inside it.",
            );
            ui.vertical_centered(|ui| {
                if ds::button(ui, ButtonKind::Primary, "Choose pointer…", true).clicked() {
                    *picker = Some(Picker::new(project, &POINTERS, None));
                }
            });
            return;
        };
        let mut pointer = pointers::checkout(key);
        let name = key.label();
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            if ds::icon_button(ui, ButtonKind::Quiet, ToolbarIcon::Search, &name, true)
                .on_hover_text("Choose another pointer")
                .clicked()
            {
                *picker = Some(Picker::new(project, &POINTERS, key.ecu.clone()));
            }
            ui.separator();
            read_buttons(ui, &mut pointer);
        });
        contents(ui, key, &name, &mut pointer);
        pointers::checkin(key.clone(), pointer);
    }
}

fn read_buttons(ui: &mut egui::Ui, pointer: &mut Pointer) {
    let idle = pointer.online && !pointer.busy();
    let blocked = if pointer.online {
        "A read is running"
    } else {
        OFFLINE
    };
    if ds::icon_button(
        ui,
        ButtonKind::Quiet,
        ToolbarIcon::Refresh,
        "Read pointer",
        idle,
    )
    .on_hover_text("Read only the address the pointer holds")
    .on_disabled_hover_text(blocked)
    .clicked()
    {
        pointer.read(false);
    }
    let opaque = match pointer.target() {
        Some(Pointee::Opaque(opaque)) => Some(format!("This pointer refers to {opaque}")),
        _ => None,
    };
    if ds::button(
        ui,
        ButtonKind::Primary,
        "Read target",
        idle && opaque.is_none(),
    )
    .on_hover_text("Read the pointer, check it, and read what it points to")
    .on_disabled_hover_text(opaque.as_deref().unwrap_or(blocked))
    .clicked()
    {
        pointer.read(true);
    }
}

fn contents(ui: &mut egui::Ui, key: &Selection, name: &str, pointer: &mut Pointer) {
    let Some(info) = pointer.info().cloned() else {
        unavailable(ui, key, pointer);
        return;
    };
    let mut action = way(ui, &info, name, pointer);
    state(ui, &info, pointer);
    let object = pointer.target().and_then(|target| info.object(target));
    if let Some(object) = object {
        if object.truncated {
            ui.weak(format!(
                "Only the first {} values are shown",
                object.fields.len()
            ));
        }
        action = action.or(fields(ui, &info, object, pointer));
    }
    match action {
        Some(Action::Follow(field)) => pointer.follow(field),
        Some(Action::Back(level)) => pointer.back(level),
        None => {}
    }
}

/// Why there is no type yet.
fn unavailable(ui: &mut egui::Ui, key: &Selection, pointer: &Pointer) {
    let ecu = key.ecu.as_deref().unwrap_or("the ECU");
    let (title, detail) = match &pointer.facts {
        Some(Err(reason)) => ("This pointer cannot be read", reason.clone()),
        _ if pointer.measured => (
            "Waiting for the ECU",
            format!("The measurement of {ecu} restarts to include this pointer. At most {MAX_POINTERS} pointers of one ECU are shown at a time."),
        ),
        _ => (
            "Not measured yet",
            format!("Start the measurement (F9). The pointer can be read as soon as {ecu} is measured; its state is in the status bar."),
        ),
    };
    ds::empty_state_with_icon(ui, ToolbarIcon::Target, title, &detail);
}

/// The variable and every followed pointer; each one is a way back.
fn way(ui: &mut egui::Ui, info: &PreparedPointer, name: &str, pointer: &Pointer) -> Option<Action> {
    let mut action = None;
    let path = pointer.path();
    if path.is_empty() {
        // The toolbar names the variable already.
        return None;
    }
    ui.horizontal_wrapped(|ui| {
        for level in 0..=path.len() {
            let label = match level.checked_sub(1) {
                None => name,
                Some(previous) => {
                    ui.weak("→");
                    info.follow(&path[..previous])
                        .and_then(|target| info.object(target))
                        .and_then(|object| object.fields.get(path[previous] as usize))
                        .map_or("?", |field| shown_path(field))
                }
            };
            if level == path.len() {
                ui.strong(label);
            } else if ui
                .add_enabled(!pointer.busy(), egui::Link::new(label))
                .on_hover_text("Go back to this pointer")
                .clicked()
            {
                action = Some(Action::Back(level));
            }
        }
    });
    action
}

/// Value and state of the last pointer of the way.
fn state(ui: &mut egui::Ui, info: &PreparedPointer, pointer: &Pointer) {
    let (kind, text) = summary(info, pointer);
    ui.horizontal_wrapped(|ui| {
        ds::status(ui, kind, &text);
        if let Some((_, at)) = pointer.result.as_ref().filter(|_| !pointer.busy()) {
            let age = at.elapsed();
            ui.separator();
            ui.weak(age_text(age));
            ui.ctx().request_repaint_after(if age.as_secs() < 60 {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(20)
            });
        }
        if !pointer.online {
            ui.separator();
            ui.weak(OFFLINE);
        }
    });
    let place = if pointer.path().is_empty() {
        format!(
            "{} · stored at {}",
            info.type_name(),
            hex(info.address().into(), 4)
        )
    } else {
        pointer
            .target()
            .map(|target| match target {
                Pointee::Object(_) => info
                    .object(target)
                    .map_or_else(String::new, |object| format!("Points to {}", object.name)),
                Pointee::Opaque(opaque) => format!("Points to {opaque}"),
            })
            .unwrap_or_default()
    };
    ui.weak(place);
}

/// What is known about the last pointer of the way, in words.
fn summary(info: &PreparedPointer, pointer: &Pointer) -> (StatusKind, String) {
    if pointer.busy() {
        let text = match pointer.progress {
            Some((done, total)) if total > 0 => format!("Reading… {done} of {total}"),
            _ => "Reading…".into(),
        };
        return (StatusKind::Info, text);
    }
    if let Some(problem) = &pointer.problem {
        return (StatusKind::Error, problem.clone());
    }
    let Some((result, _)) = &pointer.result else {
        return (StatusKind::Neutral, "Not read yet".into());
    };
    let level = result.values.len().saturating_sub(1);
    let Some(&value) = result.values.last() else {
        return (StatusKind::Neutral, "Not read yet".into());
    };
    let address = address_text(info, value);
    match result.fault {
        // The way is shorter than asked for: an earlier pointer ends it.
        Some(fault) if level < pointer.path().len() && fault != PointerFault::Changed => (
            StatusKind::Warning,
            format!(
                "Ends before this pointer: {} of {} is {address}. {fault}",
                ordinal(level),
                pointer.path().len() + 1
            ),
        ),
        Some(PointerFault::Null) => (StatusKind::Neutral, PointerFault::Null.to_string()),
        Some(fault @ PointerFault::Opaque(_)) => {
            (StatusKind::Neutral, format!("{address} · {fault}"))
        }
        Some(PointerFault::Changed) => (StatusKind::Warning, PointerFault::Changed.to_string()),
        Some(fault) => (StatusKind::Error, format!("{address} · {fault}")),
        None => (StatusKind::Success, address),
    }
}

fn ordinal(level: usize) -> String {
    format!("pointer {}", level + 1)
}

fn age_text(age: Duration) -> String {
    match age.as_secs() {
        0 => "read just now".into(),
        seconds @ 1..60 => format!("read {seconds} s ago"),
        seconds => format!("read {} min ago", seconds / 60),
    }
}

/// An address with the function or variable that is there.
fn address_text(info: &PreparedPointer, value: u64) -> String {
    let address = hex(value, info.width());
    match info.name_at(value) {
        Some((name, 0)) => format!("{address} ({name})"),
        Some((name, offset)) => format!("{address} ({name} + {offset})"),
        None => address,
    }
}

fn shown_path(field: &Field) -> &str {
    if field.path.is_empty() {
        "(value)"
    } else {
        &field.path
    }
}

/// Text of one value of the object.
fn value_text(info: &PreparedPointer, field: &Field, value: RawValue) -> String {
    let raw = match value {
        RawValue::Unsigned(0) if matches!(field.content, Content::Pointer(_)) => {
            return "null".into()
        }
        RawValue::Unsigned(value) if matches!(field.content, Content::Pointer(_)) => {
            return address_text(info, value)
        }
        RawValue::Unsigned(value) => i64::try_from(value).ok(),
        RawValue::Signed(value) => Some(value),
        _ => None,
    };
    let label = raw.and_then(|raw| {
        let at = field
            .labels
            .binary_search_by_key(&raw, |entry| entry.raw)
            .ok()?;
        Some(field.labels[at].label.as_str())
    });
    match label {
        Some(label) => format!("{value} ({label})"),
        None => value.to_string(),
    }
}

/// Why a pointer inside the object cannot be followed.
fn dead_end(
    info: &PreparedPointer,
    pointer: &Pointer,
    target: Pointee,
    value: Option<u64>,
) -> Option<String> {
    if let Pointee::Opaque(opaque) = target {
        return Some(format!("Points to {opaque}"));
    }
    if pointer.busy() {
        return Some("A read is running".into());
    }
    if pointer.path().len() >= MAX_HOPS {
        return Some(format!("At most {MAX_HOPS} pointers are followed"));
    }
    info.check(target, value?)
        .err()
        .map(|fault| fault.to_string())
}

/// The object as a table: names and types from the firmware, and the values
/// once they have been read.
fn fields(
    ui: &mut egui::Ui,
    info: &PreparedPointer,
    object: &ObjectType,
    pointer: &Pointer,
) -> Option<Action> {
    let mut action = None;
    let values = pointer
        .result
        .as_ref()
        .and_then(|(result, _)| result.object.as_deref());
    // At most MAX_FIELDS rows, so the eager shared table is enough.
    egui::ScrollArea::both()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ds::table(ui, "pointer-fields", true, |ui| {
                for title in ["Name", "", "Value", "Type"] {
                    ds::table_header(ui, title);
                }
                ui.end_row();
                for (index, field) in object.fields.iter().enumerate() {
                    let value = values.and_then(|values| *values.get(index)?);
                    ui.label(shown_path(field));
                    // Before the value, so that it stays in its place.
                    if follow_button(ui, info, field, value, pointer) {
                        action = Some(Action::Follow(index as u32));
                    }
                    if let Content::Unsupported(reason) = field.content {
                        ui.weak(reason);
                    } else if let Some(value) = value {
                        ui.monospace(value_text(info, field, value));
                    } else {
                        ui.weak("–");
                    }
                    ui.weak(&field.type_name);
                    ui.end_row();
                }
            });
        });
    action
}

/// The button of a pointer inside the object; an empty cell for other values.
fn follow_button(
    ui: &mut egui::Ui,
    info: &PreparedPointer,
    field: &Field,
    value: Option<RawValue>,
    pointer: &Pointer,
) -> bool {
    let Content::Pointer(target) = field.content else {
        ui.label("");
        return false;
    };
    let address = match value {
        Some(RawValue::Unsigned(address)) => Some(address),
        _ => None,
    };
    let reason = dead_end(info, pointer, target, address);
    let button = ds::button(ui, ButtonKind::Quiet, "Follow", reason.is_none());
    button
        .clone()
        .accessible_name(format!("Follow {}", shown_path(field)));
    button
        .on_hover_text(if pointer.online {
            "Read what this pointer points to"
        } else {
            "Show the type this pointer points to"
        })
        .on_disabled_hover_text(reason.unwrap_or_default())
        .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::xcp::calibration::PointerResult;

    const FIRST: u64 = 0x7000_00a0;

    fn result(values: &[u64], fault: Option<PointerFault>) -> PointerResult {
        PointerResult {
            values: values.to_vec(),
            fault,
            object: None,
        }
    }

    #[test]
    fn only_the_pointer_is_saved() {
        let encode = |view: &PointerView| serde_json::to_string(view).unwrap();
        assert_eq!(encode(&PointerView::default()), "{}");
        let text = r#"{"pointer":{"root":"list","unit":"a.c","scope":[],"ecu":"ecu"}}"#;
        let view: PointerView = serde_json::from_str(text).unwrap();
        assert!(view.shown().is_some());
        assert_eq!(encode(&view), text);
        assert!(serde_json::from_str::<PointerView>(r#"{"address":1}"#).is_err());
    }

    #[test]
    fn the_state_names_the_address_or_the_reason() {
        let text = |name, path: &[u32], result| {
            let pointer = pointers::tests::pointer(name, path, result);
            summary(pointer.info().unwrap(), &pointer)
        };
        assert_eq!(
            text("fault_list", &[], result(&[FIRST + 12], None)),
            (
                StatusKind::Success,
                "0x700000AC (fault_memory + 12)".to_owned()
            )
        );
        let null = Some(PointerFault::Null);
        assert_eq!(
            text("fault_list", &[], result(&[0], null)).0,
            StatusKind::Neutral
        );
        // The list ended before the third entry.
        let (kind, words) = text("fault_list", &[5, 5], result(&[FIRST, 0], null));
        assert_eq!(kind, StatusKind::Warning);
        assert_eq!(
            words,
            "Ends before this pointer: pointer 2 of 3 is 0x00000000. Null: points to nothing"
        );
        let (kind, words) = text(
            "fault_list",
            &[],
            result(&[0x1234], Some(PointerFault::OutsideRanges)),
        );
        assert_eq!(kind, StatusKind::Error);
        assert!(words.starts_with("0x00001234 · Outside"), "{words}");
        let opaque = PointerFault::Opaque(canexus_core::xcp::calibration::Opaque::Function);
        let (kind, words) = text("idle_hook", &[], result(&[0x8000_0001], Some(opaque)));
        assert_eq!(kind, StatusKind::Neutral);
        assert_eq!(
            words,
            "0x80000001 (_start) · Points to a function, not data"
        );
    }

    #[test]
    fn a_pointer_that_leads_nowhere_cannot_be_followed() {
        let pointer = pointers::tests::pointer("fault_list", &[], result(&[FIRST], None));
        let info = pointer.info().unwrap();
        let target = info.target();
        let reason = |value| dead_end(info, &pointer, target, value);
        assert_eq!(reason(Some(FIRST + 12)), None);
        assert_eq!(reason(None), None, "the types are known without a value");
        assert!(reason(Some(0)).unwrap().starts_with("Null"));
        assert!(reason(Some(FIRST + 1)).is_some());
        let long = pointers::tests::pointer("fault_list", &[5; MAX_HOPS], result(&[0], None));
        assert!(dead_end(info, &long, target, None).is_some());
        let next = &info.object(target).unwrap().fields[5];
        assert_eq!(value_text(info, next, RawValue::Unsigned(0)), "null");
        assert_eq!(
            value_text(info, next, RawValue::Unsigned(FIRST)),
            "0x700000A0 (fault_memory)"
        );
    }
}
