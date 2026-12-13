//! Stitch V2 adapter for the staged Craft framework.
//!
//! The canonical CANexus tokens remain the only authored color and size source.
//! Craft owns component state, layout, contrast resolution and interaction.
//! The existing docking host is not replaced until DEV-024 native parity passes.

use std::sync::{Arc, OnceLock};

use craft_theme::{
    AppSizes, Appearance, Contrast, Mode, ModeChoice, Size, TextSize, ThemeDef, Variant,
};
use craft_ui_next::{
    buttons::{Button, ButtonOutput},
    contract::{Props, Show},
    runtime::env::RootEnv,
    style::UiTokens,
};
use eframe::egui;
use serde_json::{json, Map, Value};

use super::components::ButtonKind;
use super::{chrome_metrics, theme_tokens, Density, Radius, Spacing, ThemeTokens, TypographyRole};

/// The actual upstream component families for new Craft-hosted UI.
pub use craft_ui_next::{
    bars, buttons, choice, controls, dialog, edit, form, list, menu, notices, patterns, table,
    tabs, text,
};

fn hex(color: egui::Color32) -> String {
    format!("#{:02X}{:02X}{:02X}", color.r(), color.g(), color.b())
}

fn pins(t: ThemeTokens, theme: egui::Theme) -> Value {
    let mut map = Map::new();
    for (name, value) in [
        ("surface.background", t.background),
        ("surface.canvas", t.surface_container_lowest),
        ("surface.page", t.surface),
        ("surface.panel", t.surface),
        ("surface.chrome", t.surface_container),
        ("surface.raised", t.surface_container_highest),
        ("surface.sunken", t.surface_container_lowest),
        ("surface.control", t.surface_container),
        ("surface.inverse", t.inverse_surface),
        ("text.normal", t.on_surface),
        ("text.muted", t.on_surface_variant),
        ("text.faint", t.on_surface_variant),
        ("text.on_accent", t.on_primary),
        ("text.on_strong", t.on_primary_container),
        ("text.on_selected", t.on_surface),
        ("text.on_inverse", t.inverse_on_surface),
        ("line.border", t.outline),
        ("line.divider", t.outline_variant),
        ("line.control_edge", super::control_outline(theme)),
        ("line.focus", t.primary),
        ("accent.solid", t.primary),
        ("accent.strong", t.primary_container),
        ("accent.text", t.primary),
        ("accent.border", t.primary),
        ("accent.soft", t.surface_container_high),
        ("accent.on_soft", t.on_surface),
        ("state.hover", t.surface_container_high),
        ("state.pressed", t.surface_container_highest),
        ("state.selected", t.surface_container_high),
        ("status.good.fg", t.success),
        ("status.good.on_neutral", t.success),
        ("status.good.bg", t.success_container),
        ("status.warn.fg", t.warning),
        ("status.warn.on_neutral", t.warning),
        ("status.warn.bg", t.warning_container),
        ("status.bad.fg", t.error),
        ("status.bad.on_neutral", t.error),
        ("status.bad.bg", t.error_container),
        ("status.info.fg", t.primary),
        ("status.info.on_neutral", t.primary),
    ] {
        map.insert(name.into(), Value::String(hex(value)));
    }
    Value::Object(map)
}

/// The Craft theme definition derived from the embedded Stitch V2 source.
/// Unmapped Craft roles are derived by the framework, not independently pinned.
pub fn theme_definition() -> Arc<ThemeDef> {
    static THEME: OnceLock<Arc<ThemeDef>> = OnceLock::new();
    THEME
        .get_or_init(|| {
            let light = theme_tokens(egui::Theme::Light);
            let dark = theme_tokens(egui::Theme::Dark);
            let definition = json!({
                "schema": "craft-design-theme",
                "schema_version": 1,
                "id": "canexus.stitch-v2",
                "name": "CANexus Stitch V2",
                "variants": "both",
                "contrast_intent": "standard",
                "seeds": {
                    "neutral": hex(dark.surface),
                    "accent": hex(dark.primary),
                    "status": {
                        "good": hex(dark.success),
                        "warn": hex(dark.warning),
                        "bad": hex(dark.error),
                        "info": hex(dark.primary)
                    }
                },
                "light": pins(light, egui::Theme::Light),
                "dark": pins(dark, egui::Theme::Dark)
            });
            let file = craft_theme::format::parse(definition.to_string().as_bytes())
                .expect("valid generated CANexus Craft theme");
            Arc::new(file.theme)
        })
        .clone()
}

fn density_sizes(density: Density) -> Value {
    let m = density.metrics();
    json!({
        "size.control.md": m.control,
        "size.button": m.control,
        "size.row.item": m.table_row,
        "size.row.tree": m.table_row,
        "size.icon.md": m.icon,
        "size.icon.lg": m.icon,
        "size.bar.options": m.widget_toolbar,
        "size.bar.tab": m.widget_title,
        "space.pad.regular": m.pane_padding[1]
    })
}

/// Application size overrides for Craft's own size resolver.
pub fn app_sizes() -> Arc<AppSizes> {
    static SIZES: OnceLock<Arc<AppSizes>> = OnceLock::new();
    SIZES
        .get_or_init(|| {
            let body = TypographyRole::BodyMd.token();
            let label = TypographyRole::LabelMd.token();
            let mono = TypographyRole::MonoMd.token();
            let heading = TypographyRole::HeadlineMd.token();
            let sizes = json!({
                "all": {
                    "size.bar.status": chrome_metrics().status_bar,
                    "radius.control": Radius::Default.points(),
                    "radius.button": Radius::Default.points(),
                    "radius.surface": Radius::Md.points(),
                    "radius.window": Radius::Md.points(),
                    "radius.panel": Radius::Xs.points(),
                    "space.gap.tight": Spacing::GutterXs.points(),
                    "space.gap.section": Spacing::Section.points(),
                    "typography.body.size": body.size,
                    "typography.body.line_height": body.line_height,
                    "typography.label.size": label.size,
                    "typography.label.line_height": label.line_height,
                    "typography.mono.size": mono.size,
                    "typography.mono.line_height": mono.line_height,
                    "typography.heading.size": heading.size,
                    "typography.heading.line_height": heading.line_height
                },
                "compact": density_sizes(Density::Compact),
                "comfortable": density_sizes(Density::Comfortable)
            });
            Arc::new(
                AppSizes::parse(sizes.to_string().as_bytes())
                    .expect("valid generated CANexus Craft sizes"),
            )
        })
        .clone()
}

fn craft_density(density: Density) -> Size {
    match density {
        Density::Compact => Size::Compact,
        Density::Comfortable => Size::Comfortable,
    }
}

/// Resolves actual Craft UI tokens for an effective theme and density.
/// Hosts should cache the result across frames and resolve only on changes.
pub fn resolved_tokens(theme: egui::Theme, density: Density) -> UiTokens {
    let mode = match theme {
        egui::Theme::Light => Mode::Light,
        egui::Theme::Dark => Mode::Dark,
    };
    let appearance = Appearance {
        mode,
        contrast: Contrast::Standard,
        size: craft_density(density),
        text_size: TextSize::Small,
        reduced_motion: true,
    };
    UiTokens::of_theme(&theme_definition(), appearance, None, &app_sizes())
}

/// Configures the new Craft host's root appearance from CANexus settings.
/// The host must install the Craft runtime before its first UI pass.
///
/// `effective` is egui's resolved theme (`Context::theme`), never the raw
/// preference: Craft's own `System` mode can disagree with egui's resolution
/// (for example when the OS theme is unavailable), which painted light dock
/// chrome inside a dark shell. Pinning the resolved mode keeps both in step.
pub fn root_appearance(root: RootEnv, effective: egui::Theme, density: Density) -> RootEnv {
    let mode = match effective {
        egui::Theme::Light => ModeChoice::Light,
        egui::Theme::Dark => ModeChoice::Dark,
    };
    let mut root = root
        .library_theme(theme_definition())
        .mode(mode)
        .density(craft_density(density));
    root.sizes = app_sizes();
    root
}

/// A real Craft component using its native state and accessibility pipeline.
/// Only call within an installed Craft-next host; legacy widgets use the
/// existing compatibility adapter until the host migration is qualified.
pub fn button(ui: &mut egui::Ui, kind: ButtonKind, label: &str, enabled: bool) -> ButtonOutput {
    let variant = match kind {
        ButtonKind::Primary => Variant::PRIMARY,
        ButtonKind::Secondary => Variant::SECONDARY,
        ButtonKind::Destructive => Variant::DANGER,
        ButtonKind::Quiet => Variant::GHOST,
    };
    Button::new(label.to_owned())
        .variant(variant)
        .enabled(enabled)
        .show(ui)
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_theme::Rgba;

    #[test]
    fn essential_control_edge_is_pinned_without_changing_decorative_lines() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let t = theme_tokens(theme);
            let projected = pins(t, theme);
            assert_eq!(
                projected["line.control_edge"],
                Value::String(hex(super::super::control_outline(theme)))
            );
            assert_eq!(projected["line.border"], Value::String(hex(t.outline)));
            assert_eq!(
                projected["line.divider"],
                Value::String(hex(t.outline_variant))
            );
        }
    }

    #[test]
    fn stitch_tokens_resolve_through_craft_for_both_profiles() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let t = theme_tokens(theme);
            for density in [Density::Compact, Density::Comfortable] {
                let m = density.metrics();
                let resolved = resolved_tokens(theme, density);
                assert_eq!(resolved.color.surface.panel, Rgba(t.surface.to_array()));
                assert_eq!(
                    resolved.color.surface.sunken,
                    Rgba(t.surface_container_lowest.to_array())
                );
                assert_eq!(resolved.color.text.normal, Rgba(t.on_surface.to_array()));
                assert_eq!(resolved.size.control.md, m.control);
                assert_eq!(resolved.size.row.item, m.table_row);
                assert_eq!(resolved.size.icon.md, m.icon);
                assert_eq!(resolved.shape.radius.control, Radius::Default.points());
            }
        }
        let root = root_appearance(RootEnv::new(), egui::Theme::Dark, Density::Comfortable);
        assert_eq!(root.mode, ModeChoice::Dark);
        assert_eq!(root.density, Size::Comfortable);
    }

    #[test]
    fn dock_tab_and_title_fill_follow_dark_and_light_tokens() {
        let light = resolved_tokens(egui::Theme::Light, Density::Compact);
        let dark = resolved_tokens(egui::Theme::Dark, Density::Compact);
        for (resolved, theme) in [(&light, egui::Theme::Light), (&dark, egui::Theme::Dark)] {
            let t = theme_tokens(theme);
            assert_eq!(
                resolved.color.surface.chrome,
                Rgba(t.surface_container.to_array())
            );
        }
        assert_ne!(light.color.surface.chrome, dark.color.surface.chrome);
        // The effective theme, not the preference, selects the root mode.
        for (theme, mode) in [
            (egui::Theme::Light, ModeChoice::Light),
            (egui::Theme::Dark, ModeChoice::Dark),
        ] {
            assert_eq!(
                root_appearance(RootEnv::new(), theme, Density::Compact).mode,
                mode
            );
        }
    }
}
