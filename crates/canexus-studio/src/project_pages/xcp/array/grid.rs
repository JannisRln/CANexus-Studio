//! Grid of the XCP Array widget: layout, selection, keyboard and painting.
//!
//! Only visible cells are drawn, so large arrays stay fast. The grid is one
//! focusable control; it changes new values only and never writes.

use canexus_core::xcp::scalar::RawValue;
use canexus_studio::design_system::{
    components::{self as ds},
    theme_for, TypographyRole,
};
use eframe::egui;

use super::super::blocks::{self, Block, ElementLimits};
use super::{
    axes::{self, Axis},
    numbers::Numbers,
    values,
};

/// Most columns of the automatic layout.
pub(super) const MAX_COLUMNS: u32 = 1024;

/// How the elements are arranged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Shape {
    pub(super) len: u32,
    pub(super) columns: u32,
    /// Rows follow the dimensions of the array, so a row has their indices.
    pub(super) natural: bool,
}

impl Shape {
    /// `columns` of 0 follows the last dimension.
    pub(super) fn new(len: usize, dimensions: &[u32], raw: bool, columns: u32) -> Self {
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        let last = dimensions.last().copied().unwrap_or(1);
        let natural = dimensions.len() > 1 && !raw && last <= MAX_COLUMNS;
        let auto = if natural {
            last
        } else if raw {
            16
        } else {
            8
        };
        let chosen = if columns == 0 { auto } else { columns };
        Self {
            len,
            columns: chosen.clamp(1, len.max(1)),
            natural: natural && chosen == last,
        }
    }

    pub(super) fn rows(self) -> u32 {
        self.len.div_ceil(self.columns)
    }

    /// Element at a place; the last row may be shorter.
    pub(super) fn at(self, row: u32, column: u32) -> Option<u32> {
        let index = row.checked_mul(self.columns)?.checked_add(column)?;
        (column < self.columns && index < self.len).then_some(index)
    }

    pub(super) fn place(self, index: u32) -> (u32, u32) {
        (index / self.columns, index % self.columns)
    }

    fn row_label(self, row: u32, dimensions: &[u32]) -> String {
        let first = row * self.columns;
        if self.natural {
            let outer = &dimensions[..dimensions.len() - 1];
            blocks::subscript(row, outer)
        } else {
            format!("[{first}]")
        }
    }
}

/// Selected rectangle between two cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Marked {
    pub(super) cursor: u32,
    anchor: u32,
}

impl Marked {
    pub(super) const fn cell(index: u32) -> Self {
        Self {
            cursor: index,
            anchor: index,
        }
    }

    pub(super) fn all(shape: Shape) -> Self {
        // The last cell of the last full column, so every column is covered.
        Self {
            cursor: 0,
            anchor: shape.len.saturating_sub(1),
        }
        .widened(shape)
    }

    /// Covers all columns if it spans a shorter last row.
    fn widened(self, shape: Shape) -> Self {
        let (row, column) = shape.place(self.anchor);
        if column + 1 < shape.columns && row > 0 {
            // The rectangle is clipped to existing elements when it is used.
            Self {
                anchor: row * shape.columns + shape.columns - 1,
                ..self
            }
        } else {
            self
        }
    }

    /// First and last row and column.
    pub(super) fn bounds(self, shape: Shape) -> ([u32; 2], [u32; 2]) {
        let (a, b) = (shape.place(self.cursor), shape.place(self.anchor));
        ([a.0.min(b.0), a.0.max(b.0)], [a.1.min(b.1), a.1.max(b.1)])
    }

    pub(super) fn contains(self, shape: Shape, row: u32, column: u32) -> bool {
        let (rows, columns) = self.bounds(shape);
        (rows[0]..=rows[1]).contains(&row) && (columns[0]..=columns[1]).contains(&column)
    }

    pub(super) fn indices(self, shape: Shape) -> Vec<u32> {
        let (rows, columns) = self.bounds(shape);
        (rows[0]..=rows[1])
            .flat_map(|row| (columns[0]..=columns[1]).filter_map(move |c| shape.at(row, c)))
            .collect()
    }
}

/// A cell that is being typed into.
#[derive(Clone, Debug)]
struct Editor {
    index: u32,
    text: String,
    /// The text the field was opened with, if it stands for the value.
    known: Option<String>,
    /// What the text means, also if the unit changes meanwhile.
    numbers: Numbers,
    /// Different for each edit, so the text cursor starts at the end.
    id: egui::Id,
    /// The field has been shown with focus.
    shown: bool,
}

#[derive(Debug, Default)]
pub(super) struct Grid {
    pub(super) marked: Marked,
    editor: Option<Editor>,
    edits: u64,
    reveal: bool,
    /// Row and column before the operating point that was last scrolled to.
    followed: Option<(u32, u32)>,
    /// Why the last input was refused.
    pub(super) notice: Option<String>,
}

/// What the grid shows.
pub(super) struct Content<'a> {
    pub(super) shape: Shape,
    pub(super) dimensions: &'a [u32],
    pub(super) name: &'a str,
    pub(super) writable: bool,
    pub(super) numbers: &'a Numbers,
    pub(super) heat: bool,
    pub(super) limits: &'a ElementLimits,
    /// Values of the chosen parameter set.
    pub(super) reference: Option<&'a super::Cells>,
    /// Axis of the columns and of the rows.
    pub(super) columns: Option<&'a Axis>,
    pub(super) rows: Option<&'a Axis>,
    pub(super) point: Option<&'a super::Point>,
    /// Scroll to the operating point when it moves to other cells.
    pub(super) follow: bool,
}

impl Content<'_> {
    /// The points of an element, for example `speed 2000 rpm, load 40 %`.
    pub(super) fn at_axes(&self, index: u32) -> Option<String> {
        let (row, column) = self.shape.place(index);
        let points: Vec<_> = [(self.columns, column), (self.rows, row)]
            .into_iter()
            .filter_map(|(axis, at)| axis?.describe(at))
            .collect();
        (!points.is_empty()).then(|| points.join(", "))
    }

    /// Why the limits forbid a value, in the shown unit.
    pub(super) fn refusal(&self, index: u32, value: RawValue) -> Option<String> {
        self.limits
            .problem_in(index, value, self.numbers.conversion())
    }

    fn row_header(&self, row: u32) -> String {
        self.rows
            .and_then(|axis| axis.point(row, axes::POINT))
            .unwrap_or_else(|| self.shape.row_label(row, self.dimensions))
    }
}

const ARROWS: egui::EventFilter = egui::EventFilter {
    tab: false,
    horizontal_arrows: true,
    vertical_arrows: true,
    escape: false,
};

impl Grid {
    pub(super) fn show(&mut self, ui: &mut egui::Ui, content: &Content<'_>, block: &mut Block) {
        let shape = content.shape;
        if self.marked.cursor >= shape.len {
            self.marked = Marked::default();
        }
        let id = ui.scope_id().with("array-grid");
        if self.editor.is_none() && ui.memory(|memory| memory.has_focus(id)) {
            self.keyboard(ui, id, content, block);
        }
        let font = TypographyRole::MonoMd.font();
        let digit = ui
            .painter()
            .layout_no_wrap("0".into(), font.clone(), egui::Color32::WHITE)
            .size()
            .x;
        let characters = content.numbers.width();
        let header = content
            .rows
            .map_or(0, Axis::width)
            .max(content.row_header(shape.rows().saturating_sub(1)).len());
        // Whole points keep the lines between the cells equally sharp.
        let metrics = Metrics {
            cell: egui::vec2(
                (digit * characters as f32 + 14.0).ceil(),
                ui.spacing().interact_size.y.max(22.0),
            ),
            header: egui::vec2(
                (digit * header.max(4) as f32 + 14.0).ceil(),
                ui.spacing().interact_size.y.max(20.0),
            ),
            characters,
        };
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show_viewport(ui, |ui, viewport| {
                self.cells(ui, id, viewport, &metrics, content, block);
            });
    }

    fn cells(
        &mut self,
        ui: &mut egui::Ui,
        id: egui::Id,
        viewport: egui::Rect,
        metrics: &Metrics,
        content: &Content<'_>,
        block: &mut Block,
    ) {
        let shape = content.shape;
        let size = metrics.header
            + egui::vec2(
                metrics.cell.x * shape.columns as f32,
                metrics.cell.y * shape.rows() as f32,
            );
        let (area, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let origin = area.min;
        let visible = viewport.translate(origin.to_vec2());
        let place = |row: u32, column: u32| metrics.cell_rect(origin, row, column);
        let response = ui.interact(area, id, egui::Sense::click_and_drag());
        response.widget_info(|| {
            let mut info = egui::WidgetInfo::labeled(
                egui::Role::Table,
                true,
                format!("Values of {}", content.name),
            );
            info.current_text_value = None;
            info
        });
        self.pointer(ui, &response, origin, visible, metrics, content, block);

        let rows = span(viewport.min.y, viewport.max.y, metrics.cell.y, shape.rows());
        let columns = span(
            viewport.min.x,
            viewport.max.x,
            metrics.cell.x,
            shape.columns,
        );
        let tokens = theme_for(ui.visuals());
        let font = TypographyRole::MonoMd.font();
        let focused = response.has_focus() || self.editor.is_some();
        let range = content
            .heat
            .then(|| values::range(block, content.numbers))
            .flatten();
        let grid_line = egui::Stroke::new(1.0, tokens.outline_variant);
        for row in rows.clone() {
            for column in columns.clone() {
                let Some(index) = shape.at(row, column) else {
                    continue;
                };
                let rect = place(row, column);
                if self.editor.as_ref().is_some_and(|e| e.index == index) {
                    continue;
                }
                let draft = block.drafts.get(&index).copied();
                let shown = draft.or_else(|| block.value(index));
                let refused = draft.and_then(|value| content.refusal(index, value));
                let failed = block
                    .results
                    .get(&index)
                    .is_some_and(|state| state.finished() && *state != super::WriteState::Verified);
                let selected = self.marked.contains(shape, row, column);
                let mut ink = tokens.on_surface;
                let mut fill = shown
                    .zip(range)
                    .and_then(|(value, range)| values::share(content.numbers.number(value)?, range))
                    .map(|share| super::heat(&tokens, share));
                if draft.is_some() {
                    (fill, ink) = if refused.is_some() {
                        (Some(tokens.error_container), tokens.on_error_container)
                    } else {
                        (Some(tokens.primary_container), tokens.on_primary_container)
                    };
                }
                let painter = ui.painter();
                painter.rect_filled(rect, 0.0, fill.unwrap_or(tokens.surface_container_lowest));
                painter.line_segment([rect.left_bottom(), rect.right_bottom()], grid_line);
                painter.line_segment([rect.right_top(), rect.right_bottom()], grid_line);
                if selected {
                    painter.rect_filled(rect, 0.0, tokens.primary.gamma_multiply(0.14));
                }
                // A new or refused value is marked by a corner too, not only
                // by its color.
                if draft.is_some() || failed {
                    let color = if refused.is_some() || failed {
                        tokens.error
                    } else {
                        tokens.primary
                    };
                    let corner = rect.right_top();
                    painter.add(egui::Shape::convex_polygon(
                        vec![
                            corner,
                            corner - egui::vec2(7.0, 0.0),
                            corner + egui::vec2(0.0, 7.0),
                        ],
                        color,
                        egui::Stroke::NONE,
                    ));
                }
                let stored = super::sets::different(content.reference, index, block);
                if stored.is_some() {
                    let corner = rect.left_bottom();
                    painter.add(egui::Shape::convex_polygon(
                        vec![
                            corner,
                            corner - egui::vec2(0.0, 7.0),
                            corner + egui::vec2(7.0, 0.0),
                        ],
                        if draft.is_some() { ink } else { tokens.primary },
                        egui::Stroke::NONE,
                    ));
                }
                let text = shown.map_or_else(
                    || "–".to_owned(),
                    |value| content.numbers.fitted(value, metrics.characters),
                );
                painter.text(
                    rect.right_center() - egui::vec2(8.0, 0.0),
                    egui::Align2::RIGHT_CENTER,
                    text,
                    font.clone(),
                    ink,
                );
                // One readable element per visible cell for assistive tools.
                let cell = ui.interact(rect, id.with(index), egui::Sense::hover());
                cell.widget_info(|| {
                    let text = |value| content.numbers.with_unit(value);
                    let mut name = format!(
                        "{}{}: {}",
                        content.name,
                        blocks::subscript(index, content.dimensions),
                        shown.map_or_else(|| "not read".to_owned(), text),
                    );
                    if let Some(at) = content.at_axes(index) {
                        name.push_str(&format!(" at {at}"));
                    }
                    if draft.is_some() {
                        name.push_str(", new value");
                    }
                    if let Some(refused) = &refused {
                        name.push_str(&format!(", {refused}"));
                    }
                    if failed {
                        name.push_str(", last write failed");
                    }
                    if let Some(stored) = stored {
                        name.push_str(&format!(", the set has {}", text(stored)));
                    }
                    if selected {
                        name.push_str(", selected");
                    }
                    egui::WidgetInfo::labeled(egui::Role::Label, true, name)
                });
                if let Some(stored) = stored {
                    let text = |value| content.numbers.with_unit(value);
                    let ecu = block.value(index).map_or_else(String::new, text);
                    cell.on_hover_text(format!("Set: {}\nECU: {ecu}", text(stored)));
                }
            }
        }
        // Outline of the selection and of the active cell.
        let (rows_marked, columns_marked) = self.marked.bounds(shape);
        let outline = place(rows_marked[0], columns_marked[0])
            .union(place(rows_marked[1], columns_marked[1]))
            .intersect(area);
        let color = if focused {
            tokens.primary
        } else {
            tokens.outline
        };
        ui.painter().rect_stroke(
            outline,
            0.0,
            egui::Stroke::new(1.0, color),
            egui::StrokeKind::Inside,
        );
        let (row, column) = shape.place(self.marked.cursor);
        ui.painter().rect_stroke(
            place(row, column),
            0.0,
            egui::Stroke::new(2.0, color),
            egui::StrokeKind::Inside,
        );
        if std::mem::take(&mut self.reveal) {
            // The headers cover the first cells of the view.
            let rect = place(row, column);
            ui.scroll_to_rect(
                egui::Rect::from_min_max(rect.min - metrics.header, rect.max),
                None,
            );
        }
        self.follow(ui, origin, metrics, content);
        self.edit_field(ui, id, origin, metrics, content, block);
        self.headers(ui, visible, origin, metrics, content, rows, columns);
        operating_point(ui, visible, area, origin, metrics, content);
    }

    /// Scrolls to the cells around the operating point once it is between
    /// others. Until then the user can look elsewhere, and typing or marking
    /// is never disturbed.
    fn follow(
        &mut self,
        ui: &egui::Ui,
        origin: egui::Pos2,
        metrics: &Metrics,
        content: &Content<'_>,
    ) {
        let shape = content.shape;
        let Some(point) = content.point.filter(|_| content.follow) else {
            self.followed = None;
            return;
        };
        let Some((column, row)) = point.position(shape.rows()).filter(|_| point.current) else {
            return;
        };
        let first = (row as u32, column as u32);
        if self.followed == Some(first)
            || self.editor.is_some()
            || ui.input(|input| input.pointer.any_down())
        {
            return;
        }
        self.followed = Some(first);
        let last = (
            (first.0 + 1).min(shape.rows().saturating_sub(1)),
            (first.1 + 1).min(shape.columns.saturating_sub(1)),
        );
        let cells = metrics
            .cell_rect(origin, first.0, first.1)
            .union(metrics.cell_rect(origin, last.0, last.1));
        // The headers cover the first cells of the view.
        ui.scroll_to_rect(
            egui::Rect::from_min_max(cells.min - metrics.header, cells.max),
            None,
        );
    }

    /// Row and column headers, which stay in view.
    #[allow(clippy::too_many_arguments)]
    fn headers(
        &self,
        ui: &egui::Ui,
        visible: egui::Rect,
        origin: egui::Pos2,
        metrics: &Metrics,
        content: &Content<'_>,
        rows: std::ops::Range<u32>,
        columns: std::ops::Range<u32>,
    ) {
        let tokens = theme_for(ui.visuals());
        let font = TypographyRole::MonoSm.font();
        let line = egui::Stroke::new(1.0, tokens.outline_variant);
        let (marked_rows, marked_columns) = self.marked.bounds(content.shape);
        let paint = |rect: egui::Rect, text: &str, marked: bool| {
            let painter = ui.painter();
            let fill = if marked {
                tokens.surface_container_highest
            } else {
                tokens.surface_container
            };
            painter.rect_filled(rect, 0.0, fill);
            painter.line_segment([rect.left_bottom(), rect.right_bottom()], line);
            painter.line_segment([rect.right_top(), rect.right_bottom()], line);
            painter.text(
                rect.right_center() - egui::vec2(8.0, 0.0),
                egui::Align2::RIGHT_CENTER,
                text,
                font.clone(),
                if marked {
                    tokens.on_surface
                } else {
                    tokens.on_surface_variant
                },
            );
        };
        for row in rows {
            let cell = metrics.cell_rect(origin, row, 0);
            let rect = egui::Rect::from_min_size(
                egui::pos2(visible.min.x, cell.min.y),
                egui::vec2(metrics.header.x, metrics.cell.y),
            );
            let marked = (marked_rows[0]..=marked_rows[1]).contains(&row);
            paint(rect, &content.row_header(row), marked);
        }
        for column in columns {
            let cell = metrics.cell_rect(origin, 0, column);
            let rect = egui::Rect::from_min_size(
                egui::pos2(cell.min.x, visible.min.y),
                egui::vec2(metrics.cell.x, metrics.header.y),
            );
            let marked = (marked_columns[0]..=marked_columns[1]).contains(&column);
            let sign = if content.shape.natural { "" } else { "+" };
            let point = content
                .columns
                .and_then(|axis| axis.point(column, metrics.characters.max(5)));
            paint(
                rect,
                &point.unwrap_or_else(|| format!("{sign}{column}")),
                marked,
            );
        }
        paint(
            egui::Rect::from_min_size(visible.min, metrics.header),
            "",
            false,
        );
    }

    /// Selecting with the mouse, also by the headers.
    #[allow(clippy::too_many_arguments)]
    fn pointer(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        origin: egui::Pos2,
        visible: egui::Rect,
        metrics: &Metrics,
        content: &Content<'_>,
        block: &mut Block,
    ) {
        let shape = content.shape;
        let Some(position) = response.interact_pointer_pos() else {
            return;
        };
        let started = response.drag_started() || response.clicked() || response.secondary_clicked();
        let from = if response.dragged() {
            ui.input(|input| input.pointer.press_origin())
                .unwrap_or(position)
        } else {
            position
        };
        let in_rows = from.x < visible.min.x + metrics.header.x;
        let in_columns = from.y < visible.min.y + metrics.header.y;
        let local = position - origin - metrics.header;
        let pick = |offset: f32, size: f32, count: u32| {
            ((offset / size).floor().max(0.0) as u32).min(count.saturating_sub(1))
        };
        let row = pick(local.y, metrics.cell.y, shape.rows());
        let column = pick(local.x, metrics.cell.x, shape.columns);
        let extend = ui.input(|input| input.modifiers.shift);
        if started {
            // While another cell is edited, the click ends that edit first.
            response.ctx.memory_mut(|memory| {
                memory.request_focus_with_filter(response.id, ARROWS);
            });
        }
        let last = shape.rows().saturating_sub(1);
        // The rectangle may end beside a shorter last row.
        let cell = |row: u32, column: u32| row * shape.columns + column;
        let (first, end) = match (in_rows, in_columns) {
            (true, true) => {
                self.marked = Marked::all(shape);
                return;
            }
            (true, false) => (cell(row, 0), cell(row, shape.columns - 1)),
            (false, true) => (column, cell(last, column)),
            (false, false) => {
                let Some(index) = shape.at(row, column) else {
                    return;
                };
                (index, index)
            }
        };
        if response.secondary_clicked() && self.marked.contains(shape, row, column) {
            return;
        }
        if response.dragged() && !response.drag_started() || extend && response.clicked() {
            self.marked = if in_rows {
                Marked {
                    cursor: self.marked.cursor - self.marked.cursor % shape.columns,
                    anchor: end,
                }
            } else if in_columns {
                Marked {
                    cursor: self.marked.cursor % shape.columns,
                    anchor: end,
                }
            } else {
                // The fixed corner is where the selection began.
                Marked {
                    cursor: self.marked.cursor,
                    anchor: end,
                }
            };
        } else if started {
            let first = if response.drag_started() && !in_rows && !in_columns {
                let local = from - origin - metrics.header;
                shape
                    .at(
                        pick(local.y, metrics.cell.y, shape.rows()),
                        pick(local.x, metrics.cell.x, shape.columns),
                    )
                    .unwrap_or(first)
            } else {
                first
            };
            self.marked = Marked {
                cursor: first,
                anchor: if in_rows || in_columns { end } else { first },
            };
        }
        if response.double_clicked() && !in_rows && !in_columns {
            self.start_edit(ui, content, block, None);
        }
    }

    fn keyboard(&mut self, ui: &egui::Ui, id: egui::Id, content: &Content<'_>, block: &mut Block) {
        use egui::{Event, Key};
        ui.memory_mut(|memory| memory.set_focus_lock_filter(id, ARROWS));
        let shape = content.shape;
        let mut typed = String::new();
        let events = ui.input_mut(|input| {
            let mut taken = Vec::new();
            input.events.retain(|event| {
                let mine = match event {
                    Event::Copy | Event::Cut | Event::Paste(_) | Event::Text(_) => true,
                    Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => match key {
                        Key::ArrowUp
                        | Key::ArrowDown
                        | Key::ArrowLeft
                        | Key::ArrowRight
                        | Key::Home
                        | Key::End
                        | Key::PageUp
                        | Key::PageDown => !modifiers.alt,
                        Key::Delete | Key::Backspace | Key::Enter | Key::F2 => {
                            !modifiers.command && !modifiers.alt
                        }
                        Key::A | Key::Z | Key::Y => modifiers.command && !modifiers.alt,
                        _ => false,
                    },
                    _ => false,
                };
                if mine {
                    taken.push(event.clone());
                }
                !mine
            });
            taken
        });
        for event in events {
            match event {
                Event::Copy | Event::Cut => {
                    ui.ctx()
                        .copy_text(values::copy(block, content.numbers, shape, self.marked));
                }
                Event::Paste(text) => {
                    if self.may_edit(content) {
                        let pasted = values::paste(content.numbers, &text, shape, self.marked);
                        self.apply(block, pasted);
                    }
                }
                Event::Text(text) => typed.push_str(&text),
                Event::Key { key, modifiers, .. } => match key {
                    Key::A => self.marked = Marked::all(shape),
                    Key::Z | Key::Y => {
                        let redo = key == Key::Y || modifiers.shift;
                        self.step_history(block, redo);
                    }
                    Key::Delete | Key::Backspace => {
                        block.edit(self.marked.indices(shape).into_iter().map(|i| (i, None)));
                    }
                    Key::Enter | Key::F2 => {
                        self.start_edit(ui, content, block, None);
                        return;
                    }
                    _ => self.step(shape, key, modifiers),
                },
                _ => {}
            }
        }
        if !typed.trim().is_empty() {
            self.start_edit(ui, content, block, Some(typed));
        }
    }

    /// Undo or redo; shows what changed.
    pub(super) fn step_history(&mut self, block: &mut Block, redo: bool) {
        let changed = block.step_history(redo);
        if let (Some(&cursor), Some(&anchor)) = (changed.iter().min(), changed.iter().max()) {
            self.marked = if changed.len() == 1 {
                Marked::cell(cursor)
            } else {
                Marked { cursor, anchor }
            };
            self.reveal = true;
        }
    }

    fn step(&mut self, shape: Shape, key: egui::Key, modifiers: egui::Modifiers) {
        use egui::Key;
        // Shift moves the far corner of the selection, the cursor stays.
        let from = if modifiers.shift {
            self.marked.anchor
        } else {
            self.marked.cursor
        };
        let (row, column) = shape.place(from);
        let (last_row, last_column) = (shape.rows() - 1, shape.columns - 1);
        let jump = modifiers.command;
        let (row, column) = match key {
            Key::ArrowUp => (if jump { 0 } else { row.saturating_sub(1) }, column),
            Key::ArrowDown => (
                if jump {
                    last_row
                } else {
                    (row + 1).min(last_row)
                },
                column,
            ),
            Key::ArrowLeft => (row, if jump { 0 } else { column.saturating_sub(1) }),
            Key::ArrowRight => (
                row,
                if jump {
                    last_column
                } else {
                    (column + 1).min(last_column)
                },
            ),
            Key::Home => (if jump { 0 } else { row }, 0),
            Key::End => (if jump { last_row } else { row }, last_column),
            Key::PageUp => (row.saturating_sub(10), column),
            Key::PageDown => ((row + 10).min(last_row), column),
            _ => return,
        };
        let index = (row * shape.columns + column).min(shape.len - 1);
        self.marked = if modifiers.shift {
            Marked {
                anchor: index,
                ..self.marked
            }
        } else {
            Marked::cell(index)
        };
        self.reveal = true;
    }

    fn may_edit(&mut self, content: &Content<'_>) -> bool {
        if !content.writable {
            self.notice = Some("These values are read only".into());
        }
        content.writable
    }

    /// Takes over new values, or says why none was changed.
    pub(super) fn apply(
        &mut self,
        block: &mut Block,
        values: Result<Vec<(u32, RawValue)>, String>,
    ) {
        match values {
            Ok(values) => {
                self.notice = None;
                block.edit(
                    values
                        .into_iter()
                        .map(|(index, value)| (index, Some(value))),
                );
            }
            Err(reason) => self.notice = Some(reason),
        }
    }

    fn start_edit(
        &mut self,
        ui: &egui::Ui,
        content: &Content<'_>,
        block: &Block,
        typed: Option<String>,
    ) {
        if !self.may_edit(content) {
            return;
        }
        self.notice = None;
        self.edits += 1;
        let index = self.marked.cursor;
        let id = ui.scope_id().with(("array-edit", self.edits));
        let known = typed.is_none().then(|| {
            block
                .shown(index)
                .map(|value| content.numbers.exact(value))
                .unwrap_or_default()
        });
        self.marked = Marked::cell(index);
        self.reveal = true;
        self.editor = Some(Editor {
            index,
            text: typed.or_else(|| known.clone()).unwrap_or_default(),
            known,
            numbers: content.numbers.clone(),
            id,
            shown: false,
        });
    }

    fn edit_field(
        &mut self,
        ui: &mut egui::Ui,
        grid: egui::Id,
        origin: egui::Pos2,
        metrics: &Metrics,
        content: &Content<'_>,
        block: &mut Block,
    ) {
        let Some(mut editor) = self.editor.take() else {
            return;
        };
        let (row, column) = content.shape.place(editor.index);
        let rect = metrics.cell_rect(origin, row, column);
        if !editor.shown {
            ui.memory_mut(|memory| memory.request_focus(editor.id));
            editor.shown = true;
        }
        let parsed = editor.numbers.parse(&editor.text);
        let response = ui
            .scope(|ui| {
                if parsed.is_err() && !editor.text.trim().is_empty() {
                    ds::mark_invalid(ui);
                }
                ui.put(
                    rect,
                    ds::line_edit(&mut editor.text)
                        .id(editor.id)
                        .font(TypographyRole::MonoMd.font())
                        .align(egui::Align2::RIGHT_CENTER)
                        .char_limit(64)
                        .desired_width(rect.width()),
                )
            })
            .inner;
        response.clone().accessible_name(format!(
            "New value of {}{}",
            content.name,
            blocks::subscript(editor.index, content.dimensions)
        ));
        if !response.lost_focus() {
            self.editor = Some(editor);
            return;
        }
        let (escape, enter, tab, shift) = ui.input(|input| {
            (
                input.key_pressed(egui::Key::Escape),
                input.key_pressed(egui::Key::Enter),
                input.key_pressed(egui::Key::Tab),
                input.modifiers.shift,
            )
        });
        if escape || enter || tab {
            ui.memory_mut(|memory| memory.request_focus_with_filter(grid, ARROWS));
        }
        if escape {
            return;
        }
        if editor.known.as_ref() == Some(&editor.text) {
            // Nothing was typed.
        } else if editor.text.trim().is_empty() {
            // An empty field takes the new value back.
            block.edit([(editor.index, None)]);
        } else {
            match editor.numbers.parse(&editor.text) {
                Ok(value) => block.edit([(editor.index, Some(value))]),
                Err(reason) => {
                    self.notice = Some(format!(
                        "{} was not taken over: {reason}",
                        editor.text.trim()
                    ));
                    if enter || tab {
                        // Stay in the cell to correct it.
                        self.edits += 1;
                        editor.id = ui.scope_id().with(("array-edit", self.edits));
                        editor.shown = false;
                        self.editor = Some(editor);
                    }
                    return;
                }
            }
        }
        if enter || tab {
            let key = match (enter, shift) {
                (true, false) => egui::Key::ArrowDown,
                (true, true) => egui::Key::ArrowUp,
                (false, false) => egui::Key::ArrowRight,
                (false, true) => egui::Key::ArrowLeft,
            };
            self.step(content.shape, key, egui::Modifiers::NONE);
        }
    }
}

struct Metrics {
    cell: egui::Vec2,
    header: egui::Vec2,
    characters: usize,
}

impl Metrics {
    fn cell_rect(&self, origin: egui::Pos2, row: u32, column: u32) -> egui::Rect {
        let offset = egui::vec2(self.cell.x * column as f32, self.cell.y * row as f32);
        egui::Rect::from_min_size(origin + self.header + offset, self.cell)
    }
}

/// A mark at the header for each input, a faint line and a ring where both
/// meet, so that the numbers stay readable.
fn operating_point(
    ui: &egui::Ui,
    visible: egui::Rect,
    area: egui::Rect,
    origin: egui::Pos2,
    metrics: &Metrics,
    content: &Content<'_>,
) {
    const MARK: f32 = 5.0;
    let Some(point) = content.point else {
        return;
    };
    let color = super::point_color(&theme_for(ui.visuals()), content);
    let faint = egui::Stroke::new(1.0, color.gamma_multiply(0.35));
    let first = metrics.cell_rect(origin, 0, 0).center();
    let x = |column: f32| first.x + metrics.cell.x * column;
    let y = |row: f32| first.y + metrics.cell.y * row;
    // The headers stay at the edge of the visible part.
    let cells =
        egui::Rect::from_min_max(visible.min + metrics.header, area.max).intersect(ui.clip_rect());
    let painter = ui.painter_at(cells);
    let mark = |tip: egui::Pos2, back: egui::Vec2| {
        let side = back.rot90();
        painter.add(egui::Shape::convex_polygon(
            vec![tip, tip + back + side, tip + back - side],
            color,
            egui::Stroke::NONE,
        ));
    };
    if let Some(x) = point.columns.as_ref().and_then(|input| input.at).map(x) {
        painter.vline(x, cells.y_range(), faint);
        mark(egui::pos2(x, cells.top() + MARK), egui::vec2(0.0, -MARK));
    }
    if let Some(y) = point.rows.as_ref().and_then(|input| input.at).map(y) {
        painter.hline(cells.x_range(), y, faint);
        mark(egui::pos2(cells.left() + MARK, y), egui::vec2(-MARK, 0.0));
    }
    if let Some((column, row)) = point.position(content.shape.rows()) {
        let center = egui::pos2(x(column), y(row));
        painter.circle_stroke(center, 6.0, egui::Stroke::new(2.0, color));
    }
}

/// Rows or columns that are visible between two offsets.
fn span(from: f32, to: f32, size: f32, count: u32) -> std::ops::Range<u32> {
    let first = ((from / size).floor().max(0.0) as u32).saturating_sub(1);
    let last = (to / size).ceil().max(0.0) as u32;
    first.min(count)..last.min(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pages::xcp::{
        array::point::{Input, Point},
        blocks::tests::{block, key, prepared},
    };
    use egui::{Event, Key, Modifiers};

    const MAP: &str = "cal_ignition_map_ddeg";

    /// The ignition map (6 × 8) with the values 0 to 47 in a real window.
    struct Fixture {
        ctx: egui::Context,
        grid: Grid,
        block: Block,
        numbers: Numbers,
        writable: bool,
        copied: Option<String>,
        size: egui::Vec2,
        point: Option<Point>,
        follow: bool,
    }

    impl Fixture {
        fn new() -> Self {
            let mut fixture = Self {
                ctx: egui::Context::default(),
                grid: Grid::default(),
                block: block(Some(prepared(MAP)), (0..48).map(RawValue::Signed).collect()),
                numbers: Numbers::stored(prepared(MAP).kind(), false),
                writable: true,
                copied: None,
                size: egui::vec2(700.0, 400.0),
                point: None,
                follow: false,
            };
            fixture.frame(Modifiers::NONE, vec![]);
            // Into the first cell.
            fixture.click(egui::pos2(90.0, 35.0), Modifiers::NONE);
            fixture
        }

        fn frame(&mut self, modifiers: Modifiers, mut events: Vec<Event>) {
            events.insert(0, Event::ModifiersChanged(modifiers));
            let info = self.block.info().unwrap().clone();
            let limits = ElementLimits::new(&key(MAP), info.dimensions());
            let content = Content {
                shape: Shape::new(info.len(), info.dimensions(), false, 0),
                dimensions: info.dimensions(),
                numbers: &self.numbers,
                name: MAP,
                writable: self.writable,
                heat: true,
                limits: &limits,
                reference: None,
                columns: None,
                rows: None,
                point: self.point.as_ref(),
                follow: self.follow,
            };
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                events,
                ..Default::default()
            };
            let (grid, block) = (&mut self.grid, &mut self.block);
            let mut output = self.ctx.run_ui(input, |ui| grid.show(ui, &content, block));
            for command in &output.platform_output.commands {
                if let egui::OutputCommand::CopyText(text) = command {
                    self.copied = Some(text.clone());
                }
            }
            output.textures_delta.clear();
        }

        fn click(&mut self, pos: egui::Pos2, modifiers: Modifiers) {
            self.frame(modifiers, vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.frame(
                    modifiers,
                    vec![Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers,
                    }],
                );
            }
        }

        fn press(&mut self, key: Key, modifiers: Modifiers) {
            for pressed in [true, false] {
                self.frame(
                    modifiers,
                    vec![Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers,
                    }],
                );
            }
        }

        /// Moves the operating point and waits until the grid stands still.
        fn point_at(&mut self, column: f32, row: f32) {
            let input = |at| {
                Some(Input {
                    text: String::new(),
                    problem: false,
                    at: Some(at),
                })
            };
            self.point = Some(Point {
                columns: input(column),
                rows: input(row),
                current: true,
            });
            self.wait();
        }

        fn wait(&mut self) {
            for _ in 0..90 {
                self.frame(Modifiers::NONE, vec![]);
            }
        }

        /// The first cell that is fully in view.
        fn first_cell(&mut self) -> (u32, u32) {
            self.click(egui::pos2(90.0, 35.0), Modifiers::NONE);
            (self.grid.marked.cursor / 8, self.grid.marked.cursor % 8)
        }

        fn draft(&self, index: u32) -> Option<i64> {
            match self.block.drafts.get(&index) {
                Some(RawValue::Signed(value)) => Some(*value),
                None => None,
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_small_grid_follows_the_operating_point() {
        let mut fixture = Fixture::new();
        fixture.size = egui::vec2(260.0, 120.0);
        fixture.point_at(6.5, 4.5);
        assert_eq!(fixture.first_cell(), (0, 0), "only if the user wants it");
        fixture.follow = true;
        fixture.wait();
        let shown = fixture.first_cell();
        assert!(shown.0 >= 2 && shown.1 >= 4, "{shown:?}");
        // The user looks elsewhere; the point moves only between its cells.
        fixture.press(Key::Home, Modifiers::COMMAND);
        fixture.point_at(6.6, 4.4);
        assert_eq!(fixture.first_cell(), (0, 0));
        // Not while a cell is edited.
        fixture.press(Key::F2, Modifiers::NONE);
        fixture.point_at(6.5, 3.5);
        assert!(fixture.grid.editor.is_some());
        assert_eq!(fixture.grid.followed, Some((4, 6)));
        fixture.press(Key::Escape, Modifiers::NONE);
        assert!(fixture.grid.editor.is_none());
        fixture.wait();
        let shown = fixture.first_cell();
        assert!(shown.0 >= 1 && shown.1 >= 4, "{shown:?}");
        // The last value of an ended measurement does not move it.
        fixture.press(Key::Home, Modifiers::COMMAND);
        let point = fixture.point.as_mut().unwrap();
        point.current = false;
        point.rows.as_mut().unwrap().at = Some(5.0);
        fixture.wait();
        assert_eq!(fixture.first_cell(), (0, 0));
    }

    #[test]
    fn typing_starts_an_edit_and_enter_goes_to_the_next_row() {
        let mut f = Fixture::new();
        assert_eq!(f.grid.marked, Marked::cell(0));
        f.press(Key::ArrowRight, Modifiers::NONE);
        f.frame(Modifiers::NONE, vec![Event::Text("7".into())]);
        f.frame(Modifiers::NONE, vec![Event::Text("5".into())]);
        assert_eq!(f.draft(1), None, "nothing is taken over while typing");
        f.press(Key::Enter, Modifiers::NONE);
        assert_eq!(f.draft(1), Some(75));
        assert_eq!(f.grid.marked, Marked::cell(9));
        // The keyboard still belongs to the grid.
        f.frame(Modifiers::NONE, vec![Event::Text("8".into())]);
        f.press(Key::Escape, Modifiers::NONE);
        assert_eq!(f.draft(9), None);
        f.press(Key::ArrowDown, Modifiers::NONE);
        assert_eq!(f.grid.marked, Marked::cell(17));
        f.press(Key::Z, Modifiers::COMMAND);
        assert_eq!(f.draft(1), None);
        f.press(Key::Y, Modifiers::COMMAND);
        assert_eq!(f.draft(1), Some(75));
    }

    #[test]
    fn an_unusable_text_stays_in_its_cell() {
        let mut f = Fixture::new();
        f.frame(Modifiers::NONE, vec![Event::Text("40000".into())]);
        f.press(Key::Enter, Modifiers::NONE);
        assert_eq!(f.draft(0), None);
        assert!(f
            .grid
            .notice
            .as_deref()
            .unwrap()
            .contains("-32768 to 32767"));
        assert_eq!(f.grid.editor.as_ref().unwrap().text, "40000");
        assert_eq!(f.grid.marked, Marked::cell(0));
    }

    #[test]
    fn a_selection_is_copied_pasted_and_discarded_as_one_step() {
        let mut f = Fixture::new();
        f.press(Key::ArrowRight, Modifiers::SHIFT);
        f.press(Key::ArrowDown, Modifiers::SHIFT);
        f.frame(Modifiers::COMMAND, vec![Event::Copy]);
        assert_eq!(f.copied.as_deref(), Some("0\t1\n8\t9"));
        f.press(Key::End, Modifiers::COMMAND);
        assert_eq!(f.grid.marked, Marked::cell(47));
        f.frame(Modifiers::COMMAND, vec![Event::Paste("1\t2".into())]);
        assert!(f.block.drafts.is_empty() && f.grid.notice.is_some());
        f.press(Key::ArrowLeft, Modifiers::NONE);
        f.frame(Modifiers::COMMAND, vec![Event::Paste("1\t2\n".into())]);
        assert_eq!((f.draft(46), f.draft(47)), (Some(1), Some(2)));
        assert!(f.grid.notice.is_none());
        f.press(Key::A, Modifiers::COMMAND);
        assert_eq!(
            f.grid
                .marked
                .indices(Shape::new(48, &[6, 8], false, 0))
                .len(),
            48
        );
        f.press(Key::Delete, Modifiers::NONE);
        assert!(f.block.drafts.is_empty());
        f.press(Key::Z, Modifiers::COMMAND);
        assert_eq!(f.block.drafts.len(), 2);
    }

    #[test]
    fn a_map_with_a_unit_is_edited_and_copied_in_it() {
        crate::project_pages::xcp::limits::set_for_test(
            "[metadata.cal_ignition_map_ddeg]\nfactor = 0.1\nunit = \"°\"\n",
            "ecu",
        );
        let mut f = Fixture::new();
        f.numbers = Numbers::of(Some("ecu"), MAP, prepared(MAP).kind(), false, false);
        assert!(f.numbers.conversion().is_some());
        f.frame(Modifiers::NONE, vec![Event::Text("12.34".into())]);
        f.press(Key::Enter, Modifiers::NONE);
        assert_eq!(f.draft(0), Some(123), "the nearest stored value");
        // An unchanged text changes nothing.
        f.press(Key::F2, Modifiers::NONE);
        assert_eq!(f.grid.editor.as_ref().unwrap().text, "0.8");
        f.press(Key::Enter, Modifiers::NONE);
        assert_eq!(f.block.drafts.len(), 1);
        f.press(Key::Home, Modifiers::COMMAND);
        f.press(Key::ArrowRight, Modifiers::SHIFT);
        f.frame(Modifiers::COMMAND, vec![Event::Copy]);
        assert_eq!(f.copied.as_deref(), Some("12.3\t0.1"));
        f.press(Key::ArrowDown, Modifiers::NONE);
        f.frame(Modifiers::COMMAND, vec![Event::Paste("1.5\t-2".into())]);
        assert_eq!((f.draft(8), f.draft(9)), (Some(15), Some(-20)));
    }

    #[test]
    fn a_read_only_array_is_never_edited() {
        let mut f = Fixture::new();
        f.writable = false;
        f.frame(Modifiers::NONE, vec![Event::Text("5".into())]);
        f.frame(Modifiers::COMMAND, vec![Event::Paste("5".into())]);
        assert!(f.block.drafts.is_empty() && f.grid.editor.is_none());
        assert!(f.grid.notice.is_some());
    }

    #[test]
    fn shapes_follow_the_declaration_unless_a_width_is_chosen() {
        let shape = |len, dimensions: &[u32], raw, columns| {
            let shape = Shape::new(len, dimensions, raw, columns);
            (shape.rows(), shape.columns, shape.natural)
        };
        assert_eq!(shape(48, &[6, 8], false, 0), (6, 8, true));
        assert_eq!(shape(48, &[6, 8], false, 5), (10, 5, false));
        assert_eq!(shape(24, &[2, 3, 4], false, 0), (6, 4, true));
        assert_eq!(shape(4, &[4], false, 0), (1, 4, false));
        assert_eq!(shape(20, &[], true, 0), (2, 16, false));
        assert_eq!(shape(1, &[], false, 0), (1, 1, false));
        let short = Shape::new(10, &[10], false, 4);
        assert_eq!(short.at(2, 2), None);
        // Every element is selected, although the last row is shorter.
        assert_eq!(Marked::all(short).indices(short).len(), 10);
        assert_eq!(
            Shape::new(24, &[2, 3, 4], false, 0).row_label(4, &[2, 3, 4]),
            "[1][1]"
        );
    }
}
