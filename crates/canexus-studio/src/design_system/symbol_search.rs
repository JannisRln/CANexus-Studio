//! Shared keyboard-accessible search controls for hierarchical providers.
use super::components;
use canexus_core::symbol_search::{Mode, Options, MAX_QUERY_BYTES};
use eframe::egui;

/// Returns true when the query should be refreshed.
pub fn bar(ui: &mut egui::Ui, text: &mut String, options: &mut Options) -> bool {
    let previous = options.clone();
    let mut submit = false;
    let narrow = ui.available_width() < 520.0;
    ui.horizontal_wrapped(|ui| {
        let response = components::search_field_with_limit(
            ui,
            "query",
            "Search",
            text,
            "Name, path, alias",
            MAX_QUERY_BYTES,
        );
        submit = response.changed()
            || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
        if narrow {
            // Keep the match options together below the field.
            ui.end_row();
        }
        if ui
            .add(egui::Button::selectable(options.case_sensitive, "Aa"))
            .accessible_name("Match case")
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
                caption = caption.underline()
            }
            let active = mode == options.mode;
            if ui
                .add(egui::Button::selectable(active, caption))
                .accessible_name(label)
                .on_hover_text(format!("{label} · switch off for literal substring"))
                .clicked()
            {
                options.mode = if active { Mode::Literal } else { mode }
            }
        }
        if options.mode == Mode::Literal {
            ui.small("Literal");
        }
        ui.menu_button("Fields", |ui| {
            ui.label("Name, path and aliases always included");
            ui.checkbox(&mut options.types, "Type");
            ui.checkbox(&mut options.units, "Unit");
            ui.checkbox(&mut options.descriptions, "Description");
            ui.checkbox(&mut options.addresses, "Address in this ELF generation");
        });
        for (on, label) in [
            (options.types, "Type"),
            (options.units, "Unit"),
            (options.descriptions, "Description"),
            (options.addresses, "Address"),
        ] {
            if on {
                ui.small(label);
            }
        }
    });
    submit || previous != *options
}
