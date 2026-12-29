//! Finds the axes and the unit of an array in the A2L file of its ECU
//! (REQ-CAL-009, REQ-CAL-011).
//!
//! The user starts this. The file names variables; they are looked up in the
//! firmware like any other, and no address of the file is used. An axis or a
//! conversion the user has set already stays.

use std::sync::mpsc;

use canexus_core::symbol_search::a2l::AxisPoints;
use eframe::egui;

use super::{
    super::{
        from_a2l::{self, Facts, Files},
        variable_search::VariableSearch,
        Selection,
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
    roles: Vec<Role>,
    stage: Stage,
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
            roles,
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
        let (kind, text) = if self.problems.is_empty() {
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
        let facts = paths
            .remove(&self.path)
            .ok_or_else(|| format!("{} is not in the A2L file", self.path))?;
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
        let converted = from_a2l::take_array_conversion(&self.ecu, &self.path, &facts);
        if wanted.is_empty() && self.found.is_empty() && !converted {
            return Err(if self.roles.is_empty() {
                format!("The A2L file has no unit of {} to take", self.path)
            } else {
                format!("The A2L file has no axis of {}", self.path)
            });
        }
        Ok(wanted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pages::xcp::{from_a2l::tests::demo_with_a2l, limits};
    use std::{
        thread,
        time::{Duration, Instant},
    };

    fn transfer(project: &ProjectUi, array: &str, roles: &[Role]) -> Outcome {
        let ctx = egui::Context::default();
        let array = Selection {
            root: array.into(),
            unit: "demo_ecu.c".into(),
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
            map("cal_injector_trim", "VAL_BLK", &[]),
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
