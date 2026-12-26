//! Project-local native window membership. Portable Page floating intent stays
//! in the workspace model; physical placement and window grouping are local.

use std::collections::BTreeSet;

use canexus_project::{WorkspaceCommand, WorkspaceDefinition, WorkspacePage, MAX_WORKSPACE_PAGES};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct WindowPlacement {
    groups: Vec<PageWindow>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct PageWindow {
    pub(crate) id: u64,
    pub(crate) pages: Vec<String>,
    pub(crate) active: String,
    #[serde(default)]
    pub(crate) size: Option<[u32; 2]>,
    #[serde(default)]
    pub(crate) position: Option<[i32; 2]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowTarget {
    Main,
    New,
    Existing(u64),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WindowCommand {
    Move {
        page: String,
        target: WindowTarget,
        onto: Option<String>,
    },
    /// Create an explicitly named empty page in an existing native window.
    CreatePage {
        window: u64,
        page: Box<WorkspacePage>,
    },
    Select {
        window: u64,
        page: String,
    },
    Close(u64),
}

impl WindowPlacement {
    pub(crate) fn groups(&self) -> &[PageWindow] {
        &self.groups
    }

    pub(crate) fn window_for(&self, page: &str) -> Option<u64> {
        self.groups
            .iter()
            .find(|window| window.pages.iter().any(|id| id == page))
            .map(|window| window.id)
    }

    /// Retains local window membership when a validated page file is renamed.
    pub(crate) fn rename_page(&mut self, old: &str, new: &str) {
        for window in &mut self.groups {
            for page in &mut window.pages {
                if page == old {
                    *page = new.to_owned();
                }
            }
            if window.active == old {
                window.active = new.to_owned();
            }
        }
    }

    pub(crate) fn root_has_pages(model: &WorkspaceDefinition) -> bool {
        model.pages().iter().any(|page| !page.floating)
    }

    pub(crate) fn visible_source(&self, model: &WorkspaceDefinition, page: &str) -> bool {
        (Self::root_has_pages(model) && model.active_page() == page)
            || self.groups.iter().any(|window| window.active == page)
    }

    fn next_id(&self) -> u64 {
        // At most 32 groups; even malicious persisted IDs cannot overflow.
        (1..=MAX_WORKSPACE_PAGES as u64 + 1)
            .find(|id| self.groups.iter().all(|window| window.id != *id))
            .expect("bounded page windows")
    }

    /// Reconcile local state after load, external edits or page rename/delete.
    /// The portable model wins; local state cannot create or orphan a Page.
    pub(crate) fn reconcile(&mut self, model: &mut WorkspaceDefinition) -> Result<(), String> {
        let mut ids = BTreeSet::new();
        let mut members = BTreeSet::new();
        self.groups.truncate(MAX_WORKSPACE_PAGES);
        self.groups.retain_mut(|window| {
            if window.id == 0 || !ids.insert(window.id) {
                return false;
            }
            window.pages.retain(|id| {
                model
                    .pages()
                    .iter()
                    .any(|page| page.id == *id && page.floating)
                    && members.insert(id.clone())
            });
            if window.pages.is_empty() {
                return false;
            }
            if !window.pages.contains(&window.active) {
                window.active.clone_from(&window.pages[0]);
            }
            window.size = window
                .size
                .filter(|[w, h]| (320..=8192).contains(w) && (240..=8192).contains(h));
            window.position = window.position.filter(|[x, y]| {
                (-100_000..=100_000).contains(x) && (-100_000..=100_000).contains(y)
            });
            true
        });
        for page in model.pages().iter().filter(|page| page.floating) {
            if !members.contains(&page.id) {
                let id = self.next_id();
                self.groups.push(PageWindow {
                    id,
                    pages: vec![page.id.clone()],
                    active: page.id.clone(),
                    size: None,
                    position: None,
                });
            }
        }
        // Page order remains portable and determines the order within each window.
        for window in &mut self.groups {
            window.pages.sort_by_key(|id| {
                model
                    .pages()
                    .iter()
                    .position(|page| page.id == *id)
                    .unwrap_or(usize::MAX)
            });
        }
        if model
            .pages()
            .iter()
            .any(|page| page.id == model.active_page() && page.floating)
        {
            if let Some(page) = model.pages().iter().find(|page| !page.floating) {
                model
                    .apply(WorkspaceCommand::SelectPage {
                        page: page.id.clone(),
                    })
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }

    /// Update one placement using a validated copy. No session or renderer is
    /// owned here, and a rejected command cannot partially transfer a Page.
    pub(crate) fn apply(
        &mut self,
        model: &mut WorkspaceDefinition,
        command: WindowCommand,
    ) -> Result<(), String> {
        let mut next = self.clone();
        let mut draft = model.clone();
        match command {
            WindowCommand::Move { page, target, onto } => {
                if !draft.pages().iter().any(|item| item.id == page) {
                    return Err("Unknown page".into());
                }
                if let WindowTarget::Existing(id) = target {
                    if !next.groups.iter().any(|window| window.id == id) {
                        return Err("Unknown destination window".into());
                    }
                }
                let destination = match target {
                    WindowTarget::Main => None,
                    WindowTarget::New => Some(next.next_id()),
                    WindowTarget::Existing(id) => Some(id),
                };
                for window in &mut next.groups {
                    if Some(window.id) != destination {
                        window.pages.retain(|id| id != &page);
                    }
                }
                if let Some(id) = destination {
                    if let Some(window) = next.groups.iter_mut().find(|window| window.id == id) {
                        if !window.pages.contains(&page) {
                            window.pages.push(page.clone());
                        }
                        window.active.clone_from(&page);
                    } else {
                        next.groups.push(PageWindow {
                            id,
                            pages: vec![page.clone()],
                            active: page.clone(),
                            size: None,
                            position: None,
                        });
                    }
                }
                let (active, mut pages) = draft.clone().into_parts();
                let item = pages
                    .iter_mut()
                    .find(|item| item.id == page)
                    .expect("checked page");
                item.floating = destination.is_some();
                let active = if destination.is_none() {
                    page.clone()
                } else {
                    active
                };
                draft = draft
                    .replace_layout(active, pages)
                    .map_err(|error| error.to_string())?;
                if let Some(onto) = onto {
                    if next.window_for(&onto) != destination {
                        return Err("Page drop destination changed".into());
                    }
                    let index = draft
                        .pages()
                        .iter()
                        .position(|item| item.id == onto)
                        .ok_or("Unknown target page")?;
                    draft
                        .apply(WorkspaceCommand::ReorderPage { page, index })
                        .map_err(|error| error.to_string())?;
                }
            }
            WindowCommand::CreatePage { window, page } => {
                let id = page.id.clone();
                let group = next
                    .groups
                    .iter_mut()
                    .find(|group| group.id == window)
                    .ok_or("Unknown destination window")?;
                let root_active = draft.active_page().to_owned();
                draft
                    .apply(WorkspaceCommand::InsertPage { page })
                    .map_err(|error| error.to_string())?;
                let (_, mut pages) = draft.clone().into_parts();
                let page = pages
                    .iter_mut()
                    .find(|page| page.id == id)
                    .ok_or("New page is missing")?;
                page.floating = true;
                draft = draft
                    .replace_layout(root_active, pages)
                    .map_err(|error| error.to_string())?;
                group.pages.push(id.clone());
                group.active = id;
            }
            WindowCommand::Select { window, page } => {
                let group = next
                    .groups
                    .iter_mut()
                    .find(|group| group.id == window)
                    .ok_or("Unknown window")?;
                if !group.pages.contains(&page) {
                    return Err("Page is not in this window".into());
                }
                group.active = page;
            }
            WindowCommand::Close(id) => {
                let index = next
                    .groups
                    .iter()
                    .position(|group| group.id == id)
                    .ok_or("Unknown window")?;
                let group = next.groups.remove(index);
                let (_, mut pages) = draft.clone().into_parts();
                for page in &mut pages {
                    if group.pages.contains(&page.id) {
                        page.floating = false;
                    }
                }
                draft = draft
                    .replace_layout(group.active, pages)
                    .map_err(|error| error.to_string())?;
            }
        }
        next.reconcile(&mut draft)?;
        *self = next;
        *model = draft;
        Ok(())
    }

    pub(crate) fn observe(&mut self, id: u64, size: [u32; 2], position: Option<[i32; 2]>) {
        if let Some(window) = self.groups.iter_mut().find(|window| window.id == id) {
            if (320..=8192).contains(&size[0]) && (240..=8192).contains(&size[1]) {
                window.size = Some(size);
            }
            if position.is_some_and(|[x, y]| {
                (-100_000..=100_000).contains(&x) && (-100_000..=100_000).contains(&y)
            }) {
                window.position = position;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_project::WorkspacePage;

    fn model() -> WorkspaceDefinition {
        WorkspaceDefinition::new(
            "a".into(),
            ["a", "b", "c"]
                .into_iter()
                .map(|id| WorkspacePage {
                    id: id.into(),
                    name: id.into(),
                    floating: false,
                    root: None,
                    widgets: vec![],
                    nodes: vec![],
                    floating_groups: vec![],
                    minimized: Vec::new(),
                    anchors: Vec::new(),
                })
                .collect(),
        )
        .unwrap()
    }

    fn new_page(id: &str) -> WorkspacePage {
        WorkspacePage {
            id: id.into(),
            name: "New page".into(),
            floating: false,
            root: None,
            widgets: Vec::new(),
            nodes: Vec::new(),
            floating_groups: Vec::new(),
            minimized: Vec::new(),
            anchors: Vec::new(),
        }
    }

    #[test]
    fn detach_group_select_and_close_preserve_all_pages() {
        let mut model = model();
        let original = model.clone();
        let mut windows = WindowPlacement::default();
        windows
            .apply(
                &mut model,
                WindowCommand::Move {
                    page: "a".into(),
                    target: WindowTarget::New,
                    onto: None,
                },
            )
            .unwrap();
        let id = windows.groups()[0].id;
        assert_eq!(model.active_page(), "b");
        windows
            .apply(
                &mut model,
                WindowCommand::Move {
                    page: "b".into(),
                    target: WindowTarget::Existing(id),
                    onto: None,
                },
            )
            .unwrap();
        assert_eq!(windows.groups()[0].pages, ["a", "b"]);
        assert_eq!(model.active_page(), "c");
        windows
            .apply(
                &mut model,
                WindowCommand::Select {
                    window: id,
                    page: "a".into(),
                },
            )
            .unwrap();
        windows.apply(&mut model, WindowCommand::Close(id)).unwrap();
        assert!(windows.groups().is_empty());
        assert_eq!(model, original);
    }

    #[test]
    fn create_in_detached_window_is_atomic_and_preserves_root_selection() {
        let mut model = model();
        let mut windows = WindowPlacement::default();
        windows
            .apply(
                &mut model,
                WindowCommand::Move {
                    page: "b".into(),
                    target: WindowTarget::New,
                    onto: None,
                },
            )
            .unwrap();
        let id = windows.groups()[0].id;
        let before = model.clone();
        let placement = windows.clone();
        for (window, page) in [(999, "new-page"), (id, "a"), (id, "bad/name")] {
            assert!(windows
                .apply(
                    &mut model,
                    WindowCommand::CreatePage {
                        window,
                        page: Box::new(new_page(page)),
                    },
                )
                .is_err());
            assert_eq!(model, before);
            assert_eq!(windows, placement);
        }
        windows
            .apply(
                &mut model,
                WindowCommand::CreatePage {
                    window: id,
                    page: Box::new(new_page("new-page")),
                },
            )
            .unwrap();
        assert_eq!(model.active_page(), before.active_page());
        assert_eq!(windows.groups()[0].active, "new-page");
        assert_eq!(windows.groups()[0].pages, ["b", "new-page"]);
        let page = model.pages().last().unwrap();
        assert_eq!(page.id, "new-page");
        assert!(page.floating);
        assert!(page.widgets.is_empty());
        assert!(page.nodes.is_empty());
        assert!(page.root.is_none());
        windows.apply(&mut model, WindowCommand::Close(id)).unwrap();
        assert_eq!(model.active_page(), "new-page");
        assert!(windows.groups().is_empty());
        assert!(model.pages().iter().all(|page| !page.floating));
    }

    #[test]
    fn detached_page_file_rename_preserves_window_and_selection() {
        let mut model = model();
        let mut windows = WindowPlacement::default();
        windows
            .apply(
                &mut model,
                WindowCommand::Move {
                    page: "a".into(),
                    target: WindowTarget::New,
                    onto: None,
                },
            )
            .unwrap();
        let id = windows.groups()[0].id;
        windows
            .apply(
                &mut model,
                WindowCommand::Move {
                    page: "b".into(),
                    target: WindowTarget::Existing(id),
                    onto: None,
                },
            )
            .unwrap();
        model
            .apply(WorkspaceCommand::RenamePageFile {
                page: "b".into(),
                new_id: "renamed".into(),
            })
            .unwrap();
        windows.rename_page("b", "renamed");
        windows.reconcile(&mut model).unwrap();
        assert_eq!(windows.groups().len(), 1);
        assert_eq!(windows.groups()[0].id, id);
        assert_eq!(windows.groups()[0].pages, ["a", "renamed"]);
        assert_eq!(windows.groups()[0].active, "renamed");
    }

    #[test]
    fn failed_move_is_atomic_and_saved_groups_recover_missing_members() {
        let mut model = model();
        let mut windows = WindowPlacement::default();
        windows
            .apply(
                &mut model,
                WindowCommand::Move {
                    page: "b".into(),
                    target: WindowTarget::New,
                    onto: None,
                },
            )
            .unwrap();
        let saved = windows.clone();
        let before = model.clone();
        assert!(windows
            .apply(
                &mut model,
                WindowCommand::Move {
                    page: "a".into(),
                    target: WindowTarget::Existing(999),
                    onto: None,
                }
            )
            .is_err());
        assert_eq!(windows, saved);
        assert_eq!(model, before);
        let encoded = serde_json::to_string(&windows).unwrap();
        let mut restored: WindowPlacement = serde_json::from_str(&encoded).unwrap();
        model
            .apply(WorkspaceCommand::RemovePage {
                page: "b".into(),
                discard_widgets: true,
            })
            .unwrap();
        restored.reconcile(&mut model).unwrap();
        assert!(restored.groups().is_empty());
        assert_eq!(model.pages().len(), 2);
    }
}
