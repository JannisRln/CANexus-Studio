//! Explicit, optimistic workspace and logical-channel manifest updates (DEV-029).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use toml_edit::{value, DocumentMut, Item, Table, TableLike};

use crate::{
    load_str, parse_definition, read_project_text, validate_channel_definitions, ChannelDefinition,
    LoadError, LoadedProject, WorkspaceDefinition, MAX_PROJECT_FILE_BYTES,
};

/// Whether the save changed the file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceSaveOutcome {
    Unchanged,
    Updated,
}

/// A failed explicit save. The previous manifest is not deliberately replaced.
#[derive(Debug)]
pub enum WorkspaceSaveError {
    Load(LoadError),
    Conflict,
    Edit(String),
    Io(io::Error),
}

impl fmt::Display for WorkspaceSaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(error) => write!(f, "{error}"),
            Self::Conflict => f.write_str("project changed on disk; reload before saving"),
            Self::Edit(message) => write!(f, "cannot edit project manifest: {message}"),
            Self::Io(error) => write!(f, "cannot save project manifest: {error}"),
        }
    }
}

impl std::error::Error for WorkspaceSaveError {}

impl From<LoadError> for WorkspaceSaveError {
    fn from(error: LoadError) -> Self {
        Self::Load(error)
    }
}

impl From<io::Error> for WorkspaceSaveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// An explicit edit session retaining the exact opened manifest bytes.
///
/// Opening does not write. Saves replace only the selected section using a
/// format-preserving TOML editor and a synced same-directory temporary file.
/// The optimistic byte check detects ordinary external edits, not an
/// adversarial replacement racing the final rename. Concurrent writers must
/// coordinate externally; this is not a filesystem sandbox or cross-process lock.
///
/// Call on a worker, not a GUI thread.
#[derive(Clone, Debug)]
pub struct WorkspaceEdit {
    path: PathBuf,
    original: String,
    workspace: Option<WorkspaceDefinition>,
}

impl WorkspaceEdit {
    /// Opens and validates a bounded existing manifest at an absolute path.
    pub fn open(path: &Path) -> Result<Self, LoadError> {
        let original = read_project_text(path)?;
        let (definition, _) = parse_definition(&original)?;
        Ok(Self {
            path: path.to_path_buf(),
            original,
            workspace: definition.workspace,
        })
    }

    /// Opens the project and its edit session from the same exact manifest bytes.
    /// Resource resolution and manifest parsing both occur on the caller's worker.
    pub fn open_project(path: &Path) -> Result<(LoadedProject, Self), LoadError> {
        let original = read_project_text(path)?;
        let project = load_str(path, &original)?;
        let editor = Self {
            path: path.to_path_buf(),
            original,
            workspace: project.definition.workspace.clone(),
        };
        Ok((project, editor))
    }

    /// The currently loaded workspace, if present.
    #[must_use]
    pub fn workspace(&self) -> Option<&WorkspaceDefinition> {
        self.workspace.as_ref()
    }

    /// Saves only the layout; `None` removes the workspace section.
    pub fn save(
        &mut self,
        workspace: Option<&WorkspaceDefinition>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        if read_project_text(&self.path)? != self.original {
            return Err(WorkspaceSaveError::Conflict);
        }
        if workspace == self.workspace.as_ref() {
            return Ok(WorkspaceSaveOutcome::Unchanged);
        }

        let edited = edit_document(&self.original, workspace)?;
        if edited.len() as u64 > MAX_PROJECT_FILE_BYTES {
            return Err(LoadError::TooLarge {
                limit: MAX_PROJECT_FILE_BYTES,
            }
            .into());
        }

        // Independently verify the generated manifest before touching disk.
        let (definition, _) = parse_definition(&edited)?;
        if definition.workspace.as_ref() != workspace {
            return Err(WorkspaceSaveError::Edit(
                "workspace round-trip failed".into(),
            ));
        }
        if without_workspace(&self.original)? != without_workspace(&edited)? {
            return Err(WorkspaceSaveError::Edit(
                "unrelated project data would change".into(),
            ));
        }

        self.persist_edit(edited)?;
        self.workspace = workspace.cloned();
        Ok(WorkspaceSaveOutcome::Updated)
    }

    /// Saves portable logical channels without modifying the workspace,
    /// resources, local hardware mappings or authorization.
    ///
    /// Unknown or malformed existing channel fields are refused rather than
    /// overwritten. The caller must reload after an external edit.
    pub fn save_channels(
        &mut self,
        channels: &BTreeMap<String, ChannelDefinition>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        if read_project_text(&self.path)? != self.original {
            return Err(WorkspaceSaveError::Conflict);
        }
        let (current, diagnostics) = parse_definition(&self.original)?;
        if let Some(diagnostic) = diagnostics.iter().find(|diagnostic| {
            diagnostic.key_path == "channels" || diagnostic.key_path.starts_with("channels.")
        }) {
            return Err(WorkspaceSaveError::Edit(format!(
                "repair the existing channel configuration first: {diagnostic}"
            )));
        }
        if &current.channels == channels {
            return Ok(WorkspaceSaveOutcome::Unchanged);
        }

        validate_channel_definitions(channels).map_err(WorkspaceSaveError::Edit)?;
        let edited = edit_channels(&self.original, &current.channels, channels)?;
        if edited.len() as u64 > MAX_PROJECT_FILE_BYTES {
            return Err(LoadError::TooLarge {
                limit: MAX_PROJECT_FILE_BYTES,
            }
            .into());
        }
        let (definition, diagnostics) = parse_definition(&edited)?;
        if let Some(diagnostic) = diagnostics.iter().find(|diagnostic| {
            diagnostic.key_path == "channels" || diagnostic.key_path.starts_with("channels.")
        }) {
            return Err(WorkspaceSaveError::Edit(diagnostic.to_string()));
        }
        if &definition.channels != channels
            || without_section(&self.original, "channels")? != without_section(&edited, "channels")?
        {
            return Err(WorkspaceSaveError::Edit(
                "channel round-trip failed or unrelated project data would change".into(),
            ));
        }
        self.persist_edit(edited)?;
        Ok(WorkspaceSaveOutcome::Updated)
    }

    fn persist_edit(&mut self, edited: String) -> Result<(), WorkspaceSaveError> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| WorkspaceSaveError::Edit("missing parent directory".into()))?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(edited.as_bytes())?;
        let metadata = fs::symlink_metadata(&self.path)?;
        if crate::input::is_link(&metadata) || !metadata.is_file() {
            return Err(WorkspaceSaveError::Conflict);
        }
        temporary
            .as_file()
            .set_permissions(metadata.permissions())?;
        temporary.as_file().sync_all()?;

        // Minimize the race window after preparation.
        if read_project_text(&self.path)? != self.original {
            return Err(WorkspaceSaveError::Conflict);
        }
        temporary.persist(&self.path).map_err(|error| error.error)?;
        #[cfg(unix)]
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }

        self.original = edited;
        Ok(())
    }
}

fn without_workspace(text: &str) -> Result<toml::Table, WorkspaceSaveError> {
    without_section(text, "workspace")
}

fn without_section(text: &str, section: &str) -> Result<toml::Table, WorkspaceSaveError> {
    let mut table: toml::Table = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .parse()
        .map_err(|error: toml::de::Error| WorkspaceSaveError::Edit(error.to_string()))?;
    table.remove(section);
    Ok(table)
}

fn edit_document(
    original: &str,
    workspace: Option<&WorkspaceDefinition>,
) -> Result<String, WorkspaceSaveError> {
    let bom = original.starts_with('\u{feff}');
    let mut document: DocumentMut = original
        .strip_prefix('\u{feff}')
        .unwrap_or(original)
        .parse()
        .map_err(|error: toml_edit::TomlError| WorkspaceSaveError::Edit(error.to_string()))?;
    document.as_table_mut().remove("workspace");
    if let Some(workspace) = workspace {
        let mut text = String::new();
        workspace.write_toml(&mut text);
        let mut replacement: DocumentMut = text
            .parse()
            .map_err(|error: toml_edit::TomlError| WorkspaceSaveError::Edit(error.to_string()))?;
        let item = replacement
            .as_table_mut()
            .remove("workspace")
            .ok_or_else(|| WorkspaceSaveError::Edit("missing generated workspace".into()))?;
        document.as_table_mut().insert("workspace", item);
    }
    let edited = document.to_string();
    Ok(if bom {
        format!("\u{feff}{edited}")
    } else {
        edited
    })
}

/// Update individual fields instead of regenerating the entire channel section.
/// Retained tables, keys, comments and unchanged numeric/string spelling keep
/// their original decoration. New channel names are appended in sorted order.
fn edit_channels(
    original: &str,
    current: &BTreeMap<String, ChannelDefinition>,
    desired: &BTreeMap<String, ChannelDefinition>,
) -> Result<String, WorkspaceSaveError> {
    let bom = original.starts_with('\u{feff}');
    let mut document: DocumentMut = original
        .strip_prefix('\u{feff}')
        .unwrap_or(original)
        .parse()
        .map_err(|error: toml_edit::TomlError| WorkspaceSaveError::Edit(error.to_string()))?;
    if desired.is_empty() {
        document.as_table_mut().remove("channels");
    } else {
        if !document.as_table().contains_key("channels") {
            let mut table = Table::new();
            table.set_implicit(true);
            document
                .as_table_mut()
                .insert("channels", Item::Table(table));
        }
        let section = document["channels"]
            .as_table_like_mut()
            .ok_or_else(|| WorkspaceSaveError::Edit("channels must be a table".into()))?;
        for name in current.keys().filter(|name| !desired.contains_key(*name)) {
            section.remove(name);
        }
        for (name, channel) in desired {
            if let Some(previous) = current.get(name) {
                if previous == channel {
                    continue;
                }
                let fields = section
                    .get_mut(name)
                    .and_then(Item::as_table_like_mut)
                    .ok_or_else(|| WorkspaceSaveError::Edit(format!("missing channel {name}")))?;
                if previous.kind != channel.kind {
                    set_channel_field(fields, "type", value(channel.kind.key()));
                }
                if previous.bitrate != channel.bitrate {
                    set_channel_field(fields, "bitrate", value(i64::from(channel.bitrate)));
                }
                if previous.data_bitrate != channel.data_bitrate {
                    if let Some(rate) = channel.data_bitrate {
                        set_channel_field(fields, "data_bitrate", value(i64::from(rate)));
                    } else {
                        fields.remove("data_bitrate");
                    }
                }
            } else {
                let mut fields = Table::new();
                fields.set_dotted(section.is_dotted());
                fields.insert("type", value(channel.kind.key()));
                fields.insert("bitrate", value(i64::from(channel.bitrate)));
                if let Some(rate) = channel.data_bitrate {
                    fields.insert("data_bitrate", value(i64::from(rate)));
                }
                section.insert(name, Item::Table(fields));
            }
        }
    }
    let edited = document.to_string();
    Ok(if bom {
        format!("\u{feff}{edited}")
    } else {
        edited
    })
}

fn set_channel_field(fields: &mut dyn TableLike, key: &str, mut replacement: Item) {
    if let Some(existing) = fields.get_mut(key) {
        if let (Some(old), Some(new)) = (existing.as_value(), replacement.as_value_mut()) {
            *new.decor_mut() = old.decor().clone();
        }
        *existing = replacement;
    } else {
        fields.insert(key, replacement);
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;
    use crate::ChannelKind;

    const ORIGINAL: &str = concat!(
        "schema_version = 1\n",
        "# keep this comment\n[project]\nname = \"ecu\"\n",
        "[channels.Bus]\ntype = \"can\"\nbitrate = 500000\n",
        "[resources]\ndbc = [\"network.dbc\"]\n",
        "[future]\nunknown = 42\n",
    );

    fn channel() -> ChannelDefinition {
        ChannelDefinition {
            kind: ChannelKind::CanFd,
            bitrate: 500_000,
            data_bitrate: Some(2_000_000),
        }
    }

    #[test]
    fn channels_save_is_scoped_and_repeatable() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let path = a.path().join("canexus.toml");
        let other = b.path().join("canexus.toml");
        fs::write(&path, ORIGINAL).unwrap();
        fs::write(&other, ORIGINAL).unwrap();
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        let channels = BTreeMap::from([("Drive".to_owned(), channel())]);
        assert_eq!(
            edit.save_channels(&channels).unwrap(),
            WorkspaceSaveOutcome::Updated
        );
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# keep this comment"));
        assert_eq!(
            without_section(ORIGINAL, "channels").unwrap(),
            without_section(&updated, "channels").unwrap()
        );
        assert_eq!(parse_definition(&updated).unwrap().0.channels, channels);
        assert_eq!(
            edit.save_channels(&channels).unwrap(),
            WorkspaceSaveOutcome::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), updated);
        assert_eq!(fs::read_to_string(&other).unwrap(), ORIGINAL);
        assert_eq!(fs::read_dir(a.path()).unwrap().count(), 1);
        assert_eq!(
            edit.save_channels(&BTreeMap::new()).unwrap(),
            WorkspaceSaveOutcome::Updated
        );
        assert!(parse_definition(&fs::read_to_string(&path).unwrap())
            .unwrap()
            .0
            .channels
            .is_empty());
    }

    #[test]
    fn changing_one_rate_preserves_retained_channel_comments_and_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        let original = concat!(
            "\u{feff}schema_version = 1\n",
            "[project]\nname = 'ecu'\n",
            "# Z channel is intentionally first\n[channels.Z]\n",
            "type = 'can' # keep kind spelling\n",
            "bitrate  =  500_000 # nominal rate\n",
            "# untouched channel\n[channels.A]\n",
            "type = 'canfd'\nbitrate = 0x7a120\ndata_bitrate = 2_000_000\n",
        );
        fs::write(&path, original).unwrap();
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        let mut channels = parse_definition(original).unwrap().0.channels;
        channels.get_mut("Z").unwrap().bitrate = 250_000;
        assert_eq!(
            edit.save_channels(&channels).unwrap(),
            WorkspaceSaveOutcome::Updated
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            original.replace("500_000 # nominal rate", "250000 # nominal rate")
        );
    }

    #[test]
    fn inline_and_dotted_channels_support_add_update_and_remove() {
        for original in [
            concat!(
                "schema_version = 1\n",
                "channels = { A = { type = 'can', bitrate = 500000 } }\n",
                "[project]\nname = 'ecu'\n",
            ),
            concat!(
                "schema_version = 1\n",
                "channels.A.type = 'can'\nchannels.A.bitrate = 500000\n",
                "[project]\nname = 'ecu'\n",
            ),
            concat!(
                "schema_version = 1\n",
                "[project]\nname = 'ecu'\n",
                "[channels]\nA = { type = 'can', bitrate = 500000 }\n",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("canexus.toml");
            fs::write(&path, original).unwrap();
            let mut edit = WorkspaceEdit::open(&path).unwrap();
            let mut channels = parse_definition(original).unwrap().0.channels;
            channels.insert("A".into(), channel());
            channels.insert("B".into(), channel());
            assert_eq!(
                edit.save_channels(&channels).unwrap(),
                WorkspaceSaveOutcome::Updated
            );
            let updated = fs::read_to_string(&path).unwrap();
            assert_eq!(parse_definition(&updated).unwrap().0.channels, channels);
            assert_eq!(
                without_section(original, "channels").unwrap(),
                without_section(&updated, "channels").unwrap()
            );
            channels.remove("A");
            channels.get_mut("B").unwrap().kind = ChannelKind::Can;
            channels.get_mut("B").unwrap().data_bitrate = None;
            edit.save_channels(&channels).unwrap();
            assert_eq!(
                parse_definition(&fs::read_to_string(&path).unwrap())
                    .unwrap()
                    .0
                    .channels,
                channels
            );
        }
    }

    #[test]
    fn oversized_typed_draft_is_rejected_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        fs::write(&path, ORIGINAL).unwrap();
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        let channels = (0..=crate::MAX_CHANNELS)
            .map(|index| (format!("Bus{index}"), channel()))
            .collect();
        assert!(edit.save_channels(&channels).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);
    }

    #[test]
    fn invalid_or_unknown_channels_and_external_edits_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canexus.toml");
        fs::write(&path, ORIGINAL).unwrap();
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        let invalid = BTreeMap::from([("invalid name".to_owned(), channel())]);
        assert!(edit.save_channels(&invalid).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);

        let invalid_rate = BTreeMap::from([(
            "Bus".to_owned(),
            ChannelDefinition {
                bitrate: 0,
                ..channel()
            },
        )]);
        assert!(edit.save_channels(&invalid_rate).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);

        let unknown = ORIGINAL.replace("bitrate = 500000", "bitrate = 500000\nfuture = true");
        fs::write(&path, &unknown).unwrap();
        assert!(matches!(
            edit.save_channels(&BTreeMap::new()),
            Err(WorkspaceSaveError::Conflict)
        ));
        let mut edit = WorkspaceEdit::open(&path).unwrap();
        assert!(edit.save_channels(&BTreeMap::new()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), unknown);
    }
}
