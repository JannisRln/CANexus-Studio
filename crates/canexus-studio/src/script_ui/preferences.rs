//! User-local script selections and interpreter/editor paths.
//! Scripts of the project configuration run by default; this store only
//! remembers which ones this user switched off (DEV-DEC-076).

use canexus_project::{MAX_RESOURCES_PER_KIND, MAX_RESOURCE_LEN};
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

use crate::project_record::{self, invalid, Kind};

const FILE: Kind = Kind {
    name: "scripts",
    max_bytes: 512 * 1024,
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Preferences {
    pub disabled: Vec<String>,
    pub interpreter: String,
    pub editor: String,
}

fn valid(value: &Preferences) -> bool {
    let path_valid = |path: &str| {
        path.len() <= 4096
            && !path.chars().any(char::is_control)
            && (path.is_empty() || Path::new(path).is_absolute())
    };
    value.disabled.len() <= MAX_RESOURCES_PER_KIND
        && value
            .disabled
            .iter()
            .all(|entry| !entry.is_empty() && entry.len() <= MAX_RESOURCE_LEN)
        && path_valid(&value.interpreter)
        && path_valid(&value.editor)
}

pub(super) fn load(dir: &Path, project: &Path) -> io::Result<Option<Preferences>> {
    let found = project_record::load(dir, project, &FILE)?;
    if found.as_ref().is_some_and(|value| !valid(value)) {
        return Err(invalid("invalid script preferences"));
    }
    Ok(found)
}

pub(super) fn save(dir: &Path, project: &Path, preferences: &Preferences) -> io::Result<()> {
    if !valid(preferences) {
        return Err(invalid(
            "invalid script preferences; executable paths must be absolute",
        ));
    }
    project_record::save(dir, project, &FILE, preferences)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preferences_are_local_and_project_scoped() {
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
            disabled: vec!["a.py".into()],
            ..Preferences::default()
        };
        save(&local, &pa, &prefs).unwrap();
        assert_eq!(load(&local, &pa).unwrap(), Some(prefs.clone()));
        assert!(load(&local, &pb).unwrap().is_none());
        assert_eq!(fs::read_dir(&a).unwrap().count(), 1);
        assert!(save(&a.join("local"), &pa, &prefs).is_err());
        let file = fs::read_dir(&local).unwrap().next().unwrap().unwrap();
        let file = file.path();
        fs::write(&file, "{}").unwrap();
        assert!(save(&local, &pa, &prefs).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{}");
    }
}
