//! Compact, font-independent icons for desktop engineering toolbars.

use eframe::egui;

/// Font-independent toolbar symbols, shared by desktop engineering panels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    DockLeft,
    DockRight,
    DockTop,
    DockBottom,
    Export,
    Apply,
    Save,
    ClearFilter,
    AddFilter,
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
    Pin,
    Star,
    StarFilled,
    Maximize,
    Restore,
    Copy,
    Delete,
    Edit,
    ArrowUp,
    ArrowDown,
    Reset,
    Connect,
    Disconnect,
    Target,
    Reveal,
    /// Closed eye, the opposite of [`Self::Reveal`].
    Conceal,
    Import,
    Send,
    Record,
    Expand,
    Collapse,
    Table,
    Gauge,
    Network,
    Pulse,
    Bolt,
    Bars,
    Shield,
    Code,
    Terminal,
    Grip,
    FixedMode,
    Minimize,
    /// Kinds of variables: a box with its members below.
    Structure,
    /// Two boxes on the same place.
    Union,
    Array,
    Pointer,
    /// Four bits, one of them chosen.
    Bitfield,
    Enumeration,
    /// Values as they look in a plot: in steps, smooth or on and off.
    Integer,
    Float,
    Boolean,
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
    paint_icon(
        ui.painter(),
        icon,
        center,
        icon_scale,
        egui::Stroke::new(1.5, color),
    );
    response
        .on_hover_text(tooltip)
        .on_disabled_hover_text(tooltip)
}

/// Logical size of an icon leading a regular text button.
pub const BUTTON_ICON_SIZE: f32 = 14.0;
/// Logical size of an icon leading a compact (`small`) text button.
pub const SMALL_BUTTON_ICON_SIZE: f32 = 12.0;

/// An inline atom that paints a shared vector icon in the text colour of its
/// containing widget, so hover, selection and disabled states follow the
/// native widget styling automatically.
#[must_use]
pub fn icon_atom<'a>(icon: ToolbarIcon, size: f32) -> egui::Atom<'a> {
    egui::Atom::paint(egui::vec2(size, size), move |ui, args| {
        paint_icon(
            ui.painter(),
            icon,
            args.rect.center(),
            size / 16.0,
            egui::Stroke::new(1.5, args.fallback_text_color),
        );
    })
}

/// A regular egui button with a leading shared icon and a visible label. The
/// label remains the accessible name; callers keep `add`/`add_enabled`, sizing
/// and the command they bind, so converting a text button is a local change.
pub fn icon_button<'a>(icon: ToolbarIcon, label: impl Into<egui::WidgetText>) -> egui::Button<'a> {
    egui::Button::new((icon_atom(icon, BUTTON_ICON_SIZE), label.into()))
}

/// Compact variant of [`icon_button`] for dense rows and inline row actions.
pub fn small_icon_button<'a>(
    icon: ToolbarIcon,
    label: impl Into<egui::WidgetText>,
) -> egui::Button<'a> {
    egui::Button::new((icon_atom(icon, SMALL_BUTTON_ICON_SIZE), label.into())).small()
}

/// A frameless square icon action for dense chrome such as a dock tab strip.
/// It shows a frame only on hover or focus, keeps `name` as its accessible
/// name and explains itself with `tooltip`.
pub fn compact_icon(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    name: &str,
    tooltip: &str,
) -> egui::Response {
    let side = ui.spacing().interact_size.y.clamp(18.0, 22.0);
    let response = ui.add(
        egui::Button::new(icon_atom(icon, SMALL_BUTTON_ICON_SIZE + 1.0))
            .frame_when_inactive(false)
            .min_size(egui::vec2(side, side)),
    );
    response.clone().accessible_name(name.to_owned());
    response.on_hover_text(tooltip)
}

/// Width taken by [`compact_icon`], for rows that reserve a column for it.
#[must_use]
pub fn compact_icon_width(ui: &egui::Ui) -> f32 {
    let side = ui.spacing().interact_size.y.clamp(18.0, 22.0);
    (SMALL_BUTTON_ICON_SIZE + 1.0 + 2.0 * ui.spacing().button_padding.x)
        .max(side)
        .ceil()
}

/// Optional semantic accent for a labelled toolbar button.
#[derive(Clone, Copy)]
pub struct ToolbarAccent {
    /// Foreground and border colour; always paired with a text label.
    pub color: egui::Color32,
}

/// Width reserved by [`toolbar_labeled`] for `label` and an optional shortcut hint.
#[must_use]
pub fn labeled_width(ui: &egui::Ui, label: &str, shortcut: Option<&str>) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let color = ui.visuals().text_color();
    let text = ui.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(label.to_owned(), font.clone(), color)
            .size()
            .x
    });
    let hint = shortcut.map_or(0.0, |hint| {
        ui.fonts_mut(|fonts| fonts.layout_no_wrap(hint.to_owned(), font, color).size().x)
            + 2.0 * ui.spacing().item_spacing.x
    });
    let pad = ui.spacing().button_padding.x;
    let icon = ui.spacing().icon_width.max(16.0);
    2.0 * pad + icon + ui.spacing().icon_spacing + text + hint
}

/// A toolbar button with a vector icon followed by a visible text label and an
/// optional right-aligned shortcut hint. `reserve` lists alternative labels whose
/// widest member fixes the geometry so state changes never shift neighbours.
/// The accessible name is `name`, independent of the visible label.
#[allow(clippy::too_many_arguments)]
pub fn toolbar_labeled(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    label: &str,
    reserve: &[&str],
    shortcut: Option<&str>,
    name: &str,
    tooltip: &str,
    accent: Option<ToolbarAccent>,
    enabled: bool,
) -> egui::Response {
    let height = ui.spacing().interact_size.y.max(24.0);
    let width = reserve
        .iter()
        .chain(std::iter::once(&label))
        .map(|candidate| labeled_width(ui, candidate, shortcut))
        .fold(0.0_f32, f32::max);
    let mut button = egui::Button::new("").min_size(egui::vec2(width, height));
    if let Some(accent) = accent {
        button = button
            .fill(accent.color.gamma_multiply(0.18))
            .stroke(egui::Stroke::new(1.0, accent.color));
    }
    let response = ui.add_enabled(enabled, button);
    response.clone().accessible_name(name.to_owned());
    let mut color = accent
        .map(|accent| accent.color)
        .unwrap_or_else(|| ui.style().interact(&response).fg_stroke.color);
    if !enabled && ui.is_enabled() && accent.is_none() {
        color = color.gamma_multiply(ui.visuals().disabled_alpha);
    }
    let pad = ui.spacing().button_padding.x;
    let icon_width = ui.spacing().icon_width.max(16.0);
    let icon_scale = icon_width / 16.0;
    let rect = response.rect;
    paint_icon(
        ui.painter(),
        icon,
        egui::pos2(rect.left() + pad + icon_width / 2.0, rect.center().y),
        icon_scale,
        egui::Stroke::new(1.5, color),
    );
    let font = egui::TextStyle::Button.resolve(ui.style());
    ui.painter().text(
        egui::pos2(
            rect.left() + pad + icon_width + ui.spacing().icon_spacing,
            rect.center().y,
        ),
        egui::Align2::LEFT_CENTER,
        label,
        font.clone(),
        color,
    );
    if let Some(hint) = shortcut {
        ui.painter().text(
            egui::pos2(rect.right() - pad, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            hint,
            font,
            ui.visuals().weak_text_color(),
        );
    }
    response
        .on_hover_text(tooltip)
        .on_disabled_hover_text(tooltip)
}

/// Paints one shared vector icon centred at `center`; `scale` 1.0 fits 16 points.
pub fn paint_icon(
    painter: &egui::Painter,
    icon: ToolbarIcon,
    center: egui::Pos2,
    scale: f32,
    stroke: egui::Stroke,
) {
    let icon_scale = scale;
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
        ToolbarIcon::DockLeft
        | ToolbarIcon::DockRight
        | ToolbarIcon::DockTop
        | ToolbarIcon::DockBottom => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (7.0, 6.0),
                (-7.0, 6.0),
                (-7.0, -6.0),
            ]);
            let (a, b) = match icon {
                ToolbarIcon::DockLeft => ((-6.0, -5.0), (-3.0, 5.0)),
                ToolbarIcon::DockRight => ((3.0, -5.0), (6.0, 5.0)),
                ToolbarIcon::DockTop => ((-6.0, -5.0), (6.0, -2.0)),
                _ => ((-6.0, 2.0), (6.0, 5.0)),
            };
            painter.rect_filled(
                egui::Rect::from_two_pos(point(a), point(b)),
                0.0,
                stroke.color,
            );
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
            // The arrow leaves the tray, distinct from Live's arrow onto a bar.
            line(&[(0.0, 2.0), (0.0, -7.0)]);
            line(&[(-4.0, -3.0), (0.0, -7.0), (4.0, -3.0)]);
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
        ToolbarIcon::Properties => {
            line(&[
                (-6.0, -7.0),
                (6.0, -7.0),
                (6.0, 7.0),
                (-6.0, 7.0),
                (-6.0, -7.0),
            ]);
            for y in [-3.0, 0.5, 4.0] {
                painter.circle_filled(point((-3.0, y)), 0.9 * icon_scale, stroke.color);
                line(&[(-1.0, y), (4.0, y)]);
            }
        }
        ToolbarIcon::Table => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (7.0, 6.0),
                (-7.0, 6.0),
                (-7.0, -6.0),
            ]);
            line(&[(-7.0, -2.0), (7.0, -2.0)]);
            line(&[(-7.0, 2.0), (7.0, 2.0)]);
            line(&[(-3.0, -6.0), (-3.0, 6.0)]);
        }
        ToolbarIcon::Gauge => {
            line(&[
                (-7.0, 4.0),
                (-6.5, 0.0),
                (-5.0, -3.5),
                (-2.5, -5.5),
                (0.0, -6.0),
                (2.5, -5.5),
                (5.0, -3.5),
                (6.5, 0.0),
                (7.0, 4.0),
            ]);
            line(&[(0.0, 4.0), (4.0, -2.0)]);
            painter.circle_filled(point((0.0, 4.0)), 1.5 * icon_scale, stroke.color);
        }
        ToolbarIcon::Network => {
            // Three nodes on one shared bus line.
            line(&[(-8.0, 5.0), (8.0, 5.0)]);
            for x in [-5.0, 0.0, 5.0] {
                line(&[(x, 5.0), (x, -1.0)]);
                line(&[
                    (x - 2.0, -1.0),
                    (x + 2.0, -1.0),
                    (x + 2.0, -5.0),
                    (x - 2.0, -5.0),
                    (x - 2.0, -1.0),
                ]);
            }
        }
        ToolbarIcon::Pulse => line(&[
            (-8.0, 0.0),
            (-4.0, 0.0),
            (-2.0, -6.0),
            (1.0, 6.0),
            (3.0, -2.0),
            (4.5, 0.0),
            (8.0, 0.0),
        ]),
        ToolbarIcon::Bolt => line(&[
            (2.0, -8.0),
            (-5.0, 1.0),
            (0.0, 1.0),
            (-2.0, 8.0),
            (5.0, -1.0),
            (0.0, -1.0),
            (2.0, -8.0),
        ]),
        ToolbarIcon::Bars => {
            line(&[(-7.0, 7.0), (7.0, 7.0)]);
            for (x, top) in [(-4.5, 1.0), (0.0, -6.0), (4.5, -2.0)] {
                line(&[
                    (x - 1.5, 7.0),
                    (x - 1.5, top),
                    (x + 1.5, top),
                    (x + 1.5, 7.0),
                ]);
            }
        }
        ToolbarIcon::Shield => {
            line(&[
                (0.0, -7.0),
                (6.0, -5.0),
                (6.0, 0.0),
                (3.0, 5.0),
                (0.0, 7.0),
                (-3.0, 5.0),
                (-6.0, 0.0),
                (-6.0, -5.0),
                (0.0, -7.0),
            ]);
            line(&[(-3.0, 0.0), (-1.0, 2.0), (3.0, -2.0)]);
        }
        ToolbarIcon::Code => {
            line(&[(-3.0, -5.0), (-7.0, 0.0), (-3.0, 5.0)]);
            line(&[(3.0, -5.0), (7.0, 0.0), (3.0, 5.0)]);
            line(&[(1.5, -6.0), (-1.5, 6.0)]);
        }
        ToolbarIcon::Terminal => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (7.0, 6.0),
                (-7.0, 6.0),
                (-7.0, -6.0),
            ]);
            line(&[(-4.0, -2.5), (-1.0, 0.0), (-4.0, 2.5)]);
            line(&[(1.0, 3.0), (4.5, 3.0)]);
        }
        ToolbarIcon::FixedMode => {
            // One row per message, updated in place.
            for y in [-5.0, 0.0, 5.0] {
                line(&[(-7.0, y), (0.0, y)]);
            }
            line(&[
                (7.0, 0.0),
                (6.2, 2.4),
                (4.0, 3.5),
                (1.8, 2.4),
                (1.0, 0.0),
                (1.8, -2.4),
                (4.0, -3.5),
                (6.2, -2.4),
            ]);
            line(&[(6.2, -5.0), (6.2, -2.4), (8.6, -2.4)]);
        }
        ToolbarIcon::Grip => {
            for x in [-2.5, 2.5] {
                for y in [-5.0, 0.0, 5.0] {
                    painter.circle_filled(point((x, y)), 1.3 * icon_scale, stroke.color);
                }
            }
        }
        ToolbarIcon::Settings => {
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
        ToolbarIcon::Minimize => line(&[(-6.0, 5.0), (6.0, 5.0)]),
        ToolbarIcon::Maximize => {
            line(&[
                (-6.0, -6.0),
                (6.0, -6.0),
                (6.0, 6.0),
                (-6.0, 6.0),
                (-6.0, -6.0),
            ]);
        }
        ToolbarIcon::Restore => {
            line(&[
                (-6.0, -2.0),
                (2.0, -2.0),
                (2.0, 6.0),
                (-6.0, 6.0),
                (-6.0, -2.0),
            ]);
            line(&[
                (-2.0, -2.0),
                (-2.0, -6.0),
                (6.0, -6.0),
                (6.0, 2.0),
                (2.0, 2.0),
            ]);
        }
        ToolbarIcon::Star | ToolbarIcon::StarFilled => {
            // Tips and inner corners in turn, clockwise from the top.
            let corners: [(f32, f32); 10] = std::array::from_fn(|index| {
                let angle = index as f32 * std::f32::consts::PI / 5.0;
                let radius = if index % 2 == 0 { 7.5 } else { 3.2 };
                (radius * angle.sin(), 0.5 - radius * angle.cos())
            });
            if icon == ToolbarIcon::StarFilled {
                let fill = |points: Vec<egui::Pos2>| {
                    let none = egui::Stroke::NONE;
                    painter.add(egui::Shape::convex_polygon(points, stroke.color, none));
                };
                fill(
                    corners
                        .iter()
                        .skip(1)
                        .step_by(2)
                        .copied()
                        .map(point)
                        .collect(),
                );
                for tip in (0..10).step_by(2) {
                    let ends = [(tip + 9) % 10, tip, tip + 1];
                    fill(ends.map(|index| point(corners[index])).to_vec());
                }
            }
            line(&corners);
            line(&[corners[9], corners[0]]);
        }
        ToolbarIcon::Pin => {
            line(&[(-4.0, -7.0), (4.0, -7.0)]);
            line(&[(-3.0, -7.0), (-3.0, -1.0)]);
            line(&[(3.0, -7.0), (3.0, -1.0)]);
            line(&[(-6.0, -1.0), (6.0, -1.0)]);
            line(&[(0.0, -1.0), (0.0, 7.0)]);
        }
        ToolbarIcon::Copy => {
            line(&[
                (-3.0, -3.0),
                (7.0, -3.0),
                (7.0, 7.0),
                (-3.0, 7.0),
                (-3.0, -3.0),
            ]);
            line(&[(-7.0, 3.0), (-7.0, -7.0), (3.0, -7.0)]);
        }
        ToolbarIcon::Delete => {
            line(&[(-7.0, -4.0), (7.0, -4.0)]);
            line(&[(-3.0, -4.0), (-3.0, -7.0), (3.0, -7.0), (3.0, -4.0)]);
            line(&[(-5.0, -4.0), (-4.0, 7.0), (4.0, 7.0), (5.0, -4.0)]);
            line(&[(-1.5, -1.0), (-1.5, 4.0)]);
            line(&[(1.5, -1.0), (1.5, 4.0)]);
        }
        ToolbarIcon::Edit => {
            line(&[
                (-6.0, 7.0),
                (-6.0, 3.0),
                (4.0, -7.0),
                (8.0, -3.0),
                (-2.0, 7.0),
                (-6.0, 7.0),
            ]);
            line(&[(1.0, -4.0), (5.0, 0.0)]);
        }
        ToolbarIcon::ArrowUp => {
            line(&[(0.0, 7.0), (0.0, -6.0)]);
            line(&[(-5.0, -1.0), (0.0, -6.0), (5.0, -1.0)]);
        }
        ToolbarIcon::ArrowDown => {
            line(&[(0.0, -7.0), (0.0, 6.0)]);
            line(&[(-5.0, 1.0), (0.0, 6.0), (5.0, 1.0)]);
        }
        ToolbarIcon::Reset => {
            line(&[
                (-6.0, -2.0),
                (-3.0, -6.0),
                (3.0, -6.0),
                (6.0, -3.0),
                (6.0, 3.0),
                (3.0, 6.0),
                (-3.0, 6.0),
                (-6.0, 3.0),
            ]);
            line(&[(-1.0, -2.0), (-6.0, -2.0), (-6.0, -7.0)]);
        }
        ToolbarIcon::Connect | ToolbarIcon::Disconnect => {
            // Plug: two prongs, a body and a cable.
            line(&[(-3.0, -7.0), (-3.0, -3.0)]);
            line(&[(3.0, -7.0), (3.0, -3.0)]);
            line(&[
                (-6.0, -3.0),
                (6.0, -3.0),
                (6.0, 1.0),
                (3.0, 4.0),
                (-3.0, 4.0),
                (-6.0, 1.0),
                (-6.0, -3.0),
            ]);
            line(&[(0.0, 4.0), (0.0, 8.0)]);
            if matches!(icon, ToolbarIcon::Disconnect) {
                line(&[(-8.0, -8.0), (8.0, 8.0)]);
            }
        }
        ToolbarIcon::Target => {
            painter.circle_stroke(center, 5.0 * icon_scale, stroke);
            painter.circle_filled(center, 1.5 * icon_scale, stroke.color);
            line(&[(0.0, -8.0), (0.0, -5.0)]);
            line(&[(0.0, 5.0), (0.0, 8.0)]);
            line(&[(-8.0, 0.0), (-5.0, 0.0)]);
            line(&[(5.0, 0.0), (8.0, 0.0)]);
        }
        ToolbarIcon::Reveal => {
            line(&[
                (-8.0, 0.0),
                (-4.0, -4.0),
                (4.0, -4.0),
                (8.0, 0.0),
                (4.0, 4.0),
                (-4.0, 4.0),
                (-8.0, 0.0),
            ]);
            painter.circle_stroke(center, 2.5 * icon_scale, stroke);
        }
        ToolbarIcon::Structure => {
            painter.rect_filled(
                egui::Rect::from_two_pos(point((-7.0, -7.0)), point((-1.0, -3.0))),
                0.0,
                stroke.color,
            );
            line(&[(-4.0, -3.0), (-4.0, 5.5), (0.0, 5.5)]);
            line(&[(-4.0, 0.5), (0.0, 0.5)]);
            line(&[(2.0, 0.5), (7.0, 0.5)]);
            line(&[(2.0, 5.5), (7.0, 5.5)]);
        }
        ToolbarIcon::Union => {
            line(&[
                (-7.0, -6.0),
                (3.0, -6.0),
                (3.0, 2.0),
                (-7.0, 2.0),
                (-7.0, -6.0),
            ]);
            line(&[
                (-3.0, -2.0),
                (7.0, -2.0),
                (7.0, 6.0),
                (-3.0, 6.0),
                (-3.0, -2.0),
            ]);
        }
        ToolbarIcon::Array => {
            for at in [-6.0, -2.0, 2.0, 6.0] {
                line(&[(-6.0, at), (6.0, at)]);
                line(&[(at, -6.0), (at, 6.0)]);
            }
        }
        ToolbarIcon::Pointer => {
            painter.circle_filled(point((-5.0, 0.0)), 2.0 * icon_scale, stroke.color);
            line(&[(-5.0, 0.0), (7.0, 0.0)]);
            line(&[(3.0, -4.0), (7.0, 0.0), (3.0, 4.0)]);
        }
        ToolbarIcon::Bitfield => {
            line(&[
                (-7.0, -3.5),
                (7.0, -3.5),
                (7.0, 3.5),
                (-7.0, 3.5),
                (-7.0, -3.5),
            ]);
            line(&[(-3.5, -3.5), (-3.5, 3.5)]);
            line(&[(3.5, -3.5), (3.5, 3.5)]);
            painter.rect_filled(
                egui::Rect::from_two_pos(point((0.0, -3.5)), point((3.5, 3.5))),
                0.0,
                stroke.color,
            );
        }
        ToolbarIcon::Enumeration => {
            for y in [-5.0, 0.0, 5.0] {
                painter.circle_filled(point((-5.5, y)), 1.5 * icon_scale, stroke.color);
                line(&[(-2.0, y), (7.0, y)]);
            }
        }
        ToolbarIcon::Integer => line(&[
            (-7.0, 5.0),
            (-3.0, 5.0),
            (-3.0, 0.0),
            (1.0, 0.0),
            (1.0, -5.0),
            (7.0, -5.0),
        ]),
        ToolbarIcon::Float => line(&[
            (-7.0, 1.0),
            (-5.5, -3.0),
            (-4.0, -4.5),
            (-2.5, -3.5),
            (0.0, 0.0),
            (2.5, 3.5),
            (4.0, 4.5),
            (5.5, 3.0),
            (7.0, -1.0),
        ]),
        ToolbarIcon::Boolean => line(&[
            (-7.0, 5.0),
            (-3.5, 5.0),
            (-3.5, -5.0),
            (3.5, -5.0),
            (3.5, 5.0),
            (7.0, 5.0),
        ]),
        ToolbarIcon::Conceal => {
            // The lower lid with lashes.
            line(&[(-8.0, -1.0), (-4.0, 3.0), (4.0, 3.0), (8.0, -1.0)]);
            line(&[(-6.0, 1.0), (-8.0, 4.0)]);
            line(&[(-2.0, 3.0), (-3.0, 6.5)]);
            line(&[(2.0, 3.0), (3.0, 6.5)]);
            line(&[(6.0, 1.0), (8.0, 4.0)]);
        }
        ToolbarIcon::Import => {
            line(&[(0.0, -7.0), (0.0, 2.0)]);
            line(&[(-4.0, -2.0), (0.0, 2.0), (4.0, -2.0)]);
            line(&[(-7.0, 2.0), (-7.0, 7.0), (7.0, 7.0), (7.0, 2.0)]);
        }
        ToolbarIcon::Send => {
            line(&[
                (-7.0, -6.0),
                (7.0, 0.0),
                (-7.0, 6.0),
                (-4.0, 0.0),
                (-7.0, -6.0),
            ]);
            line(&[(-4.0, 0.0), (2.0, 0.0)]);
        }
        ToolbarIcon::Record => {
            painter.circle_stroke(center, 6.5 * icon_scale, stroke);
            painter.circle_filled(center, 3.5 * icon_scale, stroke.color);
        }
        ToolbarIcon::Expand => line(&[(-5.0, -3.0), (0.0, 2.0), (5.0, -3.0)]),
        ToolbarIcon::Collapse => line(&[(-5.0, 2.0), (0.0, -3.0), (5.0, 2.0)]),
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
        ToolbarIcon::AddFilter => {
            line(&[
                (-7.0, -6.0),
                (7.0, -6.0),
                (1.0, 0.0),
                (1.0, 5.0),
                (-3.0, 7.0),
                (-3.0, 0.0),
                (-7.0, -6.0),
            ]);
            line(&[(3.5, 4.0), (9.0, 4.0)]);
            line(&[(6.25, 1.25), (6.25, 6.75)]);
        }
    }
}

/// A full-width labelled action with a leading shared icon and an optional
/// trailing shortcut hint. The label is the accessible name; the caller owns
/// the command. `selected` renders the native selectable state.
pub fn icon_action(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    label: &str,
    shortcut: Option<&str>,
    selected: Option<bool>,
    enabled: bool,
) -> egui::Response {
    let height = (ui.spacing().interact_size.y + 12.0).max(32.0);
    let indent = 34.0;
    // A trailing grow atom left-aligns the label without changing its accessible name.
    let atoms = (label, egui::Atom::grow());
    let button = match selected {
        Some(selected) => egui::Button::selectable(selected, atoms),
        None => egui::Button::new(atoms),
    }
    .min_size(egui::vec2(ui.available_width(), height));
    let tokens = crate::design_system::theme_for(ui.visuals());
    let emphasized = selected == Some(true);
    let (response, mut color) = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding.x = indent;
            let v = ui.visuals_mut();
            if emphasized {
                // The chosen start action reads as the primary action.
                v.selection.bg_fill = tokens.primary_container;
                v.selection.stroke.color = tokens.on_primary_container;
                // Hosts may override text colour (Light); keep on-primary contrast.
                v.override_text_color = Some(tokens.on_primary_container);
                v.widgets.hovered.bg_stroke.color = tokens.primary;
            } else {
                // Unselected and plain actions are quiet until hovered.
                v.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
                v.widgets.inactive.bg_stroke = egui::Stroke::NONE;
            }
            let response = ui.add_enabled(enabled, button);
            let color = if emphasized {
                tokens.on_primary_container
            } else {
                ui.style()
                    .interact_selectable(&response, emphasized)
                    .fg_stroke
                    .color
            };
            (response, color)
        })
        .inner;
    if !enabled && ui.is_enabled() {
        color = color.gamma_multiply(ui.visuals().disabled_alpha);
    }
    let center = egui::pos2(
        response.rect.left() + indent / 2.0 + 2.0,
        response.rect.center().y,
    );
    paint_icon(
        ui.painter(),
        icon,
        center,
        1.0,
        egui::Stroke::new(1.5, color),
    );
    if let Some(shortcut) = shortcut {
        ui.painter().text(
            egui::pos2(response.rect.right() - 12.0, response.rect.center().y),
            egui::Align2::RIGHT_CENTER,
            shortcut,
            crate::design_system::TypographyRole::MonoSm.font(),
            color.gamma_multiply(0.75),
        );
    }
    response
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

    #[test]
    fn icon_actions_fill_the_column_with_stable_height_in_every_state() {
        let context = egui::Context::default();
        crate::design_system::configure_theme(&context);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(320.0);
                let width = ui.available_width();
                let selected = icon_action(
                    ui,
                    ToolbarIcon::NewProject,
                    "New project",
                    Some("Ctrl+N"),
                    Some(true),
                    true,
                );
                let unselected = icon_action(
                    ui,
                    ToolbarIcon::OpenProject,
                    "Open project",
                    Some("Ctrl+O"),
                    Some(false),
                    true,
                );
                let plain = icon_action(ui, ToolbarIcon::Info, "About", None, None, false);
                for response in [&selected, &unselected, &plain] {
                    assert!((response.rect.width() - width).abs() < 0.5);
                    assert_eq!(response.rect.height(), selected.rect.height());
                    assert!(response.rect.height() >= 32.0);
                }
                assert!(!plain.enabled());
            });
            output.textures_delta.clear();
        }
    }
}
