//! Personal view of a workspace (ADR-015): only what differs from the default
//! of the project. Everything else keeps following the project.

use std::collections::{BTreeMap, BTreeSet};

use crate::contract::Contract;
use crate::places::{self, Place, Places, Side};
use crate::widget_payload::{self, Differences};
use crate::workspace_commands::detach_widget;
use crate::{DockNode, WidgetInstance, WorkspaceDefinition, WorkspacePage};

/// What the desktop knows about the widget kinds it can show.
pub trait Provider {
    /// Declared settings of a widget kind; empty for an unknown one.
    fn contract(&self, kind: &str) -> Contract<'_>;

    /// The configuration with all settings, in the form in which the widget
    /// saves it. A saved one may leave out settings with their default value.
    fn complete(&self, widget: &WidgetInstance) -> Option<String>;
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PersonalPage {
    /// Whether the page has a window of its own.
    pub(crate) window: Option<bool>,
    pub(crate) places: Places,
    pub(crate) settings: BTreeMap<String, Differences>,
}

impl PersonalPage {
    pub(crate) fn is_empty(&self) -> bool {
        self.window.is_none() && self.places.is_empty() && self.settings.is_empty()
    }
}

/// Differences of one person from the project default, by page.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PersonalView {
    pub(crate) pages: BTreeMap<String, PersonalPage>,
}

/// What a person has changed at one widget.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersonalChange {
    pub widget: String,
    /// Names of the settings for the user.
    pub settings: Vec<String>,
}

impl PersonalView {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Whether a page or, without a page, a widget differs from the default.
    #[must_use]
    pub fn changes_widget(&self, widget: &str) -> bool {
        self.pages
            .values()
            .any(|page| page.places.contains_key(widget) || page.settings.contains_key(widget))
    }

    #[must_use]
    pub fn changes_page(&self, page: &str) -> bool {
        self.pages.contains_key(page)
    }

    /// Names the differences of a page for the user, by widget.
    #[must_use]
    pub fn changes(&self, page: &WorkspacePage, provider: &dyn Provider) -> Vec<PersonalChange> {
        let Some(personal) = self.pages.get(&page.id) else {
            return Vec::new();
        };
        page.widgets
            .iter()
            .filter_map(|widget| {
                let contract = provider.contract(&widget.kind);
                let mut settings = Vec::new();
                if personal.places.contains_key(&widget.id) {
                    settings.push("Position".to_owned());
                }
                for path in personal
                    .settings
                    .get(&widget.id)
                    .into_iter()
                    .flat_map(BTreeMap::keys)
                {
                    let label = contract.setting(path).map_or(path.as_str(), |s| s.label);
                    if !settings.iter().any(|known| known == label) {
                        settings.push(label.to_owned());
                    }
                }
                (!settings.is_empty()).then(|| PersonalChange {
                    widget: widget.id.clone(),
                    settings,
                })
            })
            .collect()
    }

    /// Gives up the personal view of a page.
    pub fn reset_page(&mut self, page: &str) {
        self.pages.remove(page);
    }

    /// Gives up the personal view of a widget.
    pub fn reset_widget(&mut self, widget: &str) {
        self.pages.retain(|_, page| {
            page.places.remove(widget);
            page.settings.remove(widget);
            !page.is_empty()
        });
    }

    /// The workspace as this person sees it.
    #[must_use]
    pub fn apply(
        &self,
        default: &WorkspaceDefinition,
        provider: &dyn Provider,
    ) -> WorkspaceDefinition {
        if self.is_empty() {
            return default.clone();
        }
        let pages = default
            .pages()
            .iter()
            .map(|page| {
                let shown = self.apply_page(page, provider);
                // A page that a foreign or outdated file would make invalid
                // is shown as the project defines it.
                WorkspaceDefinition::new(shown.id.clone(), vec![shown.clone()])
                    .map_or_else(|_| page.clone(), |_| shown)
            })
            .collect();
        default
            .replace_layout(default.active_page().to_owned(), pages)
            .unwrap_or_else(|_| default.clone())
    }

    fn apply_page(&self, default: &WorkspacePage, provider: &dyn Provider) -> WorkspacePage {
        let mut page = default.clone();
        for widget in &mut page.widgets {
            // The settings follow a widget that the team moved to another page.
            let Some(settings) = self
                .pages
                .values()
                .find_map(|personal| personal.settings.get(&widget.id))
            else {
                continue;
            };
            let contract = provider.contract(&widget.kind);
            let base = provider
                .complete(widget)
                .unwrap_or_else(|| widget.configuration.clone());
            if let Some(text) = widget_payload::overlay(&base, settings, &contract) {
                let mut changed = widget.clone();
                changed.configuration = text;
                // Settings that this version cannot read are left out.
                if !widget_payload::same(&changed.configuration, &base)
                    && provider.complete(&changed).is_some()
                {
                    *widget = changed;
                }
            }
        }
        let Some(personal) = self.pages.get(&page.id) else {
            return page;
        };
        if let Some(window) = personal.window {
            page.floating = window;
        }
        let exists = |id: &String| page.widgets.iter().any(|widget| widget.id == *id);
        // A place whose neighbour is gone does not count, the default does.
        let own: Places = personal
            .places
            .iter()
            .filter(|(id, place)| {
                exists(id)
                    && place
                        .beside
                        .as_ref()
                        .is_none_or(|peer| peer != *id && exists(peer))
            })
            .map(|(id, place)| (id.clone(), place.clone()))
            .collect();
        if own.is_empty() {
            return page;
        }
        let Some(mut all) = places::encode(&page, &Places::new()) else {
            return page;
        };
        let main = |place: &Place| place.beside.is_none() && place.window.is_none();
        let first = own
            .iter()
            .find(|(_, place)| main(place) && !place.minimized)
            .map(|(id, _)| id.clone());
        if let Some(first) = first {
            for (id, place) in &mut all {
                if main(place) && !place.minimized && *id != first {
                    place.beside = Some(first.clone());
                    place.side = Side::Right;
                    place.share = 500;
                    place.order = i64::MAX;
                }
            }
        }
        all.extend(own);
        set_layout(&mut page, &all);
        page
    }

    /// Divides what is shown into the part of the project and the personal
    /// view, such that `personal.apply(&project)` shows the same again.
    ///
    /// `previous` keeps what belongs to widgets and pages that this state of
    /// the project does not have, for example on another branch.
    ///
    /// # Errors
    /// Returns an error if the part of the project would not be valid.
    pub fn divide(
        default: Option<&WorkspaceDefinition>,
        shown: &WorkspaceDefinition,
        previous: &Self,
        provider: &dyn Provider,
    ) -> Result<(WorkspaceDefinition, Self), crate::LoadError> {
        let defaults: BTreeMap<&str, &WidgetInstance> = default
            .into_iter()
            .flat_map(WorkspaceDefinition::pages)
            .flat_map(|page| &page.widgets)
            .map(|widget| (widget.id.as_str(), widget))
            .collect();
        let mut personal = Self::default();
        let mut pages = Vec::with_capacity(shown.pages().len());
        for page in shown.pages() {
            let saved = default.and_then(|default| default_page(default, shown, &page.id));
            let (project, own) = divide_page(saved, &defaults, page, provider);
            pages.push(project);
            if !own.is_empty() {
                personal.pages.insert(page.id.clone(), own);
            }
        }
        let project = shown.replace_layout(shown.active_page().to_owned(), pages)?;
        personal.keep_unknown(previous, default, shown, &defaults);
        Ok((project, personal))
    }

    fn keep_unknown(
        &mut self,
        previous: &Self,
        default: Option<&WorkspaceDefinition>,
        shown: &WorkspaceDefinition,
        defaults: &BTreeMap<&str, &WidgetInstance>,
    ) {
        let shown_widgets: BTreeSet<&str> = shown
            .pages()
            .iter()
            .flat_map(|page| &page.widgets)
            .map(|widget| widget.id.as_str())
            .collect();
        let unknown = |id: &str| !shown_widgets.contains(id) && !defaults.contains_key(id);
        let has =
            |model: &WorkspaceDefinition, id: &str| model.pages().iter().any(|page| page.id == id);
        for (id, old) in &previous.pages {
            if !has(shown, id) {
                if !default.is_some_and(|default| has(default, id)) {
                    self.pages.insert(id.clone(), old.clone());
                }
                continue;
            }
            let mut page = self.pages.remove(id).unwrap_or_default();
            for (widget, place) in &old.places {
                if unknown(widget) {
                    page.places.insert(widget.clone(), place.clone());
                }
            }
            for (widget, settings) in &old.settings {
                if unknown(widget) {
                    page.settings.insert(widget.clone(), settings.clone());
                }
            }
            if !page.is_empty() {
                self.pages.insert(id.clone(), page);
            }
        }
    }
}

/// The default of a shown page, also when its file was renamed since.
fn default_page<'a>(
    default: &'a WorkspaceDefinition,
    shown: &WorkspaceDefinition,
    id: &str,
) -> Option<&'a WorkspacePage> {
    let find = |id: &str| default.pages().iter().find(|page| page.id == id);
    find(id).or_else(|| {
        shown
            .page_renames
            .get(id)?
            .iter()
            .filter(|old| !shown.pages().iter().any(|page| page.id == **old))
            .find_map(|old| find(old))
    })
}

fn divide_page(
    default: Option<&WorkspacePage>,
    defaults: &BTreeMap<&str, &WidgetInstance>,
    shown: &WorkspacePage,
    provider: &dyn Provider,
) -> (WorkspacePage, PersonalPage) {
    let mut project = shown.clone();
    let mut personal = PersonalPage::default();
    for widget in &mut project.widgets {
        let saved = defaults.get(widget.id.as_str()).copied();
        if let Some(settings) = saved.and_then(|saved| divide_widget(saved, widget, provider)) {
            personal.settings.insert(widget.id.clone(), settings);
        }
    }
    let Some(default) = default else {
        return (project, personal);
    };
    if default.floating != shown.floating {
        project.floating = default.floating;
        personal.window = Some(shown.floating);
    }
    if let Some(places) = divide_layout(default, shown, &mut project) {
        personal.places = places;
    }
    (project, personal)
}

/// Replaces the shown configuration by the part of the project.
fn divide_widget(
    default: &WidgetInstance,
    widget: &mut WidgetInstance,
    provider: &dyn Provider,
) -> Option<Differences> {
    let contract = provider.contract(&widget.kind);
    if default.configuration == widget.configuration
        || default.kind != widget.kind
        || default.configuration_version != widget.configuration_version
        || !contract.has_personal()
    {
        return None;
    }
    let complete = |widget: &WidgetInstance| {
        provider
            .complete(widget)
            .unwrap_or_else(|| widget.configuration.clone())
    };
    let saved = complete(default);
    let (project, personal) = widget_payload::divide(&saved, &complete(widget), &contract)?;
    if widget_payload::same(&project, &saved) {
        widget.configuration.clone_from(&default.configuration);
    } else if !personal.is_empty() {
        widget.configuration = project;
    }
    (!personal.is_empty()).then_some(personal)
}

/// Sets the layout of the project part and returns the personal places.
fn divide_layout(
    default: &WorkspacePage,
    shown: &WorkspacePage,
    project: &mut WorkspacePage,
) -> Option<Places> {
    let ids = |page: &WorkspacePage| -> BTreeSet<String> {
        page.widgets
            .iter()
            .map(|widget| widget.id.clone())
            .collect()
    };
    let (before, after) = (ids(default), ids(shown));
    let mut base = default.clone();
    while let Some(index) = base
        .widgets
        .iter()
        .position(|widget| !after.contains(&widget.id))
    {
        detach_widget(&mut base, index).ok()?;
    }
    let saved = places::encode(&base, &Places::new())?;
    let now = places::encode(shown, &saved)?;
    if saved.iter().all(|(id, place)| now.get(id) == Some(place)) {
        // Only new widgets have a place of their own.
        return None;
    }
    if before == after {
        project.root.clone_from(&default.root);
        project.nodes.clone_from(&default.nodes);
        project.floating_groups.clone_from(&default.floating_groups);
        project.minimized.clone_from(&default.minimized);
        project.anchors.clone_from(&default.anchors);
    } else {
        let mut all = saved;
        all.extend(
            now.into_iter()
                .filter(|(id, _)| !before.contains(id))
                .collect::<Places>(),
        );
        set_layout(project, &all);
    }
    let saved = places::encode(project, &Places::new())?;
    let now = places::encode(shown, &saved)?;
    Some(
        now.into_iter()
            .filter(|(id, place)| saved.get(id) != Some(place))
            .collect(),
    )
}

/// Arranges the page by its places and keeps the selected tabs.
fn set_layout(page: &mut WorkspacePage, all: &Places) {
    let selected: Vec<String> = page
        .nodes
        .iter()
        .filter_map(|node| match node {
            DockNode::Tabs {
                widgets, active, ..
            } => widgets.get(*active).cloned(),
            DockNode::Split { .. } => None,
        })
        .collect();
    places::decode(page, all);
    for node in &mut page.nodes {
        if let DockNode::Tabs {
            widgets, active, ..
        } = node
        {
            if let Some(index) = widgets.iter().position(|id| selected.contains(id)) {
                *active = index;
            }
        }
    }
}

#[cfg(test)]
#[path = "personal_tests.rs"]
pub(crate) mod tests;
