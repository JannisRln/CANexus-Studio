//! Entries, search and ranking of the command palette (REQ-UX-024,
//! REQ-CMD-006).
//!
//! The palette only chooses. `App` runs every entry through the same checked
//! commands and page transactions as the menus, the toolbar and the page strip.

use crate::{
    keymap::Keymap, macros::Macro, toolbar_icons::ToolbarIcon, trace_profile::TraceProfile,
    CommandId, COMMANDS,
};

/// What an entry does when it is run.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    Command(CommandId),
    /// Show a page in the main window.
    OpenPage(String),
    /// Add a built-in widget kind to the active page of the main window.
    AddWidget(&'static str),
    /// Bring the only widget of a kind to the front, once it is on the page.
    ShowWidget(crate::Panel),
}

/// Sections of the list, in display order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Category {
    Measurement,
    Project,
    Pages,
    Macros,
    Trace,
    Widgets,
    Panels,
    Setup,
    Help,
}

impl Category {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Measurement => "Measurement",
            Self::Project => "Project",
            Self::Pages => "Pages",
            Self::Macros => "Macros",
            Self::Trace => "Trace",
            Self::Widgets => "Add widget",
            Self::Panels => "Panels",
            Self::Setup => "Setup",
            Self::Help => "Help",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub(crate) action: Action,
    pub(crate) category: Category,
    pub(crate) icon: ToolbarIcon,
    pub(crate) label: String,
    /// Further search words that are not shown.
    pub(crate) keywords: String,
    pub(crate) unavailable: Option<&'static str>,
}

impl Entry {
    pub(crate) fn shortcut(&self, keymap: &Keymap) -> Option<String> {
        match self.action {
            Action::Command(id) => keymap.keys(id).map(|keys| keys.to_string()),
            _ => None,
        }
    }
}

fn category(id: CommandId) -> Category {
    match id {
        CommandId::StartCapture
        | CommandId::StopCapture
        | CommandId::DiscardMeasurement
        | CommandId::StopAllTransmit
        | CommandId::StartRecording
        | CommandId::StopRecording
        | CommandId::OpenRecording
        | CommandId::OpenLastRecording => Category::Measurement,
        CommandId::NextPage | CommandId::PreviousPage | CommandId::Page(_) => Category::Pages,
        CommandId::SaveLayout
        | CommandId::RestoreLayout
        | CommandId::NewProject
        | CommandId::OpenProject => Category::Project,
        CommandId::TraceProfile(_)
        | CommandId::TracePluginView
        | CommandId::TraceClearPins
        | CommandId::TraceShowSourceFrame
        | CommandId::TraceChangedOnly
        | CommandId::TraceSetReference
        | CommandId::TraceClearReference
        | CommandId::TraceClearView
        | CommandId::TraceShowCleared
        | CommandId::TraceToggleAge => Category::Trace,
        CommandId::ResetPanels
        | CommandId::DockFloatingPanels
        | CommandId::FloatPanel(_)
        | CommandId::DockPanel(_)
        | CommandId::ShowBusStatistics
        | CommandId::ShowAccessAudit => Category::Panels,
        CommandId::OpenSetup(_) | CommandId::PluginManager => Category::Setup,
        CommandId::StopMacro | CommandId::Macro(_) | CommandId::ProjectMacro(_) => Category::Macros,
        CommandId::SystemDiagnostics | CommandId::About => Category::Help,
    }
}

/// Icon of a command in menus and in the palette.
pub(crate) fn icon(id: CommandId) -> ToolbarIcon {
    match id {
        CommandId::StartCapture => ToolbarIcon::Start,
        CommandId::StopCapture
        | CommandId::StopAllTransmit
        | CommandId::StopRecording
        | CommandId::StopMacro => ToolbarIcon::Stop,
        CommandId::Macro(_) | CommandId::ProjectMacro(_) => ToolbarIcon::Bolt,
        CommandId::NextPage | CommandId::Page(_) => ToolbarIcon::Newer,
        CommandId::PreviousPage => ToolbarIcon::Older,
        CommandId::StartRecording => ToolbarIcon::Record,
        CommandId::OpenRecording => ToolbarIcon::Import,
        CommandId::OpenLastRecording => ToolbarIcon::Reveal,
        CommandId::DiscardMeasurement => ToolbarIcon::Delete,
        CommandId::SaveLayout => ToolbarIcon::Save,
        CommandId::RestoreLayout | CommandId::ResetPanels => ToolbarIcon::Reset,
        CommandId::NewProject => ToolbarIcon::NewProject,
        CommandId::OpenProject => ToolbarIcon::OpenProject,
        CommandId::TraceProfile(TraceProfile::Raw) => ToolbarIcon::Code,
        CommandId::TraceProfile(_) => ToolbarIcon::Columns,
        CommandId::TracePluginView | CommandId::PluginManager => ToolbarIcon::Plugin,
        CommandId::TraceClearPins | CommandId::TraceSetReference => ToolbarIcon::Pin,
        CommandId::TraceShowSourceFrame => ToolbarIcon::Target,
        CommandId::TraceChangedOnly => ToolbarIcon::Filter,
        CommandId::TraceClearReference | CommandId::TraceClearView => ToolbarIcon::Close,
        CommandId::TraceShowCleared => ToolbarIcon::Reveal,
        CommandId::TraceToggleAge => ToolbarIcon::Gauge,
        CommandId::DockFloatingPanels | CommandId::DockPanel(_) => ToolbarIcon::Dock,
        CommandId::FloatPanel(_) => ToolbarIcon::Detach,
        CommandId::ShowBusStatistics => ToolbarIcon::Bars,
        CommandId::ShowAccessAudit => ToolbarIcon::Shield,
        CommandId::OpenSetup(section) => section.icon(),
        CommandId::SystemDiagnostics => ToolbarIcon::Pulse,
        CommandId::About => ToolbarIcon::Info,
    }
}

/// The registered commands. `project_open` selects the project wording of the
/// layout commands; `unavailable` is the shared availability check.
pub(crate) fn command_entries(
    project_open: bool,
    unavailable: impl Fn(CommandId) -> Option<&'static str>,
) -> Vec<Entry> {
    COMMANDS
        .iter()
        // The default panel set exists only in the standalone fixture.
        .filter(|command| !project_open || command.id != CommandId::ResetPanels)
        .map(|command| Entry {
            action: Action::Command(command.id),
            category: category(command.id),
            icon: icon(command.id),
            label: match command.id {
                CommandId::SaveLayout if project_open => "Save Project",
                CommandId::RestoreLayout if project_open => "Discard Project Changes",
                _ => command.label,
            }
            .to_owned(),
            keywords: command.keywords.to_owned(),
            unavailable: unavailable(command.id),
        })
        .collect()
}

fn macro_entry(id: CommandId, label: String, unavailable: Option<&'static str>) -> Entry {
    Entry {
        action: Action::Command(id),
        category: category(id),
        icon: icon(id),
        label,
        keywords: "macro sequence run".to_owned(),
        unavailable,
    }
}

/// The macros of the user, each as a command.
pub(crate) fn macro_entries(
    macros: &[Macro],
    unavailable: impl Fn(CommandId) -> Option<&'static str>,
) -> Vec<Entry> {
    (0..)
        .map(CommandId::Macro)
        .zip(macros)
        .map(|(id, item)| macro_entry(id, item.name.clone(), unavailable(id)))
        .collect()
}

/// The macros of the open project that can be used.
pub(crate) fn project_macro_entries(
    macros: &[crate::macros::shared::Entry],
    unavailable: impl Fn(CommandId) -> Option<&'static str>,
) -> Vec<Entry> {
    (0..)
        .map(CommandId::ProjectMacro)
        .zip(macros)
        .filter_map(|(id, (_, item))| {
            let label = format!("{} (project)", item.as_ref().ok()?.name);
            Some(macro_entry(id, label, unavailable(id)))
        })
        .collect()
}

/// How well `query` fits an entry, lower is better; `None` is no match. Every
/// word of the query must occur, in any order.
fn rank(query: &str, label: &str, keywords: &str) -> Option<u8> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Some(0);
    }
    let label = label.to_lowercase();
    if label == query {
        return Some(0);
    }
    if label.starts_with(&query) {
        return Some(1);
    }
    let words = || query.split_whitespace();
    let starts = |word: &str| {
        label
            .split(|c: char| !c.is_alphanumeric())
            .any(|part| part.starts_with(word))
    };
    if words().all(starts) {
        return Some(2);
    }
    if words().all(|word| label.contains(word)) {
        return Some(3);
    }
    let keywords = keywords.to_lowercase();
    words()
        .all(|word| label.contains(word) || keywords.contains(word))
        .then_some(4)
}

/// Entries to show for `query`.
///
/// Without a query these are the entries that can run now, by section. A
/// search also finds entries that cannot run, with their reason: the best
/// match stays first even then, so Enter never runs a weaker match instead.
pub(crate) fn search(entries: Vec<Entry>, query: &str) -> Vec<Entry> {
    let browsing = query.trim().is_empty();
    let mut found: Vec<(u8, Entry)> = entries
        .into_iter()
        .filter(|entry| !browsing || entry.unavailable.is_none())
        .filter_map(|entry| Some((rank(query, &entry.label, &entry.keywords)?, entry)))
        .collect();
    if browsing {
        found.sort_by_key(|(_, entry)| entry.category);
    } else {
        found.sort_by_key(|(rank, entry)| (*rank, entry.unavailable.is_some()));
    }
    found.into_iter().map(|(_, entry)| entry).collect()
}

/// Commands found for `query`, all taken as available.
#[cfg(test)]
pub(crate) fn matching_commands(query: &str) -> Vec<&'static crate::Command> {
    search(command_entries(false, |_| None), query)
        .iter()
        .filter_map(|entry| {
            COMMANDS
                .iter()
                .find(|command| entry.action == Action::Command(command.id))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<Entry> {
        command_entries(false, |_| None)
    }

    fn first(query: &str) -> Option<Action> {
        search(all(), query)
            .first()
            .map(|entry| entry.action.clone())
    }

    #[test]
    fn every_command_is_found_first_by_its_own_label() {
        for command in COMMANDS {
            assert_eq!(
                first(command.label),
                Some(Action::Command(command.id)),
                "{}",
                command.label
            );
        }
    }

    #[test]
    fn words_match_in_any_order_and_in_keywords() {
        assert_eq!(
            first("raw trace"),
            Some(Action::Command(CommandId::TraceProfile(TraceProfile::Raw)))
        );
        assert_eq!(
            first("  BITRATE  "),
            Some(Action::Command(CommandId::OpenSetup(
                crate::SetupSection::Channels
            )))
        );
        assert_eq!(first("no such command"), None);
    }

    #[test]
    fn label_matches_come_before_keyword_matches() {
        let labels: Vec<_> = search(all(), "stop").into_iter().map(|e| e.label).collect();
        assert_eq!(labels[..2], ["Stop capture", "Stop all transmission"]);
    }

    #[test]
    fn browsing_lists_available_entries_by_section() {
        let entries = command_entries(true, |id| {
            (id == CommandId::StopCapture).then_some("No capture is running.")
        });
        let shown = search(entries, " ");
        assert!(shown.iter().all(|entry| entry.unavailable.is_none()));
        assert!(shown.is_sorted_by_key(|entry| entry.category));
        assert!(shown.iter().any(|entry| entry.label == "Start capture"));
        assert!(!shown.iter().any(|entry| entry.label == "Stop capture"));
    }

    #[test]
    fn an_unavailable_best_match_is_never_replaced_by_a_weaker_one() {
        let entries = command_entries(false, |id| {
            (id == CommandId::StopCapture).then_some("No capture is running.")
        });
        let shown = search(entries, "stop capture");
        assert_eq!(shown[0].action, Action::Command(CommandId::StopCapture));
        assert_eq!(shown[0].unavailable, Some("No capture is running."));
    }

    #[test]
    fn a_project_uses_project_wording_and_hides_the_fixture_reset() {
        let labels: Vec<_> = command_entries(true, |_| None)
            .into_iter()
            .map(|entry| entry.label)
            .collect();
        assert!(labels.iter().any(|label| label == "Save Project"));
        assert!(labels
            .iter()
            .any(|label| label == "Discard Project Changes"));
        assert!(!labels.iter().any(|label| label == "Reset workspace panels"));
        // A second Trace of the page is the Comparison Trace of a project.
        assert!(labels.iter().any(|label| label == "Float Comparison Trace"));
    }
}
