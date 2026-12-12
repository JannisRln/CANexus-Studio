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
            Self::Remove { id, version, digest } => {
                let [a, b, c] = version;
                format!("Uninstall {id} {a}.{b}.{c} ({digest})")
            }
        }
    }
}

fn source_path(source: &str) -> Option<PathBuf> {
    (source.len() <= MAX_PATH && Path::new(source).is_absolute())
        .then(|| PathBuf::from(source))
}

fn execute(project: &Project, config: &Config, action: Action) -> Result<String, String> {
    let paths = paths(project, config)?;
    if crate::spill_ui::enclosing_project(&paths.root).is_some() {
        return Err("Package root must be outside ECU projects".into());
    }
    panel_session::with_quiescent_sessions(|| match action {
        Action::Install(source) => plugin_package::install(&paths.root, &source)
            .map(|package| format!("Installed {}. Scan again; no approval granted.", package.manifest().id()))
            .map_err(|error| format!("{error:?}")),
        Action::Update { source, id, digest } => {
            let package = plugin_package::inspect_package(&source)
                .map_err(|error| format!("{error:?}"))?;
            if package.manifest().id() != id {
                return Err("Update source does not match the selected provider".into());
            }
            plugin_package::update(&paths.root, &source, digest)
                .map(|update| {
                    format!(
                        "Updated {id}. Previous directory retained: {:?}. Scan again; no approval inherited.",
                        update.retained_previous
                    )
                })
                .map_err(|error| format!("{error:?}"))
        }
        Action::Remove { id, version, digest } => {
            plugin_package::uninstall_exact(&paths.root, &id, version, digest)
                .map(|removal| format!("Removed {id}. Retained directory: {:?}. Scan again.", removal.retained_stage))
                .map_err(|error| format!("{error:?}"))
        }
    })
    .map_err(|_| "Native controllers or workers are still running. No package changed.".to_owned())?
}

#[derive(Default)]
pub(super) struct Maintenance {
    source: String,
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
            ds::text_field(
                ui,
                "Local package source directory",
                egui::TextEdit::singleline(&mut self.source).char_limit(MAX_PATH),
                !self.source.is_empty() && source_path(&self.source).is_none(),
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
                Ok(message) => { ds::status(ui, StatusKind::Success, message); }
                Err(message) => { ds::status(ui, StatusKind::Error, message); }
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
            if ds::button(ui, ButtonKind::Secondary, "Update from disk", allowed && source.is_some()).clicked() {
                if let Some(source) = source {
                    self.request(Action::Update { source, id: manifest.id().to_owned(), digest });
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
        let response = ds::dialog(ctx, egui::Id::new("plugin-package-confirm"), "Confirm local package change", |ui| {
            ui.label(description);
            ui.label(format!("Destination root: {}", self.root));
            ui.label("The operation does not authorize or activate code. Uninstall may leave project dependencies unresolved. Use only protected local directories.");
            ds::checkbox(ui, &mut self.confirmed, "I have stopped all affected runtimes, including other processes, and control the source and destination.");
            ui.horizontal_wrapped(|ui| {
                let cancel = ds::button(ui, ButtonKind::Secondary, "Cancel", true).clicked();
                let apply = ds::button(ui, ButtonKind::Primary, "Confirm package change", self.confirmed).clicked();
                (cancel, apply)
            }).inner
        });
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
            })
        {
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
                self.message = Some(Err("Package transaction worker stopped; inspect local inventory.".into()));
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
