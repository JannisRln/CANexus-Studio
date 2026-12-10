//! Shared desktop theme and semantic status colors.
//!
//! The application and native component showcase use the same palettes. The
//! values below preserve the existing native appearance; they are not yet
//! qualified against Design Reference V2.

use eframe::egui::{self, Color32};

/// Semantic palette shared by the desktop and component showcase.
struct ThemeTokens {
    panel: Color32,
    window: Color32,
    subtle_surface: Color32,
    control_surface: Color32,
    hover_surface: Color32,
    selection: Color32,
    selection_outline: Color32,
    text: Color32,
    muted_text: Color32,
    link: Color32,
    warning: Color32,
    error: Color32,
    success: Color32,
    control_outline: Option<Color32>,
    control_text: Option<Color32>,
}

fn theme_tokens(theme: egui::Theme) -> ThemeTokens {
    let color = Color32::from_rgb;
    match theme {
        egui::Theme::Dark => ThemeTokens {
            panel: color(11, 18, 26),
            window: color(16, 28, 39),
            subtle_surface: color(21, 37, 50),
            control_surface: color(21, 37, 50),
            hover_surface: color(29, 51, 66),
            selection: color(29, 51, 66),
            selection_outline: color(37, 211, 191),
            text: color(232, 242, 247),
            muted_text: color(152, 175, 190),
            link: color(105, 191, 245),
            warning: color(255, 195, 107),
            error: color(255, 116, 136),
            success: color(76, 214, 161),
            control_outline: None,
            control_text: None,
        },
        egui::Theme::Light => ThemeTokens {
            panel: color(244, 247, 250),
            window: color(255, 255, 255),
            subtle_surface: color(235, 240, 245),
            control_surface: color(226, 234, 241),
            hover_surface: color(211, 226, 239),
            selection: color(190, 223, 242),
            selection_outline: color(16, 74, 105),
            text: color(23, 42, 56),
            muted_text: color(81, 104, 121),
            link: color(23, 108, 176),
            warning: color(138, 80, 0),
            error: color(177, 39, 67),
            success: color(23, 117, 78),
            control_outline: Some(color(186, 199, 210)),
            control_text: Some(color(32, 45, 59)),
        },
    }
}

/// Builds the same theme for the root and all native viewports.
fn visuals(theme: egui::Theme) -> egui::Visuals {
    let tokens = theme_tokens(theme);
    let mut visuals = match theme {
        egui::Theme::Dark => egui::Visuals::dark(),
        egui::Theme::Light => egui::Visuals::light(),
    };
    visuals.panel_fill = tokens.panel;
    visuals.window_fill = tokens.window;
    visuals.faint_bg_color = tokens.subtle_surface;
    visuals.extreme_bg_color = tokens.window;
    visuals.widgets.inactive.weak_bg_fill = tokens.control_surface;
    visuals.widgets.hovered.weak_bg_fill = tokens.hover_surface;
    visuals.selection.bg_fill = tokens.selection;
    visuals.selection.stroke.color = tokens.selection_outline;
    visuals.override_text_color = Some(tokens.text);
    visuals.weak_text_color = Some(tokens.muted_text);
    visuals.hyperlink_color = tokens.link;
    visuals.warn_fg_color = tokens.warning;
    visuals.error_fg_color = tokens.error;
    if let Some(outline) = tokens.control_outline {
        visuals.widgets.noninteractive.bg_fill = tokens.subtle_surface;
        visuals.widgets.noninteractive.bg_stroke.color = outline;
    }
    if let Some(text) = tokens.control_text {
        visuals.widgets.noninteractive.fg_stroke.color = text;
        visuals.widgets.inactive.fg_stroke.color = text;
    }
    visuals
}

/// Installs both palettes without overriding the user's System/Light/Dark choice.
pub(crate) fn configure_theme(ctx: &egui::Context) {
    ctx.set_visuals_of(egui::Theme::Dark, visuals(egui::Theme::Dark));
    ctx.set_visuals_of(egui::Theme::Light, visuals(egui::Theme::Light));
}

/// Semantic positive state, always paired with a meaningful text label.
pub(crate) fn success_color(visuals: &egui::Visuals) -> Color32 {
    let theme = if visuals.dark_mode {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    theme_tokens(theme).success
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color32) -> f64 {
        let linear = |channel: u8| {
            let value = f64::from(channel) / 255.0;
            if value <= 0.04045 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
    }

    fn contrast(a: Color32, b: Color32) -> f64 {
        let a = luminance(a);
        let b = luminance(b);
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn semantic_text_contrasts_with_normal_panel_surfaces() {
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let v = visuals(theme);
            for foreground in [
                v.override_text_color.unwrap(),
                v.weak_text_color.unwrap(),
                v.hyperlink_color,
                v.warn_fg_color,
                v.error_fg_color,
                success_color(&v),
            ] {
                for background in [v.panel_fill, v.window_fill, v.faint_bg_color] {
                    assert!(contrast(foreground, background) >= 4.5);
                }
            }
        }
    }

    #[test]
    fn primary_text_contrasts_with_interactive_surfaces() {
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let v = visuals(theme);
            let text = v.override_text_color.unwrap();
            for background in [
                v.widgets.inactive.weak_bg_fill,
                v.widgets.hovered.weak_bg_fill,
                v.selection.bg_fill,
            ] {
                assert!(contrast(text, background) >= 4.5);
            }
        }
    }

    #[test]
    fn native_visuals_use_shared_semantic_tokens() {
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let tokens = theme_tokens(theme);
            let v = visuals(theme);
            assert_eq!(v.panel_fill, tokens.panel);
            assert_eq!(v.window_fill, tokens.window);
            assert_eq!(v.faint_bg_color, tokens.subtle_surface);
            assert_eq!(v.extreme_bg_color, tokens.window);
            assert_eq!(v.widgets.inactive.weak_bg_fill, tokens.control_surface);
            assert_eq!(v.widgets.hovered.weak_bg_fill, tokens.hover_surface);
            assert_eq!(v.selection.bg_fill, tokens.selection);
            assert_eq!(v.selection.stroke.color, tokens.selection_outline);
            assert_eq!(v.override_text_color, Some(tokens.text));
            assert_eq!(v.weak_text_color, Some(tokens.muted_text));
            assert_eq!(v.hyperlink_color, tokens.link);
            assert_eq!(v.warn_fg_color, tokens.warning);
            assert_eq!(v.error_fg_color, tokens.error);
            assert_eq!(success_color(&v), tokens.success);
        }
    }

    #[test]
    fn palettes_keep_opaque_surfaces_and_distinct_theme_identity() {
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let v = visuals(theme);
            assert_eq!(v.dark_mode, theme == egui::Theme::Dark);
            assert_eq!(v.panel_fill.a(), 255);
            assert_eq!(v.window_fill.a(), 255);
        }
    }
}
