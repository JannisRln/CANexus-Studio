//! One cycle of requested physical values, independent of actual TX feedback.

use super::{egui, CompiledGenerator};
use crate::design_system::{signal_style_for, TypographyRole};

fn nearest_slot(fraction: f32, last: usize) -> usize {
    (fraction.clamp(0.0, 1.0) * last as f32).round() as usize
}

fn tick(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    if !(0.001..10000.0).contains(&value.abs()) {
        return format!("{value:.1e}");
    }
    format!("{value:.3}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .into()
}

pub(super) fn show(
    ui: &mut egui::Ui,
    program: &CompiledGenerator,
    column: usize,
    slot: &mut usize,
) {
    let signal = &program.signals()[column];
    let last = program.len() - 1;
    *slot = (*slot).min(last);
    let color = signal_style_for(column, ui.visuals()).color;
    ui.horizontal_wrapped(|ui| {
        ui.strong(&signal.name);
        if !signal.unit.is_empty() {
            ui.weak(&signal.unit);
        }
    });
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.0), 158.0),
        egui::Sense::click_and_drag(),
    );
    let plot = egui::Rect::from_min_max(
        rect.min + egui::vec2(60.0, 14.0),
        rect.max - egui::vec2(10.0, 26.0),
    );
    if response.clicked() || response.dragged() {
        if let Some(pos) = response.interact_pointer_pos() {
            *slot = nearest_slot((pos.x - plot.left()) / plot.width().max(1.0), last);
        }
    }
    response.on_hover_text("Click or drag to inspect a sample. Edit Slot for exact positioning.");
    ui.horizontal_wrapped(|ui| {
        let label = ui.label("Slot");
        ui.add(egui::DragValue::new(slot).range(0..=last))
            .labelled_by(label.id);
        if let Some(sample) = program.sample(*slot) {
            ui.monospace(format!(
                "{} ms   ·   {} {}",
                sample.offset.as_millis(),
                sample.values[column],
                signal.unit
            ));
        }
    });
    if !ui.is_rect_visible(rect) || plot.width() <= 0.0 {
        return;
    }
    let values = (0..=last).filter_map(|i| program.sample(i).map(|s| s.values[column]));
    let (low, high) = values
        .clone()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(v), hi.max(v))
        });
    let x = |i: usize| {
        if last == 0 {
            plot.center().x
        } else {
            plot.left() + plot.width() * i as f32 / last as f32
        }
    };
    let y = |v: f64| {
        let fraction = if low == high {
            0.5
        } else if (high - low).is_finite() {
            (v - low) / (high - low)
        } else {
            (v * 0.5 - low * 0.5) / (high * 0.5 - low * 0.5)
        };
        plot.bottom() - fraction as f32 * plot.height()
    };
    let painter = ui.painter_at(rect);
    let font = TypographyRole::MonoSm.font();
    let ink = ui.visuals().weak_text_color();
    let grid = ui.visuals().widgets.noninteractive.bg_stroke;
    painter.rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
    for value in [high, low * 0.5 + high * 0.5, low] {
        let gy = y(value);
        painter.hline(plot.x_range(), gy, grid);
        painter.text(
            egui::pos2(plot.left() - 6.0, gy),
            egui::Align2::RIGHT_CENTER,
            tick(value),
            font.clone(),
            ink,
        );
        if low == high {
            break;
        }
    }
    let divisions = last.min((plot.width() / 115.0).clamp(1.0, 4.0) as usize);
    for i in 0..=divisions {
        let index = i * last / divisions.max(1);
        let gx = x(index);
        painter.vline(gx, plot.y_range(), grid);
        let align = if last == 0 {
            egui::Align2::CENTER_TOP
        } else if i == 0 {
            egui::Align2::LEFT_TOP
        } else if i == divisions {
            egui::Align2::RIGHT_TOP
        } else {
            egui::Align2::CENTER_TOP
        };
        let ms = program
            .sample(index)
            .map_or(0, |sample| sample.offset.as_millis());
        painter.text(
            egui::pos2(gx, plot.bottom() + 6.0),
            align,
            format!("{ms} ms"),
            font.clone(),
            ink,
        );
    }
    let points: Vec<_> = values
        .enumerate()
        .map(|(i, v)| egui::pos2(x(i), y(v)))
        .collect();
    let point = points[*slot];
    if last > 0 {
        painter.add(egui::Shape::line(points, egui::Stroke::new(1.8, color)));
    }
    painter.vline(
        point.x,
        plot.y_range(),
        egui::Stroke::new(1.0, ui.visuals().text_color()),
    );
    painter.circle_filled(point, 4.5, ui.visuals().extreme_bg_color);
    painter.circle_filled(point, 3.0, color);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_snaps_to_nearest_sample_including_singletons() {
        assert_eq!(nearest_slot(-0.2, 4), 0);
        assert_eq!(nearest_slot(0.7, 4), 3);
        assert_eq!(nearest_slot(1.2, 4), 4);
        assert_eq!(nearest_slot(0.8, 0), 0);
    }
}
