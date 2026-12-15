//! Machine-local logical channel mappings (DEV-029, REQ-HAL-008, REQ-PROJ-012).
//!
//! ECU projects only declare portable logical channels. Which concrete device
//! carries a channel is a per-user, per-machine choice and lives in one TOML
//! store file outside every project (DEV-DEC-020). Nothing here writes into a
//! project directory.
//!
//! # Authorization
//!
//! A mapping only says where a channel would be connected (CR-007). It never
//! authorizes transmission: TX is armed per session as defined by DEV-DEC-016.
//! [`LocalChannelMap::resolve`] never chooses a device for an unmapped channel.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{LoadedProject, MAX_CHANNELS, MAX_CHANNEL_NAME_LEN};

/// Store schema version written by this build.
pub const MAP_SCHEMA_VERSION: u32 = 1;
/// Largest accepted store file in bytes (1 MiB).
pub const MAX_MAP_FILE_BYTES: u64 = 1_048_576;
/// Largest number of projects in one store.
pub const MAX_MAPPED_PROJECTS: usize = 1024;
/// Longest accepted project key (absolute path) in bytes.
pub const MAX_PROJECT_KEY_LEN: usize = 4096;
/// Longest accepted backend identifier.
pub const MAX_BACKEND_LEN: usize = 32;
/// Longest accepted device or channel identifier.
pub const MAX_DEVICE_ID_LEN: usize = 128;

/// Distinguishes temp files of concurrent saves within one process.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Identity of one project location: its canonical absolute `canexus.toml` path.
///
/// A moved or cloned project has a different key and is therefore unmapped
/// until mapped again (DEV-DEC-020). The key is case-sensitive, also on
/// case-insensitive file systems: a differently cased path is a new identity
/// and stays unmapped (fail-safe). Paths that are not valid UTF-8 cannot be
/// mapped and yield [`MapError::InvalidKey`].
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ProjectKey(String);

impl ProjectKey {
    /// Builds the key for an absolute project file path.
    ///
    /// The parent directory is canonicalized on disk (resolving `..` and
    /// symlinked directories); the file name is kept as given. The path must
    /// be valid UTF-8 and at most [`MAX_PROJECT_KEY_LEN`] bytes.
    pub fn from_project_file(path: &Path) -> Result<Self, MapError> {
        let invalid = |message: &str| MapError::InvalidKey(message.to_owned());
        if !path.is_absolute() {
            return Err(invalid("project file path must be absolute"));
        }
        let name = match path.components().next_back() {
            Some(Component::Normal(name)) => name.to_owned(),
            _ => return Err(invalid("path must end with a file name")),
        };
        let parent = path
            .parent()
            .ok_or_else(|| invalid("path has no parent directory"))?;
        let canonical = fs::canonicalize(parent).map_err(|error| {
            MapError::InvalidKey(format!("cannot canonicalize project directory: {error}"))
        })?;
        Self::from_absolute_text(&strip_verbatim(canonical).join(name))
    }

    /// Builds the key for a loaded project.
    pub fn from_project(project: &LoadedProject) -> Result<Self, MapError> {
        Self::from_project_file(project.instance.project_file())
    }

    fn from_absolute_text(path: &Path) -> Result<Self, MapError> {
        let text = path
            .to_str()
            .ok_or_else(|| MapError::InvalidKey("path is not valid UTF-8".to_owned()))?;
        Self::from_text(text)
    }

    fn from_text(text: &str) -> Result<Self, MapError> {
        if text.is_empty() || text.len() > MAX_PROJECT_KEY_LEN || text.chars().any(char::is_control)
        {
            return Err(MapError::InvalidKey(
                "key is empty, too long or contains control characters".to_owned(),
            ));
        }
        Ok(Self(text.to_owned()))
    }

    /// The key text (the canonical absolute path).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Removes the Windows `\\?\` prefix only for simple drive-letter paths.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    if let Some(rest) = path.to_str().and_then(|t| t.strip_prefix(r"\\?\")) {
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return PathBuf::from(rest);
        }
    }
    path
}

/// A concrete device on this machine.
///
/// `backend` is a lowercase identifier such as `socketcan`, `pcan`, `vector`
/// or `virtual`; unknown backends are accepted so plugins can add their own.
/// Device and channel identifiers are compared case-sensitively. A selector
/// without a channel covers the whole device and therefore overlaps every
/// selector with the same backend and device.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct DeviceSelector {
    backend: String,
    device: String,
    channel: Option<String>,
}

impl DeviceSelector {
    /// Validates and creates a selector. `channel` is the optional
    /// channel index or name on a multi-channel device.
    pub fn new(backend: &str, device: &str, channel: Option<&str>) -> Result<Self, MapError> {
        let bad = |message: &str| MapError::InvalidSelector(message.to_owned());
        if backend.is_empty()
            || backend.len() > MAX_BACKEND_LEN
            || !backend
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return Err(bad("backend must be 1..=32 characters of [a-z0-9_-]"));
        }
        let ident_ok = |s: &str| {
            !s.is_empty() && s.len() <= MAX_DEVICE_ID_LEN && !s.chars().any(char::is_control)
        };
        if !ident_ok(device) {
            return Err(bad(
                "device identifier is empty, too long or has control characters",
            ));
        }
        if channel.is_some_and(|c| !ident_ok(c)) {
            return Err(bad(
                "channel identifier is empty, too long or has control characters",
            ));
        }
        Ok(Self {
            backend: backend.to_owned(),
            device: device.to_owned(),
            channel: channel.map(str::to_owned),
        })
    }

    /// True if both selectors could claim the same physical channel.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.backend == other.backend
            && self.device == other.device
            && (self.channel.is_none() || other.channel.is_none() || self.channel == other.channel)
    }

    /// Backend identifier.
    #[must_use]
    pub fn backend(&self) -> &str {
        &self.backend
    }

    /// Device identifier, for example `can0` or a PCAN handle.
    #[must_use]
    pub fn device(&self) -> &str {
        &self.device
    }

    /// Optional channel identifier on the device.
    #[must_use]
    pub fn channel(&self) -> Option<&str> {
        self.channel.as_deref()
    }
}

impl fmt::Display for DeviceSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.backend, self.device)?;
        if let Some(channel) = &self.channel {
            write!(f, "#{channel}")?;
        }
        Ok(())
    }
}

/// Failure to read, validate or write the local mapping store or its keys.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MapError {
    /// Reading or writing failed.
    Io {
        /// Underlying error class.
        kind: io::ErrorKind,
        /// Operating-system message.
        message: String,
    },
    /// The store exceeds [`MAX_MAP_FILE_BYTES`].
    TooLarge,
    /// The store is not valid UTF-8, not valid TOML or violates the schema.
    /// The file is left untouched.
    Corrupt {
        /// English explanation.
        message: String,
    },
    /// The store was written by a newer schema; refused, never rewritten.
    NewerSchema {
        /// Version found in the file.
        found: i64,
    },
    /// A project key is unusable.
    InvalidKey(String),
    /// A device selector is unusable.
    InvalidSelector(String),
    /// A logical channel name is unusable or a per-project limit is exceeded.
    InvalidChannel(String),
    /// A store limit would be exceeded.
    LimitExceeded(String),
}

impl fmt::Display for MapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { message, .. } => write!(f, "channel map I/O error: {message}"),
            Self::TooLarge => write!(f, "channel map exceeds {MAX_MAP_FILE_BYTES} bytes"),
            Self::Corrupt { message } => write!(f, "channel map is corrupt: {message}"),
            Self::NewerSchema { found } => write!(
                f,
                "channel map schema_version {found} is newer than the supported {MAP_SCHEMA_VERSION}"
            ),
            Self::InvalidKey(m) => write!(f, "invalid project key: {m}"),
            Self::InvalidSelector(m) => write!(f, "invalid device selector: {m}"),
            Self::InvalidChannel(m) => write!(f, "invalid logical channel: {m}"),
            Self::LimitExceeded(m) => write!(f, "channel map limit exceeded: {m}"),
        }
    }
}

impl std::error::Error for MapError {}

fn io_error(error: &io::Error) -> MapError {
    MapError::Io {
        kind: error.kind(),
        message: error.to_string(),
    }
}

/// Resolution state of one logical channel (or stale entry).
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ChannelState {
    /// Exactly one mapping, not shared with another channel of this project.
    Mapped(DeviceSelector),
    /// No mapping. No device is ever chosen automatically (CR-007).
    Unmapped,
    /// The store maps this logical channel, but the project does not declare it.
    /// The entry is reported and kept, never deleted automatically.
    MappingRefersToUnknownChannel(DeviceSelector),
    /// Several logical channels of the project map to the same device
    /// selector; none of them is usable until the user resolves the clash.
    Ambiguous {
        /// The contested selector.
        selector: DeviceSelector,
        /// All logical channels using it, sorted by name.
        channels: Vec<String>,
    },
}

/// One row of a resolution report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedChannel {
    /// Logical channel name.
    pub name: String,
    /// Its state.
    pub state: ChannelState,
}

/// Mappings of one project: logical channel name to device.
type ChannelEntries = BTreeMap<String, DeviceSelector>;

/// Per-user store of logical channel mappings, keyed by [`ProjectKey`].
///
/// File format (`schema_version = 1`):
///
/// ```toml
/// schema_version = 1
/// [projects."/abs/path/canexus.toml"]
/// name = "Engine ECU"          # informational label only, not identity
/// [projects."/abs/path/canexus.toml".channels.CAN1]
/// backend = "socketcan"
/// device = "can0"
/// ```
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocalChannelMap {
    projects: BTreeMap<ProjectKey, ProjectMap>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ProjectMap {
    label: Option<String>,
    channels: ChannelEntries,
}

impl LocalChannelMap {
    /// Creates an empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads the store. A missing file is an empty map; every other problem is
    /// a typed error and nothing is modified. Only regular files are read.
    ///
    /// The metadata checks avoid opening ordinary non-file targets such as
    /// directories or pipes, but are not an atomic filesystem sandbox.
    pub fn load(path: &Path) -> Result<Self, MapError> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(error) => return Err(io_error(&error)),
        };
        check_store_metadata(&metadata)?;
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(error) => return Err(io_error(&error)),
        };
        check_store_metadata(&file.metadata().map_err(|error| io_error(&error))?)?;
        let mut bytes = Vec::new();
        file.take(MAX_MAP_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| io_error(&error))?;
        if bytes.len() as u64 > MAX_MAP_FILE_BYTES {
            return Err(MapError::TooLarge);
        }
        let text = String::from_utf8(bytes).map_err(|_| MapError::Corrupt {
            message: "not valid UTF-8".to_owned(),
        })?;
        Self::parse(&text)
    }

    fn parse(text: &str) -> Result<Self, MapError> {
        let corrupt = |message: String| MapError::Corrupt { message };
        let root: toml::Table = text
            .parse()
            .map_err(|e: toml::de::Error| corrupt(e.to_string()))?;
        match root.get("schema_version") {
            Some(toml::Value::Integer(v)) if *v == i64::from(MAP_SCHEMA_VERSION) => {}
            Some(toml::Value::Integer(v)) if *v > i64::from(MAP_SCHEMA_VERSION) => {
                return Err(MapError::NewerSchema { found: *v });
            }
            _ => return Err(corrupt("missing or invalid schema_version".to_owned())),
        }
        if let Some(key) = root
            .keys()
            .find(|k| *k != "schema_version" && *k != "projects")
        {
            return Err(corrupt(format!("unknown key `{key}`")));
        }
        let mut map = Self::new();
        let Some(projects) = root.get("projects") else {
            return Ok(map);
        };
        let projects = projects
            .as_table()
            .ok_or_else(|| corrupt("`projects` must be a table".to_owned()))?;
        if projects.len() > MAX_MAPPED_PROJECTS {
            return Err(corrupt("too many projects".to_owned()));
        }
        for (key_text, value) in projects {
            let key = ProjectKey::from_text(key_text).map_err(|e| corrupt(e.to_string()))?;
            let table = value
                .as_table()
                .ok_or_else(|| corrupt(format!("projects.`{key_text}` must be a table")))?;
            let mut entry = ProjectMap::default();
            for (name, value) in table {
                match (name.as_str(), value) {
                    ("name", toml::Value::String(label)) if label.len() <= 256 => {
                        entry.label = Some(label.clone());
                    }
                    ("channels", toml::Value::Table(channels)) => {
                        for (channel, selector) in channels {
                            check_channel_name(channel).map_err(|e| corrupt(e.to_string()))?;
                            if entry.channels.len() >= MAX_CHANNELS {
                                return Err(corrupt(format!("more than {MAX_CHANNELS} channels")));
                            }
                            entry.channels.insert(
                                channel.clone(),
                                parse_selector(selector).map_err(|e| corrupt(e.to_string()))?,
                            );
                        }
                    }
                    _ => return Err(corrupt(format!("invalid entry `{name}` in `{key_text}`"))),
                }
            }
            map.projects.insert(key, entry);
        }
        Ok(map)
    }

    fn render(&self) -> String {
        let mut out = format!("schema_version = {MAP_SCHEMA_VERSION}\n");
        for (key, project) in &self.projects {
            out.push_str("\n[projects.");
            quote(&mut out, key.as_str());
            out.push_str("]\n");
            if let Some(label) = &project.label {
                out.push_str("name = ");
                quote(&mut out, label);
                out.push('\n');
            }
            for (channel, selector) in &project.channels {
                out.push_str("\n[projects.");
                quote(&mut out, key.as_str());
                out.push_str(".channels.");
                quote(&mut out, channel);
                out.push_str("]\nbackend = ");
                quote(&mut out, selector.backend());
                out.push_str("\ndevice = ");
                quote(&mut out, selector.device());
                out.push('\n');
                if let Some(channel_id) = selector.channel() {
                    out.push_str("channel = ");
                    quote(&mut out, channel_id);
                    out.push('\n');
                }
            }
        }
        out
    }

    /// Writes the store atomically: temp file in the same directory, flush,
    /// rename over the target, then a best-effort directory sync on Unix.
    /// Parent directories are created.
    ///
    /// An existing store that is unreadable, corrupt or from a newer schema is
    /// never overwritten: the corresponding error is returned instead.
    ///
    /// The temp name is unique per call (process id, counter and clock), and a
    /// call only ever removes a temp file it created itself. Concurrent saves
    /// never corrupt the file, but read-modify-write cycles are last-writer-wins:
    /// there is no cross-process lock (DEV-DEC-020). A symlinked store path is
    /// replaced by the new file, not followed.
    pub fn save(&self, path: &Path) -> Result<(), MapError> {
        Self::load(path)?;
        let text = self.render();
        if text.len() as u64 > MAX_MAP_FILE_BYTES {
            return Err(MapError::TooLarge);
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| MapError::InvalidKey("store path needs a UTF-8 file name".to_owned()))?;
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        fs::create_dir_all(dir).map_err(|e| io_error(&e))?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let temp = dir.join(format!(
            ".{file_name}.{}.{}.{nonce:x}.tmp",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // `create_new` fails if the name exists, so a temp is removed only if
        // this call created it.
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|e| io_error(&e))?;
        let written = (|| {
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, path)
        })();
        if let Err(error) = written {
            let _ = fs::remove_file(&temp);
            return Err(io_error(&error));
        }
        #[cfg(unix)]
        if let Ok(directory) = fs::File::open(dir) {
            let _ = directory.sync_all();
        }
        Ok(())
    }

    /// Sets (or replaces) the mapping of `channel` in `project`. `label` is an
    /// optional informational project name (not part of the identity).
    /// A rejected change leaves the complete map unchanged.
    pub fn set_mapping(
        &mut self,
        project: &ProjectKey,
        label: Option<&str>,
        channel: &str,
        selector: DeviceSelector,
    ) -> Result<(), MapError> {
        check_channel_name(channel)?;
        let project_existed = self.projects.contains_key(project);
        if !project_existed && self.projects.len() >= MAX_MAPPED_PROJECTS {
            return Err(MapError::LimitExceeded("too many projects".to_owned()));
        }
        let entry = self.projects.entry(project.clone()).or_default();
        if !entry.channels.contains_key(channel) && entry.channels.len() >= MAX_CHANNELS {
            return Err(MapError::LimitExceeded(format!(
                "more than {MAX_CHANNELS} channels"
            )));
        }
        let previous_label = entry.label.clone();
        if let Some(label) = label.filter(|l| l.len() <= 256 && !l.chars().any(char::is_control)) {
            entry.label = Some(label.to_owned());
        }
        let previous = entry.channels.insert(channel.to_owned(), selector);
        if self.render().len() as u64 > MAX_MAP_FILE_BYTES {
            let entry = self.projects.entry(project.clone()).or_default();
            entry.label = previous_label;
            match previous {
                Some(old) => entry.channels.insert(channel.to_owned(), old),
                None => entry.channels.remove(channel),
            };
            if !project_existed {
                self.projects.remove(project);
            }
            return Err(MapError::TooLarge);
        }
        Ok(())
    }

    /// Removes one mapping; returns whether it existed. A project is dropped
    /// when its final mapping is removed. Missing mappings leave the map unchanged.
    pub fn remove_mapping(&mut self, project: &ProjectKey, channel: &str) -> bool {
        let Some(entry) = self.projects.get_mut(project) else {
            return false;
        };
        let removed = entry.channels.remove(channel).is_some();
        if removed && entry.channels.is_empty() {
            self.projects.remove(project);
        }
        removed
    }

    /// Resolves the declared logical channels of `project`.
    ///
    /// The key is derived from the project's own file path, so a mismatched
    /// key and project cannot be passed. Declared channels come first in name
    /// order, then stale entries. Only an explicit mapping ever yields a
    /// device; an unmapped channel stays [`ChannelState::Unmapped`] even if
    /// exactly one device exists (CR-007).
    ///
    /// Two channels are [`ChannelState::Ambiguous`] if their selectors overlap
    /// (see [`DeviceSelector::overlaps`]).
    ///
    /// A mapping is not a transmit authorization: TX needs the per-session
    /// arming and confirmation of DEV-DEC-016 regardless of this result.
    pub fn resolve(&self, project: &LoadedProject) -> Result<Vec<ResolvedChannel>, MapError> {
        let key = ProjectKey::from_project(project)?;
        let empty = ChannelEntries::new();
        let entries = self.projects.get(&key).map_or(&empty, |p| &p.channels);
        let declared = &project.definition.channels;
        let mut rows = Vec::new();
        for name in declared.keys() {
            let state = match entries.get(name) {
                None => ChannelState::Unmapped,
                Some(selector) => {
                    let mut channels: Vec<String> = entries
                        .iter()
                        .filter(|(other, s)| declared.contains_key(*other) && selector.overlaps(s))
                        .map(|(other, _)| other.clone())
                        .collect();
                    channels.sort();
                    if channels.len() > 1 {
                        ChannelState::Ambiguous {
                            selector: selector.clone(),
                            channels,
                        }
                    } else {
                        ChannelState::Mapped(selector.clone())
                    }
                }
            };
            rows.push(ResolvedChannel {
                name: name.clone(),
                state,
            });
        }
        for (name, selector) in entries {
            if !declared.contains_key(name) {
                rows.push(ResolvedChannel {
                    name: name.clone(),
                    state: ChannelState::MappingRefersToUnknownChannel(selector.clone()),
                });
            }
        }
        Ok(rows)
    }
}

fn check_store_metadata(metadata: &fs::Metadata) -> Result<(), MapError> {
    if !metadata.is_file() {
        return Err(MapError::Io {
            kind: io::ErrorKind::InvalidInput,
            message: "channel map is not a regular file".to_owned(),
        });
    }
    if metadata.len() > MAX_MAP_FILE_BYTES {
        return Err(MapError::TooLarge);
    }
    Ok(())
}

fn check_channel_name(name: &str) -> Result<(), MapError> {
    if name.is_empty() || name.len() > MAX_CHANNEL_NAME_LEN || name.chars().any(char::is_control) {
        return Err(MapError::InvalidChannel(
            "name is empty, too long or has control characters".to_owned(),
        ));
    }
    Ok(())
}

fn parse_selector(value: &toml::Value) -> Result<DeviceSelector, MapError> {
    let bad = |m: &str| MapError::InvalidSelector(m.to_owned());
    let table = value
        .as_table()
        .ok_or_else(|| bad("mapping must be a table"))?;
    if let Some(key) = table
        .keys()
        .find(|k| !matches!(k.as_str(), "backend" | "device" | "channel"))
    {
        return Err(MapError::InvalidSelector(format!("unknown key `{key}`")));
    }
    let text = |key: &str| match table.get(key) {
        Some(toml::Value::String(s)) => Ok(Some(s.as_str())),
        None => Ok(None),
        Some(_) => Err(MapError::InvalidSelector(format!(
            "`{key}` must be a string"
        ))),
    };
    DeviceSelector::new(
        text("backend")?.ok_or_else(|| bad("missing `backend`"))?,
        text("device")?.ok_or_else(|| bad("missing `device`"))?,
        text("channel")?,
    )
}

fn quote(out: &mut String, text: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_change_preserves_existing_label_only_project() {
        let target = ProjectKey::from_text("/fixture/target/canexus.toml").unwrap();
        let mut map = LocalChannelMap::new();
        map.projects.insert(
            target.clone(),
            ProjectMap {
                label: Some("original".to_owned()),
                channels: ChannelEntries::new(),
            },
        );

        // Fill the serialized store with valid, label-free project entries.
        // Their ASCII keys contain no characters requiring TOML escaping.
        let overhead = "\n[projects.\"".len() + "\"]\n".len();
        let mut remaining = MAX_MAP_FILE_BYTES as usize - map.render().len();
        for index in 0..MAX_MAPPED_PROJECTS - 1 {
            let prefix = format!("/fixture/{index}/");
            if remaining < overhead + prefix.len() {
                break;
            }
            let length = (remaining - overhead).min(MAX_PROJECT_KEY_LEN);
            let name = format!("{prefix}{}", "x".repeat(length - prefix.len()));
            let key = ProjectKey::from_text(&name).unwrap();
            map.projects.insert(key, ProjectMap::default());
            remaining -= overhead + length;
        }

        let serialized = map.render();
        assert_eq!(serialized.len(), MAX_MAP_FILE_BYTES as usize - remaining);
        assert!(remaining < 64);
        assert_eq!(LocalChannelMap::parse(&serialized).unwrap(), map);
        let before = map.clone();
        let selector = DeviceSelector::new("virtual", "v0", None).unwrap();

        assert_eq!(
            map.set_mapping(&target, Some("changed"), "CAN1", selector),
            Err(MapError::TooLarge)
        );
        assert_eq!(map, before);
        assert_eq!(map.render(), serialized);
    }

    #[test]
    fn removing_missing_mapping_preserves_label_only_project() {
        let target = ProjectKey::from_text("/fixture/canexus.toml").unwrap();
        let mut map = LocalChannelMap::new();
        map.projects.insert(
            target.clone(),
            ProjectMap {
                label: Some("original".to_owned()),
                channels: ChannelEntries::new(),
            },
        );
        let before = map.clone();
        assert!(!map.remove_mapping(&target, "CAN1"));
        assert_eq!(map, before);

        let selector = DeviceSelector::new("virtual", "v0", None).unwrap();
        map.set_mapping(&target, None, "CAN1", selector).unwrap();
        assert!(map.remove_mapping(&target, "CAN1"));
        assert!(map.projects.is_empty());
    }
}
