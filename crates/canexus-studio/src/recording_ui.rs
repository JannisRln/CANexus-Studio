//! Toolbar, status and replay controls for recording and offline replay.
//!
//! Kept out of `main.rs`: the app only forwards `egui` rows and swaps the
//! Trace snapshot source while an offline recording is open.

mod preferences;
mod recovery;

use std::{
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFormat,
    event::{ChannelId, EventDirection},
    ingest::BatchBudget,
    recording::replay::{ReplayState, Speed},
};
use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, ChromeKind, StatusKind},
    Spacing,
};
use canexus_studio::toolbar_icons::ToolbarIcon;
use eframe::egui;

use crate::{
    capture::{PageRequests, Snapshot},
    file_picker::{browse_button, FileFilter, FilePicker},
    offline_source::{range_error_text, OfflineSession, OpenError, OpenJob, Phase, PlayerStatus},
    recording_controller::{
        parse_recording_id, validate_output_path_syntax, DestinationRequest, DestinationStatus,
        RecordingController, RecordingFormat, RecordingPhaseView, RecordingTap, RecordingView,
    },
    signal_store::SignalFeed,
    trigger_host::LoggingOutcome,
};

/// Speed menu entries: label and milli-units (`None` is unbounded "Max").
/// Recording files and segment directories accepted by offline open.
const RECORDING_FILTER: FileFilter = FileFilter {
    extensions: &["pcapng", "asc", "blf", "mf4"],
};

const SPEEDS: [(&str, Option<u32>); 9] = [
    ("0.1x", Some(100)),
    ("0.25x", Some(250)),
    ("0.5x", Some(500)),
    ("1x", Some(1_000)),
    ("2x", Some(2_000)),
    ("10x", Some(10_000)),
    ("50x", Some(50_000)),
    ("100x", Some(100_000)),
    ("Max", None),
];

/// What the app must do after a UI tick.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewChange {
    /// An offline source was opened or closed: reset Trace paging state.
    SourceSwitched,
    /// The replay position jumped: Trace page anchors refer to a cleared window.
    Seeked,
}

type DestinationResult = Result<DestinationStatus, String>;

struct DestinationJob {
    request: DestinationRequest,
    receiver: mpsc::Receiver<DestinationResult>,
}

/// Single-flight, read-only destination check. Results are bound to the exact
/// output and disk-history paths that were checked.
#[derive(Default)]
struct DestinationProbe {
    job: Option<DestinationJob>,
    result: Option<(DestinationRequest, DestinationResult)>,
}

impl DestinationProbe {
    fn start(&mut self, request: DestinationRequest) {
        if self.job.is_some() {
            return;
        }
        self.result = None;
        let worker_request = request.clone();
        let (sender, receiver) = mpsc::channel();
        match std::thread::Builder::new()
            .name("recording-destination-check".into())
            .spawn(move || {
                let _ = sender.send(worker_request.check());
            }) {
            Ok(_) => self.job = Some(DestinationJob { request, receiver }),
            Err(error) => {
                self.result = Some((
                    request,
                    Err(format!("Cannot start destination check: {error}")),
                ));
            }
        }
    }

    fn poll(&mut self) {
        let Some(job) = &self.job else {
            return;
        };
        let outcome = match job.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Disconnected) => Err("Destination check worker stopped".into()),
            Err(mpsc::TryRecvError::Empty) => return,
        };
        let request = job.request.clone();
        self.job = None;
        self.result = Some((request, outcome));
    }

    fn status(&self, current: &DestinationRequest) -> (StatusKind, &str) {
        if let Some(job) = &self.job {
            return (
                StatusKind::Info,
                if job.request == *current {
                    "Checking destination…"
                } else {
                    "Checking previous destination…"
                },
            );
        }
        match &self.result {
            Some((request, result)) if request == current => match result {
                Ok(DestinationStatus::Exists) => (
                    StatusKind::Neutral,
                    "Directory exists; write access and free space are not verified.",
                ),
                Ok(DestinationStatus::NeedsCreation) => (
                    StatusKind::Warning,
                    "Directory does not exist; recording start will attempt creation.",
                ),
                Err(error) => (StatusKind::Error, error),
            },
            _ => (StatusKind::Neutral, "Destination not checked"),
        }
    }
}

/// Recording and offline replay state owned by the app.
pub struct RecordingUi {
    tap: Arc<RecordingTap>,
    controller: RecordingController,
    recovery: recovery::RecoveryUi,
    /// Unreadable saved settings must be shown once without a user action.
    settings_alert: bool,
    recovery_open: bool,
    preferences_store: Option<PathBuf>,
    preferences_job: Option<mpsc::Receiver<std::io::Result<()>>>,
    preferences_message: Option<String>,
    destination_probe: DestinationProbe,
    open_path: String,
    output_picker: crate::file_picker::FilePicker,
    /// Native file picker for the recording path field.
    file_picker: FilePicker,
    open_job: Option<OpenJob>,
    open_message: Option<(StatusKind, String)>,
    offline: Option<OfflineSession>,
    /// File identity of the open recording (bookmark key).
    identity: Option<crate::trace_bookmarks::RecordingKey>,
    seek_drag: Option<f64>,
    range_start_text: String,
    range_end_text: String,
    range_input_error: Option<String>,
    pending_loop: Option<bool>,
    signals: Option<SignalFeed>,
}

impl RecordingUi {
    /// Creates the UI state with a fresh tap.
    #[must_use]
    pub fn new() -> Self {
        let store = if cfg!(test) {
            None
        } else {
            crate::workspace_layout::state_dir().map(|directory| directory.join("recording.json"))
        };
        Self::with_store(store)
    }

    fn with_store(store: Option<PathBuf>) -> Self {
        let tap = RecordingTap::new();
        let mut controller = RecordingController::new(Arc::clone(&tap));
        let mut preferences_message = None;
        if let Some(path) = &store {
            match preferences::Preferences::load(path) {
                Ok(Some(saved)) => saved.apply(&mut controller),
                Ok(None) => {}
                Err(error) => {
                    preferences_message =
                        Some(format!("Recording settings could not be loaded: {error}"));
                }
            }
        }
        Self {
            controller,
            recovery: recovery::RecoveryUi::default(),
            settings_alert: preferences_message.is_some(),
            recovery_open: false,
            preferences_store: store,
            preferences_job: None,
            preferences_message,
            destination_probe: DestinationProbe::default(),
            tap,
            open_path: String::new(),
            output_picker: Default::default(),
            file_picker: FilePicker::default(),
            open_job: None,
            open_message: None,
            offline: None,
            identity: None,
            seek_drag: None,
            range_start_text: String::new(),
            range_end_text: String::new(),
            range_input_error: None,
            pending_loop: None,
            signals: None,
        }
    }

    /// Tap the capture worker feeds.
    #[must_use]
    pub fn tap(&self) -> Arc<RecordingTap> {
        Arc::clone(&self.tap)
    }

    /// Delivers replayed frames to the signal decoder.
    pub fn set_signal_feed(&mut self, feed: Option<SignalFeed>) {
        self.signals = feed;
    }

    /// True while an offline recording is the active source.
    #[must_use]
    pub fn is_offline_open(&self) -> bool {
        self.offline.is_some()
    }

    /// File identity of the open recording; `None` if it cannot be determined
    /// (for example a directory set), in which case bookmarks stay session-only.
    #[must_use]
    pub(crate) fn offline_identity(&self) -> Option<&crate::trace_bookmarks::RecordingKey> {
        self.identity.as_ref().filter(|_| self.offline.is_some())
    }

    /// Configures and returns the message timing of the open offline
    /// recording (DEV-032); `None` without a recording.
    pub(crate) fn offline_message_timing(
        &self,
        dbc: &[crate::dbc_library::DbcSlot],
        choice: crate::msg_timing::TimeoutChoice,
    ) -> Option<crate::msg_timing::TimingSnapshot> {
        let offline = self.offline.as_ref()?;
        offline.configure_message_timing(dbc, choice);
        Some(offline.message_timing())
    }

    /// Snapshot of the open offline recording; `None` selects the live Trace.
    #[must_use]
    pub fn offline_snapshot(&self) -> Option<Snapshot> {
        self.offline.as_ref().map(OfflineSession::snapshot)
    }

    /// Trigger link of the open offline recording, with evaluation switched
    /// to `enabled` (DEV-041 opt-in); `None` without a recording or while
    /// evaluation is off.
    pub(crate) fn offline_triggers(&self, enabled: bool) -> Option<crate::capture::TriggerLink> {
        let offline = self.offline.as_ref()?;
        offline.set_triggers_enabled(enabled);
        enabled.then(|| offline.trigger_link())
    }

    /// Page-request slot of the open offline recording.
    #[must_use]
    pub fn offline_pages(&self) -> Option<&Arc<std::sync::Mutex<PageRequests>>> {
        self.offline.as_ref().map(OfflineSession::pages)
    }

    /// True while an offline source is open or being indexed (repaint hint).
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.offline.is_some()
            || self.open_job.is_some()
            || self.controller.is_busy()
            || self.recovery.is_active()
            || self.preferences_job.is_some()
            || self.destination_probe.job.is_some()
    }

    /// Polls background work. Call once per UI frame.
    ///
    /// `capture_alive` is true until the capture thread has exited, including
    /// its final drain; the recorder is finalized only after that, so the last
    /// delivered batches are never lost.
    pub fn tick(&mut self, capture_alive: bool) -> Option<ViewChange> {
        if !capture_alive && (self.controller.is_recording() || self.controller.is_starting()) {
            self.controller.stop();
        }
        self.controller.poll();
        self.recovery.poll();
        self.poll_preferences();
        self.destination_probe.poll();
        let mut change = None;
        let finished = self
            .open_job
            .as_ref()
            .and_then(|job| job.take_result().map(|result| (result, job.identity())));
        match finished {
            Some((Ok(opened), identity)) => {
                self.open_job = None;
                match OfflineSession::start_with_signals(opened, self.signals.clone()) {
                    Ok(session) => {
                        self.offline = Some(session);
                        self.identity = identity;
                        self.open_message = None;
                        self.reset_replay_inputs();
                        change = Some(ViewChange::SourceSwitched);
                    }
                    Err(error) => self.open_message = Some((StatusKind::Error, error)),
                }
            }
            Some((Err(OpenError::Cancelled), _)) => {
                self.open_job = None;
                self.open_message = Some((StatusKind::Warning, "Opening cancelled".into()));
            }
            Some((Err(error), _)) => {
                self.open_job = None;
                self.open_message = Some((StatusKind::Error, error.to_string()));
            }
            None => {}
        }
        change
    }

    /// Applies a trigger-forwarded StartLogging on this UI frame. Never
    /// blocks (the recorder starts on its own thread). Ignored with a reason
    /// when a recording is active or finalizing, or no directory is set.
    /// The trigger's source-clock time selects the configured bounded history.
    pub fn trigger_start(
        &mut self,
        capture_running: bool,
        recorder_budget: Option<BatchBudget>,
        fired_at: Duration,
    ) -> LoggingOutcome {
        if self.controller.is_busy() {
            return LoggingOutcome::AlreadyRecording;
        }
        if self.controller.directory_text.trim().is_empty() {
            return LoggingOutcome::NoDirectory;
        }
        if self.controller.selected_filter().is_err() {
            return LoggingOutcome::Unavailable;
        }
        match recorder_budget {
            Some(budget) if capture_running => {
                self.controller.start_triggered(budget, fired_at);
                LoggingOutcome::StartRequested
            }
            _ => LoggingOutcome::Unavailable,
        }
    }

    /// Applies a trigger-forwarded StopLogging; ignored unless recording or
    /// starting. A stop while the recorder is still starting is deferred and
    /// applied as soon as it is up, so the recording does not run on.
    pub fn trigger_stop(&mut self) -> LoggingOutcome {
        if self.controller.is_recording() || self.controller.is_starting() {
            self.controller.stop();
            LoggingOutcome::StopRequested
        } else {
            LoggingOutcome::NotRecording
        }
    }

    /// Recording base directory text as typed.
    pub(crate) fn directory(&self) -> &str {
        &self.controller.directory_text
    }

    /// Output directory text, for tests.
    #[cfg(test)]
    pub(crate) fn set_directory(&mut self, text: &str) {
        self.controller.directory_text = text.to_owned();
    }

    /// Recorder state, for tests.
    #[cfg(test)]
    pub(crate) fn is_recording(&self) -> bool {
        self.controller.is_recording()
    }

    /// Immediate recording controls stay available regardless of setup visibility.
    pub fn capture_controls(
        &mut self,
        ui: &mut egui::Ui,
        capture_running: bool,
        recorder_budget: Option<BatchBudget>,
    ) {
        if self.controller.is_recording() || self.controller.is_starting() {
            if components::button(ui, ButtonKind::Destructive, "Stop recording", true).clicked() {
                self.controller.stop();
            }
        } else {
            let reason = if self.controller.is_busy() {
                Some("Recording is finalizing.")
            } else if !capture_running {
                Some("Start a capture to record it.")
            } else if validate_output_path_syntax(Path::new(self.directory().trim())).is_err() {
                Some("Choose an absolute output directory without parent traversal.")
            } else if self.controller.selected_filter().is_err() {
                Some("Correct the recording filter before starting.")
            } else if recorder_budget.is_none() {
                Some("Managed RAM profile unavailable.")
            } else {
                None
            };
            let response =
                components::button(ui, ButtonKind::Secondary, "Record…", reason.is_none());
            if let Some(reason) = reason {
                response.on_disabled_hover_text(reason);
            } else if response.clicked() {
                if let Some(budget) = recorder_budget {
                    self.controller.start(budget);
                }
            }
        }
    }

    /// Edit the next recording and select an offline recording to open.
    pub fn setup(&mut self, ui: &mut egui::Ui) {
        design_system::native_scope(ui, |ui| self.setup_contents(ui));
    }

    /// True once when saved settings could not be read; the host shows the setup.
    pub(crate) fn take_settings_alert(&mut self) -> bool {
        std::mem::take(&mut self.settings_alert)
    }

    /// Name of the selected recording format.
    pub(crate) fn format_label(&self) -> &'static str {
        match self.controller.format {
            RecordingFormat::Pcapng => "PCAPNG",
            RecordingFormat::Mdf4 => "MDF4",
        }
    }

    fn setup_contents(&mut self, ui: &mut egui::Ui) {
        let gap = Spacing::GutterMd.points();
        let busy = self.controller.is_busy();
        if busy {
            components::note(ui, "Settings are locked while recording.");
        }
        ui.add_enabled_ui(!busy, |ui| {
            self.destination_section(ui);
            ui.add_space(gap);
            self.format_section(ui);
            ui.add_space(gap);
            self.filter_section(ui);
        });
        ui.horizontal_wrapped(|ui| {
            let enabled =
                !busy && self.preferences_store.is_some() && self.preferences_job.is_none();
            if components::button(ui, ButtonKind::Primary, "Save recording settings", enabled)
                .on_hover_text("Keep these settings for later sessions of this user")
                .clicked()
            {
                self.save_preferences();
            }
            if let Some(message) = &self.preferences_message {
                ui.label(message);
            }
        });
        ui.add_space(gap);
        self.open_section(ui);
    }

    fn destination_section(&mut self, ui: &mut egui::Ui) {
        components::section(ui, None, ToolbarIcon::Save, "Destination", None, |ui| {
            let error = validate_output_path_syntax(Path::new(self.directory().trim())).err();
            components::form_row(ui, "Record to", |ui, label| {
                let width = components::path_field_width(ui);
                ui.scope(|ui| {
                    if error.is_some() {
                        components::mark_invalid(ui);
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.controller.directory_text)
                            .desired_width(width)
                            .hint_text("output directory"),
                    )
                    .labelled_by(label)
                    .on_hover_text(
                        "A new recording-* subdirectory is created here for each run. \
                         The default is the OS temp directory; choose a location outside project repositories.",
                    );
                });
                self.output_picker.browse(
                    ui,
                    &mut self.controller.directory_text,
                    "Choose recording output directory",
                    craft_dialogs::FileDialog::folder,
                );
            });
            if let Some(error) = &error {
                components::status(ui, StatusKind::Error, error);
                return;
            }
            let request = self.controller.destination_request();
            ui.horizontal_wrapped(|ui| {
                if components::button(
                    ui,
                    ButtonKind::Secondary,
                    "Check destination",
                    self.destination_probe.job.is_none(),
                )
                .clicked()
                {
                    self.destination_probe.start(request.clone());
                }
                let (kind, message) = self.destination_probe.status(&request);
                components::status(ui, kind, message);
            });
        });
    }

    fn format_section(&mut self, ui: &mut egui::Ui) {
        components::section(
            ui,
            None,
            ToolbarIcon::Record,
            "Format and splitting",
            None,
            |ui| {
                components::form_row(ui, "Recording format", |ui, _| {
                    let format = &mut self.controller.format;
                    components::radio(ui, format, RecordingFormat::Pcapng, "PCAPNG");
                    components::radio(ui, format, RecordingFormat::Mdf4, "MDF4").on_hover_text(
                    "Relative replay time; original source and clock metadata are preserved in a companion.",
                );
                });
                let mut policy = self.controller.rollover();
                let mut size = policy.max_bytes.unwrap_or(0) / 1_048_576;
                let mut age = policy.max_duration.unwrap_or_default().as_secs();
                let size_changed = components::form_row(ui, "Split by size", |ui, label| {
                    ui.add(off_at_zero(
                        egui::DragValue::new(&mut size).range(0..=1_048_576),
                        " MiB",
                    ))
                    .labelled_by(label)
                    .changed()
                });
                let age_changed = components::form_row(ui, "Split by time", |ui, label| {
                    ui.add(off_at_zero(
                        egui::DragValue::new(&mut age).range(0..=604_800),
                        " s",
                    ))
                    .labelled_by(label)
                    .changed()
                });
                if size_changed {
                    policy.max_bytes = (size != 0).then_some(size * 1_048_576);
                }
                if age_changed {
                    policy.max_duration = (age != 0).then_some(Duration::from_secs(age));
                }
                if size_changed || age_changed {
                    self.controller.set_rollover(policy);
                }
                let mut seconds = self.controller.pretrigger_seconds();
                let changed =
                    components::form_row(ui, "Pre-trigger", |ui, label| {
                        ui.add(off_at_zero(egui::DragValue::new(&mut seconds).range(0..=60), " s"))
                    .labelled_by(label)
                    .on_hover_text(
                        "Bounded RAM history: up to 512 capture batches; truncation is reported.",
                    )
                    .changed()
                    });
                if changed {
                    self.controller.set_pretrigger_seconds(seconds);
                }
            },
        );
    }

    fn filter_section(&mut self, ui: &mut egui::Ui) {
        components::section(
            ui,
            None,
            ToolbarIcon::Filter,
            "Recording filter",
            None,
            |ui| {
                ui.weak("Limits what is recorded. Independent of the Trace filter.");
                let channels = self.controller.channels();
                let filter = &mut self.controller.filter;
                components::form_row(ui, "Channel", |ui, label| {
                    egui::ComboBox::from_id_salt("recording-filter-channel")
                        .selected_text(filter.channel.map_or_else(
                            || "All channels".to_owned(),
                            |channel| format!("Channel {}", channel.get() + 1),
                        ))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut filter.channel, None, "All channels");
                            for channel in channels {
                                ui.selectable_value(
                                    &mut filter.channel,
                                    Some(ChannelId::new(channel)),
                                    format!("Channel {}", channel + 1),
                                );
                            }
                        })
                        .response
                        .labelled_by(label);
                });
                components::form_row(ui, "Frames", |ui, _| {
                    components::radio(ui, &mut filter.format, None, "All CAN");
                    components::radio(ui, &mut filter.format, Some(CanFormat::Classic), "Classic");
                    components::radio(ui, &mut filter.format, Some(CanFormat::Fd), "FD");
                });
                components::form_row(ui, "Direction", |ui, _| {
                    components::radio(ui, &mut filter.direction, None, "RX + TX");
                    components::radio(ui, &mut filter.direction, Some(EventDirection::Rx), "RX");
                    components::radio(ui, &mut filter.direction, Some(EventDirection::Tx), "TX");
                });
                let invalid =
                    parse_recording_id(&self.controller.filter_id, self.controller.extended_id)
                        .is_err();
                components::form_row(ui, "CAN ID", |ui, label| {
                    ui.scope(|ui| {
                        if invalid {
                            components::mark_invalid(ui);
                        }
                        ui.add(
                            egui::TextEdit::singleline(&mut self.controller.filter_id)
                                .desired_width(110.0)
                                .hint_text("Any ID (hex)"),
                        )
                        .labelled_by(label);
                    });
                    components::checkbox(ui, &mut self.controller.extended_id, "Extended ID");
                });
                if let Err(error) = self.controller.selected_filter() {
                    components::status(ui, StatusKind::Error, &error);
                }
            },
        );
    }

    fn open_section(&mut self, ui: &mut egui::Ui) {
        components::section(
            ui,
            None,
            ToolbarIcon::Import,
            "Open an existing recording",
            None,
            |ui| {
                ui.weak("Offline replay is passive; it never transmits to hardware.");
                components::form_row(ui, "Recording path", |ui, label| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.open_path)
                            .desired_width(ui.available_width().clamp(120.0, 536.0))
                            .hint_text("segment directory, .pcapng, .asc, .blf or .mf4"),
                    )
                    .labelled_by(label);
                });
                ui.horizontal_wrapped(|ui| {
                    // Opening another recording cancels a running open or import.
                    if components::button(
                        ui,
                        ButtonKind::Primary,
                        "Open recording…",
                        !self.open_path.trim().is_empty(),
                    )
                    .clicked()
                    {
                        self.begin_open();
                    }
                    if browse_button(ui, "Browse recordings…") {
                        self.file_picker.open(
                            ui,
                            "Choose a recording file",
                            RECORDING_FILTER,
                            &self.open_path,
                            None,
                        );
                    }
                    if components::button(ui, ButtonKind::Secondary, "Browse folder…", true)
                        .clicked()
                    {
                        self.file_picker
                            .folder(ui, "Choose a segment folder", &self.open_path);
                    }
                    if let Some(last) = last_completed_recording(&self.controller.view()) {
                        let response =
                            components::button(ui, ButtonKind::Secondary, "Last recording", true)
                                .on_hover_text(format!("Use {}", last.display()));
                        if response.clicked() {
                            self.open_path =
                                crate::project_start::display_path(&last.display().to_string());
                        }
                    }
                    if components::button(ui, ButtonKind::Quiet, "Recover recording", true)
                        .on_hover_text("Copy the readable part of an unfinished recording")
                        .clicked()
                    {
                        self.recovery_open = true;
                    }
                });
                if let Some(path) = self.file_picker.ui(ui) {
                    self.open_path =
                        crate::project_start::display_path(&path.display().to_string());
                }
            },
        );
    }

    /// Opening progress and cancellation remain available when setup is closed.
    pub fn open_status(&mut self, ui: &mut egui::Ui) {
        if self.open_job.is_none() && self.open_message.is_none() {
            return;
        }
        design_system::native_scope(ui, |ui| self.open_status_contents(ui));
    }

    fn open_status_contents(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if let Some(job) = &self.open_job {
                let (done, total) = job.progress();
                if total == 0 {
                    components::status(
                        ui,
                        StatusKind::Info,
                        &format!("{}: total size unavailable", phase_text(job.phase())),
                    );
                } else {
                    let percent = done as f32 / total as f32;
                    ui.add(
                        egui::ProgressBar::new(percent.clamp(0.0, 1.0))
                            .desired_width(120.0)
                            .text(format!(
                                "{} {:.1}/{:.1} MiB",
                                phase_text(job.phase()),
                                done as f64 / 1_048_576.0,
                                total as f64 / 1_048_576.0
                            )),
                    );
                }
                if components::button(ui, ButtonKind::Secondary, "Cancel", true).clicked() {
                    job.cancel();
                }
            }
            if let Some((kind, message)) = &self.open_message {
                components::status(ui, *kind, message);
            }
        });
    }

    /// Draw subsidiary dialogs even after leaving the setup window.
    pub fn dialogs(&mut self, ctx: &egui::Context) {
        let mut recovery_open = self.recovery_open;
        egui::Window::new("Recover recording")
            .open(&mut recovery_open)
            .default_width(460.0)
            .show(ctx, |ui| {
                design_system::native_scope(ui, |ui| {
                    self.recovery.show(ui, self.controller.is_busy());
                });
            });
        self.recovery_open = recovery_open;
    }

    fn save_preferences(&mut self) {
        let Some(path) = self.preferences_store.clone() else {
            return;
        };
        let settings = preferences::Preferences::from_controller(&self.controller);
        let (sender, receiver) = mpsc::channel();
        match std::thread::Builder::new()
            .name("recording-preferences".into())
            .spawn(move || {
                let _ = sender.send(settings.save(&path));
            }) {
            Ok(_) => {
                self.preferences_job = Some(receiver);
                self.preferences_message = Some("Saving recording settings…".into());
            }
            Err(error) => {
                self.preferences_message = Some(format!("Cannot save recording settings: {error}"));
            }
        }
    }

    fn poll_preferences(&mut self) {
        let Some(job) = &self.preferences_job else {
            return;
        };
        self.preferences_message = Some(match job.try_recv() {
            Ok(Ok(())) => "Recording settings saved locally".into(),
            Ok(Err(error)) => format!("Cannot save recording settings: {error}"),
            Err(mpsc::TryRecvError::Disconnected) => "Recording settings worker stopped".into(),
            Err(mpsc::TryRecvError::Empty) => return,
        });
        self.preferences_job = None;
    }

    /// Drops per-recording replay inputs so they cannot leak into another recording.
    fn reset_replay_inputs(&mut self) {
        self.seek_drag = None;
        self.range_start_text.clear();
        self.range_end_text.clear();
        self.range_input_error = None;
        self.pending_loop = None;
    }

    /// Starts opening `open_path`. A running open or import is cancelled first
    /// (dropping the job cancels it and removes its temporary output).
    fn begin_open(&mut self) {
        self.open_message = None;
        self.open_job = None;
        let path = PathBuf::from(self.open_path.trim());
        match OpenJob::start(path) {
            Ok(job) => self.open_job = Some(job),
            Err(error) => {
                self.open_message =
                    Some((StatusKind::Error, format!("Cannot start indexing: {error}")));
            }
        }
    }

    /// Current recording lifecycle view (read-only; used by the Write Console).
    #[must_use]
    pub fn recording_view(&self) -> RecordingView {
        self.controller.view()
    }

    /// Status text for recording and offline playback (one wrapped row).
    pub fn status(&self, ui: &mut egui::Ui) {
        let view = self.controller.view();
        if view.phase != RecordingPhaseView::Idle {
            // The status bar shows the essentials; full counters, telemetry
            // and the destination are in the hover text.
            components::status(
                ui,
                recording_status_kind(&view),
                &recording_status_compact(&view),
            )
            .on_hover_text(format!(
                "{}\n{}\n\nActive time excludes startup, pre-trigger history and finalization. \
                 Encoded rate is sampled from format counters, not disk throughput. \
                 Queue occupancy excludes the in-flight batch.",
                recording_status_text(&view),
                recording_telemetry_text(&view),
            ));
        }
        if let Some(error) = &view.error {
            components::status(ui, StatusKind::Error, &format!("Recording: {error}"));
        }
        if let Some(notice) = &self.controller.pretrigger_notice {
            components::status(ui, StatusKind::Warning, notice);
        }
    }

    /// Replay toolbar and completeness warnings; returns a change on Close.
    pub fn replay_bar(&mut self, ui: &mut egui::Ui) -> Option<ViewChange> {
        self.offline.as_ref()?;
        design_system::native_scope(ui, |ui| self.replay_contents(ui)).inner
    }

    fn replay_contents(&mut self, ui: &mut egui::Ui) -> Option<ViewChange> {
        let session = self.offline.as_ref()?;
        let status = session.status();
        let mut close = false;
        let mut seek = None;
        let mut seeked = false;
        let mut stop_requested = false;
        let mut range_command = None;
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            ui.strong(format!("Offline: {}", session.label()));
            let playing = status.state == ReplayState::Playing;
            let finished = status.state == ReplayState::Finished;
            if finished {
                if components::button(ui, ButtonKind::Primary, "Replay", true).clicked() {
                    session.play();
                }
            } else if playing {
                if components::button(ui, ButtonKind::Secondary, "Pause", true).clicked() {
                    session.pause();
                }
            } else if components::button(
                ui,
                ButtonKind::Primary,
                "Play",
                replay_can_control(status.state),
            )
            .clicked()
            {
                session.play();
            }
            if components::button(
                ui,
                ButtonKind::Secondary,
                "Stop",
                replay_can_control(status.state),
            )
            .accessible_name("Stop replay")
            .clicked()
            {
                stop_requested = true;
                self.seek_drag = None;
            }
            components::status(
                ui,
                replay_status_kind(status.state),
                replay_state_text(status.state),
            );
            let mut selected = SPEEDS
                .iter()
                .position(|(_, milli)| speed_milli(status.speed) == *milli)
                .unwrap_or(3);
            let before = selected;
            components::combo(ui, "offline-speed", "Speed", SPEEDS[selected].0, |ui| {
                for (index, (label, _)) in SPEEDS.iter().enumerate() {
                    ui.selectable_value(&mut selected, index, *label);
                }
            });
            if selected != before {
                let speed = SPEEDS[selected]
                    .1
                    .and_then(Speed::new)
                    .unwrap_or(Speed::Unbounded);
                session.set_speed(speed);
            }
            let mut position = self
                .seek_drag
                .unwrap_or(fraction(status.position_ns, status.duration_ns));
            let slider = components::slider(
                ui,
                replay_can_control(status.state) && status.duration_ns != 0,
                egui::Slider::new(&mut position, 0.0..=1.0)
                    .show_value(false)
                    .smart_aim(false),
            )
            .accessible_name("Replay position");
            if stop_requested {
                self.seek_drag = None;
            } else if slider.dragged() {
                self.seek_drag = Some(position);
            } else if slider.drag_stopped() || (slider.changed() && self.seek_drag.is_none()) {
                self.seek_drag = None;
                seek = Some((position * status.duration_ns as f64).round() as u64);
            }
            ui.label(position_text(&status, self.seek_drag));
            ui.label(format!(
                "{} emitted / {} indexed frames",
                status.emitted, status.total_frames
            ));
            if components::button(ui, ButtonKind::Quiet, "Close", true).clicked() {
                close = true;
            }
        });
        ui.horizontal_wrapped(|ui| {
            if self
                .pending_loop
                .is_some_and(|wanted| wanted == status.looping || status.range_error.is_some())
            {
                self.pending_loop = None;
            }
            let mut looping = self.pending_loop.unwrap_or(status.looping);
            if components::checkbox(ui, &mut looping, "Loop")
                .accessible_name("Replay Loop")
                .changed()
            {
                self.pending_loop = Some(looping);
                session.set_loop(looping);
            }
            components::text_field(
                ui,
                "Range start (s)",
                egui::TextEdit::singleline(&mut self.range_start_text)
                    .desired_width(70.0)
                    .hint_text("0.000"),
                self.range_input_error.is_some(),
            )
            .accessible_name("Replay range start seconds");
            if components::button(ui, ButtonKind::Secondary, "Set start from position", true)
                .accessible_name("Replay set range start from position")
                .clicked()
            {
                self.range_start_text = seconds_text(status.position_ns);
            }
            components::text_field(
                ui,
                "end (s)",
                egui::TextEdit::singleline(&mut self.range_end_text)
                    .desired_width(70.0)
                    .hint_text(seconds_text(status.duration_ns)),
                self.range_input_error.is_some(),
            )
            .accessible_name("Replay range end seconds");
            if components::button(ui, ButtonKind::Secondary, "Set end from position", true)
                .accessible_name("Replay set range end from position")
                .clicked()
            {
                self.range_end_text = seconds_text(status.position_ns);
            }
            if components::button(ui, ButtonKind::Secondary, "Apply range", true)
                .accessible_name("Replay apply range")
                .clicked()
            {
                match parse_range(
                    &self.range_start_text,
                    &self.range_end_text,
                    status.duration_ns,
                ) {
                    Ok(range) => {
                        self.range_input_error = None;
                        range_command = Some(Some(range));
                    }
                    Err(message) => self.range_input_error = Some(message),
                }
            }
            if components::button(
                ui,
                ButtonKind::Secondary,
                "Clear range",
                status.range_ns.is_some(),
            )
            .accessible_name("Replay clear range")
            .clicked()
            {
                self.range_input_error = None;
                self.range_start_text.clear();
                self.range_end_text.clear();
                range_command = Some(None);
            }
            ui.label(range_summary(&status));
        });
        if let Some(range) = range_command {
            session.set_range(range);
            seeked = true;
        }
        if let Some(message) = &self.range_input_error {
            components::status(ui, StatusKind::Error, message);
        } else if let Some(error) = status.range_error {
            components::status(ui, StatusKind::Error, &range_error_text(error));
        }
        if stop_requested {
            session.stop();
            seeked = true;
        } else if let Some(relative) = seek {
            session.seek(relative);
            seeked = true;
        }
        ui.collapsing("Offline source details", |ui| {
            let metadata = session.metadata();
            ui.label(format!("Source: {}", metadata.path.display()));
            ui.label(format!(
                "{} | {} data file(s) | {:.1} MiB",
                metadata.format,
                metadata.data_files,
                metadata.data_bytes as f64 / 1_048_576.0,
            ));
            ui.label(format!(
                "{} sparse index points | {}",
                metadata.index_points,
                if metadata.ordered {
                    "Ordered timeline"
                } else {
                    "Unordered timeline"
                },
            ));
            if let Some(channels) = &metadata.channels {
                let scope = if channels.observed {
                    "Observed"
                } else {
                    "Indexed declarations"
                };
                let limit = if channels.capped { " or more" } else { "" };
                ui.label(format!(
                    "{scope}: {}{limit} source/channel pairs",
                    channels.count
                ));
                for (source, channel) in &channels.preview {
                    ui.label(format!(
                        "Source {} / channel {}",
                        source.get(),
                        channel.get()
                    ));
                }
                if channels.count > channels.preview.len() || channels.capped {
                    ui.label("Channel preview is limited to eight pairs.");
                }
            } else {
                ui.label("Channel inventory unavailable.");
            }
        });
        if status.state == ReplayState::Failed {
            if let Some(error) = session.failure() {
                components::status(ui, StatusKind::Error, &error);
            }
        }
        for warning in session.warnings() {
            components::status(
                ui,
                StatusKind::Warning,
                &format!("Incomplete recording: {warning}"),
            );
        }
        if status.truncated {
            components::status(
                ui,
                StatusKind::Warning,
                "Playback reached a truncated end: remaining frames are unavailable.",
            );
        }
        if status.skipped_invalid != 0 {
            components::status(
                ui,
                StatusKind::Warning,
                &format!("{} invalid packet(s) skipped", status.skipped_invalid),
            );
        }
        if close {
            self.offline = None;
            self.identity = None;
            self.reset_replay_inputs();
            return Some(ViewChange::SourceSwitched);
        }
        seeked.then_some(ViewChange::Seeked)
    }
}

/// Total time the exit path may spend waiting for background workers.
const SHUTDOWN_BUDGET: Duration = Duration::from_millis(500);

impl Drop for RecordingUi {
    /// Waits at most [`SHUTDOWN_BUDGET`] in total for the open or import worker
    /// and the replay worker, so that imported temporary files are removed
    /// before the process exits. Dropping an open job cancels it.
    fn drop(&mut self) {
        let deadline = Instant::now() + SHUTDOWN_BUDGET;
        if let Some(job) = self.open_job.take() {
            job.cancel();
            let _ = job.wait_finished(deadline.saturating_duration_since(Instant::now()));
            drop(job);
        }
        if let Some(session) = self.offline.take() {
            session.shutdown(deadline.saturating_duration_since(Instant::now()));
        }
    }
}

impl Default for RecordingUi {
    fn default() -> Self {
        Self::new()
    }
}

/// A numeric editor whose zero value reads "Off" instead of a bare number.
fn off_at_zero<'a>(edit: egui::DragValue<'a>, suffix: &'static str) -> egui::DragValue<'a> {
    edit.custom_formatter(move |value, _| {
        if value == 0.0 {
            "Off".into()
        } else {
            format!("{value:.0}{suffix}")
        }
    })
    .custom_parser(move |text| parse_or_off(text, suffix))
}

fn parse_or_off(text: &str, suffix: &str) -> Option<f64> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("off") {
        return Some(0.0);
    }
    text.strip_suffix(suffix.trim())
        .unwrap_or(text)
        .trim()
        .parse()
        .ok()
}

fn speed_milli(speed: Speed) -> Option<u32> {
    match speed {
        Speed::Milli(milli) => Some(milli),
        Speed::Unbounded => None,
    }
}

fn fraction(position: u64, duration: u64) -> f64 {
    if duration == 0 {
        0.0
    } else {
        (position as f64 / duration as f64).clamp(0.0, 1.0)
    }
}

/// Formats nanoseconds as seconds with millisecond precision.
fn seconds_text(ns: u64) -> String {
    format!("{:.3}", ns as f64 / 1e9)
}

/// Parses a non-negative finite number of seconds into nanoseconds.
fn parse_seconds(text: &str, what: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(format!("Enter the range {what} in seconds"));
    }
    let seconds: f64 = trimmed
        .parse()
        .map_err(|_| format!("Range {what} \"{trimmed}\" is not a number of seconds"))?;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(format!("Range {what} must be zero or positive"));
    }
    // Far beyond any recording; keeps the float-to-integer cast exact enough.
    if seconds > 1e9 {
        return Err(format!("Range {what} is too large"));
    }
    Ok((seconds * 1e9).round() as u64)
}

/// Validates the range inputs against the recording length. The engine
/// re-validates against its real bounds.
fn parse_range(start: &str, end: &str, duration_ns: u64) -> Result<(u64, u64), String> {
    let start_ns = parse_seconds(start, "start")?;
    let end_ns = if end.trim().is_empty() {
        duration_ns
    } else {
        parse_seconds(end, "end")?
    };
    // Millisecond display rounding may land just past the end.
    let end_ns = if end_ns > duration_ns && end_ns - duration_ns <= 1_000_000 {
        duration_ns
    } else {
        end_ns
    };
    if start_ns >= end_ns {
        return Err("Range start must be before its end".into());
    }
    if end_ns > duration_ns {
        return Err(format!(
            "Range end exceeds the recording length ({} s)",
            seconds_text(duration_ns)
        ));
    }
    Ok((start_ns, end_ns))
}

/// Active range and loop counter shown next to the range controls.
fn range_summary(status: &PlayerStatus) -> String {
    let range = status.range_ns.map_or_else(
        || "Range: whole recording".to_owned(),
        |(start, end)| {
            format!(
                "Range: {} s to {} s",
                seconds_text(start),
                seconds_text(end)
            )
        },
    );
    if status.looping {
        format!("{range}, loop {} done", status.loop_iterations)
    } else {
        range
    }
}

fn position_text(status: &PlayerStatus, drag: Option<f64>) -> String {
    let position = drag.map_or(status.position_ns, |fraction| {
        (fraction * status.duration_ns as f64).round() as u64
    });
    format!(
        "{:.3} s / {:.3} s{}",
        position as f64 / 1e9,
        status.duration_ns as f64 / 1e9,
        match status.state {
            ReplayState::Finished => " (end)",
            ReplayState::Failed => " (failed)",
            ReplayState::Cancelled => " (cancelled)",
            _ => "",
        }
    )
}

/// Progress-bar prefix for an open or import phase.
const fn phase_text(phase: Phase) -> &'static str {
    match phase {
        Phase::Indexing => "Indexing",
        Phase::Scanning => "Import: scanning",
        Phase::Converting => "Import: converting",
    }
}

fn replay_can_control(state: ReplayState) -> bool {
    !matches!(state, ReplayState::Cancelled | ReplayState::Failed)
}

fn replay_state_text(state: ReplayState) -> &'static str {
    match state {
        ReplayState::Paused => "Paused",
        ReplayState::Playing => "Playing",
        ReplayState::Finished => "Finished",
        ReplayState::Cancelled => "Cancelled",
        ReplayState::Failed => "Replay failed",
    }
}

fn replay_status_kind(state: ReplayState) -> StatusKind {
    match state {
        ReplayState::Paused => StatusKind::Neutral,
        ReplayState::Playing => StatusKind::Info,
        ReplayState::Finished => StatusKind::Success,
        ReplayState::Cancelled => StatusKind::Warning,
        ReplayState::Failed => StatusKind::Error,
    }
}

fn recording_status_kind(view: &RecordingView) -> StatusKind {
    if view.error.is_some() || view.phase == RecordingPhaseView::Failed {
        return StatusKind::Error;
    }
    if view.counters_known && view.counters.lost != 0 {
        return StatusKind::Warning;
    }
    match view.phase {
        RecordingPhaseView::Idle => StatusKind::Neutral,
        RecordingPhaseView::Starting | RecordingPhaseView::Recording => StatusKind::Info,
        RecordingPhaseView::Finalizing => StatusKind::Warning,
        RecordingPhaseView::Complete => StatusKind::Success,
        RecordingPhaseView::Failed => StatusKind::Error,
    }
}

/// Displays only observed live telemetry; finalizer queue samples are not live.
fn recording_telemetry_text(view: &RecordingView) -> String {
    let time = view.active_time.map_or_else(
        || "unavailable".to_owned(),
        |duration| format!("{:.1} s", duration.as_secs_f64()),
    );
    let rate = view.encoded_bytes_per_second.map_or_else(
        || "unavailable".to_owned(),
        |bytes| format!("{:.1} KiB/s", bytes as f64 / 1024.0),
    );
    let queue = if view.phase == RecordingPhaseView::Recording && view.counters_known {
        let queue = view.counters.queue;
        format!(
            "{}/{} batches",
            queue.queued_batches, queue.capacity_batches
        )
    } else {
        "unavailable".to_owned()
    };
    format!("Active time: {time} | Encoded rate: {rate} | Writer queue: {queue}")
}

/// One-line recording status: state, frames, bytes, segments and loss.
#[must_use]
/// Short status-bar form: state, frames and size; losses only when nonzero.
pub fn recording_status_compact(view: &RecordingView) -> String {
    let state = match view.phase {
        RecordingPhaseView::Idle => "Not recording",
        RecordingPhaseView::Starting => "Recording starting",
        RecordingPhaseView::Recording => "Recording",
        RecordingPhaseView::Finalizing => "Recording finalizing",
        RecordingPhaseView::Complete => "Recording complete",
        RecordingPhaseView::Failed => "Recording FAILED",
    };
    if !view.counters_known {
        return format!("{state}: counters unavailable");
    }
    let counters = view.counters;
    let mut text = format!(
        "{state}: {} frames · {:.1} KiB",
        counters.frames,
        counters.bytes as f64 / 1024.0
    );
    if counters.lost != 0 {
        text.push_str(&format!(" · {} lost", counters.lost));
    }
    text
}

pub fn recording_status_text(view: &RecordingView) -> String {
    let state = match view.phase {
        RecordingPhaseView::Idle => "Not recording",
        RecordingPhaseView::Starting => "Recording starting",
        RecordingPhaseView::Recording => "Recording",
        RecordingPhaseView::Finalizing => "Recording finalizing",
        RecordingPhaseView::Complete => "Recording complete",
        RecordingPhaseView::Failed => "Recording FAILED",
    };
    let place = view
        .directory
        .as_ref()
        .map_or(String::new(), |path| format!("   → {}", path.display()));
    if !view.counters_known {
        return format!("{state}: counters unavailable{place}");
    }
    let counters = view.counters;
    format!(
        "{state}: {} frames, {} filtered, {:.1} KiB, {} segment(s), {} lost ({} upstream, {} rejected), {} unacknowledged{place}",
        counters.frames,
        counters.filtered,
        counters.bytes as f64 / 1024.0,
        counters.segments,
        counters.lost,
        counters.upstream_lost,
        counters.rejected,
        counters.pending,
    )
}

/// Directory of the run that just finished successfully, offered as the
/// recording to open. Failed or still running runs are not offered.
fn last_completed_recording(view: &RecordingView) -> Option<&Path> {
    (view.phase == RecordingPhaseView::Complete)
        .then_some(view.directory.as_deref())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::manual_profile;
    use canexus_core::ingest::ResourceManager;

    #[test]
    fn recorder_is_finalized_only_after_the_capture_thread_exits() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = RecordingUi::new();
        let session = canexus_core::session::CaptureSession::start(
            canexus_core::session::SessionConfig {
                ingest: canexus_core::ingest::IngestConfig::new(4, 4, 1).unwrap(),
                flush_after: Duration::from_millis(15),
                stop_grace: Duration::from_millis(300),
                clock: canexus_core::session::FlushClock::RealTime,
            },
            BatchBudget::new(1024 * 1024),
            &[canexus_core::SourceId::new(1)],
        )
        .unwrap();
        ui.tap.set_generation(session.input().generation());
        ui.tap.set_epoch(1_700_000_000_000_000_000);
        ui.controller.directory_text = dir.path().display().to_string();
        let budget = ResourceManager::new(manual_profile(16).unwrap()).recorder_budget();
        ui.controller.start(budget);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ui.controller.is_recording() {
            ui.tick(true);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Capture is stopping but its thread is alive: keep recording.
        ui.tick(true);
        assert!(ui.controller.is_recording());
        ui.tick(false);
        assert!(!ui.controller.is_recording());
        assert_eq!(ui.controller.view().phase, RecordingPhaseView::Finalizing);
    }

    #[test]
    fn range_input_is_parsed_and_validated() {
        assert_eq!(
            parse_range("0.5", " 2 ", 3_000_000_000),
            Ok((500_000_000, 2_000_000_000))
        );
        assert!(parse_range("", "1", 5_000_000_000)
            .unwrap_err()
            .contains("start"));
        assert_eq!(
            parse_range("1", "", 5_000_000_000),
            Ok((1_000_000_000, 5_000_000_000))
        );
        assert_eq!(
            parse_range("1", "5.0004", 5_000_000_000),
            Ok((1_000_000_000, 5_000_000_000))
        );
        assert!(parse_range("a", "1", 5_000_000_000)
            .unwrap_err()
            .contains("not a number"));
        assert!(parse_range("-1", "1", 5_000_000_000)
            .unwrap_err()
            .contains("positive"));
        assert!(parse_range("NaN", "1", 5_000_000_000).is_err());
        assert!(parse_range("inf", "1", 5_000_000_000).is_err());
        assert!(parse_range("2", "2", 5_000_000_000)
            .unwrap_err()
            .contains("before"));
        assert!(parse_range("3", "1", 5_000_000_000).is_err());
        assert!(parse_range("1", "6", 5_000_000_000)
            .unwrap_err()
            .contains("exceeds"));
    }

    #[test]
    fn range_summary_shows_range_and_iterations() {
        let mut status = PlayerStatus {
            state: ReplayState::Paused,
            speed: Speed::Unbounded,
            position_ns: 0,
            duration_ns: 0,
            emitted: 0,
            total_frames: 0,
            truncated: false,
            skipped_invalid: 0,
            range_ns: None,
            looping: false,
            loop_iterations: 0,
            range_error: None,
        };
        assert_eq!(range_summary(&status), "Range: whole recording");
        assert!(replay_can_control(status.state));
        assert!(!replay_can_control(ReplayState::Failed));
        assert!(!replay_can_control(ReplayState::Cancelled));
        status.range_ns = Some((1_000_000_000, 2_500_000_000));
        status.looping = true;
        status.loop_iterations = 3;
        assert_eq!(
            range_summary(&status),
            "Range: 1.000 s to 2.500 s, loop 3 done"
        );
    }

    #[test]
    fn zero_settings_read_and_parse_as_off() {
        for text in ["off", " Off ", "0", "0 MiB"] {
            assert_eq!(parse_or_off(text, " MiB"), Some(0.0), "{text}");
        }
        assert_eq!(parse_or_off("64", " MiB"), Some(64.0));
        assert_eq!(parse_or_off("64 MiB", " MiB"), Some(64.0));
        assert_eq!(parse_or_off("many", " MiB"), None);
    }

    #[test]
    fn unreadable_saved_settings_raise_one_alert() {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("recording.json");
        std::fs::write(&store, "not json").unwrap();
        let mut recording = RecordingUi::with_store(Some(store));
        assert!(recording.preferences_message.is_some());
        assert!(recording.take_settings_alert());
        assert!(!recording.take_settings_alert());
        assert!(!RecordingUi::with_store(None).take_settings_alert());
    }

    #[test]
    fn configuration_renders_across_themes_densities_and_scales() {
        use canexus_studio::design_system::{configure_density, Density};

        let mut recording = RecordingUi::new();
        let context = egui::Context::default();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                configure_density(&context, density);
                for scale in [1.0, 1.5, 2.0] {
                    context.set_pixels_per_point(scale);
                    let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                        recording.setup(ui);
                        recording.capture_controls(ui, false, None);
                        assert!(recording.replay_bar(ui).is_none());
                    });
                    output.textures_delta.clear();
                    assert!(!recording.controller.is_busy());
                    assert!(recording.open_job.is_none());
                }
            }
        }
    }

    #[test]
    fn only_a_completed_run_is_offered_as_the_last_recording() {
        let mut view = RecordingUi::new().controller.view();
        view.directory = Some(PathBuf::from("/data/recording-1-1"));
        for phase in [
            RecordingPhaseView::Idle,
            RecordingPhaseView::Starting,
            RecordingPhaseView::Recording,
            RecordingPhaseView::Finalizing,
            RecordingPhaseView::Failed,
        ] {
            view.phase = phase;
            assert!(last_completed_recording(&view).is_none());
        }
        view.phase = RecordingPhaseView::Complete;
        assert_eq!(
            last_completed_recording(&view),
            Some(Path::new("/data/recording-1-1"))
        );
        view.directory = None;
        assert!(last_completed_recording(&view).is_none());
    }

    #[test]
    fn destination_status_cannot_be_reused_after_configuration_changes() {
        let mut recording = RecordingUi::new();
        let checked = recording.controller.destination_request();
        recording.destination_probe.result = Some((checked.clone(), Ok(DestinationStatus::Exists)));
        assert!(recording
            .destination_probe
            .status(&checked)
            .1
            .contains("exists"));
        recording.controller.directory_text.push_str("-changed");
        let current = recording.controller.destination_request();
        assert_eq!(
            recording.destination_probe.status(&current).1,
            "Destination not checked"
        );
        recording.destination_probe.result = Some((current.clone(), Ok(DestinationStatus::Exists)));
        recording
            .tap
            .set_spill_directory(Some(std::env::temp_dir()));
        let current = recording.controller.destination_request();
        assert_eq!(
            recording.destination_probe.status(&current).1,
            "Destination not checked"
        );
    }

    #[test]
    fn recording_status_distinguishes_startup_and_loss() {
        let mut view = RecordingView {
            phase: RecordingPhaseView::Starting,
            counters: Default::default(),
            counters_known: false,
            active_time: None,
            encoded_bytes_per_second: None,
            directory: None,
            error: None,
        };
        assert_eq!(recording_status_kind(&view), StatusKind::Info);
        assert!(recording_status_text(&view).contains("counters unavailable"));
        view.phase = RecordingPhaseView::Recording;
        assert!(recording_status_text(&view).contains("counters unavailable"));
        view.counters_known = true;
        view.active_time = Some(Duration::from_secs(2));
        view.encoded_bytes_per_second = Some(0);
        view.counters.queue.capacity_batches = 64;
        assert!(recording_status_text(&view).contains("0 frames"));
        assert!(recording_telemetry_text(&view).contains("0/64 batches"));
        assert!(recording_telemetry_text(&view).contains("0.0 KiB/s"));
        view.counters.lost = 3;
        view.counters.upstream_lost = 1;
        view.counters.rejected = 2;
        assert!(recording_status_text(&view).contains("3 lost (1 upstream, 2 rejected)"));
        let compact = recording_status_compact(&view);
        assert!(
            compact.contains(" frames · ") && compact.ends_with(" · 3 lost"),
            "{compact}"
        );
        assert_eq!(recording_status_kind(&view), StatusKind::Warning);
        view.error = Some("write failed".into());
        assert_eq!(recording_status_kind(&view), StatusKind::Error);
        view.phase = RecordingPhaseView::Failed;
        view.counters_known = false;
        assert!(recording_status_text(&view).contains("counters unavailable"));
    }

    #[test]
    fn replay_inputs_are_reset_for_a_new_recording() {
        let mut ui = RecordingUi::new();
        ui.range_start_text = "1".into();
        ui.range_end_text = "2".into();
        ui.range_input_error = Some("x".into());
        ui.pending_loop = Some(true);
        ui.seek_drag = Some(0.5);
        ui.reset_replay_inputs();
        assert!(ui.range_start_text.is_empty() && ui.range_end_text.is_empty());
        assert!(ui.range_input_error.is_none() && ui.pending_loop.is_none());
        assert!(ui.seek_drag.is_none());
    }
}
