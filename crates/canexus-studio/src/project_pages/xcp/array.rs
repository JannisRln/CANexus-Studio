//! XCP Array widget: one array or data block of an ECU as an editable grid.
//!
//! Values, new values and transfers belong to the array and live in
//! [`super::blocks`]; the project stores only what is shown and how. Rows and
//! columns follow the declaration in the firmware. Nothing is inferred about
//! axes or units (REQ-XCP-UX-009); the user chooses the [axes] and the inputs
//! of the operating [point].

mod axes;
mod from_a2l;
mod grid;
mod numbers;
mod point;
mod points;
mod sets;
mod values;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::Rc,
    time::{Duration, Instant},
};

use canexus_core::xcp::{
    calibration::{PreparedBlock, MAX_BLOCKS},
    scalar::{RawValue, ScalarType, Width},
};
use canexus_project::xcp_limits::Limits;
use canexus_studio::design_system::{
    self,
    components::{self as ds, ButtonKind, ChromeKind, StatusKind},
    heartbeat::{self, Pulse},
    theme_for, ThemeTokens, TypographyRole,
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use super::{
    blocks::{self, Block, ElementLimits},
    calibration::{state_text, state_text_as},
    conversion_dialog, limits,
    measure::ShownArray,
    parameter_sets::Cells,
    variable_search::{searchable_ecus, VariableSearch},
    Routes, Selection, SignalPlace,
};
use crate::{
    parameter_set_menu::{Chooser, Current},
    project_ui::ProjectUi,
    send_engine::xcp::WriteState,
    toolbar_icons::ToolbarIcon,
    value_table::limit_field,
    Panel,
};
use axes::Axis;
use from_a2l::{Outcome, Transfer};
use grid::{Content, Grid, Shape};
use numbers::Numbers;
use point::Point;
pub(crate) use point::{set_input_values, ArrayInput, InputValue};
use points::{Answer, Source};
use values::Operation;

/// A wider chart only flattens the curve.
const MAX_CHART_WIDTH: f32 = 800.0;
/// Height that leaves room for some rows below the chart.
const MIN_CHART_ROOM: f32 = 270.0;

/// Period of the live view.
const LIVE: Duration = Duration::from_secs(1);

/// Saved settings of the widget.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    /// The points of the columns. Saved before the array and the
    /// other axis behind it, so that Git merges changes of both.
    #[serde(skip_serializing_if = "Option::is_none")]
    column_axis: Option<Source>,
    /// Measured variable that chooses the column.
    #[serde(skip_serializing_if = "Option::is_none")]
    column_input: Option<Selection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    array: Option<Selection>,
    /// The points of the rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    row_axis: Option<Source>,
    /// Measured variable that chooses the row.
    #[serde(skip_serializing_if = "Option::is_none")]
    row_input: Option<Selection>,
    /// Values per row; 0 follows the array.
    #[serde(skip_serializing_if = "is_default")]
    columns: u32,
    #[serde(skip_serializing_if = "is_default")]
    hex: bool,
    /// Show stored values, although the project has a conversion.
    #[serde(skip_serializing_if = "is_default")]
    stored: bool,
    /// Color cells by their value.
    #[serde(skip_serializing_if = "is_default")]
    heat: bool,
    #[serde(skip_serializing_if = "is_default")]
    chart: bool,
    /// Scroll to the operating point.
    #[serde(skip_serializing_if = "is_default")]
    follow: bool,
    /// Read the values again every second.
    #[serde(skip_serializing_if = "is_default")]
    live: bool,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct ArrayView {
    settings: Settings,
    #[serde(skip)]
    runtime: Rc<RefCell<Runtime>>,
}

/// State of the open widget that is not saved.
#[derive(Debug, Default)]
struct Runtime {
    grid: Grid,
    operand: String,
    picker: Option<Picker>,
    /// Points that are typed in.
    points: Option<points::Dialog>,
    lookup: sets::Lookup,
    /// The axes are to be read again with the array.
    read_axes: bool,
    /// Axes that are looked up in the A2L file, and the last result.
    transfer: Option<Transfer>,
    transferred: Option<(StatusKind, String)>,
}

/// What the firmware and the project say about the array.
struct Ready {
    info: PreparedBlock,
    limits: ElementLimits,
    numbers: Numbers,
}

/// What an array is chosen for.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Role {
    #[default]
    Array,
    Columns,
    Rows,
    /// The measured variable that chooses the column or the row.
    ColumnInput,
    RowInput,
}

/// What the axes menu asks for.
enum Choice {
    /// An array or signal for this role.
    Variable(Role),
    Points(points::Dialog),
}

impl Role {
    const fn is_input(self) -> bool {
        matches!(self, Self::ColumnInput | Self::RowInput)
    }
}

/// Number of points the column and the row axis need. `None` where an axis
/// has no meaning.
fn axis_lengths(shape: Shape, dimensions: &[u32]) -> [Option<u32>; 2] {
    let curve = dimensions.len() == 1 && shape.columns == shape.len;
    [
        (shape.natural || curve).then_some(shape.columns),
        (shape.natural && dimensions.len() == 2).then(|| shape.rows()),
    ]
}

impl ArrayView {
    pub(crate) fn valid(&self) -> bool {
        self.settings.columns <= grid::MAX_COLUMNS
    }

    /// The array and its axes, which this widget needs from its ECU.
    pub(crate) fn shown(&self) -> Vec<ShownArray> {
        let settings = &self.settings;
        settings
            .array
            .iter()
            .chain(
                [&settings.column_axis, &settings.row_axis]
                    .into_iter()
                    .filter(|_| settings.array.is_some())
                    .filter_map(|axis| axis.as_ref()?.array()),
            )
            .cloned()
            .map(ShownArray)
            .collect()
    }

    /// The measured variables of the operating point, with their signals.
    pub(crate) fn inputs(
        &self,
        place: &SignalPlace,
        panel: Option<Panel>,
        routes: &Routes,
    ) -> Vec<ArrayInput> {
        let settings = &self.settings;
        // An input without its axis has no place.
        [
            (&settings.column_axis, &settings.column_input),
            (&settings.row_axis, &settings.row_input),
        ]
        .into_iter()
        .filter(|(axis, _)| settings.array.is_some() && axis.is_some())
        .filter_map(|(_, input)| {
            let selection = input.clone()?;
            Some(ArrayInput {
                place: place.clone(),
                panel,
                key: routes.signal(&selection)?,
                selection,
            })
        })
        .collect()
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, project: &ProjectUi) {
        let runtime = Rc::clone(&self.runtime);
        let mut runtime = runtime.borrow_mut();
        design_system::native_scope(ui, |ui| self.contents(ui, project, &mut runtime));
        let id = ui.scope_id().with("array-picker");
        if let Some(picker) = &mut runtime.picker {
            let (open, chosen) = picker.show(ui.ctx(), id, project);
            if let Some(array) = chosen {
                match picker.role {
                    Role::Array => {
                        if self.settings.array.as_ref() != Some(&array) {
                            self.settings.column_axis = None;
                            self.settings.row_axis = None;
                            self.settings.column_input = None;
                            self.settings.row_input = None;
                            runtime.transfer = None;
                            runtime.transferred = None;
                        }
                        self.settings.array = Some(array);
                        runtime.grid = Grid::default();
                    }
                    Role::Columns => self.settings.column_axis = Some(Source::Array(array)),
                    Role::Rows => self.settings.row_axis = Some(Source::Array(array)),
                    Role::ColumnInput => self.settings.column_input = Some(array),
                    Role::RowInput => self.settings.row_input = Some(array),
                }
                runtime.picker = None;
            } else if !open {
                runtime.picker = None;
            }
        }
        if let Some(dialog) = &mut runtime.points {
            match dialog.show(ui.ctx(), id.with("points")) {
                Answer::Open => {}
                Answer::Cancel => runtime.points = None,
                Answer::Apply(fixed) => {
                    let axis = match dialog.role {
                        Role::Rows => &mut self.settings.row_axis,
                        _ => &mut self.settings.column_axis,
                    };
                    *axis = Some(Source::Fixed(fixed));
                    runtime.points = None;
                }
            }
        }
    }

    fn contents(&mut self, ui: &mut egui::Ui, project: &ProjectUi, runtime: &mut Runtime) {
        let Some(key) = self.settings.array.clone() else {
            ds::empty_state_with_icon(
                ui,
                ToolbarIcon::Table,
                "No array chosen",
                "Show an array, a table or a structure of an ECU as a grid, change several values at once and write them together.",
            );
            ui.vertical_centered(|ui| {
                if ds::button(ui, ButtonKind::Primary, "Choose array…", true).clicked() {
                    runtime.picker = Some(Picker::new(project, None, Role::Array));
                }
            });
            return;
        };
        let mut block = blocks::checkout(&key);
        self.array(ui, project, runtime, &key, &mut block);
        blocks::checkin(key, block);
    }

    fn array(
        &mut self,
        ui: &mut egui::Ui,
        project: &ProjectUi,
        runtime: &mut Runtime,
        key: &Selection,
        block: &mut Block,
    ) {
        if self.settings.live && block.online {
            let age = block.read_at.map(|at| at.elapsed());
            if age.is_none_or(|age| age >= LIVE) && block.problem.is_none() {
                block.read();
            }
            ui.ctx().request_repaint_after(
                LIVE.saturating_sub(age.unwrap_or_default())
                    .max(Duration::from_millis(50)),
            );
        }
        let transfer = runtime.transfer.as_mut();
        if let Some(outcome) = transfer.and_then(|transfer| transfer.poll(project, ui.ctx())) {
            self.take_axes(runtime, outcome);
        }
        let info = block.info().cloned();
        let element_limits = info
            .as_ref()
            .map(|info| ElementLimits::new(key, info.dimensions()));
        // Structures and constants cannot be set, so there is nothing to keep.
        let mut chooser = info
            .as_ref()
            .is_none_or(|info| !info.raw() && info.write().is_ok())
            .then_some(key.ecu.as_deref())
            .flatten()
            .map(|ecu| {
                let current = info.as_ref().map_or_else(Current::default, |info| {
                    sets::current_values(key, info, block)
                });
                Chooser::new(ui, current, Some(ecu))
            });
        let label = key.label();
        let (stored, hex) = (self.settings.stored, self.settings.hex);
        let ready = info.clone().zip(element_limits).map(|(info, limits)| {
            let numbers = if info.raw() {
                Numbers::stored(info.kind(), true)
            } else {
                Numbers::of(key.ecu.as_deref(), &label, info.kind(), stored, hex)
            };
            Ready {
                info,
                limits,
                numbers,
            }
        });
        self.toolbar(
            ui,
            project,
            runtime,
            key,
            block,
            ready.as_ref(),
            chooser.as_mut(),
        );
        let chosen = chooser.as_ref().and_then(Chooser::chosen);
        if let Some(chooser) = chooser {
            chooser.finish(ui);
            sets::problem(ui);
        }
        let Some(Ready {
            info,
            limits,
            numbers,
        }) = ready
        else {
            unavailable(ui, key, block);
            return;
        };
        let reference = chosen.map(|set| runtime.lookup.cells(&set, key, &info));
        let shape = self.shape(&info);
        let read_axes = std::mem::take(&mut runtime.read_axes);
        let [columns, rows] = {
            let [columns, rows] = axis_lengths(shape, info.dimensions());
            [
                (&self.settings.column_axis, columns),
                (&self.settings.row_axis, rows),
            ]
        }
        .map(|(axis, count)| Some(Axis::load(axis.as_ref()?, key, count?, read_axes)));
        let point = Point::load([
            (columns.as_ref(), self.settings.column_input.as_ref()),
            (rows.as_ref(), self.settings.row_input.as_ref()),
        ]);
        let content = Content {
            shape,
            dimensions: info.dimensions(),
            numbers: &numbers,
            name: &label,
            writable: info.write().is_ok(),
            heat: self.settings.heat,
            limits: &limits,
            reference: reference.as_deref(),
            columns: columns.as_ref(),
            rows: rows.as_ref(),
            point: point.as_ref(),
            follow: self.settings.follow,
        };
        if content.writable {
            operations(ui, runtime, &content, block);
        }
        if let Some(cells) = content.reference {
            sets::summary(ui, cells, &mut runtime.grid, block);
        }
        if let Some(notice) = &runtime.grid.notice {
            ds::status(ui, StatusKind::Error, notice);
        }
        if self.settings.chart && ui.available_height() < MIN_CHART_ROOM {
            // The values matter more than their picture.
            ui.weak("Enlarge the widget to see the chart");
        } else if self.settings.chart {
            if let Some(index) = chart(ui, &content, &runtime.grid, block) {
                runtime.grid.marked = grid::Marked::cell(index);
            }
        }
        footer(
            ui,
            &content,
            &runtime.grid,
            &info,
            block,
            self.settings.live,
        );
        axis_line(ui, &content, block);
        if let Some((kind, text)) = &runtime.transferred {
            // Success shows in the headers.
            if *kind != StatusKind::Success {
                ds::status(ui, *kind, &format!("Axes: {text}"));
            }
        }
        runtime.grid.show(ui, &content, block);
    }

    /// Fills the axes that are still empty.
    fn take_axes(&mut self, runtime: &mut Runtime, outcome: Outcome) {
        for (role, axis) in outcome.axes {
            let settings = &mut self.settings;
            match (role, axis) {
                (Role::Columns, axis) => {
                    settings.column_axis.get_or_insert(axis);
                }
                (Role::Rows, axis) => {
                    settings.row_axis.get_or_insert(axis);
                }
                (Role::ColumnInput, Source::Array(input)) => {
                    settings.column_input.get_or_insert(input);
                }
                (Role::RowInput, Source::Array(input)) => {
                    settings.row_input.get_or_insert(input);
                }
                (Role::Array | Role::ColumnInput | Role::RowInput, _) => {}
            }
        }
        runtime.transfer = None;
        runtime.transferred = Some((outcome.kind, outcome.text));
    }

    /// Starts looking for the empty axes in the A2L file.
    fn axes_from_a2l(
        &self,
        ui: &mut egui::Ui,
        project: &ProjectUi,
        runtime: &mut Runtime,
        key: &Selection,
        info: &PreparedBlock,
    ) {
        let rows = info.dimensions().len() == 2;
        let empty: Vec<_> = [
            (Role::Columns, self.settings.column_axis.is_none()),
            (Role::Rows, rows && self.settings.row_axis.is_none()),
            (Role::ColumnInput, self.settings.column_input.is_none()),
            (Role::RowInput, rows && self.settings.row_input.is_none()),
        ]
        .into_iter()
        .filter_map(|(role, empty)| empty.then_some(role))
        .collect();
        ui.separator();
        if runtime.transfer.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Reading the A2L file…");
            });
            return;
        }
        let path = key.label();
        let unit = key
            .ecu
            .as_deref()
            .is_some_and(|ecu| limits::conversion_of_path(ecu, &path).is_some());
        let limited = key
            .ecu
            .as_deref()
            .is_some_and(|ecu| limits::of_path(ecu, &path).is_some());
        // Not as wide as the menu.
        let button = ui
            .horizontal(|ui| {
                ds::button(
                    ui,
                    ButtonKind::Secondary,
                    "From A2L",
                    !(empty.is_empty() && unit && limited),
                )
            })
            .inner;
        if button
            .on_hover_text(
                "Take missing axes, their inputs, units and the limits of the values from the A2L \
                 file of the ECU",
            )
            .on_disabled_hover_text(
                "The axes, their inputs, the unit and the limits of the values are set",
            )
            .clicked()
        {
            runtime.transferred = None;
            match Transfer::start(project, ui.ctx(), key, empty) {
                Ok(transfer) => runtime.transfer = Some(transfer),
                Err(reason) => runtime.transferred = Some((StatusKind::Error, reason)),
            }
        }
        if let Some((kind, text)) = &runtime.transferred {
            ds::status(ui, *kind, text);
        }
    }

    /// A curve with an axis is one row, so that every point has its column.
    fn shape(&self, info: &PreparedBlock) -> Shape {
        let curve = self.settings.column_axis.is_some()
            && self.settings.columns == 0
            && info.dimensions().len() == 1
            && !info.raw();
        let columns = u32::try_from(info.len())
            .ok()
            .filter(|len| curve && *len <= grid::MAX_COLUMNS)
            .unwrap_or(self.settings.columns);
        Shape::new(info.len(), info.dimensions(), info.raw(), columns)
    }

    #[allow(clippy::too_many_arguments)]
    fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        project: &ProjectUi,
        runtime: &mut Runtime,
        key: &Selection,
        block: &mut Block,
        ready: Option<&Ready>,
        chooser: Option<&mut Chooser>,
    ) {
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            let label = key.label();
            if ds::icon_button(ui, ButtonKind::Quiet, ToolbarIcon::Search, &label, true)
                .on_hover_text("Choose another array")
                .clicked()
            {
                runtime.picker = Some(Picker::new(project, key.ecu.clone(), Role::Array));
            }
            ui.separator();
            let idle = block.online && !block.busy();
            let offline = "The ECU is not measured now";
            if ds::icon_button(ui, ButtonKind::Quiet, ToolbarIcon::Refresh, "Read", idle)
                .on_hover_text("Read all values from the ECU")
                .on_disabled_hover_text(if block.online {
                    "A transfer is running"
                } else {
                    offline
                })
                .clicked()
            {
                block.read();
                runtime.read_axes = true;
            }
            if ds::toggle_button(ui, self.settings.live, "Live", true)
                .on_hover_text("Read the values again every second")
                .clicked()
            {
                self.settings.live = !self.settings.live;
                // Another try after a failed read.
                block.problem = None;
            }
            if let Some(ready) = ready.filter(|ready| ready.info.write().is_ok()) {
                ui.separator();
                write_controls(ui, block, &ready.limits, offline);
                for (redo, icon, label) in [
                    (false, ToolbarIcon::Reset, "Undo"),
                    (true, ToolbarIcon::Refresh, "Redo"),
                ] {
                    if ds::bare_icon_button(ui, icon, label, block.can_step(redo))
                        .on_hover_text(format!(
                            "{label}\nOnly new values change; nothing is written to the ECU"
                        ))
                        .on_disabled_hover_text(format!("Nothing to {}", label.to_lowercase()))
                        .clicked()
                    {
                        runtime.grid.step_history(block, redo);
                    }
                }
                ui.separator();
                let whole = ready.limits.whole;
                let caption = if whole.is_some() {
                    "Limits set"
                } else {
                    "Limits"
                };
                ds::form_menu(ui, caption, |ui| {
                    // Fields keep their frame inside the menu.
                    design_system::native_scope(ui, |ui| limit_menu(ui, key, ready, whole));
                });
            }
            if let Some(chooser) = chooser {
                chooser.menu(ui);
            }
            if let Some(info) = ready.map(|ready| &ready.info).filter(|info| !info.raw()) {
                let used = [&self.settings.column_axis, &self.settings.row_axis]
                    .iter()
                    .any(|axis| axis.is_some());
                ds::form_menu(ui, if used { "Axes set" } else { "Axes" }, |ui| {
                    design_system::native_scope(ui, |ui| {
                        match self.axis_menu(ui, info) {
                            Some(Choice::Variable(role)) => {
                                runtime.picker = Some(Picker::new(project, key.ecu.clone(), role));
                                ui.close();
                            }
                            Some(Choice::Points(dialog)) => {
                                runtime.points = Some(dialog);
                                ui.close();
                            }
                            None => {}
                        }
                        self.axes_from_a2l(ui, project, runtime, key, info);
                    });
                });
            }
            ds::form_menu(ui, "View", |ui| {
                design_system::native_scope(ui, |ui| self.view_menu(ui, key, ready));
            });
        });
    }

    /// Removes the axes, or returns what is to be chosen for one.
    fn axis_menu(&mut self, ui: &mut egui::Ui, info: &PreparedBlock) -> Option<Choice> {
        ui.set_min_width(260.0);
        let dimensions = info.dimensions();
        let (columns, rows) = match &**dimensions {
            [len] => (*len, None),
            [rows, columns] => (*columns, Some(*rows)),
            [.., columns] => (*columns, None),
            [] => return None,
        };
        let mut chosen = None;
        for ([role, input_role], label, count, axis, input) in [
            (
                [Role::Columns, Role::ColumnInput],
                "Columns",
                Some(columns),
                &mut self.settings.column_axis,
                &mut self.settings.column_input,
            ),
            (
                [Role::Rows, Role::RowInput],
                "Rows",
                rows,
                &mut self.settings.row_axis,
                &mut self.settings.row_input,
            ),
        ] {
            let Some(count) = count else {
                continue;
            };
            if role == Role::Rows {
                ui.separator();
            }
            ui.label(format!("{label}, {count} points"));
            ui.horizontal(|ui| {
                let name = axis
                    .as_ref()
                    .map_or_else(|| "Choose array…".to_owned(), Source::label);
                let fixed = matches!(axis, Some(Source::Fixed(_)));
                let button =
                    ds::button(ui, ButtonKind::Secondary, &name, true).on_hover_text(if fixed {
                        "Change the points".to_owned()
                    } else {
                        format!("Choose the array of the ECU that holds the {count} points")
                    });
                button
                    .clone()
                    .accessible_name(format!("{label} axis: {name}"));
                let mut points = fixed && button.clicked();
                if !fixed && button.clicked() {
                    chosen = Some(Choice::Variable(role));
                }
                if axis.is_none() {
                    let enter = ds::button(ui, ButtonKind::Secondary, "Enter points…", true)
                        .on_hover_text("For an axis that the ECU does not store as an array");
                    enter
                        .clone()
                        .accessible_name(format!("Enter points of the {label} axis"));
                    points |= enter.clicked();
                }
                if points {
                    let dialog = points::Dialog::new(role, count, axis.as_ref());
                    chosen = Some(Choice::Points(dialog));
                }
                if axis.is_some()
                    && ds::bare_icon_button(
                        ui,
                        ToolbarIcon::Close,
                        &format!("No {label} axis"),
                        true,
                    )
                    .on_hover_text("Number the elements again")
                    .clicked()
                {
                    *axis = None;
                }
            });
            if axis.is_none() {
                continue;
            }
            ui.horizontal(|ui| {
                ui.label("Input");
                let name = input
                    .as_ref()
                    .map_or_else(|| "Choose signal…".to_owned(), Selection::label);
                let button = ds::button(ui, ButtonKind::Secondary, &name, true).on_hover_text(
                    "Choose the variable the ECU looks up on this axis. It is measured and shows the operating point.",
                );
                button
                    .clone()
                    .accessible_name(format!("Input of the {label} axis: {name}"));
                if button.clicked() {
                    chosen = Some(Choice::Variable(input_role));
                }
                if input.is_some()
                    && ds::bare_icon_button(
                        ui,
                        ToolbarIcon::Close,
                        &format!("No input of the {label} axis"),
                        true,
                    )
                    .on_hover_text("Do not show an operating point")
                    .clicked()
                {
                    *input = None;
                }
            });
        }
        let used = self.settings.column_axis.is_some() || self.settings.row_axis.is_some();
        if used && axis_lengths(self.shape(info), dimensions)[0].is_none() {
            ds::status(
                ui,
                StatusKind::Warning,
                "Hidden: View has another number of values per row",
            );
        }
        chosen
    }

    fn view_menu(&mut self, ui: &mut egui::Ui, key: &Selection, ready: Option<&Ready>) {
        ui.set_min_width(220.0);
        let settings = &mut self.settings;
        let info = ready.map(|ready| &ready.info);
        let integer = info.is_none_or(|info| info.kind().integer_range().is_some() && !info.raw());
        ui.add_enabled_ui(integer, |ui| {
            ds::checkbox(ui, &mut settings.hex, "Hexadecimal");
        });
        if ready.is_some_and(|ready| ready.numbers.convertible()) {
            // Hexadecimal numbers are always the stored ones.
            let hex = settings.hex;
            ui.add_enabled_ui(!hex, |ui| {
                let mut stored = settings.stored || hex;
                if ds::checkbox(ui, &mut stored, "Stored values").changed() {
                    settings.stored = stored;
                }
            });
        }
        ds::checkbox(ui, &mut settings.heat, "Color cells by value");
        ds::checkbox(ui, &mut settings.chart, "Chart of the selected row");
        let inputs = settings.column_input.is_some() || settings.row_input.is_some();
        ui.add_enabled_ui(inputs, |ui| {
            ds::checkbox(ui, &mut settings.follow, "Follow the operating point")
                .on_hover_text("Scroll to it when it moves to other cells")
                .on_disabled_hover_text("Choose the inputs under Axes first");
        });
        ui.separator();
        ui.horizontal(|ui| {
            let edit = egui::DragValue::new(&mut settings.columns)
                .range(0..=grid::MAX_COLUMNS)
                .speed(0.1)
                .custom_formatter(|value, _| {
                    if value == 0.0 {
                        "Automatic".into()
                    } else {
                        format!("{value}")
                    }
                })
                .custom_parser(|text| {
                    let text = text.trim();
                    if text.is_empty() || text.eq_ignore_ascii_case("automatic") {
                        Some(0.0)
                    } else {
                        text.parse().ok()
                    }
                });
            ds::numeric_field(ui, "Values per row", edit)
                .on_hover_text("0 follows the declaration of the array");
        });
        if let (true, Some(ecu)) = (info.is_some_and(|info| !info.raw()), &key.ecu) {
            ui.separator();
            if ds::button(ui, ButtonKind::Quiet, "Unit, conversion, texts…", true).clicked() {
                conversion_dialog::open(ecu, &key.label(), None);
                ui.close();
            }
        }
    }
}

/// Write, discard and their reasons.
fn write_controls(ui: &mut egui::Ui, block: &mut Block, limits: &ElementLimits, offline: &str) {
    let count = block.drafts.len();
    let refused = block
        .drafts
        .iter()
        .filter(|(index, value)| limits.problem(**index, **value).is_some())
        .count();
    let reason = if count == 0 {
        "No new values".to_owned()
    } else if refused > 0 {
        format!("{refused} new values are outside the limits")
    } else if !block.online {
        offline.to_owned()
    } else if block.busy() {
        "A transfer is running".to_owned()
    } else {
        String::new()
    };
    let label = if count == 0 {
        "Write".to_owned()
    } else {
        format!("Write ({count})")
    };
    if ds::button(ui, ButtonKind::Primary, &label, reason.is_empty())
        .on_hover_text("Write the new values to the ECU and read them back")
        .on_disabled_hover_text(reason)
        .clicked()
    {
        block.write(block.drafts.iter().map(|(&i, &value)| (i, value)).collect());
    }
    if ds::button(ui, ButtonKind::Quiet, "Discard", count > 0)
        .on_hover_text("Discard all new values")
        .clicked()
    {
        let all: Vec<_> = block.drafts.keys().map(|&index| (index, None)).collect();
        block.edit(all);
    }
}

fn limit_menu(
    ui: &mut egui::Ui,
    key: &Selection,
    ready: &Ready,
    whole: Option<Result<Limits, canexus_project::xcp_limits::Unreadable>>,
) {
    ui.set_width(220.0);
    let Some(ecu) = &key.ecu else {
        return;
    };
    let what = if ready.info.len() == 1 {
        "Allowed range"
    } else {
        "Allowed range of every element"
    };
    ui.label(what);
    if let Some(text) = ready.numbers.describe_limits() {
        ui.weak(text);
    }
    let range = whole.and_then(Result::ok).unwrap_or_default();
    let [lowest, highest] = ready.numbers.shown_limits(range);
    let path = key.label();
    let hover = "Values outside the limits are not written. Saved with the project.";
    for (label, shown, is_highest) in [("Minimum", lowest, false), ("Maximum", highest, true)] {
        ui.horizontal(|ui| {
            ui.add_sized(
                [64.0, ui.spacing().interact_size.y],
                egui::Label::new(label),
            );
            if let Some(value) =
                limit_field(ui, &format!("{label} of {path}"), &shown, "none", hover)
            {
                let changed = ready.numbers.with_limit(range, is_highest, value);
                limits::request(ecu, &path, changed);
                ui.ctx().request_repaint();
            }
        });
    }
    if let Some((_, reason)) = limits::problem().filter(|(of, _)| *of == path) {
        ds::status(ui, StatusKind::Error, &reason);
    }
}

/// Changes all selected values at once.
fn operations(ui: &mut egui::Ui, runtime: &mut Runtime, content: &Content<'_>, block: &mut Block) {
    ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
        let count = runtime.grid.marked.indices(content.shape).len();
        let noun = if count == 1 { "value" } else { "values" };
        ui.label(format!("{count} {noun} selected"));
        let edit = ui.add(
            ds::line_edit(&mut runtime.operand)
                .font(TypographyRole::MonoMd.font())
                .hint_text("Value")
                .char_limit(64)
                .desired_width(90.0),
        );
        let unit = content.numbers.unit();
        if unit.is_empty() {
            edit.clone().accessible_name("Value for the selected cells");
        } else {
            ui.add(egui::Label::new(unit).truncate());
            edit.clone()
                .accessible_name(format!("Value for the selected cells in {unit}"));
        }
        let entered = edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        let ready = !runtime.operand.trim().is_empty();
        let mut chosen = (entered && ready).then_some(Operation::Set);
        for (operation, label, hover) in [
            (
                Operation::Set,
                "Set",
                "Give all selected cells this new value",
            ),
            (Operation::Add, "Add", "Add this to all selected values"),
            (
                Operation::Multiply,
                "Multiply",
                "Multiply all selected values by this",
            ),
        ] {
            if ds::button(ui, ButtonKind::Secondary, label, ready)
                .on_hover_text(hover)
                .clicked()
            {
                chosen = Some(operation);
            }
        }
        if let Some(operation) = chosen {
            let result = runtime
                .grid
                .marked
                .indices(content.shape)
                .into_iter()
                .map(|index| {
                    let current = block.shown(index);
                    content
                        .numbers
                        .calculate(operation, &runtime.operand, current)
                        .map(|value| (index, value))
                        .map_err(|reason| {
                            format!(
                                "Nothing changed: {}{}: {reason}",
                                content.name,
                                blocks::subscript(index, content.dimensions)
                            )
                        })
                })
                .collect();
            runtime.grid.apply(block, result);
        }
        ui.separator();
        let marked = runtime.grid.marked.indices(content.shape);
        let first: Vec<_> = block
            .start
            .as_ref()
            .map(|start| {
                marked
                    .iter()
                    .filter_map(|&index| Some((index, *start.get(index as usize)?)))
                    .collect()
            })
            .unwrap_or_default();
        let differs = first
            .iter()
            .any(|&(index, value)| block.shown(index) != Some(value));
        if ds::button(ui, ButtonKind::Quiet, "First values", differs)
            .on_hover_text("Offer the values that were read first as new values")
            .clicked()
        {
            runtime.grid.apply(block, Ok(first));
        }
    });
}

/// Why there is no grid yet.
fn unavailable(ui: &mut egui::Ui, key: &Selection, block: &Block) {
    let ecu = key.ecu.as_deref().unwrap_or("the ECU");
    let (title, detail) = match &block.facts {
        Some(Err(reason)) => ("This variable cannot be shown", reason.clone()),
        _ if block.measured => (
            "Waiting for the ECU",
            format!("The measurement of {ecu} restarts to include this array. At most {MAX_BLOCKS} arrays of one ECU are shown at a time."),
        ),
        _ => (
            "No values yet",
            format!("Start the measurement (F9). The values are read as soon as {ecu} is measured; its state is in the status bar."),
        ),
    };
    ds::empty_state_with_icon(ui, ToolbarIcon::Table, title, &detail);
}

/// Type and state of the array and the details of the active cell.
fn footer(
    ui: &mut egui::Ui,
    content: &Content<'_>,
    grid: &Grid,
    info: &PreparedBlock,
    block: &Block,
    live: bool,
) {
    ui.horizontal_wrapped(|ui| {
        if live {
            let id = ui.scope_id().with("array-heartbeat");
            let (pulse, label) = if block.problem.is_some() {
                (Pulse::Bad, "Live values cannot be read")
            } else if block.online {
                (Pulse::Good, "Live values arrive")
            } else {
                (Pulse::Idle, "Not measured now")
            };
            let reads = block.read_at.map(|_| block.reads);
            heartbeat::heartbeat(ui, id, reads, pulse, label)
                .on_hover_text(format!("{label}\nBeats with every complete read"));
        }
        let (kind, text) = transfer_state(block, info);
        ds::status(ui, kind, &text);
        ui.separator();
        ui.weak(describe(info));
        if let Some(text) = content.numbers.describe() {
            ui.weak(format!("· {text}"));
        }
        if let Some((kind, note)) = content.numbers.note {
            ds::status(ui, kind, note);
        }
        if let Err(reason) = info.write() {
            ui.weak(format!("Read only: {reason}"));
        }
        ui.separator();
        cell_state(ui, content, grid.marked.cursor, block);
    });
}

/// Names of the axes and why one is not used.
fn axis_line(ui: &mut egui::Ui, content: &Content<'_>, block: &Block) {
    if content.columns.is_none() && content.rows.is_none() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for (label, axis) in [("Columns", content.columns), ("Rows", content.rows)] {
            let Some(axis) = axis else {
                continue;
            };
            match (&axis.problem, axis.ends()) {
                (Some(problem), _) => {
                    let text = match axis.name.as_str() {
                        "" => format!("{label}: {problem}"),
                        name => format!("{label}: {name} · {problem}"),
                    };
                    ds::status(ui, StatusKind::Warning, &text);
                }
                (None, Some(ends)) => {
                    ui.weak(format!("{label}: {ends}"));
                }
                (None, None) => {
                    ui.weak(format!("{label}: {} · not read yet", axis.name));
                }
            }
        }
        if let Some(point) = content.point {
            ui.separator();
            if let Some(value) = point.value(content, block) {
                ui.label(format!("≈ {value}")).on_hover_text(
                    "Value at the operating point, linear between the values of the ECU. The ECU may calculate it in another way.",
                );
            }
            for input in [&point.columns, &point.rows].into_iter().flatten() {
                if input.problem {
                    ds::status(ui, StatusKind::Warning, &input.text);
                } else {
                    ui.weak(&input.text);
                }
            }
        }
    });
}

/// Value of the active cell and why it cannot be or was not written.
fn cell_state(ui: &mut egui::Ui, content: &Content<'_>, index: u32, block: &Block) {
    let Some(shown) = block.shown(index) else {
        return;
    };
    let mut text = format!(
        "{} = {}",
        blocks::subscript(index, content.dimensions),
        content.numbers.with_unit(shown)
    );
    if let Some(at) = content.at_axes(index) {
        text.push_str(&format!(" at {at}"));
    }
    if block.drafts.contains_key(&index) {
        match block.value(index) {
            Some(value) => {
                let value = content.numbers.with_unit(value);
                text.push_str(&format!(" · new value, the ECU holds {value}"));
            }
            None => text.push_str(" · new value"),
        }
    }
    if let Some(stored) = sets::different(content.reference, index, block) {
        let stored = content.numbers.with_unit(stored);
        text.push_str(&format!(" · the set has {stored}"));
    }
    let problem = block
        .drafts
        .get(&index)
        .and_then(|&value| content.refusal(index, value));
    let failed = block
        .results
        .get(&index)
        .filter(|state| state.finished() && **state != WriteState::Verified);
    ui.label(egui::RichText::new(text).font(TypographyRole::MonoSm.font()));
    if let Some(problem) = problem {
        ds::status(ui, StatusKind::Error, &problem);
    } else if let Some(&state) = failed {
        ds::status(
            ui,
            StatusKind::Error,
            &state_text_as(shown, state, |value| content.numbers.with_unit(value)),
        );
    }
}

fn describe(info: &PreparedBlock) -> String {
    let width = |width: Width| width.bytes() * 8;
    let kind = match info.kind() {
        _ if info.raw() => return format!("structure, {} bytes", info.len()),
        ScalarType::Unsigned(w) => format!("unsigned {} bit", width(w)),
        ScalarType::Signed(w) => format!("signed {} bit", width(w)),
        ScalarType::Float32 => "float 32 bit".into(),
        ScalarType::Float64 => "float 64 bit".into(),
        ScalarType::Bool => "true/false".into(),
    };
    let size: Vec<_> = info.dimensions().iter().map(u32::to_string).collect();
    if size.is_empty() {
        kind
    } else {
        format!("{kind}, {} values", size.join(" × "))
    }
}

/// What the last or running transfer did, in words.
fn transfer_state(block: &Block, info: &PreparedBlock) -> (StatusKind, String) {
    if block.busy() {
        let verb = if block.writing() {
            "Writing"
        } else {
            "Reading"
        };
        // Short transfers would only flicker.
        return match block.progress {
            Some((done, total)) if total > 0 => {
                (StatusKind::Info, format!("{verb} {done} of {total}"))
            }
            _ => (StatusKind::Info, format!("{verb}…")),
        };
    }
    if let Some(problem) = &block.problem {
        return (StatusKind::Error, problem.clone());
    }
    let mut failed: BTreeMap<String, usize> = BTreeMap::new();
    for state in block.results.values() {
        let reason = match state {
            WriteState::Verified => continue,
            WriteState::Differs(_) => "the ECU holds another value".to_owned(),
            state => state_text(RawValue::Unsigned(0), *state)
                .replace("No answer: 0", "No answer: the value")
                .replace("Written 0", "written"),
        };
        *failed.entry(reason).or_default() += 1;
    }
    if let Some((reason, _)) = failed.iter().max_by_key(|(_, count)| **count) {
        let count: usize = failed.values().sum();
        return (
            StatusKind::Error,
            format!("{count} of {} not verified · {reason}", block.results.len()),
        );
    }
    if !block.results.is_empty() {
        let count = block.results.len();
        let noun = if count == 1 { "value" } else { "values" };
        return (
            StatusKind::Success,
            format!("{count} {noun} written · verified"),
        );
    }
    let age = block.read_at.map(|at| Instant::now().duration_since(at));
    match age {
        None => (StatusKind::Neutral, "Not read yet".into()),
        Some(age) if !block.online => (
            StatusKind::Warning,
            format!("Not measured now · read {} ago", duration(age)),
        ),
        Some(age) if age < Duration::from_secs(2) => (StatusKind::Success, "Read just now".into()),
        Some(age) => (
            StatusKind::Neutral,
            format!("{} values read {} ago", info.len(), duration(age)),
        ),
    }
}

fn duration(age: Duration) -> String {
    match age.as_secs() {
        seconds @ 0..=119 => format!("{seconds} s"),
        seconds @ 120..=7199 => format!("{} min", seconds / 60),
        seconds => format!("{} h", seconds / 3600),
    }
}

/// Fill of a cell whose value is `share` of the way from the smallest to the
/// largest: one hue, light to strong, and weak enough for the text on it.
fn heat(tokens: &ThemeTokens, share: f32) -> egui::Color32 {
    tokens
        .surface_container_lowest
        .lerp_to_gamma(tokens.primary, 0.04 + 0.34 * share)
}

/// Line chart of the row of the active cell. The grid is its value table.
/// Returns the element that was clicked.
fn chart(ui: &mut egui::Ui, content: &Content<'_>, grid: &Grid, block: &Block) -> Option<u32> {
    let (row, _) = content.shape.place(grid.marked.cursor);
    let indices: Vec<u32> = (0..content.shape.columns)
        .filter_map(|column| content.shape.at(row, column))
        .collect();
    let held = |index: &u32| {
        block
            .value(*index)
            .and_then(|value| content.numbers.number(value))
    };
    let shown = |index: &u32| {
        block
            .shown(*index)
            .and_then(|value| content.numbers.number(value))
    };
    let changed = indices.iter().any(|index| block.drafts.contains_key(index));
    // Keep the raw values for exact labels.
    let numbers: Vec<(f64, RawValue)> = indices
        .iter()
        .flat_map(|index| [block.value(*index), block.shown(*index)])
        .flatten()
        .filter_map(|raw| Some((content.numbers.number(raw)?, raw)))
        .collect();
    let (min, min_raw) = *numbers.iter().min_by(|a, b| a.0.total_cmp(&b.0))?;
    let (max, max_raw) = *numbers.iter().max_by(|a, b| a.0.total_cmp(&b.0))?;
    let tokens = theme_for(ui.visuals());
    let font = TypographyRole::MonoSm.font();
    ui.horizontal(|ui| {
        let first = indices.first().copied().unwrap_or_default();
        let last = indices.last().copied().unwrap_or_default();
        ui.small(format!(
            "{} to {}",
            blocks::subscript(first, content.dimensions),
            blocks::subscript(last, content.dimensions)
        ));
        if let Some(ends) = content.columns.and_then(Axis::ends) {
            ui.small(format!("· {ends}"));
        }
        if changed {
            for (name, color) in [
                ("New values", tokens.primary),
                ("In the ECU", tokens.outline),
            ] {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 8.0), egui::Sense::hover());
                ui.painter().line_segment(
                    [rect.left_center(), rect.right_center()],
                    egui::Stroke::new(2.0, color),
                );
                ui.small(name);
            }
        }
    });
    let size = egui::vec2(ui.available_width().min(MAX_CHART_WIDTH), 112.0);
    let (area, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Image,
            true,
            format!(
                "Chart of row {row} of {}, {} to {}",
                content.name,
                content.numbers.with_unit(min_raw),
                content.numbers.with_unit(max_raw)
            ),
        )
    });
    let painter = ui.painter_at(area);
    let labels = [max_raw, min_raw].map(|value| {
        let text = content.numbers.fitted(value, 11);
        painter.layout_no_wrap(text, font.clone(), tokens.on_surface_variant)
    });
    let left = labels[0].size().x.max(labels[1].size().x) + 12.0;
    let plot = egui::Rect::from_min_max(
        area.min + egui::vec2(left, 10.0),
        area.max - egui::vec2(12.0, 10.0),
    );
    let hairline = egui::Stroke::new(1.0, tokens.outline_variant);
    for (y, galley) in [plot.top(), plot.bottom()].into_iter().zip(labels) {
        painter.line_segment(
            [egui::pos2(plot.left(), y), egui::pos2(plot.right(), y)],
            hairline,
        );
        if min < max || y == plot.bottom() {
            let at = egui::pos2(
                plot.left() - 8.0 - galley.size().x,
                y - galley.size().y / 2.0,
            );
            painter.galley(at, galley, tokens.on_surface_variant);
        }
    }
    let steps = indices.len().saturating_sub(1).max(1) as f32;
    // To scale if the axis allows it, else with equal distances.
    let places = content.columns.and_then(Axis::places);
    let share = |position: usize| match &places {
        Some(places) => places[position],
        None => position as f32 / steps,
    };
    let x = |position: usize| plot.left() + plot.width() * share(position);
    let gap = (1..indices.len())
        .map(|at| x(at) - x(at - 1))
        .fold(plot.width(), f32::min);
    let point = |position: usize, value: f64| {
        // Halved, because the range of two large values may not be finite.
        let span = max / 2.0 - min / 2.0;
        let share = if span > 0.0 {
            ((value / 2.0 - min / 2.0) / span) as f32
        } else {
            0.0
        };
        egui::pos2(x(position), plot.bottom() - plot.height() * share)
    };
    let line = |value: &dyn Fn(&u32) -> Option<f64>, color: egui::Color32| {
        // A value that is no number leaves a gap.
        let points: Vec<Option<egui::Pos2>> = indices
            .iter()
            .enumerate()
            .map(|(at, index)| Some(point(at, value(index)?)))
            .collect();
        for part in points.split(Option::is_none) {
            let part: Vec<_> = part.iter().flatten().copied().collect();
            if part.len() > 1 {
                painter.add(egui::Shape::line(part, egui::Stroke::new(2.0, color)));
            }
        }
    };
    if changed {
        line(&held, tokens.outline);
    }
    line(&shown, tokens.primary);
    if let Some(at) = content
        .point
        .and_then(|point| point.columns.as_ref()?.at)
        .filter(|_| indices.len() > 1)
    {
        let before = (at as usize).min(indices.len() - 2);
        let from = x(before);
        let at = from + (x(before + 1) - from) * (at - before as f32);
        let color = point_color(&tokens, content);
        painter.line_segment(
            [egui::pos2(at, plot.top()), egui::pos2(at, plot.bottom())],
            egui::Stroke::new(2.0, color),
        );
    }
    let dot = |at: usize, index: &u32| {
        if let Some(value) = shown(index) {
            let center = point(at, value);
            painter.circle_filled(center, 6.0, tokens.surface);
            painter.circle_filled(center, 4.0, tokens.primary);
        }
    };
    for (at, index) in indices.iter().enumerate() {
        // Dots on every value while they do not touch, else on new values.
        if gap >= 16.0 || block.drafts.contains_key(index) {
            dot(at, index);
        }
    }
    let position = response.hover_pos()?;
    let distance = |at: &usize| (x(*at) - position.x).abs();
    let at = (0..indices.len()).min_by(|a, b| distance(a).total_cmp(&distance(b)))?;
    let index = indices[at];
    painter.line_segment(
        [
            egui::pos2(x(at), plot.top()),
            egui::pos2(x(at), plot.bottom()),
        ],
        egui::Stroke::new(1.0, tokens.outline),
    );
    dot(at, &index);
    let mut text = format!(
        "{}: {}",
        blocks::subscript(index, content.dimensions),
        block
            .shown(index)
            .map_or_else(|| "–".into(), |value| content.numbers.with_unit(value))
    );
    if let Some(at) = content.at_axes(index) {
        text.push_str(&format!("\nat {at}"));
    }
    if block.drafts.contains_key(&index) {
        if let Some(value) = block.value(index) {
            let value = content.numbers.with_unit(value);
            text.push_str(&format!("\nIn the ECU: {value}"));
        }
    }
    let clicked = response.clicked();
    response.on_hover_text_at_pointer(text);
    clicked.then_some(index)
}

/// Color of the operating point; paler for values that are not current.
fn point_color(tokens: &ThemeTokens, content: &Content<'_>) -> egui::Color32 {
    if content.point.is_some_and(|point| point.current) {
        tokens.tertiary
    } else {
        tokens.outline
    }
}

/// Search for the array to show.
#[derive(Debug)]
struct Picker {
    role: Role,
    query: String,
    search: VariableSearch,
    focus: bool,
}

impl Picker {
    fn new(project: &ProjectUi, ecu: Option<String>, role: Role) -> Self {
        let ecus = searchable_ecus(project);
        let mut search = if role.is_input() {
            VariableSearch::default()
        } else {
            VariableSearch::for_aggregates()
        };
        search.set_ecu(
            ecu.filter(|id| ecus.iter().any(|known| known.id == *id))
                .or_else(|| Some(ecus.first()?.id.clone())),
        );
        Self {
            role,
            query: String::new(),
            search,
            focus: true,
        }
    }

    /// Whether the window stays open, and the chosen array.
    fn show(
        &mut self,
        ctx: &egui::Context,
        id: egui::Id,
        project: &ProjectUi,
    ) -> (bool, Option<Selection>) {
        self.search.update(project, ctx, &self.query);
        let mut open = true;
        let mut close = false;
        let mut chosen = None;
        egui::Window::new(match self.role {
            Role::Array => "Choose array",
            Role::Columns => "Choose axis of the columns",
            Role::Rows => "Choose axis of the rows",
            Role::ColumnInput => "Choose input of the column axis",
            Role::RowInput => "Choose input of the row axis",
        })
        .id(id)
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .pivot(egui::Align2::CENTER_CENTER)
        .default_pos(ctx.content_rect().center())
        .default_size([520.0, 440.0])
        .min_height(280.0)
        .show(ctx, |ui| {
            design_system::native_scope(ui, |ui| {
                chosen = self.contents(ui, project);
                ui.separator();
                close = ds::button(ui, ButtonKind::Secondary, "Close", true).clicked()
                    || ui.input(|input| input.key_pressed(egui::Key::Escape));
            });
        });
        (open && !close, chosen)
    }

    fn contents(&mut self, ui: &mut egui::Ui, project: &ProjectUi) -> Option<Selection> {
        let ecus = searchable_ecus(project);
        if ecus.is_empty() {
            ds::empty_state(
                ui,
                "Add an ECU with an ELF file in Measurement setup › ECUs first.",
            );
            return None;
        }
        // An axis is in the ECU of its array.
        if ecus.len() > 1 && self.role == Role::Array {
            let mut chosen = self.search.ecu().map(str::to_owned);
            let current = ecus
                .iter()
                .find(|ecu| Some(&ecu.id) == chosen.as_ref())
                .map(|ecu| ecu.label.clone())
                .unwrap_or_default();
            ds::combo(ui, "array-ecu", "ECU", &current, |ui| {
                for ecu in &ecus {
                    ui.selectable_value(&mut chosen, Some(ecu.id.clone()), &ecu.label);
                }
            });
            self.search.set_ecu(chosen);
        }
        let response = ui.add(
            ds::line_edit(&mut self.query)
                .hint_text(if self.role.is_input() {
                    "Name or path of a variable"
                } else {
                    "Name or path of an array or structure"
                })
                .desired_width(f32::INFINITY),
        );
        response.clone().accessible_name(if self.role.is_input() {
            "Search variables"
        } else {
            "Search arrays"
        });
        if std::mem::take(&mut self.focus) {
            response.request_focus();
        }
        if let Some(message) = &self.search.message {
            ds::status(ui, StatusKind::Error, message);
        }
        if self.search.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Searching the firmware…");
            });
        }
        let found = if self.role.is_input() {
            self.search.values()
        } else {
            let arrays = self.search.aggregates().into_iter();
            arrays
                .map(|(path, ty, selection)| (path, ty, selection.map_err(str::to_owned)))
                .collect()
        };
        if found.is_empty() {
            if !self.search.busy() && self.search.message.is_none() {
                ds::empty_state(
                    ui,
                    match self.role {
                        role if !role.is_input() => "No arrays or structures match.",
                        _ if self.query.trim().is_empty() => "Type a part of the name.",
                        _ => "No variables match.",
                    },
                );
            }
            return None;
        }
        if self.search.total() > found.len() {
            ui.weak(format!(
                "Showing {} of {} matches. Refine the search for more.",
                found.len(),
                self.search.total()
            ));
        }
        let mut chosen = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .max_height((ui.available_height() - 44.0).max(80.0))
            .show(ui, |ui| {
                for (path, ty, selection) in found {
                    ui.horizontal(|ui| {
                        let verb = if self.role == Role::Array {
                            "Show"
                        } else {
                            "Use"
                        };
                        let button = ds::button(ui, ButtonKind::Secondary, verb, selection.is_ok());
                        button.clone().accessible_name(format!("{verb} {path}"));
                        match selection {
                            Ok(selection) => {
                                if button.clicked() {
                                    chosen = Some(selection);
                                }
                            }
                            Err(reason) => {
                                button.on_disabled_hover_text(reason);
                            }
                        }
                        ui.vertical(|ui| {
                            ui.label(&path);
                            ui.small(&ty);
                        });
                    });
                }
            });
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pages::xcp::variable_search::tests::open_demo;

    #[test]
    fn colored_cells_stay_readable_in_both_themes() {
        fn luminance(color: egui::Color32) -> f32 {
            let color = egui::Rgba::from(color);
            0.2126 * color.r() + 0.7152 * color.g() + 0.0722 * color.b()
        }
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let tokens = design_system::theme_tokens(theme);
            for share in [0.0, 0.5, 1.0] {
                // The selection lies on top of the fill.
                for selection in [0.0, 0.14] {
                    let fill = heat(&tokens, share).lerp_to_gamma(tokens.primary, selection);
                    let (a, b) = (luminance(fill), luminance(tokens.on_surface));
                    let contrast = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                    assert!(contrast >= 4.5, "{theme:?} {share} {selection}: {contrast}");
                }
            }
        }
    }

    #[test]
    fn only_changed_settings_are_saved() {
        let encode = |view: &ArrayView| serde_json::to_string(view).unwrap();
        assert_eq!(encode(&ArrayView::default()), "{}");
        let text = r#"{"array":{"signal":"map","unit":"a.c","ecu":"ecu"},"columns":4,"hex":true}"#;
        let view: ArrayView = serde_json::from_str(text).unwrap();
        assert!(view.valid() && view.shown().len() == 1);
        assert_eq!(encode(&view), text);
        assert!(serde_json::from_str::<ArrayView>(r#"{"axis":1}"#).is_err());
        let wide: ArrayView = serde_json::from_str(r#"{"columns":2000}"#).unwrap();
        assert!(!wide.valid());
    }

    #[test]
    fn axes_belong_to_the_declared_columns_and_rows() {
        let lengths = |dimensions: &[u32], columns| {
            let len = dimensions.iter().product::<u32>() as usize;
            axis_lengths(Shape::new(len, dimensions, false, columns), dimensions)
        };
        assert_eq!(lengths(&[6, 8], 0), [Some(8), Some(6)]);
        // The outer dimensions of a cube have no single axis.
        assert_eq!(lengths(&[2, 6, 8], 0), [Some(8), None]);
        // Another width mixes the columns.
        assert_eq!(lengths(&[6, 8], 5), [None, None]);
        assert_eq!(lengths(&[12], 12), [Some(12), None]);
        assert_eq!(lengths(&[12], 0), [None, None]);

        // The axes are read with the array.
        let selection = |root: &str| {
            Some(Selection {
                root: root.into(),
                ..Selection::default()
            })
        };
        let mut view = ArrayView::default();
        view.settings.row_axis = selection("load").map(Source::Array);
        assert!(view.shown().is_empty());
        view.settings.array = selection("map");
        view.settings.column_axis = selection("speed").map(Source::Array);
        let shown: Vec<_> = view.shown().iter().map(|array| array.0.label()).collect();
        assert_eq!(shown, ["map", "speed", "load"]);
    }

    #[test]
    fn partly_failed_writes_name_the_reason_and_number() {
        let info = blocks::tests::prepared("cal_boost_curve_hpa");
        let mut block = blocks::tests::block(Some(info.clone()), vec![RawValue::Unsigned(1); 8]);
        block.results = [
            (0, WriteState::Verified),
            (1, WriteState::Rejected(0x23)),
            (2, WriteState::Rejected(0x23)),
            (3, WriteState::Unknown),
        ]
        .into();
        let (kind, text) = transfer_state(&block, &info);
        assert_eq!(kind, StatusKind::Error);
        assert_eq!(
            text,
            "3 of 4 not verified · ECU refused: memory is write protected (0x23)"
        );
        block
            .results
            .retain(|_, state| *state == WriteState::Verified);
        assert_eq!(
            transfer_state(&block, &info).1,
            "1 value written · verified"
        );
        assert_eq!(describe(&info), "unsigned 16 bit, 8 values");
    }

    #[test]
    fn inputs_are_measured_while_their_axis_is_shown() {
        let dir = tempfile::tempdir().unwrap();
        let project = open_demo(dir.path());
        let routes = Routes::load(&project, &egui::Context::default());
        let variable = |root: &str| Selection {
            root: root.into(),
            unit: Some("demo_ecu.c".into()),
            ecu: Some("demo_ecu".into()),
            ..Selection::default()
        };
        let place = SignalPlace {
            title: "Map".into(),
            page: None,
            panel: None,
            by: crate::project_pages::MeasuredBy::Function,
        };
        let mut view = ArrayView::default();
        view.settings.array = Some(variable("cal_ignition_map_ddeg"));
        view.settings.column_input = Some(variable("vehicle_speed_kmh"));
        view.settings.row_input = Some(variable("battery_voltage_v"));
        let names = |view: &ArrayView| -> Vec<String> {
            let inputs = view.inputs(&place, None, &routes);
            let names = inputs.iter().map(|input| input.key.name().to_owned());
            names.collect()
        };
        assert!(names(&view).is_empty());
        view.settings.column_axis = Some(Source::Array(variable("cal_speed_axis_rpm")));
        assert_eq!(names(&view), ["vehicle_speed_kmh"]);
        view.settings.row_axis = Some(Source::Array(variable("cal_load_axis_pct")));
        assert_eq!(names(&view), ["vehicle_speed_kmh", "battery_voltage_v"]);
        // An ECU that is not in the project cannot be measured.
        view.settings.row_input.as_mut().unwrap().ecu = Some("other".into());
        assert_eq!(names(&view), ["vehicle_speed_kmh"]);
    }
}
