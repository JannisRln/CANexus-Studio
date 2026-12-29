//! Tells which files of the open project were changed outside of CANexus,
//! for example by `git pull`, and offers to read them (REQ-GIT-006).

use super::*;
use canexus_project::{ProjectFileChange, ProjectFileState};

/// Most files that the tooltip names.
const NAMED: usize = 12;

/// What the last look at the project folder found.
pub(super) struct DiskChanges {
    /// One line per changed file.
    changed: Vec<String>,
    /// Why files cannot be read.
    unreadable: Vec<String>,
}

impl DiskChanges {
    pub(super) fn new(
        project: &LoadedProject,
        manifest: &Result<bool, String>,
        files: &Result<Vec<ProjectFileChange>, String>,
        resources: &BTreeMap<(ResourceKind, usize), ResourceChange>,
    ) -> Self {
        let mut found = Self {
            changed: Vec::new(),
            unreadable: Vec::new(),
        };
        match manifest {
            Ok(false) => {}
            Ok(true) => found.changed.push("canexus.toml: changed".into()),
            Err(error) => found.unreadable.push(format!("canexus.toml: {error}")),
        }
        match files {
            Ok(files) => found.changed.extend(files.iter().map(|file| {
                let state = match file.state {
                    ProjectFileState::Added => "new",
                    ProjectFileState::Changed => "changed",
                    ProjectFileState::Removed => "deleted",
                };
                format!("{}: {state}", file.path)
            })),
            Err(error) => found.unreadable.push(error.trim_end().to_owned()),
        }
        for change in resources.values() {
            let resource = project
                .resources
                .iter()
                .find(|resource| resource.kind == change.kind && resource.index == change.index);
            let state = match change.current.status() {
                ResourceStatus::Present => "changed",
                status => status_label(status),
            };
            found.changed.push(format!(
                "{}: {state}",
                resource.map_or("Resource", |resource| &resource.expression)
            ));
        }
        found
    }

    fn title(&self) -> Option<String> {
        match (self.changed.len(), self.unreadable.is_empty()) {
            (0, true) => None,
            (_, false) => Some("Changed project files cannot be read".into()),
            (1, true) => Some("1 project file changed on disk".into()),
            (count, true) => Some(format!("{count} project files changed on disk")),
        }
    }

    fn details(&self) -> String {
        let mut lines = self.unreadable.clone();
        lines.extend(self.changed.iter().take(NAMED).cloned());
        if self.changed.len() > NAMED {
            lines.push(format!("… and {} more", self.changed.len() - NAMED));
        }
        lines.push("CANexus still uses the project as it was opened.".into());
        lines.join("\n")
    }

    /// Shows the notice in the status bar. `locked` says why the project cannot
    /// be reloaded now. Returns whether to reload it.
    pub(super) fn show(&self, ui: &mut egui::Ui, locked: Option<&str>) -> bool {
        let Some(title) = self.title() else {
            return false;
        };
        let kind = if self.unreadable.is_empty() {
            StatusKind::Warning
        } else {
            StatusKind::Error
        };
        ds::status(ui, kind, &title).on_hover_text(self.details());
        let reload = ds::button(
            ui,
            ButtonKind::Secondary,
            "Reload project",
            locked.is_none(),
        )
        .on_hover_text("Read all project files from disk again");
        match locked {
            Some(reason) => {
                reload.on_disabled_hover_text(reason);
                false
            }
            None => reload.clicked(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(changed: usize, unreadable: &[&str]) -> DiskChanges {
        DiskChanges {
            changed: (0..changed)
                .map(|index| format!("{index}.toml: new"))
                .collect(),
            unreadable: unreadable.iter().map(|text| (*text).to_owned()).collect(),
        }
    }

    #[test]
    fn the_notice_counts_the_files_and_names_a_limited_number() {
        assert_eq!(found(0, &[]).title(), None);
        assert_eq!(
            found(1, &[]).title().unwrap(),
            "1 project file changed on disk"
        );
        let many = found(NAMED + 3, &[]);
        assert_eq!(many.title().unwrap(), "15 project files changed on disk");
        let details = many.details();
        assert!(
            details.contains("11.toml: new\n… and 3 more\n"),
            "{details}"
        );
        assert!(!details.contains("12.toml"));
    }

    #[test]
    fn a_file_that_cannot_be_read_comes_first() {
        let found = found(2, &["canexus/ecus/left.toml: expected a value"]);
        assert_eq!(
            found.title().unwrap(),
            "Changed project files cannot be read"
        );
        assert!(found.details().starts_with("canexus/ecus/left.toml"));
    }
}
