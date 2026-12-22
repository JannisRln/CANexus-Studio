//! Shared keyboard-accessible search controls for hierarchical providers.
use crate::toolbar_icons::{icon_atom, ToolbarIcon, SMALL_BUTTON_ICON_SIZE};
use canexus_core::symbol_search::{Mode, Options, MAX_QUERY_BYTES};
use eframe::egui;

/// Text width kept for typing when the field is very narrow.
const MIN_TEXT_WIDTH: f32 = 60.0;

/// One field with the match options inside it. Returns true when the query
/// should be refreshed.
pub fn bar(ui: &mut egui::Ui, text: &mut String, options: &mut Options) -> bool {
    let previous = options.clone();
    let mut submit = false;
    let height = ui.spacing().interact_size.y;
    let mut frame = egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(2, 1))
        .corner_radius(ui.visuals().widgets.inactive.corner_radius)
        .fill(ui.visuals().text_edit_bg_color())
        .stroke(ui.visuals().widgets.inactive.bg_stroke)
        .begin(ui);
    let mut focused = false;
    frame.content_ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 1.0;
        ui.spacing_mut().button_padding.x = 2.0;
        let button = egui::Vec2::splat(height);
        // Clear, four match options and the fields menu.
        let buttons = 6.0 * (button.x + ui.spacing().item_spacing.x);
        let width = (ui.available_width() - buttons).max(MIN_TEXT_WIDTH);
        let mut field = ui
            .add(
                egui::TextEdit::singleline(text)
                    .id_salt("query")
                    .frame(egui::Frame::NONE)
                    .margin(egui::Margin::symmetric(4, 2))
                    .char_limit(MAX_QUERY_BYTES)
                    .desired_width(width)
                    .min_size(egui::vec2(0.0, height))
                    .align(egui::Align2::LEFT_CENTER)
                    .hint_text("Search name, path, alias"),
            )
            .accessible_name("Search");
        // Only offered with something to clear; its place stays reserved.
        if text.is_empty() {
            ui.add_space(button.x + ui.spacing().item_spacing.x);
        } else if ui
            .add(
                egui::Button::new("×")
                    .frame_when_inactive(false)
                    .min_size(button),
            )
            .accessible_name("Clear Search")
            .on_hover_text("Clear search")
            .clicked()
        {
            text.clear();
            field.mark_changed();
            field.request_focus();
        }
        focused = field.has_focus();
        submit = field.changed()
            || (field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
        let toggle = |ui: &mut egui::Ui, on: bool, caption: egui::RichText, label: &str| {
            ui.add(
                egui::Button::selectable(on, caption)
                    .frame_when_inactive(on)
                    .min_size(button),
            )
            .accessible_name(label)
        };
        if toggle(ui, options.case_sensitive, "Aa".into(), "Match case")
            .on_hover_text("Match case")
            .clicked()
        {
            options.case_sensitive = !options.case_sensitive;
        }
        for (mode, short, label) in [
            (Mode::Word, "ab", "Whole identifier word"),
            (Mode::Regex, ".*", "Regular expression"),
            (Mode::Fuzzy, "≈", "Fuzzy search"),
        ] {
            let mut caption = egui::RichText::new(short);
            if mode == Mode::Word {
                caption = caption.underline();
            }
            let active = mode == options.mode;
            if toggle(ui, active, caption, label)
                .on_hover_text(format!("{label} · switch off for literal text"))
                .clicked()
            {
                options.mode = if active { Mode::Literal } else { mode };
            }
        }
        let extra = options.types || options.units || options.descriptions || options.addresses;
        let icon = if extra {
            ToolbarIcon::ActiveFilter
        } else {
            ToolbarIcon::Filter
        };
        let (fields, _) = egui::containers::menu::MenuButton::from_button(
            egui::Button::selectable(extra, icon_atom(icon, SMALL_BUTTON_ICON_SIZE))
                .frame_when_inactive(extra)
                .min_size(button),
        )
        .ui(ui, |ui| {
            ui.label("Also search in");
            ui.checkbox(&mut options.types, "Type");
            ui.checkbox(&mut options.units, "Unit");
            ui.checkbox(&mut options.descriptions, "Description");
            ui.checkbox(&mut options.addresses, "Address");
        });
        fields
            .accessible_name("Searched fields")
            .on_hover_text("Also search in type, unit, description or address");
    });
    if focused {
        frame.frame.stroke = ui.visuals().selection.stroke;
    }
    frame.end(ui);
    submit || previous != *options
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_and_clear_stay_inside_the_field_and_clear_empties_it() {
        for width in [230.0, 600.0] {
            let ctx = egui::Context::default();
            let mut text = String::from("engine");
            let mut options = Options::default();
            let mut click = None;
            let mut changed = false;
            for pass in 0..4 {
                let mut input = egui::RawInput::default();
                if let Some(pos) = click.take() {
                    input.events.push(egui::Event::PointerMoved(pos));
                    for pressed in [true, false] {
                        input.events.push(egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                }
                let mut area = egui::Rect::NOTHING;
                let mut parent = egui::Rect::NOTHING;
                let mut output = ctx.run_ui(input, |ui| {
                    ui.set_max_width(width);
                    parent = ui.max_rect();
                    area = ui
                        .scope(|ui| changed |= bar(ui, &mut text, &mut options))
                        .response
                        .rect;
                });
                output.textures_delta.clear();
                assert!(
                    area.left() >= parent.left() - 1.0 && area.right() <= parent.right() + 1.0,
                    "{area:?} in {parent:?}"
                );
                let at = |wanted: &str| {
                    output.shapes.iter().find_map(|shape| match &shape.shape {
                        egui::Shape::Text(t) if t.galley.text() == wanted => {
                            Some(t.visual_bounding_rect())
                        }
                        _ => None,
                    })
                };
                for option in ["Aa", "ab", ".*", "≈"] {
                    assert!(area.contains_rect(at(option).unwrap()), "{option}");
                }
                match pass {
                    // The click lands in pass 2 and is drawn in pass 3.
                    0 | 2 => {}
                    1 => click = Some(at("×").unwrap().center()),
                    _ => assert_eq!(at("×"), None, "nothing left to clear"),
                }
                if pass < 2 {
                    changed = false;
                }
            }
            assert!(text.is_empty() && changed);
        }
    }
}
