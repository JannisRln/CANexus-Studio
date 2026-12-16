//! Explicit, cancellable offline recovery of native recording segments.
//! Filesystem validation, scanning, copying and publication run off the UI
//! thread. Recovery never modifies the original or creates a completion marker.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
};

use eframe::egui;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Format {
    Pcapng,
    Mdf4,
}

fn format_of(path: &Path) -> Option<Format> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let name = name.strip_suffix(".partial").unwrap_or(&name);
    if name.ends_with(".pcapng") {
        Some(Format::Pcapng)
    } else if name.ends_with(".mf4") {
        Some(Format::Mdf4)
    } else {
        None
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Debug)]
struct Outcome {
    frames: u64,
    valid_bytes: u64,
    end: String,
}

fn recover(source: &Path, destination: &Path, cancel: &AtomicBool) -> io::Result<Outcome> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if !source.is_absolute() || !destination.is_absolute() {
        return Err(invalid("Use absolute source and destination paths"));
    }
    let format = format_of(source).ok_or_else(|| invalid("Unsupported source format"))?;
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("Missing destination filename"))?
        .to_ascii_lowercase();
    if format_of(destination) != Some(format)
        || name.ends_with(".partial")
        || name.starts_with("segment-")
    {
        return Err(invalid(
            "Choose a new, non-segment filename with the matching format",
        ));
    }
    // A native set's inventory must not gain arbitrary entries. Resolve
    // aliases before comparing parents, including Windows path prefixes.
    // The core also rejects links/special source files and existing targets.
    let source_parent = fs::canonicalize(
        source
            .parent()
            .ok_or_else(|| invalid("Missing source directory"))?,
    )?;
    let destination_parent = fs::canonicalize(
        destination
            .parent()
            .ok_or_else(|| invalid("Missing destination directory"))?,
    )?;
    if destination_parent.starts_with(&source_parent) {
        return Err(invalid(
            "Choose a destination outside the original recording directory",
        ));
    }
    match format {
        Format::Pcapng => {
            let report =
                canexus_core::recording::recovery::recover_file(source, destination, cancel)?;
            Ok(Outcome {
                frames: report.packets,
                valid_bytes: report.valid_bytes,
                end: format!("{:?}", report.end),
            })
        }
        Format::Mdf4 => {
            let report = canexus_core::interchange::mdf4::recovery::recover_file(
                source,
                destination,
                cancel,
            )?;
            Ok(Outcome {
                frames: report.frames(),
                valid_bytes: report.valid_bytes,
                end: format!("{:?}", report.end),
            })
        }
    }
}

struct Job {
    cancel: Arc<AtomicBool>,
    result: mpsc::Receiver<io::Result<Outcome>>,
    destination: PathBuf,
}

impl Job {
    fn start(source: PathBuf, destination: PathBuf) -> io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let output = destination.clone();
        let (sender, result) = mpsc::channel();
        thread::Builder::new()
            .name("recording-recovery".into())
            .spawn(move || {
                let _ = sender.send(recover(&source, &output, &worker_cancel));
            })?;
        Ok(Self {
            cancel,
            result,
            destination,
        })
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// UI-owned state for one explicit recovery job.
#[derive(Default)]
pub(super) struct RecoveryUi {
    source: String,
    source_picker: crate::file_picker::FilePicker,
    destination: String,
    destination_picker: crate::file_picker::FilePicker,
    confirmed_inactive: bool,
    job: Option<Job>,
    message: Option<(bool, String)>,
}

impl RecoveryUi {
    pub(super) fn is_active(&self) -> bool {
        self.job.is_some()
    }

    pub(super) fn poll(&mut self) {
        let Some(job) = &self.job else {
            return;
        };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("Recovery worker exited without a result"))
            }
        };
        self.message = Some(match result {
            Ok(outcome) => (
                true,
                format!(
                    "Recovered {} frames ({} valid source bytes, {}). Salvage only; original completeness is unknown. Output: {}",
                    outcome.frames,
                    outcome.valid_bytes,
                    outcome.end,
                    job.destination.display(),
                ),
            ),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (
                false,
                "Recovery cancelled; a .recovering temporary file may remain.".into(),
            ),
            Err(error) => (false, format!("Recovery failed: {error}")),
        });
        self.job = None;
        self.confirmed_inactive = false;
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, recorder_busy: bool) {
        ui.label("Copy a readable prefix of an inactive PCAPNG or unfinished native MDF4 file. The original is never changed.");
        ui.add_enabled_ui(self.job.is_none() && !recorder_busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Source file");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.source)
                            .desired_width(280.0)
                            .hint_text("absolute .pcapng / .mf4 / .partial path"),
                    )
                    .changed()
                {
                    self.confirmed_inactive = false;
                }
                if self
                    .source_picker
                    .browse(ui, &mut self.source, "Choose recovery source", || {
                        craft_dialogs::FileDialog::open()
                            .filter("Recording", &["pcapng", "mf4", "partial"])
                    })
                {
                    self.confirmed_inactive = false;
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("New salvage file");
                ui.add(
                    egui::TextEdit::singleline(&mut self.destination)
                        .desired_width(280.0)
                        .hint_text("absolute path outside the original directory"),
                );
                self.destination_picker.browse(
                    ui,
                    &mut self.destination,
                    "Choose salvage file",
                    || craft_dialogs::FileDialog::save().filter("Recording", &["pcapng", "mf4"]),
                );
            });
            ui.checkbox(
                &mut self.confirmed_inactive,
                "I confirm no process is writing the source",
            );
            let ready = self.confirmed_inactive
                && !self.source.trim().is_empty()
                && !self.destination.trim().is_empty();
            if ui
                .add_enabled(ready, icon_button(ToolbarIcon::Reset, "Recover copy"))
                .clicked()
            {
                self.message = None;
                match Job::start(
                    PathBuf::from(self.source.trim()),
                    PathBuf::from(self.destination.trim()),
                ) {
                    Ok(job) => self.job = Some(job),
                    Err(error) => {
                        self.message = Some((false, format!("Cannot start recovery: {error}")));
                    }
                }
            }
        });
        if let Some(job) = &self.job {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Recovering on worker");
                if ui
                    .add(icon_button(ToolbarIcon::Close, "Cancel recovery"))
                    .clicked()
                {
                    job.cancel();
                }
            });
        }
        if let Some((success, message)) = &self.message {
            if *success {
                ui.label(message);
            } else {
                ui.colored_label(ui.visuals().error_fg_color, message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording_fixtures::{first_segment, frame, record};
    use canexus_core::interchange::mdf4::{Mdf4Writer, Mdf4WriterOptions};
    use std::{fs::File, time::Duration};

    #[test]
    fn pcapng_recovery_job_leaves_source_and_existing_destination_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let directory = record(temp.path(), 4, 4096);
        let source = first_segment(&directory);
        let original = fs::read(&source).unwrap();
        let destination = temp.path().join("salvage.pcapng");
        let job = Job::start(source.clone(), destination.clone()).unwrap();
        let result = job
            .result
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(result.frames, 4);
        assert_eq!(fs::read(&source).unwrap(), original);
        let saved = fs::read(&destination).unwrap();
        assert_eq!(
            recover(&source, &destination, &AtomicBool::new(false))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(destination).unwrap(), saved);
    }

    #[test]
    fn unfinished_mdf4_can_be_salvaged_without_mutating_the_source() {
        let temp = tempfile::tempdir().unwrap();
        let run = temp.path().join("original");
        fs::create_dir(&run).unwrap();
        let source = run.join("segment.mf4.partial");
        let mut writer = Mdf4Writer::new(
            File::create(&source).unwrap(),
            &Mdf4WriterOptions {
                buffer_bytes: 1,
                ..Mdf4WriterOptions::default()
            },
        )
        .unwrap();
        writer.write_frame(&frame(0)).unwrap();
        writer.write_frame(&frame(1)).unwrap();
        drop(writer);
        let original = fs::read(&source).unwrap();
        let destination = temp.path().join("salvage.mf4");
        let result = recover(&source, &destination, &AtomicBool::new(false)).unwrap();
        assert_eq!(result.frames, 2);
        assert!(destination.is_file());
        assert_eq!(fs::read(&source).unwrap(), original);
    }

    #[test]
    fn cancellation_and_invalid_paths_cannot_create_output() {
        let temp = tempfile::tempdir().unwrap();
        let directory = record(temp.path(), 4, 4096);
        let source = first_segment(&directory);
        let destination = temp.path().join("salvage.pcapng");
        assert_eq!(
            recover(&source, &destination, &AtomicBool::new(true))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!destination.exists());
        let inside = directory.join("salvage.pcapng");
        assert!(recover(&source, &inside, &AtomicBool::new(false)).is_err());
        assert!(!inside.exists());
        let wrong_format = temp.path().join("salvage.mf4");
        assert!(recover(&source, &wrong_format, &AtomicBool::new(false)).is_err());
        assert!(!wrong_format.exists());
    }
}
