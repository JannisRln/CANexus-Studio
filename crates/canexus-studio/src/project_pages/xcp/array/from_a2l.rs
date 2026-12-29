//! Finds the axes and the unit of an array in the A2L file of its ECU
//! (REQ-CAL-009, REQ-CAL-011).
//!
//! The user starts this. The file names variables; they are looked up in the
//! firmware like any other, and no address of the file is used. An axis or a
//! conversion the user has set already stays.
//!
//! For a map that is stored together with its axes the file has the places
//! in the structure. They count only if the firmware has the same: arrays of
//! this type and length exactly there.

use std::sync::mpsc;

use canexus_core::symbol_search::a2l::{AxisPoints, Part};
use eframe::egui;

use super::{
    super::{
        from_a2l::{self, Facts, Files},
        symbol_index::Numbers,
        variable_search::{Inside, VariableSearch},
        Selection, Step,
    },
    points::{FixedPoints, Source},
    Role,
};
use crate::{design_system::components::StatusKind, project_ui::ProjectUi};

/// One axis that is looked up in the firmware.
#[derive(Debug)]
struct Wanted {
    role: Role,
    path: String,
    facts: Option<Facts>,
}

/// The structure that holds the array and its axes.
#[derive(Debug)]
struct Record {
    path: String,
    values: Part,
    axes: Vec<(Role, Part)>,
}

#[derive(Debug)]
enum Stage {
    File(mpsc::Receiver<Files>),
    Firmware {
        search: Box<VariableSearch>,
        left: Vec<Wanted>,
    },
}

#[derive(Debug)]
pub(super) struct Transfer {
    ecu: String,
    path: String,
    /// The structures around the array, from the inside.
    around: Vec<String>,
    roles: Vec<Role>,
    stage: Stage,
    record: Option<Record>,
    /// The array got its conversion or its limits.
    taken: bool,
    found: Vec<(Role, Source)>,
    problems: Vec<String>,
}

/// Result of a transfer.
#[derive(Debug, PartialEq)]
pub(super) struct Outcome {
    pub(super) axes: Vec<(Role, Source)>,
    pub(super) kind: StatusKind,
    pub(super) text: String,
}

impl Transfer {
    /// Looks for the axes of `array` that belong to `roles`.
    pub(super) fn start(
        project: &ProjectUi,
        ctx: &egui::Context,
        array: &Selection,
        roles: Vec<Role>,
    ) -> Result<Self, String> {
        let opened = project.open_project().ok_or("No project is open")?;
        let ecu = array.ecu.clone().ok_or("The array has no ECU")?;
        let path = array.label();
        let targets = [(ecu.clone(), path.clone())];
        Ok(Self {
            stage: Stage::File(from_a2l::start(opened, &targets, ctx)?),
            ecu,
            path,
            around: around(array),
            roles,
            record: None,
            taken: false,
            found: Vec::new(),
            problems: Vec::new(),
        })
    }

    /// The result, once there is one.
    pub(super) fn poll(&mut self, project: &ProjectUi, ctx: &egui::Context) -> Option<Outcome> {
        if let Stage::File(receiver) = &self.stage {
            let files = match receiver.try_recv() {
                Ok(files) => files,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => Err("Reading the A2L file failed".into()),
            };
            let left = match files.and_then(|files| self.wanted(&files)) {
                Ok(left) => left,
                Err(text) => {
                    return Some(Outcome {
                        axes: Vec::new(),
                        kind: StatusKind::Error,
                        text,
                    })
                }
            };
            let mut search = Box::new(VariableSearch::for_aggregates());
            search.set_ecu(Some(self.ecu.clone()));
            self.stage = Stage::Firmware { search, left };
        }
        let Stage::Firmware { search, left } = &mut self.stage else {
            return None;
        };
        if let Some(record) = &self.record {
            search.update(project, ctx, &record.path);
            let inside = search.inside(&record.path)?;
            let (ecu, path) = (&self.ecu, &self.path);
            match inside.and_then(|inside| record.find(path, &inside)) {
                Ok(axes) => {
                    let facts = Facts::from(&record.values);
                    self.taken = take(ecu, path, &facts);
                    for ((role, part), selection) in record.axes.iter().zip(axes) {
                        let facts = Facts::from(part);
                        from_a2l::take_array_conversion(ecu, &selection.label(), &facts);
                        self.found.push((*role, Source::Array(selection)));
                    }
                }
                Err(reason) => self.problems.push(reason),
            }
            self.record = None;
        }
        while let Some(next) = left.first() {
            let input = next.role.is_input();
            if input != search.finds_values() {
                **search = if input {
                    VariableSearch::default()
                } else {
                    VariableSearch::for_aggregates()
                };
                search.set_ecu(Some(self.ecu.clone()));
            }
            search.update(project, ctx, &next.path);
            let found = if input {
                search.value(&next.path)?
            } else {
                search.aggregate(&next.path)?
            };
            match found {
                Ok(selection) => {
                    if let Some(facts) = &next.facts {
                        // Also of an input: both need the same unit.
                        from_a2l::take_array_conversion(&self.ecu, &next.path, facts);
                    }
                    self.found.push((next.role, Source::Array(selection)));
                }
                Err(reason) => self.problems.push(format!("{}: {reason}", next.path)),
            }
            left.remove(0);
        }
        let nothing = self.found.is_empty() && !self.taken;
        let (kind, text) = if nothing && self.problems.is_empty() {
            let text = if self.roles.is_empty() {
                format!(
                    "The A2L file has no unit or limits of {} to take",
                    self.path
                )
            } else {
                format!("The A2L file has no axis of {}", self.path)
            };
            (StatusKind::Error, text)
        } else if self.problems.is_empty() {
            (StatusKind::Success, "Taken from the A2L file".to_owned())
        } else {
            (StatusKind::Warning, self.problems.join("; "))
        };
        Some(Outcome {
            axes: std::mem::take(&mut self.found),
            kind,
            text,
        })
    }

    /// The variables the file names for the axes. Fixed points are found.
    fn wanted(&mut self, files: &from_a2l::ByEcu) -> Result<Vec<Wanted>, String> {
        let mut paths = files
            .get(&self.ecu)
            .map(|parameters| from_a2l::by_path(parameters))
            .unwrap_or_default();
        let (facts, record) = match paths.remove(&self.path) {
            Some(facts) => (facts, None),
            None => self
                .around
                .iter()
                .find_map(|path| {
                    let facts = paths.remove(path)?;
                    let values = facts.values.clone().ok()??;
                    Some((facts, Some((path.clone(), values))))
                })
                .ok_or_else(|| format!("{} is not in the A2L file", self.path))?,
        };
        let mut inside = Vec::new();
        let [columns, rows] = facts
            .axes
            .clone()
            .map_err(|()| format!("The A2L file has different axes for {}", self.path))?;
        // Different inputs of one array are no reason to take no axes.
        let [column, row] = facts.inputs.clone().unwrap_or_default();
        let wanted: Vec<_> = [
            (Role::Columns, columns),
            (Role::Rows, rows),
            (Role::ColumnInput, column.map(AxisPoints::Variable)),
            (Role::RowInput, row.map(AxisPoints::Variable)),
        ]
        .into_iter()
        .filter(|(role, _)| self.roles.contains(role))
        .filter_map(|(role, points)| {
            let path = match points? {
                AxisPoints::Variable(path) => path,
                AxisPoints::Inside(part) => {
                    inside.push((role, part));
                    return None;
                }
                AxisPoints::Fixed(axis) => {
                    let fixed = FixedPoints::from(&axis);
                    self.found.push((role, Source::Fixed(fixed)));
                    return None;
                }
            };
            Some(Wanted {
                role,
                facts: paths.remove(&path),
                path,
            })
        })
        .collect();
        match record {
            Some((path, values)) => {
                self.record = Some(Record {
                    path,
                    values,
                    axes: inside,
                });
            }
            // Without the firmware nobody knows that it is the same map.
            None => {
                self.taken = take(&self.ecu, &self.path, &facts);
            }
        }
        Ok(wanted)
    }
}

impl Record {
    /// The arrays of the axes if everything is where the file has it. `path`
    /// is the array with the values.
    fn find(&self, path: &str, inside: &Inside) -> Result<Vec<Selection>, String> {
        let find = |part: &Part| {
            let there = |numbers: &Numbers| {
                numbers.address.checked_sub(inside.start) == u64::try_from(part.offset).ok()
                    && (numbers.kind, numbers.count) == (part.kind, part.count)
            };
            let mut arrays = inside.arrays.iter();
            arrays.find(|(_, numbers)| there(numbers))
        };
        find(&self.values)
            .filter(|(selection, _)| selection.label() == path)
            .and_then(|_| {
                let axes = self.axes.iter().map(|(_, part)| find(part));
                axes.map(|found| Some(found?.0.clone())).collect()
            })
            .ok_or_else(|| {
                format!(
                    "The A2L file has other places, types or lengths in {} than the firmware",
                    self.path
                )
            })
    }
}

/// Takes the conversion and the limits of the values. `false` if there is
/// nothing to take.
fn take(ecu: &str, path: &str, facts: &Facts) -> bool {
    let conversion = from_a2l::take_array_conversion(ecu, path, facts);
    from_a2l::take_array_limits(ecu, path, facts) || conversion
}

/// The structures around an array, from the inside.
fn around(array: &Selection) -> Vec<String> {
    let mut around = array.clone();
    let mut paths = Vec::new();
    while matches!(around.steps.pop(), Some(Step::Member { .. })) {
        paths.push(around.label());
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pages::xcp::{
        from_a2l::tests::demo_with_a2l, limits, variable_search::tests::reopen,
    };
    use std::{
        thread,
        time::{Duration, Instant},
    };

    fn transfer(project: &ProjectUi, array: &str, roles: &[Role]) -> Outcome {
        let ctx = egui::Context::default();
        let mut path = array.split('.');
        let array = Selection {
            root: path.next().unwrap().into(),
            steps: path
                .map(|name| Step::Member { name: name.into() })
                .collect(),
            unit: Some("demo_ecu.c".into()),
            ecu: Some("demo_ecu".into()),
            ..Selection::default()
        };
        let mut transfer = Transfer::start(project, &ctx, &array, roles.into()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(outcome) = transfer.poll(project, &ctx) {
                return outcome;
            }
            assert!(Instant::now() < deadline, "{transfer:?}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn axes_stored_with_the_map_are_found_by_their_place() {
        let map = |name: &str, speeds: u16, first: &str| {
            format!(
                "/begin RECORD_LAYOUT R_{name} NO_AXIS_PTS_X 1 UBYTE NO_AXIS_PTS_Y 2 UBYTE\n\
                 AXIS_PTS_X 3 {first} INDEX_INCR DIRECT AXIS_PTS_Y 4 UBYTE INDEX_INCR DIRECT\n\
                 FNC_VALUES 5 UWORD ROW_DIR DIRECT /end RECORD_LAYOUT\n\
                 /begin CHARACTERISTIC {name} \"\" MAP 0 R_{name} 0 tenth 0 200\n\
                 SYMBOL_LINK \"cal_torque_map\" 0\n\
                 /begin AXIS_DESCR STD_AXIS speed revs {speeds} 0 9000 /end AXIS_DESCR\n\
                 /begin AXIS_DESCR STD_AXIS NO_INPUT_QUANTITY NO_COMPU_METHOD 4 0 100\n\
                 /end AXIS_DESCR /end CHARACTERISTIC\n\
                 /begin COMPU_METHOD revs \"\" IDENTICAL \"%5.0\" \"rpm\" /end COMPU_METHOD\n\
                 /begin MEASUREMENT speed \"\" UWORD revs 0 0 0 9000\n\
                 SYMBOL_LINK \"engine.engine_speed_rpm\" 0 /end MEASUREMENT\n"
            )
        };
        // The demo without the units of its map.
        let open = |dir: &std::path::Path, objects: &str| {
            demo_with_a2l(dir, objects);
            let file = dir.join("canexus/metadata/demo_ecu.toml");
            let text = std::fs::read_to_string(&file).unwrap();
            let own = text.find("[metadata.\"cal_torque_map").unwrap();
            std::fs::write(file, &text[..own]).unwrap();
            reopen(dir)
        };
        let dir = tempfile::tempdir().unwrap();
        let mut project = open(dir.path(), &map("Torque", 5, "UWORD"));
        limits::update(&project);
        let all = [Role::Columns, Role::Rows, Role::ColumnInput, Role::RowInput];
        let array = "cal_torque_map.torque_dnm";
        let outcome = transfer(&project, array, &all);
        assert_eq!(outcome.kind, StatusKind::Success, "{}", outcome.text);
        let mut axes: Vec<_> = outcome
            .axes
            .iter()
            .map(|(role, source)| (*role, source.array().unwrap().label()))
            .collect();
        axes.sort_by_key(|(_, path)| path.clone());
        assert_eq!(
            axes,
            [
                (Role::Rows, "cal_torque_map.load_pct".into()),
                (Role::Columns, "cal_torque_map.speed_rpm".into()),
                (Role::ColumnInput, "engine.engine_speed_rpm".into()),
            ]
        );
        limits::apply(&mut project);
        limits::update(&project);
        let conversion = |path| limits::conversion_of_path("demo_ecu", path);
        let speed = conversion("cal_torque_map.speed_rpm").unwrap().unwrap();
        assert!(speed.is_identity() && speed.unit == "rpm");
        assert_eq!(conversion(array).unwrap().unwrap().factor, 0.1);
        let range = limits::of_path("demo_ecu", array).unwrap().unwrap();
        assert_eq!((range.min, range.max), (Some(0.0), Some(2000.0)));
        assert_eq!(
            limits::of_path("demo_ecu", "cal_torque_map.speed_rpm"),
            None
        );
        assert_eq!(conversion("cal_torque_map.load_pct"), None);

        // Another member of the structure is not the map.
        let outcome = transfer(&project, "cal_torque_map.speed_rpm", &all[..2]);
        assert_eq!(outcome.kind, StatusKind::Warning);
        assert!(outcome.axes.is_empty());

        // Nothing is taken from a file for another firmware.
        for (speeds, kind) in [(6, "UWORD"), (5, "SWORD"), (5, "ULONG")] {
            let dir = tempfile::tempdir().unwrap();
            let project = open(dir.path(), &map("Torque", speeds, kind));
            limits::update(&project);
            let outcome = transfer(&project, array, &all[..2]);
            assert!(outcome.axes.is_empty(), "{speeds} {kind}");
            assert_eq!(
                outcome.text,
                "The A2L file has other places, types or lengths in cal_torque_map than the \
                 firmware"
            );
            assert_eq!(conversion(array), None);
        }
    }

    #[test]
    fn axes_are_the_arrays_the_file_names() {
        let dir = tempfile::tempdir().unwrap();
        let axis = |name: &str, link: &str| {
            format!(
                "/begin AXIS_PTS {name} \"\" 0 NO_INPUT_QUANTITY R 0 tenth 8 0 9\n\
                 SYMBOL_LINK \"{link}\" 0 /end AXIS_PTS\n"
            )
        };
        let map = |name: &str, kind: &str, axes: &[&str]| {
            let axes: String = axes
                .iter()
                .map(|axis| {
                    format!(
                        "/begin AXIS_DESCR COM_AXIS in_{axis} NO_COMPU_METHOD 8 0 9 \
                         AXIS_PTS_REF {axis} /end AXIS_DESCR\n"
                    )
                })
                .collect();
            format!(
                "/begin CHARACTERISTIC {name} \"\" {kind} 0 R 0 NO_COMPU_METHOD 0 9\n\
                 {axes}/end CHARACTERISTIC\n"
            )
        };
        let objects = [
            "/begin RECORD_LAYOUT R FNC_VALUES 1 SWORD ROW_DIR DIRECT /end RECORD_LAYOUT\n".into(),
            axis("N", "cal_speed_axis_rpm"),
            axis("L", "cal_load_axis_pct"),
            axis("X", "not_there"),
            "/begin MEASUREMENT in_N \"\" UWORD NO_COMPU_METHOD 0 0 0 9\n\
             SYMBOL_LINK \"engine.engine_speed_rpm\" 0 /end MEASUREMENT\n\
             /begin MEASUREMENT in_L \"\" UBYTE NO_COMPU_METHOD 0 0 0 9\n\
             SYMBOL_LINK \"engine.throttle_pct\" 0 /end MEASUREMENT\n"
                .into(),
            map("cal_ignition_map_ddeg", "MAP", &["N", "L"]),
            map("cal_boost_curve_hpa", "CURVE", &["X"]),
            "/begin CHARACTERISTIC cal_idle_rpm \"\" CURVE 0 R 0 NO_COMPU_METHOD 0 9\n\
             /begin AXIS_DESCR FIX_AXIS in_N tenth 8 0 9 FIX_AXIS_PAR_DIST 5 10 8\n\
             /end AXIS_DESCR /end CHARACTERISTIC\n"
                .into(),
            map("cal_injector_trim", "VAL_BLK", &[]).replace("0 9", "0 0"),
            map("gear_table", "VAL_BLK", &[]).replace("NO_COMPU_METHOD", "tenth"),
        ]
        .concat();
        let mut project = demo_with_a2l(dir.path(), &objects);
        limits::update(&project);
        let axes = |outcome: &Outcome| -> Vec<_> {
            outcome
                .axes
                .iter()
                .map(|(role, source)| {
                    let selection = source.array().unwrap();
                    assert_eq!(selection.ecu.as_deref(), Some("demo_ecu"));
                    (*role, selection.label())
                })
                .collect()
        };
        let both = [Role::Columns, Role::Rows];
        let speed = (Role::Columns, "cal_speed_axis_rpm".to_owned());
        let load = (Role::Rows, "cal_load_axis_pct".to_owned());
        let outcome = transfer(&project, "cal_ignition_map_ddeg", &both);
        assert_eq!(axes(&outcome), [speed, load.clone()]);
        assert_eq!(outcome.kind, StatusKind::Success);
        // The demo has the unit of the map; the axis names one already too.
        limits::apply(&mut project);
        limits::update(&project);
        let conversion = limits::conversion_of_path("demo_ecu", "cal_speed_axis_rpm");
        assert_eq!(conversion.unwrap().unwrap().unit, "rpm");

        // The measured variables of the axes, after the arrays.
        let all = [Role::Columns, Role::Rows, Role::ColumnInput, Role::RowInput];
        let outcome = transfer(&project, "cal_ignition_map_ddeg", &all);
        let names: Vec<_> = axes(&outcome).into_iter().map(|(_, name)| name).collect();
        assert_eq!(
            names,
            [
                "cal_speed_axis_rpm",
                "cal_load_axis_pct",
                "engine.engine_speed_rpm",
                "engine.throttle_pct",
            ]
        );
        assert_eq!(outcome.kind, StatusKind::Success);

        // Only what is still empty.
        let outcome = transfer(&project, "cal_ignition_map_ddeg", &[Role::Rows]);
        assert_eq!(axes(&outcome), [load]);

        for (array, kind, text) in [
            (
                "cal_boost_curve_hpa",
                StatusKind::Warning,
                "not_there: no array of this name in the firmware",
            ),
            (
                "cal_injector_trim",
                StatusKind::Error,
                "The A2L file has no axis of cal_injector_trim",
            ),
            ("gear_table", StatusKind::Success, "Taken from the A2L file"),
            (
                "fault_memory",
                StatusKind::Error,
                "fault_memory is not in the A2L file",
            ),
        ] {
            let outcome = transfer(&project, array, &both);
            assert_eq!((outcome.kind, outcome.text.as_str()), (kind, text));
            assert!(outcome.axes.is_empty());
        }
        // Points that only the file has, with the input.
        let outcome = transfer(
            &project,
            "cal_idle_rpm",
            &[Role::Columns, Role::ColumnInput],
        );
        assert_eq!(outcome.kind, StatusKind::Success, "{}", outcome.text);
        assert_eq!(
            outcome.axes[0],
            (
                Role::Columns,
                Source::Fixed(FixedPoints::parse("0.5 1.5 2.5 3.5 4.5 5.5 6.5 7.5", "V").unwrap())
            )
        );
        assert_eq!(outcome.axes[1].1.label(), "engine.engine_speed_rpm");
        // The values have a unit, although the file names no axis for them.
        limits::apply(&mut project);
        limits::update(&project);
        let unit = |path| limits::conversion_of_path("demo_ecu", path);
        assert_eq!(unit("gear_table").unwrap().unwrap().factor, 0.1);
        assert_eq!(unit("cal_injector_trim"), None);
    }
}
