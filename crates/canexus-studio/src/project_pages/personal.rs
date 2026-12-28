//! Personal view of the project pages: divides what is shown into the part of
//! the project and the differences of this person (ADR-015).

use std::collections::{BTreeMap, BTreeSet};

use canexus_project::{PersonalView, WorkspaceDefinition, WorkspacePage};
use canexus_studio::design_system::components::{self as ds, ButtonKind};
use canexus_studio::toolbar_icons::ToolbarIcon;
use craft_ui::docking::Layout;
use eframe::egui;

use super::{icon_button, Contracts, PageAction, Panel, ProjectPages, Views};
use crate::project_navigation::Navigation;

/// Longest list of changes shown in the menu.
const MAX_LISTED: usize = 12;

/// Which pages and widgets differ from the default, for the menus.
#[derive(Clone, Debug, Default)]
pub(crate) struct PersonalChanges {
    widgets: BTreeSet<String>,
    /// One line for each changed widget, by page.
    pages: BTreeMap<String, Vec<String>>,
}

impl PersonalChanges {
    pub(super) fn widget(&self, id: &str) -> bool {
        self.widgets.contains(id)
    }
}

/// Result of the last division, kept until the page or the default changes.
struct Division {
    saved: Option<WorkspaceDefinition>,
    shown: WorkspaceDefinition,
    project: Result<WorkspaceDefinition, String>,
}

#[derive(Default)]
pub(super) struct PersonalState {
    view: PersonalView,
    division: Option<Division>,
    pub(super) changes: PersonalChanges,
}

impl ProjectPages {
    /// Personal view that was applied to the pages when they were opened.
    pub(crate) fn set_personal(&mut self, view: PersonalView) {
        self.personal = PersonalState {
            view,
            ..PersonalState::default()
        };
    }

    pub(crate) fn personal(&self) -> &PersonalView {
        &self.personal.view
    }

    pub(crate) fn personal_changes(&self) -> &PersonalChanges {
        &self.personal.changes
    }

    /// The pages of a project as this person sees them.
    pub(super) fn personalized(&self, default: &WorkspaceDefinition) -> WorkspaceDefinition {
        self.personal.view.apply(
            default,
            &Contracts {
                directory: &self.directory,
            },
        )
    }

    /// Whether the project itself has unsaved changes. A personal view is none.
    pub(crate) fn dirty(&mut self, saved: Option<&WorkspaceDefinition>) -> bool {
        self.divide(saved);
        match (&self.personal.division, saved) {
            _ if self.unconfigured => saved.is_some(),
            (Some(division), Some(saved)) => !division
                .project
                .as_ref()
                .is_ok_and(|project| project.same_portable_layout(saved)),
            _ => true,
        }
    }

    /// The part of the project after `dirty`, to be saved.
    pub(crate) fn project_model(&self) -> Result<Option<WorkspaceDefinition>, String> {
        if self.unconfigured {
            return Ok(None);
        }
        self.personal
            .division
            .as_ref()
            .ok_or("Project pages were not compared with the saved ones")?
            .project
            .clone()
            .map(Some)
    }

    /// The part of the project with one page as it is shown.
    pub(crate) fn published_model(
        &self,
        page: &str,
    ) -> Result<Option<WorkspaceDefinition>, String> {
        let shown = self.model.pages().iter().find(|shown| shown.id == page);
        let (Some(project), Some(shown)) = (self.project_model()?, shown) else {
            return Err("Unknown page".into());
        };
        let mut pages = project.pages().to_vec();
        for saved in &mut pages {
            if saved.id == page {
                *saved = WorkspacePage {
                    // Where a window of its own is, is not for everybody.
                    floating: saved.floating,
                    ..shown.clone()
                };
            }
        }
        project
            .replace_layout(project.active_page().to_owned(), pages)
            .map(Some)
            .map_err(|error| error.to_string())
    }

    /// Shows the default again and keeps unsaved changes of the project.
    pub(crate) fn reset_page(&mut self, page: &str) -> Result<(Layout<Panel>, Views), String> {
        self.reset(|view| view.reset_page(page))
    }

    pub(crate) fn reset_widget(&mut self, widget: &str) -> Result<(Layout<Panel>, Views), String> {
        self.reset(|view| view.reset_widget(widget))
    }

    fn reset(
        &mut self,
        change: impl FnOnce(&mut PersonalView),
    ) -> Result<(Layout<Panel>, Views), String> {
        let project = self.project_model()?.ok_or("Create a project page first")?;
        let selected = Navigation::from_workspace(&self.model);
        let previous = self.personal.view.clone();
        change(&mut self.personal.view);
        let shown = selected.apply(&self.personalized(&project));
        let result = self.install_model(shown, self.windows.clone(), false);
        if result.is_err() {
            self.personal.view = previous;
        }
        result
    }

    /// Compares the shown pages with the default. Cheap while nothing changes.
    fn divide(&mut self, saved: Option<&WorkspaceDefinition>) {
        if self.unconfigured {
            self.personal.division = None;
            self.personal.changes = PersonalChanges::default();
            return;
        }
        let known = self.personal.division.as_ref().is_some_and(|division| {
            division.saved.as_ref() == saved && division.shown == self.model
        });
        if !known {
            let contracts = Contracts {
                directory: &self.directory,
            };
            let project =
                match PersonalView::divide(saved, &self.model, &self.personal.view, &contracts) {
                    Ok((project, view)) => {
                        self.personal.view = view;
                        Ok(project)
                    }
                    Err(error) => Err(error.to_string()),
                };
            let mut changes = PersonalChanges::default();
            for page in self.model.pages() {
                if !self.personal.view.changes_page(&page.id) {
                    continue;
                }
                let lines = changes.pages.entry(page.id.clone()).or_default();
                for change in self.personal.view.changes(page, &contracts) {
                    let title = page.widgets.iter().find(|w| w.id == change.widget);
                    let title = title.map_or("", |widget| widget.title.as_str());
                    lines.push(format!("{title}: {}", change.settings.join(", ")));
                    changes.widgets.insert(change.widget);
                }
            }
            self.personal.changes = changes;
            self.personal.division = Some(Division {
                saved: saved.cloned(),
                shown: self.model.clone(),
                project,
            });
        }
        // Bindings are created again with each page.
        let changes = &self.personal.changes;
        for binding in self
            .bindings
            .iter_mut()
            .chain(self.detached.iter_mut().flat_map(|page| &mut page.bindings))
        {
            binding.personal = changes.widget(&binding.instance.id);
        }
    }
}

/// Menu entries for the default and the personal view of a page.
pub(super) fn page_entries(
    ui: &mut egui::Ui,
    page: &WorkspacePage,
    personal: &PersonalChanges,
) -> Option<PageAction> {
    let mut action = None;
    let lines = personal.pages.get(&page.id);
    let listed = lines.map_or(&[][..], Vec::as_slice);
    ui.add_enabled_ui(!listed.is_empty(), |ui| {
        ds::icon_menu(
            ui,
            ToolbarIcon::Save,
            "Save view as project default",
            |ui| {
                ui.label("Everybody gets this view of the page:");
                for line in listed.iter().take(MAX_LISTED) {
                    ui.label(line);
                }
                if listed.len() > MAX_LISTED {
                    ui.label(format!("and {} more widgets", listed.len() - MAX_LISTED));
                }
                ds::note(ui, "Other unsaved project changes are saved as well.");
                if ds::button(ui, ButtonKind::Primary, "Save for everybody", true).clicked() {
                    action = Some(PageAction::PublishView(page.id.clone()));
                    ui.close();
                }
            },
        )
        .response
        .on_disabled_hover_text("This page shows the project default");
    });
    if ui
        .add_enabled(
            lines.is_some(),
            icon_button(ToolbarIcon::Reset, "Reset page to project default"),
        )
        .on_hover_text("Discard your own layout and view settings of this page")
        .on_disabled_hover_text("This page shows the project default")
        .clicked()
    {
        action = Some(PageAction::ResetPage(page.id.clone()));
        ui.close();
    }
    action
}
