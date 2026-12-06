//! Local logical-channel mappings of the open project (DEV-029, DEV-DEC-020).
//!
//! The store `channel-map.toml` lives in the per-user state directory (see
//! [`crate::workspace_layout::state_dir`]), never inside an ECU project. All
//! store I/O (load, set, remove, save) runs on a short-lived worker thread;
//! the UI thread only polls the result and re-resolves the declared channels.
//!
//! A mapping only says where a channel would be connected. It never arms
//! transmission and never selects a transmit device (DEV-DEC-016); this
//! module does not touch the Send panel or the TX scheduler.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use canexus_project::{
    ChannelState, DeviceSelector, LoadedProject, LocalChannelMap, MapError, ProjectKey,
    ResolvedChannel,
};
use eframe::egui;

/// Backends offered in the combo box (identifiers accepted by `channel_map`).
pub(crate) const KNOWN_BACKENDS: [&str; 4] = ["virtual", "socketcan", "pcan", "vector"];

/// File name of the store inside the per-user state directory.
const STORE_FILE: &str = "channel-map.toml";

/// Safety hint shown next to the mapping editor.
pub(crate) const SAFETY_HINT: &str = "Mappings do not authorize transmission.";

/// Default store location, next to the workspace layout.
pub(crate) fn default_store_path() -> Option<PathBuf> {
    Some(crate::workspace_layout::state_dir()?.join(STORE_FILE))
}

/// Mapping state label; text, not colour, carries the meaning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StateLabel {
    Mapped,
    Unmapped,
    Stale,
    Ambiguous,
}

impl StateLabel {
    fn text(self) -> &'static str {
        match self {
            Self::Mapped => "Mapped",
            Self::Unmapped => "Unmapped",
            Self::Stale => "Stale",
            Self::Ambiguous => "Ambiguous",
        }
    }
}

/// Display form of one resolved channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DisplayRow {
    pub name: String,
    pub label: StateLabel,
    /// Backend / device / channel or an explanation.
    pub detail: String,
    /// Current mapping, used to prefill the editor.
    pub selector: Option<DeviceSelector>,
    /// True if the project declares the channel (stale rows are not editable
    /// except for removal).
    pub declared: bool,
}

fn selector_text(selector: &DeviceSelector) -> String {
    format!(
        "backend {} / device {} / channel {}",
        selector.backend(),
        selector.device(),
        selector.channel().unwrap_or("(whole device)")
    )
}

/// Converts resolver output to display rows.
pub(crate) fn display_rows(rows: &[ResolvedChannel]) -> Vec<DisplayRow> {
    rows.iter()
        .map(|row| {
            let (label, detail, selector, declared) = match &row.state {
                ChannelState::Mapped(s) => (StateLabel::Mapped, selector_text(s), Some(s), true),
                ChannelState::Unmapped => (
                    StateLabel::Unmapped,
                    "no device assigned".to_owned(),
                    None,
                    true,
                ),
                ChannelState::MappingRefersToUnknownChannel(s) => (
                    StateLabel::Stale,
                    format!(
                        "{}; the project does not declare this channel (entry kept)",
                        selector_text(s)
                    ),
                    Some(s),
                    false,
                ),
                ChannelState::Ambiguous { selector, channels } => (
                    StateLabel::Ambiguous,
                    format!(
                        "{}; overlaps with: {}",
                        selector_text(selector),
                        channels
                            .iter()
                            .filter(|c| **c != row.name)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Some(selector),
                    true,
                ),
                // `ChannelState` is non-exhaustive: treat future states as unmapped.
                _ => (StateLabel::Unmapped, "unknown state".to_owned(), None, true),
            };
            DisplayRow {
                name: row.name.clone(),
                label,
                detail,
                selector: selector.cloned(),
                declared,
            }
        })
        .collect()
}

/// User-facing text for a store error. Failed loads and saves never modify the
/// file, which the text says explicitly where it matters.
pub(crate) fn error_text(error: &MapError, path: &Path) -> String {
    let file = path.display();
    match error {
        MapError::Corrupt { .. } | MapError::NewerSchema { .. } | MapError::TooLarge => {
            format!("Mapping file {file} was not overwritten: {error}")
        }
        other => format!("Mapping file {file}: {other}"),
    }
}

/// One store operation executed on the worker.
#[derive(Clone, Debug)]
enum Op {
    Load,
    Set {
        channel: String,
        selector: DeviceSelector,
    },
    Remove {
        channel: String,
    },
}

type JobResult = Result<LocalChannelMap, MapError>;

/// Runs `op` against the store at `path` and returns the resulting map.
/// Set/remove re-read the file first, so a concurrent edit by another
/// instance is not lost wholesale (last writer wins per operation).
fn run_op(path: &Path, key: &ProjectKey, label: &str, op: &Op) -> JobResult {
    let mut map = LocalChannelMap::load(path)?;
    match op {
        Op::Load => {}
        Op::Set { channel, selector } => {
            map.set_mapping(key, Some(label), channel, selector.clone())?;
            map.save(path)?;
        }
        Op::Remove { channel } => {
            map.remove_mapping(key, channel);
            map.save(path)?;
        }
    }
    Ok(map)
}

/// Editable text of one channel row.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Draft {
    pub backend: String,
    pub device: String,
    pub channel: String,
}

impl Draft {
    fn from_selector(selector: Option<&DeviceSelector>) -> Self {
        match selector {
            Some(s) => Self {
                backend: s.backend().to_owned(),
                device: s.device().to_owned(),
                channel: s.channel().unwrap_or_default().to_owned(),
            },
            None => Self {
                backend: KNOWN_BACKENDS[0].to_owned(),
                ..Self::default()
            },
        }
    }

    /// Validated selector; an empty channel field means the whole device.
    pub(crate) fn selector(&self) -> Result<DeviceSelector, MapError> {
        let channel = self.channel.trim();
        DeviceSelector::new(
            self.backend.trim(),
            self.device.trim(),
            (!channel.is_empty()).then_some(channel),
        )
    }
}

/// State of the mapping editor for the currently open project.
#[derive(Default)]
pub(crate) struct ChannelMapUi {
    store_path: Option<PathBuf>,
    key: Option<ProjectKey>,
    label: String,
    map: Option<LocalChannelMap>,
    rows: Vec<DisplayRow>,
    drafts: BTreeMap<String, Draft>,
    receiver: Option<mpsc::Receiver<JobResult>>,
    message: Option<String>,
    error: Option<String>,
}

impl ChannelMapUi {
    /// Creates the editor with an explicit store path (`None`: no per-user
    /// directory is known, mappings are unavailable).
    pub(crate) fn new(store_path: Option<PathBuf>) -> Self {
        Self {
            store_path,
            ..Self::default()
        }
    }

    /// True while a store operation runs (repaint hint).
    pub(crate) fn is_busy(&self) -> bool {
        self.receiver.is_some()
    }

    /// Current display rows.
    #[cfg(test)]
    pub(crate) fn rows(&self) -> &[DisplayRow] {
        &self.rows
    }

    /// Last error text.
    #[cfg(test)]
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Resets the editor for a newly opened project and loads the store in
    /// the background.
    pub(crate) fn start_load(&mut self, project: &LoadedProject) {
        self.map = None;
        self.rows.clear();
        self.drafts.clear();
        self.message = None;
        self.error = None;
        self.receiver = None;
        self.label = project.definition.name.clone();
        match ProjectKey::from_project(project) {
            Ok(key) => {
                self.key = Some(key);
                self.spawn(Op::Load);
            }
            Err(error) => {
                self.key = None;
                self.error = Some(format!("Cannot identify the project: {error}"));
            }
        }
    }

    fn spawn(&mut self, op: Op) {
        let (Some(path), Some(key)) = (self.store_path.clone(), self.key.clone()) else {
            self.error = Some("No per-user state directory is available".to_owned());
            return;
        };
        let label = self.label.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let failed = sender.clone();
        let spawned = thread::Builder::new()
            .name("channel-map".into())
            .spawn(move || {
                let _ = sender.send(run_op(&path, &key, &label, &op));
            });
        match spawned {
            Ok(_) => self.receiver = Some(receiver),
            Err(error) => {
                let _ = failed.send(Err(MapError::Io {
                    kind: error.kind(),
                    message: format!("cannot start worker: {error}"),
                }));
                self.receiver = Some(receiver);
            }
        }
    }

    /// Polls the worker and re-resolves against `project`.
    pub(crate) fn poll(&mut self, project: Option<&LoadedProject>) {
        let Some(receiver) = &self.receiver else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(MapError::Io {
                kind: std::io::ErrorKind::Other,
                message: "mapping worker stopped unexpectedly".to_owned(),
            }),
        };
        self.receiver = None;
        let path = self.store_path.clone().unwrap_or_default();
        match result {
            Ok(map) => {
                self.map = Some(map);
                self.error = None;
                self.reresolve(project);
            }
            Err(error) => self.error = Some(error_text(&error, &path)),
        }
    }

    fn reresolve(&mut self, project: Option<&LoadedProject>) {
        let (Some(map), Some(project)) = (&self.map, project) else {
            return;
        };
        match map.resolve(project) {
            Ok(rows) => {
                self.rows = display_rows(&rows);
                self.drafts = self
                    .rows
                    .iter()
                    .map(|r| (r.name.clone(), Draft::from_selector(r.selector.as_ref())))
                    .collect();
            }
            Err(error) => {
                self.rows.clear();
                self.error = Some(format!("Cannot resolve channels: {error}"));
            }
        }
    }

    /// Validates the draft of `channel` and saves it in the background.
    pub(crate) fn save_mapping(&mut self, channel: &str) {
        if self.is_busy() {
            return;
        }
        let Some(draft) = self.drafts.get(channel) else {
            return;
        };
        match draft.selector() {
            Ok(selector) => {
                self.message = Some(format!("Saving mapping of {channel}"));
                self.error = None;
                self.spawn(Op::Set {
                    channel: channel.to_owned(),
                    selector,
                });
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    /// Removes the mapping of `channel` in the background.
    pub(crate) fn remove_mapping(&mut self, channel: &str) {
        if self.is_busy() {
            return;
        }
        self.message = Some(format!("Removing mapping of {channel}"));
        self.error = None;
        self.spawn(Op::Remove {
            channel: channel.to_owned(),
        });
    }

    /// Draws the mapping section.
    pub(crate) fn ui(&mut self, ui: &mut egui::Ui) {
        ui.strong("Local channel mappings");
        ui.label(SAFETY_HINT);
        match &self.store_path {
            Some(path) => {
                ui.label(format!(
                    "Store (per user, outside the project): {}",
                    path.display()
                ));
            }
            None => {
                ui.label("No per-user state directory: mappings are unavailable.");
            }
        }
        if self.is_busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(self.message.as_deref().unwrap_or("Loading mappings"));
            });
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, format!("Error: {error}"));
        }
        if self.rows.is_empty() && !self.is_busy() && self.error.is_none() {
            ui.label("The project declares no logical channels.");
        }
        let busy = self.is_busy();
        let editable = self.map.is_some() && !busy;
        let mut save = None;
        let mut remove = None;
        for row in &self.rows {
            let Some(draft) = self.drafts.get_mut(&row.name) else {
                continue;
            };
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.strong(&row.name);
                ui.label(format!("[{}]", row.label.text()));
                ui.label(&row.detail);
            });
            ui.horizontal_wrapped(|ui| {
                if row.declared {
                    backend_combo(ui, &row.name, &mut draft.backend);
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.device)
                            .desired_width(110.0)
                            .hint_text("device id"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.channel)
                            .desired_width(80.0)
                            .hint_text("channel"),
                    );
                    if ui
                        .add_enabled(editable, egui::Button::new("Save mapping"))
                        .clicked()
                    {
                        save = Some(row.name.clone());
                    }
                }
                if ui
                    .add_enabled(
                        editable && row.selector.is_some(),
                        egui::Button::new("Remove mapping"),
                    )
                    .clicked()
                {
                    remove = Some(row.name.clone());
                }
            });
        }
        if let Some(name) = save {
            self.save_mapping(&name);
        }
        if let Some(name) = remove {
            self.remove_mapping(&name);
        }
    }
}

fn backend_combo(ui: &mut egui::Ui, channel: &str, backend: &mut String) {
    egui::ComboBox::from_id_salt(("channel-map-backend", channel))
        .selected_text(backend.as_str())
        .show_ui(ui, |ui| {
            for known in KNOWN_BACKENDS {
                ui.selectable_value(backend, known.to_owned(), known);
            }
            if !KNOWN_BACKENDS.contains(&backend.as_str()) {
                let current = backend.clone();
                ui.selectable_value(backend, current.clone(), current);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    const PROJECT: &str = "schema_version = 1\n[project]\nname = \"ecu\"\n\
        [channels.CAN1]\ntype = \"can\"\nbitrate = 500000\n\
        [channels.CAN2]\ntype = \"can\"\nbitrate = 500000\n";

    fn project(dir: &Path) -> LoadedProject {
        let file = dir.join("canexus.toml");
        fs::write(&file, PROJECT).unwrap();
        canexus_project::load(&file).expect("project loads")
    }

    fn settle(ui: &mut ChannelMapUi, project: &LoadedProject) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_busy() {
            ui.poll(Some(project));
            assert!(Instant::now() < deadline, "worker timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn fill(ui: &mut ChannelMapUi, channel: &str, backend: &str, device: &str) {
        let draft = ui.drafts.get_mut(channel).unwrap();
        draft.backend = backend.to_owned();
        draft.device = device.to_owned();
    }

    #[test]
    fn store_path_is_in_state_dir_and_not_in_a_project() {
        if let Some(path) = default_store_path() {
            assert_eq!(path.file_name().unwrap(), STORE_FILE);
            assert_eq!(
                path.parent(),
                crate::workspace_layout::state_dir().as_deref()
            );
        }
    }

    #[test]
    fn rows_show_every_state_with_text_labels() {
        let sel = |b: &str, d: &str| DeviceSelector::new(b, d, None).unwrap();
        let rows = vec![
            ResolvedChannel {
                name: "A".into(),
                state: ChannelState::Mapped(sel("pcan", "1")),
            },
            ResolvedChannel {
                name: "B".into(),
                state: ChannelState::Unmapped,
            },
            ResolvedChannel {
                name: "C".into(),
                state: ChannelState::Ambiguous {
                    selector: sel("virtual", "v0"),
                    channels: vec!["C".into(), "D".into()],
                },
            },
            ResolvedChannel {
                name: "Old".into(),
                state: ChannelState::MappingRefersToUnknownChannel(sel("vector", "9")),
            },
        ];
        let out = display_rows(&rows);
        let labels: Vec<_> = out.iter().map(|r| r.label).collect();
        assert_eq!(
            labels,
            [
                StateLabel::Mapped,
                StateLabel::Unmapped,
                StateLabel::Ambiguous,
                StateLabel::Stale
            ]
        );
        assert!(out[0].detail.contains("backend pcan / device 1"));
        assert!(out[2].detail.contains("overlaps with: D"));
        assert!(!out[2].detail.contains("overlaps with: C"));
        assert!(!out[3].declared && out[3].selector.is_some());
        assert!(out[1].selector.is_none());
    }

    #[test]
    fn save_then_remove_roundtrip_through_the_store() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join("nested").join(STORE_FILE);
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        settle(&mut ui, &project);
        assert!(ui.error().is_none());
        assert!(ui.rows().iter().all(|r| r.label == StateLabel::Unmapped));

        fill(&mut ui, "CAN1", "virtual", "v0");
        ui.save_mapping("CAN1");
        settle(&mut ui, &project);
        assert!(store.is_file());
        assert_eq!(ui.rows()[0].label, StateLabel::Mapped);
        // Same device on CAN2 is ambiguous for both.
        fill(&mut ui, "CAN2", "virtual", "v0");
        ui.save_mapping("CAN2");
        settle(&mut ui, &project);
        assert!(ui.rows().iter().all(|r| r.label == StateLabel::Ambiguous));
        ui.remove_mapping("CAN2");
        settle(&mut ui, &project);
        assert_eq!(ui.rows()[0].label, StateLabel::Mapped);
        assert_eq!(ui.rows()[1].label, StateLabel::Unmapped);
        // Nothing was written into the project directory.
        assert_eq!(fs::read_dir(pdir.path()).unwrap().count(), 1);
    }

    #[test]
    fn invalid_draft_is_reported_without_touching_the_store() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        settle(&mut ui, &project);
        fill(&mut ui, "CAN1", "Bad Backend", "");
        ui.save_mapping("CAN1");
        assert!(!ui.is_busy());
        assert!(ui.error().is_some());
        assert!(!store.exists());
    }

    #[test]
    fn corrupt_and_newer_stores_are_kept_and_reported() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        for text in ["not [toml", "schema_version = 99\n"] {
            fs::write(&store, text).unwrap();
            let mut ui = ChannelMapUi::new(Some(store.clone()));
            ui.start_load(&project);
            settle(&mut ui, &project);
            let error = ui.error().expect("load error").to_owned();
            assert!(error.contains("was not overwritten"), "{error}");
            assert!(error.contains(&store.display().to_string()), "{error}");
            assert!(ui.rows().is_empty());
            // A save attempt fails the same way and leaves the bytes alone.
            ui.drafts.insert("CAN1".into(), Draft::from_selector(None));
            fill(&mut ui, "CAN1", "virtual", "v0");
            ui.save_mapping("CAN1");
            settle(&mut ui, &project);
            assert!(ui.error().unwrap().contains("was not overwritten"));
            assert_eq!(fs::read_to_string(&store).unwrap(), text);
        }
    }

    #[test]
    fn oversize_store_is_reported_as_too_large() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        fs::File::create(&store)
            .unwrap()
            .set_len(canexus_project::MAX_MAP_FILE_BYTES + 1)
            .unwrap();
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        settle(&mut ui, &project);
        assert!(ui.error().unwrap().contains("exceeds"));
        assert!(ui.error().unwrap().contains("not overwritten"));
    }

    #[test]
    fn stale_entries_are_listed_and_kept() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        let key = ProjectKey::from_project(&project).unwrap();
        let mut map = LocalChannelMap::new();
        map.set_mapping(
            &key,
            None,
            "Gone",
            DeviceSelector::new("pcan", "1", None).unwrap(),
        )
        .unwrap();
        map.save(&store).unwrap();
        let mut ui = ChannelMapUi::new(Some(store));
        ui.start_load(&project);
        settle(&mut ui, &project);
        let stale = ui.rows().iter().find(|r| r.name == "Gone").unwrap();
        assert_eq!(stale.label, StateLabel::Stale);
        // Saving another channel keeps the stale entry.
        fill(&mut ui, "CAN1", "virtual", "v0");
        ui.save_mapping("CAN1");
        settle(&mut ui, &project);
        assert!(ui.rows().iter().any(|r| r.label == StateLabel::Stale));
    }

    #[test]
    fn missing_state_directory_reports_an_error() {
        let pdir = tempfile::tempdir().unwrap();
        let project = project(pdir.path());
        let mut ui = ChannelMapUi::new(None);
        ui.start_load(&project);
        assert!(!ui.is_busy());
        assert!(ui.error().is_some());
    }
}
