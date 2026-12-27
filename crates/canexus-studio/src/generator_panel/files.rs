//! Import and export of an Interactive Generator's frames and sequences.
//!
//! The file is the saved form of a generator, so nothing is lost. Import also
//! reads send lists of the Transmit widget. Neither starts anything.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
};

use canexus_project::interactive_generator::GeneratorConfig;
use canexus_studio::{
    design_system::components::{self as ds, ButtonKind, StatusKind},
    interactive_generator_host::add_definitions,
};
use eframe::egui;

use crate::{
    file_picker::{FileFilter, FilePicker},
    send_list_file::{read_bounded, replace_file},
};

const EXTENSION: &str = "toml";

/// A file the user has chosen.
pub(super) enum Chosen {
    Import(PathBuf),
    Export(PathBuf),
}

/// The two buttons with their native file dialogs. Pages replace a widget by
/// its clone when they save; the clone shares the dialog that is still open.
#[derive(Clone, Default)]
pub(super) struct FilesUi {
    import: Rc<RefCell<FilePicker>>,
    export: Rc<RefCell<FilePicker>>,
}

impl FilesUi {
    pub(super) fn show(
        &self,
        ui: &mut egui::Ui,
        directory: &Path,
        has_content: bool,
    ) -> Option<Chosen> {
        let import = ds::button(ui, ButtonKind::Secondary, "Import…", true)
            .on_hover_text("Add the frames and sequences of a generator file or a send list");
        if import.clicked() {
            let filter = FileFilter {
                extensions: &[EXTENSION],
            };
            let title = "Import frames and sequences";
            self.import
                .borrow_mut()
                .open(ui, title, filter, "", Some(directory));
        }
        let export = ds::button(ui, ButtonKind::Secondary, "Export…", has_content)
            .on_hover_text("Save all frames and sequences of this generator to a file");
        if export.clicked() {
            let file = directory.join("generator.toml");
            let title = "Export frames and sequences";
            self.export
                .borrow_mut()
                .save(ui, title, EXTENSION, &file.display().to_string());
        }
        let import = self.import.borrow_mut().ui(ui).map(Chosen::Import);
        import.or(self.export.borrow_mut().ui(ui).map(Chosen::Export))
    }
}

/// What an import or export did.
#[derive(Clone, Debug)]
pub(super) struct FileResult {
    pub(super) kind: StatusKind,
    pub(super) text: String,
}

/// The generator with the definitions of the file added, and what to say.
pub(super) fn import(
    path: &Path,
    config: &GeneratorConfig,
    channels: &[&str],
) -> Result<(GeneratorConfig, FileResult), String> {
    let file = GeneratorConfig::import(&read_bounded(path)?, channels)
        .map_err(|error| format!("{} was not imported: {error}", path.display()))?;
    let counts = counts(&file.config);
    let config = add_definitions(config, file.config)
        .map_err(|error| format!("{} was not imported: {error}", path.display()))?;
    let mut text = format!("Imported {counts} from {}. Use is off.", path.display());
    let mut kind = StatusKind::Info;
    if !file.skipped.is_empty() {
        kind = StatusKind::Warning;
        text = format!("{text} Left out: {}", file.skipped.join("; "));
    }
    Ok((config, FileResult { kind, text }))
}

pub(super) fn export(path: &Path, config: &GeneratorConfig) -> Result<FileResult, String> {
    replace_file(path, &config.encode()?, "generator file", |existing| {
        GeneratorConfig::decode(existing)
            .map(|_| ())
            .map_err(|_| "unknown content".into())
    })?;
    Ok(FileResult {
        kind: StatusKind::Info,
        text: format!("Exported {} to {}", counts(config), path.display()),
    })
}

fn counts(config: &GeneratorConfig) -> String {
    let count = |count: usize, name: &str| match count {
        1 => format!("1 {name}"),
        count => format!("{count} {name}s"),
    };
    let frames = count(config.messages.len(), "frame");
    format!("{frames} and {}", count(config.sequences.len(), "sequence"))
}

#[cfg(test)]
mod tests {
    use canexus_project::generator_sequence::{SequenceConfig, StepConfig};

    use super::{super::new_row, *};
    use crate::{
        send_list_file,
        send_model::SendRow,
        sequence_model::{FrameSource, SequenceDraft, StepDraft},
    };

    /// A row with Use on, and a sequence that sends it and a deleted one.
    fn config() -> GeneratorConfig {
        let mut config = GeneratorConfig::default();
        let mut row = new_row("Frame".into(), "Drive").unwrap();
        row.enabled = true;
        let ids = [row.id.clone(), "deleted".into()];
        config.messages.push(row);
        config.sequences.push(SequenceConfig {
            id: "s".into(),
            name: "Sequence".into(),
            steps: ids.map(|message| StepConfig::Send { message }).into(),
        });
        config
    }

    #[test]
    fn an_export_comes_back_with_new_identities_and_use_off() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("generator.toml");
        let config = config();
        let result = export(&path, &config).unwrap();
        assert!(result
            .text
            .starts_with("Exported 1 frame and 1 sequence to "));
        export(&path, &config).unwrap();

        let (both, result) = import(&path, &config, &["Drive"]).unwrap();
        assert!(result
            .text
            .starts_with("Imported 1 frame and 1 sequence from "));
        assert_eq!(both.messages[0], config.messages[0]);
        assert_eq!(both.sequences[0], config.sequences[0]);
        assert_eq!((both.messages.len(), both.sequences.len()), (2, 2));
        let row = &both.messages[1];
        assert!(!row.enabled && row.id != config.messages[0].id);
        let sent = both.sequences[1].messages();
        assert!(sent.contains(row.id.as_str()));
        assert!(!sent.contains("deleted") && !sent.contains(config.messages[0].id.as_str()));
    }

    #[test]
    fn a_foreign_file_is_neither_read_nor_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("canexus.toml");
        std::fs::write(&path, "schema_version = 1\n").unwrap();
        assert!(export(&path, &config())
            .unwrap_err()
            .contains("nothing was overwritten"));
        assert!(import(&path, &config(), &[])
            .unwrap_err()
            .contains("was not imported"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "schema_version = 1\n"
        );
    }

    #[test]
    fn a_send_list_of_the_transmit_widget_is_imported() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("list.toml");
        let mut sequence = SequenceDraft::new(1);
        sequence.steps = vec![
            StepDraft::Send(FrameSource::Row(Some(7))),
            StepDraft::Wait { ms: 20 },
            StepDraft::Send(FrameSource::Inline(Box::new(SendRow::new_frame(0)))),
            StepDraft::Goto {
                target: 0,
                count: 3,
            },
            StepDraft::Stop,
        ];
        let rows = [SendRow::new_frame(7)];
        send_list_file::save_file(&path, &rows, &[sequence]).unwrap();
        let empty = GeneratorConfig::default();
        let (config, result) = import(&path, &empty, &["Drive"]).unwrap();
        assert_eq!(result.kind, StatusKind::Info, "{}", result.text);
        assert_eq!(config.messages.len(), 2, "the inline frame becomes a row");
        let steps = &config.sequences[0].steps;
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[3], StepConfig::Jump { step: 1, times: 3 });
        assert_eq!(config.sequences[0].messages().len(), 2);
    }
}
