//! Virtualized full-width rows shared by the CANopen tables: aligned columns,
//! one hit target per row, and the complete text on hover and in the menu.

use canexus_studio::design_system::{
    components::{self, StatusKind},
    theme_for, Radius,
};
use canexus_studio::toolbar_icons::{paint_icon, ToolbarIcon, SMALL_BUTTON_ICON_SIZE};
use eframe::egui;

/// A column keeps `min` points and shares surplus width in proportion to `grow`.
#[derive(Clone, Copy)]
pub(crate) struct Column {
    title: &'static str,
    min: f32,
    grow: f32,
}

pub(crate) const fn column(title: &'static str, min: f32, grow: f32) -> Column {
    Column { title, min, grow }
}

pub(crate) struct Cell {
    text: String,
    kind: StatusKind,
    mono: bool,
    icon: Option<ToolbarIcon>,
}

impl Cell {
    pub(crate) fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kind: StatusKind::Neutral,
            mono: false,
            icon: None,
        }
    }

    pub(crate) fn mono(text: impl Into<String>) -> Self {
        Self {
            mono: true,
            ..Self::text(text)
        }
    }

    /// Semantic colour with an icon, so the state never relies on colour alone.
    pub(crate) fn state(kind: StatusKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            icon: state_icon(kind),
            ..Self::text(text)
        }
    }
}

pub(crate) fn state_icon(kind: StatusKind) -> Option<ToolbarIcon> {
    match kind {
        StatusKind::Neutral => None,
        StatusKind::Info => Some(ToolbarIcon::Info),
        StatusKind::Success => Some(ToolbarIcon::Success),
        StatusKind::Warning => Some(ToolbarIcon::Warning),
        StatusKind::Error => Some(ToolbarIcon::Error),
    }
}

const GAP: f32 = 12.0;
const PAD: f32 = 8.0;

/// Column widths for the available width; their sum may exceed it when even
/// the minimum widths do not fit, in which case the caller scrolls.
pub(crate) fn widths(available: f32, columns: &[Column]) -> Vec<f32> {
    let fixed = columns.iter().map(|c| c.min).sum::<f32>()
        + GAP * columns.len().saturating_sub(1) as f32
        + 2.0 * PAD;
    let grow: f32 = columns.iter().map(|c| c.grow).sum();
    let surplus = (available - fixed).max(0.0);
    columns
        .iter()
        .map(|c| {
            c.min
                + if grow > 0.0 {
                    surplus * c.grow / grow
                } else {
                    0.0
                }
        })
        .collect()
}

fn total(widths: &[f32]) -> f32 {
    widths.iter().sum::<f32>() + GAP * widths.len().saturating_sub(1) as f32 + 2.0 * PAD
}

pub(crate) fn row_height(ui: &egui::Ui) -> f32 {
    components::table_row_content_height(ui).max(ui.spacing().interact_size.y)
}

pub(crate) fn header(ui: &mut egui::Ui, columns: &[Column], widths: &[f32]) {
    let t = theme_for(ui.visuals());
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(total(widths), row_height(ui)),
        egui::Sense::hover(),
    );
    ui.painter().rect_filled(rect, 0.0, t.surface_container);
    ui.painter().hline(
        rect.x_range(),
        rect.bottom(),
        egui::Stroke::new(1.0, t.outline_variant),
    );
    let mut x = rect.left() + PAD;
    for (column, width) in columns.iter().zip(widths) {
        let cell =
            egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(*width, rect.height()));
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(cell)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        child.shrink_clip_rect(cell);
        components::table_header(&mut child, column.title);
        x += width + GAP;
    }
}

/// One row. The row is a single control: click selects, hover shows the full
/// text and the context menu copies it.
pub(crate) fn row(
    ui: &mut egui::Ui,
    widths: &[f32],
    striped: bool,
    selected: bool,
    cells: &[Cell],
) -> egui::Response {
    let t = theme_for(ui.visuals());
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(total(widths), row_height(ui)),
        egui::Sense::click(),
    );
    let full = || {
        cells
            .iter()
            .map(|cell| cell.text.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    };
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), selected, full())
    });
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let fill = if selected {
            Some(t.surface_container_highest)
        } else if response.hovered() {
            Some(t.surface_container)
        } else if striped {
            Some(t.surface_container_low)
        } else {
            None
        };
        if let Some(fill) = fill {
            painter.rect_filled(rect, 0.0, fill);
        }
        if selected {
            let bar = egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height()));
            painter.rect_filled(bar, 0.0, t.primary);
        }
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                Radius::Default.corner(),
                egui::Stroke::new(2.0, t.primary),
                egui::StrokeKind::Inside,
            );
        }
        let mut x = rect.left() + PAD;
        for (cell, width) in cells.iter().zip(widths) {
            let color = if cell.kind == StatusKind::Neutral {
                t.on_surface
            } else {
                cell.kind.foreground(ui.visuals())
            };
            let mut left = x;
            if let Some(icon) = cell.icon {
                let size = SMALL_BUTTON_ICON_SIZE;
                paint_icon(
                    painter,
                    icon,
                    egui::pos2(left + size / 2.0, rect.center().y),
                    size / 16.0,
                    egui::Stroke::new(1.5, color),
                );
                left += size + 4.0;
            }
            let style = if cell.mono {
                egui::TextStyle::Monospace
            } else {
                egui::TextStyle::Body
            };
            let galley =
                egui::WidgetText::from(egui::RichText::new(&cell.text).text_style(style.clone()))
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        (x + width - left).max(0.0),
                        style,
                    );
            let position = egui::pos2(left, rect.center().y - galley.size().y / 2.0);
            painter.galley(position, galley, color);
            x += width + GAP;
        }
    }
    components::context_menu(&response, |ui| {
        if components::button(ui, components::ButtonKind::Quiet, "Copy row", true).clicked() {
            ui.ctx().copy_text(full());
            ui.close();
        }
    });
    response
}

/// A virtualized table filling the remaining space. Returns the clicked row.
pub(crate) fn table(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    columns: &[Column],
    count: usize,
    selected: impl Fn(usize) -> bool,
    mut cells: impl FnMut(usize) -> (Vec<Cell>, Option<String>),
) -> Option<usize> {
    let mut clicked = None;
    let height = row_height(ui);
    let widths = widths(ui.available_width(), columns);
    ui.push_id(id, |ui| {
        egui::ScrollArea::horizontal()
            .id_salt("columns")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                header(ui, columns, &widths);
                egui::ScrollArea::vertical()
                    .id_salt("rows")
                    .auto_shrink([false, true])
                    .show_rows(ui, height, count, |ui, visible| {
                        for index in visible {
                            let (cells, hint) = cells(index);
                            let response = ui
                                .push_id(index, |ui| {
                                    row(ui, &widths, index % 2 == 1, selected(index), &cells)
                                })
                                .inner;
                            let response = match hint {
                                Some(hint) => response.on_hover_text(hint),
                                None => response,
                            };
                            if response.clicked() {
                                clicked = Some(index);
                            }
                        }
                    });
            });
    });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surplus_width_follows_growth_and_narrow_tables_keep_minimums() {
        let columns = [column("A", 40.0, 0.0), column("B", 60.0, 1.0)];
        let fixed = 100.0 + GAP + 2.0 * PAD;
        assert_eq!(widths(fixed + 50.0, &columns), [40.0, 110.0]);
        assert_eq!(widths(10.0, &columns), [40.0, 60.0]);
        assert_eq!(total(&widths(fixed + 50.0, &columns)), fixed + 50.0);
    }
}
