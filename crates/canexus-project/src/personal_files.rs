//! Files of the personal view: `canexus/local/pages/<page>.toml` in the
//! project folder, which ignores itself in Git, or a folder of the user
//! profile when the project folder is read-only (ADR-015).
//!
//! A project folder may come from someone else. Nothing with a meaning for
//! permissions, hardware or safety is read here, and [`PersonalView::apply`]
//! takes only settings that a widget kind declares as personal.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::page_storage::directory;
use crate::personal::{PersonalPage, PersonalView};
use crate::places::{Place, Side};
use crate::workspace::{valid_id, MAX_WORKSPACE_PAGES, MAX_WORKSPACE_WIDGETS};
use crate::{input, read_project_text, valid_page_name, LoadError};

const LOCAL: &str = "canexus/local";
const PAGES: &str = "canexus/local/pages";
const SCHEMA_VERSION: u32 = 1;
const MAX_SETTINGS: usize = 512;
const HEADER: &str =
    "# Personal view of this page. Not in Git; delete the file to get the default.\n";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    places: BTreeMap<String, StoredPlace>,
    /// JSON values by path; an empty text is a setting that is absent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    settings: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredPlace {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    beside: Option<String>,
    side: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    share: u16,
    order: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window: Option<[u32; 2]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    minimized: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // Signature required by serde.
fn is_zero(value: &u16) -> bool {
    *value == 0
}

fn invalid(message: &str) -> LoadError {
    LoadError::Schema {
        key_path: "personal view".into(),
        message: message.into(),
    }
}

fn failed(path: &Path, error: &io::Error) -> LoadError {
    LoadError::Io {
        kind: error.kind(),
        message: format!("{}: {error}", path.display()),
    }
}

fn decode(text: &str) -> Result<PersonalPage, LoadError> {
    let file: File = toml::from_str(text).map_err(|error| invalid(error.message()))?;
    if file.schema_version != SCHEMA_VERSION {
        return Err(invalid("unsupported version"));
    }
    if file.places.len() > MAX_WORKSPACE_WIDGETS
        || file.settings.len() > MAX_WORKSPACE_WIDGETS
        || file.settings.values().any(|set| set.len() > MAX_SETTINGS)
        || !file
            .places
            .keys()
            .chain(file.settings.keys())
            .all(|id| valid_id(id))
    {
        return Err(invalid("too many or invalid entries"));
    }
    let places = file
        .places
        .into_iter()
        .map(|(id, place)| {
            let side = Side::ALL
                .iter()
                .find(|(_, name)| *name == place.side)
                .map(|(side, _)| *side)
                .ok_or_else(|| invalid("unknown side"))?;
            let place = Place {
                beside: place.beside,
                side,
                share: if side == Side::Tab {
                    0
                } else {
                    place.share.clamp(1, 999)
                },
                order: place.order,
                window: place.window.map(|size| size.map(|n| n.clamp(64, 16_384))),
                minimized: place.minimized,
            };
            Ok((id, place))
        })
        .collect::<Result<_, LoadError>>()?;
    let settings = file
        .settings
        .into_iter()
        .map(|(id, set)| {
            let set = set
                .into_iter()
                .map(|(path, value)| (path, (!value.is_empty()).then_some(value)))
                .collect();
            (id, set)
        })
        .collect();
    Ok(PersonalPage {
        window: file.window,
        places,
        settings,
    })
}

fn encode(page: &PersonalPage) -> Result<String, LoadError> {
    let places = page
        .places
        .iter()
        .map(|(id, place)| {
            let side = Side::ALL
                .iter()
                .find(|(side, _)| *side == place.side)
                .map_or("tab", |(_, name)| name);
            let stored = StoredPlace {
                beside: place.beside.clone(),
                side: side.into(),
                share: place.share,
                order: place.order,
                window: place.window,
                minimized: place.minimized,
            };
            (id.clone(), stored)
        })
        .collect();
    let settings = page
        .settings
        .iter()
        .map(|(id, set)| {
            let set = set
                .iter()
                .map(|(path, value)| (path.clone(), value.clone().unwrap_or_default()))
                .collect();
            (id.clone(), set)
        })
        .collect();
    let file = File {
        schema_version: SCHEMA_VERSION,
        window: page.window,
        places,
        settings,
    };
    let text = toml::to_string(&file).map_err(|error| invalid(&error.to_string()))?;
    Ok(format!("{HEADER}{text}"))
}

/// Folder in the user profile for one checkout.
fn profile_directory(project: &Path, profile: &Path) -> PathBuf {
    let digest = Sha256::digest(project.as_os_str().as_encoded_bytes());
    let name: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    profile.join(name)
}

/// The folder if it exists and is a real one.
fn existing(path: PathBuf) -> Result<Option<PathBuf>, LoadError> {
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(&path, &error)),
        Ok(metadata) if input::is_link(&metadata) || !metadata.is_dir() => {
            Err(invalid("expected a real, non-linked folder"))
        }
        Ok(_) => Ok(Some(path)),
    }
}

fn page_name(path: &Path) -> Option<&str> {
    (path.extension()? == "toml")
        .then(|| path.file_stem()?.to_str())
        .flatten()
        .filter(|name| valid_page_name(name))
}

impl PersonalView {
    /// Reads the personal view of a project. `profile` is the folder of the
    /// user profile for projects whose folder is read-only.
    ///
    /// Files that cannot be read are left out and named: the default is shown
    /// then, and the project still opens.
    #[must_use]
    pub fn load(project: &Path, profile: Option<&Path>) -> (Self, Vec<String>) {
        let mut problems = Vec::new();
        let mut found = Self::default();
        let folder = match profile {
            Some(profile) => existing(profile_directory(project, profile)),
            None => Ok(None),
        };
        let folder = folder.and_then(|folder| match folder {
            Some(folder) => Ok(Some(folder)),
            None => directory(project, PAGES, false),
        });
        let entries = match folder {
            Ok(Some(folder)) => fs::read_dir(&folder).map_err(|error| failed(&folder, &error)),
            Ok(None) => return (found, problems),
            Err(error) => Err(error),
        };
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => {
                problems.push(error.to_string());
                return (found, problems);
            }
        };
        // More files than pages can be left from other branches.
        for entry in entries.take(8 * MAX_WORKSPACE_PAGES).flatten() {
            let path = entry.path();
            let Some(name) = page_name(&path) else {
                continue;
            };
            match read_project_text(&path).and_then(|text| decode(&text)) {
                Ok(page) if page.is_empty() => {}
                Ok(page) => {
                    found.pages.insert(name.to_owned(), page);
                }
                Err(error) => problems.push(format!("{}: {error}", path.display())),
            }
        }
        (found, problems)
    }

    /// Writes the pages that differ from `stored`, the view that was read or
    /// written before.
    ///
    /// # Errors
    /// Returns an error if a file could not be written, or if it exists but
    /// is not a personal view that this version can read.
    pub fn save(
        &self,
        project: &Path,
        profile: Option<&Path>,
        stored: &Self,
    ) -> Result<(), LoadError> {
        if self == stored {
            return Ok(());
        }
        let read_only = |error: &LoadError| {
            matches!(
                error,
                LoadError::Io {
                    kind: io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem,
                    ..
                }
            )
        };
        let fallback = profile.map(|profile| profile_directory(project, profile));
        let used = match &fallback {
            Some(folder) => existing(folder.clone())?.is_some(),
            None => false,
        };
        match self.save_in_project(project, if used { None } else { Some(stored) }) {
            Ok(()) => {
                // The project folder counts again.
                if let Some(folder) = fallback.and_then(|path| existing(path).ok().flatten()) {
                    remove_pages(&folder);
                }
                Ok(())
            }
            Err(error) if read_only(&error) => {
                let Some(folder) = fallback else {
                    return Err(error);
                };
                fs::create_dir_all(&folder).map_err(|error| failed(&folder, &error))?;
                self.write_pages(&folder, used.then_some(stored))
            }
            Err(error) => Err(error),
        }
    }

    /// Writes all pages without a `stored` view.
    fn save_in_project(&self, project: &Path, stored: Option<&Self>) -> Result<(), LoadError> {
        let new = directory(project, PAGES, false)?.is_none();
        if new && self.is_empty() {
            return Ok(());
        }
        if new {
            // Before any other file, so that Git never sees one.
            let local = directory(project, LOCAL, true)?
                .ok_or_else(|| invalid("personal folder unavailable"))?;
            let ignore = local.join(".gitignore");
            if fs::symlink_metadata(&ignore).is_err() {
                write(
                    &ignore,
                    "# Personal settings, never part of the project.\n*\n",
                )?;
            }
        }
        let folder = directory(project, PAGES, true)?
            .ok_or_else(|| invalid("personal folder unavailable"))?;
        self.write_pages(&folder, stored.filter(|_| !new))
    }

    fn write_pages(&self, folder: &Path, stored: Option<&Self>) -> Result<(), LoadError> {
        let old = |name: &String| stored.and_then(|stored| stored.pages.get(name));
        for (name, page) in &self.pages {
            if valid_page_name(name) && old(name) != Some(page) {
                let path = folder.join(format!("{name}.toml"));
                replaceable(&path)?;
                write(&path, &encode(page)?)?;
            }
        }
        for name in stored.into_iter().flat_map(|stored| stored.pages.keys()) {
            if valid_page_name(name) && !self.pages.contains_key(name) {
                let path = folder.join(format!("{name}.toml"));
                if replaceable(&path)? {
                    fs::remove_file(&path).map_err(|error| failed(&path, &error))?;
                }
            }
        }
        Ok(())
    }
}

/// Whether the file exists; an error if it is not one of ours.
fn replaceable(path: &Path) -> Result<bool, LoadError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(failed(path, &error)),
        Ok(_) => read_project_text(path)
            .and_then(|text| decode(&text))
            .map(|_| true)
            .map_err(|error| {
                invalid(&format!(
                    "{} is not overwritten, delete it to continue: {error}",
                    path.display()
                ))
            }),
    }
}

fn write(path: &Path, text: &str) -> Result<(), LoadError> {
    let folder = path.parent().unwrap_or(path);
    let run = || -> io::Result<()> {
        let mut temp = tempfile::NamedTempFile::new_in(folder)?;
        temp.write_all(text.as_bytes())?;
        temp.persist(path).map_err(|error| error.error)?;
        Ok(())
    };
    run().map_err(|error| failed(path, &error))
}

fn remove_pages(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if page_name(&entry.path()).is_some() {
            let _ = fs::remove_file(entry.path());
        }
    }
    let _ = fs::remove_dir(folder);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(width: &str) -> PersonalView {
        let place = |beside: Option<&str>, side, window| Place {
            beside: beside.map(str::to_owned),
            side,
            share: if side == Side::Tab { 0 } else { 280 },
            order: -1000,
            window,
            minimized: false,
        };
        let page = PersonalPage {
            window: Some(true),
            places: [
                ("a".to_owned(), place(Some("b"), Side::Left, None)),
                ("b".to_owned(), place(None, Side::Tab, Some([640, 480]))),
            ]
            .into(),
            settings: [(
                "a".to_owned(),
                [
                    ("columns.width".to_owned(), Some(width.to_owned())),
                    ("sort".to_owned(), None),
                    (
                        "filter".to_owned(),
                        Some(r#"["it's",{"x":"\\"}]"#.to_owned()),
                    ),
                ]
                .into(),
            )]
            .into(),
        };
        PersonalView {
            pages: [("main".to_owned(), page)].into(),
        }
    }

    fn project(root: &Path) -> PathBuf {
        let file = root.join("canexus.toml");
        fs::write(&file, "schema_version = 1\n[project]\nname = \"ECU\"\n").unwrap();
        file
    }

    #[test]
    fn nothing_is_created_without_a_difference_and_git_ignores_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = project(dir.path());
        let none = PersonalView::default();
        none.save(&file, None, &none).unwrap();
        assert!(!dir.path().join("canexus").exists());

        let first = view("90.5");
        first.save(&file, None, &none).unwrap();
        assert_eq!(PersonalView::load(&file, None), (first.clone(), vec![]));
        let ignore = fs::read_to_string(dir.path().join(LOCAL).join(".gitignore")).unwrap();
        assert!(ignore.lines().any(|line| line == "*"));

        view("91").save(&file, None, &first).unwrap();
        assert_eq!(PersonalView::load(&file, None).0, view("91"));
        none.save(&file, None, &view("91")).unwrap();
        assert!(!dir.path().join(PAGES).join("main.toml").exists());
    }

    #[test]
    fn an_unreadable_file_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = project(dir.path());
        let folder = dir.path().join(PAGES);
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("main.toml");
        for text in [
            "schema_version = 2\n",
            "<<<<<<< HEAD\n",
            "schema_version = 1\nother = 1\n",
        ] {
            fs::write(&path, text).unwrap();
            let (found, problems) = PersonalView::load(&file, None);
            assert!(found.is_empty() && problems.len() == 1, "{text}");
            assert!(view("1").save(&file, None, &found).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let file = project(dir.path());
        fs::create_dir(dir.path().join("canexus")).unwrap();
        std::os::unix::fs::symlink(other.path(), dir.path().join(LOCAL)).unwrap();
        let none = PersonalView::default();
        assert!(view("1").save(&file, None, &none).is_err());
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
        assert_eq!(PersonalView::load(&file, None).1.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_project_uses_the_user_profile() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let file = project(dir.path());
        let mode = |mode| fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode));
        mode(0o555).unwrap();
        if fs::write(dir.path().join("probe"), "").is_ok() {
            // The super user may write everywhere.
            mode(0o755).unwrap();
            return;
        }
        let none = PersonalView::default();
        view("1").save(&file, Some(profile.path()), &none).unwrap();
        assert_eq!(PersonalView::load(&file, Some(profile.path())).0, view("1"));
        // Writable again: the project folder is used and the copy is gone.
        mode(0o755).unwrap();
        view("2")
            .save(&file, Some(profile.path()), &view("1"))
            .unwrap();
        assert_eq!(PersonalView::load(&file, Some(profile.path())).0, view("2"));
        assert!(dir.path().join(PAGES).join("main.toml").exists());
        assert_eq!(fs::read_dir(profile.path()).unwrap().count(), 0);
    }
}
