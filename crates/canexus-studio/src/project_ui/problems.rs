//! Problems of the open project, each with its file and what to do about it
//! (REQ-PROJ-007).

use super::*;

/// One finding in plain words.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Problem {
    pub(super) severity: Severity,
    pub(super) title: String,
    /// Full path of the affected file.
    pub(super) path: Option<PathBuf>,
    pub(super) advice: String,
    /// Expression of a DBC reference that can be corrected here.
    pub(super) dbc: Option<String>,
}

/// Correction of a DBC reference, staged until the project is saved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ProblemAction {
    Choose(String),
    Remove(String),
}

fn kind_name(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Dbc => "DBC file",
        ResourceKind::A2l => "A2L file",
        ResourceKind::Eds => "EDS file",
        ResourceKind::Diagnostics => "Diagnostics file",
        ResourceKind::Scripts => "Script",
        ResourceKind::Elf => "ELF file",
    }
}

/// What to do about an unusable file, apart from putting it in its place.
/// `listed`: the path stands in `canexus.toml`, not in the file of an ECU.
fn alternative(kind: ResourceKind, listed: bool) -> &'static str {
    match kind {
        ResourceKind::Dbc => "or choose another one",
        ResourceKind::Scripts => "or remove it in Script Manager",
        ResourceKind::Elf | ResourceKind::A2l if !listed => "or choose another one under ECUs",
        _ => "or change its path in canexus.toml",
    }
}

impl Problem {
    pub(super) fn new(project: &LoadedProject, diagnostic: &Diagnostic) -> Self {
        let file = match diagnostic.code {
            DiagnosticCode::MissingResource => Some(("not found", "Put the file there")),
            DiagnosticCode::NotAFile => Some(("is a folder or a device", "Put a file there")),
            DiagnosticCode::Unreadable => Some(("cannot be read", "Check its permissions")),
            _ => None,
        }
        .and_then(|text| {
            let resource = project.resources.iter().find(|resource| {
                diagnostic.key_path
                    == format!("resources.{}[{}]", resource.kind.key(), resource.index)
            })?;
            Some((text, resource))
        });
        let Some(((state, remedy), resource)) = file else {
            return Self {
                severity: diagnostic.severity,
                title: format!("{}: {}", diagnostic.key_path, diagnostic.message),
                path: None,
                advice: match diagnostic.code {
                    // Both can be left by a merge of two branches.
                    DiagnosticCode::PageConflict => {
                        "Arrange the page as needed, then choose Save view as project default in \
                         its menu."
                    }
                    DiagnosticCode::UnusedPageFile => {
                        "CANexus keeps it. Delete it if it is not needed, then reload the project."
                    }
                    _ => "Correct the entry in the project files, then reload the project.",
                }
                .into(),
                dbc: None,
            };
        };
        let listed = project
            .definition
            .resources
            .get(&resource.kind)
            .is_some_and(|list| resource.index < list.len());
        let remedy = match (resource.kind, resource.status) {
            (ResourceKind::Elf, ResourceStatus::Missing) => "Build the firmware",
            _ => remedy,
        };
        Self {
            severity: diagnostic.severity,
            title: format!("{} {state}", kind_name(resource.kind)),
            path: Some(resource.path.clone()),
            advice: format!(
                "{remedy} and reload the project, {}.",
                alternative(resource.kind, listed)
            ),
            dbc: (listed && resource.kind == ResourceKind::Dbc)
                .then(|| resource.expression.clone()),
        }
    }

    /// One line for a tooltip.
    pub(super) fn line(&self) -> String {
        match &self.path {
            Some(path) => format!("{}: {}", self.title, path.display()),
            None => self.title.clone(),
        }
    }
}

pub(super) fn problems(project: &LoadedProject) -> Vec<Problem> {
    project
        .diagnostics
        .iter()
        .map(|diagnostic| Problem::new(project, diagnostic))
        .collect()
}

/// Lists the problems. `library` holds the DBC references of the draft:
/// a reference that is no longer in it has been corrected but not saved.
pub(super) fn show(
    ui: &mut egui::Ui,
    problems: &[Problem],
    library: &[String],
    editable: bool,
) -> Option<ProblemAction> {
    let mut action = None;
    egui::ScrollArea::vertical()
        .id_salt("project-problems")
        .max_height(220.0)
        .show(ui, |ui| {
            for (index, problem) in problems.iter().enumerate() {
                ui.push_id(index, |ui| {
                    let kind = match problem.severity {
                        Severity::Error => StatusKind::Error,
                        Severity::Warning => StatusKind::Warning,
                    };
                    ds::status_with_icon(ui, kind, ToolbarIcon::Warning, &problem.title);
                    if let Some(path) = &problem.path {
                        let path = project_start::display_path(&path.display().to_string());
                        ui.add(
                            egui::Label::new(egui::RichText::new(path).monospace())
                                .selectable(true)
                                .wrap(),
                        );
                    }
                    let corrected = problem
                        .dbc
                        .as_ref()
                        .is_some_and(|dbc| !library.contains(dbc));
                    if corrected {
                        ui.weak("Corrected. Save the project to apply it.");
                        return;
                    }
                    ui.weak(&problem.advice);
                    if let Some(dbc) = &problem.dbc {
                        ui.horizontal(|ui| {
                            if ds::button(ui, ButtonKind::Secondary, "Choose file…", editable)
                                .clicked()
                            {
                                action = Some(ProblemAction::Choose(dbc.clone()));
                            }
                            if ds::button(ui, ButtonKind::Quiet, "Remove reference", editable)
                                .on_hover_text(
                                    "Removes the file from the project and its channels. \
                                     The file itself is not touched.",
                                )
                                .clicked()
                            {
                                action = Some(ProblemAction::Remove(dbc.clone()));
                            }
                        });
                    }
                });
                ui.add_space(Spacing::GutterSm.points());
            }
        });
    action
}

impl ProjectUi {
    /// Carries out a correction from the problem list and takes the file
    /// chosen for an earlier one.
    pub(super) fn correct_problem(&mut self, ui: &mut egui::Ui, action: Option<ProblemAction>) {
        match action {
            Some(ProblemAction::Choose(path)) => self.database_picker(ui, Some(path)),
            Some(ProblemAction::Remove(path)) => {
                self.dbc_draft.remove(&path);
                self.dbc_message = None;
            }
            None => {}
        }
        if self.dbc_replace.is_some() {
            self.apply_database_picker(ui);
        }
    }
}
