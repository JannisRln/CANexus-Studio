//! Workspace-expression expansion for resource paths (REQ-PATH-002/006).
//!
//! Only `${workspaceFolder}` is supported, and only as the leading component.
//! There is no shell evaluation, recursion or environment access.

use std::path::PathBuf;

use canexus_core::project_path::{ProjectPathContext, ProjectPathError};

use crate::diagnostic::DiagnosticCode;

const WORKSPACE_FOLDER: &str = "${workspaceFolder}";

/// Failure to turn a saved resource expression into an absolute path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExpressionError {
    pub code: DiagnosticCode,
    pub message: String,
}

fn error(code: DiagnosticCode, message: impl Into<String>) -> ExpressionError {
    ExpressionError {
        code,
        message: message.into(),
    }
}

/// Resolves `expression` against `context` without touching the filesystem.
pub(crate) fn resolve(
    context: &ProjectPathContext,
    expression: &str,
) -> Result<PathBuf, ExpressionError> {
    let mut rest = expression;
    if let Some(stripped) = expression.strip_prefix(WORKSPACE_FOLDER) {
        match stripped.strip_prefix('/') {
            Some(after) => {
                rest = after;
            }
            None => {
                return Err(error(
                    DiagnosticCode::MalformedExpression,
                    "`${workspaceFolder}` must be followed by `/` and a path",
                ))
            }
        }
    }
    // Any remaining `${...}` is either unknown or misplaced.
    if let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(error(
                DiagnosticCode::MalformedExpression,
                "unterminated `${` expression",
            ));
        };
        let name = &after[..end];
        if name == "workspaceFolder" {
            return Err(error(
                DiagnosticCode::MalformedExpression,
                "`${workspaceFolder}` is only allowed at the start of a path",
            ));
        }
        return Err(error(
            DiagnosticCode::UnknownVariable {
                name: name.to_owned(),
            },
            format!("unknown variable `${{{name}}}`"),
        ));
    }
    context.resolve_literal(rest).map_err(|source| {
        let (code, text) = match source {
            ProjectPathError::AboveFilesystemRoot => (
                DiagnosticCode::AboveFilesystemRoot,
                "`..` components climb above the filesystem root",
            ),
            ProjectPathError::EmptyResource => {
                (DiagnosticCode::InvalidPath, "path names no resource")
            }
            ProjectPathError::ResourceNotRelative => (
                DiagnosticCode::InvalidPath,
                "path must be relative to the project directory",
            ),
            _ => (
                DiagnosticCode::InvalidPath,
                "path contains a non-portable component (use `/` separators)",
            ),
        };
        error(code, text)
    })
}
