//! Automatic discovery of DBC files in the project folder.

use canexus_project::{load, LoadedProject, ProjectSaveDraft, ResourceKind, WorkspaceEdit};
use std::{fs, path::Path};

const HEAD: &str = "schema_version = 1\n[project]\nname = \"ecu\"\n";

fn project(dir: &Path, rest: &str, files: &[&str]) -> std::path::PathBuf {
    for file in files {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
    let manifest = dir.join("canexus.toml");
    fs::write(&manifest, format!("{HEAD}{rest}")).unwrap();
    manifest
}

fn dbcs(project: &LoadedProject) -> Vec<&str> {
    project
        .resources
        .iter()
        .filter(|resource| resource.kind == ResourceKind::Dbc)
        .map(|resource| resource.expression.as_str())
        .collect()
}

#[test]
fn finds_dbc_files_in_the_project_and_dbc_folder_only() {
    let dir = tempfile::tempdir().unwrap();
    let file = project(
        dir.path(),
        "",
        &[
            "z.dbc",
            "A.DBC",
            "notes.txt",
            "dbc/body.dbc",
            "dbc/old/skip.dbc",
            "src/skip.dbc",
        ],
    );
    fs::create_dir(dir.path().join("folder.dbc")).unwrap();
    let before = fs::read(&file).unwrap();
    let loaded = load(&file).unwrap();
    assert_eq!(dbcs(&loaded), ["A.DBC", "dbc/body.dbc", "z.dbc"]);
    assert_eq!(loaded.discovered_dbcs().count(), 3);
    assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
    // Discovery neither changes the portable model nor the manifest.
    assert!(loaded.definition.dbcs().library.is_empty());
    assert_eq!(fs::read(&file).unwrap(), before);
}

#[test]
fn explicit_references_keep_their_position_and_are_not_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let file = project(
        dir.path(),
        "[resources]\ndbc = [\"${workspaceFolder}/dbc/b.dbc\", \"cfg/x.dbc\", \"./a.dbc\"]\n",
        &["a.dbc", "dbc/b.dbc", "dbc/c.dbc", "cfg/x.dbc"],
    );
    let loaded = load(&file).unwrap();
    assert_eq!(
        dbcs(&loaded),
        [
            "${workspaceFolder}/dbc/b.dbc",
            "cfg/x.dbc",
            "./a.dbc",
            "dbc/c.dbc"
        ]
    );
    let found: Vec<_> = loaded
        .discovered_dbcs()
        .map(|resource| (resource.index, resource.expression.as_str()))
        .collect();
    assert_eq!(found, [(3, "dbc/c.dbc")]);
}

#[test]
fn assigning_a_discovered_file_saves_an_explicit_reference() {
    let dir = tempfile::tempdir().unwrap();
    let file = project(
        dir.path(),
        "[channels.CAN1]\ntype = \"can\"\nbitrate = 500000\n",
        &["dbc/a.dbc", "dbc/b.dbc"],
    );
    let loaded = load(&file).unwrap();
    let mut wanted = loaded.definition.dbcs();
    wanted.library.push("dbc/b.dbc".into());
    wanted.assign("CAN1", "dbc/b.dbc");
    let mut editor = WorkspaceEdit::open(&file).unwrap();
    let report = editor
        .save_project(&ProjectSaveDraft {
            workspace: loaded.definition.workspace.clone(),
            channels: None,
            scripts: None,
            dbcs: Some(wanted.clone()),
        })
        .unwrap();
    let saved = report.dbc_project.unwrap();
    assert_eq!(saved.definition.dbcs(), wanted);
    assert_eq!(dbcs(&saved), ["dbc/b.dbc", "dbc/a.dbc"]);
}

#[test]
fn surplus_files_are_reported_and_the_project_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let file = project(dir.path(), "", &[]);
    for index in 0..canexus_project::MAX_RESOURCES_PER_KIND + 2 {
        fs::write(dir.path().join(format!("{index:03}.dbc")), "").unwrap();
    }
    let loaded = load(&file).unwrap();
    assert_eq!(dbcs(&loaded).len(), canexus_project::MAX_RESOURCES_PER_KIND);
    assert!(loaded.is_clean_of_errors());
    assert!(loaded.diagnostics[0].message.starts_with("2 DBC files"));
}

#[cfg(unix)]
#[test]
fn links_are_not_followed() {
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("foreign.dbc"), "").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = project(dir.path(), "", &[]);
    std::os::unix::fs::symlink(other.path(), dir.path().join("dbc")).unwrap();
    std::os::unix::fs::symlink(
        other.path().join("foreign.dbc"),
        dir.path().join("link.dbc"),
    )
    .unwrap();
    assert!(dbcs(&load(&file).unwrap()).is_empty());
}

#[test]
fn the_dbc_folder_of_a_new_project_is_searched() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = project(dir.path(), "", &["dbc/a.dbc"]);
    assert!(canexus_project::create_project_folders(dir.path(), []).is_empty());
    assert_eq!(dbcs(&load(&manifest).unwrap()), ["dbc/a.dbc"]);
    fs::write(dir.path().join("canexus/dbc/b.dbc"), "").unwrap();
    fs::write(dir.path().join("canexus/other.dbc"), "").unwrap();
    let loaded = load(&manifest).unwrap();
    assert_eq!(dbcs(&loaded), ["canexus/dbc/b.dbc", "dbc/a.dbc"]);
    assert!(loaded.diagnostics.is_empty());
}

#[cfg(unix)]
#[test]
fn a_linked_dbc_folder_of_a_new_project_is_not_searched() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("a.dbc"), "").unwrap();
    fs::create_dir(dir.path().join("canexus")).unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("canexus/dbc")).unwrap();
    let manifest = project(dir.path(), "", &[]);
    assert!(dbcs(&load(&manifest).unwrap()).is_empty());
}
