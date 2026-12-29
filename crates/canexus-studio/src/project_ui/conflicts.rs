//! Asks which value to keep when the same one was changed here and on disk
//! since the project was opened (REQ-GIT-006).

use super::*;
use canexus_project::{ConflictChoices, FileConflict, Keep};

/// Longest value shown in the list; the tooltip has more of it.
const SHOWN: usize = 120;
const HOVERED: usize = 2000;

/// The open question of a save that wrote nothing.
pub(super) struct ConflictDialog {
    rows: Vec<(FileConflict, Option<Keep>)>,
    /// The pages of the save, which is repeated with the decisions.
    pub(super) workspace: Option<WorkspaceDefinition>,
}

pub(super) enum Decision {
    Open,
    Cancel,
    Save,
}

impl ConflictDialog {
    pub(super) fn new(
        conflicts: Vec<FileConflict>,
        workspace: Option<WorkspaceDefinition>,
    ) -> Self {
        Self {
            rows: conflicts
                .into_iter()
                .map(|conflict| (conflict, None))
                .collect(),
            workspace,
        }
    }

    /// Adds the decisions to those of an earlier question of the same save.
    pub(super) fn decide(&self, choices: &mut ConflictChoices) {
        for (conflict, keep) in &self.rows {
            if let Some(keep) = keep {
                choices.choose(conflict.clone(), *keep);
            }
        }
    }

    pub(super) fn show(&mut self, ctx: &egui::Context) -> Decision {
        let mut decision = Decision::Open;
        let id = egui::Id::unique("project-conflicts");
        let modal = ds::dialog(ctx, id, "Changed here and on disk", |ui| {
            design_system::native_scope(ui, |ui| {
                let screen = ui.ctx().content_rect().size();
                ui.set_width((screen.x - 80.0).clamp(280.0, 640.0));
                ui.label(
                    "These values were changed in the files since the project was opened, and \
                     differently here. Nothing was saved yet. Choose what to keep.",
                );
                ui.horizontal_wrapped(|ui| {
                    for (keep, label) in [(Keep::Mine, "All mine"), (Keep::Disk, "All from disk")] {
                        if ds::button(ui, ButtonKind::Secondary, label, true).clicked() {
                            for (_, chosen) in &mut self.rows {
                                *chosen = Some(keep);
                            }
                        }
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("conflicts")
                    .max_height((screen.y - 260.0).max(80.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (index, (conflict, chosen)) in self.rows.iter_mut().enumerate() {
                            ui.push_id(index, |ui| {
                                ui.separator();
                                row(ui, conflict, chosen);
                            });
                        }
                    });
                ui.separator();
                let open = self
                    .rows
                    .iter()
                    .filter(|(_, chosen)| chosen.is_none())
                    .count();
                ui.horizontal(|ui| {
                    if ds::button(ui, ButtonKind::Primary, "Save", open == 0)
                        .on_disabled_hover_text(format!("{open} still to choose"))
                        .clicked()
                    {
                        decision = Decision::Save;
                    }
                    if ds::button(ui, ButtonKind::Secondary, "Cancel", true)
                        .on_hover_text("Your changes stay unsaved")
                        .clicked()
                    {
                        decision = Decision::Cancel;
                    }
                });
            });
        });
        if modal.should_close() && matches!(decision, Decision::Open) {
            decision = Decision::Cancel;
        }
        decision
    }
}

fn row(ui: &mut egui::Ui, conflict: &FileConflict, chosen: &mut Option<Keep>) {
    if conflict.field.is_empty() {
        ui.strong(&conflict.path);
    } else {
        ui.strong(&conflict.field);
        ui.weak(&conflict.path);
    }
    for (keep, side, value) in [
        (Keep::Mine, "Mine", &conflict.mine),
        (Keep::Disk, "On disk", &conflict.disk),
    ] {
        let text = match value {
            None => "deleted".to_owned(),
            Some(_) if conflict.field.is_empty() => "changed".to_owned(),
            Some(value) => shortened(value, SHOWN),
        };
        let response = ds::radio(ui, chosen, Some(keep), &format!("{side}: {text}"));
        if let Some(value) = value
            .as_ref()
            .filter(|value| value.len() > SHOWN || conflict.field.is_empty())
        {
            response.on_hover_text(shortened(value, HOVERED));
        }
    }
}

fn shortened(value: &str, length: usize) -> String {
    match value.char_indices().nth(length) {
        Some((end, _)) => format!("{}…", &value[..end]),
        None => value.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signals::SignalWorkspace;
    use canexus_project::{objects::ObjectId, WorkspacePage};
    use std::fs;

    const ECU: &str = "schema_version = 1\nid = \"motor\"\nname = \"Start\"\n";

    fn wait(ui: &mut ProjectUi) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_loading() {
            ui.poll();
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn page(name: &str) -> WorkspaceDefinition {
        WorkspaceDefinition::new(
            "main".into(),
            vec![WorkspacePage {
                id: "main".into(),
                name: name.into(),
                floating: false,
                root: None,
                widgets: Vec::new(),
                nodes: Vec::new(),
                floating_groups: Vec::new(),
                minimized: Vec::new(),
                anchors: Vec::new(),
            }],
        )
        .unwrap()
    }

    /// Draws the dialog, clicks the texts one after the other and returns every
    /// text of the last frame.
    fn click(ui: &mut ProjectUi, labels: &[&str]) -> Vec<String> {
        let context = egui::Context::default();
        let mut texts: Vec<(String, egui::Pos2)> = Vec::new();
        let mut frame = |events: Vec<egui::Event>, ui: &mut ProjectUi| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = context.run_ui(input, |view| ui.conflict_dialog(view.ctx()));
            output.textures_delta.clear();
            texts.clear();
            let mut shapes: Vec<_> = output.shapes.into_iter().map(|clip| clip.shape).collect();
            while let Some(shape) = shapes.pop() {
                match shape {
                    egui::Shape::Text(text) => {
                        let rect = text.galley.rect.translate(text.pos.to_vec2());
                        texts.push((text.galley.text().to_owned(), rect.center()));
                    }
                    egui::Shape::Vec(inner) => shapes.extend(inner),
                    _ => {}
                }
            }
            texts.clone()
        };
        let mut shown = Vec::new();
        for _ in 0..3 {
            shown = frame(Vec::new(), ui);
        }
        for label in labels {
            let pos = shown
                .iter()
                .find(|(text, _)| text == label)
                .unwrap_or_else(|| panic!("no {label} in {shown:?}"))
                .1;
            for pressed in [true, false] {
                let button = egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                };
                frame(vec![egui::Event::PointerMoved(pos), button], ui);
            }
            shown = frame(Vec::new(), ui);
        }
        shown.into_iter().map(|(text, _)| text).collect()
    }

    #[test]
    fn one_question_covers_pages_and_objects_and_the_save_follows() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        let ecu = dir.path().join("canexus/ecus/motor.toml");
        let page_file = dir.path().join("canexus/pages/main/page.toml");
        fs::write(&file, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        fs::create_dir_all(ecu.parent().unwrap()).unwrap();
        fs::write(&ecu, ECU).unwrap();
        let mut ui = ProjectUi::with_store_path(None);
        let mut signals = SignalWorkspace::new();
        ui.request_open(file.to_str().unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.open_project().is_none() || ui.is_loading() {
            if let Some(dbcs) = ui.poll() {
                signals.apply_project_dbcs(dbcs);
            }
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(2));
        }
        ui.request_project_save(Some(page("Start"))).unwrap();
        wait(&mut ui);

        let stage = |ui: &mut ProjectUi, name: &str| {
            let table = ECU.replace("Start", name).parse().unwrap();
            let project = ui.open.as_ref().unwrap();
            let mut edit = ObjectEdit::from_open_project(project);
            edit.stage(ObjectId(ObjectKind::Ecus, "motor".into()), Some(table))
                .unwrap();
            let catalog = edit.staged_catalog(&project.definition).unwrap();
            ui.symbol_draft = Some((edit, catalog));
        };
        stage(&mut ui, "Mine");
        let on_disk = |path: &Path| {
            let text = fs::read_to_string(path).unwrap();
            fs::write(path, text.replace("Start", "Disk")).unwrap();
        };
        on_disk(&ecu);
        on_disk(&page_file);
        ui.request_project_save(Some(page("Mine"))).unwrap();
        wait(&mut ui);
        let message = ui.workspace_message().unwrap();
        assert!(message.starts_with("Project not saved: 2 values"));
        let shown = click(&mut ui, &[]);
        for text in ["canexus/ecus/motor.toml", "canexus/pages/main/page.toml"] {
            assert!(shown.iter().any(|shown| shown == text), "{shown:?}");
        }
        // Without all decisions the button does nothing.
        click(&mut ui, &["Save"]);
        assert!(ui.conflicts.is_some() && !ui.workspace_busy());
        assert!(fs::read_to_string(&ecu).unwrap().contains("Disk"));

        // The ECU comes first: its value from disk, the own page name.
        let dialog = ui.conflicts.as_mut().unwrap();
        dialog.rows[0].1 = Some(Keep::Disk);
        click(&mut ui, &[]);
        ui.conflicts.as_mut().unwrap().rows[1].1 = Some(Keep::Mine);
        click(&mut ui, &["Save"]);
        assert!(ui.workspace_busy());
        wait(&mut ui);
        assert_eq!(ui.workspace_message(), Some("Project saved"));
        assert!(ui.conflicts.is_none() && ui.symbol_draft.is_none());
        assert!(fs::read_to_string(&ecu).unwrap().contains("Disk"));
        assert!(fs::read_to_string(&page_file).unwrap().contains("Mine"));

        // Cancel keeps the changes and writes nothing.
        let text = fs::read_to_string(&page_file).unwrap();
        fs::write(&page_file, text.replace("Mine", "Late")).unwrap();
        ui.request_project_save(Some(page("Again"))).unwrap();
        wait(&mut ui);
        click(&mut ui, &["All mine", "Cancel"]);
        assert!(ui.conflicts.is_none());
        assert_eq!(ui.conflict_choices, ConflictChoices::default());
        assert!(fs::read_to_string(&page_file).unwrap().contains("Late"));
    }

    #[test]
    fn long_values_are_cut_at_a_character() {
        assert_eq!(shortened("äöü", 3), "äöü");
        assert_eq!(shortened("äöüß", 3), "äöü…");
    }
}
