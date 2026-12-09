//! Compact, font-independent icons for desktop engineering toolbars.

use eframe::egui;

/// Font-independent toolbar symbols, shared by desktop engineering panels.
#[derive(Clone, Copy)]
pub(crate) enum ToolbarIcon {
    Older,
    Newer,
    Refresh,
    Live,
    Freeze,
    Resume,
    Filter,
    ActiveFilter,
    Columns,
    SidePane,
    Export,
    Apply,
    Save,
    ClearFilter,
}

/// A normal egui button with a compact vector icon, stable geometry and an
/// explicit accessible name. Selected buttons retain native focus and state
/// styling; disabled actions still explain why they are unavailable.
pub(crate) fn toolbar_icon(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    name: &str,
    tooltip: &str,
    selected: Option<bool>,
    enabled: bool,
) -> egui::Response {
    let size = ui.spacing().interact_size.y.max(24.0);
    let button = match selected {
        Some(selected) => egui::Button::selectable(selected, ""),
        None => egui::Button::new(""),
    }
    .min_size(egui::vec2(size, size));
    let response = ui.add_enabled(enabled, button);
    response.clone().accessible_name(name.to_owned());
    let center = response.rect.center();
    let stroke = egui::Stroke::new(1.5, ui.style().interact(&response).fg_stroke.color);
    let painter = ui.painter();
    let point = |(x, y): (f32, f32)| center + egui::vec2(x, y);
    let line = |points: &[(f32, f32)]| {
        for pair in points.windows(2) {
            painter.line_segment([point(pair[0]), point(pair[1])], stroke);
        }
    };
    match icon {
        ToolbarIcon::Older => line(&[(3.0, -6.0), (-3.0, 0.0), (3.0, 6.0)]),
        ToolbarIcon::Newer => line(&[(-3.0, -6.0), (3.0, 0.0), (-3.0, 6.0)]),
        ToolbarIcon::Refresh => {
            line(&[
                (6.0, -2.0),
                (3.0, -6.0),
                (-3.0, -6.0),
                (-6.0, -3.0),
                (-6.0, 3.0),
                (-3.0, 6.0),
                (3.0, 6.0),
                (6.0, 3.0),
            ]);
            line(&[(1.0, -2.0), (6.0, -2.0), (6.0, -7.0)]);
        }
        ToolbarIcon::Live => {
            line(&[(0.0, -7.0), (0.0, 3.0)]);
            line(&[(-5.0, -2.0), (0.0, 3.0), (5.0, -2.0)]);
            line(&[(-6.0, 7.0), (6.0, 7.0)]);
        }
        ToolbarIcon::Freeze => {
            line(&[(-3.0, -6.0), (-3.0, 6.0)]);
            line(&[(3.0, -6.0), (3.0, 6.0)]);
        }
        ToolbarIcon::Resume => line(&[(-4.0, -6.0), (6.0, 0.0), (-4.0, 6.0), (-4.0, -6.0)]),
        ToolbarIcon::Filter | ToolbarIcon::ActiveFilter => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (2.0, 0.0),
                (2.0, 5.0),
                (-2.0, 7.0),
                (-2.0, 0.0),
                (-7.0, -6.0),
            ]);
            if matches!(icon, ToolbarIcon::ActiveFilter) {
                painter.circle_filled(point((7.0, 6.0)), 2.0, stroke.color);
            }
        }
        ToolbarIcon::Columns | ToolbarIcon::SidePane => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (7.0, 6.0),
                (-7.0, 6.0),
                (-7.0, -6.0),
            ]);
            if matches!(icon, ToolbarIcon::Columns) {
                line(&[(-2.0, -6.0), (-2.0, 6.0)]);
                line(&[(2.0, -6.0), (2.0, 6.0)]);
            } else {
                line(&[(-2.0, -6.0), (-2.0, 6.0)]);
                line(&[(-6.0, -3.0), (-4.0, -3.0)]);
                line(&[(-6.0, 0.0), (-4.0, 0.0)]);
                line(&[(-6.0, 3.0), (-4.0, 3.0)]);
            }
        }
        ToolbarIcon::Export => {
            line(&[(0.0, -7.0), (0.0, 2.0)]);
            line(&[(-4.0, -2.0), (0.0, 2.0), (4.0, -2.0)]);
            line(&[(-7.0, 2.0), (-7.0, 7.0), (7.0, 7.0), (7.0, 2.0)]);
        }
        ToolbarIcon::Apply => line(&[(-6.0, 0.0), (-2.0, 4.0), (6.0, -5.0)]),
        ToolbarIcon::Save => {
            line(&[
                (-7.0, -7.0),
                (4.0, -7.0),
                (7.0, -4.0),
                (7.0, 7.0),
                (-7.0, 7.0),
                (-7.0, -7.0),
            ]);
            line(&[(-4.0, -7.0), (-4.0, -2.0), (3.0, -2.0), (3.0, -7.0)]);
            line(&[(-4.0, 7.0), (-4.0, 2.0), (4.0, 2.0), (4.0, 7.0)]);
        }
        ToolbarIcon::ClearFilter => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (1.0, 0.0),
                (1.0, 5.0),
                (-3.0, 7.0),
                (-3.0, 0.0),
                (-7.0, -6.0),
            ]);
            line(&[(4.0, 1.0), (8.0, 5.0)]);
            line(&[(8.0, 1.0), (4.0, 5.0)]);
        }
    }
    response
        .on_hover_text(tooltip)
        .on_disabled_hover_text(tooltip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_buttons_keep_geometry_across_labels_and_states() {
        let context = egui::Context::default();
        let _ = context.run_ui(egui::RawInput::default(), |ui| {
            ui.horizontal(|ui| {
                let plain = toolbar_icon(
                    ui,
                    ToolbarIcon::Filter,
                    "Filters",
                    "Open",
                    Some(false),
                    true,
                );
                let active = toolbar_icon(
                    ui,
                    ToolbarIcon::ActiveFilter,
                    "Filters (123 active)",
                    "Close",
                    Some(true),
                    true,
                );
                let disabled = toolbar_icon(
                    ui,
                    ToolbarIcon::Refresh,
                    "Refresh search",
                    "Not available",
                    None,
                    false,
                );
                assert_eq!(plain.rect.size(), active.rect.size());
                assert_eq!(plain.rect.size(), disabled.rect.size());
                assert!(plain.rect.width() >= 24.0);
                assert!(!disabled.enabled());
            });
        });
    }
}
