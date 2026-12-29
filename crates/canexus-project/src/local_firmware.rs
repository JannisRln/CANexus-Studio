//! Firmware files of one computer: `canexus/local/firmware.toml` (ADR-015).
//!
//! The project names the ELF of an ECU by a default path. Everybody builds in
//! a folder of their own, so a person can say where this computer has the file
//! instead. Only the place is personal. Settings, signals and recordings keep
//! naming the path of the project, and every check of the ECU's firmware uses
//! the contents of the file that is really read.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    expression,
    page_storage::directory,
    personal_files::{existing_file, local_folder, write, LOCAL},
    read_project_text, Diagnostic, DiagnosticCode, LoadError, ProjectInstance, Severity,
    MAX_RESOURCES_PER_KIND, MAX_RESOURCE_LEN,
};

const FILE: &str = "firmware.toml";
/// The file, as problems name it.
const NAME: &str = "canexus/local/firmware.toml";
const SCHEMA_VERSION: u32 = 1;
const HEADER: &str = "# Where this computer has the firmware files. Not in Git; without an entry the\n# path of the project is used.\n";

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    /// Path on this computer by the path in the project.
    #[serde(default)]
    elf: BTreeMap<String, String>,
}

/// ELF files that this computer has at another place than the project says.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LocalFirmware(BTreeMap<String, String>);

fn decode(text: &str) -> Result<LocalFirmware, String> {
    let file: File = toml::from_str(text).map_err(|error| error.message().to_owned())?;
    if file.schema_version != SCHEMA_VERSION {
        return Err("unsupported version".into());
    }
    if file.elf.len() > MAX_RESOURCES_PER_KIND
        || file
            .elf
            .iter()
            .any(|(from, to)| from.len() > MAX_RESOURCE_LEN || !usable(to))
    {
        return Err("too many or invalid entries".into());
    }
    Ok(LocalFirmware(file.elf))
}

fn usable(path: &str) -> bool {
    !path.trim().is_empty() && path.len() <= 4 * MAX_RESOURCE_LEN && !path.contains('\0')
}

fn read(project: &Path) -> Result<LocalFirmware, String> {
    let Some(folder) = directory(project, LOCAL, false).map_err(|error| error.to_string())? else {
        return Ok(LocalFirmware::default());
    };
    let path = folder.join(FILE);
    if !existing_file(&path).map_err(|error| error.to_string())? {
        return Ok(LocalFirmware::default());
    }
    decode(&read_project_text(&path).map_err(|error| error.to_string())?)
}

fn warning(message: String) -> Diagnostic {
    Diagnostic::new(
        Severity::Warning,
        DiagnosticCode::LocalFirmware,
        NAME,
        message,
    )
}

impl LocalFirmware {
    /// Reads the file of a project. One that cannot be read is named and the
    /// paths of the project are used, so that the project still opens.
    pub(crate) fn load(project: &Path) -> (Self, Vec<Diagnostic>) {
        match read(project) {
            Ok(found) => (found, Vec::new()),
            Err(error) => (
                Self::default(),
                vec![warning(format!(
                    "{error}; the firmware paths of the project are used"
                ))],
            ),
        }
    }

    /// Where this computer has the ELF that the project names `expression`:
    /// an absolute path or one relative to the project file.
    pub(crate) fn path(
        &self,
        instance: &ProjectInstance,
        expression: &str,
    ) -> Option<Result<PathBuf, Diagnostic>> {
        let own = self.0.get(expression)?;
        if Path::new(own).is_absolute() {
            return Some(Ok(PathBuf::from(own)));
        }
        Some(
            expression::resolve(instance.context(), own).map_err(|error| {
                warning(format!(
                    "`{own}`: {}; the path of the project is used",
                    error.message
                ))
            }),
        )
    }
}

/// Text for a file in `canexus/local/firmware.toml`: relative inside the
/// project folder, so that it also fits a copy of the folder, else absolute.
fn portable(project: &Path, path: &Path) -> Option<String> {
    let inside = project
        .parent()
        .and_then(|folder| path.strip_prefix(folder).ok())
        .and_then(|inside| {
            let parts: Option<Vec<_>> = inside.iter().map(|part| part.to_str()).collect();
            Some(parts?.join("/"))
        })
        .filter(|text| {
            ProjectInstance::new(project).is_ok_and(|instance| {
                expression::resolve(instance.context(), text).is_ok_and(|found| found == path)
            })
        });
    inside
        .or_else(|| Some(path.to_str()?.to_owned()))
        .filter(|text| usable(text))
}

/// Says where this computer has the ELF that the project names `expression`;
/// `None` returns to the path of the project. Changes no project file.
///
/// # Errors
/// If the path cannot be stored, or the existing file is not one of ours: it
/// is never overwritten.
pub fn set_local_elf(
    project: &Path,
    expression: &str,
    path: Option<&Path>,
) -> Result<(), LoadError> {
    let invalid = |message: String| LoadError::Schema {
        key_path: NAME.into(),
        message,
    };
    let mut local = read(project)
        .map_err(|error| invalid(format!("not overwritten, correct or delete it: {error}")))?;
    let changed = match path {
        None => local.0.remove(expression).is_some(),
        Some(path) => {
            if !path.is_absolute() {
                return Err(invalid("choose a file by its full path".into()));
            }
            let text = portable(project, path)
                .ok_or_else(|| invalid("this path cannot be stored".into()))?;
            local.0.insert(expression.to_owned(), text.clone()) != Some(text)
        }
    };
    if !changed {
        return Ok(());
    }
    let target = local_folder(project)?.join(FILE);
    if local.0.is_empty() {
        return match fs::remove_file(&target) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(LoadError::Io {
                kind: error.kind(),
                message: format!("{}: {error}", target.display()),
            }),
            _ => Ok(()),
        };
    }
    let text = toml::to_string(&File {
        schema_version: SCHEMA_VERSION,
        elf: local.0,
    })
    .map_err(|error| invalid(error.to_string()))?;
    let text = format!("{HEADER}{text}");
    decode(&text).map_err(invalid)?;
    write(&target, &text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ElfArtifact, ResourceKind, ResourceStatus, ResourceWatch};

    fn project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("ecu");
        fs::create_dir_all(folder.join("canexus/ecus")).unwrap();
        let file = folder.join("canexus.toml");
        fs::write(&file, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        fs::write(
            folder.join("canexus/ecus/motor.toml"),
            "schema_version = 1\nid = 'motor'\nelf = 'build/motor.elf'\n",
        )
        .unwrap();
        (dir, file)
    }

    #[test]
    fn a_computer_has_the_elf_elsewhere_without_a_change_to_the_project() {
        let (dir, file) = project();
        let own = dir.path().join("my build.elf");
        fs::write(&own, "mine").unwrap();
        let before = crate::load(&file).unwrap();
        assert_eq!(before.resources[0].status, ResourceStatus::Missing);
        assert!(!before.resources[0].personal);
        let ecu = file.with_file_name("canexus/ecus/motor.toml");
        let text = fs::read_to_string(&ecu).unwrap();

        set_local_elf(&file, "build/motor.elf", Some(&own)).unwrap();
        let loaded = crate::load(&file).unwrap();
        let elf = &loaded.resources[0];
        assert_eq!(elf.expression, "build/motor.elf", "settings keep this name");
        assert_eq!((&elf.path, elf.personal), (&own, true));
        assert_eq!(elf.status, ResourceStatus::Present);
        assert!(
            !elf.is_outside(&loaded.instance),
            "nothing shared is outside"
        );
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        // What is read and watched is the file of this computer.
        let artifact = ElfArtifact::load(&loaded, 0, 1 << 10).unwrap();
        assert_eq!(artifact.bytes(), b"mine");
        let watch = ResourceWatch::new(&loaded);
        assert!(watch.scan().is_empty());
        fs::write(&own, "rebuilt").unwrap();
        assert_eq!(watch.scan().len(), 1);
        assert_eq!(fs::read_to_string(&ecu).unwrap(), text);
        assert_eq!(
            fs::read_to_string(file.with_file_name("canexus/local/.gitignore"))
                .unwrap()
                .lines()
                .last(),
            Some("*")
        );

        set_local_elf(&file, "build/motor.elf", None).unwrap();
        assert_eq!(crate::load(&file).unwrap().resources, before.resources);
        assert!(!file.with_file_name(NAME).exists());
    }

    #[test]
    fn paths_inside_the_project_are_stored_relative() {
        let (_dir, file) = project();
        let own = file.with_file_name("out").join("motor.elf");
        set_local_elf(&file, "build/motor.elf", Some(&own)).unwrap();
        let text = fs::read_to_string(file.with_file_name(NAME)).unwrap();
        assert!(
            text.ends_with("[elf]\n\"build/motor.elf\" = \"out/motor.elf\"\n"),
            "{text}"
        );
        let loaded = crate::load(&file).unwrap();
        assert_eq!(loaded.resources[0].path, own);
        assert_eq!(loaded.resources[0].kind, ResourceKind::Elf);
        assert!(set_local_elf(&file, "build/motor.elf", Some(Path::new("a.elf"))).is_err());
    }

    #[test]
    fn unusable_entries_are_reported_and_never_overwritten() {
        let (_dir, file) = project();
        let local = file.with_file_name(NAME);
        fs::create_dir_all(local.parent().unwrap()).unwrap();
        let own = file.with_file_name("motor.elf");
        for text in [
            "schema_version = 2\n",
            "schema_version = 1\nfuture = 1\n",
            "schema_version = 1\n[elf]\n'build/motor.elf' = ''\n",
        ] {
            fs::write(&local, text).unwrap();
            let loaded = crate::load(&file).unwrap();
            assert!(!loaded.resources[0].personal, "{text}");
            assert!(loaded.diagnostics.iter().any(|problem| {
                problem.code == DiagnosticCode::LocalFirmware
                    && problem.severity == Severity::Warning
            }));
            assert!(set_local_elf(&file, "build/motor.elf", Some(&own)).is_err());
            assert_eq!(fs::read_to_string(&local).unwrap(), text);
        }
        // One bad path does not hide the ELF of the project.
        fs::write(
            &local,
            "schema_version = 1\n[elf]\n'build/motor.elf' = '${home}/a.elf'\n",
        )
        .unwrap();
        let loaded = crate::load(&file).unwrap();
        assert!(!loaded.resources[0].personal);
        assert!(loaded.diagnostics[0].message.contains("${home}/a.elf"));
        set_local_elf(&file, "build/motor.elf", Some(&own)).unwrap();
        assert!(crate::load(&file).unwrap().resources[0].personal);
    }
}
