//! Structured, machine-readable diagnostics produced while loading a project.

use std::fmt;

/// Severity of a [`Diagnostic`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Severity {
    /// The project is usable but contains something the loader ignored.
    Warning,
    /// The affected item (resource or channel) is unusable; the rest loads.
    Error,
}

/// Stable classification of a [`Diagnostic`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiagnosticCode {
    /// A key that schema version 1 does not define; it is not interpreted.
    UnknownKey,
    /// A `${...}` expression names a variable the loader does not support.
    UnknownVariable {
        /// The variable name between `${` and `}`.
        name: String,
    },
    /// A `${...}` expression is unterminated or used in an unsupported place.
    MalformedExpression,
    /// The literal path is rooted, empty or contains a non-portable component.
    InvalidPath,
    /// Parent components climb above the filesystem root.
    AboveFilesystemRoot,
    /// The resolved path does not exist.
    MissingResource,
    /// The resolved path exists but is not a regular file.
    NotAFile,
    /// The resolved path could not be inspected (for example, permissions).
    Unreadable,
    /// A channel `type` the loader does not support yet.
    UnsupportedChannelType,
    /// A bitrate outside the accepted range or an inconsistent combination.
    InvalidBitrate,
    /// A value with the wrong type, an invalid name or an excessive length.
    InvalidValue,
    /// A page is shown differently from its files, because one is missing or
    /// they contradict each other.
    PageConflict,
    /// A page file that is not shown. It is kept.
    UnusedPageFile,
    /// The file with this computer's firmware paths, or one of its entries,
    /// cannot be used.
    LocalFirmware,
    /// The file with the measurement lists of this computer cannot be used.
    LocalMeasurements,
    /// A personal file that Git tracks, so that everybody gets it.
    PersonalFileInGit,
}

/// One finding about a project file, tied to a key path such as
/// `resources.dbc[0]` or `channels.CAN1.bitrate`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    /// Whether the item was ignored (warning) or rejected (error).
    pub severity: Severity,
    /// Stable machine-readable classification.
    pub code: DiagnosticCode,
    /// Dotted key path of the affected configuration field.
    pub key_path: String,
    /// Human-readable English explanation.
    pub message: String,
}

impl Diagnostic {
    pub(crate) fn new(
        severity: Severity,
        code: DiagnosticCode,
        key_path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            code,
            key_path: key_path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let severity = match self.severity {
            Severity::Warning => "warning",
            Severity::Error => "error",
        };
        write!(f, "{severity}: {}: {}", self.key_path, self.message)
    }
}
