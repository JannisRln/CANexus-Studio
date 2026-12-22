//! Discovery of DBC files beside the project manifest.
//!
//! Regular `*.dbc` files directly in the project folder, in its `dbc` folder
//! and in the standard folder `canexus/dbc` join the project library without a manifest entry. Discovery is
//! read-only, bounded, not recursive and never leaves the project folder.

use std::{collections::BTreeSet, fs, io, path::Path};

use crate::{
    expression, Diagnostic, DiagnosticCode, ProjectInstance, Severity, MAX_RESOURCES_PER_KIND,
};

/// Standard DBC folder inside the project folder; its case does not matter.
const DBC_FOLDER: &str = "dbc";
/// The DBC folder created with a new project (see `project_folders`).
const CREATED_FOLDER: [&str; 2] = [crate::PROJECT_FOLDER_ROOT, DBC_FOLDER];
/// Most directory entries inspected per project load.
const MAX_ENTRIES: usize = 8192;
const KEY_PATH: &str = "discovery.dbc";

/// Identity of the file an expression names on the platform's default file
/// system. Both sides of a comparison need the resolver: it also normalizes
/// separators, which joining `dbc/a.dbc` to a Windows path does not.
fn identity(instance: &ProjectInstance, expression: &str) -> Option<String> {
    let path = expression::resolve(instance.context(), expression).ok()?;
    let text = path.to_string_lossy();
    Some(if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.into_owned()
    })
}

/// Collects the DBC files of `dir` and, at the project root, its DBC folders.
/// Links are skipped: files elsewhere need an explicit reference.
fn scan(
    dir: &Path,
    prefix: &str,
    budget: &mut usize,
    files: &mut Vec<String>,
    folders: &mut Vec<String>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        *budget = budget
            .checked_sub(1)
            .ok_or_else(|| io::Error::other(format!("more than {MAX_ENTRIES} entries")))?;
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let kind = entry.file_type()?;
        if kind.is_dir() && prefix.is_empty() && name.eq_ignore_ascii_case(DBC_FOLDER) {
            folders.push(name);
        } else if kind.is_file()
            && Path::new(&name)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("dbc"))
        {
            files.push(format!("{prefix}{name}"));
        }
    }
    Ok(())
}

/// Appends discovered files to the explicit references in `list`.
///
/// Explicit entries keep their indices, and a file they already name is not
/// added again. Problems are warnings; they never prevent opening a project.
pub(crate) fn extend(instance: &ProjectInstance, list: &mut Vec<String>) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let mut warn = |code, message| {
        diagnostics.push(Diagnostic::new(Severity::Warning, code, KEY_PATH, message));
    };
    let project = instance.context().project_dir();
    let mut budget = MAX_ENTRIES;
    let mut files = Vec::new();
    let mut folders = Vec::new();
    let mut failed = |dir: &Path, result: io::Result<()>| match result {
        // Text can be loaded for a project whose folder does not exist (yet).
        Err(error) if error.kind() != io::ErrorKind::NotFound => warn(
            DiagnosticCode::Unreadable,
            format!("DBC search in `{}` is incomplete: {error}", dir.display()),
        ),
        _ => {}
    };
    let result = scan(project, "", &mut budget, &mut files, &mut folders);
    failed(project, result);
    // Neither level may be a link: discovery stays inside the project.
    let parent = project.join(CREATED_FOLDER[0]);
    if [&parent, &parent.join(CREATED_FOLDER[1])]
        .iter()
        .all(|dir| fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir()))
    {
        folders.push(CREATED_FOLDER.join("/"));
    }
    folders.sort();
    for folder in folders {
        let dir = project.join(&folder);
        let prefix = format!("{folder}/");
        let result = scan(&dir, &prefix, &mut budget, &mut files, &mut Vec::new());
        failed(&dir, result);
    }
    files.sort();
    let known: BTreeSet<_> = list
        .iter()
        .filter_map(|entry| identity(instance, entry))
        .collect();
    files.retain(|file| identity(instance, file).is_none_or(|file| !known.contains(&file)));
    let room = MAX_RESOURCES_PER_KIND.saturating_sub(list.len());
    if files.len() > room {
        warn(
            DiagnosticCode::InvalidPath,
            format!(
                "{} DBC files in the project folder are not listed; at most {MAX_RESOURCES_PER_KIND} are supported",
                files.len() - room
            ),
        );
        files.truncate(room);
    }
    list.extend(files);
    diagnostics
}
