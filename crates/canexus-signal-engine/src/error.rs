//! Engine error types. No operation returns a partially built index.

use std::fmt;

/// Failure to build, load or query an index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EngineError {
    /// The ELF or DWARF input was rejected by the shared reader.
    Dwarf(String),
    /// File system error while reading an artifact or cache file.
    Io(String),
    /// A configured resource limit would be exceeded.
    LimitExceeded(&'static str),
    /// Memory for the index could not be reserved.
    AllocationFailed,
    /// The operation was cancelled through its [`crate::CancellationToken`].
    Cancelled,
    /// A [`crate::SignalId`] or annotation set from another generation was used.
    StaleGeneration,
    /// A signal ordinal outside the index was used.
    UnknownSignal,
    /// The query text is invalid or exceeds its bounds.
    InvalidQuery(String),
    /// A persisted index is corrupt, incompatible or belongs to other input.
    InvalidCache(&'static str),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dwarf(error) => write!(f, "debug information: {error}"),
            Self::Io(error) => write!(f, "I/O: {error}"),
            Self::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Self::AllocationFailed => f.write_str("allocation failed"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::StaleGeneration => f.write_str("signal belongs to another index generation"),
            Self::UnknownSignal => f.write_str("unknown signal"),
            Self::InvalidQuery(error) => write!(f, "invalid query: {error}"),
            Self::InvalidCache(error) => write!(f, "invalid persistent index: {error}"),
        }
    }
}

impl std::error::Error for EngineError {}

/// Result alias of the engine.
pub type Result<T> = std::result::Result<T, EngineError>;
