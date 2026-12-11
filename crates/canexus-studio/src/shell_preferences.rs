//! Machine-local shell preferences. No project configuration or runtime state.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
};

use canexus_studio::design_system::{self, Density};
use eframe::egui;
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Group {
    Project,
    Measurement,
    Recording,
}

impl Group {
    pub(crate) const ALL: [Self; 3] = [Self::Project, Self::Measurement, Self::Recording];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Measurement => "Measurement",
            Self::Recording => "Recording",
        }
    }

    pub(crate) fn index(self) -> usize {
        match self {
            Self::Project => 0,
            Self::Measurement => 1,
            Self::Recording => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupPreference {
    pub(crate) group: Group,
    pub(crate) visible: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preferences {
    version: u32,
    pub(crate) groups: [GroupPreference; 3],
    comfortable: bool,
    theme: ThemeChoice,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            version: VERSION,
            groups: Group::ALL.map(|group| GroupPreference {
                group,
                visible: true,
            }),
            comfortable: false,
            theme: ThemeChoice::System,
        }
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Preferences {
    fn validate(self) -> io::Result<()> {
        if self.version != VERSION {
            return Err(invalid("Unsupported shell preferences version"));
        }
        if Group::ALL.iter().any(|group| {
            self.groups
                .iter()
                .filter(|item| item.group == *group)
                .count()
                != 1
        }) {
            return Err(invalid("Invalid or duplicate toolbar group"));
        }
        Ok(())
    }

    /// Keep actions reachable in the overflow menu, even when hidden or too wide.
    pub(crate) fn partition(self, available: f32, widths: [f32; 3]) -> (Vec<Group>, Vec<Group>) {
        let mut visible = Vec::with_capacity(3);
        let mut overflow = Vec::with_capacity(3);
        let mut remaining = available.max(0.0);
        for item in self.groups {
            let width = widths[item.group.index()];
            if item.visible && width <= remaining {
                visible.push(item.group);
                remaining -= width;
            } else {
                overflow.push(item.group);
            }
        }
        (visible, overflow)
    }

    fn load(path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(invalid("Shell preferences must be a regular file"));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("Shell preferences file is too large"));
        }
        let preferences: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        preferences.validate()?;
        Ok(Some(preferences))
    }

    fn save(self, path: &Path) -> io::Result<()> {
        self.validate()?;
        let directory = path
            .parent()
            .ok_or_else(|| invalid("Missing state directory"))?;
        let resolved = crate::spill_ui::resolve_existing_prefix(directory);
        if !directory.is_absolute()
            || crate::spill_ui::enclosing_project(directory).is_some()
            || crate::spill_ui::enclosing_project(&resolved).is_some()
        {
            return Err(invalid("Shell preferences must be outside ECU projects"));
        }
        let bytes = serde_json::to_vec_pretty(&self).map_err(io::Error::other)?;
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

/// At most one background write; changes made meanwhile are coalesced.
pub(crate) struct ShellPreferences {
    pub(crate) value: Preferences,
    attempted: Preferences,
    path: Option<PathBuf>,
    pending: Option<Receiver<Result<(), String>>>,
    error: Option<String>,
}

impl ShellPreferences {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        let result = path.as_deref().map(Preferences::load).transpose();
        let (value, error) = match result {
            Ok(value) => (value.flatten().unwrap_or_default(), None),
            Err(error) => (Preferences::default(), Some(error.to_string())),
        };
        Self {
            value,
            attempted: value,
            path,
            pending: None,
            error,
        }
    }

    pub(crate) fn apply_appearance(&self, ctx: &egui::Context) {
        ctx.set_theme(match self.value.theme {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Light => egui::ThemePreference::Light,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
        });
        // The default legacy host geometry remains qualified. The shared scope
        // already defaults to Compact; apply Comfortable only by explicit choice.
        if self.value.comfortable {
            design_system::configure_density(ctx, Density::Comfortable);
        }
    }

    pub(crate) fn remember_appearance(&mut self, ctx: &egui::Context) {
        self.value.theme = match ctx.options(|options| options.theme_preference) {
            egui::ThemePreference::System => ThemeChoice::System,
            egui::ThemePreference::Light => ThemeChoice::Light,
            egui::ThemePreference::Dark => ThemeChoice::Dark,
        };
        self.value.comfortable = design_system::current_density(ctx) == Density::Comfortable;
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Never perform disk writes on the UI thread or retry failed writes every frame.
    pub(crate) fn tick(&mut self, ctx: &egui::Context) {
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(result) => self.error = result.err(),
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("Shell preference worker stopped".into());
                }
                Err(TryRecvError::Empty) => return,
            }
            self.pending = None;
        }
        if self.value == self.attempted {
            return;
        }
        self.attempted = self.value;
        let Some(path) = self.path.clone() else {
            self.error = Some("No user-local shell preference directory".into());
            return;
        };
        let value = self.value;
        let context = ctx.clone();
        let (send, receive) = mpsc::channel();
        match std::thread::Builder::new()
            .name("shell-preferences".into())
            .spawn(move || {
                let result = value.save(&path).map_err(|error| error.to_string());
                let _ = send.send(result);
                context.request_repaint();
            }) {
            Ok(_) => self.pending = Some(receive),
            Err(error) => self.error = Some(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_and_overflow_groups_preserve_order_and_reachability() {
        let mut preferences = Preferences::default();
        preferences.groups.swap(0, 2);
        preferences.groups[1].visible = false;
        let (visible, overflow) = preferences.partition(30.0, [20.0, 20.0, 30.0]);
        assert_eq!(visible, [Group::Recording]);
        assert_eq!(overflow, [Group::Measurement, Group::Project]);
        let (visible, overflow) = preferences.partition(0.0, [20.0, 20.0, 30.0]);
        assert!(visible.is_empty());
        assert_eq!(
            overflow,
            [Group::Recording, Group::Measurement, Group::Project]
        );
    }

    #[test]
    fn preferences_round_trip_and_reject_duplicate_groups() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shell.json");
        let mut preferences = Preferences::default();
        assert_eq!(Preferences::load(&path).unwrap(), None);
        preferences.groups.swap(0, 2);
        preferences.groups[1].visible = false;
        preferences.comfortable = true;
        preferences.theme = ThemeChoice::Dark;
        preferences.save(&path).unwrap();
        assert_eq!(Preferences::load(&path).unwrap(), Some(preferences));
        preferences.groups[1] = preferences.groups[0];
        assert!(preferences.save(&path).is_err());
    }

    #[test]
    fn settings_cannot_be_written_into_a_project() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("canexus.toml"), "").unwrap();
        let path = directory.path().join("shell.json");
        assert!(Preferences::default().save(&path).is_err());
        assert!(!path.exists());
    }
}
