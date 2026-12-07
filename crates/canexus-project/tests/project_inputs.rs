//! REQ-PATH-007/011/012: scoped project inputs and linked-path rejection.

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
    assert_eq!(
        project.instance.input("../other.dbc"),
        Err(DiagnosticCode::EscapesProject)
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
fn rejects_file_links_including_internal_and_broken_targets() {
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
    assert_eq!(project.diagnostics.len(), 3);
    for (index, resource) in project.resources.iter().take(3).enumerate() {
        assert_eq!(resource.status, ResourceStatus::LinkedPath);
        assert_eq!(
            project.diagnostics[index].code,
            DiagnosticCode::LinkedResource
        );
        assert_eq!(
            project.diagnostics[index].key_path,
            format!("resources.dbc[{index}]")
        );
        assert_eq!(
            project
                .instance
                .input(&resource.expression)
                .unwrap()
                .open()
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
    }
    assert_eq!(project.resources[3].status, ResourceStatus::Present);
    assert!(project.instance.input("ok.dbc").unwrap().open().is_ok());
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
fn directory_link_never_loads_from_another_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("network.dbc"), "other checkout").unwrap();
    fs::write(dir.path().join("ok.dbc"), "local").unwrap();
    directory_link(other.path(), &dir.path().join("alias"));
    let file = manifest(dir.path(), "\"alias/network.dbc\", \"ok.dbc\"");
    let project = load(&file).unwrap();
    assert_eq!(project.resources[0].status, ResourceStatus::LinkedPath);
    assert_eq!(project.resources[1].status, ResourceStatus::Present);
    assert_eq!(project.diagnostics.len(), 1);
    assert_eq!(project.diagnostics[0].code, DiagnosticCode::LinkedResource);
    assert_eq!(
        project
            .instance
            .input("alias/network.dbc")
            .unwrap()
            .open()
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
}

#[test]
fn resource_replacement_after_discovery_is_rejected_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("data")).unwrap();
    fs::write(dir.path().join("data/network.dbc"), "local").unwrap();
    fs::write(other.path().join("network.dbc"), "other checkout").unwrap();
    let file = manifest(dir.path(), "\"data/network.dbc\"");
    let project = load(&file).unwrap();
    assert_eq!(project.resources[0].status, ResourceStatus::Present);
    let input = project.instance.input("data/network.dbc").unwrap();
    fs::remove_dir_all(dir.path().join("data")).unwrap();
    directory_link(other.path(), &dir.path().join("data"));
    assert_eq!(input.status(), ResourceStatus::LinkedPath);
    assert_eq!(
        input.open().unwrap_err().kind(),
        ErrorKind::PermissionDenied
    );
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
