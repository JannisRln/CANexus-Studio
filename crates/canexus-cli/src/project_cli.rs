//! `canexus-cli project check` (DEV-029): headless project file validation.
//!
//! Stdout carries the report; stderr carries usage and load errors.
//! Exit codes: 0 no error diagnostics, 1 error diagnostics, 2 load or usage failure.

use std::{
    ffi::OsString,
    path::{Component, Path, PathBuf},
    process::ExitCode,
};

use canexus_project::{
    load, Diagnostic, DiagnosticCode, ResolvedResource, ResourceStatus, Severity,
};

/// Runs `project <subcommand> ...`; `arguments` excludes the leading `project`.
pub fn run(arguments: &[OsString], help: &str) -> ExitCode {
    match arguments {
        [sub, path] if sub == "check" => check(Path::new(path)),
        _ => {
            eprintln!("canexus-cli: usage: project check <PATH_TO_CANEXUS_TOML>\n\n{help}");
            ExitCode::from(2)
        }
    }
}

/// Resolves the user's argument against the current directory.
///
/// This is the only use of the process working directory: it completes the
/// path the user typed. Project resources never depend on it (REQ-PATH-001).
/// `..` is removed lexically because the loader rejects it.
fn absolute_argument(path: &Path) -> std::io::Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn check(path: &Path) -> ExitCode {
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
    let mut diagnostics: Vec<&Diagnostic> = project.diagnostics.iter().collect();
    diagnostics.sort_by(|a, b| {
        (&a.key_path, code_name(&a.code), &a.message).cmp(&(
            &b.key_path,
            code_name(&b.code),
            &b.message,
        ))
    });
    for diagnostic in &diagnostics {
        println!(
            "{} {} {}: {}",
            severity_name(diagnostic.severity),
            code_name(&diagnostic.code),
            diagnostic.key_path,
            diagnostic.message
        );
    }
    for resource in &project.resources {
        println!("{}", resource_line(resource));
    }
    let errors = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    println!(
        "summary: {} error(s), {} warning(s), {} resource(s) resolved",
        errors,
        diagnostics.len() - errors,
        project.resources.len()
    );
    if errors == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

fn resource_line(resource: &ResolvedResource) -> String {
    format!(
        "{} {} -> {} [{}]",
        resource.kind.key(),
        resource.expression,
        resource.path.display(),
        match resource.status {
            ResourceStatus::Present => "present",
            ResourceStatus::Missing => "missing",
            ResourceStatus::NotAFile => "not-a-file",
            ResourceStatus::Unreadable => "unreadable",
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
        DiagnosticCode::EscapesProject => "escapes-project".into(),
        DiagnosticCode::MissingResource => "missing-resource".into(),
        DiagnosticCode::NotAFile => "not-a-file".into(),
        DiagnosticCode::Unreadable => "unreadable".into(),
        DiagnosticCode::UnsupportedChannelType => "unsupported-channel-type".into(),
        DiagnosticCode::InvalidBitrate => "invalid-bitrate".into(),
        DiagnosticCode::InvalidValue => "invalid-value".into(),
        // The enum is not marked non-exhaustive; keep output stable if extended.
        #[allow(unreachable_patterns)]
        _ => "other".into(),
    }
}
