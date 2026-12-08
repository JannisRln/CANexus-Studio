//! Versioned, bounded machine-local recorder settings. Never persist an armed
//! or running recorder: reopening the app always leaves file logging off.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
    time::Duration,
};

use canexus_core::{
    can::CanFormat,
    event::{ChannelId, EventDirection},
    recording::pcapng::rolling::{CanRecordingFilter, RolloverPolicy},
};
use serde::{Deserialize, Serialize};

use crate::recording_controller::{parse_recording_id, RecordingController, RecordingFormat};

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 16 * 1024;
const MIB: u64 = 1_048_576;
const MAX_SPLIT_MIB: u64 = 1_048_576;
const MAX_SPLIT_SECONDS: u64 = 604_800;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Classic,
    Fd,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Rx,
    Tx,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Preferences {
    version: u32,
    directory: String,
    format: RecordingFormat,
    split_mib: u64,
    split_seconds: u64,
    channel: Option<u32>,
    kind: Option<Kind>,
    direction: Option<Direction>,
    filter_id: String,
    extended_id: bool,
    #[serde(default)]
    pretrigger_seconds: u64,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

impl Preferences {
    pub(super) fn from_controller(controller: &RecordingController) -> Self {
        let rollover = controller.rollover();
        Self {
            version: VERSION,
            directory: controller.directory_text.trim().to_owned(),
            format: controller.format,
            split_mib: rollover.max_bytes.unwrap_or(0) / MIB,
            split_seconds: rollover.max_duration.unwrap_or_default().as_secs(),
            channel: controller.filter.channel.map(ChannelId::get),
            kind: controller.filter.format.map(|kind| match kind {
                CanFormat::Classic => Kind::Classic,
                CanFormat::Fd => Kind::Fd,
            }),
            direction: controller
                .filter
                .direction
                .map(|direction| match direction {
                    EventDirection::Rx => Direction::Rx,
                    EventDirection::Tx => Direction::Tx,
                }),
            filter_id: controller.filter_id.trim().to_owned(),
            extended_id: controller.extended_id,
            pretrigger_seconds: controller.pretrigger_seconds(),
        }
    }

    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION {
            return Err(invalid("Unsupported recording settings version"));
        }
        let directory = Path::new(&self.directory);
        if self.directory.len() > 4096
            || !directory.is_absolute()
            || directory
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            return Err(invalid("Recording directory must be an absolute path"));
        }
        if self.split_mib > MAX_SPLIT_MIB || self.split_seconds > MAX_SPLIT_SECONDS {
            return Err(invalid(
                "Recording rollover setting exceeds the supported range",
            ));
        }
        if self
            .channel
            .is_some_and(|channel| channel >= u32::from(u16::MAX))
        {
            return Err(invalid("Recording channel is out of range"));
        }
        if self.pretrigger_seconds > 60 {
            return Err(invalid("Pre-trigger duration exceeds 60 seconds"));
        }
        if self.filter_id.len() > 32 {
            return Err(invalid("Recording ID expression is too long"));
        }
        parse_recording_id(&self.filter_id, self.extended_id).map_err(invalid)?;
        Ok(())
    }

    pub(super) fn apply(self, controller: &mut RecordingController) {
        controller.directory_text = self.directory;
        controller.format = self.format;
        controller.set_rollover(RolloverPolicy {
            max_bytes: (self.split_mib != 0).then_some(self.split_mib * MIB),
            max_duration: (self.split_seconds != 0)
                .then_some(Duration::from_secs(self.split_seconds)),
        });
        controller.filter = CanRecordingFilter {
            channel: self.channel.map(ChannelId::new),
            format: self.kind.map(|kind| match kind {
                Kind::Classic => CanFormat::Classic,
                Kind::Fd => CanFormat::Fd,
            }),
            direction: self.direction.map(|direction| match direction {
                Direction::Rx => EventDirection::Rx,
                Direction::Tx => EventDirection::Tx,
            }),
            ..CanRecordingFilter::default()
        };
        controller.filter_id = self.filter_id;
        controller.extended_id = self.extended_id;
        controller.set_pretrigger_seconds(self.pretrigger_seconds);
    }

    pub(super) fn load(path: &Path) -> io::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(invalid("Recording settings must be a regular file"));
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
            return Err(invalid("Recording settings file is too large"));
        }
        let settings: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        settings.validate()?;
        Ok(Some(settings))
    }

    pub(super) fn save(&self, path: &Path) -> io::Result<()> {
        self.validate()?;
        let directory = path
            .parent()
            .ok_or_else(|| invalid("Missing state directory"))?;
        let resolved = crate::spill_ui::resolve_existing_prefix(directory);
        if !directory.is_absolute()
            || crate::spill_ui::enclosing_project(directory).is_some()
            || crate::spill_ui::enclosing_project(&resolved).is_some()
        {
            return Err(invalid("Recording settings must be outside ECU projects"));
        }
        let data = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(invalid("Recording settings file is too large"));
        }
        fs::create_dir_all(directory)?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary.write_all(&data)?;
        temporary.as_file().sync_all()?;
        temporary.persist(path).map_err(|error| error.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording_controller::{RecordingPhaseView, RecordingTap};

    #[test]
    fn settings_round_trip_and_never_restart_logging() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state").join("recording.json");
        let mut controller = RecordingController::new(RecordingTap::new());
        controller.directory_text = temp.path().join("logs").display().to_string();
        controller.format = RecordingFormat::Mdf4;
        controller.filter.channel = Some(ChannelId::new(1));
        controller.filter.direction = Some(EventDirection::Rx);
        controller.filter.format = Some(CanFormat::Fd);
        controller.filter_id = "123".into();
        controller.extended_id = true;
        controller.set_pretrigger_seconds(5);
        controller.set_rollover(RolloverPolicy {
            max_bytes: Some(64 * MIB),
            max_duration: None,
        });
        let saved = Preferences::from_controller(&controller);
        assert!(Preferences::load(&path).unwrap().is_none());
        saved.save(&path).unwrap();
        let mut restarted = RecordingController::new(RecordingTap::new());
        Preferences::load(&path)
            .unwrap()
            .unwrap()
            .apply(&mut restarted);
        assert_eq!(Preferences::from_controller(&restarted), saved);
        assert_eq!(restarted.view().phase, RecordingPhaseView::Idle);
        restarted.filter_id = "456".into();
        let replacement = Preferences::from_controller(&restarted);
        replacement.save(&path).unwrap();
        assert_eq!(Preferences::load(&path).unwrap(), Some(replacement));
    }

    #[test]
    fn invalid_or_oversized_preferences_are_rejected_without_overwriting() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("recording.json");
        let mut controller = RecordingController::new(RecordingTap::new());
        controller.directory_text = temp.path().join("logs").display().to_string();
        let mut saved = Preferences::from_controller(&controller);
        saved.save(&path).unwrap();
        let original = fs::read(&path).unwrap();
        saved.filter_id = "FFFFFFFF".into();
        assert!(saved.save(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::write(&path, vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
        assert!(Preferences::load(&path).is_err());
    }
}
