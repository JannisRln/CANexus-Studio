//! Small files with the settings of this user for one project, such as the
//! scripts that are switched off or the favorite signals. They are kept in the
//! state directory of the user, never in the project.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use canexus_project::ProjectKey;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

/// One kind of file.
pub(crate) struct Kind {
    /// Part of the file name.
    pub(crate) name: &'static str,
    pub(crate) max_bytes: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<T> {
    schema_version: u32,
    project: String,
    preferences: T,
}

pub(crate) fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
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

fn location(dir: &Path, project: &Path, kind: &Kind) -> io::Result<(PathBuf, String)> {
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
        return Err(invalid("local preferences must be outside the ECU project"));
    }
    let key = ProjectKey::from_project_file(project)
        .map_err(|error| invalid(&format!("project identity: {error:?}")))?;
    let mut hash = 0xcbf29ce484222325u64;
    for byte in key.as_str().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Ok((
        dir.join(format!("{hash:016x}.{}.json", kind.name)),
        key.as_str().into(),
    ))
}

pub(crate) fn load<T: DeserializeOwned>(
    dir: &Path,
    project: &Path,
    kind: &Kind,
) -> io::Result<Option<T>> {
    let (path, key) = location(dir, project, kind)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if linked(&metadata) || !metadata.is_file() || metadata.len() > kind.max_bytes {
        return Err(invalid("invalid local preference file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)?
        .take(kind.max_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > kind.max_bytes {
        return Err(invalid("local preferences exceed byte limit"));
    }
    let record: Record<T> = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if record.schema_version != 1 || record.project != key {
        return Err(invalid("foreign or incompatible local preferences"));
    }
    Ok(Some(record.preferences))
}

/// Replaces the file unless its content is `value` already.
pub(crate) fn save<T>(dir: &Path, project: &Path, kind: &Kind, value: &T) -> io::Result<()>
where
    T: Serialize + DeserializeOwned + PartialEq,
{
    let (path, key) = location(dir, project, kind)?;
    let previous = load(dir, project, kind)?;
    if previous.as_ref() == Some(value) {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&Record {
        schema_version: 1,
        project: key,
        preferences: value,
    })
    .map_err(io::Error::other)?;
    if bytes.len() as u64 > kind.max_bytes {
        return Err(invalid("local preferences exceed byte limit"));
    }
    fs::create_dir_all(dir)?;
    location(dir, project, kind)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    // Refuse to overwrite a file changed since the first read.
    if load(dir, project, kind)? != previous {
        return Err(invalid("local preferences changed; reopen the project"));
    }
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}
