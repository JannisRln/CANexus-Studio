//! Native projection of the Stitch V2 design tokens.
//!
//! The embedded JSON is parsed once; rendering uses typed colors and metrics.

use std::sync::OnceLock;

use eframe::egui::{self, Color32};
use serde_json::Value;

pub mod components;
pub mod craft_next;
pub mod heartbeat;
pub mod legacy_host;
pub mod symbol_search;

const SOURCE: &str = include_str!("../../../docs/design/design-tokens.json");

/// Complete semantic palette for one effective theme, sourced from Stitch V2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemeTokens {
    pub primary: Color32,
    pub on_primary: Color32,
    pub primary_container: Color32,
    pub on_primary_container: Color32,
    pub secondary: Color32,
    pub on_secondary: Color32,
    pub secondary_container: Color32,
    pub on_secondary_container: Color32,
    pub tertiary: Color32,
    pub on_tertiary: Color32,
    pub tertiary_container: Color32,
    pub on_tertiary_container: Color32,
    pub error: Color32,
    pub on_error: Color32,
    pub error_container: Color32,
    pub on_error_container: Color32,
    pub success: Color32,
    pub on_success: Color32,
    pub success_container: Color32,
    pub on_success_container: Color32,
    pub warning: Color32,
    pub on_warning: Color32,
    pub warning_container: Color32,
    pub on_warning_container: Color32,
    pub background: Color32,
    pub on_background: Color32,
    pub surface: Color32,
    pub surface_dim: Color32,
    pub surface_bright: Color32,
    pub surface_container_lowest: Color32,
    pub surface_container_low: Color32,
    pub surface_container: Color32,
    pub surface_container_high: Color32,
    pub surface_container_highest: Color32,
    pub on_surface: Color32,
    pub surface_variant: Color32,
    pub on_surface_variant: Color32,
    pub outline: Color32,
    pub outline_variant: Color32,
    pub inverse_surface: Color32,
    pub inverse_on_surface: Color32,
    pub inverse_primary: Color32,
}

impl ThemeTokens {
    fn read(value: &Value) -> Self {
        let c = |key: &str| color(&value[key]);
        Self {
            primary: c("primary"),
            on_primary: c("on-primary"),
            primary_container: c("primary-container"),
            on_primary_container: c("on-primary-container"),
            secondary: c("secondary"),
            on_secondary: c("on-secondary"),
            secondary_container: c("secondary-container"),
            on_secondary_container: c("on-secondary-container"),
            tertiary: c("tertiary"),
            on_tertiary: c("on-tertiary"),
            tertiary_container: c("tertiary-container"),
            on_tertiary_container: c("on-tertiary-container"),
            error: c("error"),
            on_error: c("on-error"),
            error_container: c("error-container"),
            on_error_container: c("on-error-container"),
            success: c("success"),
            on_success: c("on-success"),
            success_container: c("success-container"),
            on_success_container: c("on-success-container"),
            warning: c("warning"),
            on_warning: c("on-warning"),
            warning_container: c("warning-container"),
            on_warning_container: c("on-warning-container"),
            background: c("background"),
            on_background: c("on-background"),
            surface: c("surface"),
            surface_dim: c("surface-dim"),
            surface_bright: c("surface-bright"),
            surface_container_lowest: c("surface-container-lowest"),
            surface_container_low: c("surface-container-low"),
            surface_container: c("surface-container"),
            surface_container_high: c("surface-container-high"),
            surface_container_highest: c("surface-container-highest"),
            on_surface: c("on-surface"),
            surface_variant: c("surface-variant"),
            on_surface_variant: c("on-surface-variant"),
            outline: c("outline"),
            outline_variant: c("outline-variant"),
            inverse_surface: c("inverse-surface"),
            inverse_on_surface: c("inverse-on-surface"),
            inverse_primary: c("inverse-primary"),
        }
    }
}

/// Logical point metrics; the viewport applies display scaling once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DensityMetrics {
    pub table_row: f32,
    pub widget_title: f32,
    pub global_toolbar: f32,
    pub widget_toolbar: f32,
    pub control: f32,
    pub icon: f32,
    pub pane_padding: [f32; 2],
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
pub enum Density {
    #[default]
    Compact,
    Comfortable,
}

impl Density {
    /// Returns the canonical profile, in logical points.
    pub fn metrics(self) -> DensityMetrics {
        match self {
            Self::Compact => tokens().compact,
            Self::Comfortable => tokens().comfortable,
        }
    }
}

/// A typography reference; native bundled font fallback remains explicit.
#[derive(Debug)]
pub struct TypographyToken {
    pub family: String,
    pub size: f32,
    pub weight: u16,
    pub line_height: f32,
    pub letter_spacing: f32,
}

impl TypographyToken {
    fn read(value: &Value) -> Self {
        Self {
            family: value["fontFamily"]
                .as_str()
                .expect("font family")
                .to_owned(),
            size: points(&value["fontSize"]),
            weight: value["fontWeight"].as_u64().expect("font weight") as u16,
            line_height: points(&value["lineHeight"]),
            letter_spacing: signed_points(&value["letterSpacing"]),
        }
    }
}

/// Typography roles from the reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypographyRole {
    DisplayLg,
    DisplayLgMobile,
    HeadlineMd,
    TitleSm,
    BodyMd,
    BodySm,
    LabelMd,
    LabelSm,
    MonoMd,
    MonoSm,
}

impl TypographyRole {
    /// Returns the canonical token without reparsing the embedded JSON.
    pub fn token(self) -> &'static TypographyToken {
        &tokens().typography[self as usize]
    }
}

impl TypographyRole {
    /// Resolves to the currently qualified bundled proportional or mono family.
    pub fn font(self) -> egui::FontId {
        let size = self.token().size;
        match self {
            Self::MonoMd | Self::MonoSm => egui::FontId::monospace(size),
            _ => egui::FontId::proportional(size),
        }
    }
}

/// Logical spacing roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spacing {
    Gutter2xs,
    GutterXs,
    GutterSm,
    GutterMd,
    GutterLg,
    GutterXl,
    Section,
    PageMargin,
}

impl Spacing {
    /// Returns the canonical token without reparsing the embedded JSON.
    pub fn points(self) -> f32 {
        tokens().spacing[self as usize]
    }
}

/// Logical corner radii; Full is reserved for circular indicators.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Radius {
    None,
    Xs,
    Sm,
    Default,
    Md,
    Lg,
    Full,
}

impl Radius {
    /// Returns the canonical token without reparsing the embedded JSON.
    pub fn points(self) -> f32 {
        tokens().radii[self as usize]
    }
}

impl Radius {
    /// Resolves the reference radius to egui's bounded corner representation.
    pub fn corner(self) -> egui::CornerRadius {
        egui::CornerRadius::same(self.points().min(f32::from(u8::MAX)) as u8)
    }
}

/// Optional motion metadata; never delays command dispatch or drives idle repaint.
#[derive(Debug)]
pub struct MotionToken {
    pub duration_ms: u32,
    pub delay_ms: u32,
    pub timing_function: String,
}

impl MotionToken {
    fn read(value: &Value) -> Self {
        let millis = |key: &str| {
            value[key]
                .as_str()
                .and_then(|s| s.strip_suffix("ms"))
                .expect("motion milliseconds")
                .parse()
                .expect("numeric motion milliseconds")
        };
        Self {
            duration_ms: millis("duration"),
            delay_ms: millis("delay"),
            timing_function: value["timingFunction"]
                .as_str()
                .expect("timing function")
                .to_owned(),
        }
    }
}

/// Optional reference animation roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionRole {
    StateChange,
    SurfaceEnter,
    SurfaceExit,
}

impl MotionRole {
    /// Returns the canonical token without reparsing the embedded JSON.
    pub fn token(self) -> &'static MotionToken {
        &tokens().motion[self as usize]
    }
}

/// Fixed application chrome sizes from DESIGN.md, in logical points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChromeMetrics {
    pub menu_bar: f32,
    pub page_strip: f32,
    pub status_bar: f32,
    pub splitter_hit: f32,
    pub separator: f32,
}

/// Returns shared application chrome sizes, excluding OS-managed window chrome.
pub fn chrome_metrics() -> ChromeMetrics {
    tokens().application_chrome
}

struct NativeTokens {
    light: ThemeTokens,
    dark: ThemeTokens,
    compact: DensityMetrics,
    comfortable: DensityMetrics,
    typography: [TypographyToken; 10],
    spacing: [f32; 8],
    radii: [f32; 7],
    motion: [MotionToken; 3],
    application_chrome: ChromeMetrics,
    signal: [Color32; 6],
    light_signal: [Color32; 6],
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

fn signed_points(value: &Value) -> f32 {
    let value: f32 = value
        .as_str()
        .and_then(|s| s.strip_suffix("px"))
        .expect("design length must use logical px units")
        .parse()
        .expect("design length must be numeric");
    assert!(value.is_finite());
    value
}

fn points(value: &Value) -> f32 {
    let value = signed_points(value);
    assert!(value >= 0.0);
    value
}

fn tokens() -> &'static NativeTokens {
    static TOKENS: OnceLock<NativeTokens> = OnceLock::new();
    TOKENS.get_or_init(|| {
        let source: Value = serde_json::from_str(SOURCE).expect("valid embedded design tokens");
        let colors = &source["colors"];
        let typography = &source["typography"];
        let chrome = &source["native_chrome"];
        let signal_keys = [
            "signal-blue",
            "signal-emerald",
            "signal-amber",
            "signal-magenta",
            "signal-violet",
            "signal-cyan",
        ];
        let signal = signal_keys.map(|key| color(&colors[key]));
        let light_signal = signal_keys.map(|key| {
            let light = &source["light_signal_overrides"][key];
            if light.is_null() {
                color(&colors[key])
            } else {
                color(light)
            }
        });
        NativeTokens {
            light: ThemeTokens::read(&colors["light"]),
            dark: ThemeTokens::read(&colors["dark"]),
            compact: DensityMetrics::read(&source["density"]["compact"]),
            comfortable: DensityMetrics::read(&source["density"]["comfortable"]),
            typography: [
                TypographyToken::read(&typography["display-lg"]),
                TypographyToken::read(&typography["display-lg-mobile"]),
                TypographyToken::read(&typography["headline-md"]),
                TypographyToken::read(&typography["title-sm"]),
                TypographyToken::read(&typography["body-md"]),
                TypographyToken::read(&typography["body-sm"]),
                TypographyToken::read(&typography["label-md"]),
                TypographyToken::read(&typography["label-sm"]),
                TypographyToken::read(&typography["mono-md"]),
                TypographyToken::read(&typography["mono-sm"]),
            ],
            spacing: [
                points(&source["spacing"]["gutter-2xs"]),
                points(&source["spacing"]["gutter-xs"]),
                points(&source["spacing"]["gutter-sm"]),
                points(&source["spacing"]["gutter-md"]),
                points(&source["spacing"]["gutter-lg"]),
                points(&source["spacing"]["gutter-xl"]),
                points(&source["spacing"]["section"]),
                points(&source["spacing"]["page-margin"]),
            ],
            radii: [
                points(&source["rounded"]["none"]),
                points(&source["rounded"]["xs"]),
                points(&source["rounded"]["sm"]),
                points(&source["rounded"]["DEFAULT"]),
                points(&source["rounded"]["md"]),
                points(&source["rounded"]["lg"]),
                points(&source["rounded"]["full"]),
            ],
            motion: [
                MotionToken::read(&source["motion"]["state-change"]),
                MotionToken::read(&source["motion"]["surface-enter"]),
                MotionToken::read(&source["motion"]["surface-exit"]),
            ],
            application_chrome: ChromeMetrics {
                menu_bar: number(&chrome["menu_bar"]),
                page_strip: number(&chrome["page_strip"]),
                status_bar: number(&chrome["status_bar"]),
                splitter_hit: number(&chrome["splitter_hit"]),
                separator: number(&chrome["separator"]),
            },
            signal,
            light_signal,
        }
    })
}

/// Returns the complete palette for a resolved theme.
pub fn theme_tokens(theme: egui::Theme) -> ThemeTokens {
    match theme {
        egui::Theme::Light => tokens().light,
        egui::Theme::Dark => tokens().dark,
    }
}

/// Returns the palette matching the active native visuals.
pub fn theme_for(visuals: &egui::Visuals) -> ThemeTokens {
    theme_tokens(if visuals.dark_mode {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    })
}

/// Returns a reference hue. `light` selects the darker shade of the same hue
/// where the reference lacks contrast on a light background.
pub fn reference_signal_color(slot: usize, light: bool) -> Color32 {
    let palette = if light {
        &tokens().light_signal
    } else {
        &tokens().signal
    };
    palette[slot % palette.len()]
}

/// Non-color encoding for repeated reference signal hues.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignalMarker {
    None,
    Circle,
    Square,
}

impl SignalMarker {
    /// A visible legend description for the non-color encoding.
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Circle => "(circle markers)",
            Self::Square => "(square markers)",
        }
    }
}

/// Theme-resolved production signal presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SignalStyle {
    pub color: Color32,
    pub marker: SignalMarker,
}

/// Resolves the shared production signal palette. A signal keeps its hue and
/// marker when the theme changes.
pub fn signal_style(slot: usize, theme: egui::Theme) -> SignalStyle {
    SignalStyle {
        color: reference_signal_color(slot, theme == egui::Theme::Light),
        marker: match (slot / 6) % 3 {
            0 => SignalMarker::None,
            1 => SignalMarker::Circle,
            _ => SignalMarker::Square,
        },
    }
}

/// Resolves a signal style using the active native theme.
pub fn signal_style_for(slot: usize, visuals: &egui::Visuals) -> SignalStyle {
    signal_style(
        slot,
        if visuals.dark_mode {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        },
    )
}

/// Essential control edges use a neutral role with sufficient surface contrast.
/// The original outline remains available for nonessential separators and chrome.
pub fn control_outline(theme: egui::Theme) -> Color32 {
    let t = theme_tokens(theme);
    match theme {
        egui::Theme::Light => t.outline,
        egui::Theme::Dark => t.on_surface_variant,
    }
}

/// Resolves the essential control edge for the effective native theme.
pub fn control_outline_for(visuals: &egui::Visuals) -> Color32 {
    control_outline(if visuals.dark_mode {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    })
}

fn visuals(theme: egui::Theme) -> egui::Visuals {
    let t = theme_tokens(theme);
    let mut v = match theme {
        egui::Theme::Dark => egui::Visuals::dark(),
        egui::Theme::Light => egui::Visuals::light(),
    };
    v.panel_fill = t.surface;
    v.window_fill = t.surface_container_highest;
    v.extreme_bg_color = t.surface_container_lowest;
    v.text_edit_bg_color = Some(t.surface_container_lowest);
    v.code_bg_color = t.surface_container_lowest;
    v.faint_bg_color = t.surface_container;
    v.override_text_color = Some(t.on_surface);
    v.weak_text_color = Some(t.on_surface_variant);
    v.hyperlink_color = t.primary;
    v.warn_fg_color = t.warning;
    v.error_fg_color = t.error;
    v.selection.bg_fill = t.surface_container_high;
    v.selection.stroke = egui::Stroke::new(1.0, t.primary);
    v.window_stroke = egui::Stroke::new(1.0, t.outline);
    v.window_corner_radius = Radius::Md.corner();
    v.menu_corner_radius = v.window_corner_radius;
    for (state, fill, border, width) in [
        (
            &mut v.widgets.noninteractive,
            t.surface_container,
            t.outline_variant,
            1.0,
        ),
        (
            &mut v.widgets.inactive,
            t.surface_container,
            control_outline(theme),
            1.0,
        ),
        (
            &mut v.widgets.hovered,
            t.surface_container_high,
            t.primary,
            1.0,
        ),
        (
            &mut v.widgets.active,
            t.surface_container_highest,
            t.primary,
            2.0,
        ),
        (
            &mut v.widgets.open,
            t.surface_container_high,
            t.primary,
            1.0,
        ),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = egui::Stroke::new(width, border);
        state.fg_stroke = egui::Stroke::new(1.0, t.on_surface);
        state.corner_radius = Radius::Default.corner();
        state.expansion = 0.0;
    }
    v
}

fn apply_density(style: &mut egui::Style, density: Density) {
    let profile = density.metrics();
    style.spacing.interact_size.y = profile.control;
    style.spacing.icon_width = profile.icon;
    style.spacing.icon_width_inner = profile.icon * 0.5;
    style.spacing.item_spacing =
        egui::vec2(Spacing::GutterXs.points(), Spacing::Gutter2xs.points());
    style.spacing.button_padding.x = profile.pane_padding[0];
    style.spacing.window_margin = egui::Margin::same(profile.pane_padding[1] as i8);
    // Keep existing bundled fonts until the candidate families are qualified.
    for (role, reference) in [
        (egui::TextStyle::Body, TypographyRole::BodyMd),
        (egui::TextStyle::Button, TypographyRole::LabelMd),
        (egui::TextStyle::Small, TypographyRole::LabelSm),
        (egui::TextStyle::Heading, TypographyRole::HeadlineMd),
        (egui::TextStyle::Monospace, TypographyRole::MonoMd),
    ] {
        style.text_styles.insert(role, reference.font());
    }
}

/// Applies the canonical native appearance to a migrated UI subtree.
/// The qualified legacy host, other viewports and global styles remain unchanged.
pub fn native_scope<R>(
    ui: &mut egui::Ui,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let theme = if ui.visuals().dark_mode {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    let density = current_density(ui.ctx());
    ui.scope(|ui| {
        let style = ui.style_mut();
        style.visuals = visuals(theme);
        apply_density(style, density);
        contents(ui)
    })
}

/// Installs both theme styles without overriding the OS/theme preference.
pub fn configure_theme(ctx: &egui::Context) {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.set_visuals_of(theme, visuals(theme));
    }
    configure_density(ctx, Density::Compact);
}

/// Updates both styles so later OS theme changes preserve density.
pub fn configure_density(ctx: &egui::Context, density: Density) {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.style_mut_of(theme, |style| apply_density(style, density));
    }
}

/// Returns the density configured on the shared theme styles.
pub fn current_density(ctx: &egui::Context) -> Density {
    let height = ctx.style_of(egui::Theme::Light).spacing.interact_size.y;
    if height == Density::Comfortable.metrics().control {
        Density::Comfortable
    } else {
        Density::Compact
    }
}

/// Text and control sizes a user can choose, in percent.
pub const TEXT_SCALES: [u16; 7] = [90, 100, 110, 125, 150, 175, 200];

fn text_scale_id() -> egui::Id {
    egui::Id::unique("canexus-text-scale")
}

/// Sets the size of text and controls in percent, within the offered range.
/// The windows take it over with the next frame.
pub fn set_text_scale(ctx: &egui::Context, percent: u16) {
    let [least, .., most] = TEXT_SCALES;
    ctx.data_mut(|data| data.insert_temp(text_scale_id(), percent.clamp(least, most)));
    ctx.request_repaint();
}

/// Size of text and controls in percent.
pub fn text_scale_percent(ctx: &egui::Context) -> u16 {
    ctx.data(|data| data.get_temp(text_scale_id()))
        .unwrap_or(100)
}

/// Menu of the sizes; true if another one was chosen.
pub fn text_scale_choices(ui: &mut egui::Ui) -> bool {
    let previous = text_scale_percent(ui.ctx());
    let mut percent = previous;
    for scale in TEXT_SCALES {
        ui.selectable_value(&mut percent, scale, format!("{scale} %"));
    }
    if percent != previous {
        set_text_scale(ui.ctx(), percent);
    }
    percent != previous
}

/// Ctrl/Cmd with plus and minus for the next size, with 0 for the native one.
/// True if the size changed.
pub fn text_scale_keys(ctx: &egui::Context) -> bool {
    let previous = text_scale_percent(ctx);
    let pressed = |key| ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, key));
    let larger = pressed(egui::Key::Plus) || pressed(egui::Key::Equals);
    let next = if pressed(egui::Key::Num0) {
        Some(100)
    } else if larger {
        TEXT_SCALES.into_iter().find(|scale| *scale > previous)
    } else if pressed(egui::Key::Minus) {
        TEXT_SCALES
            .into_iter()
            .rev()
            .find(|scale| *scale < previous)
    } else {
        None
    };
    match next.filter(|next| *next != previous) {
        Some(next) => {
            set_text_scale(ctx, next);
            true
        }
        None => false,
    }
}

/// Size of text and controls as a factor of the native one.
pub fn text_scale(ctx: &egui::Context) -> f32 {
    f32::from(text_scale_percent(ctx)) / 100.0
}

/// Maps shared visual roles and density onto the existing Craft docking chrome.
pub fn dock_style(ui: &egui::Ui) -> craft_ui::docking::DockStyle {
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
pub fn density_choices(ui: &mut egui::Ui) -> bool {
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
pub fn success_color(visuals: &egui::Visuals) -> Color32 {
    theme_for(visuals).success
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
    fn reference_roles_and_chrome_are_complete() {
        let source: Value = serde_json::from_str(SOURCE).unwrap();
        for (theme, name) in [(egui::Theme::Light, "light"), (egui::Theme::Dark, "dark")] {
            let palette = theme_tokens(theme);
            let reference = &source["colors"][name];
            assert_eq!(palette.primary, color(&reference["primary"]));
            assert_eq!(palette.on_primary, color(&reference["on-primary"]));
            assert_eq!(
                palette.primary_container,
                color(&reference["primary-container"])
            );
            assert_eq!(
                palette.on_primary_container,
                color(&reference["on-primary-container"])
            );
            assert_eq!(palette.secondary, color(&reference["secondary"]));
            assert_eq!(palette.on_secondary, color(&reference["on-secondary"]));
            assert_eq!(
                palette.secondary_container,
                color(&reference["secondary-container"])
            );
            assert_eq!(
                palette.on_secondary_container,
                color(&reference["on-secondary-container"])
            );
            assert_eq!(palette.tertiary, color(&reference["tertiary"]));
            assert_eq!(palette.on_tertiary, color(&reference["on-tertiary"]));
            assert_eq!(
                palette.tertiary_container,
                color(&reference["tertiary-container"])
            );
            assert_eq!(
                palette.on_tertiary_container,
                color(&reference["on-tertiary-container"])
            );
            assert_eq!(palette.error, color(&reference["error"]));
            assert_eq!(palette.on_error, color(&reference["on-error"]));
            assert_eq!(
                palette.error_container,
                color(&reference["error-container"])
            );
            assert_eq!(
                palette.on_error_container,
                color(&reference["on-error-container"])
            );
            assert_eq!(palette.success, color(&reference["success"]));
            assert_eq!(palette.on_success, color(&reference["on-success"]));
            assert_eq!(
                palette.success_container,
                color(&reference["success-container"])
            );
            assert_eq!(
                palette.on_success_container,
                color(&reference["on-success-container"])
            );
            assert_eq!(palette.warning, color(&reference["warning"]));
            assert_eq!(palette.on_warning, color(&reference["on-warning"]));
            assert_eq!(
                palette.warning_container,
                color(&reference["warning-container"])
            );
            assert_eq!(
                palette.on_warning_container,
                color(&reference["on-warning-container"])
            );
            assert_eq!(palette.background, color(&reference["background"]));
            assert_eq!(palette.on_background, color(&reference["on-background"]));
            assert_eq!(palette.surface, color(&reference["surface"]));
            assert_eq!(palette.surface_dim, color(&reference["surface-dim"]));
            assert_eq!(palette.surface_bright, color(&reference["surface-bright"]));
            assert_eq!(
                palette.surface_container_lowest,
                color(&reference["surface-container-lowest"])
            );
            assert_eq!(
                palette.surface_container_low,
                color(&reference["surface-container-low"])
            );
            assert_eq!(
                palette.surface_container,
                color(&reference["surface-container"])
            );
            assert_eq!(
                palette.surface_container_high,
                color(&reference["surface-container-high"])
            );
            assert_eq!(
                palette.surface_container_highest,
                color(&reference["surface-container-highest"])
            );
            assert_eq!(palette.on_surface, color(&reference["on-surface"]));
            assert_eq!(
                palette.surface_variant,
                color(&reference["surface-variant"])
            );
            assert_eq!(
                palette.on_surface_variant,
                color(&reference["on-surface-variant"])
            );
            assert_eq!(palette.outline, color(&reference["outline"]));
            assert_eq!(
                palette.outline_variant,
                color(&reference["outline-variant"])
            );
            assert_eq!(
                palette.inverse_surface,
                color(&reference["inverse-surface"])
            );
            assert_eq!(
                palette.inverse_on_surface,
                color(&reference["inverse-on-surface"])
            );
            assert_eq!(
                palette.inverse_primary,
                color(&reference["inverse-primary"])
            );
        }
        assert_eq!(TypographyRole::MonoMd.token().size, 12.0);
        assert_eq!(TypographyRole::DisplayLg.token().letter_spacing, -0.5);
        assert_eq!(Spacing::GutterMd.points(), 8.0);
        assert_eq!(Radius::Default.points(), 4.0);
        assert_eq!(MotionRole::StateChange.token().duration_ms, 80);
        assert_eq!(chrome_metrics().page_strip, 28.0);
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
    fn essential_control_edges_and_focus_contrast_on_all_neutral_surfaces() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let t = theme_tokens(theme);
            let v = visuals(theme);
            let edge = control_outline(theme);
            assert_eq!(edge, control_outline_for(&v));
            assert_eq!(edge, v.widgets.inactive.bg_stroke.color);
            assert_eq!(v.window_stroke.color, t.outline);
            for background in [
                t.background,
                t.surface,
                t.surface_dim,
                t.surface_bright,
                t.surface_container_lowest,
                t.surface_container_low,
                t.surface_container,
                t.surface_container_high,
                t.surface_container_highest,
            ] {
                assert!(contrast(edge, background) >= 3.0);
                assert!(contrast(v.widgets.active.bg_stroke.color, background) >= 3.0);
            }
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
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    assert!(!density_choices(ui));
                    let style = dock_style(ui);
                    assert_eq!(style.tab_height, metrics.widget_title);
                    assert_eq!(style.title_height, metrics.widget_title);
                    assert_eq!(style.icon_size, metrics.icon);
                    assert_eq!(style.tab_background, ui.visuals().faint_bg_color);
                    assert_eq!(style.active_background, ui.visuals().selection.bg_fill);
                    assert_eq!(style.accent, ui.visuals().selection.stroke.color);
                });
                output.textures_delta.clear();
            }
        }
    }

    #[test]
    fn migrated_native_scope_does_not_change_legacy_host_style() {
        let ctx = egui::Context::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            legacy_host::configure_theme(&ctx);
            ctx.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                configure_density(&ctx, density);
                let before = ctx.style_of(theme);
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let parent_fill = ui.visuals().panel_fill;
                    native_scope(ui, |ui| {
                        assert_eq!(ui.visuals().panel_fill, theme_tokens(theme).surface);
                        assert_eq!(ui.spacing().interact_size.y, density.metrics().control);
                        assert_eq!(ui.spacing().icon_width, density.metrics().icon);
                    });
                    assert_eq!(ui.visuals().panel_fill, parent_fill);
                });
                output.textures_delta.clear();
                assert_eq!(ctx.style_of(theme).visuals, before.visuals);
                assert_eq!(ctx.style_of(theme).spacing, before.spacing);
            }
        }
    }

    #[test]
    fn production_signal_styles_remain_distinct_within_the_selection_limit() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let styles: std::collections::HashSet<_> =
                (0..16).map(|slot| signal_style(slot, theme)).collect();
            assert_eq!(styles.len(), 16);
        }
    }

    #[test]
    fn semantic_container_pairs_meet_text_contrast() {
        use components::StatusKind;

        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let v = visuals(theme);
            for status in [
                StatusKind::Neutral,
                StatusKind::Info,
                StatusKind::Success,
                StatusKind::Warning,
                StatusKind::Error,
            ] {
                let (background, foreground) = status.container(&v);
                assert!(contrast(foreground, background) >= 4.5);
            }
            let t = theme_tokens(theme);
            for (name, background, foreground) in [
                ("background", t.background, t.on_background),
                ("surface", t.surface, t.on_surface),
                ("surface variant", t.surface_variant, t.on_surface_variant),
                ("inverse surface", t.inverse_surface, t.inverse_on_surface),
                ("primary", t.primary, t.on_primary),
                (
                    "primary container",
                    t.primary_container,
                    t.on_primary_container,
                ),
                ("secondary", t.secondary, t.on_secondary),
                (
                    "secondary container",
                    t.secondary_container,
                    t.on_secondary_container,
                ),
                ("tertiary", t.tertiary, t.on_tertiary),
                (
                    "tertiary container",
                    t.tertiary_container,
                    t.on_tertiary_container,
                ),
                ("success", t.success, t.on_success),
                (
                    "success container",
                    t.success_container,
                    t.on_success_container,
                ),
                ("warning", t.warning, t.on_warning),
                (
                    "warning container",
                    t.warning_container,
                    t.on_warning_container,
                ),
                ("error", t.error, t.on_error),
                ("error container", t.error_container, t.on_error_container),
            ] {
                let ratio = contrast(foreground, background);
                assert!(ratio >= 4.5, "{theme:?} {name}: {ratio:.2}:1");
            }
        }
    }

    #[test]
    fn native_typography_preserves_reference_sizes_and_fallback_families() {
        for role in [
            TypographyRole::DisplayLg,
            TypographyRole::DisplayLgMobile,
            TypographyRole::HeadlineMd,
            TypographyRole::TitleSm,
            TypographyRole::BodyMd,
            TypographyRole::BodySm,
            TypographyRole::LabelMd,
            TypographyRole::LabelSm,
            TypographyRole::MonoMd,
            TypographyRole::MonoSm,
        ] {
            let font = role.font();
            let family = match role {
                TypographyRole::MonoMd | TypographyRole::MonoSm => egui::FontFamily::Monospace,
                _ => egui::FontFamily::Proportional,
            };
            assert_eq!(font.size, role.token().size);
            assert_eq!(font.family, family);
        }
    }

    #[test]
    fn signal_colors_have_contrast_in_both_themes() {
        let light = visuals(egui::Theme::Light).extreme_bg_color;
        let dark = visuals(egui::Theme::Dark).extreme_bg_color;
        for index in 0..6 {
            let original = reference_signal_color(index, false);
            let in_light = reference_signal_color(index, true);
            assert!(contrast(original, dark) >= 3.0);
            assert!(contrast(in_light, light) >= 3.0);
            if [1, 2, 5].contains(&index) {
                assert!(contrast(original, light) < 3.0);
                assert_ne!(original, in_light);
            } else {
                assert_eq!(original, in_light);
                assert!(contrast(original, light) >= 3.0);
            }
        }
    }
}
