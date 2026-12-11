//! User-local script selections and interpreter/editor paths.
//! This store never contains trust grants, live handles or auto-run flags.

use canexus_project::{ProjectKey, MAX_RESOURCES_PER_KIND, MAX_RESOURCE_LEN};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAX_BYTES: u64 = 512 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Preferences {
    pub enabled: Vec<String>,
    pub interpreter: String,
    pub editor: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: u32,
    project: String,
    preferences: Preferences,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn valid(value: &Preferences) -> bool {
    let path_valid = |path: &str| {
        path.len() <= 4096
            && !path.chars().any(char::is_control)
            && (path.is_empty() || Path::new(path).is_absolute())
    };
    value.enabled.len() <= MAX_RESOURCES_PER_KIND
        && value
            .enabled
            .iter()
            .all(|entry| !entry.is_empty() && entry.len() <= MAX_RESOURCE_LEN)
        && path_valid(&value.interpreter)
        && path_valid(&value.editor)
}

fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn location(dir: &Path, project: &Path) -> io::Result<(PathBuf, String)> {
    if !dir.is_absolute() || !project.is_absolute() {
        return Err(invalid("local preference paths must be absolute"));
    }
    let root = fs::canonicalize(
        project
            .parent()
            .ok_or_else(|| invalid("missing project root"))?,
    )?;
    let mut existing = dir;
    loop {
        match fs::symlink_metadata(existing) {
            Ok(metadata) => {
                if linked(&metadata) || !metadata.is_dir() {
                    return Err(invalid("invalid local preference directory"));
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                existing = existing
                    .parent()
                    .ok_or_else(|| invalid("invalid local directory"))?;
            }
            Err(error) => return Err(error),
        }
    }
    if fs::canonicalize(existing)?.starts_with(&root) {
        return Err(invalid(
            "script preferences must be outside the ECU project",
        ));
    }
    let key = ProjectKey::from_project_file(project)
        .map_err(|error| invalid(&format!("project identity: {error:?}")))?;
    let mut hash = 0xcbf29ce484222325u64;
    for byte in key.as_str().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Ok((dir.join(format!("{hash:016x}.json")), key.as_str().into()))
}

pub(super) fn load(dir: &Path, project: &Path) -> io::Result<Option<Preferences>> {
    let (path, key) = location(dir, project)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if linked(&metadata) || !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(invalid("invalid script preference file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("script preferences exceed byte limit"));
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if record.schema_version != 1 || record.project != key || !valid(&record.preferences) {
        return Err(invalid(
            "foreign, invalid or incompatible script preferences",
        ));
    }
    Ok(Some(record.preferences))
}

pub(super) fn save(dir: &Path, project: &Path, preferences: &Preferences) -> io::Result<()> {
    if !valid(preferences) {
        return Err(invalid(
            "invalid script preferences; executable paths must be absolute",
        ));
    }
    let (path, key) = location(dir, project)?;
    let previous = load(dir, project)?;
    if previous.as_ref() == Some(preferences) {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&Record {
        schema_version: 1,
        project: key,
        preferences: preferences.clone(),
    })
    .map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("script preferences exceed byte limit"));
    }
    fs::create_dir_all(dir)?;
    location(dir, project)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    // Refuse to overwrite a file changed since the first read.
    if load(dir, project)? != previous {
        return Err(invalid(
            "local script preferences changed; reopen the project",
        ));
    }
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_are_local_project_scoped_and_never_grants() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        let local = root.path().join("local");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let pa = a.join("canexus.toml");
        let pb = b.join("canexus.toml");
        fs::write(&pa, "project A").unwrap();
        fs::write(&pb, "project B").unwrap();
        let prefs = Preferences {
            enabled: vec!["a.py".into()],
            ..Preferences::default()
        };
        save(&local, &pa, &prefs).unwrap();
        assert_eq!(load(&local, &pa).unwrap(), Some(prefs.clone()));
        assert!(load(&local, &pb).unwrap().is_none());
        assert_eq!(fs::read_dir(&a).unwrap().count(), 1);
        assert!(save(&a.join("local"), &pa, &prefs).is_err());
        let (file, _) = location(&local, &pa).unwrap();
        let original = fs::read_to_string(&file).unwrap();
        assert!(!original.contains("approval"));
        fs::write(&file, "{}").unwrap();
        assert!(save(&local, &pa, &prefs).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{}");
    }
}
