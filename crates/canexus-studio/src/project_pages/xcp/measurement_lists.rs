//! Measurement lists: which signals the ECUs measure (REQ-XCP-UX-013,
//! DEV-DEC-156).
//!
//! A list names variables of one ECU and belongs to the project
//! (`canexus/measurements`); Save Project publishes changes. Which lists are
//! on is a choice of this computer and applies at once, also while measuring.
//! The signals that plots and value displays show are a built-in list.
//!
//! Like [`super::parameter_sets`], this module reads the lists once per frame
//! and stages what the widgets ask for.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    measurement::xcp::{XcpSignalKey, XcpSignalReference},
    xcp::{metadata::SymbolKey, sessions::EcuKey},
};
use canexus_project::{
    discovery::Kind,
    measurement_lists::{self as files, ActiveLists, MeasurementList},
    objects::ObjectId,
    xcp_ecu::DaqSettings,
};
use toml::{Table, Value};

use super::{
    routes::EcuRoutes,
    signal_list::{By, Place},
    symbol_index::Index,
    Selection,
};
use crate::project_ui::ProjectUi;

mod load;
mod ui;

pub(super) use load::{bus, load, period_seconds, Bus, Load};
pub(crate) use ui::{add_menu, dialogs};
pub(super) use ui::{choose, new_list, table, Choice};

/// A change the user asked for.
#[derive(Clone, Debug)]
pub(super) enum Request {
    /// Switches a list on or off for this computer.
    Switch {
        id: String,
        on: bool,
    },
    /// Switches the shown signals of an ECU on or off for this computer.
    SwitchShown {
        ecu: String,
        on: bool,
    },
    /// Makes a list and switches it on.
    Create {
        ecu: String,
        name: String,
        variables: Vec<SymbolKey>,
    },
    Add {
        id: String,
        variables: Vec<SymbolKey>,
    },
    Remove {
        id: String,
        paths: BTreeSet<String>,
    },
    Rename {
        id: String,
        name: String,
    },
    Duplicate {
        id: String,
        name: String,
    },
    Delete {
        id: String,
    },
    /// Whether a list is on for everybody who did not choose otherwise.
    Default {
        id: String,
        on: bool,
    },
    DefaultShown {
        ecu: String,
        on: bool,
    },
}

#[derive(Default)]
struct State {
    project: Option<PathBuf>,
    /// Files `lists` was read from.
    source: Vec<(ObjectId, String)>,
    lists: Vec<Arc<MeasurementList>>,
    /// Whether the project measures the shown signals, by ECU.
    shown: BTreeMap<String, bool>,
    ecus: Vec<(ObjectId, String)>,
    /// The stored choice when the project was read.
    loaded: ActiveLists,
    active: ActiveLists,
    /// The choice changed since the running or last write.
    unsaved: bool,
    writing: Option<mpsc::Receiver<Result<(), String>>>,
    requests: Vec<Request>,
    problem: Option<String>,
    dialog: Option<ui::Dialog>,
    /// Size of the variables in the firmware of this generation; `None` if
    /// it has no such variable.
    sizes: HashMap<String, HashMap<SymbolKey, Option<usize>>>,
    generation: u64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// Reads the lists of the open project, unsaved ones included.
pub(crate) fn update(project: &ProjectUi) {
    fn files(project: &ProjectUi, kind: Kind) -> impl Iterator<Item = (&ObjectId, &str)> {
        project
            .symbol_catalog()
            .into_iter()
            .flat_map(|catalog| catalog.files())
            .filter(move |(id, _)| id.0 == kind)
            .map(|(id, file)| (id, file.text.as_str()))
    }
    let changed = |kind, known: &[(ObjectId, String)]| {
        !files(project, kind).eq(known.iter().map(|(id, text)| (id, text.as_str())))
    };
    let copy = |kind| {
        files(project, kind)
            .map(|(id, text)| (id.clone(), text.to_owned()))
            .collect()
    };
    STATE.with_borrow_mut(|state| {
        let opened = project.open_project();
        let path = opened.map(|opened| opened.instance.project_file().to_owned());
        let loaded = opened.map(|opened| &opened.active_lists);
        if path != state.project {
            *state = State {
                project: path,
                ..State::default()
            };
        }
        // Only what was changed outside replaces the choice of this session.
        if let Some(loaded) = loaded.filter(|loaded| **loaded != state.loaded) {
            state.loaded = loaded.clone();
            state.active = loaded.clone();
            state.unsaved = false;
        }
        if changed(Kind::Measurements, &state.source) {
            state.source = copy(Kind::Measurements);
            let lists = project.symbol_catalog().map(files::read);
            state.lists = lists
                .unwrap_or_default()
                .into_iter()
                .map(Arc::new)
                .collect();
        }
        if changed(Kind::Ecus, &state.ecus) {
            state.ecus = copy(Kind::Ecus);
            state.shown = project
                .symbol_catalog()
                .map(canexus_project::xcp_ecu::ecu_definitions)
                .unwrap_or_default()
                .into_iter()
                .filter_map(Result::ok)
                .map(|ecu| (ecu.id, ecu.daq.measure_shown))
                .collect();
        }
        if state.generation != project.elf_generation() {
            state.generation = project.elf_generation();
            state.sizes.clear();
        }
        write(state);
    });
}

/// Stores the choice of this computer without blocking the window.
fn write(state: &mut State) {
    if let Some(writing) = &state.writing {
        match writing.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Ok(Err(error)) => {
                state.problem = Some(format!(
                    "The lists that are on are not kept after closing the project: {error}"
                ));
            }
            Ok(Ok(())) | Err(mpsc::TryRecvError::Disconnected) => {}
        }
        state.writing = None;
    }
    let Some(project) = state.project.clone().filter(|_| state.unsaved) else {
        return;
    };
    let active = state.active.clone();
    let (sender, receiver) = mpsc::sync_channel(1);
    let started = thread::Builder::new()
        .name("project-active-lists".into())
        .spawn(move || {
            let _ = sender.send(active.save(&project).map_err(|error| error.to_string()));
        });
    match started {
        Ok(_) => state.writing = Some(receiver),
        Err(error) => state.problem = Some(error.to_string()),
    }
    state.unsaved = false;
}

/// Lists of an ECU, by name.
pub(super) fn of_ecu(ecu: &str) -> Vec<Arc<MeasurementList>> {
    STATE.with_borrow(|state| {
        let own = state.lists.iter().filter(|list| list.ecu == ecu);
        own.cloned().collect()
    })
}

pub(super) fn is_on(list: &MeasurementList) -> bool {
    STATE.with_borrow(|state| state.active.list(list))
}

/// Whether the project measures the shown signals of an ECU by default.
fn shown_default(state: &State, ecu: &str) -> bool {
    state.shown.get(ecu).copied().unwrap_or(true)
}

/// Whether the signals of `ecu` that plots and value displays show are
/// measured.
pub(super) fn shown_is_on(ecu: &str) -> bool {
    STATE.with_borrow(|state| state.active.shown(ecu, shown_default(state, ecu)))
}

/// Variables of the active lists as signals of the current firmware.
pub(crate) fn active(ecus: &EcuRoutes) -> Vec<(Place, Vec<XcpSignalKey>)> {
    STATE.with_borrow(|state| {
        let lists = state.lists.iter().filter(|list| state.active.list(list));
        lists
            .filter_map(|list| {
                let ecu = EcuKey::new(&list.ecu).ok()?;
                let variables = list.signals.values().filter_map(|variable| {
                    ecus.key(&XcpSignalReference::new(ecu.clone(), variable.clone())?)
                });
                let place = Place {
                    title: list.name.clone(),
                    page: None,
                    panel: None,
                    by: By::List,
                };
                Some((place, variables.collect()))
            })
            .collect()
    })
}

pub(super) fn request(request: Request) {
    STATE.with_borrow_mut(|state| {
        state.problem = None;
        state.requests.push(request);
    });
}

/// Why the last change was refused, until the next one.
pub(super) fn problem() -> Option<String> {
    STATE.with_borrow(|state| state.problem.clone())
}

/// Carries the requested changes out: in the project draft, or in the choice
/// of this computer.
pub(crate) fn apply(project: &mut ProjectUi) {
    let requests = STATE.with_borrow_mut(|state| std::mem::take(&mut state.requests));
    for request in requests {
        if let Err(reason) = carry_out(project, request) {
            STATE.with_borrow_mut(|state| state.problem = Some(reason));
        }
    }
}

/// Changes the choice of this computer.
fn choice(change: impl FnOnce(&mut State)) {
    STATE.with_borrow_mut(|state| {
        let before = state.active.clone();
        change(state);
        state.unsaved |= state.active != before;
    });
}

fn known(state: &State, id: &str) -> Option<Arc<MeasurementList>> {
    state.lists.iter().find(|list| list.id == id).cloned()
}

fn carry_out(project: &mut ProjectUi, request: Request) -> Result<(), String> {
    let catalog = project.symbol_catalog().ok_or("No project is open")?;
    let (id, table) = match request {
        Request::Switch { id, on } => {
            choice(|state| {
                if let Some(list) = known(state, &id) {
                    state.active.set_list(&list, on);
                }
            });
            return Ok(());
        }
        Request::SwitchShown { ecu, on } => {
            choice(|state| {
                let default = shown_default(state, &ecu);
                state.active.set_shown(&ecu, on, default);
            });
            return Ok(());
        }
        Request::Create {
            ecu,
            name,
            variables,
        } => {
            let (id, mut table) = files::create(catalog, &name, &ecu)?;
            files::add(&mut table, &variables)?;
            project.stage_measurement_list(id.clone(), Some(table))?;
            update(project);
            choice(|state| {
                if let Some(list) = known(state, &id.1) {
                    state.active.set_list(&list, true);
                }
            });
            return Ok(());
        }
        Request::Add { id, variables } => {
            let (id, mut table) = files::stored(catalog, &id)?;
            files::add(&mut table, &variables)?;
            (id, Some(table))
        }
        Request::Remove { id, paths } => {
            let (id, mut table) = files::stored(catalog, &id)?;
            files::remove(&mut table, &paths)?;
            (id, Some(table))
        }
        Request::Rename { id, name } => {
            let (id, mut table) = files::stored(catalog, &id)?;
            files::rename(&mut table, &name)?;
            (id, Some(table))
        }
        Request::Duplicate { id, name } => {
            let (id, table) = files::duplicate(catalog, &id, &name)?;
            (id, Some(table))
        }
        Request::Delete { id } => {
            project.stage_measurement_list(ObjectId(Kind::Measurements, id.clone()), None)?;
            choice(|state| state.active.forget(&id));
            return Ok(());
        }
        Request::Default { id, on } => {
            let (key, mut table) = files::stored(catalog, &id)?;
            files::set_active(&mut table, on);
            let before =
                STATE.with_borrow(|state| known(state, &id).map(|l| state.active.list(&l)));
            project.stage_measurement_list(key, Some(table))?;
            update(project);
            // What is measured here now stays.
            choice(|state| {
                if let (Some(list), Some(before)) = (known(state, &id), before) {
                    state.active.set_list(&list, before);
                }
            });
            return Ok(());
        }
        Request::DefaultShown { ecu, on } => {
            let table = project
                .xcp_ecu_tables()
                .into_iter()
                .find(|(id, _)| *id == ecu)
                .ok_or("This ECU is not in the project")?
                .1?;
            let before = shown_is_on(&ecu);
            project.stage_xcp_ecu_edit(ecu.clone(), with_shown(table, on)?)?;
            update(project);
            choice(|state| {
                let default = shown_default(state, &ecu);
                state.active.set_shown(&ecu, before, default);
            });
            return Ok(());
        }
    };
    project.stage_measurement_list(id, table)
}

/// The ECU definition with another default for the shown signals.
fn with_shown(mut table: Table, on: bool) -> Result<Table, String> {
    let daq = table
        .entry("daq")
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or("The DAQ settings of this ECU are unreadable")?;
    if on {
        daq.remove("measure_shown");
    } else {
        daq.insert("measure_shown".into(), Value::Boolean(false));
    }
    if daq.is_empty() {
        table.remove("daq");
    }
    Ok(table)
}

/// What the firmware says about a variable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Size {
    Unknown,
    Bytes(usize),
    /// The firmware has no such variable.
    Missing,
}

pub(super) fn size(ecu: &str, variable: &SymbolKey) -> Size {
    STATE.with_borrow(
        |state| match state.sizes.get(ecu).and_then(|sizes| sizes.get(variable)) {
            None => Size::Unknown,
            Some(None) => Size::Missing,
            Some(Some(bytes)) => Size::Bytes(*bytes),
        },
    )
}

/// Looks up sizes in the loaded firmware. Returns whether some are left for
/// the next frame.
pub(super) fn measure_sizes<'a>(
    index: &Index,
    ecu: &str,
    variables: impl Iterator<Item = &'a SymbolKey>,
) -> bool {
    const PATIENCE: Duration = Duration::from_millis(2);
    if !index.current() {
        return false;
    }
    let started = Instant::now();
    for variable in variables {
        if size(ecu, variable) != Size::Unknown {
            continue;
        }
        if started.elapsed() > PATIENCE {
            return true;
        }
        let bytes = Selection::from_key(variable.clone(), Some(ecu.to_owned()))
            .and_then(|selection| index.validate(&selection).ok())
            .map(|facts| facts.bytes);
        STATE.with_borrow_mut(|state| {
            let sizes = state.sizes.entry(ecu.to_owned()).or_default();
            sizes.insert(variable.clone(), bytes);
        });
    }
    false
}

/// Everything that is measured on an ECU now, and what `add` would add.
pub(super) fn total(ecu: &str, daq: &DaqSettings, bus: Option<Bus>, add: &[SymbolKey]) -> Load {
    let signals = super::signal_list::of_ecu(ecu);
    let measured = signals.iter().filter(|signal| signal.active);
    let all: BTreeSet<_> = measured
        .map(|signal| signal.key.symbol())
        .chain(add)
        .collect();
    load(ecu, daq, bus, all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pages::{
        xcp::{
            routes::Routes,
            signal_list::{set_measured_signals, Signals},
            variable_search::tests::{open_demo, reopen},
        },
        SignalPlace,
    };

    const ECU: &str = "demo_ecu";

    fn variable(path: &str) -> SymbolKey {
        files::variable(path, &Value::Boolean(true)).unwrap()
    }

    fn carry(project: &mut ProjectUi, wanted: Request) {
        request(wanted);
        apply(project);
        assert_eq!(problem(), None);
        update(project);
    }

    /// What is measured and what is not while a plot and a calibration view
    /// each show one signal.
    fn signals(project: &ProjectUi) -> (Vec<String>, Vec<String>) {
        let routes = Routes::load(project, &eframe::egui::Context::default());
        let key = |path| {
            let ecu = EcuKey::new(ECU).unwrap();
            let signal = XcpSignalReference::new(ecu, variable(path)).unwrap();
            routes.ecus().key(&signal).unwrap()
        };
        let place = |title: &str, by| SignalPlace {
            title: title.into(),
            page: None,
            panel: None,
            by,
        };
        let mut places = vec![
            (place("Plot", By::Display), vec![key("vehicle_speed_kmh")]),
            (
                place("Calibration", By::Function),
                vec![key("cal_fan_on_temp_c")],
            ),
        ];
        places.extend(active(routes.ecus()));
        let Signals { measured, unlisted } = set_measured_signals(places);
        let names =
            |keys: Vec<XcpSignalKey>| keys.iter().map(|key| key.name().to_owned()).collect();
        (names(measured), names(unlisted))
    }

    #[test]
    fn active_lists_and_the_shown_signals_decide_what_is_measured() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = open_demo(dir.path());
        update(&project);
        assert_eq!(
            signals(&project).0,
            ["cal_fan_on_temp_c", "vehicle_speed_kmh"]
        );
        let create = |name: &str, paths: &[&str]| Request::Create {
            ecu: ECU.into(),
            name: name.into(),
            variables: paths.iter().map(|path| variable(path)).collect(),
        };
        // A new list is on, and measured without a display.
        carry(&mut project, create("Idle", &["lambda_ppm"]));
        carry(
            &mut project,
            create("Boost", &["lambda_ppm", "battery_voltage_v"]),
        );
        let (measured, unlisted) = signals(&project);
        assert_eq!(
            measured,
            [
                "battery_voltage_v",
                "cal_fan_on_temp_c",
                "lambda_ppm",
                "vehicle_speed_kmh"
            ],
            "a variable of two lists is measured once"
        );
        assert!(unlisted.is_empty());
        let off = |id: &str| Request::Switch {
            id: id.into(),
            on: false,
        };
        carry(&mut project, off("boost"));
        carry(
            &mut project,
            Request::SwitchShown {
                ecu: ECU.into(),
                on: false,
            },
        );
        let (measured, unlisted) = signals(&project);
        assert_eq!(
            measured,
            ["cal_fan_on_temp_c", "lambda_ppm"],
            "calibration keeps its values"
        );
        assert_eq!(unlisted, ["vehicle_speed_kmh"]);
        carry(
            &mut project,
            Request::Add {
                id: "idle".into(),
                variables: vec![variable("vehicle_speed_kmh")],
            },
        );
        assert!(signals(&project).1.is_empty());
    }

    #[test]
    fn a_choice_is_personal_and_a_default_belongs_to_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = open_demo(dir.path());
        update(&project);
        carry(
            &mut project,
            Request::SwitchShown {
                ecu: ECU.into(),
                on: false,
            },
        );
        assert!(!project.configuration_dirty(), "no project file changes");
        let local = dir.path().join("canexus/local/measurements.toml");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !local.exists() {
            update(&project);
            assert!(Instant::now() < deadline, "the choice was not stored");
            thread::sleep(Duration::from_millis(2));
        }
        // Opened again, it is still off here.
        let mut project = reopen(dir.path());
        STATE.take();
        update(&project);
        assert!(!shown_is_on(ECU));

        // Another default for everybody changes nothing here.
        carry(
            &mut project,
            Request::SwitchShown {
                ecu: ECU.into(),
                on: true,
            },
        );
        carry(
            &mut project,
            Request::DefaultShown {
                ecu: ECU.into(),
                on: false,
            },
        );
        assert!(project.configuration_dirty());
        assert!(shown_is_on(ECU));
        STATE.with_borrow(|state| assert!(!shown_default(state, ECU)));
    }

    #[test]
    fn a_list_can_be_renamed_copied_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let mut project = open_demo(dir.path());
        update(&project);
        carry(
            &mut project,
            Request::Create {
                ecu: ECU.into(),
                name: "Idle".into(),
                variables: vec![variable("lambda_ppm"), variable("battery_voltage_v")],
            },
        );
        carry(
            &mut project,
            Request::Duplicate {
                id: "idle".into(),
                name: "Warm".into(),
            },
        );
        carry(
            &mut project,
            Request::Rename {
                id: "idle".into(),
                name: "Cold".into(),
            },
        );
        carry(
            &mut project,
            Request::Remove {
                id: "idle".into(),
                paths: BTreeSet::from(["lambda_ppm".to_owned()]),
            },
        );
        let lists = || -> Vec<_> {
            let lists = of_ecu(ECU).into_iter();
            lists
                .map(|list| (list.name.clone(), list.signals.len()))
                .collect()
        };
        assert_eq!(lists(), [("Cold".to_owned(), 1), ("Warm".to_owned(), 2)]);
        carry(&mut project, Request::Delete { id: "idle".into() });
        assert_eq!(lists(), [("Warm".to_owned(), 2)]);
        // A refused change says why.
        request(Request::Rename {
            id: "gone".into(),
            name: "x".into(),
        });
        apply(&mut project);
        assert!(problem().is_some());
    }
}
