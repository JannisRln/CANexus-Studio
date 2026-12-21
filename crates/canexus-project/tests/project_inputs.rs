//! REQ-PATH-011/012: project inputs; parent paths and links are followed (DEV-DEC-052).

use std::{
    fs,
    io::{ErrorKind, Read},
    path::Path,
};

#[cfg(unix)]
use canexus_project::LoadError;
use canexus_project::{load, DiagnosticCode, ProjectInstance, ResourceStatus};

fn manifest(root: &Path, entries: &str) -> std::path::PathBuf {
    let path = root.join("canexus.toml");
    fs::write(
        &path,
        format!("schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\ndbc = [{entries}]\n"),
    )
    .unwrap();
    path
}

#[test]
fn scoped_regular_file_is_read_only_and_missing_or_directory_fails() {
    let dir = tempfile::tempdir().unwrap();
    let project_file = manifest(dir.path(), "\"ok.dbc\", \"missing.dbc\", \"directory\"");
    fs::write(dir.path().join("ok.dbc"), "local data").unwrap();
    fs::create_dir(dir.path().join("directory")).unwrap();
    let project = load(&project_file).unwrap();
    assert_eq!(
        project
            .resources
            .iter()
            .map(|r| r.status)
            .collect::<Vec<_>>(),
        [
            ResourceStatus::Present,
            ResourceStatus::Missing,
            ResourceStatus::NotAFile,
        ]
    );
    let input = project.instance.input("${workspaceFolder}/ok.dbc").unwrap();
    let mut file = input.open().unwrap();
    let mut contents = String::new();
    file.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "local data");
    // Parent paths are allowed (DEV-DEC-052); only the root is a limit.
    assert!(project.instance.input("../other.dbc").is_ok());
    assert_eq!(
        project.instance.input(&"../".repeat(64)).map(|_| ()),
        Err(DiagnosticCode::InvalidPath)
    );
    assert_eq!(
        project
            .instance
            .input(&("../".repeat(64) + "x.dbc"))
            .map(|_| ()),
        Err(DiagnosticCode::AboveFilesystemRoot)
    );
    assert_eq!(
        project
            .instance
            .input("missing.dbc")
            .unwrap()
            .open()
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        project
            .instance
            .input("directory")
            .unwrap()
            .open()
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidInput
    );
}

#[cfg(unix)]
#[test]
fn file_links_are_followed_and_broken_links_are_missing() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("network.dbc"), "other checkout").unwrap();
    fs::write(dir.path().join("ok.dbc"), "local").unwrap();
    symlink(
        other.path().join("network.dbc"),
        dir.path().join("foreign.dbc"),
    )
    .unwrap();
    symlink("ok.dbc", dir.path().join("internal.dbc")).unwrap();
    symlink("absent.dbc", dir.path().join("broken.dbc")).unwrap();
    let project_file = manifest(
        dir.path(),
        "\"foreign.dbc\", \"internal.dbc\", \"broken.dbc\", \"ok.dbc\"",
    );
    let project = load(&project_file).unwrap();
    let statuses: Vec<_> = project.resources.iter().map(|r| r.status).collect();
    assert_eq!(
        statuses,
        [
            ResourceStatus::Present,
            ResourceStatus::Present,
            ResourceStatus::Missing,
            ResourceStatus::Present,
        ]
    );
    assert_eq!(project.diagnostics.len(), 1);
    assert_eq!(project.diagnostics[0].key_path, "resources.dbc[2]");
    let mut contents = String::new();
    project
        .instance
        .input("foreign.dbc")
        .unwrap()
        .open()
        .unwrap()
        .read_to_string(&mut contents)
        .unwrap();
    assert_eq!(contents, "other checkout");
}

#[cfg(unix)]
#[test]
fn rejects_linked_project_configuration() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let file = manifest(other.path(), "\"ok.dbc\"");
    let link = dir.path().join("canexus.toml");
    symlink(file, &link).unwrap();
    assert!(matches!(
        load(&link),
        Err(LoadError::Io {
            kind: ErrorKind::PermissionDenied,
            ..
        })
    ));
}

#[cfg(unix)]
fn directory_link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(windows)]
fn directory_link(target: &Path, link: &Path) {
    // Junction creation does not require the symlink privilege.
    let output = std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "mklink failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn directory_links_and_parent_paths_reach_shared_files() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("network.dbc"), "shared").unwrap();
    directory_link(other.path(), &dir.path().join("alias"));
    let project_dir = dir.path().join("ecu");
    fs::create_dir(&project_dir).unwrap();
    fs::write(dir.path().join("sibling.dbc"), "sibling").unwrap();
    let file = manifest(&project_dir, "\"../alias/network.dbc\", \"../sibling.dbc\"");
    let project = load(&file).unwrap();
    assert!(project.diagnostics.is_empty(), "{:?}", project.diagnostics);
    for (expression, expected) in [
        ("../alias/network.dbc", "shared"),
        ("../sibling.dbc", "sibling"),
    ] {
        let mut contents = String::new();
        project
            .instance
            .input(expression)
            .unwrap()
            .open()
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();
        assert_eq!(contents, expected);
    }
}

#[test]
fn separate_scopes_read_only_their_own_resources() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for (dir, contents) in [(&a, "a"), (&b, "b")] {
        fs::write(dir.path().join("network.dbc"), contents).unwrap();
        let instance = ProjectInstance::new(&dir.path().join("canexus.toml")).unwrap();
        let mut file = instance.input("network.dbc").unwrap().open().unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, contents);
    }
}
