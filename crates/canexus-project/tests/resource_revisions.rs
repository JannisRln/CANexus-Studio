//! DEV-029: resource revision and worktree isolation regression tests.

use std::{
    fs,
    io::{ErrorKind, Read},
    path::Path,
};

use canexus_project::{load, ResourceKind, ResourceRevision, ResourceStatus, ResourceWatch};

fn project(root: &Path) -> std::path::PathBuf {
    let path = root.join("canexus.toml");
    fs::write(
        &path,
        "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\n\
         dbc = [\"network.dbc\"]\na2l = [\"calibration.a2l\"]\nelf = [\"firmware.elf\"]\n",
    )
    .unwrap();
    fs::write(root.join("network.dbc"), b"dbc").unwrap();
    fs::write(root.join("firmware.elf"), b"elf").unwrap();
    path
}

#[test]
fn detects_changes_deletion_and_creation_for_independent_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let path = project(dir.path());
    let loaded = load(&path).unwrap();
    let watch = ResourceWatch::new(&loaded);
    assert!(!watch.is_empty());
    assert!(watch.scan().is_empty());

    fs::write(dir.path().join("network.dbc"), b"dbc changed").unwrap();
    fs::write(dir.path().join("calibration.a2l"), b"a2l created").unwrap();
    fs::remove_file(dir.path().join("firmware.elf")).unwrap();
    let changes = watch.scan();
    assert_eq!(
        changes.iter().map(|c| c.kind).collect::<Vec<_>>(),
        [ResourceKind::Dbc, ResourceKind::A2l, ResourceKind::Elf]
    );
    assert_eq!(changes[0].baseline.status(), ResourceStatus::Present);
    let ResourceRevision::Present(revision) = changes[0].current else {
        panic!("edited DBC must be present");
    };
    assert_eq!(revision.length(), 11);
    assert_eq!(changes[1].baseline.status(), ResourceStatus::Missing);
    assert_eq!(changes[1].current.status(), ResourceStatus::Present);
    assert_eq!(changes[2].current.status(), ResourceStatus::Missing);

    // Polling is non-destructive; only an explicit load sets a new baseline.
    assert_eq!(watch.scan(), changes);
    assert!(ResourceWatch::new(&load(&path).unwrap()).scan().is_empty());
}

#[test]
fn same_configuration_in_another_worktree_has_its_own_baseline() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let pa = project(a.path());
    let pb = project(b.path());
    let wa = ResourceWatch::new(&load(&pa).unwrap());
    let wb = ResourceWatch::new(&load(&pb).unwrap());
    fs::write(a.path().join("network.dbc"), b"changed only in A").unwrap();
    assert_eq!(wa.scan().len(), 1);
    assert!(wb.scan().is_empty());
}

#[test]
fn bound_input_rejects_changes_before_open_and_after_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = project(dir.path());
    let loaded = load(&path).unwrap();
    let resource = &loaded.resources[0];
    let input = loaded
        .instance
        .input(&resource.expression)
        .unwrap()
        .at_revision(resource.revision)
        .unwrap();
    let mut file = input.open().unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"dbc");
    assert!(input.verify(&file).is_ok());
    fs::write(dir.path().join("network.dbc"), b"replacement bytes").unwrap();
    assert_eq!(
        input.verify(&file).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(input.open().unwrap_err().kind(), ErrorKind::InvalidData);
}

#[cfg(unix)]
#[test]
fn atomic_same_size_replacement_is_detected_by_file_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = project(dir.path());
    let watch = ResourceWatch::new(&load(&path).unwrap());
    let old = dir.path().join("network.dbc");
    let new = dir.path().join("new.dbc");
    let modified = fs::metadata(&old).unwrap().modified().unwrap();
    fs::write(&new, b"new").unwrap();
    fs::File::options()
        .write(true)
        .open(&new)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::rename(new, old).unwrap();
    assert_eq!(watch.scan().len(), 1);
}

#[cfg(unix)]
#[test]
fn linked_replacement_is_reported_as_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let foreign = tempfile::tempdir().unwrap();
    let path = project(dir.path());
    let watch = ResourceWatch::new(&load(&path).unwrap());
    let target = foreign.path().join("outside.elf");
    fs::write(&target, b"elsewhere").unwrap();
    fs::remove_file(dir.path().join("firmware.elf")).unwrap();
    std::os::unix::fs::symlink(target, dir.path().join("firmware.elf")).unwrap();
    let changes = watch.scan();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].kind, ResourceKind::Elf);
    // Links are followed (DEV-DEC-052): the new target is a changed revision.
    assert_eq!(changes[0].current.status(), ResourceStatus::Present);
}
