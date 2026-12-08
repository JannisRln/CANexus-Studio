//! Bounded read-only query services served by host-provided providers.

use super::{ErrorKind, HostError, ProjectHandle, ServiceError, SessionHandle};
use crate::{session::Generation, SourceId};

/// Largest trace page the service returns, whatever the client asks.
pub const MAX_TRACE_PAGE: usize = 256;
/// Largest number of data bytes kept per trace row.
pub const MAX_ROW_BYTES: usize = 64;
/// Largest number of project resources reported.
pub const MAX_PROJECT_RESOURCES: usize = 256;
const MAX_TEXT_BYTES: usize = 512;

/// Which rows a trace query wants. Sequences are capture sequence numbers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TraceSelector {
    /// Inclusive sequence range, ascending.
    Range { first: u64, last: u64 },
    /// Rows strictly after the anchor, ascending.
    After { anchor: u64 },
    /// The nearest rows strictly before the anchor, returned ascending.
    Before { anchor: u64 },
    /// The newest retained rows, returned ascending.
    Newest,
}

/// A paged, bounded trace query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TraceQuery {
    pub selector: TraceSelector,
    /// Requested page size; clamped to [`MAX_TRACE_PAGE`] (zero is invalid).
    pub limit: u32,
}

/// One transport-neutral trace row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TraceRow {
    pub sequence: u64,
    pub source: SourceId,
    /// Capture-clock timestamp in nanoseconds (provider-defined domain).
    pub timestamp_ns: u64,
    /// Provider-defined row kind (for example frame or error).
    pub kind: u32,
    /// Leading payload bytes, at most [`MAX_ROW_BYTES`].
    pub data: Vec<u8>,
    pub truncated: bool,
}

/// A bounded page tagged with the session generation it was read from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TracePage {
    pub session: SessionHandle,
    pub generation: Generation,
    pub rows: Vec<TraceRow>,
    /// Anchor for the next `After` page, when more rows may exist.
    pub next_after: Option<u64>,
    /// The service cut rows or row data to stay within its bounds.
    pub truncated: bool,
}

/// Host-provided trace reader; core has no desktop dependency.
pub trait TraceProvider: Send {
    /// Returns at most `max_rows` rows of the session's retained trace.
    fn query(
        &self,
        session: SessionHandle,
        query: TraceQuery,
        max_rows: usize,
    ) -> Result<Vec<TraceRow>, HostError>;
}

/// Status of one project resource.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceStatus {
    Present,
    Missing,
    Stale,
    Invalid,
}

/// One project resource as reported by the host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceInfo {
    pub kind: String,
    /// Project-relative path as written in the project file.
    pub path: String,
    pub status: ResourceStatus,
}

/// Host-owned project facts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectDetails {
    pub name: String,
    pub resources: Vec<ResourceInfo>,
}

/// Host-provided project facts; no project loader dependency in core.
pub trait ProjectInfoProvider: Send {
    /// Describes one open project instance.
    fn project_info(&self, project: ProjectHandle) -> Result<ProjectDetails, HostError>;
}

/// Bounded project report tagged with the live session generations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectReport {
    pub project: ProjectHandle,
    pub name: String,
    pub resources: Vec<ResourceInfo>,
    pub truncated: bool,
    pub sources: Vec<SourceId>,
    /// Live capture sessions; each handle carries its generation.
    pub sessions: Vec<SessionHandle>,
}

pub(super) fn bounded_text(text: &mut String) -> bool {
    if text.len() <= MAX_TEXT_BYTES {
        return false;
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

pub(super) fn bound_page(
    session: SessionHandle,
    query: TraceQuery,
    mut rows: Vec<TraceRow>,
    max: usize,
) -> TracePage {
    let mut truncated = rows.len() > max;
    if matches!(
        query.selector,
        TraceSelector::Before { .. } | TraceSelector::Newest
    ) {
        // Backward pages keep the rows nearest the anchor (the tail).
        let excess = rows.len().saturating_sub(max);
        rows.drain(..excess);
    } else {
        rows.truncate(max);
    }
    for row in &mut rows {
        if row.data.len() > MAX_ROW_BYTES {
            row.data.truncate(MAX_ROW_BYTES);
            row.truncated = true;
            truncated = true;
        }
    }
    let next_after = match query.selector {
        TraceSelector::Range { .. } | TraceSelector::After { .. } if rows.len() == max => {
            rows.last().map(|row| row.sequence)
        }
        _ => None,
    };
    TracePage {
        session,
        generation: session.generation(),
        rows,
        next_after,
        truncated,
    }
}

pub(super) fn validate_query(query: TraceQuery) -> Result<usize, ServiceError> {
    if query.limit == 0 {
        return Err(ErrorKind::InvalidScope.into());
    }
    if let TraceSelector::Range { first, last } = query.selector {
        if last < first {
            return Err(ErrorKind::InvalidScope.into());
        }
    }
    Ok((query.limit as usize).min(MAX_TRACE_PAGE))
}
