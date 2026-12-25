//! Editor information for project scripts: `canexus.pyi` next to them.
//!
//! In a folder opened with its `canexus/` configuration folder, `import
//! canexus` means that folder for an editor, so it gets the same text as
//! `__init__.pyi`.
//!
//! The `canexus` module only exists inside a running script, so an editor
//! cannot resolve it. The file carries no code and is never read by a run.

use std::{fs, io, path::Path};

use canexus_core::script_engine::SDK_STUB;
use canexus_project::PROJECT_FOLDER_ROOT;

const FILE: &str = "canexus.pyi";
const FOLDER_FILE: &str = "__init__.pyi";
/// Upper bound of a file this application would replace.
const MAX_BYTES: u64 = 256 * 1024;

/// Creates or refreshes the editor information for the scripts of
/// `directory`. Creates no folder.
pub(crate) fn install(project: &Path, directory: &Path) -> io::Result<()> {
    let folder = project.join(PROJECT_FOLDER_ROOT);
    if is_real_directory(&folder) {
        write(&folder, FOLDER_FILE)?;
    }
    write(directory, FILE)
}

/// Prepares the standard script folder of a new project, if it has one.
pub(crate) fn install_for_new_project(project: &Path) -> io::Result<()> {
    let scripts = project.join(PROJECT_FOLDER_ROOT).join("scripts");
    if is_real_directory(&scripts) {
        install(project, &scripts)?;
    }
    Ok(())
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|found| found.is_dir())
}

/// A file without the generated first line belongs to the user and stays
/// untouched.
fn write(directory: &Path, name: &str) -> io::Result<()> {
    let target = directory.join(name);
    match fs::symlink_metadata(&target) {
        Ok(found) if !found.is_file() || found.len() > MAX_BYTES => return Ok(()),
        Ok(_) => {
            let current = fs::read_to_string(&target)?;
            let ours = current.lines().next() == SDK_STUB.lines().next();
            // A checkout may have converted the line ends.
            if !ours || current.replace("\r\n", "\n") == SDK_STUB {
                return Ok(());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::write(&target, SDK_STUB)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_project_gets_the_files_and_own_versions_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        // Without standard folders nothing is added.
        install_for_new_project(dir.path()).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        let folder = dir.path().join("canexus");
        fs::create_dir_all(folder.join("scripts")).unwrap();
        install_for_new_project(dir.path()).unwrap();
        let file = folder.join("scripts").join(FILE);
        for path in [&file, &folder.join(FOLDER_FILE)] {
            assert_eq!(fs::read_to_string(path).unwrap(), SDK_STUB);
        }
        // An older generated file is refreshed.
        let header = SDK_STUB.lines().next().unwrap();
        fs::write(&file, format!("{header}\nold = 1\n")).unwrap();
        install_for_new_project(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), SDK_STUB);
        // The user's own file is not.
        fs::write(&file, "mine: int\n").unwrap();
        install(dir.path(), file.parent().unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine: int\n");
    }
}
