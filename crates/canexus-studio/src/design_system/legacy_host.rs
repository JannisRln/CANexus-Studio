//! Appearance of the legacy docking host.
//!
//! The host keeps the qualified toolkit geometry until the Craft-next host
//! passes native parity. Its colours are the Stitch V2 tokens, so that the
//! docking area and the V2 components in it share one neutral background
//! (DEV-DEC-091). New components use the canonical design system instead.

use eframe::egui::{self, Color32};

use super::theme_tokens;

/// Builds the same theme for the root and all native viewports.
fn visuals(theme: egui::Theme) -> egui::Visuals {
    let t = theme_tokens(theme);
    let mut v = match theme {
        egui::Theme::Dark => egui::Visuals::dark(),
        egui::Theme::Light => egui::Visuals::light(),
    };
    v.panel_fill = t.surface;
    v.window_fill = t.surface_container_low;
    v.extreme_bg_color = t.surface_container_lowest;
    v.faint_bg_color = t.surface_container;
    v.widgets.noninteractive.bg_fill = t.surface_container;
    v.widgets.noninteractive.bg_stroke.color = t.outline_variant;
    v.widgets.noninteractive.fg_stroke.color = t.on_surface;
    v.widgets.inactive.weak_bg_fill = t.surface_container;
    v.widgets.inactive.fg_stroke.color = t.on_surface;
    v.widgets.hovered.weak_bg_fill = t.surface_container_high;
    v.selection.bg_fill = t.surface_container_high;
    v.selection.stroke.color = t.primary;
    v.override_text_color = Some(t.on_surface);
    v.weak_text_color = Some(t.on_surface_variant);
    v.hyperlink_color = t.primary;
    v.warn_fg_color = t.warning;
    v.error_fg_color = t.error;
    v
}

/// Installs both palettes without overriding the user's System/Light/Dark choice.
pub fn configure_theme(ctx: &egui::Context) {
    ctx.set_visuals_of(egui::Theme::Dark, visuals(egui::Theme::Dark));
    ctx.set_visuals_of(egui::Theme::Light, visuals(egui::Theme::Light));
}

/// Semantic positive state, always paired with a meaningful text label.
pub fn success_color(visuals: &egui::Visuals) -> Color32 {
    super::success_color(visuals)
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
