//! Machine-local settings and controls for the optional temporary disk
//! history of the Trace (REQ-LOG-006).
//!
//! The settings live in the per-user state directory (never in `canexus.toml`
//! or an ECU project) and default to Off. The cache directory is chosen
//! before Start and cannot change while capturing. The core removes the cache
//! when the spill handle is dropped, including at application exit.

use crate::capture::SpillRequest;
use canexus_core::trace_spill::{SpillStats, TraceSpill};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use canexus_studio::toolbar_icons::ToolbarIcon;
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

/// Smallest accepted quota.
pub(crate) const MIN_QUOTA_MIB: u64 = 16;
/// Largest accepted quota (1 TiB).
pub(crate) const MAX_QUOTA_MIB: u64 = 1_048_576;
/// Quota offered by default.
pub(crate) const DEFAULT_QUOTA_MIB: u64 = 1024;
const STORE_FILE: &str = "trace-spill.json";
const CACHE_SUBDIR: &str = "trace-cache";
const PROJECT_FILE: &str = "canexus.toml";
const MAX_STORE_BYTES: u64 = 64 * 1024;
const CLEAR_WAIT: Duration = Duration::from_secs(10);
const MIB: f64 = 1024.0 * 1024.0;

/// Persisted machine-local choice.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SpillSettings {
    /// Whether Start creates a temporary disk history.
    pub(crate) enabled: bool,
    /// Cache directory; empty selects the per-user default.
    pub(crate) directory: String,
    /// Quota in MiB.
    pub(crate) quota_mib: u64,
}

impl Default for SpillSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            directory: String::new(),
            quota_mib: DEFAULT_QUOTA_MIB,
        }
    }
}

/// Per-user default cache directory, a subfolder of the state directory.
pub(crate) fn default_cache_dir() -> Option<PathBuf> {
    Some(crate::workspace_layout::state_dir()?.join(CACHE_SUBDIR))
}

fn default_store_path() -> Option<PathBuf> {
    Some(crate::workspace_layout::state_dir()?.join(STORE_FILE))
}

impl SpillSettings {
    /// Checks the settings without touching the file system, so it is safe
    /// per frame. `Ok(None)` means Off. Directory properties are checked by
    /// [`check_directory`] on a worker.
    pub(crate) fn validate(
        &self,
        default_dir: Option<&Path>,
    ) -> Result<Option<SpillRequest>, String> {
        if !self.enabled {
            return Ok(None);
        }
        if !(MIN_QUOTA_MIB..=MAX_QUOTA_MIB).contains(&self.quota_mib) {
            return Err(format!(
                "Disk history quota must be {MIN_QUOTA_MIB}–{MAX_QUOTA_MIB} MiB"
            ));
        }
        let text = self.directory.trim();
        let directory = if text.is_empty() {
            default_dir
                .map(Path::to_path_buf)
                .ok_or("No per-user state directory; choose a cache directory")?
        } else {
            PathBuf::from(text)
        };
        if !directory.is_absolute() {
            return Err("Disk history directory must be an absolute path".into());
        }
        Ok(Some(SpillRequest {
            directory,
            quota_bytes: self.quota_mib * 1024 * 1024,
        }))
    }

    /// Loads a bounded settings file; `Ok(None)` when it does not exist.
    pub(crate) fn load(path: &Path) -> io::Result<Option<Self>> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        io::Read::read_to_string(&mut io::Read::take(file, MAX_STORE_BYTES + 1), &mut text)?;
        if text.len() as u64 > MAX_STORE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "disk history settings too large",
            ));
        }
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Writes the settings through a temporary file and a rename.
    pub(crate) fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("json.tmp");
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        fs::write(&temporary, text)?;
        fs::rename(&temporary, path)
    }
}

/// Longest ancestor chain searched for a project file.
const MAX_ANCESTORS: usize = 64;

/// The nearest ancestor (or `directory` itself) holding a `canexus.toml`,
/// searching at most [`MAX_ANCESTORS`] levels. Touches the file system; call
/// off the UI thread. Shared with the Trace export destination check.
pub(crate) fn enclosing_project(directory: &Path) -> Option<&Path> {
    directory
        .ancestors()
        .take(MAX_ANCESTORS)
        .find(|ancestor| ancestor.join(PROJECT_FILE).exists())
}

/// File-system checks of a cache directory; call off the UI thread.
///
/// Refuses a file, a directory that is or lies inside an ECU project (a
/// `canexus.toml` in it or in any of up to 64 ancestors), and one that equals,
/// lies inside or contains the recording base directory.
pub(crate) fn check_directory(
    directory: &Path,
    recording_base: Option<&Path>,
) -> Result<(), String> {
    if directory.is_file() {
        return Err("Disk history directory is a file".into());
    }
    if let Some(ancestor) = enclosing_project(directory) {
        return Err(format!(
            "Disk history directory is inside an ECU project ({PROJECT_FILE} in {}); choose another location",
            ancestor.display()
        ));
    }
    if let Some(base) = recording_base.filter(|base| base.is_absolute()) {
        let (cache, base) = (
            resolve_existing_prefix(directory),
            resolve_existing_prefix(base),
        );
        if cache.starts_with(&base) || base.starts_with(&cache) {
            return Err("Disk history directory must not overlap the recording directory".into());
        }
    }
    Ok(())
}

/// Canonicalizes the deepest existing ancestor of `path` and re-appends the
/// missing tail, so existing and not-yet-created paths compare in the same
/// form (on Windows, `canonicalize` yields `\\?\` long paths).
pub(crate) fn resolve_existing_prefix(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut current = path;
    loop {
        if let Ok(resolved) = fs::canonicalize(current) {
            return tail.iter().rev().fold(resolved, |acc, part| acc.join(part));
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                current = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Health line of the spill; counters are cumulative since capture start.
pub(crate) fn health_text(stats: &SpillStats) -> String {
    let mut text = format!(
        "Disk history {:.1}/{:.0} MiB · {} segments · dropped {} · pressure-released {} · quota-evicted {}",
        stats.bytes as f64 / MIB,
        stats.quota_bytes as f64 / MIB,
        stats.segments,
        stats.dropped_events + stats.failed_events,
        stats.pressure_released_events,
        stats.quota_evicted_events,
    );
    if stats.write_errors > 0 || stats.delete_errors > 0 {
        text.push_str(&format!(
            " · {} write / {} delete errors",
            stats.write_errors, stats.delete_errors
        ));
    }
    if stats.stop_timed_out {
        text.push_str(" · stop timed out");
    }
    text
}

type ClearResult = Result<(), String>;

/// Controls for the Measurement setup row.
pub(crate) struct SpillUi {
    settings: SpillSettings,
    picker: crate::file_picker::FilePicker,
    quota_text: String,
    store: Option<PathBuf>,
    default_dir: Option<PathBuf>,
    message: Option<String>,
    confirm_clear: bool,
    clear_job: Option<mpsc::Receiver<ClearResult>>,
    check: Option<DirCheck>,
    save_job: Option<mpsc::Receiver<io::Result<()>>>,
    save_queued: Option<SpillSettings>,
    edits_pending: bool,
}

/// Directory check result for one (directory, recording base) pair.
struct DirCheck {
    key: (PathBuf, String),
    state: CheckState,
}

enum CheckState {
    Pending(mpsc::Receiver<Result<(), String>>),
    Done(Result<(), String>),
}

impl SpillUi {
    /// Loads the saved settings from the per-user state directory.
    pub(crate) fn new() -> Self {
        Self::with_store(default_store_path(), default_cache_dir())
    }

    /// Uses explicit locations, for tests.
    pub(crate) fn with_store(store: Option<PathBuf>, default_dir: Option<PathBuf>) -> Self {
        let mut message = None;
        let settings = match store.as_deref().map(SpillSettings::load) {
            Some(Ok(Some(settings))) => settings,
            Some(Err(error)) => {
                message = Some(format!(
                    "Ignoring unreadable disk history settings: {error}"
                ));
                SpillSettings::default()
            }
            _ => SpillSettings::default(),
        };
        Self {
            quota_text: settings.quota_mib.to_string(),
            picker: Default::default(),
            settings,
            store,
            default_dir,
            message,
            confirm_clear: false,
            clear_job: None,
            check: None,
            save_job: None,
            save_queued: None,
            edits_pending: false,
        }
    }

    /// Current settings.
    #[cfg(test)]
    pub(crate) fn settings(&self) -> &SpillSettings {
        &self.settings
    }

    /// Validated request for the next capture; `Ok(None)` when Off. With On,
    /// the worker check of the current directory text must have passed.
    pub(crate) fn capture_request(
        &self,
        recording_base: &str,
    ) -> Result<Option<SpillRequest>, String> {
        let Some(request) = self.settings.validate(self.default_dir.as_deref())? else {
            return Ok(None);
        };
        match &self.check {
            Some(check) if check.key == (request.directory.clone(), recording_base.to_owned()) => {
                match &check.state {
                    CheckState::Done(Ok(())) => Ok(Some(request)),
                    CheckState::Done(Err(error)) => Err(error.clone()),
                    CheckState::Pending(_) => Err("Checking disk history directory…".into()),
                }
            }
            _ => Err("Checking disk history directory…".into()),
        }
    }

    /// Why Start must stay disabled for the disk history, if it must.
    pub(crate) fn start_blocker(&self, recording_base: &str) -> Option<&'static str> {
        match self.capture_request(recording_base) {
            Ok(_) => None,
            Err(_) if self.check_pending(recording_base) => {
                Some("Checking disk history directory.")
            }
            Err(_) => Some("Disk history settings are invalid."),
        }
    }

    fn check_pending(&self, recording_base: &str) -> bool {
        let Ok(Some(request)) = self.settings.validate(self.default_dir.as_deref()) else {
            return false;
        };
        let key = (request.directory, recording_base.to_owned());
        self.check
            .as_ref()
            .is_none_or(|check| check.key != key || matches!(check.state, CheckState::Pending(_)))
    }

    fn has_background_work(&self) -> bool {
        self.clear_job.is_some()
            || self.save_job.is_some()
            || self.save_queued.is_some()
            || self
                .check
                .as_ref()
                .is_some_and(|check| matches!(check.state, CheckState::Pending(_)))
    }

    /// Starts or polls the worker check for the current directory text.
    fn pump_check(&mut self, recording_base: &str) {
        if let Some(check) = &mut self.check {
            if let CheckState::Pending(receiver) = &check.state {
                match receiver.try_recv() {
                    Ok(result) => check.state = CheckState::Done(result),
                    // Do not spawn another filesystem check while this one
                    // is still in flight, even if the user edits its path.
                    Err(mpsc::TryRecvError::Empty) => return,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        check.state = CheckState::Done(Err("Directory check failed".into()));
                    }
                }
            }
        }
        let Ok(Some(request)) = self.settings.validate(self.default_dir.as_deref()) else {
            return;
        };
        let key = (request.directory, recording_base.to_owned());
        if self.check.as_ref().is_some_and(|check| check.key == key) {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let (directory, base) = key.clone();
        let spawned = thread::Builder::new()
            .name("trace-spill-check".into())
            .spawn(move || {
                let base = (!base.trim().is_empty()).then(|| PathBuf::from(base.trim()));
                let _ = sender.send(check_directory(&directory, base.as_deref()));
            });
        let state = match spawned {
            Ok(_) => CheckState::Pending(receiver),
            Err(error) => CheckState::Done(Err(format!("Cannot check directory: {error}"))),
        };
        self.check = Some(DirCheck { key, state });
    }

    /// Starts clearing `spill`'s cache on a worker thread. Refused while capturing.
    pub(crate) fn begin_clear(
        &mut self,
        capturing: bool,
        spill: &Arc<TraceSpill>,
    ) -> Result<(), &'static str> {
        if capturing {
            return Err("Stop the capture before clearing the cache");
        }
        if self.clear_job.is_some() {
            return Err("Cache clear already running");
        }
        let (sender, receiver) = mpsc::channel();
        let spill = Arc::clone(spill);
        thread::Builder::new()
            .name("trace-spill-clear".into())
            .spawn(move || {
                let _ = sender.send(spill.clear(CLEAR_WAIT).map_err(|e| format!("{e:?}")));
            })
            .map_err(|_| "Cannot start cache clear")?;
        self.clear_job = Some(receiver);
        Ok(())
    }

    fn poll_clear(&mut self) -> bool {
        let Some(job) = &self.clear_job else {
            return false;
        };
        match job.try_recv() {
            Ok(result) => {
                self.clear_job = None;
                self.message = Some(match result {
                    Ok(()) => "Disk history cache cleared".into(),
                    Err(error) => format!("Cannot clear disk history cache: {error}"),
                });
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.clear_job = None;
                self.message = Some("Cache clear ended unexpectedly".into());
                false
            }
        }
    }

    /// Queues a settings write; the file I/O runs on a worker thread.
    fn persist(&mut self) {
        if self.settings.validate(self.default_dir.as_deref()).is_ok() {
            self.save_queued = Some(self.settings.clone());
        }
    }

    fn pump_save(&mut self) {
        if let Some(job) = &self.save_job {
            match job.try_recv() {
                Ok(result) => {
                    self.save_job = None;
                    if let Err(error) = result {
                        self.message = Some(format!("Cannot save disk history settings: {error}"));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => self.save_job = None,
            }
        }
        let (Some(path), Some(settings)) = (self.store.clone(), self.save_queued.take()) else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        if thread::Builder::new()
            .name("trace-spill-save".into())
            .spawn(move || {
                let _ = sender.send(settings.save(&path));
            })
            .is_ok()
        {
            self.save_job = Some(receiver);
        }
    }

    /// Finish an editor change even when its setup tab is hidden.
    pub(crate) fn finish_edit(&mut self) {
        if self.edits_pending && self.settings.validate(self.default_dir.as_deref()).is_ok() {
            self.persist();
            self.edits_pending = false;
        }
    }

    /// Poll all disk-history workers irrespective of editor visibility.
    /// Returns true when the spilled-page cache must be invalidated.
    pub(crate) fn tick(&mut self, ctx: &egui::Context, recording_base: &str) -> bool {
        let cleared = self.poll_clear();
        self.pump_check(recording_base);
        self.pump_save();
        if self.has_background_work() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        cleared
    }

    /// Persistent history state and errors.
    pub(crate) fn status(&self, ui: &mut egui::Ui, recording_base: &str) {
        if self.settings.enabled {
            ui.label("Disk history on");
            if let Err(error) = self.capture_request(recording_base) {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        }
        if let Some(message) = &self.message {
            ui.label(message);
        }
    }

    /// Render only the selected editor; worker polling stays in tick.
    pub(crate) fn setup(
        &mut self,
        ui: &mut egui::Ui,
        capturing: bool,
        spill: Option<&Arc<TraceSpill>>,
    ) {
        if capturing {
            ds::note(ui, "Settings are locked while measuring.");
        }
        let mut commit = false;
        ds::section(ui, None, ToolbarIcon::Table, "Trace cache", None, |ui| {
            let toggle = ui
                .add_enabled(
                    !capturing,
                    egui::Checkbox::new(&mut self.settings.enabled, "Temporary disk history"),
                )
                .on_hover_text("Independent of file logging.");
            self.edits_pending |= toggle.changed();
            commit |= toggle.changed();
            ui.weak(
                "Keeps events older than the RAM window so the Trace can page back. Deleted on exit.",
            );
            ds::form_row(ui, "Cache directory", |ui, label| {
                let hint = self
                    .default_dir
                    .as_deref()
                    .map_or_else(|| "cache directory".to_owned(), |d| d.display().to_string());
                let width = ds::path_field_width(ui);
                let directory = ui
                    .add_enabled(
                        !capturing,
                        egui::TextEdit::singleline(&mut self.settings.directory)
                            .desired_width(width)
                            .hint_text(hint),
                    )
                    .labelled_by(label);
                self.edits_pending |= directory.changed();
                commit |= directory.lost_focus();
                if !capturing
                    && self.picker.browse(
                        ui,
                        &mut self.settings.directory,
                        "Choose disk history directory",
                        craft_dialogs::FileDialog::folder,
                    )
                {
                    self.edits_pending = true;
                    commit = true;
                }
            });
            ds::form_row(ui, "Quota (MiB)", |ui, label| {
                let quota = ui
                    .add_enabled(
                        !capturing,
                        egui::TextEdit::singleline(&mut self.quota_text).desired_width(70.0),
                    )
                    .labelled_by(label);
                if quota.changed() {
                    self.edits_pending = true;
                    self.settings.quota_mib = self.quota_text.trim().parse().unwrap_or(0);
                }
                commit |= quota.lost_focus();
                ui.weak(format!("{MIN_QUOTA_MIB}–{MAX_QUOTA_MIB}"));
            });
            if let Err(error) = self.settings.validate(self.default_dir.as_deref()) {
                ds::status(ui, StatusKind::Error, &error);
            }
        });
        if commit {
            self.finish_edit();
            ui.ctx().request_repaint();
        }
        ui.add_space(6.0);
        ds::section(ui, None, ToolbarIcon::Delete, "Stored events", None, |ui| {
            self.clear_controls(ui, capturing, spill);
            if let Some(message) = &self.message {
                ui.label(message);
            }
        });
    }

    /// Short state for the setup section list.
    pub(crate) fn summary(&self) -> String {
        if self.settings.enabled {
            format!("On · {} MiB", self.settings.quota_mib)
        } else {
            "Off".into()
        }
    }

    fn clear_controls(
        &mut self,
        ui: &mut egui::Ui,
        capturing: bool,
        spill: Option<&Arc<TraceSpill>>,
    ) {
        let reason = if capturing {
            Some("Stop the capture before clearing the cache.")
        } else if spill.is_none() {
            Some("No disk history from the last capture.")
        } else if self.clear_job.is_some() {
            Some("Cache clear is running.")
        } else {
            None
        };
        if self.confirm_clear && reason.is_none() {
            ui.label("Delete all spilled Trace history?");
            ui.horizontal_wrapped(|ui| {
                if ds::button(ui, ButtonKind::Destructive, "Confirm clear", true).clicked() {
                    self.confirm_clear = false;
                    if let Some(spill) = spill {
                        if let Err(error) = self.begin_clear(capturing, spill) {
                            self.message = Some(error.into());
                        }
                    }
                }
                if ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                    self.confirm_clear = false;
                }
            });
            return;
        }
        self.confirm_clear = false;
        let response = ds::button(ui, ButtonKind::Secondary, "Clear cache…", reason.is_none());
        if let Some(reason) = reason {
            // Say why the action is unavailable without requiring a hover.
            ui.weak(reason);
        } else if response.clicked() {
            self.confirm_clear = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(directory: &str, quota_mib: u64) -> SpillSettings {
        SpillSettings {
            enabled: true,
            directory: directory.into(),
            quota_mib,
        }
    }

    #[test]
    fn default_is_off_and_validates_without_touching_disk() {
        let settings = SpillSettings::default();
        assert!(!settings.enabled);
        assert_eq!(settings.validate(None), Ok(None));
    }

    #[test]
    fn validation_bounds_quota_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let request = on(path, 64).validate(None).unwrap().unwrap();
        assert_eq!(request.directory, dir.path());
        assert_eq!(request.quota_bytes, 64 * 1024 * 1024);
        assert!(on(path, MIN_QUOTA_MIB - 1).validate(None).is_err());
        assert!(on(path, MAX_QUOTA_MIB + 1).validate(None).is_err());
        assert!(on("relative/dir", 64).validate(None).is_err());
        assert!(on("", 64).validate(None).is_err());
        let default = dir.path().join("default");
        let request = on("  ", 64).validate(Some(&default)).unwrap().unwrap();
        assert_eq!(request.directory, default);
    }

    #[test]
    fn directory_check_refuses_files_projects_and_recording_overlap() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert!(check_directory(&file, None).is_err());
        let cache = root.path().join("cache");
        assert_eq!(check_directory(&cache, None), Ok(()));
        // A project file in the directory or in a distant ancestor refuses it.
        let project = root.path().join("ecu");
        let nested = project.join("a").join("b").join("cache");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(check_directory(&nested, None), Ok(()));
        fs::write(project.join(PROJECT_FILE), b"").unwrap();
        assert!(check_directory(&nested, None)
            .unwrap_err()
            .contains("ECU project"));
        assert!(check_directory(&project, None).is_err());
        // Recording base: equal, inside and containing are refused.
        let base = root.path().join("rec");
        assert!(check_directory(&base, Some(&base)).is_err());
        assert!(check_directory(&base.join("sub"), Some(&base)).is_err());
        assert!(check_directory(root.path(), Some(&base)).is_err());
        assert_eq!(check_directory(&cache, Some(&base)), Ok(()));
    }

    #[test]
    fn start_waits_for_the_worker_check_of_the_current_text() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let mut ui = SpillUi::with_store(None, None);
        assert!(ui.capture_request("").unwrap().is_none());
        assert!(ui.start_blocker("").is_none());
        ui.settings.enabled = true;
        ui.settings.directory = cache.display().to_string();
        assert!(ui.start_blocker("").is_some());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            ui.pump_check("");
            if ui.start_blocker("").is_none() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ui.capture_request("").unwrap().is_some());
        // Editing the text invalidates the result until the new check passes.
        ui.settings.directory = root.path().join("other").display().to_string();
        assert!(ui.capture_request("").is_err());
        // A failing check keeps Start blocked with the reason.
        fs::write(root.path().join(PROJECT_FILE), b"").unwrap();
        loop {
            ui.pump_check("");
            if let Err(error) = ui.capture_request("") {
                if !error.starts_with("Checking") {
                    assert!(error.contains("ECU project"));
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ui.start_blocker("").is_some());
    }

    #[test]
    fn directory_edit_does_not_spawn_parallel_checks_and_hidden_tick_finishes() {
        let root = tempfile::tempdir().unwrap();
        let old_path = root.path().join("old");
        let new_path = root.path().join("new");
        let mut ui = SpillUi::with_store(None, None);
        ui.settings = on(new_path.to_str().unwrap(), 64);
        let (sender, receiver) = mpsc::channel();
        ui.check = Some(DirCheck {
            key: (old_path.clone(), String::new()),
            state: CheckState::Pending(receiver),
        });
        let context = egui::Context::default();
        for _ in 0..10 {
            assert!(!ui.tick(&context, ""));
            assert_eq!(ui.check.as_ref().unwrap().key.0, old_path);
            assert!(ui.capture_request("").is_err());
        }
        sender.send(Ok(())).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            ui.tick(&context, "");
            if let Ok(Some(request)) = ui.capture_request("") {
                assert_eq!(request.directory, new_path);
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn invalid_hidden_history_settings_do_not_keep_an_idle_repaint_timer_alive() {
        let mut ui = SpillUi::with_store(None, None);
        ui.settings = on("relative/cache", 64);
        assert!(ui.start_blocker("").is_some());
        assert!(!ui.check_pending(""));
        ui.tick(&egui::Context::default(), "");
        assert!(!ui.has_background_work());
    }

    #[test]
    fn closing_editor_persists_pending_settings_without_rendering_it_again() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join(STORE_FILE);
        let mut ui = SpillUi::with_store(Some(store.clone()), None);
        ui.settings = on(root.path().join("cache").to_str().unwrap(), 64);
        ui.edits_pending = true;
        ui.finish_edit();
        let context = egui::Context::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !store.exists() {
            ui.tick(&context, "");
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            SpillSettings::load(&store).unwrap(),
            Some(ui.settings.clone())
        );
        assert!(!ui.edits_pending);
    }

    #[test]
    fn settings_are_saved_on_a_worker() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join(STORE_FILE);
        let mut ui = SpillUi::with_store(Some(store.clone()), None);
        ui.settings.enabled = true;
        ui.settings.directory = root.path().display().to_string();
        ui.persist();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !store.exists() {
            ui.pump_save();
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(SpillSettings::load(&store).unwrap().unwrap().enabled);
    }

    #[test]
    fn settings_persist_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("state").join(STORE_FILE);
        assert_eq!(SpillSettings::load(&store).unwrap(), None);
        let settings = on(dir.path().to_str().unwrap(), 128);
        settings.save(&store).unwrap();
        assert_eq!(SpillSettings::load(&store).unwrap(), Some(settings));
        let ui = SpillUi::with_store(Some(store.clone()), None);
        assert!(ui.settings().enabled);
        assert_eq!(ui.settings().quota_mib, 128);
        fs::write(&store, "{not json").unwrap();
        let ui = SpillUi::with_store(Some(store), None);
        assert!(!ui.settings().enabled);
        assert!(ui.message.is_some());
    }

    #[test]
    fn partial_files_fall_back_to_defaults_per_field() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join(STORE_FILE);
        fs::write(&store, r#"{"enabled": true}"#).unwrap();
        let loaded = SpillSettings::load(&store).unwrap().unwrap();
        assert!(loaded.enabled);
        assert_eq!(loaded.quota_mib, DEFAULT_QUOTA_MIB);
    }

    #[test]
    fn health_text_reports_bytes_segments_and_losses() {
        let dir = tempfile::tempdir().unwrap();
        let spill =
            TraceSpill::start(crate::spill_pages::fixture::config(dir.path(), 64 << 20)).unwrap();
        let mut stats = spill.stats();
        stats.bytes = 3 << 20;
        stats.quota_bytes = 64 << 20;
        stats.segments = 2;
        stats.dropped_events = 5;
        stats.pressure_released_events = 7;
        let text = health_text(&stats);
        assert!(text.contains("3.0/64 MiB"));
        assert!(text.contains("2 segments"));
        assert!(text.contains("dropped 5"));
        assert!(text.contains("pressure-released 7"));
    }

    #[test]
    fn clearing_is_refused_while_capturing_and_works_when_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (spill, _history) =
            crate::spill_pages::fixture::evicted_history(dir.path(), 40, 16 << 20);
        let mut ui = SpillUi::with_store(None, None);
        assert!(ui.begin_clear(true, &spill).is_err());
        assert!(ui.clear_job.is_none());
        assert!(spill.stats().segments > 0);
        ui.begin_clear(false, &spill).unwrap();
        assert!(ui.begin_clear(false, &spill).is_err());
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ui.poll_clear() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(spill.stats().segments, 0);
    }
}
