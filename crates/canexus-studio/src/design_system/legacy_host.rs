//! Qualified pre-V2 appearance for the legacy docking host.
//!
//! This temporary compatibility projection preserves the existing desktop
//! geometry and palette until the Craft-next host passes native parity.
//! New components must use the canonical Stitch V2 tokens instead.

use eframe::egui::{self, Color32};

/// Builds the same theme for the root and all native viewports.
fn visuals(theme: egui::Theme) -> egui::Visuals {
    let color = Color32::from_rgb;
    match theme {
        egui::Theme::Dark => {
            let mut dark = egui::Visuals::dark();
            dark.panel_fill = color(11, 18, 26);
            dark.window_fill = color(16, 28, 39);
            dark.faint_bg_color = color(21, 37, 50);
            dark.extreme_bg_color = color(16, 28, 39);
            dark.widgets.inactive.weak_bg_fill = color(21, 37, 50);
            dark.widgets.hovered.weak_bg_fill = color(29, 51, 66);
            dark.selection.bg_fill = color(29, 51, 66);
            dark.selection.stroke.color = color(37, 211, 191);
            dark.override_text_color = Some(color(232, 242, 247));
            dark.weak_text_color = Some(color(152, 175, 190));
            dark.hyperlink_color = color(105, 191, 245);
            dark.warn_fg_color = color(255, 195, 107);
            dark.error_fg_color = color(255, 116, 136);
            dark
        }
        egui::Theme::Light => {
            let mut light = egui::Visuals::light();
            light.panel_fill = color(244, 247, 250);
            light.window_fill = color(255, 255, 255);
            light.faint_bg_color = color(235, 240, 245);
            light.extreme_bg_color = color(255, 255, 255);
            light.widgets.noninteractive.bg_fill = color(235, 240, 245);
            light.widgets.noninteractive.bg_stroke.color = color(186, 199, 210);
            light.widgets.noninteractive.fg_stroke.color = color(32, 45, 59);
            light.widgets.inactive.weak_bg_fill = color(226, 234, 241);
            light.widgets.inactive.fg_stroke.color = color(32, 45, 59);
            light.widgets.hovered.weak_bg_fill = color(211, 226, 239);
            light.selection.bg_fill = color(190, 223, 242);
            light.selection.stroke.color = color(16, 74, 105);
            light.override_text_color = Some(color(23, 42, 56));
            light.weak_text_color = Some(color(81, 104, 121));
            light.hyperlink_color = color(23, 108, 176);
            light.warn_fg_color = color(138, 80, 0);
            light.error_fg_color = color(177, 39, 67);
            light
        }
    }
}

/// Installs both palettes without overriding the user's System/Light/Dark choice.
pub fn configure_theme(ctx: &egui::Context) {
    ctx.set_visuals_of(egui::Theme::Dark, visuals(egui::Theme::Dark));
    ctx.set_visuals_of(egui::Theme::Light, visuals(egui::Theme::Light));
}

/// Semantic positive state, always paired with a meaningful text label.
pub fn success_color(visuals: &egui::Visuals) -> Color32 {
    if visuals.dark_mode {
        Color32::from_rgb(76, 214, 161)
    } else {
        Color32::from_rgb(23, 117, 78)
    }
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
    fn legacy_theme_install_preserves_toolkit_interaction_geometry() {
        let context = egui::Context::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let before = context.style_of(theme);
            configure_theme(&context);
            let after = context.style_of(theme);
            assert_eq!(before.spacing, after.spacing);
            assert_eq!(before.text_styles, after.text_styles);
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
