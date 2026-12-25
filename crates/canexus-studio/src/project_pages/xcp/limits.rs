//! Allowed range of calibration parameters (REQ-CAL-011).
//!
//! Limits belong to the project (`canexus/metadata`) and apply as soon as
//! they are entered; Save Project publishes them. [`super::measure`] reads
//! them once per frame, the widgets ask for changes, and the host stages
//! those. Whoever writes a value asks [`refusal`] right before sending.

use std::cell::RefCell;

use canexus_core::{measurement::xcp::XcpSignalKey, xcp::scalar::RawValue};
use canexus_project::{
    discovery::Kind,
    objects::ObjectId,
    xcp_limits::{self, LimitTable, Limits, Unreadable},
};

use crate::project_ui::ProjectUi;

#[derive(Default)]
struct State {
    /// Metadata files `table` was read from.
    source: Vec<(ObjectId, String)>,
    table: LimitTable,
    requests: Vec<(String, String, Limits)>,
    /// Parameter whose last change was refused, and why.
    problem: Option<(String, String)>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// Reads the limits of the open project, unsaved ones included.
pub(super) fn update(project: &ProjectUi) {
    let files = || {
        project
            .symbol_catalog()
            .into_iter()
            .flat_map(|catalog| catalog.files())
            .filter(|(id, _)| id.0 == Kind::Metadata)
    };
    STATE.with_borrow_mut(|state| {
        let same = files().count() == state.source.len()
            && files()
                .zip(&state.source)
                .all(|((id, file), known)| *id == known.0 && file.text == known.1);
        if !same {
            state.source = files()
                .map(|(id, file)| (id.clone(), file.text.clone()))
                .collect();
            state.table = project
                .symbol_catalog()
                .map(LimitTable::read)
                .unwrap_or_default();
        }
    });
}

/// Whether an element of an array has limits of its own.
pub(super) fn inside(ecu: &str, path: &str) -> bool {
    STATE.with_borrow(|state| state.table.inside(ecu, path))
}

/// Limits of a parameter; `Err` if the stored ones cannot be used.
pub(crate) fn of_path(ecu: &str, path: &str) -> Option<Result<Limits, Unreadable>> {
    STATE.with_borrow(|state| state.table.of(ecu, path))
}

pub(crate) fn of(key: &XcpSignalKey) -> Option<Result<Limits, Unreadable>> {
    of_path(key.ecu()?.as_str(), key.name())
}

/// Asks the host to change the limits of a parameter.
pub(crate) fn request(ecu: &str, path: &str, limits: Limits) {
    STATE.with_borrow_mut(|state| {
        state.problem = None;
        state
            .requests
            .push((ecu.to_owned(), path.to_owned(), limits));
    });
}

/// Parameter whose last change was refused and why, until the next change.
pub(crate) fn problem() -> Option<(String, String)> {
    STATE.with_borrow(|state| state.problem.clone())
}

/// Stages the requested changes in the project draft.
pub(crate) fn apply(project: &mut ProjectUi) {
    let requests = STATE.with_borrow_mut(|state| std::mem::take(&mut state.requests));
    for (ecu, path, limits) in requests {
        let result = match project.symbol_catalog() {
            Some(catalog) => xcp_limits::with_limits(catalog, &ecu, &path, limits)
                .map_err(str::to_owned)
                .and_then(|change| {
                    change.map_or(Ok(()), |(id, table)| project.stage_xcp_metadata(id, table))
                }),
            None => Err("No project is open".to_owned()),
        };
        if let Err(reason) = result {
            STATE.with_borrow_mut(|state| state.problem = Some((path, reason)));
        }
    }
}

/// Why `value` must not be written, if so.
pub(crate) fn refusal(
    limits: Option<Result<Limits, Unreadable>>,
    value: RawValue,
) -> Option<String> {
    let limits = match limits? {
        Ok(limits) => limits,
        Err(Unreadable) => return Some("The limits in the project metadata are unreadable".into()),
    };
    // A limit typed as 0.1 is meant as the nearest value of the type.
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    let (number, single) = match value {
        RawValue::Unsigned(value) => (value as f64, false),
        RawValue::Signed(value) => (value as f64, false),
        RawValue::Float32Bits(bits) => (f64::from(f32::from_bits(bits)), true),
        RawValue::Float64Bits(bits) => (f64::from_bits(bits), false),
        RawValue::Bool(value) => (f64::from(u8::from(value)), false),
    };
    #[allow(clippy::cast_possible_truncation)]
    let bound = |limit: f64| {
        if single {
            f64::from(limit as f32)
        } else {
            limit
        }
    };
    if let Some(min) = limits.min.filter(|&min| number < bound(min)) {
        return Some(format!("Below the limit {min}"));
    }
    let max = limits.max.filter(|&max| number > bound(max))?;
    Some(format!("Above the limit {max}"))
}

/// The limits in words, for hints.
pub(crate) fn text(limits: Limits) -> String {
    match (limits.min, limits.max) {
        (Some(min), Some(max)) => format!("Allowed: {min} to {max}"),
        (Some(min), None) => format!("Allowed: {min} or more"),
        (None, Some(max)) => format!("Allowed: {max} or less"),
        (None, None) => "No limits".to_owned(),
    }
}

/// A limit as typed; empty text is no limit.
pub(crate) fn parse(text: &str) -> Result<Option<f64>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
        .map(Some)
        .ok_or(())
}

#[cfg(test)]
pub(super) fn set_for_test(entries: &str, ecu: &str) {
    use canexus_project::objects::Catalog;
    let text = format!("schema_version = 1\nid = \"{ecu}\"\necu = \"{ecu}\"\n{entries}");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("canexus/metadata")).unwrap();
    std::fs::create_dir_all(dir.path().join("canexus/ecus")).unwrap();
    std::fs::write(
        dir.path().join("canexus.toml"),
        "schema_version = 1\n[project]\nname = \"p\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(format!("canexus/ecus/{ecu}.toml")),
        format!("schema_version = 1\nid = \"{ecu}\"\n"),
    )
    .unwrap();
    std::fs::write(
        dir.path().join(format!("canexus/metadata/{ecu}.toml")),
        text,
    )
    .unwrap();
    let project = canexus_project::load(&dir.path().join("canexus.toml")).unwrap();
    let catalog: &Catalog = &project.objects;
    STATE.with_borrow_mut(|state| state.table = LimitTable::read(catalog));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_compared_in_their_own_type() {
        let limits = |min, max| Some(Ok(Limits { min, max }));
        let float = |value: f32| RawValue::Float32Bits(value.to_bits());
        // 0.1 as a 32-bit float is slightly more than the decimal 0.1.
        assert_eq!(refusal(limits(None, Some(0.1)), float(0.1)), None);
        assert_eq!(
            refusal(limits(None, Some(0.1)), float(0.11)).as_deref(),
            Some("Above the limit 0.1")
        );
        assert_eq!(
            refusal(limits(Some(-5.0), None), RawValue::Signed(-6)).as_deref(),
            Some("Below the limit -5")
        );
        assert_eq!(
            refusal(limits(Some(-5.0), None), RawValue::Signed(-5)),
            None
        );
        assert_eq!(refusal(None, RawValue::Unsigned(u64::MAX)), None);
        assert!(refusal(Some(Err(Unreadable)), RawValue::Unsigned(1)).is_some());
        assert_eq!(parse(" 1.5 "), Ok(Some(1.5)));
        assert_eq!(parse(""), Ok(None));
        assert!(parse("inf").is_err() && parse("x").is_err());
    }
}
