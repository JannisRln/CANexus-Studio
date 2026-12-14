//! Explicit local package transactions using the existing package backend.
//! The GUI submits intents only; all filesystem work runs on one worker.

use super::{paths, Config, Project, MAX_PATH};
use canexus_core::plugin_package::{self, Manifest, Sha256Digest};
use canexus_plugin_native::panel_session;
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;
use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Duration,
};

#[derive(Debug)]
pub(super) enum Action {
    Install(PathBuf),
    Update {
        source: PathBuf,
        id: String,
        digest: Sha256Digest,
    },
    Remove {
        id: String,
        version: [u16; 3],
        digest: Sha256Digest,
    },
}

impl Action {
    fn description(&self) -> String {
        match self {
            Self::Install(source) => format!("Install from {}", source.display()),
            Self::Update { source, id, digest } => {
                format!("Update {id} ({digest}) from {}", source.display())
            }
            Self::Remove {
                id,
                version,
                digest,
            } => {
                let [a, b, c] = version;
                format!("Uninstall {id} {a}.{b}.{c} ({digest})")
            }
        }
    }
}

fn source_path(source: &str) -> Option<PathBuf> {
    (source.len() <= MAX_PATH && Path::new(source).is_absolute()).then(|| PathBuf::from(source))
}

fn execute(project: &Project, config: &Config, action: Action) -> Result<String, String> {
    let paths = paths(project, config)?;
    if crate::spill_ui::enclosing_project(&paths.root).is_some() {
        return Err("Package root must be outside ECU projects".into());
    }
    panel_session::with_quiescent_sessions(|| apply_package(&paths.root, action)).map_err(|_| {
        "Native controllers or workers are still running. No package changed.".to_owned()
    })?
}

fn apply_package(root: &Path, action: Action) -> Result<String, String> {
    match action {
        Action::Install(source) => plugin_package::install(root, &source)
            .map(|package| {
                format!(
                    "Installed {}. Scan again; no approval granted.",
                    package.manifest().id()
                )
            })
            .map_err(|error| format!("{error:?}")),
        Action::Update { source, id, digest } => {
            let package =
                plugin_package::inspect_package(&source).map_err(|error| format!("{error:?}"))?;
            if package.manifest().id() != id {
                return Err("Update source does not match the selected provider".into());
            }
            plugin_package::update(root, &source, digest)
                .map(|update| {
                    format!(
                        "Updated {id}. Previous directory retained: {:?}. Scan again; no approval inherited.",
                        update.retained_previous
                    )
                })
                .map_err(|error| format!("{error:?}"))
        }
        Action::Remove {
            id,
            version,
            digest,
        } => plugin_package::uninstall_exact(root, &id, version, digest)
            .map(|removal| {
                format!(
                    "Removed {id}. Retained directory: {:?}. Scan again.",
                    removal.retained_stage
                )
            })
            .map_err(|error| format!("{error:?}")),
    }
}

#[derive(Default)]
pub(super) struct Maintenance {
    source: String,
    source_picker: crate::file_picker::FilePicker,
    confirmation: Option<Action>,
    confirmed: bool,
    root: String,
    receiver: Option<Receiver<Result<String, String>>>,
    message: Option<Result<String, String>>,
}

impl Maintenance {
    pub(super) fn busy(&self) -> bool {
        self.receiver.is_some()
    }

    pub(super) fn confirmation_open(&self) -> bool {
        self.confirmation.is_some()
    }

    pub(super) fn cancel_confirmation(&mut self) {
        self.confirmation = None;
        self.confirmed = false;
    }

    fn request(&mut self, action: Action) {
        self.confirmation = Some(action);
        self.confirmed = false;
    }

    pub(super) fn controls(&mut self, ui: &mut egui::Ui, config: &Config, allowed: bool) {
        self.root.clone_from(&config.root);
        ui.collapsing("Local package management", |ui| {
            if !allowed {
                ds::empty_state(ui, "Scan packages and stop capture and active plugins before making changes.");
            }
            let invalid = !self.source.is_empty() && source_path(&self.source).is_none();
            ds::text_field(
                ui,
                "Local package source directory",
                egui::TextEdit::singleline(&mut self.source).char_limit(MAX_PATH),
                invalid,
            );
            self.source_picker.browse(
                ui,
                &mut self.source,
                "Choose local package source directory",
                craft_dialogs::FileDialog::folder,
            );
            let source = source_path(&self.source);
            if ds::button(ui, ButtonKind::Secondary, "Install from disk", allowed && source.is_some()).clicked() {
                if let Some(source) = source {
                    self.request(Action::Install(source));
                }
            }
            ui.small("Use an independently controlled local package directory. No online repository is configured.");
        });
        if self.busy() {
            ui.spinner();
            ds::status(ui, StatusKind::Info, "Package transaction running");
        }
        if let Some(message) = &self.message {
            match message {
                Ok(message) => {
                    ds::status(ui, StatusKind::Success, message);
                }
                Err(message) => {
                    ds::status(ui, StatusKind::Error, message);
                }
            }
        }
    }

    pub(super) fn package_actions(
        &mut self,
        ui: &mut egui::Ui,
        manifest: &Manifest,
        digest: Sha256Digest,
        allowed: bool,
    ) {
        let source = source_path(&self.source);
        ui.horizontal_wrapped(|ui| {
            if ds::button(
                ui,
                ButtonKind::Secondary,
                "Update from disk",
                allowed && source.is_some(),
            )
            .clicked()
            {
                if let Some(source) = source {
                    self.request(Action::Update {
                        source,
                        id: manifest.id().to_owned(),
                        digest,
                    });
                }
            }
            if ds::button(ui, ButtonKind::Destructive, "Uninstall", allowed).clicked() {
                self.request(Action::Remove {
                    id: manifest.id().to_owned(),
                    version: manifest.version(),
                    digest,
                });
            }
        });
    }

    pub(super) fn confirm(&mut self, ctx: &egui::Context, allowed: bool) -> Option<Action> {
        if !allowed {
            self.cancel_confirmation();
        }
        let action = self.confirmation.as_ref()?;
        let description = action.description();
        let response = ds::dialog(
            ctx,
            egui::Id::unique("plugin-package-confirm"),
            "Confirm local package change",
            |ui| {
                ui.label(description);
                ui.label(format!("Destination root: {}", self.root));
                ui.label("The operation does not authorize or activate code. Uninstall may leave project dependencies unresolved. Use only protected local directories.");
                ds::checkbox(ui, &mut self.confirmed, "I have stopped all affected runtimes, including other processes, and control the source and destination.");
                ui.horizontal_wrapped(|ui| {
                    let cancel = ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked();
                    let apply = ds::button(
                        ui,
                        ButtonKind::Primary,
                        "Confirm package change",
                        self.confirmed,
                    )
                    .clicked();
                    (cancel, apply)
                })
                .inner
            },
        );
        let (cancel, apply) = response.inner;
        if apply {
            self.confirmed = false;
            return self.confirmation.take();
        }
        if cancel || response.should_close() {
            self.cancel_confirmation();
        }
        None
    }

    pub(super) fn start(&mut self, project: Project, config: Config, action: Action) -> bool {
        if self.busy() {
            return false;
        }
        let (send, receive) = mpsc::sync_channel(1);
        match std::thread::Builder::new()
            .name("canexus-package-maintenance".into())
            .spawn(move || {
                let _ = send.send(execute(&project, &config, action));
            }) {
            Ok(_) => {
                self.receiver = Some(receive);
                self.message = None;
                true
            }
            Err(error) => {
                self.message = Some(Err(error.to_string()));
                false
            }
        }
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        let Some(receiver) = &self.receiver else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => self.message = Some(result),
            Err(TryRecvError::Disconnected) => {
                self.message = Some(Err(
                    "Package transaction worker stopped; inspect local inventory.".into(),
                ));
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(30));
                return;
            }
        }
        self.receiver = None;
        ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_and_oversize_sources_are_rejected() {
        assert!(source_path("relative/package").is_none());
        assert!(source_path(&"x".repeat(MAX_PATH + 1)).is_none());
    }

    fn package_fixture(path: &Path, id: &str, version: [u16; 3]) {
        use canexus_core::{
            plugin_host::CONTRACT_VERSION,
            plugin_package::{Target, MANIFEST_FILE},
        };

        std::fs::create_dir(path).unwrap();
        let digest = Sha256Digest::of(b"fixture").to_string();
        let manifest = serde_json::json!({
            "schema_version": 2,
            "id": id,
            "version": version,
            "host_contract": CONTRACT_VERSION,
            "kind": "panel",
            "capabilities": {
                "discover_capture": false,
                "read_capture_health": false,
                "receive_capture": false
            },
            "actions": [{
                "id": "inspect",
                "title": "Inspect",
                "max_request_bytes": 4,
                "max_reply_bytes": 8
            }],
            "artifacts": [
                {"target": "linux-x86_64", "size": 7, "sha256": digest},
                {"target": "windows-x86_64", "size": 7, "sha256": digest}
            ]
        });
        std::fs::write(
            path.join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        for target in [Target::LinuxX86_64, Target::WindowsX86_64] {
            std::fs::write(path.join(target.filename()), b"fixture").unwrap();
        }
    }

    #[test]
    fn package_actions_preserve_exact_identity_and_do_not_load_code() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("installed");
        std::fs::create_dir(&root).unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let other = temp.path().join("other");
        let id = "example.maintenance";
        package_fixture(&first, id, [1, 0, 0]);
        package_fixture(&second, id, [2, 0, 0]);
        package_fixture(&other, "example.other", [2, 0, 0]);
        let installed = root.join(id);
        apply_package(&root, Action::Install(first)).unwrap();
        let initial = plugin_package::inspect_package(&installed).unwrap();
        let digest = initial.manifest_digest();
        let stale = Sha256Digest::of(b"stale");
        for (source, digest) in [(other, digest), (second.clone(), stale)] {
            assert!(apply_package(
                &root,
                Action::Update {
                    source,
                    id: id.into(),
                    digest,
                },
            )
            .is_err());
        }
        assert_eq!(
            plugin_package::inspect_package(&installed)
                .unwrap()
                .manifest_digest(),
            digest
        );
        apply_package(
            &root,
            Action::Update {
                source: second,
                id: id.into(),
                digest,
            },
        )
        .unwrap();
        let updated = plugin_package::inspect_package(&installed).unwrap();
        assert_eq!(updated.manifest().version(), [2, 0, 0]);
        assert!(apply_package(
            &root,
            Action::Remove {
                id: id.into(),
                version: [1, 0, 0],
                digest,
            },
        )
        .is_err());
        assert!(installed.exists());
        apply_package(
            &root,
            Action::Remove {
                id: id.into(),
                version: [2, 0, 0],
                digest: updated.manifest_digest(),
            },
        )
        .unwrap();
        assert!(!installed.exists());
    }

    #[test]
    fn cancellation_clears_explicit_confirmation() {
        let mut maintenance = Maintenance::default();
        maintenance.request(Action::Install(PathBuf::from("package")));
        maintenance.confirmed = true;
        maintenance.cancel_confirmation();
        assert!(maintenance.confirmation.is_none());
        assert!(!maintenance.confirmed);
        assert!(!maintenance.busy());
    }
}
