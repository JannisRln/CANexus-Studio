//! `canexus-cli project check` (DEV-029): headless project file validation.
//!
//! Stdout carries the report; stderr carries usage and load errors.
//! Exit codes: 0 no error diagnostics, 1 error diagnostics, 2 load or usage failure.
//! With `--strict` a warning counts as an error for the exit code.

mod elf;
mod merge;
mod script_tests;

use std::{
    ffi::OsString,
    fmt::Write as _,
    io::Write as _,
    path::{Component, Path, PathBuf},
    process::ExitCode,
};

use canexus_project::{
    load, Diagnostic, DiagnosticCode, ProjectInstance, ResolvedResource, ResourceStatus, Severity,
    PERSONAL_FOLDER as LOCAL,
};

/// Runs `project <subcommand> ...`; `arguments` excludes the leading `project`.
pub fn run(arguments: &[OsString], help: &str) -> ExitCode {
    match arguments {
        [sub, path] if sub == "check" => check(Path::new(path), false),
        [sub, path, flag] if sub == "check" && flag == "--strict" => check(Path::new(path), true),
        [sub, rest @ ..] if sub == "merge" => merge::run(rest),
        [sub, rest @ ..] if sub == "test" => script_tests::run(rest),
        [sub, rest @ ..] if sub == "elf-list" => elf::list(rest),
        [sub, rest @ ..] if sub == "elf-info" => elf::info(rest),
        [sub, rest @ ..] if sub == "elf-resolve" => elf::resolve(rest),
        [sub, rest @ ..] if sub == "elf-compare" => elf::compare(rest),
        [sub] if sub == "--help" || sub == "help" => {
            println!(
                "{help}\n{}\n{}\n{}",
                elf::HELP,
                script_tests::HELP,
                merge::HELP
            );
            ExitCode::SUCCESS
        }
        [sub, path, flag, store] if sub == "channels" && flag == "--map-store" => {
            channels(Path::new(path), Path::new(store))
        }
        _ => {
            eprintln!("canexus-cli: usage: project check <PATH_TO_CANEXUS_TOML> [--strict] | project channels <PATH_TO_CANEXUS_TOML> --map-store <FILE>\n\n{help}\n{}\n{}\n{}", elf::HELP, script_tests::HELP, merge::HELP);
            ExitCode::from(2)
        }
    }
}

/// Resolves the user's argument against the current directory.
///
/// This is the only use of the process working directory: it completes the
/// path the user typed. Project resources never depend on it (REQ-PATH-001).
/// The parent directory is canonicalized (OS-correct handling of `..` and
/// symlinked directories); the final component is kept as typed so a
/// symlinked project file itself is not followed.
pub(crate) fn absolute_argument(path: &Path) -> std::io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let invalid = |text: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, text);
    let name = match joined.components().next_back() {
        Some(Component::Normal(name)) => name.to_owned(),
        _ => return Err(invalid("path must end with a file name")),
    };
    let parent = joined
        .parent()
        .ok_or_else(|| invalid("path has no parent directory"))?;
    Ok(strip_verbatim(std::fs::canonicalize(parent)?).join(name))
}

/// Removes the Windows `\\?\` verbatim prefix only for simple drive-letter
/// paths (`\\?\C:\...`), where the plain form is equivalent. UNC and other
/// verbatim forms are kept. A no-op for paths without that prefix.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    if let Some(text) = path.to_str() {
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
            {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// Personal files in the index of Git. They are meant for one person, but
/// everybody who pulls would get them (REQ-GIT-016). Git ignores the folder, so
/// only `git add --force` puts them there. Without Git, or outside a
/// repository, there is nothing to find.
fn personal_files_in_git(directory: &Path) -> Vec<Diagnostic> {
    let output = std::process::Command::new("git")
        // The project may come from someone else: run nothing it configures.
        .args(["-c", "core.fsmonitor=false", "ls-files", "-z", "--", LOCAL])
        .current_dir(directory)
        .stdin(std::process::Stdio::null())
        .output();
    let Some(output) = output.ok().filter(|output| output.status.success()) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .split_terminator('\0')
        .map(|file| Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::PersonalFileInGit,
            key_path: file.to_owned(),
            message: format!(
                "Git tracks this personal file, so everybody gets it. To keep it only on this \
                 computer: git rm -r --cached {LOCAL}"
            ),
        })
        .collect()
}

fn check(path: &Path, strict: bool) -> ExitCode {
    let absolute = match absolute_argument(path) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("canexus-cli: cannot resolve `{}`: {error}", path.display());
            return ExitCode::from(2);
        }
    };
    let project = match load(&absolute) {
        Ok(project) => project,
        Err(error) => {
            eprintln!("canexus-cli: cannot load `{}`: {error}", absolute.display());
            return ExitCode::from(2);
        }
    };
    let personal = absolute.parent().map(personal_files_in_git);
    let personal = personal.unwrap_or_default();
    let mut diagnostics: Vec<&Diagnostic> = project.diagnostics.iter().chain(&personal).collect();
    diagnostics.sort_by(|a, b| {
        (&a.key_path, code_name(&a.code), &a.message).cmp(&(
            &b.key_path,
            code_name(&b.code),
            &b.message,
        ))
    });
    let mut report = String::new();
    for diagnostic in &diagnostics {
        let _ = writeln!(
            report,
            "{} {} {}: {}",
            severity_name(diagnostic.severity),
            code_name(&diagnostic.code),
            diagnostic.key_path,
            diagnostic.message
        );
    }
    for resource in &project.resources {
        let _ = writeln!(report, "{}", resource_line(resource, &project.instance));
    }
    let errors = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    let _ = writeln!(
        report,
        "summary: {} error(s), {} warning(s), {} resource(s) resolved",
        errors,
        diagnostics.len() - errors,
        project.resources.len()
    );
    if let Err(error) = std::io::stdout().lock().write_all(report.as_bytes()) {
        eprintln!("canexus-cli: cannot write report: {error}");
        return ExitCode::from(2);
    }
    if errors == 0 && !(strict && !diagnostics.is_empty()) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

/// Prints the local channel mapping state of every logical channel (read-only).
fn channels(path: &Path, store: &Path) -> ExitCode {
    use canexus_project::{ChannelState, LocalChannelMap};
    let result = absolute_argument(path)
        .map_err(|e| e.to_string())
        .and_then(|abs| load(&abs).map_err(|e| e.to_string()))
        .and_then(|project| {
            let map = LocalChannelMap::load(store).map_err(|e| e.to_string())?;
            map.resolve(&project).map_err(|e| e.to_string())
        });
    let rows = match result {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("canexus-cli: {error}");
            return ExitCode::from(2);
        }
    };
    if !store.exists() {
        eprintln!(
            "canexus-cli: note: map store `{}` does not exist; all channels are unmapped",
            store.display()
        );
    }
    let mut report = String::new();
    let mut all_mapped = true;
    for row in &rows {
        let text = match &row.state {
            ChannelState::Mapped(s) => format!("mapped {s}"),
            ChannelState::Unmapped => "unmapped".to_owned(),
            ChannelState::MappingRefersToUnknownChannel(s) => {
                format!("stale-mapping {s} (channel not declared in project)")
            }
            ChannelState::Ambiguous { selector, channels } => {
                format!("ambiguous {selector} shared by {channels:?}")
            }
            _ => "unknown-state".to_owned(),
        };
        all_mapped &= matches!(row.state, ChannelState::Mapped(_));
        // Debug formatting quotes and escapes hostile names.
        let _ = writeln!(report, "{:?} {}", row.name, text);
    }
    if let Err(error) = std::io::stdout().lock().write_all(report.as_bytes()) {
        eprintln!("canexus-cli: cannot write report: {error}");
        return ExitCode::from(2);
    }
    if all_mapped {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn resource_line(resource: &ResolvedResource, instance: &ProjectInstance) -> String {
    format!(
        "{} {} -> {} [{}]{}",
        resource.kind.key(),
        resource.expression,
        resource.path.display(),
        match resource.status {
            ResourceStatus::Present => "present",
            ResourceStatus::Missing => "missing",
            ResourceStatus::NotAFile => "not-a-file",
            ResourceStatus::Unreadable => "unreadable",
        },
        if resource.personal {
            " (only on this computer)"
        } else if resource.is_outside(instance) {
            " (outside the project folder, not portable)"
        } else {
            ""
        }
    )
}

fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Warning => "warning",
        Severity::Error => "error",
    }
}

fn code_name(code: &DiagnosticCode) -> String {
    match code {
        DiagnosticCode::UnknownKey => "unknown-key".into(),
        DiagnosticCode::UnknownVariable { name } => format!("unknown-variable({name})"),
        DiagnosticCode::MalformedExpression => "malformed-expression".into(),
        DiagnosticCode::InvalidPath => "invalid-path".into(),
        DiagnosticCode::AboveFilesystemRoot => "above-filesystem-root".into(),
        DiagnosticCode::MissingResource => "missing-resource".into(),
        DiagnosticCode::NotAFile => "not-a-file".into(),
        DiagnosticCode::Unreadable => "unreadable".into(),
        DiagnosticCode::UnsupportedChannelType => "unsupported-channel-type".into(),
        DiagnosticCode::InvalidBitrate => "invalid-bitrate".into(),
        DiagnosticCode::InvalidValue => "invalid-value".into(),
        DiagnosticCode::PageConflict => "page-conflict".into(),
        DiagnosticCode::LocalFirmware => "local-firmware".into(),
        DiagnosticCode::LocalMeasurements => "local-measurements".into(),
        DiagnosticCode::UnusedPageFile => "unused-page-file".into(),
        DiagnosticCode::PersonalFileInGit => "personal-file-in-git".into(),
    }
}
