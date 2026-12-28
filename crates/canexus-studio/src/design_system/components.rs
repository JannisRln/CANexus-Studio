//! Shared native engineering controls built on egui and the existing Craft adapter.
//!
//! The application owns IDs, commands, validation, selection and persistence.
//! These helpers never start measurements or mutate project state.

use std::{any::Any, sync::Arc};

use eframe::egui;

use crate::toolbar_icons::ToolbarIcon;

use super::{
    chrome_metrics, control_outline_for, current_density, theme_for, Radius, Spacing,
    TypographyRole,
};

/// Standard action prominence; destructive actions still require host policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Destructive,
    Quiet,
}

/// Renders a native button with shared state styling and keyboard semantics.
///
/// Common engineering verbs ("Copy", "Delete", "Start", …) receive the shared
/// icon from [`action_icon`], so the same action reads the same everywhere.
/// Use [`icon_button`] to choose the icon explicitly.
pub fn button(ui: &mut egui::Ui, kind: ButtonKind, label: &str, enabled: bool) -> egui::Response {
    match action_icon(label) {
        Some(icon) => icon_button(ui, kind, icon, label, enabled),
        None => styled(ui, kind, |ui| {
            ui.add_enabled(enabled, egui::Button::new(label))
        }),
    }
}

/// Adds a widget with button styling without a child scope: in a wrapping
/// row (toolbars) the widget itself must be placed, so it moves to the next
/// row instead of being squeezed into the remaining space.
fn styled(
    ui: &mut egui::Ui,
    kind: ButtonKind,
    add: impl FnOnce(&mut egui::Ui) -> egui::Response,
) -> egui::Response {
    let style = std::sync::Arc::clone(ui.style());
    style_button(ui.visuals_mut(), kind);
    let response = add(ui);
    ui.set_style(style);
    response
}

/// [`button`] with an explicit leading icon. The visible label stays the
/// accessible name; the icon follows the button's state colours.
pub fn icon_button(
    ui: &mut egui::Ui,
    kind: ButtonKind,
    icon: ToolbarIcon,
    label: &str,
    enabled: bool,
) -> egui::Response {
    styled(ui, kind, |ui| {
        ui.add_enabled(enabled, crate::toolbar_icons::icon_button(icon, label))
    })
}

/// Icon without a caption for well-known actions in a crowded toolbar. `name`
/// is the accessible name; the caller explains the action in a tooltip.
pub fn bare_icon_button(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    name: &str,
    enabled: bool,
) -> egui::Response {
    let response = styled(ui, ButtonKind::Quiet, |ui| {
        let icon = crate::toolbar_icons::icon_atom(icon, crate::toolbar_icons::BUTTON_ICON_SIZE);
        ui.add_enabled(enabled, egui::Button::new(icon))
    });
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, name));
    response
}

/// Shared icon for a button label that starts with a common action verb.
///
/// The mapping is deliberately conservative: it matches the leading verb only
/// and returns `None` for labels without an established symbol, which then
/// render as text-only buttons.
#[must_use]
pub fn action_icon(label: &str) -> Option<ToolbarIcon> {
    let label = label.trim_start_matches(['+', ' ']);
    let verb = label
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let icon = match verb.as_str() {
        "copy" | "duplicate" => ToolbarIcon::Copy,
        "delete" | "remove" | "uninstall" | "discard" | "forget" | "revoke" => ToolbarIcon::Delete,
        "cancel" | "close" | "dismiss" => ToolbarIcon::Close,
        "start" | "run" | "replay" | "resume" => ToolbarIcon::Start,
        "stop" => ToolbarIcon::Stop,
        "pause" => ToolbarIcon::Freeze,
        "save" => ToolbarIcon::Save,
        "add" | "create" | "new" => ToolbarIcon::Add,
        "reset" | "restore" | "undo" | "re-arm" => ToolbarIcon::Reset,
        "browse" | "open" => ToolbarIcon::OpenProject,
        "load" | "install" | "import" | "paste" | "read" => ToolbarIcon::Import,
        "export" => ToolbarIcon::Export,
        "edit" | "rename" => ToolbarIcon::Edit,
        "pin" | "unpin" => ToolbarIcon::Pin,
        "show" | "reveal" | "inspect" | "preview" => ToolbarIcon::Reveal,
        "send" | "write" => ToolbarIcon::Send,
        "record" => ToolbarIcon::Record,
        "apply" | "confirm" | "validate" | "enable" => ToolbarIcon::Apply,
        "search" | "find" | "discover" => ToolbarIcon::Search,
        "connect" | "reconnect" => ToolbarIcon::Connect,
        "disconnect" | "deactivate" | "disable" => ToolbarIcon::Disconnect,
        "settings" | "configure" | "application" => ToolbarIcon::Settings,
        "refresh" | "reload" | "redo" => ToolbarIcon::Refresh,
        "earlier" | "previous" | "back" => ToolbarIcon::Older,
        "later" | "next" | "newest" => ToolbarIcon::Newer,
        "clear" if label.to_ascii_lowercase().contains("filter") => ToolbarIcon::ClearFilter,
        "clear" => ToolbarIcon::Close,
        "measure" | "fit" | "zoom" => ToolbarIcon::Plot,
        "bookmark" | "keep" => ToolbarIcon::Pin,
        "jump" => ToolbarIcon::Target,
        _ => return None,
    };
    Some(icon)
}

fn style_button(v: &mut egui::Visuals, kind: ButtonKind) {
    let t = theme_for(v);
    match kind {
        ButtonKind::Primary | ButtonKind::Destructive => {
            let (fill, text, active_fill, active_text) = match kind {
                ButtonKind::Primary => (
                    t.primary_container,
                    t.on_primary_container,
                    t.primary,
                    t.on_primary,
                ),
                _ => (t.error_container, t.on_error_container, t.error, t.on_error),
            };
            v.override_text_color = None;
            v.widgets.inactive.bg_fill = fill;
            v.widgets.inactive.weak_bg_fill = fill;
            v.widgets.inactive.fg_stroke.color = text;
            v.widgets.inactive.bg_stroke.color = active_fill;
            v.widgets.hovered.bg_fill = active_fill;
            v.widgets.hovered.weak_bg_fill = active_fill;
            v.widgets.hovered.fg_stroke.color = active_text;
            v.widgets.hovered.bg_stroke.color = active_text;
            v.widgets.active.bg_fill = active_fill;
            v.widgets.active.weak_bg_fill = active_fill;
            v.widgets.active.fg_stroke.color = active_text;
            v.widgets.active.bg_stroke.color = active_text;
        }
        ButtonKind::Quiet => {
            v.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
            v.widgets.inactive.bg_stroke = egui::Stroke::NONE;
        }
        ButtonKind::Secondary => {}
    }
}

/// Stops a running action. Only a running one is red, so that red means that
/// something is sent now; an idle one stays operable where the caller allows it.
pub fn stop_button(ui: &mut egui::Ui, label: &str, running: bool, enabled: bool) -> egui::Response {
    let kind = if running {
        ButtonKind::Destructive
    } else {
        ButtonKind::Secondary
    };
    button(ui, kind, label, enabled)
}

/// Native selectable action; the caller owns the selected value.
pub fn toggle_button(
    ui: &mut egui::Ui,
    selected: bool,
    label: &str,
    enabled: bool,
) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::selectable(selected, label))
}

/// [`toggle_button`] with a leading shared icon.
pub fn icon_toggle_button(
    ui: &mut egui::Ui,
    selected: bool,
    icon: ToolbarIcon,
    label: &str,
    enabled: bool,
) -> egui::Response {
    ui.add_enabled(
        enabled,
        egui::Button::selectable(
            selected,
            (
                crate::toolbar_icons::icon_atom(icon, crate::toolbar_icons::BUTTON_ICON_SIZE),
                label,
            ),
        ),
    )
}

/// A slider whose rail stays visible on every surface container.
///
/// egui paints the rail with the inactive widget fill, which equals the
/// `surface-container` fill of toolbars and chrome rows, so the rail would
/// vanish there. The rail uses the control outline and the covered part the
/// primary color instead.
pub fn slider(ui: &mut egui::Ui, enabled: bool, slider: egui::Slider<'_>) -> egui::Response {
    ui.scope(|ui| {
        let t = theme_for(ui.visuals());
        let visuals = ui.visuals_mut();
        visuals.widgets.inactive.bg_fill = control_outline_for(visuals);
        visuals.selection.bg_fill = t.primary;
        ui.add_enabled(enabled, slider.trailing_fill(true))
    })
    .inner
}

/// Outlines the following editors of this scope as invalid. Pair it with a
/// text message; the colour alone does not state the problem.
pub fn mark_invalid(ui: &mut egui::Ui) {
    let error = egui::Stroke::new(1.0, theme_for(ui.visuals()).error);
    let v = ui.visuals_mut();
    v.widgets.inactive.bg_stroke = error;
    v.widgets.hovered.bg_stroke = error;
    v.widgets.active.bg_stroke = error;
}

/// A single-line editor whose text sits in the middle of the control height.
pub fn line_edit(text: &mut dyn egui::TextBuffer) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text).align(egui::Align2::LEFT_CENTER)
}

/// Gives the following buttons and menus of this scope the quiet look.
pub fn quiet_controls(ui: &mut egui::Ui) {
    style_button(ui.visuals_mut(), ButtonKind::Quiet);
}

/// A visible field label linked to its native accessibility node.
pub fn text_field(
    ui: &mut egui::Ui,
    label: &str,
    edit: egui::TextEdit<'_>,
    invalid: bool,
) -> egui::Response {
    let label = ui.label(label);
    ui.scope(|ui| {
        if invalid {
            mark_invalid(ui);
        }
        ui.add(edit.align(egui::Align2::LEFT_CENTER))
            .labelled_by(label.id)
    })
    .inner
}

/// A single-line, named search field; matching and filtering belong to the host.
pub fn search_field(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    label: &str,
    value: &mut String,
    hint: &str,
) -> egui::Response {
    search_field_with_limit(ui, id, label, value, hint, usize::MAX)
}

/// Keep the editor and reset action together when a toolbar wraps.
pub fn search_field_with_limit(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    label: &str,
    value: &mut String,
    hint: &str,
    limit: usize,
) -> egui::Response {
    let caption = ui.label(label);
    let height = ui.spacing().interact_size.y;
    let gap = ui.spacing().item_spacing.x;
    // Keep the label inline if at least four control heights remain for typing.
    let remaining = ui.available_size_before_wrap().x;
    let available = if remaining >= height * 5.0 + gap {
        remaining
    } else {
        ui.available_width()
    };
    let width = available.min(ui.spacing().text_edit_width + gap + height);
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let mut field = ui
                .add(
                    line_edit(value)
                        .id_salt(id)
                        .char_limit(limit)
                        .desired_width((width - gap - height).max(0.0))
                        .hint_text(hint),
                )
                .labelled_by(caption.id)
                .on_hover_text(hint);
            let reset = ui
                .add_enabled(
                    !value.is_empty(),
                    egui::Button::new("×")
                        .frame_when_inactive(false)
                        .min_size(egui::Vec2::splat(height)),
                )
                .accessible_name(format!("Clear {label}"))
                .on_hover_text("Clear search");
            if reset.clicked() {
                value.clear();
                field.mark_changed();
                field.request_focus();
            }
            field
        },
    )
    .inner
}

/// A labelled numeric editor; the host supplies range, unit and speed.
pub fn numeric_field(ui: &mut egui::Ui, label: &str, edit: egui::DragValue<'_>) -> egui::Response {
    let label = ui.label(label);
    ui.add(edit).labelled_by(label.id)
}

/// Labelled native combo box with caller-defined entries and stable identity.
pub fn combo<R>(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    label: &str,
    selected: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<Option<R>> {
    let label = ui.label(label);
    let response = egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .show_ui(ui, contents);
    response.response.clone().labelled_by(label.id);
    response
}

/// Native check box preserving keyboard and screen-reader behavior.
pub fn checkbox(ui: &mut egui::Ui, value: &mut bool, label: &str) -> egui::Response {
    ui.checkbox(value, label)
}

/// On/off choice as an open or closed eye before the label. Keyboard and
/// screen readers use it like a check box.
pub fn visibility(ui: &mut egui::Ui, value: &mut bool, label: &str) -> egui::Response {
    let icon = if *value {
        ToolbarIcon::Reveal
    } else {
        ToolbarIcon::Conceal
    };
    let mut response = ui
        .scope(|ui| {
            if !*value {
                let weak = ui.visuals().weak_text_color();
                ui.visuals_mut().override_text_color = Some(weak);
            }
            ui.add(
                egui::Button::new((
                    crate::toolbar_icons::icon_atom(icon, crate::toolbar_icons::BUTTON_ICON_SIZE),
                    label,
                ))
                .frame_when_inactive(false),
            )
        })
        .inner;
    if response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    let (enabled, on) = (ui.is_enabled(), *value);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, on, label));
    response
}

/// Native radio choice preserving caller-owned state.
pub fn radio<T: PartialEq>(
    ui: &mut egui::Ui,
    value: &mut T,
    choice: T,
    label: &str,
) -> egui::Response {
    ui.radio_value(value, choice, label)
}

/// Shared native menu button, including nested egui menus.
pub fn menu<R>(
    ui: &mut egui::Ui,
    label: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<Option<R>> {
    ui.menu_button(label, contents)
}

/// [`menu`] with a leading shared icon; inside another menu it opens a submenu.
pub fn icon_menu<R>(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    label: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<Option<R>> {
    ui.menu_button(
        (
            crate::toolbar_icons::icon_atom(icon, crate::toolbar_icons::BUTTON_ICON_SIZE),
            label,
        ),
        contents,
    )
}

/// A menu that contains editable fields. Clicking inside keeps it open (a
/// click into a text field must not dismiss the form); actions close it
/// explicitly with `ui.close()`, and clicking outside or Escape dismisses it.
/// Submenus inherit this behavior from the root menu configuration.
pub fn form_menu<'a, R>(
    ui: &mut egui::Ui,
    label: impl egui::IntoAtoms<'a>,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<Option<R>> {
    let (response, inner) = egui::containers::menu::MenuButton::new(label)
        .config(form_menu_config())
        .ui(ui, contents);
    egui::InnerResponse::new(inner.map(|inner| inner.inner), response)
}

/// Context-menu counterpart of [`form_menu`] for menus with editable fields.
pub fn form_context_menu(response: &egui::Response, contents: impl FnOnce(&mut egui::Ui)) {
    // The popup tags its menu configuration from this close behavior, so
    // submenus inherit it as well.
    egui::Popup::context_menu(response)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(contents);
}

fn form_menu_config() -> egui::containers::menu::MenuConfig {
    egui::containers::menu::MenuConfig::new()
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
}

/// Native context menu attached to the originating response.
pub fn context_menu(response: &egui::Response, contents: impl FnOnce(&mut egui::Ui)) {
    response.context_menu(contents);
}

/// Shared tonal chrome roles, independent of application behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeKind {
    Menu,
    GlobalToolbar,
    WidgetToolbar,
    WidgetTitle,
    PageStrip,
    StatusBar,
}

/// A wrapping native chrome row with a shared logical minimum height.
pub fn chrome<R>(
    ui: &mut egui::Ui,
    kind: ChromeKind,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let density = current_density(ui.ctx()).metrics();
    let fixed = chrome_metrics();
    let height = match kind {
        ChromeKind::Menu => fixed.menu_bar,
        ChromeKind::GlobalToolbar => density.global_toolbar,
        ChromeKind::WidgetToolbar => density.widget_toolbar,
        ChromeKind::WidgetTitle => density.widget_title,
        ChromeKind::PageStrip => fixed.page_strip,
        ChromeKind::StatusBar => fixed.status_bar,
    };
    let t = theme_for(ui.visuals());
    egui::Frame::new()
        .fill(chrome_fill(kind, &t))
        .stroke(egui::Stroke::new(fixed.separator, t.outline_variant))
        // Horizontal inset only: chrome heights stay at their shared minimum.
        .inner_margin(egui::Margin::symmetric(Spacing::GutterSm.points() as i8, 0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(0.0));
            ui.set_min_height((height - fixed.separator * 2.0).max(0.0));
            ui.horizontal_wrapped(|ui| {
                // Controls keep their natural width and flow to the next
                // row; a squeezed button must never wrap its text into a
                // tall column that pushes the widget body out of view.
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                contents(ui)
            })
            .inner
        })
}

fn chrome_fill(kind: ChromeKind, tokens: &super::ThemeTokens) -> egui::Color32 {
    match kind {
        ChromeKind::PageStrip => tokens.surface_container_high,
        _ => tokens.surface_container,
    }
}

/// A toolbar group keeps related actions together without assigning shortcuts.
pub fn toolbar_group<R>(
    ui: &mut egui::Ui,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    ui.horizontal_wrapped(contents)
}

/// Page tab presentation; page identity and lifecycle are host-owned.
pub fn page_tab(ui: &mut egui::Ui, selected: bool, label: &str) -> egui::Response {
    page_tab_with_sense(ui, selected, label, egui::Sense::click())
}

/// Shared page-tab styling with optional drag interaction owned by the host.
pub fn page_tab_with_sense(
    ui: &mut egui::Ui,
    selected: bool,
    label: &str,
    sense: egui::Sense,
) -> egui::Response {
    ui.scope(|ui| {
        style_page_tab(ui.visuals_mut(), selected);
        ui.add(
            egui::Button::selectable(selected, label)
                .corner_radius(Radius::Default.corner())
                .sense(sense),
        )
    })
    .inner
}

fn style_page_tab(v: &mut egui::Visuals, selected: bool) {
    let t = theme_for(v);
    v.selection.bg_fill = t.surface_container_lowest;
    v.selection.stroke = egui::Stroke::new(chrome_metrics().separator, t.primary);
    if selected {
        v.override_text_color = Some(t.on_surface);
    } else {
        v.override_text_color = None;
        v.widgets.inactive.bg_fill = egui::Color32::TRANSPARENT;
        v.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
        v.widgets.inactive.bg_stroke = egui::Stroke::NONE;
        v.widgets.inactive.fg_stroke.color = t.on_surface_variant;
        v.widgets.hovered.bg_fill = t.surface_container;
        v.widgets.hovered.weak_bg_fill = t.surface_container;
        v.widgets.hovered.fg_stroke.color = t.on_surface;
    }
}

/// Standard labelled widget title with an optional host-owned action group.
/// Craft docked widgets use the shared DockStyle rather than a second title bar.
pub fn widget_title<R>(
    ui: &mut egui::Ui,
    title: &str,
    actions: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    chrome(ui, ChromeKind::WidgetTitle, |ui| {
        ui.label(egui::RichText::new(title).font(TypographyRole::LabelMd.font()));
        actions(ui)
    })
}

/// Shared grid for modest property and engineering tables.
/// Large virtualized tables must use the same row metrics, not this eager grid.
pub fn table<R>(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    striped: bool,
    rows: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    wide_table(ui, id, striped, 0.0, rows)
}

/// Least gap between two columns of [`table`], in points. The normal control
/// spacing makes neighbouring numbers read as one.
pub const TABLE_COLUMN_GAP: f32 = 14.0;

/// [`table`] with columns of at least `min_column` points, to use the width
/// of the panel.
pub fn wide_table<R>(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    striped: bool,
    min_column: f32,
    rows: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let height = table_row_content_height(ui);
    let spacing = ui.spacing().item_spacing;
    egui::Grid::new(id)
        .min_row_height(height)
        .min_col_width(min_column)
        .spacing(egui::vec2(spacing.x.max(TABLE_COLUMN_GAP), spacing.y))
        .striped(striped)
        .show(ui, rows)
}

/// A table cell with its content at the right edge of the column, so that
/// numbers line up at their last digit.
pub fn table_right<R>(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), contents)
        .inner
}

/// A right-aligned number of a table.
pub fn table_number(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let text = egui::RichText::new(text).monospace();
    table_right(ui, |ui| ui.label(text))
}

/// A virtualized row's content height, excluding the existing egui row gap.
pub fn table_row_content_height(ui: &egui::Ui) -> f32 {
    let row = current_density(ui.ctx()).metrics().table_row;
    (row - ui.spacing().item_spacing.y).max(1.0)
}

/// Standard table header label.
pub fn table_header(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.label(
        egui::RichText::new(label)
            .font(TypographyRole::LabelSm.font())
            .color(theme_for(ui.visuals()).on_surface_variant),
    )
}

/// Property inspector rows use the same geometry and native field editors.
pub fn property_grid<R>(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    rows: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    table(ui, id, false, rows)
}

/// A native tree branch. The ID is independent of the visible label.
pub fn tree_branch<R>(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    label: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::CollapsingResponse<R> {
    egui::CollapsingHeader::new(label)
        .id_salt(id)
        .show(ui, contents)
}

/// Semantic feedback always carries a visible, meaningful text label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Neutral,
    Info,
    Success,
    Warning,
    Error,
}

impl StatusKind {
    /// Returns the canonical foreground color for the effective theme.
    pub fn foreground(self, visuals: &egui::Visuals) -> egui::Color32 {
        let t = theme_for(visuals);
        match self {
            Self::Neutral => t.on_surface_variant,
            Self::Info => t.primary,
            Self::Success => t.success,
            Self::Warning => t.warning,
            Self::Error => t.error,
        }
    }

    /// Returns the container and on-container color pair.
    pub fn container(self, visuals: &egui::Visuals) -> (egui::Color32, egui::Color32) {
        let t = theme_for(visuals);
        match self {
            Self::Neutral => (t.surface_container, t.on_surface),
            Self::Info => (t.primary_container, t.on_primary_container),
            Self::Success => (t.success_container, t.on_success_container),
            Self::Warning => (t.warning_container, t.on_warning_container),
            Self::Error => (t.error_container, t.on_error_container),
        }
    }
}

/// A status text label suitable for dense engineering surfaces.
pub fn status(ui: &mut egui::Ui, kind: StatusKind, label: &str) -> egui::Response {
    ui.colored_label(kind.foreground(ui.visuals()), label)
}

/// [`status`] with a leading shared icon in the same semantic colour, so the
/// state never relies on colour alone. The label stays the accessible text.
pub fn status_with_icon(
    ui: &mut egui::Ui,
    kind: StatusKind,
    icon: ToolbarIcon,
    label: &str,
) -> egui::Response {
    let color = kind.foreground(ui.visuals());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let size = crate::toolbar_icons::BUTTON_ICON_SIZE;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
        crate::toolbar_icons::paint_icon(
            ui.painter(),
            icon,
            rect.center(),
            size / 16.0,
            egui::Stroke::new(1.5, color),
        );
        ui.colored_label(color, label)
    })
    .inner
}

/// A compact pill with icon and text on the semantic container colour, for a
/// persistent mode or state in a widget header ("Offline", "Session active").
pub fn status_chip(
    ui: &mut egui::Ui,
    kind: StatusKind,
    icon: ToolbarIcon,
    label: &str,
) -> egui::Response {
    let (fill, text) = kind.container(ui.visuals());
    egui::Frame::new()
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.horizontal(|ui| {
                let size = crate::toolbar_icons::SMALL_BUTTON_ICON_SIZE;
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
                crate::toolbar_icons::paint_icon(
                    ui.painter(),
                    icon,
                    rect.center(),
                    size / 16.0,
                    egui::Stroke::new(1.5, text),
                );
                ui.label(egui::RichText::new(label).color(text).small())
            })
            .inner
        })
        .inner
}

/// Read-only property/value rows inside a card: muted property names in a
/// fixed column, values as selectable text so facts can be copied.
pub fn property_rows(ui: &mut egui::Ui, rows: &[(&str, String)]) {
    let muted = theme_for(ui.visuals()).on_surface_variant;
    let name_width = 120.0_f32.min(ui.available_width() * 0.4);
    for (name, value) in rows {
        ui.horizontal(|ui| {
            ui.add_sized(
                [name_width, ui.spacing().interact_size.y],
                egui::Label::new(egui::RichText::new(*name).color(muted)).truncate(),
            );
            ui.add(egui::Label::new(value.as_str()).selectable(true).truncate());
        });
    }
}

/// A titled card that groups one step or concern of a widget. `step` shows a
/// numbered badge (for ordered workflows), otherwise `icon` leads the title.
/// `summary` is an optional one-line status shown right-aligned in the header.
pub fn section<R>(
    ui: &mut egui::Ui,
    step: Option<u8>,
    icon: ToolbarIcon,
    title: &str,
    summary: Option<(StatusKind, &str)>,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let t = theme_for(ui.visuals());
    let radius = Radius::Default.corner();
    let pad = Spacing::GutterSm.points() as i8 + 2;
    egui::Frame::new()
        .fill(t.surface_container_low)
        .stroke(egui::Stroke::new(1.0, t.outline_variant))
        .corner_radius(radius)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            // Header band: badge or icon, title and an optional right-aligned summary.
            egui::Frame::new()
                .fill(t.surface_container)
                .corner_radius(egui::CornerRadius {
                    nw: radius.nw,
                    ne: radius.ne,
                    sw: 0,
                    se: 0,
                })
                .inner_margin(egui::Margin::symmetric(pad, 5))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let size = 18.0;
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
                        match step {
                            Some(step) => {
                                ui.painter().circle_filled(
                                    rect.center(),
                                    size / 2.0,
                                    t.primary_container,
                                );
                                ui.painter().text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    step.to_string(),
                                    TypographyRole::LabelMd.font(),
                                    t.on_primary_container,
                                );
                            }
                            None => crate::toolbar_icons::paint_icon(
                                ui.painter(),
                                icon,
                                rect.center(),
                                0.9,
                                egui::Stroke::new(1.5, t.primary),
                            ),
                        }
                        ui.label(egui::RichText::new(title).strong());
                        if let Some((kind, text)) = summary {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| status(ui, kind, text),
                            );
                        }
                    });
                });
            ui.painter().hline(
                ui.min_rect().x_range(),
                ui.min_rect().bottom(),
                egui::Stroke::new(1.0, t.outline_variant),
            );
            egui::Frame::new()
                .inner_margin(egui::Margin::same(pad))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = Spacing::GutterSm.points() / 2.0;
                    contents(ui)
                })
                .inner
        })
        .inner
}

/// Lays out `count` cards side by side when there is room for each to get at
/// least `min_width`, otherwise stacks them, so card layouts follow the
/// reference multi-column arrangement without clipping on narrow docks.
pub fn card_columns(
    ui: &mut egui::Ui,
    count: usize,
    min_width: f32,
    mut card: impl FnMut(&mut egui::Ui, usize),
) {
    let gap = Spacing::GutterSm.points();
    let fits = count > 1 && ui.available_width() >= count as f32 * min_width + gap;
    if fits {
        ui.columns(count, |columns| {
            for (index, column) in columns.iter_mut().enumerate() {
                card(column, index);
            }
        });
    } else {
        for index in 0..count {
            card(ui, index);
            ui.add_space(gap);
        }
    }
}

/// A muted explanatory note with an info icon; for secondary guidance that
/// must stay available without competing with the controls.
pub fn note(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let color = ui.visuals().weak_text_color();
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let size = crate::toolbar_icons::SMALL_BUTTON_ICON_SIZE;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
        crate::toolbar_icons::paint_icon(
            ui.painter(),
            ToolbarIcon::Info,
            rect.center(),
            size / 16.0,
            egui::Stroke::new(1.2, color),
        );
        ui.add(egui::Label::new(egui::RichText::new(text).small().color(color)).wrap())
    })
    .inner
}

/// One readiness item: a check, warning or neutral marker, a label and an
/// optional detail. Text carries the state; the icon and colour reinforce it.
pub fn check_item(
    ui: &mut egui::Ui,
    kind: StatusKind,
    label: &str,
    detail: &str,
) -> egui::Response {
    let icon = match kind {
        StatusKind::Success => ToolbarIcon::Success,
        StatusKind::Warning => ToolbarIcon::Warning,
        StatusKind::Error => ToolbarIcon::Error,
        StatusKind::Info | StatusKind::Neutral => ToolbarIcon::Info,
    };
    let color = kind.foreground(ui.visuals());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let size = crate::toolbar_icons::BUTTON_ICON_SIZE;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
        crate::toolbar_icons::paint_icon(
            ui.painter(),
            icon,
            rect.center(),
            size / 16.0,
            egui::Stroke::new(1.5, color),
        );
        let response = ui.label(egui::RichText::new(label).strong());
        if !detail.is_empty() {
            ui.weak(detail);
        }
        response
    })
    .inner
}

/// An empty state with an icon and short guidance, centred in a panel area.
pub fn empty_state_with_icon(ui: &mut egui::Ui, icon: ToolbarIcon, title: &str, detail: &str) {
    let color = ui.visuals().weak_text_color();
    ui.vertical_centered(|ui| {
        ui.add_space(24.0);
        let size = 32.0;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
        crate::toolbar_icons::paint_icon(
            ui.painter(),
            icon,
            rect.center(),
            size / 16.0,
            egui::Stroke::new(1.5, color),
        );
        ui.add_space(4.0);
        ui.label(egui::RichText::new(title).strong());
        ui.add(egui::Label::new(egui::RichText::new(detail).color(color)).wrap());
        ui.add_space(24.0);
    });
}

/// [`page_tab`] with a leading shared icon.
pub fn icon_page_tab(
    ui: &mut egui::Ui,
    selected: bool,
    icon: ToolbarIcon,
    label: &str,
) -> egui::Response {
    ui.scope(|ui| {
        style_page_tab(ui.visuals_mut(), selected);
        ui.add(
            egui::Button::selectable(
                selected,
                (
                    crate::toolbar_icons::icon_atom(
                        icon,
                        crate::toolbar_icons::SMALL_BUTTON_ICON_SIZE,
                    ),
                    label,
                ),
            )
            .corner_radius(Radius::Default.corner()),
        )
    })
    .inner
}

/// Height of a [`nav_item`] with or without its second line, for rows that
/// place actions beside it and for hosts that fit the list to their height.
pub fn nav_item_height(ui: &egui::Ui, with_detail: bool) -> f32 {
    ui.spacing().interact_size.y + if with_detail { 18.0 } else { 4.0 }
}

/// One entry of a vertical section list: icon, label and a muted second line
/// with the current state; an empty `detail` gives a single-line entry. The
/// accessible name is the label alone, so the
/// changing detail never renames the control.
pub fn nav_item(
    ui: &mut egui::Ui,
    selected: bool,
    icon: ToolbarIcon,
    label: &str,
    detail: &str,
) -> egui::Response {
    let t = theme_for(ui.visuals());
    let title_font = TypographyRole::LabelMd.font();
    let detail_font = TypographyRole::LabelSm.font();
    let pad = Spacing::GutterMd.points();
    let height = nav_item_height(ui, !detail.is_empty());
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::click(),
    );
    let enabled = ui.is_enabled();
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, selected, label));
    if ui.is_rect_visible(rect) {
        let fill = if selected {
            t.surface_container_highest
        } else if response.hovered() {
            t.surface_container
        } else {
            egui::Color32::TRANSPARENT
        };
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, Radius::Default.corner(), fill);
        if selected {
            // A shape cue besides the fill, so selection is not colour-only.
            let bar = egui::Rect::from_min_size(rect.min, egui::vec2(3.0, height));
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
        let icon_center = egui::pos2(rect.left() + pad + 10.0, rect.center().y);
        crate::toolbar_icons::paint_icon(
            &painter,
            icon,
            icon_center,
            1.0,
            egui::Stroke::new(
                1.5,
                if selected {
                    t.primary
                } else {
                    t.on_surface_variant
                },
            ),
        );
        let left = icon_center.x + 10.0 + pad;
        let width = (rect.right() - pad - left).max(0.0);
        let line = |text: &str, font: egui::FontId, color: egui::Color32| {
            egui::WidgetText::from(egui::RichText::new(text).font(font).color(color)).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                width,
                egui::FontSelection::Default,
            )
        };
        let title = line(label, title_font, t.on_surface);
        let detail = line(detail, detail_font, t.on_surface_variant);
        let detail_height = if detail.is_empty() {
            0.0
        } else {
            detail.size().y
        };
        let top = rect.center().y - (title.size().y + detail_height) / 2.0;
        let detail_pos = egui::pos2(left, top + title.size().y);
        painter.galley(egui::pos2(left, top), title, t.on_surface);
        painter.galley(detail_pos, detail, t.on_surface_variant);
    }
    response
}

/// Content of a [`command_row`].
pub struct CommandRow<'a> {
    pub icon: ToolbarIcon,
    pub label: &'a str,
    /// Muted text at the right end: the section, or why the entry cannot run.
    pub detail: &'a str,
    pub shortcut: Option<&'a str>,
    pub enabled: bool,
}

/// One entry of a searchable command list: icon and label on the left, detail
/// and key binding on the right. The accessible name is the label alone; the
/// detail is its description. A disabled row can still be highlighted, so the
/// keyboard reaches the reason it shows.
pub fn command_row(ui: &mut egui::Ui, selected: bool, row: &CommandRow<'_>) -> egui::Response {
    let t = theme_for(ui.visuals());
    let pad = Spacing::GutterMd.points();
    let size = egui::vec2(ui.available_width(), nav_item_height(ui, false));
    ui.add_enabled_ui(row.enabled, |ui| {
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, row.enabled, selected, row.label)
        });
        if !row.detail.is_empty() {
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.set_description(row.detail.to_owned());
            });
        }
        if !ui.is_rect_visible(rect) {
            return response;
        }
        // The disabled fade of `ui.painter()` would hide the reason, so the
        // row states the disabled look with the muted text colour instead.
        let painter = ui.ctx().layer_painter(ui.layer_id());
        let painter = painter.with_clip_rect(ui.clip_rect().intersect(rect));
        let radius = Radius::Default.corner();
        if selected {
            painter.rect_filled(rect, radius, t.surface_container_highest);
            let bar = egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height()));
            painter.rect_filled(bar, 0.0, t.primary);
        } else if response.hovered() {
            painter.rect_filled(rect, radius, t.surface_container);
        }
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                radius,
                egui::Stroke::new(2.0, t.primary),
                egui::StrokeKind::Inside,
            );
        }
        let text_color = if row.enabled {
            t.on_surface
        } else {
            t.on_surface_variant
        };
        let icon_center = egui::pos2(rect.left() + pad + 10.0, rect.center().y);
        crate::toolbar_icons::paint_icon(
            &painter,
            row.icon,
            icon_center,
            1.0,
            egui::Stroke::new(1.5, t.on_surface_variant),
        );
        let line = |text: &str, font: egui::FontId, color: egui::Color32, width: f32| {
            egui::WidgetText::from(egui::RichText::new(text).font(font).color(color)).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                width.max(0.0),
                egui::FontSelection::Default,
            )
        };
        let left = icon_center.x + 10.0 + pad;
        let mut right = rect.right() - pad;
        let place = |galley: std::sync::Arc<egui::Galley>, x: f32, color: egui::Color32| {
            let y = rect.center().y - galley.size().y / 2.0;
            painter.galley(egui::pos2(x, y), galley, color);
        };
        if let Some(shortcut) = row.shortcut {
            let font = TypographyRole::MonoSm.font();
            let keys = line(shortcut, font, t.on_surface_variant, right - left);
            right -= keys.size().x;
            place(keys, right, t.on_surface_variant);
            right -= 2.0 * pad;
        }
        // The label keeps its full width; the detail uses what is left.
        let font = TypographyRole::LabelMd.font();
        let label = line(row.label, font, text_color, right - left);
        let room = right - left - label.size().x - 2.0 * pad;
        place(label, left, text_color);
        if !row.detail.is_empty() && room > 24.0 {
            let font = TypographyRole::LabelSm.font();
            let detail = line(row.detail, font, t.on_surface_variant, room);
            let x = right - detail.size().x;
            place(detail, x, t.on_surface_variant);
        }
        response
    })
    .inner
}

/// One child of a [`nav_item`], joined to it by tree lines. `last` ends the
/// vertical line at this row.
pub fn nav_child(ui: &mut egui::Ui, selected: bool, label: &str, last: bool) -> egui::Response {
    let t = theme_for(ui.visuals());
    let pad = Spacing::GutterMd.points();
    let height = ui.spacing().interact_size.y;
    let gap = ui.spacing().item_spacing.y;
    let (full, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    // The line starts below the parent's icon centre.
    let line_x = full.left() + pad + 10.0;
    let rect = egui::Rect::from_min_max(egui::pos2(line_x + pad, full.top()), full.max);
    let response = ui.interact(rect, ui.next_auto_id(), egui::Sense::click());
    ui.skip_ahead_auto_ids(1);
    let enabled = ui.is_enabled();
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, selected, label));
    if ui.is_rect_visible(full) {
        let line = egui::Stroke::new(1.0, t.outline);
        let bottom = if last { full.center().y } else { full.bottom() };
        ui.painter()
            .vline(line_x, (full.top() - gap)..=bottom, line);
        ui.painter()
            .hline(line_x..=rect.left(), full.center().y, line);
        let painter = ui.painter_at(rect);
        let radius = Radius::Default.corner();
        if selected {
            painter.rect_filled(rect, radius, t.surface_container_highest);
            let bar = egui::Rect::from_min_size(rect.min, egui::vec2(3.0, height));
            painter.rect_filled(bar, 0.0, t.primary);
        } else if response.hovered() {
            painter.rect_filled(rect, radius, t.surface_container);
        }
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                radius,
                egui::Stroke::new(2.0, t.primary),
                egui::StrokeKind::Inside,
            );
        }
        let text = egui::RichText::new(label).font(TypographyRole::LabelMd.font());
        let galley = egui::WidgetText::from(text).into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            (rect.width() - 2.0 * pad).max(0.0),
            egui::FontSelection::Default,
        );
        let pos = egui::pos2(rect.left() + pad, rect.center().y - galley.size().y / 2.0);
        painter.galley(pos, galley, t.on_surface);
    }
    response
}

/// Width of the label column shared by all [`form_row`]s, so fields align.
const FORM_LABEL_WIDTH: f32 = 128.0;

/// One labelled settings row: a fixed label column followed by the controls.
/// Narrow containers put the controls below the label. `contents` receives the
/// label's id for `labelled_by`, which keeps the field's accessible name.
pub fn form_row<R>(
    ui: &mut egui::Ui,
    label: &str,
    contents: impl FnOnce(&mut egui::Ui, egui::Id) -> R,
) -> R {
    let text = egui::RichText::new(label).color(theme_for(ui.visuals()).on_surface_variant);
    if ui.available_width() < FORM_LABEL_WIDTH * 2.5 {
        let id = ui.label(text).id;
        return ui.horizontal_wrapped(|ui| contents(ui, id)).inner;
    }
    ui.horizontal(|ui| {
        let height = ui.spacing().interact_size.y;
        let id = ui
            .allocate_ui_with_layout(
                egui::vec2(FORM_LABEL_WIDTH, height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(FORM_LABEL_WIDTH);
                    ui.label(text).id
                },
            )
            .inner;
        ui.horizontal_wrapped(|ui| {
            // Separate neighbouring choices, so each label reads with its own mark.
            ui.spacing_mut().item_spacing.x = Spacing::GutterMd.points();
            contents(ui, id)
        })
        .inner
    })
    .inner
}

/// Editor width that leaves room for a trailing "Browse…" action in the row.
pub fn path_field_width(ui: &egui::Ui) -> f32 {
    (ui.available_width() - 96.0).clamp(120.0, 440.0)
}

/// A persistent inline notification; the host owns dismissal and lifetime.
pub fn notification<R>(
    ui: &mut egui::Ui,
    kind: StatusKind,
    title: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let (fill, foreground) = kind.container(ui.visuals());
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, kind.foreground(ui.visuals())))
        .corner_radius(Radius::Default.corner())
        .inner_margin(egui::Margin::same(Spacing::GutterSm.points() as i8))
        .show(ui, |ui| {
            ui.visuals_mut().override_text_color = Some(foreground);
            ui.strong(title);
            contents(ui)
        })
}

/// A native modal; caller interprets its outcome and cancellation.
pub fn dialog<R>(
    ctx: &egui::Context,
    id: egui::Id,
    title: &str,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::ModalResponse<R> {
    egui::Modal::new(id).show(ctx, |ui| {
        ui.heading(title);
        contents(ui)
    })
}

/// Contextual empty state, for a panel that permits explanatory text.
/// Do not use this in the normal empty Trace table.
pub fn empty_state(ui: &mut egui::Ui, message: &str) -> egui::Response {
    ui.weak(message)
}

/// Native typed drag source; the host supplies an application-level payload.
pub fn drag_source<P: Any + Send + Sync, R>(
    ui: &mut egui::Ui,
    id: egui::Id,
    payload: P,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    ui.dnd_drag_source(id, payload, contents)
}

/// Native typed drop target; receiving a payload is not an implicit command.
/// The host must revalidate target, identity and authorization before mutation.
pub fn drop_zone<P: Any + Send + Sync, R>(
    ui: &mut egui::Ui,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> (egui::InnerResponse<R>, Option<Arc<P>>) {
    let t = theme_for(ui.visuals());
    let frame = egui::Frame::new()
        .fill(t.surface)
        .stroke(egui::Stroke::new(1.0, control_outline_for(ui.visuals())))
        .corner_radius(Radius::Default.corner())
        .inner_margin(egui::Margin::same(Spacing::GutterSm.points() as i8));
    ui.dnd_drop_zone(frame, contents)
}

/// Native typed drop target that wraps a whole content area. It stays visually
/// quiet (hairline outline, no fill) until a drag is in flight, when egui
/// highlights it; the host must revalidate the payload before any mutation.
pub fn drop_area<P: Any + Send + Sync, R>(
    ui: &mut egui::Ui,
    contents: impl FnOnce(&mut egui::Ui) -> R,
) -> (egui::InnerResponse<R>, Option<Arc<P>>) {
    let t = theme_for(ui.visuals());
    let frame = egui::Frame::new()
        .stroke(egui::Stroke::new(1.0, t.outline_variant))
        .inner_margin(egui::Margin::same(Spacing::GutterSm.points() as i8));
    ui.dnd_drop_zone(frame, contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design_system::{configure_density, configure_theme, Density};

    #[test]
    fn action_icons_follow_the_leading_verb_only() {
        assert_eq!(action_icon("Copy JSON report"), Some(ToolbarIcon::Copy));
        assert_eq!(action_icon("Delete"), Some(ToolbarIcon::Delete));
        assert_eq!(action_icon("+ Frame"), None);
        assert_eq!(action_icon("Add channel"), Some(ToolbarIcon::Add));
        assert_eq!(
            action_icon("Browse folders…"),
            Some(ToolbarIcon::OpenProject)
        );
        assert_eq!(action_icon("Clear filters"), Some(ToolbarIcon::ClearFilter));
        assert_eq!(action_icon("Clear search"), Some(ToolbarIcon::Close));
        assert_eq!(action_icon("Re-arm"), Some(ToolbarIcon::Reset));
        assert_eq!(action_icon("Stop all scripts"), Some(ToolbarIcon::Stop));
        // Nouns and unknown verbs stay text-only rather than guessing.
        assert_eq!(action_icon("Overlay"), None);
        assert_eq!(action_icon("Widgets"), None);
        assert_eq!(action_icon(""), None);
    }

    #[test]
    fn narrow_toolbars_flow_buttons_to_new_rows_instead_of_wrapping_labels() {
        let ctx = egui::Context::default();
        configure_theme(&ctx);
        frame_with_click(&ctx, None, |ui| {
            ui.set_max_width(180.0);
            let mut heights = Vec::new();
            let toolbar = chrome(ui, ChromeKind::WidgetToolbar, |ui| {
                for label in ["Overlay", "Fit all", "Measure visible range", "Reset view"] {
                    let rect = button(ui, ButtonKind::Quiet, label, true).rect;
                    assert!(rect.right() <= 181.0, "{label} overflows: {rect:?}");
                    heights.push(rect.height());
                }
            });
            // Every button stays one line high; the toolbar grows by rows.
            let single = heights[0];
            assert!(
                heights.iter().all(|h| (h - single).abs() < 0.5),
                "{heights:?}"
            );
            assert!(toolbar.response.rect.height() < single * 5.0);
        });
    }

    #[test]
    fn icon_buttons_keep_the_label_as_accessible_text_and_follow_enablement() {
        let ctx = egui::Context::default();
        configure_theme(&ctx);
        frame_with_click(&ctx, None, |ui| {
            let plain = button(ui, ButtonKind::Secondary, "Overlay", true);
            let iconic = button(ui, ButtonKind::Secondary, "Copy", false);
            assert!(!iconic.enabled());
            assert!(plain.enabled());
            // The icon adds width but never height.
            assert!((iconic.rect.height() - plain.rect.height()).abs() < 0.5);
        });
    }

    #[test]
    fn slider_rail_contrasts_with_chrome_rows_in_both_themes() {
        let ctx = egui::Context::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            configure_theme(&ctx);
            ctx.set_theme(theme);
            let mut value = 0.5_f32;
            let mut rail = None;
            frame_with_click(&ctx, None, |ui| {
                slider(ui, true, egui::Slider::new(&mut value, 0.0..=1.0));
                // The override is scoped to the slider.
                assert_eq!(
                    ui.visuals().widgets.inactive.bg_fill,
                    ui.visuals().faint_bg_color
                );
                rail = Some(control_outline_for(ui.visuals()));
                assert_ne!(rail, Some(ui.visuals().faint_bg_color));
                assert_ne!(rail, Some(ui.visuals().panel_fill));
            });
            assert!(rail.is_some(), "{theme:?}");
        }
    }

    /// Runs one frame with an optional primary click at `click`.
    fn frame_with_click(
        ctx: &egui::Context,
        click: Option<egui::Pos2>,
        contents: impl FnMut(&mut egui::Ui),
    ) {
        let mut events = Vec::new();
        if let Some(pos) = click {
            events.push(egui::Event::PointerMoved(pos));
            for pressed in [true, false] {
                events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let mut contents = contents;
        let mut output = ctx.run_ui(input, |ui| contents(ui));
        output.textures_delta.clear();
    }

    #[test]
    fn narrow_search_resets_only_its_query_and_returns_focus() {
        let ctx = egui::Context::default();
        let mut query = String::from("engine");
        let mut target = None;
        for _ in 0..2 {
            let click = target;
            frame_with_click(&ctx, click, |ui| {
                ui.set_max_width(160.0);
                let field = search_field(ui, "test", "Find", &mut query, "Name");
                let center = field.rect.right_center()
                    + egui::vec2(
                        ui.spacing().item_spacing.x + ui.spacing().interact_size.y / 2.0,
                        0.0,
                    );
                assert!(ui.max_rect().contains(center));
                target = Some(center);
                if click.is_some() {
                    assert!(field.has_focus());
                }
            });
        }
        assert!(query.is_empty());
    }

    #[test]
    fn form_menu_stays_open_when_its_text_field_is_clicked() {
        let ctx = egui::Context::default();
        let mut text = String::new();
        let mut button = egui::Rect::NOTHING;
        let mut field = egui::Rect::NOTHING;
        let mut open = false;
        let mut draw = |ui: &mut egui::Ui, button: &mut egui::Rect, field: &mut egui::Rect| {
            let menu = form_menu(ui, "+", |ui| {
                *field = ui.text_edit_singleline(&mut text).rect;
            });
            *button = menu.response.rect;
            menu.inner.is_some()
        };
        frame_with_click(&ctx, None, |ui| open = draw(ui, &mut button, &mut field));
        assert!(!open);
        frame_with_click(&ctx, Some(button.center()), |ui| {
            open = draw(ui, &mut button, &mut field)
        });
        for _ in 0..2 {
            frame_with_click(&ctx, None, |ui| open = draw(ui, &mut button, &mut field));
        }
        assert!(open, "menu did not open");
        assert!(field.is_positive());
        frame_with_click(&ctx, Some(field.center()), |ui| {
            open = draw(ui, &mut button, &mut field)
        });
        frame_with_click(&ctx, None, |ui| open = draw(ui, &mut button, &mut field));
        assert!(open, "clicking the text field closed the form menu");
        // A click outside still dismisses it.
        frame_with_click(&ctx, Some(egui::pos2(790.0, 590.0)), |ui| {
            open = draw(ui, &mut button, &mut field)
        });
        frame_with_click(&ctx, None, |ui| open = draw(ui, &mut button, &mut field));
        assert!(!open, "clicking outside did not dismiss the form menu");
    }

    #[test]
    fn form_menu_keeps_open_while_an_inline_choice_is_selected() {
        let ctx = egui::Context::default();
        let mut choice = 0_u8;
        let mut button = egui::Rect::NOTHING;
        let mut option = egui::Rect::NOTHING;
        let mut open = false;
        let mut draw = |ui: &mut egui::Ui, button: &mut egui::Rect, option: &mut egui::Rect| {
            let menu = form_menu(ui, "Manage", |ui| {
                ui.selectable_value(&mut choice, 0, "zero");
                *option = ui.selectable_value(&mut choice, 1, "one").rect;
            });
            *button = menu.response.rect;
            menu.inner.is_some()
        };
        frame_with_click(&ctx, None, |ui| open = draw(ui, &mut button, &mut option));
        frame_with_click(&ctx, Some(button.center()), |ui| {
            open = draw(ui, &mut button, &mut option)
        });
        for _ in 0..2 {
            frame_with_click(&ctx, None, |ui| open = draw(ui, &mut button, &mut option));
        }
        assert!(open);
        frame_with_click(&ctx, Some(option.center()), |ui| {
            open = draw(ui, &mut button, &mut option)
        });
        frame_with_click(&ctx, None, |ui| open = draw(ui, &mut button, &mut option));
        assert_eq!(choice, 1);
        assert!(open, "choosing an inline option closed the form menu");
    }

    #[test]
    fn prominent_buttons_keep_semantic_edges_and_focus_width() {
        let ctx = egui::Context::default();
        configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let style = ctx.style_of(theme);
            let tokens = theme_for(&style.visuals);
            for (kind, edge, fill, text) in [
                (
                    ButtonKind::Primary,
                    tokens.primary,
                    tokens.primary_container,
                    tokens.on_primary_container,
                ),
                (
                    ButtonKind::Destructive,
                    tokens.error,
                    tokens.error_container,
                    tokens.on_error_container,
                ),
            ] {
                let mut v = style.visuals.clone();
                style_button(&mut v, kind);
                assert_eq!(v.widgets.inactive.bg_stroke.color, edge);
                assert_eq!(v.widgets.inactive.bg_fill, fill);
                assert_eq!(v.widgets.inactive.fg_stroke.color, text);
                assert!(v.widgets.active.bg_stroke.width > v.widgets.hovered.bg_stroke.width);
            }
        }
    }

    #[test]
    fn page_chrome_distinguishes_navigation_and_tab_states() {
        let ctx = egui::Context::default();
        configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let style = ctx.style_of(theme);
            let tokens = theme_for(&style.visuals);
            assert_eq!(
                chrome_fill(ChromeKind::PageStrip, &tokens),
                tokens.surface_container_high
            );
            for kind in [
                ChromeKind::Menu,
                ChromeKind::GlobalToolbar,
                ChromeKind::WidgetToolbar,
                ChromeKind::WidgetTitle,
                ChromeKind::StatusBar,
            ] {
                assert_eq!(chrome_fill(kind, &tokens), tokens.surface_container);
            }

            let mut selected = style.visuals.clone();
            style_page_tab(&mut selected, true);
            assert_eq!(selected.selection.bg_fill, tokens.surface_container_lowest);
            assert_eq!(selected.selection.stroke.color, tokens.primary);
            assert_eq!(selected.override_text_color, Some(tokens.on_surface));

            let mut inactive = style.visuals.clone();
            style_page_tab(&mut inactive, false);
            assert_eq!(
                inactive.widgets.inactive.bg_fill,
                egui::Color32::TRANSPARENT
            );
            assert_eq!(inactive.widgets.inactive.bg_stroke, egui::Stroke::NONE);
            assert_eq!(
                inactive.widgets.inactive.fg_stroke.color,
                tokens.on_surface_variant
            );
            assert_eq!(
                inactive.widgets.hovered.weak_bg_fill,
                tokens.surface_container
            );
            assert_eq!(inactive.widgets.hovered.fg_stroke.color, tokens.on_surface);
            assert_eq!(inactive.widgets.active, style.visuals.widgets.active);
            assert_eq!(
                inactive.widgets.hovered.bg_stroke,
                style.visuals.widgets.hovered.bg_stroke
            );
        }
    }

    #[test]
    fn shared_components_render_in_each_theme_and_density() {
        let ctx = egui::Context::default();
        configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                configure_density(&ctx, density);
                for scale in [1.0, 1.5, 2.0] {
                    ctx.set_pixels_per_point(scale);
                    let mut output =
                        ctx.run_ui(egui::RawInput::default(), |ui| {
                            chrome(ui, ChromeKind::GlobalToolbar, |ui| {
                                assert!(button(ui, ButtonKind::Primary, "Apply", true).enabled());
                                assert!(
                                    !button(ui, ButtonKind::Destructive, "Delete", false).enabled()
                                );
                                toggle_button(ui, true, "Selected", true);
                            });
                            let mut text = String::new();
                            let mut number = 1;
                            let mut checked = false;
                            let mut mode = 0;
                            search_field(ui, "search", "Search", &mut text, "CAN ID");
                            numeric_field(ui, "Cycle", egui::DragValue::new(&mut number));
                            checkbox(ui, &mut checked, "BRS");
                            radio(ui, &mut mode, 1, "CAN FD");
                            combo(ui, "combo", "Mode", "CAN", |ui| ui.label("CAN FD"));
                            table(ui, "table", true, |ui| {
                                table_header(ui, "CAN ID");
                                ui.end_row();
                                ui.monospace("0x18FEF100");
                                ui.end_row();
                            });
                            status(ui, StatusKind::Success, "Bus online");
                            notification(ui, StatusKind::Warning, "Warning", |ui| {
                                ui.label("Synthetic sample")
                            });
                            page_tab(ui, true, "Page 1");
                            empty_state(ui, "No widgets");
                            assert!(table_row_content_height(ui) > 0.0);
                        });
                    output.textures_delta.clear();
                }
            }
        }
    }
}
