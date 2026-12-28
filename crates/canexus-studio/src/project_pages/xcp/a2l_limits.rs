//! Takes the limits of calibration parameters from the A2L file of their ECU
//! (REQ-CAL-011).
//!
//! The user starts this for the parameters of a Calibration Table. Limits that
//! are in the project already stay. The new ones are ordinary limits of the
//! project: nothing reads the A2L file when a value is written.

use std::{cell::RefCell, collections::BTreeMap, sync::mpsc, thread};

use canexus_core::symbol_search::a2l::{NoLimits, Parameter};
use canexus_project::{xcp_ecu, xcp_limits::Limits, LoadedProject};
use eframe::egui;

use super::{limits, resolution};
use crate::{design_system::components::StatusKind, project_ui::ProjectUi};

/// ECU and qualified path of a parameter.
type Target = (String, String);
type Files = Result<BTreeMap<String, Vec<Parameter>>, String>;

/// Result of the last transfer.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Note {
    pub(crate) kind: StatusKind,
    pub(crate) text: String,
    /// Parameters without new limits and why.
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

/// Asks the host for the limits of these parameters.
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

/// Starts a requested transfer and stages the limits of a finished one.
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
fn start(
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
        .name("a2l-limits".into())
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

/// Asks for the limits the project does not have yet.
fn take_over(targets: &[Target], files: &BTreeMap<String, Vec<Parameter>>) -> Note {
    let known: BTreeMap<_, _> = files
        .iter()
        .map(|(ecu, parameters)| (ecu.as_str(), by_path(parameters)))
        .collect();
    let (mut added, mut kept) = (Vec::<Target>::new(), 0);
    let (mut covered, mut details) = (0, Vec::new());
    for (ecu, path) in targets {
        let found = known
            .get(ecu.as_str())
            .and_then(|paths| with_arrays(path).find_map(|part| Some((part, *paths.get(part)?))));
        let reason = match found {
            // Another element of the same array.
            Some((part, Ok(_))) if added.iter().any(|(id, of)| id == ecu && of == part) => {
                covered += 1;
                continue;
            }
            Some((part, Ok((min, max)))) => {
                let new = Limits {
                    min: Some(min),
                    max: Some(max),
                };
                match limits::of_path(ecu, path) {
                    None => {
                        limits::request(ecu, part, new);
                        added.push((ecu.clone(), part.to_owned()));
                        covered += 1;
                        continue;
                    }
                    Some(Ok(own)) if own == new => continue,
                    Some(_) => {
                        kept += 1;
                        format!("keeps its limits, the A2L file has {min} to {max}")
                    }
                }
            }
            Some((_, Err(Some(NoLimits::None)))) => "no limits in the A2L file".to_owned(),
            Some((_, Err(Some(NoLimits::Conversion)))) => {
                "the conversion in the A2L file is not linear".to_owned()
            }
            Some((_, Err(Some(NoLimits::Meaning)))) => {
                "the limits in the A2L file are not those of the whole value".to_owned()
            }
            Some((_, Err(None))) => "the A2L file has different limits for it".to_owned(),
            None => "not in the A2L file".to_owned(),
        };
        details.push(format!("{path}: {reason}"));
    }
    let count = |number: usize| match number {
        1 => "1 parameter".to_owned(),
        _ => format!("{number} parameters"),
    };
    let mut text = match covered {
        0 => "No new limits in the A2L file.".to_owned(),
        _ => format!("Limits of {} taken from the A2L file.", count(covered)),
    };
    if kept > 0 {
        text.push_str(&format!(" {} with other limits unchanged.", count(kept)));
    }
    let without = details.len() - kept;
    if without > 0 {
        text.push_str(&format!(" {} without limits from it.", count(without)));
    }
    Note {
        kind: if covered > 0 {
            StatusKind::Success
        } else {
            StatusKind::Neutral
        },
        text,
        details,
    }
}

/// Limits by the path a variable has here. `Err(None)`: different ones.
type Found = Result<(f64, f64), Option<NoLimits>>;

fn by_path(parameters: &[Parameter]) -> BTreeMap<String, Found> {
    let mut found = BTreeMap::new();
    let mut add = |path: String, limits: Result<(f64, f64), NoLimits>| {
        let limits = limits.map_err(Some);
        found
            .entry(path)
            .and_modify(|known: &mut Found| {
                if *known != limits {
                    *known = Err(None);
                }
            })
            .or_insert(limits);
    };
    for parameter in parameters {
        let path = subscripts(&parameter.name);
        if let Some(symbol) = parameter.symbol.as_deref().map(subscripts) {
            if symbol != path {
                add(symbol, parameter.limits);
            }
        }
        add(path, parameter.limits);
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
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn parameter(name: &str, symbol: Option<&str>, limits: Found) -> Parameter {
        Parameter {
            name: name.into(),
            symbol: symbol.map(Into::into),
            limits: limits.map_err(Option::unwrap),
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
        assert_eq!(found["shared"], Err(None));
        assert_eq!(found["same"], Ok((0.0, 2.0)));
        assert_eq!(found["x"], Ok((0.0, 1.0)));
    }

    #[test]
    fn missing_limits_come_from_the_file_and_own_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        crate::demo_project::materialize(dir.path()).unwrap();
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
        std::fs::write(
            dir.path().join("firmware/demo.a2l"),
            format!(
                "ASAP2_VERSION 1 71 /begin PROJECT p \"\" /begin MODULE m \"\"\n\
                 /begin COMPU_METHOD tenth \"\" LINEAR \"%5.1\" \"\" COEFFS_LINEAR 0.1 0\n\
                 /end COMPU_METHOD\n{a2l}/end MODULE /end PROJECT\n"
            ),
        )
        .unwrap();
        let edit = |file: &str, from: &str, to: &str| {
            let path = dir.path().join(file);
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains(from), "{text}");
            std::fs::write(path, text.replacen(from, to, 1)).unwrap();
        };
        edit(
            "canexus.toml",
            "[resources]\n",
            "[resources]\na2l = [\"firmware/demo.a2l\"]\n",
        );
        edit(
            "canexus/ecus/demo_ecu.toml",
            "elf = ",
            "a2l = \"firmware/demo.a2l\"\nelf = ",
        );
        let mut project = super::super::variable_search::tests::reopen(dir.path());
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
        let note = note().unwrap();
        assert_eq!(
            note.text,
            "Limits of 3 parameters taken from the A2L file. \
             1 parameter with other limits unchanged. \
             2 parameters without limits from it."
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
