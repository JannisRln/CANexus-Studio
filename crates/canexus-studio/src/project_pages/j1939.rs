//! J1939 widgets on project pages: opening Diagnostics for an ECU and keeping
//! the answers of a widget while its page is rebuilt.

use canexus_project::{DockNode, WorkspaceCommand, WorkspacePage};
use craft_ui::docking::Layout;

use super::{
    builtin, builtin_add_command, encode_view, read_view, Binding, Placement, ProjectPages, View,
    Views,
};
use crate::{
    j1939_widgets::{J1939Widget, OpenDiagnostics, DIAGNOSTICS_KIND},
    Panel,
};

impl Binding {
    fn j1939(&mut self) -> Option<(&str, &mut J1939Widget)> {
        match &mut self.view {
            View::J1939(widget) => Some((&self.instance.id, widget)),
            _ => None,
        }
    }
}

impl ProjectPages {
    fn j1939_widgets(&mut self) -> impl Iterator<Item = (&str, &mut J1939Widget)> {
        self.bindings
            .iter_mut()
            .chain(self.detached.iter_mut().flat_map(|page| &mut page.bindings))
            .filter_map(Binding::j1939)
    }

    /// The Network Explorer whose "Open Diagnostics" was clicked, and the ECU.
    pub(crate) fn take_j1939_diagnostics(&mut self) -> Option<(String, OpenDiagnostics)> {
        self.j1939_widgets()
            .find_map(|(id, widget)| Some((id.to_owned(), widget.take_open_diagnostics()?)))
    }

    /// Remembers the answers and running requests of the shown widgets. Call
    /// it before the renderers of a page are replaced.
    pub(super) fn keep_j1939(&mut self) {
        let kept: Vec<_> = self
            .j1939_widgets()
            .map(|(id, widget)| (id.to_owned(), widget.clone()))
            .collect();
        self.j1939.extend(kept);
    }

    /// Gives the remembered answers back to the widgets shown now. Those of
    /// hidden widgets wait, those of deleted widgets are dropped.
    pub(super) fn resume_j1939(&mut self) {
        let mut kept = std::mem::take(&mut self.j1939);
        for (id, widget) in self.j1939_widgets() {
            if let Some(old) = kept.remove(id) {
                widget.resume(old);
            }
        }
        kept.retain(|id, _| {
            let mut widgets = self.model.pages().iter().flat_map(|page| &page.widgets);
            widgets.any(|widget| &widget.id == id)
        });
        self.j1939 = kept;
    }

    /// Shows the faults of one ECU on the page of the widget `source`. A
    /// Diagnostics widget that shows this ECU is preferred, then the first
    /// one of the page; without any, one is added.
    pub(crate) fn open_j1939_diagnostics(
        &mut self,
        source: &str,
        open: &OpenDiagnostics,
    ) -> Result<(Layout<Panel>, Views), String> {
        let page = self
            .model
            .pages()
            .iter()
            .find(|page| page.widgets.iter().any(|widget| widget.id == source))
            .ok_or("The page of the J1939 Network Explorer is gone")?;
        let mut found = None;
        for instance in &page.widgets {
            if instance.kind != DIAGNOSTICS_KIND {
                continue;
            }
            // A widget with unreadable settings is left alone.
            let Ok(View::J1939(widget)) = read_view(instance, &self.directory, None) else {
                continue;
            };
            let shown = open.is_shown_by(&widget.view);
            if shown || found.is_none() {
                found = Some((instance.id.clone(), widget));
            }
            if shown {
                break;
            }
        }
        let Some((id, mut widget)) = found else {
            let label = builtin(DIAGNOSTICS_KIND).expect("built-in widget").label;
            let total = self
                .model
                .pages()
                .iter()
                .map(|page| page.widgets.len())
                .sum();
            let mut command =
                builtin_add_command(page, total, DIAGNOSTICS_KIND, label, Placement::Automatic)?;
            if let WorkspaceCommand::AddWidget { widget, .. }
            | WorkspaceCommand::AddWidgetBeside { widget, .. } = &mut command
            {
                let view = View::J1939(Box::new(open.new_view().into()));
                widget.configuration = encode_view(&view, &self.directory)?;
            }
            return self.apply(command);
        };
        open.apply(&mut widget.view);
        let configuration = encode_view(&View::J1939(widget), &self.directory)?;
        let mut model = self.model.clone();
        // Does nothing for a widget that is not minimized.
        model
            .apply(WorkspaceCommand::RestoreWidget { widget: id.clone() })
            .map_err(|error| error.to_string())?;
        let (active, mut pages) = model.clone().into_parts();
        for page in &mut pages {
            if let Some(widget) = page.widgets.iter_mut().find(|widget| widget.id == id) {
                widget.configuration.clone_from(&configuration);
                bring_to_front(page, &id);
            }
        }
        let model = model
            .replace_layout(active, pages)
            .map_err(|error| error.to_string())?;
        self.install_model(model, self.windows.clone(), false)
    }
}

/// Selects the tab of `widget` in its group.
fn bring_to_front(page: &mut WorkspacePage, widget: &str) {
    for node in &mut page.nodes {
        if let DockNode::Tabs {
            widgets, active, ..
        } = node
        {
            if let Some(index) = widgets.iter().position(|id| id == widget) {
                *active = index;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{active_page, empty_page, fresh_id, tabs_of, widget};
    use super::*;
    use crate::j1939_widgets::{J1939View, NETWORK_KIND};

    struct Fixture {
        pages: ProjectPages,
        _directory: tempfile::TempDir,
    }

    impl Fixture {
        /// Page "one" with an Explorer, and an empty page "two".
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let (mut pages, _, _) =
                ProjectPages::open(None, directory.path().to_path_buf()).unwrap();
            for id in ["two", "one"] {
                let page = Box::new(empty_page(id, id));
                pages.apply(WorkspaceCommand::InsertPage { page }).unwrap();
            }
            let mut fixture = Self {
                pages,
                _directory: directory,
            };
            fixture.add("explorer", NETWORK_KIND, "");
            fixture
        }

        /// Adds a widget as a tab of the first group.
        fn add(&mut self, id: &str, kind: &str, configuration: &str) {
            let page = active_page(self.pages.model());
            let mut instance = widget(id, kind, id);
            instance.configuration = configuration.into();
            let command = super::super::placement::add_command(page, instance, Placement::Tab);
            self.pages.apply(command).unwrap();
        }

        fn open(&mut self, ecu: u8) -> Result<(), String> {
            let open = OpenDiagnostics::test(2, ecu, 0xF1);
            self.pages
                .open_j1939_diagnostics("explorer", &open)
                .map(|_| ())
        }

        /// ID and settings of all Diagnostics widgets of the shown page.
        fn diagnostics(&self) -> Vec<(String, J1939View)> {
            let page = active_page(self.pages.model());
            page.widgets
                .iter()
                .filter(|instance| instance.kind == DIAGNOSTICS_KIND)
                .map(
                    |instance| match read_view(instance, &self.pages.directory, None) {
                        Ok(View::J1939(widget)) => (instance.id.clone(), widget.view),
                        _ => panic!("invalid settings"),
                    },
                )
                .collect()
        }

        fn is_in_front(&self, id: &str) -> bool {
            let page = active_page(self.pages.model());
            page.nodes.iter().any(|node| {
                matches!(node, DockNode::Tabs { widgets, active, .. }
                    if widgets.get(*active).is_some_and(|widget| widget == id))
            })
        }

        fn widget(&mut self, id: &str) -> &mut J1939Widget {
            self.pages
                .j1939_widgets()
                .find(|(widget, _)| *widget == id)
                .unwrap()
                .1
        }
    }

    #[test]
    fn diagnostics_are_added_once_and_then_reused() {
        let mut fixture = Fixture::new();
        fixture.open(0x21).unwrap();
        let shown = fixture.diagnostics();
        assert_eq!(shown.len(), 1);
        let (id, view) = &shown[0];
        assert_eq!((view.channel, view.ecu), (2, Some(0x21)));
        assert_eq!(view.own_address, 0xF1, "as in the Explorer");
        assert!(fixture.is_in_front(id));

        fixture.open(0x22).unwrap();
        let again = fixture.diagnostics();
        assert_eq!(again.len(), 1);
        assert_eq!((&again[0].0, again[0].1.ecu), (id, Some(0x22)));
        // It is shown now, not only saved.
        let id = id.clone();
        assert_eq!(fixture.widget(&id).view.ecu, Some(0x22));
    }

    #[test]
    fn the_widget_of_this_ecu_is_preferred_and_brought_to_the_front() {
        let mut fixture = Fixture::new();
        let settings = |ecu| {
            let view = OpenDiagnostics::test(2, ecu, 0x80).new_view();
            serde_json::to_string(&view).unwrap()
        };
        fixture.add("a", DIAGNOSTICS_KIND, &settings(0x21));
        fixture.add("b", DIAGNOSTICS_KIND, &settings(0x22));
        fixture.add("other", "builtin.numeric", "");
        assert!(!fixture.is_in_front("b"));
        fixture.open(0x22).unwrap();
        assert!(fixture.is_in_front("b"));
        let ecus: Vec<_> = fixture.diagnostics().iter().map(|(_, v)| v.ecu).collect();
        assert_eq!(ecus, [Some(0x21), Some(0x22)]);
        assert_eq!(fixture.diagnostics()[1].1.own_address, 0x80, "kept");

        // Minimized: docked again.
        let widget = "a".to_owned();
        fixture
            .pages
            .apply(WorkspaceCommand::MinimizeWidget { widget })
            .unwrap();
        fixture.open(0x21).unwrap();
        assert!(fixture.is_in_front("a"));
        assert!(active_page(fixture.pages.model()).minimized.is_empty());
    }

    #[test]
    fn a_missing_explorer_changes_nothing() {
        let mut fixture = Fixture::new();
        let before = fixture.pages.model().clone();
        let widget = "explorer".to_owned();
        let open = OpenDiagnostics::test(0, 1, 0xF9);
        let gone = fresh_id().unwrap();
        assert!(fixture.pages.open_j1939_diagnostics(&gone, &open).is_err());
        assert_eq!(fixture.pages.model(), &before);
        assert!(tabs_of(active_page(&before), &widget).is_some());
    }

    #[test]
    fn answers_survive_changes_of_the_page_but_not_the_removal() {
        let mut fixture = Fixture::new();
        let explorer = || "explorer".to_owned();
        fixture.widget("explorer").set_test_result("VIN received");
        fixture.open(0x21).unwrap();
        let steps = [
            WorkspaceCommand::MinimizeWidget { widget: explorer() },
            WorkspaceCommand::RestoreWidget { widget: explorer() },
            WorkspaceCommand::SelectPage { page: "two".into() },
            WorkspaceCommand::SelectPage { page: "one".into() },
        ];
        for step in steps {
            fixture.pages.apply(step).unwrap();
        }
        let result = fixture.widget("explorer").test_result();
        assert_eq!(result.as_deref(), Some("VIN received"));
        assert!(fixture.pages.j1939.is_empty(), "nothing is hidden");

        let widget = explorer();
        fixture
            .pages
            .apply(WorkspaceCommand::MinimizeWidget { widget })
            .unwrap();
        assert!(fixture.pages.j1939.contains_key("explorer"));
        let widget = explorer();
        fixture
            .pages
            .apply(WorkspaceCommand::RemoveWidget { widget })
            .unwrap();
        assert!(fixture.pages.j1939.is_empty(), "dropped with the widget");
    }
}
