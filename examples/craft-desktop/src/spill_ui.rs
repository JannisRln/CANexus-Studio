//! Machine-local settings and controls for the optional temporary disk
//! history of the Trace (REQ-LOG-006).
//!
//! The settings live in the per-user state directory (never in `canexus.toml`
//! or an ECU project) and default to Off. The cache directory is chosen
//! before Start and cannot change while capturing. The core removes the cache
//! when the spill handle is dropped, including at application exit.

use crate::capture::SpillRequest;
use canexus_core::trace_spill::{SpillStats, TraceSpill};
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
    /// Checks the settings. `Ok(None)` means Off; no directory is touched.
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
        if directory.is_file() {
            return Err("Disk history directory is a file".into());
        }
        if directory.join(PROJECT_FILE).exists() {
            return Err(format!(
                "Disk history directory contains {PROJECT_FILE}; choose a location outside ECU projects"
            ));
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
    quota_text: String,
    store: Option<PathBuf>,
    default_dir: Option<PathBuf>,
    message: Option<String>,
    confirm_clear: bool,
    clear_job: Option<mpsc::Receiver<ClearResult>>,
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
            settings,
            store,
            default_dir,
            message,
            confirm_clear: false,
            clear_job: None,
        }
    }

    /// Current settings.
    #[cfg(test)]
    pub(crate) fn settings(&self) -> &SpillSettings {
        &self.settings
    }

    /// Validated request for the next capture; `Ok(None)` when Off.
    pub(crate) fn capture_request(&self) -> Result<Option<SpillRequest>, String> {
        self.settings.validate(self.default_dir.as_deref())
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

    fn persist(&mut self) {
        if self.capture_request().is_err() {
            return;
        }
        if let Some(path) = &self.store {
            if let Err(error) = self.settings.save(path) {
                self.message = Some(format!("Cannot save disk history settings: {error}"));
            }
        }
    }

    /// Draws the setup row. Returns true when a cache clear just finished,
    /// so cached spilled pages must be dropped.
    pub(crate) fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        capturing: bool,
        spill: Option<&Arc<TraceSpill>>,
    ) -> bool {
        let cleared = self.poll_clear();
        ui.horizontal_wrapped(|ui| {
            let mut commit = false;
            let toggle = ui
                .add_enabled(
                    !capturing,
                    egui::Checkbox::new(&mut self.settings.enabled, "Temporary disk history"),
                )
                .on_hover_text(
                    "Keeps events older than the RAM window in a disposable cache so the \
                     Trace can page back. Independent of file logging; deleted on exit.",
                );
            commit |= toggle.changed();
            let hint = self
                .default_dir
                .as_deref()
                .map_or_else(|| "cache directory".to_owned(), |d| d.display().to_string());
            let directory = ui.add_enabled(
                !capturing,
                egui::TextEdit::singleline(&mut self.settings.directory)
                    .desired_width(220.0)
                    .hint_text(hint),
            );
            commit |= directory.lost_focus();
            ui.label("Quota MiB");
            let quota = ui.add_enabled(
                !capturing,
                egui::TextEdit::singleline(&mut self.quota_text).desired_width(70.0),
            );
            if quota.changed() {
                self.settings.quota_mib = self.quota_text.trim().parse().unwrap_or(0);
            }
            commit |= quota.lost_focus();
            if commit {
                self.persist();
            }
            if self.settings.enabled {
                if let Err(error) = self.capture_request() {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
            }
            self.clear_controls(ui, capturing, spill);
            if let Some(message) = &self.message {
                ui.label(message);
            }
        });
        if self.clear_job.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        cleared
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
            if ui.button("Confirm clear").clicked() {
                self.confirm_clear = false;
                if let Some(spill) = spill {
                    if let Err(error) = self.begin_clear(capturing, spill) {
                        self.message = Some(error.into());
                    }
                }
            }
            if ui.button("Cancel").clicked() {
                self.confirm_clear = false;
            }
            return;
        }
        self.confirm_clear = false;
        let response = ui.add_enabled(reason.is_none(), egui::Button::new("Clear cache…"));
        if let Some(reason) = reason {
            response.on_disabled_hover_text(reason);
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
        let file = dir.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert!(on(file.to_str().unwrap(), 64).validate(None).is_err());
        fs::write(dir.path().join(PROJECT_FILE), b"").unwrap();
        assert!(on(path, 64).validate(None).is_err());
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
