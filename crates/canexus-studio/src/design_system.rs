//! Native projection of the Stitch V2 design tokens.
//!
//! The embedded JSON is parsed once; rendering uses typed colors and metrics.

use std::sync::OnceLock;

use eframe::egui::{self, Color32};
use serde_json::Value;

const SOURCE: &str = include_str!("../../../docs/design/design-tokens.json");

#[derive(Clone, Copy)]
struct ThemeTokens {
    panel: Color32,
    window: Color32,
    canvas: Color32,
    chrome: Color32,
    hover: Color32,
    text: Color32,
    muted: Color32,
    primary: Color32,
    outline: Color32,
    separator: Color32,
    warning: Color32,
    error: Color32,
    success: Color32,
}

impl ThemeTokens {
    fn read(value: &Value) -> Self {
        let c = |key: &str| color(&value[key]);
        Self {
            panel: c("surface"),
            window: c("surface-container-highest"),
            canvas: c("surface-container-lowest"),
            chrome: c("surface-container"),
            hover: c("surface-container-high"),
            text: c("on-surface"),
            muted: c("on-surface-variant"),
            primary: c("primary"),
            outline: c("outline"),
            separator: c("outline-variant"),
            warning: c("warning"),
            error: c("error"),
            success: c("success"),
        }
    }
}

/// Logical point metrics; the viewport applies display scaling once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DensityMetrics {
    pub(crate) table_row: f32,
    pub(crate) widget_title: f32,
    pub(crate) global_toolbar: f32,
    pub(crate) widget_toolbar: f32,
    pub(crate) control: f32,
    pub(crate) icon: f32,
    pub(crate) pane_padding: [f32; 2],
}

impl DensityMetrics {
    fn read(value: &Value) -> Self {
        let n = |key: &str| number(&value[key]);
        let metrics = Self {
            table_row: n("table_row"),
            widget_title: n("widget_title"),
            global_toolbar: n("global_toolbar"),
            widget_toolbar: n("widget_toolbar"),
            control: n("control"),
            icon: n("icon"),
            pane_padding: [
                number(&value["pane_padding"][0]),
                number(&value["pane_padding"][1]),
            ],
        };
        assert!(metrics.table_row < metrics.widget_toolbar);
        assert!(metrics.widget_title <= metrics.global_toolbar);
        metrics
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Density {
    #[default]
    Compact,
    Comfortable,
}

impl Density {
    /// Returns the canonical profile, in logical points.
    pub(crate) fn metrics(self) -> DensityMetrics {
        match self {
            Self::Compact => tokens().compact,
            Self::Comfortable => tokens().comfortable,
        }
    }
}

struct NativeTokens {
    light: ThemeTokens,
    dark: ThemeTokens,
    compact: DensityMetrics,
    comfortable: DensityMetrics,
    body: f32,
    button: f32,
    small: f32,
    mono: f32,
    heading: f32,
    gap_x: f32,
    gap_y: f32,
    control_radius: u8,
    overlay_radius: u8,
    signal: [Color32; 6],
    proposed_light_signal: [Color32; 6],
}

fn color(value: &Value) -> Color32 {
    let hex = value
        .as_str()
        .and_then(|s| s.strip_prefix('#'))
        .filter(|s| s.len() == 6)
        .expect("design color must be #RRGGBB");
    let rgb = u32::from_str_radix(hex, 16).expect("design color must be hexadecimal");
    Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn number(value: &Value) -> f32 {
    let value = value.as_f64().expect("design metric must be numeric") as f32;
    assert!(value.is_finite() && value > 0.0);
    value
}

fn points(value: &Value) -> f32 {
    let value: f32 = value
        .as_str()
        .and_then(|s| s.strip_suffix("px"))
        .expect("design length must use logical px units")
        .parse()
        .expect("design length must be numeric");
    assert!(value.is_finite() && value >= 0.0);
    value
}

fn tokens() -> &'static NativeTokens {
    static TOKENS: OnceLock<NativeTokens> = OnceLock::new();
    TOKENS.get_or_init(|| {
        let source: Value = serde_json::from_str(SOURCE).expect("valid embedded design tokens");
        let colors = &source["colors"];
        let typography = &source["typography"];
        let font = |key: &str| points(&typography[key]["fontSize"]);
        let signal_keys = [
            "signal-blue",
            "signal-emerald",
            "signal-amber",
            "signal-magenta",
            "signal-violet",
            "signal-cyan",
        ];
        let signal = signal_keys.map(|key| color(&colors[key]));
        let proposed_light_signal = signal_keys.map(|key| {
            let proposed = &source["proposed_light_signal_overrides"][key];
            if proposed.is_null() {
                color(&colors[key])
            } else {
                color(proposed)
            }
        });
        NativeTokens {
            light: ThemeTokens::read(&colors["light"]),
            dark: ThemeTokens::read(&colors["dark"]),
            compact: DensityMetrics::read(&source["density"]["compact"]),
            comfortable: DensityMetrics::read(&source["density"]["comfortable"]),
            body: font("body-md"),
            button: font("label-md"),
            small: font("label-sm"),
            mono: font("mono-md"),
            heading: font("headline-md"),
            gap_x: points(&source["spacing"]["gutter-xs"]),
            gap_y: points(&source["spacing"]["gutter-2xs"]),
            control_radius: points(&source["rounded"]["DEFAULT"]) as u8,
            overlay_radius: points(&source["rounded"]["md"]) as u8,
            signal,
            proposed_light_signal,
        }
    })
}

fn theme_tokens(theme: egui::Theme) -> ThemeTokens {
    match theme {
        egui::Theme::Light => tokens().light,
        egui::Theme::Dark => tokens().dark,
    }
}

/// Returns a reference hue. Light corrections are explicit previews only.
pub(crate) fn reference_signal_color(slot: usize, preview_light_correction: bool) -> Color32 {
    let palette = if preview_light_correction {
        &tokens().proposed_light_signal
    } else {
        &tokens().signal
    };
    palette[slot % palette.len()]
}

fn visuals(theme: egui::Theme) -> egui::Visuals {
    let t = theme_tokens(theme);
    let mut v = match theme {
        egui::Theme::Dark => egui::Visuals::dark(),
        egui::Theme::Light => egui::Visuals::light(),
    };
    v.panel_fill = t.panel;
    v.window_fill = t.window;
    v.extreme_bg_color = t.canvas;
    v.text_edit_bg_color = Some(t.canvas);
    v.code_bg_color = t.canvas;
    v.faint_bg_color = t.chrome;
    v.override_text_color = Some(t.text);
    v.weak_text_color = Some(t.muted);
    v.hyperlink_color = t.primary;
    v.warn_fg_color = t.warning;
    v.error_fg_color = t.error;
    v.selection.bg_fill = t.hover;
    v.selection.stroke = egui::Stroke::new(1.0, t.primary);
    v.window_stroke = egui::Stroke::new(1.0, t.outline);
    v.window_corner_radius = egui::CornerRadius::same(tokens().overlay_radius);
    v.menu_corner_radius = v.window_corner_radius;
    for (state, fill, border, width) in [
        (&mut v.widgets.noninteractive, t.chrome, t.separator, 1.0),
        (&mut v.widgets.inactive, t.chrome, t.outline, 1.0),
        (&mut v.widgets.hovered, t.hover, t.primary, 1.0),
        (&mut v.widgets.active, t.window, t.primary, 2.0),
        (&mut v.widgets.open, t.hover, t.primary, 1.0),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = egui::Stroke::new(width, border);
        state.fg_stroke = egui::Stroke::new(1.0, t.text);
        state.corner_radius = egui::CornerRadius::same(tokens().control_radius);
        state.expansion = 0.0;
    }
    v
}

fn apply_density(style: &mut egui::Style, density: Density) {
    let profile = density.metrics();
    let t = tokens();
    style.spacing.interact_size.y = profile.control;
    style.spacing.icon_width = profile.icon;
    style.spacing.icon_width_inner = profile.icon * 0.5;
    style.spacing.item_spacing = egui::vec2(t.gap_x, t.gap_y);
    style.spacing.button_padding.x = profile.pane_padding[0];
    style.spacing.window_margin = egui::Margin::same(profile.pane_padding[1] as i8);
    // Keep existing bundled fonts until the candidate families are qualified.
    for (role, font) in [
        (egui::TextStyle::Body, egui::FontId::proportional(t.body)),
        (
            egui::TextStyle::Button,
            egui::FontId::proportional(t.button),
        ),
        (egui::TextStyle::Small, egui::FontId::proportional(t.small)),
        (
            egui::TextStyle::Heading,
            egui::FontId::proportional(t.heading),
        ),
        (egui::TextStyle::Monospace, egui::FontId::monospace(t.mono)),
    ] {
        style.text_styles.insert(role, font);
    }
}

/// Installs both theme styles without overriding the OS/theme preference.
pub(crate) fn configure_theme(ctx: &egui::Context) {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.set_visuals_of(theme, visuals(theme));
    }
    configure_density(ctx, Density::Compact);
}

/// Updates both styles so later OS theme changes preserve density.
pub(crate) fn configure_density(ctx: &egui::Context, density: Density) {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.style_mut_of(theme, |style| apply_density(style, density));
    }
}

/// Returns the density configured on the shared theme styles.
pub(crate) fn current_density(ctx: &egui::Context) -> Density {
    let height = ctx.style_of(egui::Theme::Light).spacing.interact_size.y;
    if height == Density::Comfortable.metrics().control {
        Density::Comfortable
    } else {
        Density::Compact
    }
}

/// Maps shared visual roles and density onto the existing Craft docking chrome.
pub(crate) fn dock_style(ui: &egui::Ui) -> craft_ui::docking::DockStyle {
    let profile = current_density(ui.ctx()).metrics();
    let mut style = craft_ui::docking::DockStyle::from_ui(ui);
    style.tab_height = profile.widget_title;
    style.title_height = profile.widget_title;
    style.icon_size = profile.icon;
    style.tab_background = ui.visuals().faint_bg_color;
    style.active_background = ui.visuals().selection.bg_fill;
    style
}

/// Shared native density selector for production and the component showcase.
pub(crate) fn density_choices(ui: &mut egui::Ui) -> bool {
    let previous = current_density(ui.ctx());
    let mut density = previous;
    ui.selectable_value(&mut density, Density::Compact, "Compact");
    ui.selectable_value(&mut density, Density::Comfortable, "Comfortable");
    if previous != density {
        configure_density(ui.ctx(), density);
        true
    } else {
        false
    }
}

/// Semantic positive state, always paired with a meaningful text label.
pub(crate) fn success_color(visuals: &egui::Visuals) -> Color32 {
    theme_tokens(if visuals.dark_mode {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    })
    .success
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
    fn native_projection_matches_the_embedded_reference() {
        let source: Value = serde_json::from_str(SOURCE).unwrap();
        for (theme, name) in [(egui::Theme::Light, "light"), (egui::Theme::Dark, "dark")] {
            let c = &source["colors"][name];
            let v = visuals(theme);
            assert_eq!(v.dark_mode, theme == egui::Theme::Dark);
            assert_eq!(v.panel_fill, color(&c["surface"]));
            assert_eq!(v.window_fill, color(&c["surface-container-highest"]));
            assert_eq!(v.extreme_bg_color, color(&c["surface-container-lowest"]));
            assert_eq!(v.text_edit_bg_color, Some(v.extreme_bg_color));
            assert_eq!(v.faint_bg_color, color(&c["surface-container"]));
            assert_eq!(
                v.widgets.hovered.bg_fill,
                color(&c["surface-container-high"])
            );
            assert_eq!(v.widgets.active.bg_fill, v.window_fill);
            assert_eq!(v.selection.stroke.color, color(&c["primary"]));
            assert_eq!(v.override_text_color, Some(color(&c["on-surface"])));
            assert_eq!(v.weak_text_color, Some(color(&c["on-surface-variant"])));
            assert_eq!(v.warn_fg_color, color(&c["warning"]));
            assert_eq!(v.error_fg_color, color(&c["error"]));
            assert_eq!(success_color(&v), color(&c["success"]));
        }
    }

    #[test]
    fn semantic_text_and_focus_contrast() {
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
                for background in [
                    v.panel_fill,
                    v.window_fill,
                    v.extreme_bg_color,
                    v.faint_bg_color,
                    v.widgets.inactive.bg_fill,
                    v.widgets.hovered.bg_fill,
                    v.widgets.active.bg_fill,
                    v.selection.bg_fill,
                ] {
                    assert_eq!(background.a(), 255);
                    assert!(contrast(foreground, background) >= 4.5);
                }
            }
            for background in [v.widgets.active.bg_fill, v.panel_fill] {
                assert!(contrast(v.widgets.active.bg_stroke.color, background) >= 3.0);
            }
            assert!(
                contrast(
                    v.widgets.inactive.bg_stroke.color,
                    v.widgets.inactive.bg_fill
                ) >= 3.0
            );
        }
    }

    #[test]
    fn density_changes_both_styles_without_changing_theme_preference() {
        let ctx = egui::Context::default();
        ctx.set_theme(egui::ThemePreference::System);
        configure_theme(&ctx);
        for density in [Density::Compact, Density::Comfortable, Density::Compact] {
            configure_density(&ctx, density);
            let metrics = density.metrics();
            assert!(metrics.table_row < metrics.widget_toolbar);
            assert!(metrics.widget_title <= metrics.global_toolbar);
            for theme in [egui::Theme::Light, egui::Theme::Dark] {
                let style = ctx.style_of(theme);
                assert_eq!(style.spacing.interact_size.y, metrics.control);
                assert_eq!(style.spacing.icon_width, metrics.icon);
                assert_eq!(style.visuals.dark_mode, theme == egui::Theme::Dark);
            }
            assert_eq!(
                ctx.options(|o| o.theme_preference),
                egui::ThemePreference::System
            );
        }
    }

    #[test]
    fn shared_density_selector_and_craft_chrome_match_the_profile() {
        let ctx = egui::Context::default();
        configure_theme(&ctx);
        for density in [Density::Compact, Density::Comfortable] {
            configure_density(&ctx, density);
            assert_eq!(current_density(&ctx), density);
            let metrics = density.metrics();
            for theme in [egui::Theme::Light, egui::Theme::Dark] {
                ctx.set_theme(theme);
                let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                    assert!(!density_choices(ui));
                    let style = dock_style(ui);
                    assert_eq!(style.tab_height, metrics.widget_title);
                    assert_eq!(style.title_height, metrics.widget_title);
                    assert_eq!(style.icon_size, metrics.icon);
                    assert_eq!(style.tab_background, ui.visuals().faint_bg_color);
                    assert_eq!(style.active_background, ui.visuals().selection.bg_fill);
                    assert_eq!(style.accent, ui.visuals().selection.stroke.color);
                });
            }
        }
    }

    #[test]
    fn original_and_proposed_signal_colors_are_distinct() {
        let light = visuals(egui::Theme::Light).extreme_bg_color;
        let dark = visuals(egui::Theme::Dark).extreme_bg_color;
        for index in 0..6 {
            let original = reference_signal_color(index, false);
            let proposed = reference_signal_color(index, true);
            assert!(contrast(original, dark) >= 3.0);
            assert!(contrast(proposed, light) >= 3.0);
            if [1, 2, 5].contains(&index) {
                assert!(contrast(original, light) < 3.0);
                assert_ne!(original, proposed);
            } else {
                assert_eq!(original, proposed);
                assert!(contrast(original, light) >= 3.0);
            }
        }
    }
}
