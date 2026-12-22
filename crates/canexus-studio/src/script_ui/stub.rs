//! Editor information for project scripts: `canexus.pyi` next to them.
//!
//! The `canexus` module only exists inside a running script, so an editor
//! cannot resolve it. The file carries no code and is never read by a run.

use std::{fs, io, path::Path};

use canexus_core::script_engine::SDK_STUB;

const FILE: &str = "canexus.pyi";
/// Upper bound of a file this application would replace.
const MAX_BYTES: u64 = 256 * 1024;

/// Creates or refreshes the file in an existing directory. A file without
/// the generated first line belongs to the user and stays untouched.
pub(crate) fn install(directory: &Path) -> io::Result<()> {
    let target = directory.join(FILE);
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

/// Prepares the script folder of a new project.
pub(crate) fn install_for_new_project(project: &Path) -> io::Result<()> {
    let scripts = project.join("scripts");
    match fs::create_dir(&scripts) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(&scripts)?.is_dir() {
                return Ok(());
            }
        }
        Err(error) => return Err(error),
    }
    install(&scripts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_project_gets_the_file_and_own_versions_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        install_for_new_project(dir.path()).unwrap();
        let file = dir.path().join("scripts").join(FILE);
        assert_eq!(fs::read_to_string(&file).unwrap(), SDK_STUB);
        // An older generated file is refreshed.
        let header = SDK_STUB.lines().next().unwrap();
        fs::write(&file, format!("{header}\nold = 1\n")).unwrap();
        install_for_new_project(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), SDK_STUB);
        // The user's own file is not.
        fs::write(&file, "mine: int\n").unwrap();
        install(file.parent().unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine: int\n");
    }
}
