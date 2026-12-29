//! Takes limits and conversions of calibration parameters from the A2L file of
//! their ECU (REQ-CAL-011).
//!
//! The user starts this for the parameters of a Calibration Table. What is in
//! the project already stays. The new facts are ordinary ones of the project:
//! nothing reads the A2L file when a value is shown or written.

use std::{
    cell::RefCell,
    collections::{btree_map::Entry, BTreeMap},
    sync::mpsc,
    thread,
};

use canexus_core::symbol_search::a2l::{NoLimits, Parameter, Scale};
use canexus_project::{xcp_conversions::Conversion, xcp_ecu, xcp_limits::Limits, LoadedProject};
use eframe::egui;

use super::{limits, resolution};
use crate::{design_system::components::StatusKind, project_ui::ProjectUi};

/// ECU and qualified path of a parameter.
type Target = (String, String);
/// Parameters of the A2L file by ECU.
pub(super) type ByEcu = BTreeMap<String, Vec<Parameter>>;
pub(super) type Files = Result<ByEcu, String>;

/// Result of the last transfer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Note {
    pub(crate) kind: StatusKind,
    pub(crate) text: String,
    /// What was not taken for a parameter and why.
    pub(crate) details: Vec<String>,
}

#[derive(Debug)]
struct Job {
    targets: Vec<Target>,
    receiver: mpsc::Receiver<Files>,
}

#[derive(Default)]
struct State {
    /// The opened project the job and the note belong to.
    generation: u64,
    request: Option<Vec<Target>>,
    job: Option<Job>,
    note: Option<Note>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// Asks the host for the limits and conversions of these parameters.
pub(crate) fn request(targets: Vec<Target>) {
    STATE.with_borrow_mut(|state| {
        state.request = Some(targets);
        state.note = None;
    });
}

/// Whether files are read now.
pub(crate) fn busy() -> bool {
    STATE.with_borrow(|state| state.request.is_some() || state.job.is_some())
}

pub(crate) fn note() -> Option<Note> {
    STATE.with_borrow(|state| state.note.clone())
}

fn error(text: String) -> Note {
    Note {
        kind: StatusKind::Error,
        text,
        details: Vec::new(),
    }
}

/// Starts a requested transfer and stages the facts of a finished one.
/// Before [`limits::apply`], which takes them into the project.
pub(crate) fn apply(project: &ProjectUi, ctx: &egui::Context) {
    STATE.with_borrow_mut(|state| {
        let generation = project.elf_generation();
        if state.generation != generation {
            state.generation = generation;
            state.job = None;
            state.note = None;
        }
        if let Some(targets) = state.request.take() {
            match project
                .open_project()
                .ok_or_else(|| "No project is open".to_owned())
                .and_then(|opened| start(opened, &targets, ctx))
            {
                Ok(receiver) => {
                    state.job = Some(Job { targets, receiver });
                }
                Err(reason) => state.note = Some(error(reason)),
            }
        }
        let Some(job) = &state.job else {
            return;
        };
        let files = match job.receiver.try_recv() {
            Ok(files) => files,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Reading the A2L file failed".into()),
        };
        state.note = Some(match files {
            Ok(files) => take_over(&job.targets, &files),
            Err(reason) => error(reason),
        });
        state.job = None;
    });
}

/// Reads the A2L file of every ECU in `targets` off the GUI thread.
pub(super) fn start(
    project: &LoadedProject,
    targets: &[Target],
    ctx: &egui::Context,
) -> Result<mpsc::Receiver<Files>, String> {
    let mut inputs = BTreeMap::new();
    for ecu in xcp_ecu::ecu_definitions(&project.objects)
        .into_iter()
        .filter_map(Result::ok)
    {
        if let Some(path) = ecu
            .a2l
            .as_ref()
            .filter(|_| targets.iter().any(|(id, _)| *id == ecu.id))
        {
            let input = resolution::a2l_input(project, path)
                .map_err(|reason| format!("{}: {reason}", ecu.id))?;
            inputs.insert(ecu.id, input);
        }
    }
    if inputs.is_empty() {
        return Err("No A2L file. Choose one in the ECU setup first.".into());
    }
    let ctx = ctx.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("from-a2l".into())
        .spawn(move || {
            let files = inputs
                .into_iter()
                .map(|(ecu, input)| match resolution::read_a2l(&input) {
                    Ok(a2l) => Ok((ecu, a2l.parameters)),
                    Err(reason) => Err(format!("A2L of {ecu}: {reason}")),
                })
                .collect();
            let _ = sender.send(files);
            ctx.request_repaint();
        })
        .map_err(|reason| format!("Cannot read the A2L file: {reason}"))?;
    Ok(receiver)
}

/// What a parameter can take over.
enum Step {
    /// New in the project.
    Taken,
    /// The project has it already.
    Known,
    /// The project has something else, which stays.
    Kept(String),
    Missing(String),
}

/// Asks for the limits and conversions the project does not have yet.
fn take_over(targets: &[Target], files: &BTreeMap<String, Vec<Parameter>>) -> Note {
    let known: BTreeMap<_, _> = files
        .iter()
        .map(|(ecu, parameters)| (ecu.as_str(), by_path(parameters)))
        .collect();
    // Limits and conversions, with the array or variable they are asked for.
    let mut asked = [Vec::<Target>::new(), Vec::new()];
    let mut taken = [0, 0];
    let (mut kept, mut without) = (0, 0);
    let mut details = Vec::new();
    for (ecu, path) in targets {
        let found = known
            .get(ecu.as_str())
            .and_then(|paths| with_arrays(path).find_map(|part| Some((part, paths.get(part)?))));
        let Some((part, facts)) = found else {
            without += 1;
            details.push(format!("{path}: not in the A2L file"));
            continue;
        };
        let target = (ecu.clone(), part.to_owned());
        let mut reasons = Vec::new();
        let mut keeps = false;
        for (kind, step) in [
            // Another element of the same array has asked already.
            if asked[0].contains(&target) {
                Step::Taken
            } else {
                take_limits(ecu, path, part, &facts.limits)
            },
            if asked[1].contains(&target) {
                Step::Taken
            } else {
                take_conversion(ecu, path, part, &facts.scale)
            },
        ]
        .into_iter()
        .enumerate()
        {
            match step {
                Step::Taken => {
                    taken[kind] += 1;
                    if !asked[kind].contains(&target) {
                        asked[kind].push(target.clone());
                    }
                }
                Step::Known => {}
                Step::Kept(reason) => {
                    keeps = true;
                    reasons.push(reason);
                }
                Step::Missing(reason) => reasons.push(reason),
            }
        }
        if keeps {
            kept += 1;
        } else if !reasons.is_empty() {
            without += 1;
        }
        if !reasons.is_empty() {
            details.push(format!("{path}: {}", reasons.join("; ")));
        }
    }
    let count = |number: usize| match number {
        1 => "1 parameter".to_owned(),
        _ => format!("{number} parameters"),
    };
    let mut text = match taken {
        [0, 0] => "Nothing new in the A2L file.".to_owned(),
        [limits, 0] => format!("Limits of {} taken from the A2L file.", count(limits)),
        [0, scales] => format!("Conversion of {} taken from the A2L file.", count(scales)),
        [limits, scales] => format!(
            "Limits of {} and conversion of {} taken from the A2L file.",
            count(limits),
            count(scales)
        ),
    };
    if kept > 0 {
        text.push_str(&format!(" {} with other entries unchanged.", count(kept)));
    }
    if without > 0 {
        text.push_str(&format!(
            " {} not or not fully found in it.",
            count(without)
        ));
    }
    Note {
        kind: if taken == [0, 0] {
            StatusKind::Neutral
        } else {
            StatusKind::Success
        },
        text,
        details,
    }
}

fn take_limits(ecu: &str, path: &str, part: &str, found: &FoundLimits) -> Step {
    let (min, max) = match found {
        Ok(range) => *range,
        Err(reason) => {
            return Step::Missing(
                match reason {
                    Some(NoLimits::None) => "no limits in the A2L file",
                    Some(NoLimits::Conversion) => "the conversion in the A2L file is not linear",
                    Some(NoLimits::Meaning) => {
                        "the limits in the A2L file are not those of the whole value"
                    }
                    None => "the A2L file has different limits for it",
                }
                .to_owned(),
            )
        }
    };
    let new = Limits {
        min: Some(min),
        max: Some(max),
    };
    match limits::of_path(ecu, path) {
        None => {
            limits::request(ecu, part, new);
            Step::Taken
        }
        Some(Ok(own)) if own == new => Step::Known,
        Some(_) => Step::Kept(format!("keeps its limits, the A2L file has {min} to {max}")),
    }
}

/// A conversion that is missing is named by [`take_limits`] already.
fn take_conversion(ecu: &str, path: &str, part: &str, found: &FoundScale) -> Step {
    let scale = match found {
        Ok(Some(scale)) => scale,
        Ok(None) => return Step::Known,
        Err(()) => {
            return Step::Missing("the A2L file has different conversions for it".to_owned())
        }
    };
    let new = Conversion {
        factor: scale.factor,
        offset: scale.offset,
        unit: scale.unit.clone(),
    };
    if !new.valid() {
        return Step::Missing("the unit in the A2L file is too long".to_owned());
    }
    match limits::conversion_of_path(ecu, path) {
        None if new == Conversion::default() => Step::Known,
        None => {
            limits::request_conversion(ecu, part, new);
            Step::Taken
        }
        Some(Ok(own)) if own == new => Step::Known,
        Some(_) => Step::Kept(format!(
            "keeps its conversion, the A2L file has {}",
            limits::formula(&new)
        )),
    }
}

/// Takes the conversion of a whole array if the project has none. `false` if
/// nothing was taken.
pub(super) fn take_array_conversion(ecu: &str, path: &str, facts: &Facts) -> bool {
    matches!(take_conversion(ecu, path, path, &facts.scale), Step::Taken)
}

/// `Err(None)`: different ones for one variable.
type FoundLimits = Result<(f64, f64), Option<NoLimits>>;
/// `Err`: different ones for one variable.
type FoundScale = Result<Option<Scale>, ()>;

#[derive(Debug)]
pub(super) struct Facts {
    limits: FoundLimits,
    scale: FoundScale,
    /// Paths of the arrays with the points of the columns and rows. `Err`:
    /// different ones for one variable.
    pub(super) axes: Result<[Option<String>; 2], ()>,
}

/// Limits, conversions and axes by the path a variable has here.
pub(super) fn by_path(parameters: &[Parameter]) -> BTreeMap<String, Facts> {
    let mut found = BTreeMap::new();
    let mut add = |path: String, parameter: &Parameter| {
        let limits = parameter.limits.map_err(Some);
        let scale = Ok(parameter.scale.clone());
        let axes = Ok(parameter
            .axes
            .each_ref()
            .map(|axis| axis.as_deref().map(subscripts)));
        match found.entry(path) {
            Entry::Vacant(entry) => {
                entry.insert(Facts {
                    limits,
                    scale,
                    axes,
                });
            }
            Entry::Occupied(mut entry) => {
                let known: &mut Facts = entry.get_mut();
                if known.limits != limits {
                    known.limits = Err(None);
                }
                if known.scale != scale {
                    known.scale = Err(());
                }
                if known.axes != axes {
                    known.axes = Err(());
                }
            }
        }
    };
    for parameter in parameters {
        let path = subscripts(&parameter.name);
        if let Some(symbol) = parameter.symbol.as_deref().map(subscripts) {
            if symbol != path {
                add(symbol, parameter);
            }
        }
        add(path, parameter);
    }
    found
}

/// Some tools write `name[3]` as `name._3_`, because older A2L versions have no
/// brackets in names.
fn subscripts(name: &str) -> String {
    name.split('.')
        .fold(String::with_capacity(name.len()), |mut path, part| {
            let index = part
                .strip_prefix('_')
                .and_then(|rest| rest.strip_suffix('_'))
                .filter(|index| {
                    !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
                });
            match index {
                Some(index) if !path.is_empty() => {
                    path.push('[');
                    path.push_str(index);
                    path.push(']');
                }
                _ => {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(part);
                }
            }
            path
        })
}

/// `a[1][2]`, then the arrays it is in: `a[1]`, `a`.
fn with_arrays(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(path), |path| {
        Some(path.strip_suffix(']')?.rsplit_once('[')?.0)
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn parameter(name: &str, symbol: Option<&str>, limits: FoundLimits) -> Parameter {
        Parameter {
            name: name.into(),
            symbol: symbol.map(Into::into),
            limits: limits.map_err(Option::unwrap),
            scale: symbol.map(|_| Scale {
                factor: 2.0,
                offset: 0.0,
                unit: if name == "y" { "V" } else { "A" }.into(),
            }),
            axes: [Some(format!("{name}._1_")), None],
        }
    }

    #[test]
    fn names_of_the_file_become_paths() {
        for (name, path) in [
            ("a", "a"),
            ("a.b", "a.b"),
            ("a._3_._12_.b", "a[3][12].b"),
            ("a[3].b", "a[3].b"),
            ("_3_", "_3_"),
            ("a._x_", "a._x_"),
            ("a.__", "a.__"),
        ] {
            assert_eq!(subscripts(name), path);
        }
        assert_eq!(
            with_arrays("a[1].b[2][3]").collect::<Vec<_>>(),
            ["a[1].b[2][3]", "a[1].b[2]", "a[1].b"]
        );
        // Two parameters for one variable.
        let found = by_path(&[
            parameter("x", Some("shared"), Ok((0.0, 1.0))),
            parameter("y", Some("shared"), Ok((0.0, 2.0))),
            parameter("same", Some("same"), Ok((0.0, 2.0))),
        ]);
        assert_eq!(found["shared"].limits, Err(None));
        assert_eq!(found["shared"].scale, Err(()));
        assert_eq!(found["shared"].axes, Err(()));
        assert_eq!(found["same"].axes, Ok([Some("same[1]".into()), None]));
        assert_eq!(found["same"].limits, Ok((0.0, 2.0)));
        assert!(found["same"].scale.as_ref().unwrap().is_some());
        assert_eq!(found["x"].limits, Ok((0.0, 1.0)));
    }

    /// The demo project with these objects in the A2L file of its ECU.
    pub(crate) fn demo_with_a2l(dir: &std::path::Path, objects: &str) -> ProjectUi {
        crate::demo_project::materialize(dir).unwrap();
        std::fs::write(
            dir.join("firmware/demo.a2l"),
            format!(
                "ASAP2_VERSION 1 71 /begin PROJECT p \"\" /begin MODULE m \"\"\n\
                 /begin COMPU_METHOD tenth \"\" LINEAR \"%5.1\" \"V\" COEFFS_LINEAR 0.1 0\n\
                 /end COMPU_METHOD\n{objects}/end MODULE /end PROJECT\n"
            ),
        )
        .unwrap();
        for (file, from, to) in [
            (
                "canexus.toml",
                "[resources]",
                "[resources]\na2l = [\"firmware/demo.a2l\"]",
            ),
            (
                "canexus/ecus/demo_ecu.toml",
                "elf = ",
                "a2l = \"firmware/demo.a2l\"\nelf = ",
            ),
        ] {
            let path = dir.join(file);
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains(from), "{text}");
            std::fs::write(path, text.replacen(from, to, 1)).unwrap();
        }
        super::super::variable_search::tests::reopen(dir)
    }

    #[test]
    fn missing_limits_come_from_the_file_and_own_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let item = |name: &str, rest: &str| {
            format!("/begin CHARACTERISTIC {name} \"\" {rest} /end CHARACTERISTIC\n")
        };
        let a2l = [
            item(
                "fan",
                "VALUE 0 R 0 tenth 80 110 SYMBOL_LINK \"battery_voltage_v\" 0",
            ),
            item(
                "cal_boost_curve_hpa",
                "VAL_BLK 0 R 0 NO_COMPU_METHOD 0 3000",
            ),
            item("cal_injector_trim", "VAL_BLK 0 R 0 NO_COMPU_METHOD 1 2"),
            item("gear_table", "VAL_BLK 0 R 0 words 1 2"),
        ]
        .concat();
        let mut project = demo_with_a2l(dir.path(), &a2l);
        let ctx = egui::Context::default();
        let target = |path: &str| ("demo_ecu".to_owned(), path.to_owned());
        let mut frame = |own: Option<(&str, Limits)>| {
            if let Some((path, own)) = own {
                limits::request("demo_ecu", path, own);
            }
            apply(&project, &ctx);
            limits::apply(&mut project);
            limits::update(&project);
        };
        let own = Limits {
            min: None,
            max: Some(5.0),
        };
        frame(Some(("cal_injector_trim[1]", own)));

        request(vec![
            target("battery_voltage_v"),
            target("cal_boost_curve_hpa[0]"),
            target("cal_boost_curve_hpa[1]"),
            target("cal_injector_trim[1]"),
            target("gear_table[0]"),
            target("engine.engine_speed_rpm"),
        ]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while busy() {
            frame(None);
            assert!(Instant::now() < deadline, "the file was not read");
            thread::sleep(Duration::from_millis(2));
        }
        frame(None);
        let range = |min, max| {
            Some(Ok(Limits {
                min: Some(min),
                max: Some(max),
            }))
        };
        let of = |path| limits::of_path("demo_ecu", path);
        assert_eq!(limits::problem(), None);
        assert_eq!(of("battery_voltage_v"), range(800.0, 1100.0));
        assert_eq!(of("cal_boost_curve_hpa[3]"), range(0.0, 3000.0));
        assert_eq!(of("cal_injector_trim[1]"), Some(Ok(own)));
        assert_eq!(of("gear_table[0]"), None);
        let conversion = |path| limits::conversion_of_path("demo_ecu", path);
        let volt = Conversion {
            factor: 0.1,
            offset: 0.0,
            unit: "V".into(),
        };
        assert_eq!(conversion("battery_voltage_v"), Some(Ok(volt)));
        assert_eq!(
            conversion("cal_boost_curve_hpa[3]"),
            None,
            "stored as it is"
        );
        let note = note().unwrap();
        assert_eq!(
            note.text,
            "Limits of 3 parameters and conversion of 1 parameter taken from the A2L file. \
             1 parameter with other entries unchanged. \
             2 parameters not or not fully found in it."
        );
        assert_eq!(
            note.details,
            [
                "cal_injector_trim[1]: keeps its limits, the A2L file has 1 to 2",
                "gear_table[0]: the conversion in the A2L file is not linear",
                "engine.engine_speed_rpm: not in the A2L file",
            ]
        );

        // An ECU without an A2L file.
        request(vec![("other".into(), "a".into())]);
        frame(None);
        assert!(!busy());
        assert_eq!(super::note().unwrap().kind, StatusKind::Error);
    }
}
