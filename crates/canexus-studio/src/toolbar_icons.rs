//! Compact, font-independent icons for desktop engineering toolbars.

use eframe::egui;

/// Font-independent toolbar symbols, shared by desktop engineering panels.
#[derive(Clone, Copy)]
pub enum ToolbarIcon {
    Older,
    Newer,
    Refresh,
    Live,
    Freeze,
    Resume,
    Filter,
    ActiveFilter,
    Columns,
    Export,
    Apply,
    Save,
    ClearFilter,
    NewProject,
    OpenProject,
    Start,
    Stop,
    Search,
    Add,
    Close,
    Detach,
    Dock,
    Settings,
    More,
    Warning,
    Error,
    Success,
    Info,
    Plot,
    Tree,
    Properties,
    Plugin,
}

/// A normal egui button with a compact vector icon, stable geometry and an
/// explicit accessible name. Selected buttons retain native focus and state
/// styling; disabled actions still explain why they are unavailable.
pub fn toolbar_icon(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    name: &str,
    tooltip: &str,
    selected: Option<bool>,
    enabled: bool,
) -> egui::Response {
    // The legacy host retains its qualified 24-point minimum. Both Stitch
    // density profiles already meet it; only their icon size varies.
    let size = ui.spacing().interact_size.y.max(24.0);
    let icon_scale = if ui.spacing().interact_size.y >= 24.0 {
        ui.spacing().icon_width / 16.0
    } else {
        1.0
    };
    let button = match selected {
        Some(selected) => egui::Button::selectable(selected, ""),
        None => egui::Button::new(""),
    }
    .min_size(egui::vec2(size, size));
    let response = ui.add_enabled(enabled, button);
    response.clone().accessible_name(name.to_owned());
    let center = response.rect.center();
    let mut color = ui.style().interact(&response).fg_stroke.color;
    if !enabled && ui.is_enabled() {
        color = color.gamma_multiply(ui.visuals().disabled_alpha);
    }
    let stroke = egui::Stroke::new(1.5, color);
    let painter = ui.painter();
    let point = |(x, y): (f32, f32)| center + egui::vec2(x, y) * icon_scale;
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
                painter.circle_filled(point((7.0, 6.0)), 2.0 * icon_scale, stroke.color);
            }
        }
        ToolbarIcon::Columns => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (7.0, 6.0),
                (-7.0, 6.0),
                (-7.0, -6.0),
            ]);
            line(&[(-2.0, -6.0), (-2.0, 6.0)]);
            line(&[(2.0, -6.0), (2.0, 6.0)]);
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
        ToolbarIcon::NewProject => {
            line(&[
                (-5.0, -7.0),
                (2.0, -7.0),
                (5.0, -4.0),
                (5.0, 7.0),
                (-5.0, 7.0),
                (-5.0, -7.0),
            ]);
            line(&[(-3.0, 1.0), (3.0, 1.0)]);
            line(&[(0.0, -2.0), (0.0, 4.0)]);
        }
        ToolbarIcon::OpenProject => {
            line(&[
                (-7.0, 5.0),
                (-7.0, -6.0),
                (-1.0, -6.0),
                (1.0, -3.0),
                (7.0, -3.0),
                (7.0, 5.0),
                (-7.0, 5.0),
            ]);
            line(&[(-7.0, 5.0), (-4.0, -1.0), (7.0, -1.0)]);
        }
        ToolbarIcon::Start => line(&[(-4.0, -6.0), (6.0, 0.0), (-4.0, 6.0), (-4.0, -6.0)]),
        ToolbarIcon::Stop => line(&[
            (-5.0, -5.0),
            (5.0, -5.0),
            (5.0, 5.0),
            (-5.0, 5.0),
            (-5.0, -5.0),
        ]),
        ToolbarIcon::Search => {
            painter.circle_stroke(point((-2.0, -2.0)), 4.5 * icon_scale, stroke);
            line(&[(1.0, 1.0), (6.0, 6.0)]);
        }
        ToolbarIcon::Add => {
            line(&[(-6.0, 0.0), (6.0, 0.0)]);
            line(&[(0.0, -6.0), (0.0, 6.0)]);
        }
        ToolbarIcon::Close => {
            line(&[(-5.0, -5.0), (5.0, 5.0)]);
            line(&[(5.0, -5.0), (-5.0, 5.0)]);
        }
        ToolbarIcon::Detach => {
            line(&[
                (-1.0, -6.0),
                (-6.0, -6.0),
                (-6.0, 6.0),
                (6.0, 6.0),
                (6.0, 1.0),
            ]);
            line(&[(-1.0, 1.0), (6.0, -6.0)]);
            line(&[(1.0, -6.0), (6.0, -6.0), (6.0, -1.0)]);
        }
        ToolbarIcon::Dock => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (7.0, 6.0),
                (-7.0, 6.0),
                (-7.0, -6.0),
            ]);
            line(&[(-1.0, -6.0), (-1.0, 6.0)]);
            line(&[(5.0, 0.0), (1.0, 0.0), (3.0, -2.0)]);
            line(&[(1.0, 0.0), (3.0, 2.0)]);
        }
        ToolbarIcon::Settings | ToolbarIcon::Properties => {
            for (y, x) in [(-5.0, -2.0), (0.0, 3.0), (5.0, -3.0)] {
                line(&[(-6.0, y), (6.0, y)]);
                painter.circle_filled(point((x, y)), 2.0 * icon_scale, stroke.color);
            }
        }
        ToolbarIcon::More => {
            for x in [-5.0, 0.0, 5.0] {
                painter.circle_filled(point((x, 0.0)), 1.2 * icon_scale, stroke.color);
            }
        }
        ToolbarIcon::Warning => {
            line(&[(0.0, -7.0), (7.0, 6.0), (-7.0, 6.0), (0.0, -7.0)]);
            line(&[(0.0, -2.0), (0.0, 1.0)]);
            painter.circle_filled(point((0.0, 3.5)), icon_scale, stroke.color);
        }
        ToolbarIcon::Error | ToolbarIcon::Success | ToolbarIcon::Info => {
            painter.circle_stroke(center, 6.5 * icon_scale, stroke);
            match icon {
                ToolbarIcon::Success => line(&[(-3.5, 0.0), (-1.0, 2.5), (3.5, -2.5)]),
                ToolbarIcon::Error => {
                    line(&[(0.0, -3.0), (0.0, 1.0)]);
                    painter.circle_filled(point((0.0, 3.5)), icon_scale, stroke.color);
                }
                _ => {
                    painter.circle_filled(point((0.0, -3.0)), icon_scale, stroke.color);
                    line(&[(0.0, -0.5), (0.0, 3.5)]);
                }
            }
        }
        ToolbarIcon::Plot => {
            line(&[(-7.0, 5.0), (-7.0, -6.0)]);
            line(&[(-7.0, 5.0), (7.0, 5.0)]);
            line(&[(-5.0, 2.0), (-2.0, -2.0), (1.0, 1.0), (6.0, -5.0)]);
        }
        ToolbarIcon::Tree => {
            line(&[(-5.0, -6.0), (-5.0, 6.0), (4.0, 6.0)]);
            line(&[(-5.0, 0.0), (4.0, 0.0)]);
            for y in [0.0, 6.0] {
                painter.circle_filled(point((5.0, y)), 1.5 * icon_scale, stroke.color);
            }
        }
        ToolbarIcon::Plugin => {
            line(&[
                (-5.0, -5.0),
                (-1.0, -5.0),
                (-1.0, -7.0),
                (3.0, -7.0),
                (3.0, -5.0),
                (5.0, -5.0),
                (5.0, -1.0),
                (7.0, -1.0),
                (7.0, 3.0),
                (5.0, 3.0),
                (5.0, 6.0),
                (-5.0, 6.0),
                (-5.0, -5.0),
            ]);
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
        crate::design_system::configure_theme(&context);
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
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
        output.textures_delta.clear();
    }
}
